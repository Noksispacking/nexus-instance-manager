//! H.264 decoded and kept on the GPU, with Media Foundation's decoder on a
//! Direct3D 11 device.
//!
//! - [`GpuDevice`]: a video-capable device on a chosen GPU. The manager makes
//!   one to check the GPU can take another client (`admit`).
//! - [`SharedGpu`] and [`GpuHub`]: the service's devices, one per GPU, shared by
//!   every instance's decoder and compositor (`gpu_compose`), which compose the
//!   decoded NV12 pictures into the screen textures the manager opens.
//! - [`GpuH264`]: one decoder. Its `convert` (the video processor, NV12 to BGRA
//!   in a shareable texture), `read_back` and [`SharedTexture`] are for checking
//!   the decoder; production composes with its own shaders instead.

use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::{Arc, Mutex, Weak};

use windows::Win32::Foundation::{E_FAIL, E_NOTIMPL, HANDLE, HMODULE, LUID, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_QUERY_DESC, D3D11_QUERY_EVENT, D3D11_RESOURCE_MISC_SHARED,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_RATE_NORMAL,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Query, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter, IDXGIAdapter1,
    IDXGIResource1,
};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFSample, IMFTransform,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE,
    MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFVideoFormat_H264,
    MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{BOOL, Interface, PCWSTR};

use crate::media_foundation::Runtime;
use crate::video::{FRAME, Format, select_nv12};

fn failed(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// A Direct3D 11 device for video, on a chosen GPU.
#[derive(Clone)]
pub struct GpuDevice {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    multithread: ID3D11Multithread,
    /// The GPU's name and the LUID that identifies it to other APIs.
    pub adapter: String,
    pub luid: LUID,
    /// For [`GpuDevice::wait_idle`]; `None` without fences (older drivers).
    idle: Option<std::sync::Arc<crate::gpu_fence::Fence>>,
}

// Direct3D 11 devices made multithread-protected (as here) may be used from any
// thread; the immediate context is used by one thread at a time by the owners.
unsafe impl Send for GpuDevice {}

fn no_manager() -> windows::core::Error {
    windows::core::Error::new(E_FAIL, "no DXGI device manager was made")
}

/// The GPU with `luid` (as another API reports it), or the highest-performance one.
fn find_adapter(luid: Option<LUID>) -> Result<IDXGIAdapter1, String> {
    crate::adapters::by_luid(luid).map_err(failed(if luid.is_some() {
        "cannot find the GPU"
    } else {
        "cannot find a GPU"
    }))
}

impl GpuDevice {
    /// A device on the GPU with `luid` (as another API reports it), or on the
    /// highest-performance GPU.
    ///
    /// # Errors
    ///
    /// When no GPU has that LUID or the Direct3D 11 device cannot be made on it.
    pub fn new(luid: Option<LUID>) -> Result<Self, String> {
        Self::on_adapter(&find_adapter(luid)?)
    }

    fn on_adapter(adapter: &IDXGIAdapter1) -> Result<Self, String> {
        unsafe {
            let desc = adapter
                .GetDesc1()
                .map_err(failed("cannot describe the GPU"))?;
            let name_end = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..name_end]);
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                &adapter.cast::<IDXGIAdapter>().map_err(failed("adapter"))?,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(failed("cannot create a Direct3D 11 video device"))?;
            let device = device.ok_or("no Direct3D 11 device")?;
            let context = context.ok_or("no Direct3D 11 context")?;
            // The decoder works on the device from its own threads, and a shared
            // device is used by every connection's thread.
            let multithread = device
                .cast::<ID3D11Multithread>()
                .map_err(failed("multithread"))?;
            let _ = multithread.SetMultithreadProtected(true);
            // A fence to wait on, where the device has them: blocks without spinning.
            let idle = crate::gpu_fence::Fence::new(&device, &context, false)
                .ok()
                .flatten()
                .map(std::sync::Arc::new);
            Ok(Self {
                device,
                context,
                multithread,
                adapter: name,
                luid: desc.AdapterLuid,
                idle,
            })
        }
    }

    /// Holds the device's immediate context for the calling thread until the
    /// guard is dropped, so a sequence of calls (set a kernel, bind views,
    /// dispatch, unbind) is not interleaved with another thread's. Re-entrant on
    /// one thread. Multithread protection alone only makes each call atomic.
    pub fn lock(&self) -> DeviceLock {
        unsafe { self.multithread.Enter() };
        DeviceLock {
            multithread: self.multithread.clone(),
        }
    }

    /// Why the device was lost (`DXGI_ERROR_DEVICE_REMOVED` and the like), if it
    /// was.
    pub fn removed(&self) -> Option<String> {
        unsafe { self.device.GetDeviceRemovedReason() }
            .err()
            .map(|e| e.to_string())
    }

    /// Whether the device has fences (`ID3D11Device5`).
    pub fn has_fences(&self) -> bool {
        self.idle.is_some()
    }

    /// Waits until the GPU has finished everything asked of this device so far:
    /// blocked on a fence, or, without fences, by asking an event query until done.
    ///
    /// # Errors
    ///
    /// When the fence or the query fails (for example, the device was removed).
    pub fn wait_idle(&self) -> Result<(), String> {
        if let Some(idle) = &self.idle {
            let value = idle.signal_next()?;
            unsafe { self.context.Flush() };
            return idle.wait(value);
        }
        unsafe {
            let mut query: Option<ID3D11Query> = None;
            self.device
                .CreateQuery(
                    &D3D11_QUERY_DESC {
                        Query: D3D11_QUERY_EVENT,
                        MiscFlags: 0,
                    },
                    Some(&mut query),
                )
                .map_err(failed("query"))?;
            let query = query.ok_or("no query")?;
            self.context.End(&query);
            loop {
                let mut done = BOOL(0);
                self.context
                    .GetData(
                        &query,
                        Some(ptr::from_mut(&mut done).cast()),
                        size_of::<BOOL>() as u32,
                        0,
                    )
                    .map_err(failed("query"))?;
                if done.as_bool() {
                    return Ok(());
                }
                std::thread::yield_now();
            }
        }
    }
}

