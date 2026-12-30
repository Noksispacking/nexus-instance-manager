#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod activity;
mod add;
mod backdrop;
mod browser;
#[cfg(windows)]
mod clipfiles;
mod confirm;
mod cursor_lock;
mod export;
mod fleet;
mod frames;
mod gpu;
mod input;
mod instance;
mod keys;
mod kit;
mod login;
mod logo;
mod logs;
mod order;
mod overlay;
mod passwords;
mod pc;
mod previews;
#[cfg(all(windows, feature = "tracy"))]
mod profiling;
mod rate;
mod redraw_cap;
mod resolution;
mod resources;
mod safety;
mod servers;
mod service;
mod settings;
mod settings_page;
mod setup;
mod shell;
mod status;
mod theme;
#[cfg(windows)]
mod uninstall;
#[cfg(windows)]
mod update_window;
mod updates;
mod view_sender;
mod window_watch;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use nim_core::history::{self as hist, InstanceReport};
use nim_core::host::{self, CheckLevel, HostCheck, RdpPatchInfo};
use nim_core::input::{InputEvent, LEFT_ALT, LEFT_CTRL, LEFT_SHIFT, MouseButton, WHEEL_NOTCH};
use nim_core::performance::{PerformanceSettings, PerformanceState, Setting, VideoDevices};
use nim_core::protocol::{InstanceStatus, LinkStatus, Request, ServiceInfo};
use nim_core::roblox::SetupState;
use nim_core::thumbnail::{box_blur, shrink};
use nim_core::view::{
    MAX_RESOLUTION, OPEN_FPS_CHOICES, PREVIEW_FPS_CHOICES, PreviewSize, RESOLUTIONS,
};
use nim_core::{MANAGER_LOCK, MANAGER_TITLE};
use nim_win::framebus::GpuPicture;
use nim_win::gpu_import::{OpenError, OwnedGpuScreen};
use nim_win::gpu_video::{Admission, GpuAdmission, admit};
use nim_win::window_cover::Shown as WindowShown;

const REFRESH_EVERY: Duration = Duration::from_secs(3);
const HISTORY_EVERY: Duration = Duration::from_secs(30);
/// How often the host checks are asked for: each makes the service read the
/// registry, the services, the listener and the rights. Sooner after a failure,
/// a Retry or a finished action.
const HOST_CHECK_EVERY: Duration = Duration::from_secs(30);
/// The whole texture.
const UV: egui::Rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
/// A live picture older than this is labelled with its age, when
/// `picture_stalled` says the age means trouble.
const STALE_AFTER_MS: i64 = 10_000;

/// Whether an old picture of `instance` is worth a warning. A connected screen
/// that does not change gets no new pictures, so age alone means nothing: only a
/// connection that is down, or a screen that did not answer the service's
/// request for it (the service's freeze watch), is stalled.
fn picture_stalled(instance: Option<&InstanceStatus>) -> bool {
    instance.is_none_or(|i| i.link != LinkStatus::Connected || i.screen_unanswered)
}
/// Space between previews in the grid.
const GAP: f32 = 12.0;
/// What stays free around the open view's panel, in points.
const FOCUS_AROUND: f32 = 8.0;
/// The heading row over the open instance's picture, with the space under it.
const FOCUS_HEADING: f32 = theme::CONTROL_HEIGHT + theme::SPACE_2 + 4.0;
/// The open view is never narrower than this, so its heading row fits.
const FOCUS_MIN_WIDTH: f32 = 640.0;

/// The index `len` items away from `index` by one step, forwards or backwards,
/// wrapping around at either end.
fn wrap_step(len: usize, index: usize, forward: bool) -> usize {
    if len == 0 {
        return 0;
    }
    let index = index.min(len - 1);
    if forward {
        (index + 1) % len
    } else {
        (index + len - 1) % len
    }
}

/// The window's fixed size, in points: 1232 × 848 at a scale of 100%. Pictures are
/// shown pixel for pixel, so the part that holds them shrinks, in points, as the
/// display's scale grows, and the rest around them does not.
fn window_size(pixels_per_point: f32) -> egui::Vec2 {
    const PICTURE: egui::Vec2 = egui::vec2(384.0, 216.0);
    let picture = PICTURE / pixels_per_point;
    egui::vec2(3.0 * picture.x + 80.0, 2.0 * picture.y + 416.0).ceil()
}

/// How far to indent a grid of `columns` cells `cell` wide, `GAP` apart, so it is
/// centred in `room`; on a whole screen pixel, so previews stay 1:1.
fn centring_indent(room: f32, columns: usize, cell: f32, pixels_per_point: f32) -> f32 {
    let columns = columns.max(1) as f32;
    let width = columns * cell + (columns - 1.0) * GAP;
    let indent = ((room - width) / 2.0).max(0.0);
    (indent * pixels_per_point).floor() / pixels_per_point
}

/// Where the preview grid starts in its `room`: Large previews (one or two to a
/// page) are centred across and down it, so one large preview sits in the
/// middle; Small and Medium tile from the top left, as a grid of many does.
/// `columns` is the number of cells in the first row, `rows` a full page's.
fn grid_offset(
    size: PreviewSize,
    room: egui::Vec2,
    columns: usize,
    rows: usize,
    cell: egui::Vec2,
    pixels_per_point: f32,
) -> egui::Vec2 {
    if size != PreviewSize::Large {
        return egui::Vec2::ZERO;
    }
    let rows = rows.max(1) as f32;
    let height = rows * cell.y + (rows - 1.0) * GAP;
    let down = (((room.y - height) / 2.0).max(0.0) * pixels_per_point).floor() / pixels_per_point;
    egui::vec2(
        centring_indent(room.x, columns, cell.x, pixels_per_point),
        down,
    )
}

/// The grid cell for one preview at `divisor`: the largest resolution's preview,
/// plus its `caption` under it, in points. Every preview is made at this size.
fn preview_cell(divisor: usize, pixels_per_point: f32, caption: f32) -> egui::Vec2 {
    let preview = (egui::vec2(
        f32::from(MAX_RESOLUTION.width),
        f32::from(MAX_RESOLUTION.height),
    ) / divisor as f32)
        .floor()
        / pixels_per_point;
    egui::vec2(preview.x, preview.y + caption)
}

/// `cell` made small enough to fit `room`, keeping its picture's shape: a preview
/// bigger than the page (Large in the fixed-size window) is drawn shrunk rather
/// than cut off. One that fits is left as it is, so it stays 1:1.
fn fitted_cell(cell: egui::Vec2, room: egui::Vec2, pixels_per_point: f32) -> egui::Vec2 {
    let picture = egui::vec2(cell.x, cell.y - previews::CAPTION);
    let scale = (room.x / picture.x)
        .min((room.y - previews::CAPTION) / picture.y)
        .min(1.0);
    if scale >= 1.0 || scale <= 0.0 || !scale.is_finite() {
        return cell;
    }
    let picture = (picture * scale * pixels_per_point).floor() / pixels_per_point;
    egui::vec2(picture.x, picture.y + previews::CAPTION)
}

/// How long to wait for the screenshot behind the open instance before opening anyway.
const SCREENSHOT_WAIT: Duration = Duration::from_millis(500);

/// The room for the open instance's picture in a window `screen` big: all of it but the
/// panel's edge and heading.
fn focus_room(screen: egui::Vec2) -> egui::Vec2 {
    let edge = 2.0 * (FOCUS_AROUND + f32::from(theme::FOCUS_MARGIN));
    screen - egui::vec2(edge, edge + FOCUS_HEADING)
}

/// A rectangle `pixels` screen pixels big, centred in `area`, with its corner on a
/// screen pixel so a picture of exactly that size is drawn 1:1, unblurred.
fn pixel_rect(area: egui::Rect, pixels: egui::Vec2, pixels_per_point: f32) -> egui::Rect {
    let size = pixels / pixels_per_point;
    let corner = (area.center() - size / 2.0).to_vec2() * pixels_per_point;
    let corner = egui::pos2(corner.x.round(), corner.y.round()) / pixels_per_point;
    egui::Rect::from_min_size(corner, size)
}

fn pixels(size: [usize; 2]) -> egui::Vec2 {
    egui::vec2(size[0] as f32, size[1] as f32)
}

/// Scales `size` to fit `room`, keeping its shape, never enlarging it.
fn fit(size: egui::Vec2, room: egui::Vec2) -> egui::Vec2 {
    let scale = (room.x / size.x).min(room.y / size.y).min(1.0);
    if scale.is_finite() && scale > 0.0 {
        size * scale
    } else {
        egui::Vec2::ZERO
    }
}

/// Where a `screen` pixels big is drawn in a preview's `cell` (both in pixels). A
/// shape near the cell's, as every offered size has, fills it, stretched a little;
/// others keep their shape, with room left beside or above them.
fn preview_size(screen: egui::Vec2, cell: egui::Vec2) -> egui::Vec2 {
    const STRETCH_AT_MOST: f32 = 1.12;
    let stretch = (screen.x / screen.y) / (cell.x / cell.y);
    if !stretch.is_finite()
        || stretch <= 0.0
        || (1.0 / STRETCH_AT_MOST..=STRETCH_AT_MOST).contains(&stretch)
    {
        return cell;
    }
    (screen * (cell.x / screen.x).min(cell.y / screen.y)).round()
}

/// A blurred copy of the window, shown behind the open instance.
fn blurred(image: &egui::ColorImage) -> egui::ColorImage {
    let _span = tracing::trace_span!("blur backdrop").entered();
    let [width, height] = image.size;
    let rgba: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_array()).collect();
    let (mut small, size) = shrink(&rgba, width, height, 4);
    for _ in 0..3 {
        box_blur(&mut small, size[0], size[1], 4);
    }
    egui::ColorImage::from_rgba_premultiplied(size, &small)
}

/// A preview blurred past recognition, for when previews are hidden: three box
/// blurs a few percent of its width across, and dimmed.
fn hidden_preview(image: &egui::ColorImage) -> egui::ColorImage {
    let [width, height] = image.size;
    let mut rgba: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_array()).collect();
    let radius = (width / 40).max(2);
    for _ in 0..3 {
        box_blur(&mut rgba, width, height, radius);
    }
    for pixel in rgba.as_chunks_mut::<4>().0 {
        for c in &mut pixel[..3] {
            *c = (u16::from(*c) * 4 / 5) as u8;
        }
    }
    egui::ColorImage::from_rgba_premultiplied(image.size, &rgba)
}

/// The latest picture of an instance.
struct Shown {
    texture: egui::TextureHandle,
    /// The picture, kept to blur it when previews are hidden.
    image: egui::ColorImage,
    /// It blurred, made when previews are hidden.
    blurred: Option<egui::TextureHandle>,
    /// The picture's size in screen pixels.
    size: egui::Vec2,
    /// The instance's screen size in pixels.
    screen: egui::Vec2,
    written_at_ms: i64,
}

/// The open instance's screen, which lives on the GPU.
struct Live {
    /// The instance's screen size in pixels.
    screen: egui::Vec2,
    written_at_ms: i64,
    /// How often it changes, measured.
    rate: rate::Rate,
}

/// The instance opened from its preview.
struct Focus {
    name: String,
    /// The blurred window behind it.
    backdrop: Option<egui::TextureHandle>,
    /// Set once its screen is uploaded.
    live: Option<Live>,
    /// Its shared frame, read straight into the GPU.
    frame: frames::OpenFrame,
    /// Where the picture was drawn last frame.
    image_rect: Option<egui::Rect>,
    /// Modifier keys the instance was told are down.
    sent_modifiers: egui::Modifiers,
    /// Modifier keys already down when this window got the keyboard back, such as
    /// the Alt of Alt+Tab: kept from the instance until released. Sent, its press
    /// and release would be a lone Alt there, which opens the window menu and
    /// eats the next key.
    held_on_return: egui::Modifiers,
    /// The window just got the keyboard back and nothing else was pressed since:
    /// modifiers that show up now (their state may come a frame late) were held
    /// on the way in.
    returning: bool,
    /// Mouse buttons pressed on the picture and not yet released.
    buttons_down: Vec<MouseButton>,
    /// The key of a clipboard shortcut held down in the instance (`clipboard_key`),
    /// until a key is released here.
    clipboard_down: Option<u16>,
    /// Its screen textures, asked of the service.
    gpu: GpuAsk,
}

impl Focus {
    fn new(name: String, backdrop: Option<egui::TextureHandle>) -> Self {
        Self {
            frame: frames::OpenFrame::new(&name),
            name,
            backdrop,
            live: None,
            image_rect: None,
            sent_modifiers: egui::Modifiers::NONE,
            held_on_return: egui::Modifiers::NONE,
            returning: false,
            buttons_down: Vec::new(),
            clipboard_down: None,
            // After the service hears this is the open instance.
            gpu: GpuAsk::after(GPU_SCREEN_ASK_AFTER),
        }
    }
}

