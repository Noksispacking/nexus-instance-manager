//! The manager's side of `Request::OpenGpuScreen`: opens the service's screen
//! textures (NT handles the service copied into this process) on wgpu's Direct3D 12
//! device, as textures wgpu can copy from. On other platforms, and on other wgpu
//! backends, nothing opens and the manager reads the frame bus.

#![deny(clippy::undocumented_unsafe_blocks)]

use nim_core::protocol::GpuScreen;

/// The GPU wgpu's device runs on (its LUID: high part, low part), if it runs on
/// Direct3D 12: only then can it open the service's textures.
pub fn direct3d12_adapter(device: &wgpu::Device) -> Option<(i32, u32)> {
    imp::direct3d12_adapter(device)
}

/// The GPU of one of wgpu's Direct3D 12 adapters (its LUID, as above).
pub fn adapter_luid(adapter: &wgpu::Adapter) -> Option<(i32, u32)> {
    imp::adapter_luid(adapter)
}

/// The GPU the service's textures are on when none is chosen in the settings.
pub fn service_gpu() -> Option<(i32, u32)> {
    #[cfg(windows)]
    return crate::adapters::default_gpu();
    #[cfg(not(windows))]
    None
}

/// Why a screen could not be opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    /// The textures are on another GPU than the device: trying again cannot help.
    OtherGpu {
        window: (i32, u32),
        textures: (i32, u32),
    },
    Failed(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OtherGpu { window, textures } => write!(
                f,
                "the service's textures are on another GPU ({:08X}:{:08X}) than this window \
                 ({:08X}:{:08X})",
                textures.0, textures.1, window.0, window.1
            ),
            Self::Failed(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for OpenError {}

impl From<String> for OpenError {
    fn from(e: String) -> Self {
        Self::Failed(e)
    }
}

impl From<&str> for OpenError {
    fn from(e: &str) -> Self {
        Self::Failed(e.to_owned())
    }
}

/// The service's screen, opened on the manager's device.
pub struct Opened {
    /// One per slot.
    pub textures: Vec<wgpu::Texture>,
    /// `None` if the service sent none, or they could not be opened (`fence_error`
    /// says why): the service then waits for its GPU before each announcement.
    pub fences: Option<ScreenFences>,
    pub fence_error: Option<String>,
}

/// A `GpuScreen` reply whose handles this process owns: they are closed when it
/// is dropped unopened (a reply that came too late, a request given up on), so a
/// lost reply leaks no textures.
#[derive(Debug)]
pub struct OwnedGpuScreen(GpuScreen);

impl OwnedGpuScreen {
    /// Takes ownership of the handles in `screen`, which the service copied into
    /// this process.
    pub fn new(screen: GpuScreen) -> Self {
        Self(screen)
    }
}

impl std::ops::Deref for OwnedGpuScreen {
    type Target = GpuScreen;

    fn deref(&self) -> &GpuScreen {
        &self.0
    }
}

impl Drop for OwnedGpuScreen {
    fn drop(&mut self) {
        imp::close(self.0.all_handles());
    }
}

/// Opens `screen`'s textures on `device`, one per slot, and its fences. Closes the
/// handles either way: they are this process's to close.
///
/// # Errors
///
/// When the device does not draw with Direct3D 12, the service's textures are on
/// another GPU, or a texture or fence cannot be opened or is not what `screen` says.
pub fn open(device: &wgpu::Device, screen: OwnedGpuScreen) -> Result<Opened, OpenError> {
    // `imp::open` uses the handles; dropping `screen` afterwards closes them.
    imp::open(device, &screen)
}

/// The service's `ready` and `released` fences of one screen (see `GpuScreen`),
/// opened on the manager's device.
pub struct ScreenFences(imp::Fences);

impl ScreenFences {
    /// Orders a copy of picture `count` out of its slot, in the next submit on
    /// `queue`: the GPU waits (without any thread waiting) until the service's GPU
    /// has put the picture there, and tells the service once the copy is done.
    /// Call it just before submitting the copy. `false` if it could not, and then
    /// the copy may read a picture still being drawn.
    pub fn order_copy(&self, queue: &wgpu::Queue, count: u32) -> bool {
        self.0.order_copy(queue, u64::from(count))
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;

    // wgpu-hal's `windows` version, not this crate's: these types go to and come from
    // wgpu's Direct3D 12 layer.
    use windows_wgpu::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_wgpu::Win32::Graphics::Direct3D12::{
        D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D, ID3D12Fence, ID3D12Resource,
    };
    use windows_wgpu::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;

    use super::{GpuScreen, OpenError, Opened, ScreenFences};

    type Dx12 = wgpu::hal::api::Dx12;

    pub fn direct3d12_adapter(device: &wgpu::Device) -> Option<(i32, u32)> {
        // Safety: the raw device is only asked for its adapter.
        let hal = unsafe { device.as_hal::<Dx12>() }?;
        // SAFETY: `hal` is the device's live Direct3D 12 device; asking its adapter's LUID
        // reads nothing we own.
        let luid = unsafe { hal.raw_device().GetAdapterLuid() };
        Some((luid.HighPart, luid.LowPart))
    }

    pub fn adapter_luid(adapter: &wgpu::Adapter) -> Option<(i32, u32)> {
        // Safety: the raw adapter is only asked for its description.
        let hal = unsafe { adapter.as_hal::<Dx12>() }?;
        // SAFETY: `hal` is a live adapter; its description is copied out.
        let luid = unsafe { hal.raw_adapter().GetDesc() }.ok()?.AdapterLuid;
        Some((luid.HighPart, luid.LowPart))
    }

    pub fn close(handles: impl IntoIterator<Item = u64>) {
        for handle in handles {
            // SAFETY: the service handed these handles to this process for it to close, and
            // each is closed once.
            unsafe {
                let _ = CloseHandle(HANDLE(handle as usize as *mut c_void));
            }
        }
    }

    pub struct Fences {
        ready: ID3D12Fence,
        released: ID3D12Fence,
    }

    impl Fences {
        pub fn order_copy(&self, queue: &wgpu::Queue, count: u64) -> bool {
            // Safety: only fence operations are staged on the raw queue; wgpu issues
            // them around its own next submit (`add_wait_fence`, `add_signal_fence`).
            let Some(hal) = (unsafe { queue.as_hal::<Dx12>() }) else {
                return false;
            };
            // Usually done long before: then the GPU need not wait at all.
            // SAFETY: `ready` is an open fence; reading its completed value has no
            // preconditions.
            if unsafe { self.ready.GetCompletedValue() } < count {
                hal.add_wait_fence(self.ready.clone(), count);
            }
            hal.add_signal_fence(self.released.clone(), count);
            true
        }
    }

    pub fn open(device: &wgpu::Device, screen: &GpuScreen) -> Result<Opened, OpenError> {
        let opened = open_resources(device, screen);
        let fences = open_fences(device, screen);
        let resources = opened?;
        let (fences, fence_error) = match fences {
            Ok(fences) => (fences.map(ScreenFences), None),
            Err(e) => (None, Some(e)),
        };
        let size = wgpu::Extent3d {
            width: screen.width,
            height: screen.height,
            depth_or_array_layers: 1,
        };
        let desc = wgpu::TextureDescriptor {
            label: Some("nim service screen"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            // As the service made them (DXGI_FORMAT_R8G8B8A8_UNORM).
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        };
        let textures = resources
            .into_iter()
            .map(|resource| {
                // Safety: the resource is a 2D RGBA8 texture of `size` with one mip
                // level and one sample (the service's `SharedScreen`), opened on this
                // device; a shared resource starts in the common state, which
                // `UNINITIALIZED` stands for.
                unsafe {
                    let raw = wgpu::hal::dx12::Device::texture_from_raw(
                        resource,
                        desc.format,
                        desc.dimension,
                        size,
                        1,
                        1,
                    );
                    device.create_texture_from_hal::<Dx12>(
                        raw,
                        &desc,
                        wgpu::TextureUses::UNINITIALIZED,
                    )
                }
            })
            .collect();
        Ok(Opened {
            textures,
            fences,
            fence_error,
        })
    }

    /// The screen's fences, if the service sent both.
    fn open_fences(device: &wgpu::Device, screen: &GpuScreen) -> Result<Option<Fences>, String> {
        let (Some(ready), Some(released)) = (screen.ready_fence, screen.released_fence) else {
            return Ok(None);
        };
        // Safety: the raw device is used only to open the handles.
        let hal = unsafe { device.as_hal::<Dx12>() }
            .ok_or("the window does not draw with Direct3D 12")?;
        let raw = hal.raw_device();
        let open = |handle: u64| -> Result<ID3D12Fence, String> {
            let mut fence: Option<ID3D12Fence> = None;
            // SAFETY: `raw` is a live device and `handle` a fence handle the service duplicated
            // into this process; OpenSharedHandle checks the type and fails on anything else.
            unsafe { raw.OpenSharedHandle(HANDLE(handle as usize as *mut c_void), &mut fence) }
                .map_err(|e| format!("cannot open the service's fence: {e}"))?;
            fence.ok_or_else(|| "no fence".to_string())
        };
        Ok(Some(Fences {
            ready: open(ready)?,
            released: open(released)?,
        }))
    }

    /// The textures as Direct3D 12 resources, checked against `screen`.
    fn open_resources(
        device: &wgpu::Device,
        screen: &GpuScreen,
    ) -> Result<Vec<ID3D12Resource>, OpenError> {
        // Safety: the raw device is used only to open the handles, and released
        // before wgpu wraps the resources.
        let hal = unsafe { device.as_hal::<Dx12>() }
            .ok_or("the window does not draw with Direct3D 12")?;
        let raw = hal.raw_device();
        // SAFETY: `raw` is a live device; reading its adapter's LUID has no preconditions.
        let luid = unsafe { raw.GetAdapterLuid() };
        let window = (luid.HighPart, luid.LowPart);
        if window != screen.adapter {
            return Err(OpenError::OtherGpu {
                window,
                textures: screen.adapter,
            });
        }
        let mut resources = Vec::with_capacity(screen.handles.len());
        for &handle in &screen.handles {
            let mut resource: Option<ID3D12Resource> = None;
            // SAFETY: as for the fence: a handle the service duplicated into this process,
            // opened as a resource or refused.
            unsafe { raw.OpenSharedHandle(HANDLE(handle as usize as *mut c_void), &mut resource) }
                .map_err(|e| format!("cannot open the service's texture: {e}"))?;
            let resource = resource.ok_or("no texture")?;
            // SAFETY: `resource` is a live resource just opened; GetDesc only reads it.
            let desc = unsafe { resource.GetDesc() };
            check_texture(&desc, screen.width, screen.height)?;
            resources.push(resource);
        }
        Ok(resources)
    }

    /// Whether `desc` is what `texture_from_raw` is told it is: one 2D RGBA8
    /// texture of `width` x `height`, one mip level, one sample. The textures may
    /// come from a capture agent, which runs as the instance's user: anything else
    /// would have wgpu copy out of a resource of another layout.
    pub(super) fn check_texture(
        desc: &D3D12_RESOURCE_DESC,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let problem = if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D {
            Some(format!("not a 2D texture ({:?})", desc.Dimension))
        } else if desc.Format != DXGI_FORMAT_R8G8B8A8_UNORM {
            Some(format!("format {:?}, not RGBA8", desc.Format))
        } else if desc.MipLevels != 1 || desc.DepthOrArraySize != 1 {
            Some(format!(
                "{} mip levels and {} layers, not one of each",
                desc.MipLevels, desc.DepthOrArraySize
            ))
        } else if desc.SampleDesc.Count != 1 {
            Some(format!("{} samples, not one", desc.SampleDesc.Count))
        } else if desc.Width != u64::from(width) || desc.Height != height {
            Some(format!(
                "{}x{}, not {width}x{height}",
                desc.Width, desc.Height
            ))
        } else {
            None
        };
        match problem {
            Some(problem) => Err(format!("the service's texture is {problem}")),
            None => Ok(()),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows_wgpu::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
        };

        fn texture() -> D3D12_RESOURCE_DESC {
            D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 1600,
                Height: 900,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            }
        }

        #[test]
        fn only_the_texture_the_service_makes_opens() {
            assert_eq!(check_texture(&texture(), 1600, 900), Ok(()));
            let mut wrong = Vec::new();
            let mut t = texture();
            t.Width = 1920;
            wrong.push(t);
            let mut t = texture();
            t.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
            wrong.push(t);
            let mut t = texture();
            t.MipLevels = 2;
            wrong.push(t);
            let mut t = texture();
            t.DepthOrArraySize = 4;
            wrong.push(t);
            let mut t = texture();
            t.SampleDesc.Count = 4;
            wrong.push(t);
            let mut t = texture();
            t.Dimension = Default::default();
            wrong.push(t);
            for desc in wrong {
                assert!(check_texture(&desc, 1600, 900).is_err(), "{desc:?}");
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{GpuScreen, OpenError, Opened};

    pub struct Fences;

    impl Fences {
        pub fn order_copy(&self, _queue: &wgpu::Queue, _count: u64) -> bool {
            false
        }
    }

    pub fn direct3d12_adapter(_device: &wgpu::Device) -> Option<(i32, u32)> {
        None
    }

    pub fn adapter_luid(_adapter: &wgpu::Adapter) -> Option<(i32, u32)> {
        None
    }

    pub fn close(_handles: impl IntoIterator<Item = u64>) {}

    pub fn open(_device: &wgpu::Device, _screen: &GpuScreen) -> Result<Opened, OpenError> {
        Err("only on Windows".into())
    }
}