/// Holds a device's immediate context for one thread: see [`GpuDevice::lock`].
#[must_use = "the device is held only while the guard lives"]
pub struct DeviceLock {
    multithread: ID3D11Multithread,
}

impl Drop for DeviceLock {
    fn drop(&mut self) {
        unsafe { self.multithread.Leave() };
    }
}

/// What [`admit`] found.
pub enum Admission {
    /// This process has a device on the GPU. Keep it until the device that is
    /// really wanted has been made: once a process has one, the driver lets it
    /// make more, so the room cannot be taken by another program in between.
    Admitted(GpuAdmission),
    /// The GPU has no room for this process now: creating a device fails with
    /// `E_OUTOFMEMORY` while Windows' software renderer (WARP) still works. Room
    /// frees up when another program that uses the card exits.
    Full(String),
    /// Any other failure.
    Failed(String),
}

/// A device on the highest-performance GPU, held only to keep this process's place
/// on it; see [`Admission::Admitted`].
pub struct GpuAdmission {
    pub adapter: String,
    _device: ID3D11Device,
}

// The device is never used, only released, which any thread may do.
unsafe impl Send for GpuAdmission {}

/// Whether this process can use the highest-performance GPU now; see [`Admission`].
pub fn admit() -> Admission {
    use windows::Win32::Foundation::E_OUTOFMEMORY;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;

    let adapter = match find_adapter(None) {
        Ok(adapter) => adapter,
        Err(e) => return Admission::Failed(e),
    };
    let name = unsafe { adapter.GetDesc1() }
        .map(|desc| {
            let end = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            String::from_utf16_lossy(&desc.Description[..end])
        })
        .unwrap_or_else(|_| "the GPU".to_owned());
    let made = unsafe {
        adapter.cast::<IDXGIAdapter>().and_then(|adapter| {
            let mut device = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                Default::default(),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .map(|()| device)
        })
    };
    match made {
        Ok(Some(device)) => Admission::Admitted(GpuAdmission {
            adapter: name,
            _device: device,
        }),
        Ok(None) => Admission::Failed(format!("{name}: no Direct3D 11 device")),
        Err(e) if e.code() == E_OUTOFMEMORY => {
            // Out of memory for real would stop WARP too.
            let warp = unsafe {
                let mut device = None;
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    HMODULE::default(),
                    Default::default(),
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    None,
                )
            };
            if warp.is_ok() {
                Admission::Full(format!("{name}: {e}"))
            } else {
                Admission::Failed(format!("{name}: {e}"))
            }
        }
        Err(e) => Admission::Failed(format!("{name}: {e}")),
    }
}