/// Asking the service for an instance's screen textures (`Request::OpenGpuScreen`).
struct GpuAsk {
    /// The service's reply, while asked.
    /// Dropping it unread closes the handles of a reply still in it.
    reply: Option<Receiver<Result<OwnedGpuScreen, String>>>,
    /// The service's answer to `Request::DrawGpuScreen`, once the textures are open.
    drawing: Option<Receiver<Result<(), String>>>,
    /// When to ask (again); `None`: not.
    ask_at: Option<Instant>,
    asks: u32,
    /// The count of the last picture the frame bus announced, when last looked.
    seen: Option<u32>,
    /// The textures given up on (not drawable here): not asked for again.
    given_up_on: Option<u32>,
}

impl GpuAsk {
    fn after(wait: Duration) -> Self {
        Self {
            reply: None,
            drawing: None,
            ask_at: Some(Instant::now() + wait),
            asks: 0,
            seen: None,
            given_up_on: None,
        }
    }

    /// Whether the service presents into textures other than `ours` (the ones open
    /// here, if any): its screen's size changed, it reconnected, or the pictures
    /// moved between the session's capture agent and the connection.
    ///
    /// A newer generation counts at once. An older or another one only once a new
    /// picture is presented in it: the frame bus keeps announcing the last picture,
    /// which may be from textures no longer used, and asking again for those would
    /// never end.
    fn outdated(&mut self, ours: Option<u32>, picture: Option<GpuPicture>) -> bool {
        let Some(picture) = picture else {
            return false;
        };
        let fresh = self.seen.is_some_and(|count| count != picture.count);
        self.seen = Some(picture.count);
        match ours {
            Some(ours) => picture.generation > ours || (picture.generation != ours && fresh),
            None => fresh && self.given_up_on != Some(picture.generation),
        }
    }
}

fn mouse_button(button: egui::PointerButton) -> MouseButton {
    match button {
        egui::PointerButton::Primary => MouseButton::Left,
        egui::PointerButton::Secondary => MouseButton::Right,
        egui::PointerButton::Middle => MouseButton::Middle,
        egui::PointerButton::Extra1 => MouseButton::X1,
        egui::PointerButton::Extra2 => MouseButton::X2,
    }
}

const SCANCODE_C: u16 = 0x2E;
const SCANCODE_X: u16 = 0x2D;
const SCANCODE_V: u16 = 0x2F;
const SCANCODE_INSERT: u16 = 0xE052;
const SCANCODE_DELETE: u16 = 0xE053;

/// The key behind a copy, cut or paste event the window made of a shortcut (see
/// egui-winit's `is_copy_command` and the like), with `modifiers` held.
fn clipboard_key(event: &egui::Event, modifiers: egui::Modifiers) -> Option<u16> {
    let ctrl_only = modifiers.command_only();
    Some(match event {
        egui::Event::Copy if ctrl_only => SCANCODE_C,
        egui::Event::Copy if modifiers.ctrl => SCANCODE_INSERT,
        egui::Event::Cut if ctrl_only => SCANCODE_X,
        egui::Event::Cut if modifiers.shift => SCANCODE_DELETE,
        egui::Event::Paste(_) | egui::Event::PasteImage(_) if ctrl_only => SCANCODE_V,
        egui::Event::Paste(_) | egui::Event::PasteImage(_) if modifiers.shift => SCANCODE_INSERT,
        // The keyboard's own Copy / Cut / Paste keys: the instance has none.
        _ => return None,
    })
}

/// Whether the window turns `scancode` with `modifiers` into a clipboard event
/// instead of a key press.
fn clipboard_shortcut(modifiers: egui::Modifiers, scancode: u16) -> bool {
    match scancode {
        SCANCODE_C | SCANCODE_X | SCANCODE_V => modifiers.command_only(),
        SCANCODE_INSERT => modifiers.ctrl || modifiers.shift,
        SCANCODE_DELETE => modifiers.shift,
        _ => false,
    }
}

/// Wheel units (120 a notch) for an egui wheel delta.
fn wheel_units(unit: egui::MouseWheelUnit, delta: f32) -> i16 {
    let notches = match unit {
        egui::MouseWheelUnit::Line => delta,
        // egui scrolls about 50 points a notch.
        egui::MouseWheelUnit::Point => delta / 50.0,
        egui::MouseWheelUnit::Page => delta * 3.0,
    };
    (notches * f32::from(WHEEL_NOTCH)).round() as i16
}

/// Set to `1` to skip the graphics card and draw with Windows' software renderer.
const SOFTWARE_RENDERER_ENV: &str = "NIM_SOFTWARE_RENDERER";
/// Passed to the copy started when the graphics card works again: it waits for
/// this process to exit instead of focusing its window.
const RELAUNCH_ARG: &str = "--relaunch";
/// How long the relaunched copy waits for the old one to exit.
const RELAUNCH_WAIT: Duration = Duration::from_secs(30);
/// How often to check whether the graphics card works again, while drawing without it.
const GPU_PROBE_EVERY: Duration = Duration::from_secs(30);
/// How long after opening an instance the window asks for its screen textures
/// (`Request::OpenGpuScreen`), and between tries; at most `GPU_SCREEN_ASKS` tries.
const GPU_SCREEN_ASK_AFTER: Duration = Duration::from_millis(300);
const GPU_SCREEN_RETRY: Duration = Duration::from_secs(2);
const GPU_SCREEN_ASKS: u32 = 5;
/// How long the service's textures may stay empty before the manager reads the
/// frame bus again.
const GPU_PICTURE_WAIT: Duration = Duration::from_secs(1);
/// How often to check again for room on the graphics card while its driver takes no
/// more programs.
const GPU_ROOM_POLL: Duration = Duration::from_secs(1);
/// Preview rate asked for while drawing with the software renderer.
const SOFTWARE_PREVIEW_FPS: u32 = 5;

fn software_forced() -> bool {
    std::env::var(SOFTWARE_RENDERER_ENV).is_ok_and(|v| v == "1")
}

fn main() -> eframe::Result {
    // First: it keeps no log, and needs neither the service nor the installed copy.
    #[cfg(windows)]
    if std::env::args().any(|a| a == uninstall::UNINSTALL_ARG) {
        uninstall::run();
        return Ok(());
    }
    #[cfg(windows)]
    if std::env::args().any(|a| a == update_window::SHOW_ARG) {
        update_window::show_in_sessions();
        return Ok(());
    }
    #[cfg(windows)]
    if std::env::args().any(|a| a == update_window::WINDOW_ARG) {
        update_window::run();
        return Ok(());
    }
    // A new log for each start; a browser window or a relaunch is part of one.
    service::init_logging(
        !std::env::args().any(|a| a == browser::BROWSER_ARG || a == RELAUNCH_ARG),
    );
    tracing::info!("manager starting, version {}", env!("CARGO_PKG_VERSION"));
    log_panics();
    log_pc();
    // A browser signed in to an instance's Roblox account (see `browser`).
    if std::env::args().any(|a| a == browser::BROWSER_ARG) {
        browser::run();
        return Ok(());
    }
    #[cfg(windows)]
    clipfiles::prune_stale();
    // The service answers only the installed manager: hand over to it.
    if !std::env::args().any(|a| a == RELAUNCH_ARG)
        && let Some(installed) = service::installed_manager_instead(None)
    {
        match open_installed(&installed) {
            Ok(()) => return Ok(()),
            Err(e) => tracing::warn!("cannot open the installed manager: {e}"),
        }
    }
    // Held across both attempts below.
    let lock = if std::env::args().any(|a| a == RELAUNCH_ARG) {
        service::single_instance_after_relaunch(MANAGER_LOCK, MANAGER_TITLE, RELAUNCH_WAIT)
    } else {
        service::single_instance(MANAGER_LOCK, MANAGER_TITLE)
    };
    let Some(_lock) = lock else {
        return Ok(());
    };

    // The software renderer only when asked for: falling back to it silently kept a
    // dozen cores busy drawing previews.
    let (renderer, wgpu_options) = if software_forced() {
        tracing::info!("{SOFTWARE_RENDERER_ENV}=1: drawing with the software renderer");
        ("software renderer", software_renderer())
    } else {
        ("graphics card", graphics_card())
    };
    // A place on the graphics card, held until the window's own device is made.
    let admission = if software_forced() {
        None
    } else {
        match wait_for_graphics_card() {
            Ok(admission) => admission,
            // The person stopped waiting.
            Err(()) => return Ok(()),
        }
    };
    let started = AtomicBool::new(false);
    match run(renderer, wgpu_options, &started, admission) {
        Ok(()) => Ok(()),
        // The window ran and then failed: starting it again would not help.
        Err(e) if started.load(Ordering::Relaxed) => {
            tracing::error!("manager stopped with an error: {e}");
            Err(e)
        }
        Err(e) => {
            // wgpu leaves out a card it cannot open, so ask Direct3D 11 why.
            let why = if software_forced() {
                String::new()
            } else {
                match nim_win::gpu_video::GpuDevice::new(None) {
                    Ok(device) => format!("\nDirect3D 11 opens {} now.", device.adapter),
                    Err(d3d) => format!("\nDirect3D 11: {d3d}"),
                }
            };
            tracing::error!("cannot start with the {renderer}: {e}{why}");
            // Plain words and one thing to do first; the cause, the
            // software-renderer switch and the log behind "details".
            nim_win::message_box::show_error_with_details(
                MANAGER_TITLE,
                if software_forced() {
                    "Nexus Instance Manager couldn't open its window.\n\n\
                     Restart the PC, then open the manager again."
                } else {
                    "Nexus Instance Manager couldn't open its window because it can't use the \
                     graphics card.\n\n\
                     Restart the graphics driver (press Win+Ctrl+Shift+B) or the PC, then open \
                     the manager again. If many instances or games are running, closing some \
                     can also help."
                },
                &format!(
                    "Cannot start with the {renderer}: {e}{why}\n\n\
                     To draw with Windows' software renderer instead (slow, and it keeps the \
                     processor busy), set the environment variable {SOFTWARE_RENDERER_ENV}=1.\n\n\
                     The manager's logs: %LOCALAPPDATA%\\nexus-instance-manager\\logs (nim-manager-….log)"
                ),
            );
            Err(e)
        }
    }
}

/// Opens the manager's window, drawing with `wgpu_options`. `started` is set once the
/// window is up, so a failure after that can be told apart from one at startup.
fn run(
    renderer: &str,
    wgpu_options: eframe::WgpuConfiguration,
    started: &AtomicBool,
    admission: Option<GpuAdmission>,
) -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(MANAGER_TITLE)
            .with_icon(logo::window_icon())
            .with_inner_size([1520.0, 980.0])
            // A fixed size, set on the first frame (`keep_size`): not dragged
            // bigger or smaller, and not maximised.
            .with_resizable(false)
            .with_maximize_button(false),
        wgpu_options,
        ..Default::default()
    };
    eframe::run_native(
        MANAGER_TITLE,
        options,
        Box::new(move |cc| {
            started.store(true, Ordering::Relaxed);
            // The window has its device: the place it was held by is not needed.
            drop(admission);
            match &cc.wgpu_render_state {
                Some(state) => tracing::info!(
                    "drawing with the {renderer}: {}",
                    eframe::egui_wgpu::adapter_info_summary(&state.adapter.get_info())
                ),
                None => tracing::info!("drawing with the {renderer}"),
            }
            let screen = cc.wgpu_render_state.as_ref().map(gpu::Screen::new);
            let software = cc
                .wgpu_render_state
                .as_ref()
                .is_some_and(|s| s.adapter.get_info().device_type == eframe::wgpu::DeviceType::Cpu);
            let window = setup::owner_window(cc);
            Ok(Box::new(Manager::new(
                &cc.egui_ctx,
                screen,
                software,
                window,
            )))
        }),
    )
}

/// Makes sure this process can use the graphics card before its window is made,
/// and keeps its place there (`Ok(Some)`). When the card's driver takes no more
/// programs (see `Admission::Full`), shows a notice and waits until it does: room
/// frees up when another program using the card exits, which is also how the
/// service gets instances whose sessions cannot draw going again. `Err` when the
/// person closes the notice; `Ok(None)` when the card fails another way, left for
/// wgpu to report.
fn wait_for_graphics_card() -> Result<Option<GpuAdmission>, ()> {
    let why = match admit() {
        Admission::Admitted(admission) => return Ok(Some(admission)),
        Admission::Failed(e) => {
            tracing::warn!("cannot open the graphics card: {e}");
            return Ok(None);
        }
        Admission::Full(why) => why,
    };
    tracing::warn!("the graphics card has no room for the manager now ({why}); waiting");
    let notice = nim_win::message_box::Notice::show(
        MANAGER_TITLE,
        "The graphics card is busy: too many programs are using it.\n\n\
         The manager opens by itself as soon as a place frees up. To free one sooner, close \
         a game, browser, chat app or recorder you don't need.\n\n\
         OK: keep waiting in the background.\n\
         Cancel: stop waiting and don't open the manager.",
    );
    let waiting = Instant::now();
    loop {
        if notice.dismissed() {
            tracing::info!("stopped waiting for room on the graphics card");
            return Err(());
        }
        thread::sleep(GPU_ROOM_POLL);
        match admit() {
            Admission::Full(_) => {}
            Admission::Admitted(admission) => {
                notice.close();
                tracing::info!("room on the graphics card after {:.0?}", waiting.elapsed());
                return Ok(Some(admission));
            }
            Admission::Failed(e) => {
                notice.close();
                tracing::warn!("cannot open the graphics card: {e}");
                return Ok(None);
            }
        }
    }
}

