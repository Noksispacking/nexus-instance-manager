//! What the service does for each request on its pipe.

use std::sync::Arc;

use nim_core::protocol::{
    MAX_EVENTS, MAX_RECORD_SECONDS, MAX_REPORT_HOURS, Request, Response, ServiceInfo,
};
use nim_store::ConfigStore;
use tracing::{info, warn};

use crate::history::Recorder;
use crate::instances::InstanceManager;
use crate::serve::Clients;

/// The Settings page's session settings, with Roblox's frame cap.
fn performance_state(parts: &Parts) -> nim_core::performance::PerformanceState {
    let mut state = parts.performance.state(parts.instances.graphics_label());
    state.roblox_fps = parts.roblox.tuning().framerate_cap;
    state
}

/// Saves Roblox's frame cap and has every instance's Roblox settings written
/// again; with `close_roblox`, closes Roblox in running instances so that
/// happens now. Without it, an instance where Roblox is open gets the new cap
/// the next time Roblox closes there.
fn set_roblox_fps(
    parts: &Parts,
    fps: u32,
    close_roblox: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use nim_core::tuning::{ROBLOX_FPS_MAX, ROBLOX_FPS_MIN};
    let fps = fps.clamp(ROBLOX_FPS_MIN, ROBLOX_FPS_MAX);
    let before = parts
        .config
        .update(|config| std::mem::replace(&mut config.tuning.framerate_cap, fps))
        .map_err(|e| format!("cannot save the settings: {e}"))?;
    parts.roblox.set_framerate_cap(fps);
    info!(fps, before, close_roblox, "Roblox frame cap changed");
    if !close_roblox {
        return Ok(());
    }
    let closed = parts.instances.close_roblox();
    info!(closed = closed.len(), "Roblox closed for the new frame cap");
    Ok(())
}

/// What a pipe connection's requests work with.
pub(crate) struct Parts {
    pub(crate) info: Arc<ServiceInfo>,
    pub(crate) instances: Arc<InstanceManager>,
    pub(crate) recorder: Arc<Recorder>,
    pub(crate) frames: Arc<crate::frames::Frames>,
    pub(crate) performance: Arc<crate::performance::Performance>,
    pub(crate) roblox: Arc<crate::roblox::Roblox>,
    /// `service.toml`, for settings saved outside `performance`.
    pub(crate) config: Arc<ConfigStore>,
    pub(crate) updates: Arc<crate::update::Updates>,
    pub(crate) dev_tools: bool,
    /// The process at the other end of the pipe, for handing it GPU textures.
    pub(crate) client_pid: Option<u32>,
    /// The SID of the Windows user it runs as, once a request was read.
    pub(crate) client_user: String,
    pub(crate) users: Arc<crate::users::Users>,
    pub(crate) clients: Arc<Clients>,
}

/// The files the manager offers, taken over from its process by handle.
fn offered_files(
    files: &[nim_core::clipboard::OfferedFile],
    client: Option<u32>,
) -> Result<Vec<nim_rdp::clipboard::LocalFile>, Box<dyn std::error::Error + Send + Sync>> {
    use nim_core::clipboard::{MAX_OFFERED_FILES, valid_relative_path};
    if files.is_empty() || files.len() > MAX_OFFERED_FILES {
        return Err(format!("offer between 1 and {MAX_OFFERED_FILES} files").into());
    }
    if let Some(bad) = files.iter().find(|f| !valid_relative_path(&f.path)) {
        return Err(format!("not a relative path: {}", bad.path).into());
    }
    if files.iter().any(|f| f.dir == f.handle.is_some()) {
        return Err("each file, and no folder, comes with a handle".into());
    }
    let client = client.ok_or("the manager's process is unknown")?;
    let handles: Vec<u64> = files.iter().filter_map(|f| f.handle).collect();
    let mut opened = nim_win::transfer::files_from_process(client, &handles)?.into_iter();
    Ok(files
        .iter()
        .map(|f| nim_rdp::clipboard::LocalFile {
            path: f.path.clone(),
            dir: f.dir,
            size: f.size,
            modified: f.modified,
            file: if f.dir { None } else { opened.next() },
        })
        .collect())
}