/// One GPU's Direct3D 11 device, Media Foundation device manager and compose
/// kernels, shared by every connection on that GPU (each with its own decoder).
/// Get one from [`GpuHub`].
///
/// Every call that sets the immediate context's state runs under
/// [`GpuDevice::lock`], so connections never see each other's bindings.
pub struct SharedGpu {
    device: GpuDevice,
    /// Every decoder on this device is handed it.
    manager: Option<IMFDXGIDeviceManager>,
    /// Compiled once, by the first compositor.
    pub(crate) kernels: Mutex<Option<Arc<crate::gpu_compose::Kernels>>>,
    /// The device-wide window GPU timestamps are taken in.
    pub(crate) clock: Mutex<crate::gpu_compose::GpuClock>,
    /// Last: shut down after the device manager is gone.
    _runtime: Runtime,
}

// The device is multithread-protected and stateful sequences on its immediate
// context run under its lock; the device manager is free-threaded.
unsafe impl Send for SharedGpu {}
unsafe impl Sync for SharedGpu {}

impl SharedGpu {
    /// A device of its own on the GPU with `luid`, or on the highest-performance
    /// GPU: shared only by whoever holds it.
    ///
    /// # Errors
    ///
    /// As [`GpuDevice::new`], or when the device's Media Foundation device manager
    /// cannot be made.
    pub fn new(luid: Option<LUID>) -> Result<Self, String> {
        Self::with_device(GpuDevice::new(luid)?)
    }

    /// Shares `device`, which must not be in use by anything that does not take
    /// its lock.
    ///
    /// # Errors
    ///
    /// When the device's Media Foundation device manager cannot be made.
    pub fn with_device(device: GpuDevice) -> Result<Self, String> {
        let runtime = Runtime::start()?;
        let made = unsafe {
            (|| -> windows::core::Result<_> {
                let (mut token, mut manager) = (0, None);
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                let manager = manager.ok_or_else(no_manager)?;
                manager.ResetDevice(&device.device, token)?;
                Ok(manager)
            })()
        };
        let manager = made.map_err(failed("cannot share the GPU with Media Foundation"))?;
        Ok(Self {
            device,
            manager: Some(manager),
            kernels: Mutex::new(None),
            clock: Mutex::new(crate::gpu_compose::GpuClock::default()),
            _runtime: runtime,
        })
    }

    pub fn device(&self) -> &GpuDevice {
        &self.device
    }

    /// See [`GpuDevice::lock`].
    pub fn lock(&self) -> DeviceLock {
        self.device.lock()
    }

    fn manager(&self) -> Result<&IMFDXGIDeviceManager, String> {
        self.manager
            .as_ref()
            .ok_or_else(|| "no Media Foundation device manager".into())
    }
}

/// The [`SharedGpu`] of each GPU in use, by LUID. A GPU's is made when the first
/// connection asks for it, and goes when the last one holding it does.
#[derive(Default)]
pub struct GpuHub {
    gpus: Mutex<HashMap<(i32, u32), Weak<SharedGpu>>>,
}

impl GpuHub {
    /// The GPU with `luid`'s shared device, or the highest-performance GPU's,
    /// made if there is none or the one there was lost (removed or reset). The
    /// second value says what was made, for the log.
    ///
    /// # Errors
    ///
    /// When a device has to be made and cannot be (see [`SharedGpu::new`]).
    pub fn get(&self, luid: Option<LUID>) -> Result<(Arc<SharedGpu>, Option<String>), String> {
        let adapter = find_adapter(luid)?;
        let luid = unsafe { adapter.GetDesc1() }
            .map_err(failed("cannot describe the GPU"))?
            .AdapterLuid;
        let key = (luid.HighPart, luid.LowPart);
        let mut gpus = self.gpus.lock().unwrap_or_else(|e| e.into_inner());
        gpus.retain(|_, gpu| gpu.strong_count() > 0);
        let lost = match gpus.get(&key).and_then(Weak::upgrade) {
            Some(gpu) => match gpu.device.removed() {
                None => return Ok((gpu, None)),
                Some(reason) => Some(reason),
            },
            None => None,
        };
        let gpu = Arc::new(SharedGpu::with_device(GpuDevice::on_adapter(&adapter)?)?);
        gpus.insert(key, Arc::downgrade(&gpu));
        let note = match lost {
            Some(reason) => format!(
                "shared GPU device on {} remade: the last one was lost ({reason})",
                gpu.device.adapter
            ),
            None => format!(
                "shared GPU device made on {}; connections on it share it",
                gpu.device.adapter
            ),
        };
        Ok((gpu, Some(note)))
    }
}