/// A graphics card the window could draw with.
struct Card {
    discrete: bool,
    /// High part, low part.
    luid: Option<(i32, u32)>,
}

/// A LUID as the log's list of this PC's GPUs writes it.
fn luid_text((high, low): (i32, u32)) -> String {
    format!("{high:08X}:{low:08X}")
}

/// Which of `cards` the window draws with: a discrete one first, then the one the
/// `service` uses, whose textures open on no other; then the first Windows lists.
/// One card can be there twice under two LUIDs: a virtual monitor (Jump Desktop)
/// adds one, listed after the card itself.
fn window_card(cards: &[Card], service: Option<(i32, u32)>) -> Option<usize> {
    let rank = |c: &Card| (c.discrete, c.luid.is_some() && c.luid == service);
    (0..cards.len()).rev().max_by_key(|&i| rank(&cards[i]))
}

/// Draws with the graphics card, through Direct3D 12 (which also lets the open
/// instance be drawn straight from the service's GPU textures).
fn graphics_card() -> eframe::WgpuConfiguration {
    use eframe::egui_wgpu::{WgpuSetup, WgpuSetupCreateNew};
    use eframe::wgpu;

    let mut setup = WgpuSetupCreateNew::without_display_handle();
    // Direct3D 12 only. egui-wgpu also adds OpenGL, and Vulkan comes with it too:
    // NVIDIA's OpenGL and Vulkan drivers are one DLL (nvoglv64.dll), which can
    // crash the whole process just by being set up.
    setup.instance_descriptor.backends = wgpu::Backends::DX12;
    setup.native_adapter_selector = Some(Arc::new(|adapters, surface| {
        let usable: Vec<&wgpu::Adapter> = adapters
            .iter()
            .filter(|a| {
                !matches!(
                    a.get_info().device_type,
                    wgpu::DeviceType::Cpu | wgpu::DeviceType::Other
                ) && surface.is_none_or(|s| a.is_surface_supported(s))
            })
            .collect();
        let cards: Vec<Card> = usable
            .iter()
            .map(|a| Card {
                discrete: a.get_info().device_type == wgpu::DeviceType::DiscreteGpu,
                luid: nim_win::gpu_import::adapter_luid(a),
            })
            .collect();
        let service = nim_win::gpu_import::service_gpu();
        tracing::info!(
            cards = ?cards.iter().map(|c| c.luid.map(luid_text)).collect::<Vec<_>>(),
            service = ?service.map(luid_text),
            "choosing the graphics card the window draws with"
        );
        window_card(&cards, service)
            .map(|i| usable[i].clone())
            .ok_or_else(|| "no graphics card found".to_owned())
    }));
    eframe::WgpuConfiguration {
        wgpu_setup: WgpuSetup::CreateNew(setup),
        ..Default::default()
    }
}

/// Draws with WARP, Direct3D 12's software rasterizer, which works when the graphics
/// card or its driver does not (for example after the device was lost).
fn software_renderer() -> eframe::WgpuConfiguration {
    use eframe::egui_wgpu::{WgpuSetup, WgpuSetupCreateNew};
    use eframe::wgpu;

    let mut setup = WgpuSetupCreateNew::without_display_handle();
    setup.instance_descriptor.backends = wgpu::Backends::DX12;
    setup.native_adapter_selector = Some(Arc::new(|adapters, _surface| {
        adapters
            .iter()
            .find(|a| a.get_info().device_type == wgpu::DeviceType::Cpu)
            .cloned()
            .ok_or_else(|| "no software renderer (WARP) found".to_owned())
    }));
    eframe::WgpuConfiguration {
        wgpu_setup: WgpuSetup::CreateNew(setup),
        ..Default::default()
    }
}

/// Whether a graphics card (not WARP) can create a device right now. The device
/// is dropped straight away.
fn hardware_works() -> bool {
    use eframe::wgpu;

    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    // As `graphics_card`: Direct3D 12 only.
    let backends = wgpu::Backends::DX12;
    desc.backends = backends;
    let instance = wgpu::Instance::new(desc);
    let adapters = block_on(instance.enumerate_adapters(backends));
    adapters
        .iter()
        .filter(|a| {
            !matches!(
                a.get_info().device_type,
                wgpu::DeviceType::Cpu | wgpu::DeviceType::Other
            )
        })
        .any(|a| block_on(a.request_device(&wgpu::DeviceDescriptor::default())).is_ok())
}

/// Waits for a future on this thread. wgpu's native futures are ready at once or
/// soon after, so polling is enough.
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// While drawing with the software renderer, checks every `GPU_PROBE_EVERY` whether
/// the graphics card works again, and sends once when it does.
fn watch_for_gpu(ctx: &egui::Context) -> Receiver<()> {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    let _ = thread::Builder::new()
        .name("gpu-probe".into())
        .spawn(move || {
            loop {
                thread::sleep(GPU_PROBE_EVERY);
                // A crash in the driver must not take the manager with it.
                let works = std::panic::catch_unwind(hardware_works).unwrap_or(false);
                if works {
                    tracing::info!("the graphics card works again");
                    let _ = tx.send(());
                    ctx.request_repaint();
                    return;
                }
            }
        });
    rx
}

/// Starts the installed manager in place of this copy, with this one's
/// arguments; it waits for this one to exit.
fn open_installed(installed: &std::path::Path) -> Result<(), String> {
    tracing::info!(
        "the service answers only {}: opening it",
        installed.display()
    );
    std::process::Command::new(installed)
        .args(std::env::args().skip(1))
        .arg(RELAUNCH_ARG)
        .spawn()
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Starts a new copy of the manager, which waits for this one to exit.
fn relaunch() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    std::process::Command::new(exe)
        .arg(RELAUNCH_ARG)
        .spawn()
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Writes panics to the manager's log too: the manager has no console to print them to.
/// Also lets go of the PC's cursor, which an open view may be holding on one spot
/// (`CursorLock`): a crash must not leave it stuck there.
fn log_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        nim_win::cursor::hold(None);
        tracing::error!("{info}");
        default(info);
    }));
}