pub(crate) fn dispatch(request: &Request, parts: &Parts) -> Response {
    let _span = tracing::trace_span!("request", kind = request.kind()).entered();
    let (instances, recorder) = (&parts.instances, &parts.recorder);
    let result = match request {
        Request::ListInstances => instances
            .list()
            .map(|instances| Response::Instances { instances }),
        Request::AddInstance {
            name,
            roblox,
            resolution,
            password,
        } => instances
            .add(name, roblox.as_ref(), *resolution, password.as_ref())
            .map(|warning| Response::Done { warning }),
        Request::RobloxOptions => Ok(Response::RobloxOptions(instances.roblox_options())),
        Request::BrowserSignIn { name } => instances
            .browser_sign_in(name)
            .map(|(cookie, user)| Response::BrowserSignIn { cookie, user }),
        Request::InstancePassword { name } => instances
            .password(name)
            .map(|password| Response::InstancePassword { password }),
        Request::ChangePassword { name, password } => instances
            .change_password(name, password.as_ref())
            .map(|warning| Response::Done { warning }),
        Request::JoinServer { name, link } => instances
            .join_server(name, link)
            .map(|()| Response::Done { warning: None }),
        Request::RetrySetup { name, launcher } => instances
            .retry_setup(name, launcher.as_deref())
            .map(|()| Response::Done { warning: None }),
        Request::SkipSetup { name } => instances
            .skip_setup(name)
            .map(|()| Response::Done { warning: None }),
        Request::RemoveInstance { name } => instances
            .remove(name)
            .map(|warning| Response::Done { warning }),
        Request::StartInstance { name } => instances
            .start(name)
            .map(|()| Response::Done { warning: None }),
        Request::StopInstance { name } => instances
            .stop(name)
            .map(|()| Response::Done { warning: None }),
        Request::CheckHost => Ok(Response::HostChecks {
            checks: crate::host::checks(instances.names().len()),
            rdp_patch: crate::host::rdp_patch_info(),
        }),
        Request::RepairRdpPatch => {
            info!("Remote Desktop patch repair asked for");
            crate::host::repair_rdp_patch(Some(&parts.recorder))
                .map(|warning| Response::Done { warning })
                .map_err(Into::into)
        }
        Request::FixHost => {
            info!("repair of the host's problems asked for");
            crate::host::fix_now(Some(&parts.recorder))
                .map(|warning| Response::Done { warning })
                .map_err(Into::into)
        }
        Request::SetRdpPatch { on } => {
            crate::host::turn_rdp_patch(*on, &parts.config, Some(&parts.recorder))
                .map(|warning| Response::Done { warning })
                .map_err(Into::into)
        }
        Request::SetConsoleAutoLogon { instance } => parts
            .config
            .update(|config| std::mem::replace(&mut config.console_autologon, instance.clone()))
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("cannot save the settings: {e}").into()
            })
            .and_then(|before| {
                info!(instance = ?instance, before = ?before, "console_autologon changed");
                match crate::host::sync_console_autologon() {
                    Ok(()) => Ok(Response::Done { warning: None }),
                    Err(e) => {
                        let _ = parts
                            .config
                            .update(|config| config.console_autologon = before);
                        // Put the host back in line with the restored setting.
                        if let Err(again) = crate::host::sync_console_autologon() {
                            warn!("automatic logon after rolling back: {again}");
                        }
                        Err(e.into())
                    }
                }
            }),
        Request::Diagnose => Ok(Response::Diagnostics(Box::new(
            crate::diagnostics::report(instances.names().len()),
        ))),
        Request::Report { hours } => recorder
            .report(&instances.names(), (*hours).clamp(1, MAX_REPORT_HOURS))
            .map(Response::Report)
            .map_err(Into::into),
        Request::Events { limit } => recorder
            .recent((*limit).min(MAX_EVENTS))
            .map(|events| Response::Events { events })
            .map_err(Into::into),
        Request::SetResolution { name, resolution } => instances
            .set_resolution(name, *resolution)
            .map(|()| Response::Done { warning: None }),
        Request::SetView {
            preview_fps,
            focused,
            visible,
            open_fps,
        } => {
            parts.frames.set_view(
                parts.client_pid,
                &parts.client_user,
                *preview_fps,
                *open_fps,
                focused.clone(),
                visible.clone(),
            );
            Ok(Response::Done { warning: None })
        }
        Request::Input { name, events } => instances
            .input(name, events)
            .map(|pointer_held| Response::InputQueued { pointer_held }),
        Request::OfferClipboard { name, text } => instances
            .offer_clipboard(name, text)
            .map(|()| Response::Done { warning: None }),
        Request::OfferFiles { name, files } => offered_files(files, parts.client_pid)
            .and_then(|files| instances.offer_files(name, files))
            .map(|()| Response::Done { warning: None }),
        Request::SessionClipboard { name } => {
            instances
                .session_clipboard(name)
                .map(|copied| {
                    let mut files = copied.files;
                    // The reply must fit one message; each file keeps its index.
                    let fit = nim_core::clipboard::files_that_fit(&files);
                    if fit < files.len() {
                        warn!(
                            instance = name.as_str(),
                            files = files.len(),
                            offered = fit,
                            "the session copied too many files for one message: \
                             offering the first ones"
                        );
                        files.truncate(fit);
                    }
                    Response::SessionClipboard {
                        copies: copied.copies,
                        text: copied.text,
                        files,
                        image: copied.image,
                    }
                })
        }
        Request::SessionImageData {
            name,
            copy,
            offset,
            length,
        } => instances
            .session_image_data(name, *copy, *offset, *length)
            .map(|data| {
                use base64::Engine as _;
                Response::FileData {
                    data: base64::engine::general_purpose::STANDARD.encode(data),
                }
            }),
        Request::SessionFileData {
            name,
            copy,
            index,
            offset,
            length,
        } => instances
            .session_file_data(name, *copy, *index, *offset, *length)
            .map(|data| {
                use base64::Engine as _;
                Response::FileData {
                    data: base64::engine::general_purpose::STANDARD.encode(data),
                }
            }),
        Request::SetOutput { .. } if !parts.dev_tools => Err(
            "switching an instance's screen output is off: set dev_tools on (nexus-instance-manager-service dev-tools on) and restart the service".into(),
        ),
        Request::SetOutput { name, suppressed } => instances
            .set_output(name, *suppressed)
            .map(|()| Response::Done { warning: None }),
        Request::LinkStats { name } => instances
            .link_stats(name, crate::history::now_ms())
            .map(Response::LinkStats),
        Request::RecordStream { .. } if !parts.dev_tools => Err(
            "recording streams is off: set dev_tools on (nexus-instance-manager-service dev-tools on) and restart the service".into(),
        ),
        Request::RecordStream { name, seconds } => instances
            .record_stream(name, (*seconds).clamp(1, MAX_RECORD_SECONDS))
            .map(|path| Response::Recording {
                path: path.display().to_string(),
            }),
        Request::Performance => Ok(Response::Performance(
            performance_state(parts),
        )),
        Request::SetPerformance { settings } => parts
            .performance
            .set(*settings)
            .map_err(Into::into)
            .map(|reconnect| {
                // Policy values are read when a connection is made.
                if reconnect {
                    let reconnected = instances.reconnect_running();
                    info!(reconnected, "instances reconnect for the new settings");
                }
                Response::Performance(performance_state(parts))
            }),
        Request::SetRobloxFps { fps, close_roblox } => {
            set_roblox_fps(parts, *fps, *close_roblox).map(|()| Response::Done { warning: None })
        }
        Request::SetVideoDevices { devices } => parts
            .performance
            .set_video(devices.clone())
            .map_err(Into::into)
            .map(|reconnect| {
                // Each connection makes its decoder on the GPU chosen when it connects.
                if reconnect {
                    let reconnected = instances.reconnect_running();
                    info!(reconnected, "instances reconnect to decode on the chosen GPU");
                }
                Response::Performance(performance_state(parts))
            }),
        Request::RunInSession { .. } if !parts.dev_tools => Err(
            "running programs in instance sessions is off: set dev_tools = true in service.toml and restart the service".into(),
        ),
        Request::RunInSession {
            name,
            program,
            args,
        } => instances
            .run_in_session(name, program, args)
            .map(|pid| Response::Done {
                warning: Some(format!("started as process {pid}")),
            }),
        Request::OpenGpuScreen { name } => parts
            .frames
            .open_gpu_screen(name, parts.client_pid)
            .map(Response::GpuScreen)
            .map_err(Into::into),
        Request::DrawGpuScreen { name, generation } => parts
            .frames
            .draw_gpu_screen(name, *generation, parts.client_pid)
            .map(|()| Response::Done { warning: None })
            .map_err(Into::into),
        Request::CloseGpuScreen { name } => {
            parts.frames.close_gpu_screen(name, parts.client_pid);
            Ok(Response::Done { warning: None })
        }
        Request::UpdateStatus => Ok(Response::UpdateStatus(parts.updates.status())),
        Request::CheckForUpdate => {
            parts.updates.check_soon();
            Ok(Response::Done { warning: None })
        }
        Request::InstallUpdate { only_if_idle } => parts
            .updates
            .install(*only_if_idle, instances)
            .map(|()| Response::Done { warning: None })
            .map_err(Into::into),
        Request::SetAutomaticUpdates { on } => parts
            .updates
            .set_automatic(*on)
            .map(|()| Response::Done { warning: None })
            .map_err(Into::into),
        Request::Resources => Ok(Response::Resources(crate::resources::read(instances))),
        Request::Hello { .. } | Request::Ping => Err("unexpected request".into()),
    };
    result.unwrap_or_else(|e| Response::Error {
        message: e.to_string(),
    })
}