/// A BGRA texture other devices can open, by its NT handle.
pub struct SharedTexture {
    pub texture: ID3D11Texture2D,
    pub handle: HANDLE,
    pub width: u32,
    pub height: u32,
}

unsafe impl Send for SharedTexture {}

impl Drop for SharedTexture {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

impl SharedTexture {
    /// # Errors
    ///
    /// When the texture or its shared handle cannot be made on the device.
    pub fn new(device: &GpuDevice, width: u32, height: u32) -> Result<Self, String> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED.0)
                    as u32,
            };
            let mut texture = None;
            device
                .device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .map_err(failed("cannot create a shared texture"))?;
            let texture = texture.ok_or("no texture")?;
            let handle = texture
                .cast::<IDXGIResource1>()
                .and_then(|r| {
                    r.CreateSharedHandle(
                        None,
                        DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                        PCWSTR::null(),
                    )
                })
                .map_err(failed("cannot share the texture"))?;
            Ok(Self {
                texture,
                handle,
                width,
                height,
            })
        }
    }
}

/// A decoded picture, still in the decoder's texture array. Keep it only until it
/// has been converted: the decoder reuses its textures.
pub struct Picture {
    pub texture: ID3D11Texture2D,
    /// The picture's slice of the texture array.
    pub index: u32,
    /// The picture's size; the texture can be taller (whole macroblocks).
    pub width: u32,
    pub height: u32,
    /// Holds the texture for the decoder until dropped.
    _sample: IMFSample,
}

struct Processor {
    size: (u32, u32, u32),
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    inputs: HashMap<(usize, u32), ID3D11VideoProcessorInputView>,
    outputs: HashMap<usize, ID3D11VideoProcessorOutputView>,
}

/// Media Foundation's H.264 decoder on a [`GpuDevice`], with output left on the GPU.
pub struct GpuH264 {
    device: GpuDevice,
    transform: Option<IMFTransform>,
    _manager: IMFDXGIDeviceManager,
    video: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    processor: Option<Processor>,
    /// For `read_back`: a CPU-readable copy of the decoder's texture size.
    staging: Option<((u32, u32), ID3D11Texture2D)>,
    format: Format,
    time: i64,
    /// Time in `ProcessInput` and in `ProcessOutput`, for measuring.
    pub input_time: nim_core::video::Phase,
    pub output_time: nim_core::video::Phase,
    /// Last: shut down after the decoder is gone.
    _runtime: Runtime,
}

unsafe impl Send for GpuH264 {}

impl Drop for GpuH264 {
    fn drop(&mut self) {
        // The processor before the decoder it reads from.
        self.processor = None;
        self.transform = None;
    }
}

impl GpuH264 {
    /// Fails if Media Foundation or the GPU's H.264 decoder is unavailable: there is
    /// no CPU fallback here, by design. On a device manager of its own.
    ///
    /// # Errors
    ///
    /// When Media Foundation or the GPU's H.264 decoder is unavailable, or the decoder
    /// refuses the device.
    pub fn new(device: &GpuDevice) -> Result<Self, String> {
        Self::make(device, None)
    }

    /// As `new`, on `gpu`'s device and its device manager, which other decoders
    /// share: Media Foundation keeps each decoder's state apart.
    ///
    /// # Errors
    ///
    /// As [`GpuH264::new`].
    pub fn on(gpu: &SharedGpu) -> Result<Self, String> {
        Self::make(&gpu.device, Some(gpu.manager()?))
    }