/// Logs which Windows and GPUs this PC has, on a thread of its own: a graphics
/// driver that is slow to answer must not hold up the window.
fn log_pc() {
    #[cfg(windows)]
    let _ = thread::Builder::new().name("pc-summary".into()).spawn(|| {
        for line in nim_win::pc::summary() {
            tracing::info!("this PC: {line}");
        }
    });
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Tells the service the window no longer draws `name` from its GPU textures, so
/// it keeps the frame bus up to date again.
fn close_gpu_screen(name: &str) {
    let request = Request::CloseGpuScreen {
        name: name.to_owned(),
    };
    thread::spawn(move || {
        let _ = service::change(request);
    });
}

/// Asks for `name`'s screen textures and opens them when the service hands them
/// over (`gpu::Screen::open_gpu`); asks again when the service presents into new
/// ones. Without them, `name` is read from the frame bus, which the service keeps up
/// to date until it hears that they are open here (`Request::DrawGpuScreen`).
///
/// `open`: the open instance, which the service presents at every frame, so
/// textures still empty after `GPU_PICTURE_WAIT` are given up. A preview is
/// presented only when the screen changes: until then the frame bus shows it.
fn drive_gpu_screen(
    gpu: &mut gpu::Screen,
    name: &str,
    ask: &mut GpuAsk,
    reader: Option<&nim_win::framebus::Reader>,
    open: bool,
    ctx: &egui::Context,
) {
    if let Some(rx) = &ask.reply
        && let Ok(reply) = rx.try_recv()
    {
        ask.reply = None;
        match reply.map_err(OpenError::Failed).and_then(|screen| {
            let generation = screen.generation;
            gpu.open_gpu(name, screen).map(|()| generation)
        }) {
            Ok(generation) => {
                tracing::info!(
                    instance = name,
                    generation,
                    open,
                    "drawing the screen from the service's GPU textures"
                );
                let name = name.to_owned();
                ask.drawing = Some(spawn(ctx, move || {
                    service::draw_gpu_screen(name, generation)
                }));
            }
            // On another GPU they never open: no use asking again.
            Err(e) if ask.asks < GPU_SCREEN_ASKS && !matches!(e, OpenError::OtherGpu { .. }) => {
                tracing::debug!(instance = name, "no GPU screen yet: {e}");
                ask.ask_at = Some(Instant::now() + GPU_SCREEN_RETRY);
            }
            Err(e) => {
                tracing::info!(
                    instance = name,
                    "drawing the screen from shared memory: {e}"
                );
                ask.given_up_on = reader.and_then(|r| r.gpu_picture()).map(|p| p.generation);
                // The service may have handed them over.
                close_gpu_screen(name);
            }
        }
    }
    if let Some(rx) = &ask.drawing
        && let Ok(answer) = rx.try_recv()
    {
        ask.drawing = None;
        match answer {
            Ok(()) => gpu.gpu_presenting(name),
            Err(e) => {
                tracing::debug!(instance = name, "the service does not present: {e}");
                gpu.close_gpu(name);
                if ask.asks < GPU_SCREEN_ASKS {
                    ask.ask_at = Some(Instant::now() + GPU_SCREEN_RETRY);
                }
            }
        }
    }
    if open && ask.drawing.is_none() && gpu.gpu_stalled(name, GPU_PICTURE_WAIT) {
        tracing::warn!(
            instance = name,
            "no picture in the service's GPU textures after {GPU_PICTURE_WAIT:?}: \
             drawing the screen from shared memory"
        );
        ask.given_up_on = gpu.gpu_generation(name);
        gpu.close_gpu(name);
        // Not asked again while this instance stays open.
        ask.asks = GPU_SCREEN_ASKS;
        ask.ask_at = None;
        close_gpu_screen(name);
        return;
    }
    if ask.reply.is_none()
        && ask.drawing.is_none()
        && ask.ask_at.is_none()
        && let Some(reader) = reader
        && ask.outdated(gpu.gpu_generation(name), reader.gpu_picture())
    {
        ask.asks = 0;
        // Never sooner: each answer opens the textures again.
        ask.ask_at = Some(Instant::now() + GPU_SCREEN_ASK_AFTER);
    }
    if ask.reply.is_none()
        && let Some(at) = ask.ask_at
    {
        let now = Instant::now();
        if now < at {
            ctx.request_repaint_after(at - now);
            return;
        }
        ask.ask_at = None;
        ask.asks += 1;
        let name = name.to_owned();
        ask.reply = Some(spawn(ctx, move || service::open_gpu_screen(name)));
    }
}

/// The notice for an operation that ended; `label` says what it was doing
/// ("Starting demo-1").
fn finished_notice(label: &str, result: Result<Option<String>, String>) -> Notice {
    let what = lower_first(label);
    match result {
        Ok(None) => Notice::Info(format!("Finished {what}.")),
        Ok(Some(warning)) => Notice::Warning(format!("Finished {what}, with a warning: {warning}")),
        Err(e) => Notice::Error(format!("Couldn't finish {what}: {e}")),
    }
}

/// `text` with its first letter in lower case, unless it starts a name such
/// as "Roblox" (two capitals in a row, or a known proper noun).
fn lower_first(text: &str) -> String {
    let proper = ["Roblox", "NIM", "Nexus", "Windows"];
    if proper.iter().any(|p| text.starts_with(p)) {
        return text.to_owned();
    }
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Runs `job` on a background thread and repaints when it finishes.
fn spawn<T: Send + 'static>(
    ctx: &egui::Context,
    job: impl FnOnce() -> T + Send + 'static,
) -> Receiver<T> {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    thread::spawn(move || {
        let _ = tx.send(job());
        ctx.request_repaint();
    });
    rx
}

type Pending<T> = Receiver<Result<T, String>>;

/// Sends `requests` one after the other; the first error stops them.
fn send_all(requests: Vec<Request>) -> Result<Option<String>, String> {
    send_all_with(requests, service::change)
}

/// [`send_all`] through `send`. An instance that was added but does not start
/// is there all the same, so that is a warning.
fn send_all_with(
    requests: Vec<Request>,
    mut send: impl FnMut(Request) -> Result<Option<String>, String>,
) -> Result<Option<String>, String> {
    let mut warnings = Vec::new();
    let mut added = None;
    for request in requests {
        let starts_added = match &request {
            Request::AddInstance { name, .. } => {
                added = Some(name.clone());
                None
            }
            Request::StartInstance { name } if added.as_ref() == Some(name) => Some(name.clone()),
            _ => None,
        };
        match (send(request), starts_added) {
            (Ok(warning), _) => warnings.extend(warning),
            (Err(e), Some(name)) => warnings.push(format!(
                "{name} was added but could not be started: {e}. Start it from its page."
            )),
            (Err(e), None) => return Err(e),
        }
    }
    Ok((!warnings.is_empty()).then(|| warnings.join("; ")))
}

/// The instance `requests` start, stop or restart (with a screen size kept for
/// it), when that is all they do.
fn lifecycle_target(requests: &[Request]) -> Option<String> {
    let mut target: Option<&String> = None;
    let mut lifecycle = false;
    for request in requests {
        let name = match request {
            Request::StartInstance { name } | Request::StopInstance { name } => {
                lifecycle = true;
                name
            }
            Request::SetResolution { name, .. } => name,
            _ => return None,
        };
        if target.is_some_and(|t| t != name) {
            return None;
        }
        target = Some(name);
    }
    target.filter(|_| lifecycle).cloned()
}

enum Notice {
    Info(String),
    Warning(String),
    Error(String),
}

struct Manager {
    service: Result<ServiceInfo, String>,
    instances: Vec<InstanceStatus>,
    checks: Vec<HostCheck>,
    /// NIM's Remote Desktop patch (TermWrap), as the host checks came.
    rdp_patch: RdpPatchInfo,
    loaded: bool,
    refresh: Option<Pending<service::Snapshot>>,
    /// Tells the service what is shown, latest first.
    view_sender: view_sender::ViewSender,
    last_refresh: Instant,
    /// When the host checks were last asked for; `None`: ask with the next refresh.
    last_host_check: Option<Instant>,
    /// The Activity page.
    activity: ActivityPage,
    operation: Option<(String, Pending<Option<String>>)>,
    /// The last notice, shown in the corner.
    notice: Option<shell::Raised>,
    /// The section shown.
    section: shell::Section,
    /// The instance whose page is shown (`Section::Instance`), or was last.
    selected: Option<String>,
    /// The sidebar scrolls to the selected instance's row, once.
    reveal_selected: bool,
    /// The password of the selected instance, on its page.
    account: Option<passwords::PasswordsWindow>,
    /// The half of This PC shown.
    pc_view: pc::View,
    /// The instance list's filter.
    instance_filter: String,
    /// The Add instance window, while open.
    add_window: Option<add::AddWindow>,
    /// The setup wizard, while it is open or has something to come back to.
    setup: Option<setup::Wizard>,
    /// The wizard is open over the window. Closed, what it does goes on.
    setup_open: bool,
    /// Whether to open the wizard by itself was decided (after the first refresh).
    setup_decided: bool,
    /// The dialog asking before something that closes Roblox or can't be undone.
    confirm: Option<confirm::Confirm>,
    /// "Don't ask again" was ticked: starting, adding and reconnecting go ahead
    /// without asking (with a notice) until the manager closes.
    skip_session_confirm: bool,
    /// What to do once the running operation succeeds.
    followup: Option<safety::Followup>,
    /// Starts, stops and restarts under way, one per instance, alongside each
    /// other and any `operation`: (instance, label, reply).
    lifecycle: Vec<(String, String, Pending<Option<String>>)>,
    /// What was wrong with `manager.toml` when it was read, until dealt with.
    config_problem: Option<settings::LoadProblem>,
    /// New versions.
    updates: updates::Updates,
    /// Host checks the person resolved this run, by id; they no longer count.
    resolved_checks: HashSet<String>,
    /// The instances' Windows passwords, while open.
    passwords_window: Option<passwords::PasswordsWindow>,
    /// The dialog that joins a server, while open.
    join_server: Option<servers::JoinServer>,
    /// The dialog that takes an instance's custom screen size, while open.
    custom_size: Option<resolution::CustomSize>,
    grid: frames::Grid,
    input: input::InputSender,
    /// The PC's cursor, held for a game in the open instance.
    cursor_lock: cursor_lock::CursorLock,
    /// The latest preview of each running instance.
    pictures: HashMap<String, Shown>,
    settings: settings::Settings,
    focus: Option<Focus>,
    /// Draws the open instance's screen; `None` without the GPU renderer.
    screen: Option<gpu::Screen>,
    /// An instance about to open, waiting for the screenshot to blur behind it.
    opening: Option<(String, Instant)>,
    screenshot: Arc<Mutex<Option<Arc<egui::ColorImage>>>>,
    /// The live previews.
    live: LiveGrid,
    /// The fixed window size last asked for (`keep_size`).
    min_size: Option<egui::Vec2>,
    /// Live numbers over the open instance, when turned on.
    overlay: overlay::Overlay,
    /// The Settings page.
    settings_page: SettingsPage,
    /// CPU, memory and GPU of NIM and what it runs.
    resources: resources::ResourcesWindow,
    /// Drawing with the software renderer: previews are slowed.
    software: bool,
    /// Fires when the graphics card works again, while `software`.
    gpu_back: Option<Receiver<()>>,
    window_watch: window_watch::WindowWatch,
    /// How much of the window can be seen, as the service and the reader thread
    /// were last told.
    window_shown: WindowShown,
    redraw_cap: redraw_cap::RedrawCap,
}

/// The Activity page: the service's event history and the merged log.
struct ActivityPage {
    /// The half of it shown.
    view: activity::View,
    history: Option<Result<service::HistoryView, String>>,
    history_refresh: Option<Pending<service::HistoryView>>,
    last_history: Option<Instant>,
    /// Diagnostics being exported: where the zip is, once it is done.
    export: Option<Pending<std::path::PathBuf>>,
    /// The logs being copied to the clipboard.
    copy: Option<Pending<export::Copied>>,
    /// The Activity page's event filter.
    log: logs::Log,
}

/// The live previews of all instances: their pages, and what is read for them
/// and for an instance's own page.
struct LiveGrid {
    /// All instances shows the list instead of the previews.
    list: bool,
    /// The page of the live grid shown, from 0.
    page: usize,
    /// How many previews a page held when last laid out.
    per_page: usize,
    /// How many pages the live grid had when last drawn, and which previews
    /// (first and last, from 1) its page showed: for the pager in the header.
    grid_pages: usize,
    grid_shown: (usize, usize),
    /// The instances on that page; `None` until the grid is first laid out.
    visible: Option<Vec<String>>,
    /// The previews are made this much smaller than Full HD (`preview_divisor`),
    /// as the reader thread was last told.
    divisor: usize,
    /// The previews read, as the service and reader thread were last told
    /// (`Manager::reading`).
    reading: Option<Vec<String>>,
    /// The visible previews' shared frames, read straight to the GPU when not
    /// `cpu_shrink`.
    preview_frames: HashMap<String, frames::OpenFrame>,
    /// When each GPU preview was written by the service.
    preview_written: HashMap<String, i64>,
    /// The visible previews' screen textures, asked of the service, when not
    /// `cpu_shrink`.
    preview_gpu: HashMap<String, GpuAsk>,
    /// When the GPU previews are next read.
    preview_due: Instant,
}

/// The Settings page: the part shown, the Windows settings the service keeps, and
/// the edits not applied yet.
struct SettingsPage {
    category: settings_page::Category,
    /// The saved private servers being edited, while shown.
    servers: Option<servers::ServersEditor>,
    /// The Windows settings the service keeps, as last read; `None` until read.
    performance: Option<PerformanceState>,
    /// The session settings being edited on the Settings page, while it is shown.
    performance_draft: Option<PerformanceSettings>,
    /// The video devices being edited on the Settings page.
    video_draft: VideoDevices,
    /// A change being applied.
    performance_change: Option<Pending<PerformanceState>>,
    /// Roblox's frame cap being chosen on the Settings page, until applied.
    roblox_fps_draft: Option<u32>,
}

impl Manager {
    /// `window`: the window's handle, to tell whether it can be seen.
    fn new(
        ctx: &egui::Context,
        screen: Option<gpu::Screen>,
        software: bool,
        window: Option<isize>,
    ) -> Self {
        theme::install(ctx);
        let mut manager = Self {
            service: Err("Connecting to the NIM service…".into()),
            instances: Vec::new(),
            checks: Vec::new(),
            rdp_patch: RdpPatchInfo {
                version: "v0.7".into(),
                ..RdpPatchInfo::default()
            },
            loaded: false,
            refresh: None,
            view_sender: view_sender::ViewSender::start(),
            last_refresh: Instant::now(),
            last_host_check: None,
            operation: None,
            notice: None,
            section: shell::Section::Fleet,
            selected: None,
            reveal_selected: false,
            account: None,
            pc_view: pc::View::Usage,
            instance_filter: String::new(),
            add_window: None,
            setup: None,
            setup_open: false,
            setup_decided: false,
            confirm: None,
            skip_session_confirm: false,
            followup: None,
            lifecycle: Vec::new(),
            config_problem: None,
            updates: updates::Updates::default(),
            resolved_checks: HashSet::new(),
            passwords_window: None,
            join_server: None,
            custom_size: None,
            grid: {
                let ctx = ctx.clone();
                frames::Grid::start(move || ctx.request_repaint())
            },
            input: input::InputSender::start(),
            cursor_lock: cursor_lock::CursorLock::default(),
            pictures: HashMap::new(),
            settings: settings::Settings::default(),
            focus: None,
            screen,
            opening: None,
            screenshot: Arc::default(),
            min_size: None,
            overlay: overlay::Overlay::default(),
            resources: resources::ResourcesWindow::default(),
            software,
            gpu_back: (software && !software_forced()).then(|| watch_for_gpu(ctx)),
            window_watch: window_watch::WindowWatch::start(ctx, window),
            window_shown: WindowShown::default(),
            redraw_cap: redraw_cap::RedrawCap::default(),
            activity: ActivityPage {
                view: activity::View::Log,
                history: None,
                history_refresh: None,
                last_history: None,
                export: None,
                copy: None,
                log: logs::Log::default(),
            },
            live: LiveGrid {
                list: false,
                page: 0,
                per_page: 1,
                grid_pages: 1,
                grid_shown: (0, 0),
                visible: None,
                divisor: 0,
                reading: None,
                preview_frames: HashMap::new(),
                preview_written: HashMap::new(),
                preview_gpu: HashMap::new(),
                preview_due: Instant::now(),
            },
            settings_page: SettingsPage {
                category: settings_page::Category::Previews,
                servers: None,
                performance: None,
                performance_draft: None,
                video_draft: VideoDevices::default(),
                performance_change: None,
                roblox_fps_draft: None,
            },
        };
        let (settings, problem) = settings::Settings::load();
        manager.settings = settings;
        manager.config_problem = problem;
        manager.start_refresh(ctx);
        manager
    }

    /// The preview rate to ask for: the setting, or slower without the graphics card
    /// or while the window is behind another or cannot be seen. The saved setting is
    /// not changed.
    fn preview_fps(&self) -> u32 {
        let chosen = if self.software {
            self.settings.preview_fps.min(SOFTWARE_PREVIEW_FPS)
        } else {
            self.settings.preview_fps
        };
        window_watch::preview_fps(self.window_shown, chosen)
    }

    /// Changes the picture rates when what can be seen of the window changes.
    fn sync_window_shown(&mut self) {
        let shown = self.window_watch.now();
        if shown != self.window_shown {
            tracing::debug!(?shown, "the window's place changed");
            self.window_shown = shown;
            // New pictures at once, not after the slower rate's wait.
            self.live.preview_due = Instant::now();
            self.view_changed();
        }
    }

    /// Restarts the manager once the graphics card works again, so it draws with it.
    fn check_gpu_back(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.gpu_back else { return };
        if rx.try_recv().is_err() {
            return;
        }
        self.gpu_back = None;
        match relaunch() {
            Ok(()) => {
                tracing::info!("restarting the manager to draw with the graphics card");
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(e) => tracing::warn!("cannot restart the manager on the graphics card: {e}"),
        }
    }

    /// Whether `name`'s preview has a picture to show.
    fn has_preview(&self, name: &str) -> bool {
        if self.cpu_shrink() {
            self.pictures.contains_key(name)
        } else {
            self.screen
                .as_ref()
                .is_some_and(|g| g.shown(name).is_some())
        }
    }

    /// The previews to read: the ones on screen, or while previews are hidden
    /// only those with no picture yet, for one picture each to blur (0 fps after
    /// that). `None`: all running instances.
    fn reading(&self) -> Option<Vec<String>> {
        if !self.settings.hide_previews {
            return self.live.visible.clone();
        }
        Some(
            self.live
                .visible
                .iter()
                .flatten()
                .filter(|name| !self.has_preview(name))
                .cloned()
                .collect(),
        )
    }

    /// Tells the reader thread and the service when the previews to read change.
    fn sync_reading(&mut self) {
        let reading = self.reading();
        if reading != self.live.reading {
            self.live.reading = reading;
            self.view_changed();
        }
    }

    fn view_request(&self) -> Request {
        Request::SetView {
            preview_fps: self.preview_fps(),
            focused: self.focus.as_ref().map(|f| f.name.clone()),
            visible: self.reading(),
            open_fps: window_watch::open_fps(self.window_shown, self.settings.open_fps),
        }
    }

    fn start_refresh(&mut self, ctx: &egui::Context) {
        if self.refresh.is_none() {
            // Sent only if it changed: `view_changed` sends each change.
            self.view_sender.show(self.view_request());
            let with_checks = self
                .last_host_check
                .is_none_or(|at| at.elapsed() >= HOST_CHECK_EVERY);
            if with_checks {
                self.last_host_check = Some(Instant::now());
            }
            self.refresh = Some(spawn(ctx, move || service::snapshot(with_checks)));
            self.last_refresh = Instant::now();
        }
    }

    fn grid_view(&self) -> frames::GridView {
        // Nobody can see the window: it is not woken for pictures, and keeps the
        // last ones.
        if self.window_shown == WindowShown::Hidden {
            return frames::GridView {
                instances: Vec::new(),
                preview_fps: self.preview_fps(),
                preview_divisor: self.preview_divisor(),
                focused: None,
                cpu_shrink: self.cpu_shrink(),
            };
        }
        // Only the previews on the page shown are read, and the open instance.
        let mut instances = self.reading().unwrap_or_else(|| {
            self.instances
                .iter()
                .filter(|i| i.running)
                .map(|i| i.name.clone())
                .collect()
        });
        if let Some(focus) = &self.focus
            && !instances.contains(&focus.name)
        {
            instances.push(focus.name.clone());
        }
        frames::GridView {
            instances,
            preview_fps: self.preview_fps(),
            preview_divisor: self.preview_divisor(),
            focused: self.focus.as_ref().map(|f| f.name.clone()),
            cpu_shrink: self.cpu_shrink(),
        }
    }

    /// How much smaller than Full HD the previews are made: as chosen for the
    /// grid, or for the larger picture on an instance's own page.
    fn preview_divisor(&self) -> usize {
        if self.section == shell::Section::Instance {
            instance::PICTURE_DIVISOR
        } else {
            self.settings.preview_size.divisor()
        }
    }

    /// Previews are shrunk on the reader thread without a GPU renderer or on the
    /// software renderer (WARP); otherwise the window uploads each preview's frame
    /// and the GPU scales it.
    fn cpu_shrink(&self) -> bool {
        self.software || self.screen.is_none()
    }

    /// Uploads the visible previews' frames to the GPU, at most at the preview rate.
    fn sync_gpu_previews(&mut self, ctx: &egui::Context) {
        if self.cpu_shrink() {
            return;
        }
        let fps = self.preview_fps().max(1);
        let Some(gpu) = &mut self.screen else { return };
        let focused = self.focus.as_ref().map(|f| f.name.as_str());
        let wanted = self.live.visible.clone().unwrap_or_default();
        self.live
            .preview_frames
            .retain(|name, _| wanted.contains(name));
        self.live
            .preview_written
            .retain(|name, _| wanted.contains(name));
        gpu.keep(wanted.iter().map(String::as_str).chain(focused));
        // Hidden previews keep their last picture and read no more.
        let wanted: Vec<String> = if self.settings.hide_previews {
            wanted
                .into_iter()
                .filter(|name| gpu.shown(name).is_none())
                .collect()
        } else {
            wanted
        };
        if wanted.is_empty() {
            return;
        }
        let now = Instant::now();
        let interval = Duration::from_secs(1) / fps;
        // The frame thread wakes the window once per preview interval, on its own
        // clock: a wake a little early counts as on time, or each upload would
        // wait for a second repaint.
        if now + interval / 4 < self.live.preview_due {
            ctx.request_repaint_after(self.live.preview_due - now);
            return;
        }
        self.live.preview_due = now + interval;
        for name in wanted.iter().filter(|n| Some(n.as_str()) != focused) {
            let frame = self
                .live
                .preview_frames
                .entry(name.clone())
                .or_insert_with(|| frames::OpenFrame::new(name));
            if let Some(reader) = frame.reader()
                && let Some(info) = gpu.sync(name, reader)
            {
                self.live
                    .preview_written
                    .insert(name.clone(), info.written_at_ms);
            }
        }
    }

    /// Tells the reader thread and the service what is shown now.
    /// Asks for the open instance's screen textures and opens them, so it is drawn
    /// straight from the service's GPU (`gpu::Screen::open_gpu`); asks again when
    /// the service presents into new ones. Without them it is read from the frame
    /// bus.
    fn open_gpu_screen(&mut self, ctx: &egui::Context) {
        let cpu_shrink = self.cpu_shrink();
        let focused = self.focus.as_ref().map(|f| f.name.clone());
        // The previews read too, when the window scales them on the GPU.
        let reading = self.reading();
        let Some(gpu) = &mut self.screen else { return };
        let previews: Vec<String> = if cpu_shrink {
            Vec::new()
        } else {
            reading
                .unwrap_or_default()
                .into_iter()
                .filter(|n| Some(n) != focused.as_ref())
                .collect()
        };
        gpu.keep_gpu(focused.iter().chain(&previews).map(String::as_str));
        self.live
            .preview_gpu
            .retain(|name, _| previews.contains(name));
        if !gpu.can_open_gpu() || self.software {
            return;
        }
        if let Some(focus) = &mut self.focus {
            let reader = focus.frame.reader();
            drive_gpu_screen(gpu, &focus.name, &mut focus.gpu, reader, true, ctx);
        }
        for name in previews {
            let ask = self
                .live
                .preview_gpu
                .entry(name.clone())
                // After the service hears it is on screen.
                .or_insert_with(|| GpuAsk::after(GPU_SCREEN_ASK_AFTER));
            let reader = self
                .live
                .preview_frames
                .get_mut(&name)
                .and_then(frames::OpenFrame::reader);
            drive_gpu_screen(gpu, &name, ask, reader, false, ctx);
        }
    }

    fn view_changed(&self) {
        self.grid.show(self.grid_view());
        self.view_sender.show(self.view_request());
    }

    /// Opens `name` large once the window behind it has been captured.
    fn open(&mut self, ctx: &egui::Context, name: String) {
        *self.screenshot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let (slot, repaint) = (self.screenshot.clone(), ctx.clone());
        ctx.request_screenshot(move |image| {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(image);
            repaint.request_repaint();
        });
        self.opening = Some((name, Instant::now()));
        ctx.request_repaint_after(SCREENSHOT_WAIT);
    }

    fn close(&mut self) {
        if let Some(focus) = self.focus.take() {
            self.input.send(&focus.name, vec![InputEvent::ReleaseAll]);
            // Back on the grid page that holds the instance last shown, which may
            // not be the one it was opened from.
            let index = self.running().position(|n| n == focus.name);
            if let Some(index) = index {
                self.live.page = index / self.live.per_page.max(1);
            }
        }
        self.view_changed();
    }

    /// Moves `dragged` just before `target` (after it when `after`) everywhere
    /// instances are listed, and keeps that order for next time.
    fn reorder(&mut self, dragged: &str, target: &str, after: bool) {
        let names: Vec<String> = self.instances.iter().map(|i| i.name.clone()).collect();
        let Some(order) = order::moved(&names, dragged, target, after) else {
            return;
        };
        order::arrange(&mut self.instances, &order, |i| &i.name);
        self.settings.instance_order = order;
        self.settings.save();
    }

    /// The running instances' names, in the order the grid shows them.
    fn running(&self) -> impl Iterator<Item = &str> {
        self.instances
            .iter()
            .filter(|i| i.running)
            .map(|i| i.name.as_str())
    }

    /// The running instance one step from the open one, wrapping around at the
    /// ends; `None` when nothing else runs.
    fn neighbour(&self, forward: bool) -> Option<&str> {
        let focus = self.focus.as_ref()?;
        let count = self.running().count();
        let index = self.running().position(|n| n == focus.name)?;
        if count < 2 {
            return None;
        }
        self.running().nth(wrap_step(count, index, forward))
    }

    /// Shows the next (or previous) running instance in the open view. The blurred
    /// backdrop is kept: the grid behind is unchanged, and capturing the window
    /// again would cost a frame and a blur for nothing.
    fn step_focus(&mut self, forward: bool) {
        let Some(next) = self.neighbour(forward).map(str::to_owned) else {
            return;
        };
        let Some(old) = self.focus.take() else { return };
        self.input.send(&old.name, vec![InputEvent::ReleaseAll]);
        self.focus = Some(Focus::new(next, old.backdrop));
        self.view_changed();
    }

    /// Whether a keyboard shortcut of the window's own may act this frame: no text
    /// field or other widget has the keyboard, and no menu is open.
    fn shortcuts_free(ctx: &egui::Context) -> bool {
        ctx.memory(|m| m.focused().is_none()) && !egui::Popup::is_any_open(ctx)
    }

    /// Turns this frame's keyboard and mouse over the open instance's picture into
    /// input for it. While an instance is open the keyboard always goes to it: this
    /// runs before any widget, so no widget sees a key (Esc and the arrow keys go
    /// to the instance instead of closing the view or switching instances). The
    /// mouse goes to it over its picture.
    fn focus_input(&mut self, ctx: &egui::Context) {
        let Some(focus) = &mut self.focus else {
            self.cursor_lock.free();
            return;
        };
        let (Some(rect), Some(live)) = (focus.image_rect, &focus.live) else {
            self.cursor_lock.free();
            return;
        };
        let session = live.screen;
        let to_session = |pos: egui::Pos2| {
            let at = (pos - rect.min) / rect.size() * session;
            InputEvent::MouseMove {
                x: at.x.clamp(0.0, session.x - 1.0) as u16,
                y: at.y.clamp(0.0, session.y - 1.0) as u16,
            }
        };
        let (events, modifiers, hover) =
            ctx.input(|i| (i.events.clone(), i.modifiers, i.pointer.hover_pos()));
        // While a game there holds its pointer in place, the cursor stays in the
        // middle of the picture and the mouse's movement goes instead.
        let session_holds = self.input.pointer_held(&focus.name);
        let holding = self.cursor_lock.frame(ctx, session_holds, rect, &events);
        let mut out = Vec::new();
        if holding && let Some(movement) = self.cursor_lock.movement(&events) {
            out.push(movement);
        }
        // Switching to another window lets go of every key and button there; the
        // keyboard is the instance's again as soon as this window is back.
        let mut release = false;
        // Offer the PC's clipboard to the instance, ahead of `out`: only when a
        // paste is pressed while it is open, never by opening it alone.
        let mut offer = false;
        if events
            .iter()
            .any(|e| matches!(e, egui::Event::WindowFocused(true)))
        {
            focus.returning = true;
        }
        if focus.returning
            && events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Key { pressed: true, .. }
                        | egui::Event::PointerButton { pressed: true, .. }
                )
            })
        {
            focus.returning = false;
        }
        let held = &mut focus.held_on_return;
        if focus.returning {
            held.shift |= modifiers.shift;
            held.ctrl |= modifiers.ctrl;
            held.alt |= modifiers.alt;
        }
        let was_held = held.any();
        held.shift &= modifiers.shift;
        held.ctrl &= modifiers.ctrl;
        held.alt &= modifiers.alt;
        // Let go of what was held: from now on a modifier is pressed on purpose.
        if was_held && !held.any() {
            focus.returning = false;
        }
        let modifiers = egui::Modifiers {
            shift: modifiers.shift && !held.shift,
            ctrl: modifiers.ctrl && !held.ctrl,
            alt: modifiers.alt && !held.alt,
            ..modifiers
        };
        for (now, before, scancode) in [
            (modifiers.shift, focus.sent_modifiers.shift, LEFT_SHIFT),
            (modifiers.ctrl, focus.sent_modifiers.ctrl, LEFT_CTRL),
            (modifiers.alt, focus.sent_modifiers.alt, LEFT_ALT),
        ] {
            if now != before {
                out.push(InputEvent::Key {
                    scancode,
                    down: now,
                });
            }
        }
        focus.sent_modifiers = modifiers;
        for event in &events {
            match event {
                egui::Event::PointerMoved(pos)
                    if !holding && (rect.contains(*pos) || !focus.buttons_down.is_empty()) =>
                {
                    out.push(to_session(*pos));
                }
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    ..
                } => {
                    let button = mouse_button(*button);
                    if *pressed && (holding || rect.contains(*pos)) {
                        // Held, the press is wherever the game holds its pointer.
                        if !holding {
                            out.push(to_session(*pos));
                        }
                        out.push(InputEvent::MouseButton { button, down: true });
                        focus.buttons_down.push(button);
                    } else if !*pressed && focus.buttons_down.contains(&button) {
                        out.push(InputEvent::MouseButton {
                            button,
                            down: false,
                        });
                        focus.buttons_down.retain(|b| *b != button);
                    }
                }
                egui::Event::MouseWheel { unit, delta, .. }
                    if hover.is_some_and(|p| rect.contains(p)) =>
                {
                    let units = wheel_units(*unit, delta.y);
                    if units != 0 {
                        out.push(InputEvent::Wheel {
                            vertical: true,
                            units,
                        });
                    }
                }
                egui::Event::Key {
                    key,
                    physical_key,
                    pressed,
                    modifiers: held,
                    ..
                } => {
                    // The clipboard shortcut's key comes up with the key that made
                    // it (which may sit elsewhere on another keyboard layout).
                    let shortcut = if *pressed {
                        None
                    } else {
                        focus.clipboard_down.take()
                    };
                    if let Some(down) = shortcut {
                        out.push(InputEvent::Key {
                            scancode: down,
                            down: false,
                        });
                    }
                    if let Some(scancode) = keys::scancode(physical_key.unwrap_or(*key)) {
                        // A clipboard shortcut with nothing to paste comes with no
                        // event at all: its press shows only as this release.
                        if !*pressed && shortcut.is_none() && clipboard_shortcut(*held, scancode) {
                            // Files on the clipboard (no text) come this way too.
                            offer = true;
                            out.push(InputEvent::Key {
                                scancode,
                                down: true,
                            });
                        }
                        out.push(InputEvent::Key {
                            scancode,
                            down: *pressed,
                        });
                    }
                }
                // The window turns Ctrl+C / Ctrl+X / Ctrl+V (and Ctrl+Insert,
                // Shift+Insert, Shift+Delete) into these, with no key press, so
                // the instance would see Ctrl alone. Press the key there (again,
                // when held: the keyboard repeats it), until it is released
                // here; the modifiers are already down. A press and release at
                // once is too short for programs that look at the keyboard each
                // frame, such as Roblox.
                egui::Event::Copy
                | egui::Event::Cut
                | egui::Event::Paste(_)
                | egui::Event::PasteImage(_) => {
                    if let Some(scancode) = clipboard_key(event, modifiers) {
                        if let Some(other) = focus.clipboard_down.filter(|d| *d != scancode) {
                            out.push(InputEvent::Key {
                                scancode: other,
                                down: false,
                            });
                        }
                        // What the PC copied since, read again with its line ends.
                        offer |=
                            matches!(event, egui::Event::Paste(_) | egui::Event::PasteImage(_));
                        out.push(InputEvent::Key {
                            scancode,
                            down: true,
                        });
                        focus.clipboard_down = Some(scancode);
                    }
                }
                egui::Event::WindowFocused(false) => release = true,
                _ => {}
            }
        }
        // Caps Lock and the other lock keys make no event of their own here: their
        // state goes ahead of the first press it matters to.
        if let Some(at) = out
            .iter()
            .position(|e| matches!(e, InputEvent::Key { down: true, .. }))
        {
            out.insert(at, InputEvent::LockKeys(nim_win::keyboard::lock_keys()));
        }
        if release {
            out.push(InputEvent::ReleaseAll);
            focus.sent_modifiers = egui::Modifiers::NONE;
            focus.buttons_down.clear();
            focus.clipboard_down = None;
        }
        ctx.input_mut(|i| {
            i.events.retain(|e| {
                !matches!(
                    e,
                    egui::Event::Key { .. }
                        | egui::Event::Text(_)
                        | egui::Event::Copy
                        | egui::Event::Cut
                        | egui::Event::Paste(_)
                        | egui::Event::PasteImage(_)
                )
            });
        });
        ctx.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
        let name = focus.name.clone();
        if offer {
            self.input.offer_clipboard(&name);
        }
        self.input.send(&name, out);
    }

    fn start_history(&mut self, ctx: &egui::Context) {
        if self.activity.history_refresh.is_none() {
            self.activity.history_refresh = Some(spawn(ctx, service::history));
            self.activity.last_history = Some(Instant::now());
        }
    }

    fn notify(&mut self, notice: Notice) {
        self.notice = Some(shell::Raised {
            notice,
            at: Instant::now(),
        });
    }

    /// Opens a browser signed in to `name`'s Roblox account (see `browser`), or
    /// with `page`, a server's, joins that server through a hidden one. Refused, with a notice, while another
    /// operation runs.
    fn open_browser(&mut self, ctx: &egui::Context, name: String, page: Option<String>) {
        if let Some((running, _)) = &self.operation {
            self.notify(Notice::Warning(format!(
                "Wait for “{running}” to finish, then try again."
            )));
            return;
        }
        self.notice = None;
        self.operation = Some((
            match page {
                Some(_) => format!("Joining a server on the main desktop with {name}"),
                None => format!("Opening a browser for {name}"),
            },
            spawn(ctx, move || browser::open(name, page)),
        ));
    }

    /// Sends `requests` to the service one after the other, as one operation
    /// shown as `label`; the first error stops it. Refused, with a notice, while
    /// another operation runs, so a double click cannot send anything twice.
    /// Starting, stopping or restarting one instance is not such an operation:
    /// several instances can do it at once, and only that instance waits.
    fn run_operation(
        &mut self,
        ctx: &egui::Context,
        label: String,
        requests: Vec<Request>,
    ) -> bool {
        if let Some(name) = lifecycle_target(&requests) {
            if let Some((_, running, _)) = self.lifecycle.iter().find(|(n, _, _)| *n == name) {
                self.notify(Notice::Warning(format!(
                    "Wait for “{running}” to finish, then try again."
                )));
                return false;
            }
            self.lifecycle
                .push((name, label, spawn(ctx, move || send_all(requests))));
            return true;
        }
        if let Some((running, _)) = &self.operation {
            self.notify(Notice::Warning(format!(
                "Wait for “{running}” to finish, then try again."
            )));
            return false;
        }
        self.notice = None;
        self.operation = Some((label, spawn(ctx, move || send_all(requests))));
        true
    }

    /// Whether `name` is being started, stopped or restarted, by this manager
    /// or (as the service reports it) anyone else.
    pub(crate) fn instance_busy(&self, name: &str) -> bool {
        self.lifecycle.iter().any(|(n, _, _)| n == name)
            || self
                .instances
                .iter()
                .any(|i| i.name == name && i.activity.is_some())
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.refresh
            && let Ok(result) = rx.try_recv()
        {
            self.refresh = None;
            self.loaded = true;
            match result {
                Ok(snapshot) => {
                    self.service = Ok(snapshot.info);
                    self.instances = snapshot.instances;
                    order::arrange(&mut self.instances, &self.settings.instance_order, |i| {
                        &i.name
                    });
                    if let Some(checks) = snapshot.checks {
                        self.checks = checks;
                    }
                    if let Some(rdp_patch) = snapshot.rdp_patch {
                        self.rdp_patch = rdp_patch;
                    }
                    if snapshot.update.is_some() {
                        self.updates.status = snapshot.update;
                    }
                    if self.settings_page.performance_change.is_none() {
                        self.settings_page.performance = snapshot.performance;
                    }
                    let running: Vec<String> = self
                        .instances
                        .iter()
                        .filter(|i| i.running)
                        .map(|i| i.name.clone())
                        .collect();
                    self.pictures.retain(|name, _| running.contains(name));
                    if self
                        .focus
                        .as_ref()
                        .is_some_and(|f| !running.contains(&f.name))
                    {
                        self.focus = None;
                    }
                    self.grid.show(self.grid_view());
                }
                Err(e) => {
                    // Installed while this copy ran (the setup wizard): the
                    // service now answers only the installed manager.
                    static HANDED_OVER: AtomicBool = AtomicBool::new(false);
                    if !HANDED_OVER.load(Ordering::Relaxed)
                        && let Some(installed) = service::installed_manager_instead(Some(&e))
                    {
                        HANDED_OVER.store(true, Ordering::Relaxed);
                        match open_installed(&installed) {
                            Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                            Err(e) => tracing::warn!("cannot open the installed manager: {e}"),
                        }
                    }
                    self.service = Err(e);
                    // Asked again with the first answer after this.
                    self.last_host_check = None;
                }
            }
            self.decide_setup(ctx);
        }
        let pictures = self.grid.take();
        let upload = tracing::trace_span!("upload pictures", count = pictures.len());
        let _upload = upload.enter();
        self.open_gpu_screen(ctx);
        let syncing = Instant::now();
        if let (Some(focus), Some(gpu)) = (&mut self.focus, &mut self.screen) {
            let synced = focus
                .frame
                .reader()
                .and_then(|reader| gpu.sync(&focus.name, reader));
            if let Some(info) = synced {
                self.overlay.uploaded(syncing.elapsed());
                let screen = egui::vec2(info.width as f32, info.height as f32);
                let live = focus.live.get_or_insert_with(|| Live {
                    screen,
                    written_at_ms: info.written_at_ms,
                    rate: rate::Rate::default(),
                });
                live.screen = screen;
                live.written_at_ms = info.written_at_ms;
                live.rate.add(Instant::now(), now_ms() - info.written_at_ms);
            } else if focus.live.is_none()
                && let Some(info) = gpu.shown(&focus.name)
            {
                // Its preview already uploaded the newest picture into the texture
                // the open view draws from, so `sync` finds nothing new; a screen
                // that stopped changing would otherwise wait for a picture forever.
                focus.live = Some(Live {
                    screen: egui::vec2(info.width as f32, info.height as f32),
                    written_at_ms: info.written_at_ms,
                    rate: rate::Rate::default(),
                });
            }
        }
        self.sync_gpu_previews(ctx);
        if self.settings.developer_overlay
            && let Some(focus) = &self.focus
        {
            self.overlay.window_frame();
            self.overlay.poll(&focus.name, |name| {
                spawn(ctx, move || service::link_stats(name))
            });
        }
        for picture in pictures {
            let screen = pixels(picture.screen);
            let size = picture.size;
            let image = egui::ColorImage::from_rgba_premultiplied(size, &picture.rgba);
            if let Some(shown) = self.pictures.get_mut(&picture.instance) {
                shown
                    .texture
                    .set(image.clone(), egui::TextureOptions::NEAREST);
                shown.image = image;
                shown.blurred = None;
                shown.size = pixels(size);
                shown.screen = screen;
                shown.written_at_ms = picture.written_at_ms;
                continue;
            }
            let shown = Shown {
                texture: ctx.load_texture(
                    format!("live-{}", picture.instance),
                    image.clone(),
                    egui::TextureOptions::NEAREST,
                ),
                image,
                blurred: None,
                size: pixels(size),
                screen,
                written_at_ms: picture.written_at_ms,
            };
            self.pictures.insert(picture.instance, shown);
        }
        if self.settings.hide_previews {
            for (name, shown) in &mut self.pictures {
                if shown.blurred.is_none() {
                    shown.blurred = Some(ctx.load_texture(
                        format!("hidden-{name}"),
                        hidden_preview(&shown.image),
                        egui::TextureOptions::LINEAR,
                    ));
                }
            }
        }
        if let Some((name, asked)) = &self.opening {
            let screenshot = self
                .screenshot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if screenshot.is_some() || asked.elapsed() >= SCREENSHOT_WAIT {
                let backdrop = screenshot.map(|image| {
                    ctx.load_texture("backdrop", blurred(&image), egui::TextureOptions::LINEAR)
                });
                self.focus = Some(Focus::new(name.clone(), backdrop));
                self.opening = None;
                self.view_changed();
            }
        }
        if let Some(rx) = &self.settings_page.performance_change
            && let Ok(result) = rx.try_recv()
        {
            let running = self.instances.iter().filter(|i| i.running).count();
            let notice = match result {
                Ok(state) => {
                    let notice = if !state.problems.is_empty() {
                        Notice::Warning(format!("Performance: {}", state.problems.join("; ")))
                    } else if running == 0 {
                        Notice::Info("Performance settings applied.".into())
                    } else {
                        Notice::Info(
                            "Performance settings applied; running instances reconnect to use them."
                                .into(),
                        )
                    };
                    self.settings_page.performance = Some(state);
                    notice
                }
                Err(e) => Notice::Error(format!("Performance: {e}")),
            };
            self.notify(notice);
            self.settings_page.performance_change = None;
        }
        if let Some((label, rx)) = &self.operation
            && let Ok(result) = rx.try_recv()
        {
            let succeeded = result.is_ok();
            let notice = finished_notice(label, result);
            self.notify(notice);
            self.operation = None;
            self.follow_up(succeeded);
            self.refresh = None;
            self.last_host_check = None;
            self.start_refresh(ctx);
            self.activity.last_history = None;
        }
        let mut finished = Vec::new();
        self.lifecycle.retain(|(_, label, rx)| match rx.try_recv() {
            Ok(result) => {
                finished.push(finished_notice(label, result));
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => true,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => false,
        });
        if !finished.is_empty() {
            for notice in finished {
                self.notify(notice);
            }
            self.refresh = None;
            self.last_host_check = None;
            self.start_refresh(ctx);
            self.activity.last_history = None;
        }
        if self.last_refresh.elapsed() >= REFRESH_EVERY {
            self.start_refresh(ctx);
        }
        if let Some(rx) = &self.activity.history_refresh
            && let Ok(result) = rx.try_recv()
        {
            self.activity.history_refresh = None;
            if let Ok(view) = &result {
                self.activity.log.add_history(&view.events);
            }
            self.activity.history = Some(result);
        }
        self.finish_export();
        self.finish_copy_logs();
        self.activity.log.pump();
        let history_due = self
            .activity
            .last_history
            .is_none_or(|at| at.elapsed() >= HISTORY_EVERY);
        if history_due && self.service.is_ok() {
            self.start_history(ctx);
        }
        ctx.request_repaint_after(REFRESH_EVERY);
    }

    /// Opens `name` full size, as clicking its preview does, unless another
    /// instance is open or opening: after joining a server there, to play.
    fn open_to_play(&mut self, ctx: &egui::Context, name: String) {
        if self.focus.is_none() && self.opening.is_none() {
            self.open(ctx, name);
        }
    }

    /// The custom screen size dialog, while open.
    fn custom_size_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.custom_size else {
            return;
        };
        let name = dialog.instance.clone();
        if !self.instances.iter().any(|i| i.name == name) {
            self.custom_size = None;
            return;
        }
        match dialog.show(ctx) {
            resolution::Outcome::Open => {}
            resolution::Outcome::Closed => self.custom_size = None,
            resolution::Outcome::Chosen(resolution) => {
                self.custom_size = None;
                self.change_resolution(ctx, name, resolution);
            }
        }
    }

    /// The Join a server dialog, while open.
    fn join_server_dialog(&mut self, ctx: &egui::Context) {
        if let Some(dialog) = &mut self.join_server {
            let instance = self.instances.iter().find(|i| i.name == dialog.instance);
            match dialog.show(ctx, &mut self.settings, instance) {
                servers::JoinOutcome::Open => {}
                servers::JoinOutcome::Closed => self.join_server = None,
                servers::JoinOutcome::OnDesktop { instance, page } => {
                    self.join_server = None;
                    // The server's page starts Roblox, as in any browser: here
                    // hidden, and as the instance's Roblox account.
                    self.open_browser(ctx, instance, Some(page));
                }
                servers::JoinOutcome::Join {
                    instance,
                    server,
                    link,
                } => {
                    self.join_server = None;
                    // Opens Roblox in the instance's own session: no new session.
                    self.perform(
                        ctx,
                        confirm::Action::Operation {
                            label: format!(
                                "Joining {} in {instance}",
                                server.as_deref().unwrap_or("a private server")
                            ),
                            requests: vec![Request::JoinServer {
                                name: instance.clone(),
                                link,
                            }],
                            open_after: Some(instance),
                            forget: None,
                        },
                    );
                }
            }
        }
    }

    /// The Passwords window, while open.
    fn passwords_window(&mut self, ctx: &egui::Context) {
        if let Some(window) = &mut self.passwords_window
            && matches!(
                window.show(ctx, &self.instances),
                passwords::Outcome::Closed
            )
        {
            self.passwords_window = None;
        }
    }

    /// The Add instance window, while open.
    fn add_window(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let Some(window) = &mut self.add_window else {
            return;
        };
        let existing: Vec<String> = self.instances.iter().map(|i| i.name.clone()).collect();
        match window.show(ctx, frame, &existing) {
            add::Outcome::Open => {}
            add::Outcome::Closed => self.add_window = None,
            add::Outcome::Confirm { name, signs_in } => {
                let when = if signs_in {
                    " as soon as Roblox has signed in"
                } else {
                    ""
                };
                self.guard_new_session(
                    ctx,
                    format!("Add {name}?"),
                    format!(
                        "Adding {name} makes its Windows account and starts its session{when}."
                    ),
                    "Add anyway",
                    confirm::Action::AddProceed,
                    None,
                );
            }
            add::Outcome::Add { name, requests } => {
                self.add_window = None;
                self.run_operation(ctx, format!("Adding {name}"), requests);
            }
            add::Outcome::Added { name, warning } => {
                self.add_window = None;
                self.notify(match warning {
                    None => Notice::Info(format!(
                        "Added {name}. Its session is starting; Roblox installs there next."
                    )),
                    Some(warning) => {
                        Notice::Warning(format!("Added {name}, with a warning: {warning}"))
                    }
                });
                self.refresh = None;
                self.start_refresh(ctx);
                self.activity.last_history = None;
            }
        }
    }

    /// After the first answer (or failure) from the service: shows the setup
    /// wizard when the service is not installed, or when there are no instances
    /// and setup was never finished or put off.
    fn decide_setup(&mut self, ctx: &egui::Context) {
        if self.setup_decided {
            return;
        }
        self.setup_decided = true;
        if let Some(wizard) = setup::Wizard::from_args(ctx) {
            self.open_setup(ctx, wizard);
            return;
        }
        let open = match &self.service {
            // An unzipped update copy the service refuses: the wizard's service
            // step offers "Use this copy", which installs it over the old one.
            Err(e) => {
                setup::service_installed() == Some(false)
                    || (e.contains(nim_core::UNTRUSTED_CLIENT) && service::is_update_copy())
            }
            Ok(_) => self.instances.is_empty() && !self.settings.setup_done,
        };
        if open && self.add_window.is_none() {
            self.open_setup(ctx, setup::Wizard::open(ctx));
        }
    }

    /// The setup wizard: over the window while it is open. Closed, what is under way
    /// goes on, and it is put away once there is nothing to come back to. Roblox's
    /// sign-in page is hidden then, and under a dialog or a menu.
    fn setup_window(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let clear = self.nothing_over_setup() && !egui::Popup::is_any_open(ctx);
        let Some(wizard) = &mut self.setup else {
            self.setup_open = false;
            return;
        };
        let outcome = if self.setup_open {
            let state = setup::State {
                service: &self.service,
                loaded: self.loaded,
                instances: &self.instances,
                checks: &self.checks,
                wrapper: self.rdp_patch.wrapper.as_deref(),
                first_run: !self.settings.setup_done,
            };
            let outcome = wizard.show(ctx, frame, &state);
            wizard.show_login(clear);
            outcome
        } else {
            let outcome = wizard.behind(ctx);
            if !wizard.keeps() {
                self.setup = None;
            }
            self.put_setup_off();
            outcome
        };
        self.setup_outcome(ctx, outcome);
    }

    /// Setup was finished or left: the manager no longer opens on it by itself.
    fn put_setup_off(&mut self) {
        if !self.settings.setup_done {
            self.settings.setup_done = true;
            self.settings.save();
        }
    }

    /// Carries out what the wizard asked for.
    fn setup_outcome(&mut self, ctx: &egui::Context, outcome: setup::Outcome) {
        match outcome {
            setup::Outcome::Open => {}
            setup::Outcome::Refresh => {
                self.refresh = None;
                self.last_host_check = None;
                self.start_refresh(ctx);
                self.activity.last_history = None;
            }
            setup::Outcome::Act(act) => self.act_on(ctx, act),
            setup::Outcome::Confirm(ask) => {
                let service = matches!(ask, setup::Ask::Service { .. });
                let (title, what, label) = match ask {
                    setup::Ask::Create { count } => (
                        if count == 1 {
                            "Create 1 instance?".to_owned()
                        } else {
                            format!("Create {count} instances?")
                        },
                        "Each instance gets a Windows session of its own, started as soon as \
                         it is created."
                            .to_owned(),
                        "Create anyway",
                    ),
                    setup::Ask::Service { action } => (
                        format!("{action}?"),
                        "The service restarts, and the instances you already have reconnect."
                            .to_owned(),
                        "Go ahead",
                    ),
                };
                // Only instances that exist reconnect when the service restarts.
                let reconnects = !service || self.instances.iter().any(|i| i.running);
                if reconnects {
                    self.guard_new_session(
                        ctx,
                        title,
                        what,
                        label,
                        confirm::Action::WizardProceed,
                        None,
                    );
                } else {
                    self.perform(ctx, confirm::Action::WizardProceed);
                }
            }
            setup::Outcome::Hide => {
                self.setup_open = false;
                if let Some(wizard) = &mut self.setup {
                    wizard.show_login(false);
                    if wizard.running() {
                        self.notify(Notice::Info(
                            "Setup goes on in the background. Click Settings to go back to it."
                                .to_owned(),
                        ));
                    }
                }
            }
            setup::Outcome::Close => {
                self.setup = None;
                self.setup_open = false;
                self.put_setup_off();
                self.refresh = None;
                self.start_refresh(ctx);
                self.go_to(shell::Section::Fleet);
            }
        }
    }

    /// Reads previews of `visible` only, when that changes.
    fn show_only(&mut self, visible: Vec<String>) {
        let divisor = self.preview_divisor();
        if self.live.visible.as_ref() != Some(&visible) || self.live.divisor != divisor {
            self.live.visible = Some(visible);
            self.live.divisor = divisor;
            self.view_changed();
        }
    }

    /// Holds the window at its one fixed size (`window_size`), but never bigger
    /// than the screen it is on (less room for the taskbar and the title bar): on
    /// a small laptop screen the grid shows fewer previews instead. Set again only
    /// if the screen's scale changes.
    fn keep_size(&mut self, ctx: &egui::Context) {
        let size = window_size(ctx.pixels_per_point());
        // What the screen leaves; egui does not know the taskbar, so keep some
        // room for it and the window's title bar.
        const FLOOR: egui::Vec2 = egui::vec2(640.0, 480.0);
        let size = match ctx.input(|i| i.viewport().monitor_size) {
            Some(monitor) if monitor.x > 0.0 && monitor.y > 0.0 => size
                .min((monitor - egui::vec2(16.0, 96.0)).max(FLOOR))
                .floor(),
            _ => size,
        };
        if self.min_size != Some(size) {
            self.min_size = Some(size);
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(size));
            ctx.send_viewport_cmd(egui::ViewportCommand::MaxInnerSize(size));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
        }
    }

    /// The open instance, large, over a blurred copy of the window.
    fn focus_view(&mut self, ctx: &egui::Context) {
        // Every key goes to the instance (`focus_input`), so the view is closed
        // and stepped through with the mouse only.
        let ppp = ctx.pixels_per_point();
        let screen = ctx.content_rect();
        let room = focus_room(screen.size());
        let previous = self.neighbour(false).map(str::to_owned);
        let next = self.neighbour(true).map(str::to_owned);
        let position = self.focus.as_ref().and_then(|f| {
            let index = self.running().position(|n| n == f.name)?;
            Some(format!("{} of {}", index + 1, self.running().count()))
        });
        // The pixel size to show the instance at: its whole screen if it fits,
        // otherwise as much as fits. The GPU scales the screen to it.
        let Some(focus) = &self.focus else {
            return;
        };
        let session = match &focus.live {
            Some(live) => live.screen,
            None => self
                .instances
                .iter()
                .find(|i| i.name == focus.name)
                .map_or(egui::vec2(1920.0, 1080.0), |i| {
                    egui::vec2(i.resolution.width.into(), i.resolution.height.into())
                }),
        };
        let target_size = fit(session, room * ppp).floor();
        if let Some(backdrop) = &focus.backdrop {
            ctx.layer_painter(egui::LayerId::new(
                egui::Order::Middle,
                egui::Id::unique("focus-backdrop"),
            ))
            .image(backdrop.id(), screen, UV, egui::Color32::WHITE);
        }
        let instance = self.instances.iter().find(|i| i.name == focus.name);
        let resolution = instance.map(|i| i.resolution.label()).unwrap_or_default();
        let dim = if focus.backdrop.is_some() { 70 } else { 160 };
        let mut close = false;
        let mut open_browser = false;
        let mut details = false;
        let browser_busy = self.operation.is_some();
        let mut step = None;
        let mut image_rect = None;
        let mut overlay_on = self.settings.developer_overlay;
        let picture = target_size / ppp;
        // The panel is as wide as the picture, or as its heading needs.
        let width = picture.x.max(FOCUS_MIN_WIDTH.min(room.x));
        let modal = egui::Modal::new(egui::Id::unique("focus"))
            .frame(theme::dialog_frame(theme::FOCUS_MARGIN))
            .backdrop_color(egui::Color32::from_black_alpha(dim))
            .show(ctx, |ui| {
                ui.set_width(width);
                ui.horizontal(|ui| {
                    ui.set_min_height(theme::CONTROL_HEIGHT);
                    ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if kit::icon_button(ui, kit::Icon::Close, "Close").clicked() {
                            close = true;
                        }
                        // Hidden when nothing else runs.
                        for (neighbour, forward, icon, what) in [
                            (&next, true, kit::Icon::ChevronRight, "Next"),
                            (&previous, false, kit::Icon::ChevronLeft, "Previous"),
                        ] {
                            if let Some(neighbour) = neighbour
                                && kit::icon_button(ui, icon, &format!("{what}: {neighbour}"))
                                    .clicked()
                            {
                                step = Some(forward);
                            }
                        }
                        if ui
                            .add(
                                egui::Button::selectable(
                                    overlay_on,
                                    egui::RichText::new("Overlay").color(if overlay_on {
                                        theme::TEXT
                                    } else {
                                        theme::TEXT_MUTED
                                    }),
                                )
                                .min_size(egui::vec2(0.0, theme::CONTROL_HEIGHT)),
                            )
                            .on_hover_text(
                                "Developer overlay: live numbers about this picture: frames, \
                             decoding, bandwidth, codecs",
                            )
                            .clicked()
                        {
                            overlay_on = !overlay_on;
                        }
                        if kit::button(ui, kit::Kind::Ghost, Some(kit::Icon::Info), "Details")
                            .on_hover_text("Closes this view and shows the instance's page")
                            .clicked()
                        {
                            details = true;
                        }
                        if let Some(user) = instance
                            .and_then(|i| i.roblox.as_ref())
                            .and_then(|r| r.user.as_ref())
                            && kit::button_enabled(
                                ui,
                                !browser_busy,
                                kit::Kind::Ghost,
                                Some(kit::Icon::Globe),
                                "Browser",
                            )
                            .on_hover_text(status::BROWSER_HINT.replace("{user}", &user.label()))
                            .clicked()
                        {
                            open_browser = true;
                        }
                        // The name and Roblox account, in the room left.
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            // The status beside it keeps its room.
                            let title = instance.map_or_else(|| focus.name.clone(), status::label);
                            let room = (ui.available_width() - 110.0).max(80.0);
                            ui.scope(|ui| {
                                ui.set_max_width(room);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(title)
                                            .text_style(theme::section_style())
                                            .color(theme::TEXT),
                                    )
                                    .truncate(),
                                );
                            });
                            if let Some(instance) = instance {
                                status::show(ui, instance);
                            }
                            let mut facts = resolution.clone();
                            if let Some(position) = &position {
                                facts = format!("{facts}  ·  {position}");
                            }
                            ui.add(egui::Label::new(kit::muted(facts).size(12.5)).truncate());
                            let now = now_ms();
                            if let Some(live) = &focus.live
                                && now - live.written_at_ms > STALE_AFTER_MS
                                && picture_stalled(instance)
                            {
                                kit::badge(
                                    ui,
                                    &format!("Picture from {}", hist::ago(now, live.written_at_ms)),
                                    kit::Tone::Warning,
                                );
                            }
                        });
                    });
                });
                ui.add_space(4.0);
                let (row_rect, _) =
                    ui.allocate_exact_size(egui::vec2(width, picture.y), egui::Sense::hover());
                let area = egui::Rect::from_center_size(row_rect.center(), picture);
                let gpu = self.screen.as_ref().filter(|g| g.shows(&focus.name));
                match (&focus.live, gpu) {
                    (Some(_), Some(gpu)) => {
                        // On whole pixels, so 1:1 is exact and scaling is even.
                        let rect = pixel_rect(area, target_size, ppp);
                        gpu.paint(&focus.name, ui.painter(), rect, false);
                        image_rect = Some(rect);
                    }
                    _ => {
                        let waiting = if self.screen.is_some() {
                            "Waiting for a picture…"
                        } else {
                            "The live view needs the GPU renderer, which did not start"
                        };
                        ui.painter().rect_filled(area, theme::RADIUS, theme::WELL);
                        ui.painter().text(
                            area.center(),
                            egui::Align2::CENTER_CENTER,
                            waiting,
                            egui::FontId::proportional(15.0),
                            theme::TEXT_MUTED,
                        );
                    }
                }
            });
        if overlay_on != self.settings.developer_overlay {
            self.settings.developer_overlay = overlay_on;
            self.settings.save();
        }
        if overlay_on && let (Some(rect), Some(focus)) = (image_rect, &self.focus) {
            let now = Instant::now();
            let local = overlay::Local {
                shown_fps: focus.live.as_ref().map_or(0, |l| l.rate.per_second(now)),
                age_ms: focus.live.as_ref().and_then(|l| l.rate.age_ms(now)),
                upload_us: self.overlay.upload_us(),
                window_fps: self.overlay.window_fps(),
                cap_fps: self.settings.open_fps,
                shown_size: [target_size.x, target_size.y],
                from_gpu: self
                    .screen
                    .as_ref()
                    .is_some_and(|g| g.draws_from_gpu(&focus.name)),
            };
            self.overlay.show(ctx, rect, &local);
        }
        if let Some(focus) = &mut self.focus {
            focus.image_rect = image_rect;
        }
        if open_browser && let Some(focus) = &self.focus {
            let name = focus.name.clone();
            self.open_browser(ctx, name, None);
        }
        if details && let Some(name) = self.focus.as_ref().map(|f| f.name.clone()) {
            self.close();
            self.select(&name);
        } else if close || modal.should_close() {
            self.close();
        } else if let Some(forward) = step {
            self.step_focus(forward);
        }
    }
}