    fn make(device: &GpuDevice, shared: Option<&IMFDXGIDeviceManager>) -> Result<Self, String> {
        let runtime = Runtime::start()?;
        unsafe {
            let made = (|| -> windows::core::Result<_> {
                let transform: IMFTransform =
                    CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
                let attributes = transform.GetAttributes()?;
                if attributes.GetUINT32(&MF_SA_D3D11_AWARE)? == 0 {
                    return Err(windows::core::Error::new(
                        E_NOTIMPL,
                        "Windows' H.264 decoder does not take a Direct3D 11 device",
                    ));
                }
                attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
                let manager = match shared {
                    Some(manager) => manager.clone(),
                    None => {
                        let (mut token, mut manager) = (0, None);
                        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                        let manager = manager.ok_or_else(no_manager)?;
                        manager.ResetDevice(&device.device, token)?;
                        manager
                    }
                };
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
                let input = MFCreateMediaType()?;
                input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                transform.SetInputType(0, &input, 0)?;
                let format = select_nv12(&transform)?;
                transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                let video: ID3D11VideoDevice = device.device.cast()?;
                let video_context: ID3D11VideoContext = device.context.cast()?;
                Ok((transform, manager, format, video, video_context))
            })();
            match made {
                Ok((transform, manager, format, video, video_context)) => Ok(Self {
                    device: device.clone(),
                    transform: Some(transform),
                    _manager: manager,
                    video,
                    video_context,
                    processor: None,
                    staging: None,
                    format,
                    time: 0,
                    input_time: Default::default(),
                    output_time: Default::default(),
                    _runtime: runtime,
                }),
                Err(e) => Err(format!("cannot start the GPU H.264 decoder: {e}")),
            }
        }
    }

    pub fn device(&self) -> &GpuDevice {
        &self.device
    }