impl eframe::App for Manager {
    /// Before each `ui`, and on its own while the window is minimised.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Before anything is read, so the frame shows what is new when it is drawn.
        // Input that comes in meanwhile is kept for the next frame.
        let controlling = self.focus.is_some() && ctx.input(|i| i.focused && !i.events.is_empty());
        let wait = self
            .redraw_cap
            .wait(ctx.cumulative_frame_nr(), Instant::now(), controlling);
        if !wait.is_zero() {
            thread::sleep(wait);
        }
        self.sync_window_shown();
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let _span = tracing::trace_span!("ui").entered();
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        self.poll_updates(&ctx);
        self.check_gpu_back(&ctx);
        self.input
            .watch_clipboard(self.focus.as_ref().map(|f| f.name.as_str()));
        self.focus_input(&ctx);
        self.section_shortcuts(&ctx);
        let busy = self.operation.is_some() || self.service.is_err();
        self.keep_size(&ctx);
        let medium = preview_cell(
            PreviewSize::Medium.divisor(),
            ctx.pixels_per_point(),
            previews::CAPTION,
        );
        let (sidebar, margin) = shell::frame_widths(ctx.content_rect().width(), medium.x);
        egui::Panel::left("sidebar")
            .exact_size(sidebar)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::RAIL)
                    .inner_margin(egui::Margin {
                        left: 8,
                        right: 8,
                        top: 14,
                        bottom: 4,
                    }),
            )
            .show(ui, |ui| self.sidebar(ui, busy));
        let page = egui::Margin::symmetric(margin as i8, theme::PAGE_MARGIN_Y);
        if self.needs_banner() {
            egui::Panel::top("banner")
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(theme::CANVAS)
                        .inner_margin(egui::Margin { bottom: 0, ..page }),
                )
                .show(ui, |ui| self.banner(ui));
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::CANVAS).inner_margin(page))
            .show(ui, |ui| match self.section {
                shell::Section::Fleet => self.fleet_page(ui, busy),
                shell::Section::Instance => self.instance_page(ui, busy),
                shell::Section::Activity => self.activity_page(ui),
                shell::Section::Pc => self.pc_page(ui),
                shell::Section::Settings => self.settings_page(ui),
            });
        // Elsewhere no preview is on screen: the service need not publish them
        // (the open instance is asked for on its own).
        if !matches!(
            self.section,
            shell::Section::Fleet | shell::Section::Instance
        ) {
            self.show_only(Vec::new());
        }
        self.sync_reading();
        self.focus_view(&ctx);
        self.join_server_dialog(&ctx);
        self.custom_size_dialog(&ctx);
        self.passwords_window(&ctx);
        self.add_window(&ctx, frame);
        self.setup_window(&ctx, frame);
        self.confirm_dialog(&ctx);
        self.toasts(&ctx);
        kit::focus_ring(&ctx);
        #[cfg(feature = "tracy")]
        if let Some(client) = tracing_tracy::client::Client::running() {
            client.frame_mark();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_draws_on_the_services_card() {
        let card = |discrete, luid| Card {
            discrete,
            luid: Some((0, luid)),
        };
        let twice = [card(true, 0x13879), card(true, 0x534DB3)];
        assert_eq!(window_card(&twice, Some((0, 0x13879))), Some(0));
        assert_eq!(window_card(&twice, Some((0, 0x534DB3))), Some(1));
        assert_eq!(window_card(&twice, None), Some(0), "the first listed");
        let laptop = [card(false, 1), card(true, 2)];
        assert_eq!(window_card(&laptop, Some((0, 1))), Some(1), "discrete");
        assert_eq!(window_card(&[], None), None);
    }

    #[test]
    fn an_added_instance_that_does_not_start_is_a_warning() {
        let add = Request::AddInstance {
            name: "a".into(),
            roblox: None,
            resolution: None,
            password: None,
        };
        let start = |n: &str| Request::StartInstance { name: n.into() };
        let no_start = |request| match request {
            Request::StartInstance { .. } => Err("no".to_owned()),
            _ => Ok(None),
        };
        let warning = send_all_with(vec![add.clone(), start("a")], no_start);
        assert!(warning.unwrap().unwrap().contains("a was added"));
        assert!(send_all_with(vec![start("a")], no_start).is_err());
        let mut sent = 0;
        let refused = send_all_with(vec![add, start("a")], |_| {
            sent += 1;
            Err("no".to_owned())
        });
        assert_eq!((refused, sent), (Err("no".to_owned()), 1));
    }

    #[test]
    fn starts_and_stops_of_one_instance_run_alongside() {
        let start = |n: &str| Request::StartInstance { name: n.into() };
        let stop = |n: &str| Request::StopInstance { name: n.into() };
        assert_eq!(lifecycle_target(&[start("a")]).as_deref(), Some("a"));
        assert_eq!(
            lifecycle_target(&[stop("a"), start("a")]).as_deref(),
            Some("a")
        );
        // Two instances, or anything else, stay one operation at a time.
        assert_eq!(lifecycle_target(&[stop("a"), start("b")]), None);
        assert_eq!(
            lifecycle_target(&[Request::RemoveInstance { name: "a".into() }]),
            None
        );
        assert_eq!(lifecycle_target(&[]), None);
    }

    #[test]
    fn stepping_wraps_around_at_both_ends() {
        assert_eq!(wrap_step(3, 0, true), 1);
        assert_eq!(wrap_step(3, 2, true), 0);
        assert_eq!(wrap_step(3, 0, false), 2);
        assert_eq!(wrap_step(3, 1, false), 0);
        assert_eq!(wrap_step(1, 0, true), 0);
        assert_eq!(wrap_step(0, 0, false), 0);
        // An index past the end (a page that no longer exists) steps from the last.
        assert_eq!(wrap_step(3, 7, true), 0);
        assert_eq!(wrap_step(3, 7, false), 1);
    }

    #[test]
    fn a_grid_narrower_than_the_room_is_centred_on_whole_pixels() {
        // One large preview (960 px) in a 1500-point room at 100%.
        assert_eq!(centring_indent(1500.0, 1, 960.0, 1.0), 270.0);
        // Two columns with the gap between them.
        assert_eq!(
            centring_indent(1000.0, 2, 300.0, 1.0),
            (1000.0 - (600.0 + GAP)) / 2.0
        );
        // At 150% the indent lands on a screen pixel.
        let indent = centring_indent(1001.0, 1, 640.0, 1.5);
        assert_eq!((indent * 1.5).fract(), 0.0);
        assert!(indent <= (1001.0 - 640.0) / 2.0);
        // Never negative when the grid is wider than the room.
        assert_eq!(centring_indent(500.0, 1, 640.0, 1.0), 0.0);
    }

    #[test]
    fn previews_keep_an_unusual_shape() {
        let cell = egui::vec2(320.0, 180.0);
        for offered in nim_core::view::RESOLUTIONS {
            let screen = egui::vec2(offered.width.into(), offered.height.into());
            assert_eq!(preview_size(screen, cell), cell, "{}", offered.label());
        }
        let size = |w, h| preview_size(egui::vec2(w, h), cell);
        assert_eq!(size(800.0, 600.0), egui::vec2(240.0, 180.0));
        assert_eq!(size(1920.0, 540.0), egui::vec2(320.0, 90.0));
        assert_eq!(size(0.0, 0.0), cell);
    }

    #[test]
    fn the_open_picture_takes_the_windows_width() {
        // The default resolution, in the window at 100, 125 and 150 %.
        for (ppp, wide) in [(1.0, 1192.0), (1.25, 1202.0), (1.5, 1212.0)] {
            let room = focus_room(window_size(ppp)) * ppp;
            let size = fit(egui::vec2(1366.0, 768.0), room);
            assert!((size.x - wide).abs() < 1.0, "{ppp}: {size}");
            assert!(size.y <= room.y);
            assert!((size.x / size.y - 1366.0 / 768.0).abs() < 0.001);
        }
    }

    #[test]
    fn the_window_keeps_its_size() {
        assert_eq!(window_size(1.0), egui::vec2(1232.0, 848.0));
        assert_eq!(window_size(1.25), egui::vec2(1002.0, 762.0));
        assert_eq!(window_size(1.5), egui::vec2(848.0, 704.0));
    }

    #[test]
    fn only_large_previews_are_centred() {
        let room = egui::vec2(1500.0, 900.0);
        // One large preview: in the middle, across and down.
        let cell = egui::vec2(960.0, 560.0);
        assert_eq!(
            grid_offset(PreviewSize::Large, room, 1, 1, cell, 1.0),
            egui::vec2(270.0, 170.0)
        );
        // Small and Medium start at the top left, however few there are.
        let small = egui::vec2(320.0, 200.0);
        for size in [PreviewSize::Small, PreviewSize::Medium] {
            assert_eq!(grid_offset(size, room, 1, 4, small, 1.0), egui::Vec2::ZERO);
            assert_eq!(grid_offset(size, room, 4, 4, small, 1.5), egui::Vec2::ZERO);
        }
    }
}