    /// Decodes one access unit (Annex B). `None` if the decoder has no picture for
    /// it yet.
    ///
    /// # Errors
    ///
    /// When the decoder refuses the data or fails (for example, the device was
    /// removed).
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>, String> {
        let transform = self.transform.clone().ok_or("the decoder is closed")?;
        let length = u32::try_from(data.len()).map_err(|_| "access unit too large")?;
        unsafe {
            let buffer = MFCreateMemoryBuffer(length).map_err(failed("buffer"))?;
            let mut at = ptr::null_mut();
            buffer.Lock(&mut at, None, None).map_err(failed("buffer"))?;
            // The buffer holds `length` bytes.
            ptr::copy_nonoverlapping(data.as_ptr(), at, data.len());
            buffer.Unlock().map_err(failed("buffer"))?;
            buffer.SetCurrentLength(length).map_err(failed("buffer"))?;
            let sample = MFCreateSample().map_err(failed("sample"))?;
            sample.AddBuffer(&buffer).map_err(failed("sample"))?;
            sample.SetSampleTime(self.time).map_err(failed("sample"))?;
            sample.SetSampleDuration(FRAME).map_err(failed("sample"))?;
            self.time += FRAME;
            let clock = Stopwatch::start();
            let input = transform.ProcessInput(0, &sample, 0);
            self.input_time += clock.phase();
            match input {
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    let _ = self.output(&transform);
                    transform
                        .ProcessInput(0, &sample, 0)
                        .map_err(failed("decode"))?;
                }
                result => result.map_err(failed("decode"))?,
            }
        }
        let clock = Stopwatch::start();
        let output = self.output(&transform);
        self.output_time += clock.phase();
        output
    }

    fn output(&mut self, transform: &IMFTransform) -> Result<Option<Picture>, String> {
        loop {
            let (result, sample) = unsafe {
                // The GPU decoder provides its own samples.
                let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(None),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0;
                let result = transform.ProcessOutput(0, &mut buffers, &mut status);
                let [buffer] = buffers;
                drop(ManuallyDrop::into_inner(buffer.pEvents));
                (result, ManuallyDrop::into_inner(buffer.pSample))
            };
            match result {
                Ok(()) => {
                    let sample = sample.ok_or("the decoder returned no picture")?;
                    return self.picture(sample).map(Some);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.format = unsafe { select_nv12(transform) }.map_err(failed("format"))?;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) => return Err(format!("decode: {e}")),
            }
        }
    }

    fn picture(&self, sample: IMFSample) -> Result<Picture, String> {
        unsafe {
            let buffer = sample.GetBufferByIndex(0).map_err(failed("picture"))?;
            let dxgi: IMFDXGIBuffer = buffer
                .cast()
                .map_err(|_| "the decoder did not decode on the GPU".to_string())?;
            let mut raw = ptr::null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)
                .map_err(failed("picture"))?;
            let texture = ID3D11Texture2D::from_raw(raw);
            let index = dxgi.GetSubresourceIndex().map_err(failed("picture"))?;
            Ok(Picture {
                texture,
                index,
                width: self.format.width,
                height: self.format.height,
                _sample: sample,
            })
        }
    }

    /// Converts `picture` to BGRA in `target` on the GPU, full-range BT.709 as
    /// MS-RDPEGFX specifies for AVC420. Queued: the GPU does it after earlier work.
    ///
    /// # Errors
    ///
    /// When the video processor or its views cannot be made for `target`, or the
    /// conversion fails.
    pub fn convert(&mut self, picture: &Picture, target: &SharedTexture) -> Result<(), String> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            picture.texture.GetDesc(&mut desc);
            let size = (desc.Width, desc.Height, target.width);
            if self.processor.as_ref().is_none_or(|p| p.size != size) {
                self.processor = Some(self.make_processor(desc.Width, desc.Height, target)?);
            }
            let processor = self.processor.as_mut().ok_or("no video processor")?;
            let input_key = (picture.texture.as_raw() as usize, picture.index);
            if !processor.inputs.contains_key(&input_key) {
                let mut view = None;
                self.video
                    .CreateVideoProcessorInputView(
                        &picture.texture,
                        &processor.enumerator,
                        &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                            FourCC: 0,
                            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                                Texture2D: D3D11_TEX2D_VPIV {
                                    MipSlice: 0,
                                    ArraySlice: picture.index,
                                },
                            },
                        },
                        Some(&mut view),
                    )
                    .map_err(failed("input view"))?;
                processor
                    .inputs
                    .insert(input_key, view.ok_or("no input view")?);
            }
            let output_key = target.texture.as_raw() as usize;
            if !processor.outputs.contains_key(&output_key) {
                let mut view = None;
                self.video
                    .CreateVideoProcessorOutputView(
                        &target.texture,
                        &processor.enumerator,
                        &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                            },
                        },
                        Some(&mut view),
                    )
                    .map_err(failed("output view"))?;
                processor
                    .outputs
                    .insert(output_key, view.ok_or("no output view")?);
            }
            let source = RECT {
                left: 0,
                top: 0,
                right: picture.width as i32,
                bottom: picture.height as i32,
            };
            self.video_context.VideoProcessorSetStreamSourceRect(
                &processor.processor,
                0,
                true,
                Some(&source),
            );
            let destination = RECT {
                left: 0,
                top: 0,
                right: target.width as i32,
                bottom: target.height as i32,
            };
            self.video_context.VideoProcessorSetStreamDestRect(
                &processor.processor,
                0,
                true,
                Some(&destination),
            );
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(processor.inputs.get(&input_key).cloned()),
                ..Default::default()
            };
            let streams = [stream];
            let output = processor.outputs.get(&output_key).ok_or("no output view")?;
            let result =
                self.video_context
                    .VideoProcessorBlt(&processor.processor, output, 0, &streams);
            let [stream] = streams;
            drop(ManuallyDrop::into_inner(stream.pInputSurface));
            result.map_err(failed("convert"))
        }
    }

    fn make_processor(
        &self,
        width: u32,
        height: u32,
        target: &SharedTexture,
    ) -> Result<Processor, String> {
        unsafe {
            let rate = DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            };
            let enumerator = self
                .video
                .CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: rate,
                    InputWidth: width,
                    InputHeight: height,
                    OutputFrameRate: rate,
                    OutputWidth: target.width,
                    OutputHeight: target.height,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                })
                .map_err(failed("video processor"))?;
            let processor = self
                .video
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(failed("video processor"))?;
            // Bits: 0 usage, 1 RGB range (0 = full), 2 YCbCr matrix (1 = BT.709),
            // 3 xvYCC, 4-5 nominal range (2 = 0-255).
            let input = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: (1 << 2) | (2 << 4),
            };
            let output = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            self.video_context
                .VideoProcessorSetStreamColorSpace(&processor, 0, &input);
            self.video_context
                .VideoProcessorSetOutputColorSpace(&processor, &output);
            self.video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            self.video_context.VideoProcessorSetStreamOutputRate(
                &processor,
                0,
                D3D11_VIDEO_PROCESSOR_OUTPUT_RATE_NORMAL,
                false,
                None,
            );
            self.video_context
                .VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            Ok(Processor {
                size: (width, height, target.width),
                enumerator,
                processor,
                inputs: HashMap::new(),
                outputs: HashMap::new(),
            })
        }
    }

    /// Copies `picture` back to system memory as NV12 (`width` luma rows of
    /// `width` bytes, then the interleaved chroma rows), as NIM's decoder does
    /// today: for comparison.
    ///
    /// # Errors
    ///
    /// When the staging texture cannot be made or mapped.
    pub fn read_back(&mut self, picture: &Picture, out: &mut Vec<u8>) -> Result<(), String> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            picture.texture.GetDesc(&mut desc);
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let size = (desc.Width, desc.Height);
            if self.staging.as_ref().is_none_or(|(s, _)| *s != size) {
                let mut staging = None;
                self.device
                    .device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                    .map_err(failed("staging texture"))?;
                self.staging = Some((size, staging.ok_or("no staging texture")?));
            }
            let staging = self
                .staging
                .as_ref()
                .map(|(_, t)| t.clone())
                .ok_or("no staging texture")?;
            let context = &self.device.context;
            context.CopySubresourceRegion(
                &staging,
                0,
                0,
                0,
                0,
                &picture.texture,
                picture.index,
                None,
            );
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(failed("map"))?;
            let (width, height) = (picture.width as usize, picture.height as usize);
            let pitch = mapped.RowPitch as usize;
            let rows = desc.Height as usize;
            out.clear();
            out.reserve(width * (height + height.div_ceil(2)));
            let base = mapped.pData.cast::<u8>();
            for row in 0..height {
                out.extend_from_slice(std::slice::from_raw_parts(base.add(row * pitch), width));
            }
            for row in 0..height.div_ceil(2) {
                out.extend_from_slice(std::slice::from_raw_parts(
                    base.add((rows + row) * pitch),
                    width,
                ));
            }
            context.Unmap(&staging, 0);
            Ok(())
        }
    }
}

/// Measures a stretch of work on the calling thread: time on the clock, and the
/// thread's own CPU time (from its cycle count, which counts at the TSC rate).
pub struct Stopwatch {
    started: std::time::Instant,
    cycles: u64,
}

impl Stopwatch {
    pub fn start() -> Self {
        Self {
            started: std::time::Instant::now(),
            cycles: thread_cycles(),
        }
    }

    /// Since `start`.
    pub fn phase(&self) -> nim_core::video::Phase {
        let cycles = thread_cycles().saturating_sub(self.cycles);
        nim_core::video::Phase {
            wall: self.started.elapsed(),
            cpu: std::time::Duration::from_nanos((cycles as f64 * ns_per_cycle()) as u64),
        }
    }
}

fn thread_cycles() -> u64 {
    use windows::Win32::System::Threading::GetCurrentThread;
    // In windows-rs it needs another feature; declared here instead.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryThreadCycleTime(thread: HANDLE, cycles: *mut u64) -> BOOL;
    }
    let mut cycles = 0;
    unsafe {
        let _ = QueryThreadCycleTime(GetCurrentThread(), &mut cycles);
    }
    cycles
}

/// The TSC's period, measured once against the clock over 20 ms.
fn ns_per_cycle() -> f64 {
    static RATE: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *RATE.get_or_init(|| {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            use std::arch::x86_64::_rdtsc;
            let (t0, c0) = (std::time::Instant::now(), _rdtsc());
            std::thread::sleep(std::time::Duration::from_millis(20));
            let (t1, c1) = (std::time::Instant::now(), _rdtsc());
            let ns = (t1 - t0).as_nanos() as f64;
            let cycles = c1.wrapping_sub(c0) as f64;
            if cycles > 0.0 { ns / cycles } else { 1.0 }
        }
        #[cfg(not(target_arch = "x86_64"))]
        1.0
    })
}
