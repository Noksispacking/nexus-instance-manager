//! H.264 decoding with Windows' own decoder, Media Foundation's H.264 decoder
//! transform: on the GPU through Direct3D 11 where the driver offers it,
//! otherwise on the CPU. Pictures come back as NV12, copied into system memory
//! (from the GPU through a staging texture of our own).
//!
//! Windows "N" editions have no Media Foundation unless the Media Feature Pack
//! is installed; there `MediaFoundationH264::new` fails and the RDP client uses
//! the graphics pipeline's other codecs.

use std::mem::ManuallyDrop;
use std::ptr;

use nim_core::video::{Planes, VideoDecoder};
use windows::Win32::Foundation::{E_FAIL, E_NOTIMPL, HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, IMF2DBuffer, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer,
    IMFSample, IMFTransform, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE,
    MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{Error, Interface, Result};

use crate::media_foundation::Runtime;

/// Sample times only need to increase; one frame at 30 fps, in 100 ns units.
pub(crate) const FRAME: i64 = 333_333;

/// The decoder's output picture format.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Format {
    /// The coded size, rounded up to whole macroblocks.
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Bytes per row in a contiguous buffer.
    pub(crate) stride: u32,
}

struct Inner {
    transform: IMFTransform,
    /// The decoder's Direct3D device, when it decodes on the GPU.
    gpu: Option<Gpu>,
    format: Format,
    time: i64,
}

/// The decoder's Direct3D 11 device, and where its pictures are copied to be read.
struct Gpu {
    /// Keeps the device in use by the decoder.
    _manager: IMFDXGIDeviceManager,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// Reused while the picture size stays the same: (width, height, texture).
    staging: Option<(u32, u32, ID3D11Texture2D)>,
}

impl Gpu {
    /// Copies subresource `index` of the NV12 `texture` into system memory.
    unsafe fn read(
        &mut self,
        texture: &ID3D11Texture2D,
        index: u32,
        width: u16,
        height: u16,
    ) -> std::result::Result<Planes, Failure> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            if self
                .staging
                .as_ref()
                .is_none_or(|(w, h, _)| (*w, *h) != (desc.Width, desc.Height))
            {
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
                let mut staging = None;
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
                let staging = staging.ok_or(Failure::Other("no staging texture"))?;
                self.staging = Some((desc.Width, desc.Height, staging));
            }
            let Some((_, _, staging)) = &self.staging else {
                return Err(Failure::Other("no staging texture"));
            };
            self.context
                .CopySubresourceRegion(staging, 0, 0, 0, 0, texture, index, None);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // Waits for the copy, and so for the decode before it.
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            // NV12: the texture's rows of luma, then half as many of chroma.
            let rows = desc.Height as usize;
            let length = pitch * (rows + rows.div_ceil(2));
            let data = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), length);
            let planes = Planes::from_nv12(data, pitch, rows, width, height);
            self.context.Unmap(staging, 0);
            planes.ok_or(Failure::Other("the decoder returned a malformed picture"))
        }
    }
}

/// Media Foundation's H.264 decoder, set up for low latency: each frame in gives
/// its picture out at once, as the graphics pipeline expects.
pub struct MediaFoundationH264 {
    inner: Option<Inner>,
    /// Why decoding does not run on the GPU, if it does not.
    not_on_gpu: Option<String>,
    /// Last: shut down after the decoder is gone.
    _runtime: Runtime,
}

// The transform and device are free-threaded COM objects in the multithreaded
// apartment, with no thread affinity; `&mut self` keeps their use to one thread at
// a time.
unsafe impl Send for MediaFoundationH264 {}

impl MediaFoundationH264 {
    /// A decoder on the GPU if possible, otherwise on the CPU.
    ///
    /// # Errors
    ///
    /// When neither a GPU nor a CPU H.264 decoder can be made.
    pub fn new() -> std::result::Result<Self, String> {
        Self::on(None)
    }

    /// A decoder on the GPU with `adapter`'s LUID (the default GPU if `None`) if
    /// possible, otherwise on the CPU.
    ///
    /// # Errors
    ///
    /// When neither a GPU nor a CPU H.264 decoder can be made.
    pub fn on(adapter: Option<LUID>) -> std::result::Result<Self, String> {
        let runtime = Runtime::start()?;
        let (inner, not_on_gpu) = match Inner::create(true, adapter) {
            Ok(inner) => (inner, None),
            Err(gpu) => {
                let inner = Inner::create(false, None).map_err(|cpu| {
                    format!("cannot start the H.264 decoder: {cpu} (on the GPU: {gpu})")
                })?;
                (inner, Some(gpu.to_string()))
            }
        };
        Ok(Self {
            inner: Some(inner),
            not_on_gpu,
            _runtime: runtime,
        })
    }

    /// Whether decoding runs on the GPU.
    pub fn is_hardware(&self) -> bool {
        self.not_on_gpu.is_none()
    }

    /// Why decoding does not run on the GPU; `None` when it does.
    pub fn not_on_gpu(&self) -> Option<&str> {
        self.not_on_gpu.as_deref()
    }
}

impl VideoDecoder for MediaFoundationH264 {
    fn decode(&mut self, data: &[u8]) -> std::result::Result<Planes, String> {
        let inner = self.inner.as_mut().ok_or("the decoder is closed")?;
        inner.decode(data).map_err(|e| match e {
            Failure::Windows(e) => format!("H.264 decode failed: {e}"),
            Failure::Other(e) => e.into(),
        })
    }

    fn describe(&self) -> String {
        if self.is_hardware() {
            "Media Foundation H.264, GPU (Direct3D 11)".into()
        } else {
            "Media Foundation H.264, CPU".into()
        }
    }

    fn reset(&mut self) {
        if let Some(inner) = &mut self.inner {
            unsafe {
                let _ = inner.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
        }
    }
}

enum Failure {
    Windows(Error),
    Other(&'static str),
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Self::Windows(e)
    }
}

impl Inner {
    fn create(hardware: bool, adapter: Option<LUID>) -> Result<Self> {
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
            let attributes = transform.GetAttributes()?;
            attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
            let gpu = if hardware {
                let (manager, device) = use_gpu(&transform, adapter)?;
                Some(Gpu {
                    _manager: manager,
                    context: device.GetImmediateContext()?,
                    device,
                    staging: None,
                })
            } else {
                None
            };
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform.SetInputType(0, &input, 0)?;
            let format = select_nv12(&transform)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                transform,
                gpu,
                format,
                time: 0,
            })
        }
    }

    fn decode(&mut self, data: &[u8]) -> std::result::Result<Planes, Failure> {
        let length = u32::try_from(data.len()).map_err(|_| Failure::Other("frame too large"))?;
        unsafe {
            let buffer = MFCreateMemoryBuffer(length)?;
            let mut at = ptr::null_mut();
            buffer.Lock(&mut at, None, None)?;
            // The buffer holds at least `length` bytes.
            ptr::copy_nonoverlapping(data.as_ptr(), at, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(length)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(FRAME)?;
            self.time += FRAME;
            match self.transform.ProcessInput(0, &sample, 0) {
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    // A picture is waiting: take it out, then the decoder accepts more.
                    let _ = self.output();
                    self.transform.ProcessInput(0, &sample, 0)?;
                }
                result => result?,
            }
        }
        self.output()
    }

    /// The next decoded picture.
    fn output(&mut self) -> std::result::Result<Planes, Failure> {
        loop {
            let (result, sample) = unsafe {
                let info = self.transform.GetOutputStreamInfo(0)?;
                let provided = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32;
                let ours = if info.dwFlags & provided == 0 {
                    let sample = MFCreateSample()?;
                    sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize)?)?;
                    Some(sample)
                } else {
                    None
                };
                let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(ours),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0;
                let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
                let [buffer] = buffers;
                // Either our sample or one the decoder handed over: ours to release.
                drop(ManuallyDrop::into_inner(buffer.pEvents));
                (result, ManuallyDrop::into_inner(buffer.pSample))
            };
            match result {
                Ok(()) => {
                    let sample = sample.ok_or(Failure::Other("the decoder returned no picture"))?;
                    return self.read(&sample);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // The stream's size is known now (or changed): choose NV12 again.
                    self.format = unsafe { select_nv12(&self.transform)? };
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    return Err(Failure::Other(
                        "the decoder has no picture for this frame yet",
                    ));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Copies a decoded picture out of its sample.
    fn read(&mut self, sample: &IMFSample) -> std::result::Result<Planes, Failure> {
        let format = self.format;
        let (width, height) = (
            u16::try_from(format.width).map_err(|_| Failure::Other("picture too large"))?,
            u16::try_from(format.height).map_err(|_| Failure::Other("picture too large"))?,
        );
        unsafe {
            // A GPU picture: copied through our own staging texture, which is much
            // cheaper than Media Foundation making system memory copies of it.
            if let Some(gpu) = &mut self.gpu
                && let Some((texture, index)) = dxgi_texture(sample)
            {
                return gpu.read(&texture, index, width, height);
            }
            let buffer = sample.ConvertToContiguousBuffer()?;
            // A GPU picture lives in a texture whose height may exceed the picture's;
            // the chroma plane starts after the texture's rows.
            let rows = texture_rows(&buffer).unwrap_or(format.height) as usize;
            if let Ok(planar) = buffer.cast::<IMF2DBuffer>() {
                let (mut scanline, mut pitch) = (ptr::null_mut(), 0);
                planar.Lock2D(&mut scanline, &mut pitch)?;
                let planes = usize::try_from(pitch).ok().and_then(|pitch| {
                    // NV12: `rows` luma rows, then half as many chroma rows.
                    let length = pitch * (rows + rows.div_ceil(2));
                    let data = std::slice::from_raw_parts(scanline, length);
                    Planes::from_nv12(data, pitch, rows, width, height)
                });
                planar.Unlock2D()?;
                return planes.ok_or(Failure::Other("the decoder returned a malformed picture"));
            }
            let (mut at, mut length) = (ptr::null_mut(), 0);
            buffer.Lock(&mut at, None, Some(&mut length))?;
            let data = std::slice::from_raw_parts(at, length as usize);
            let stride = format.stride.max(format.width) as usize;
            let planes = Planes::from_nv12(data, stride, rows, width, height);
            buffer.Unlock()?;
            planes.ok_or(Failure::Other("the decoder returned a malformed picture"))
        }
    }
}

/// Gives the decoder a Direct3D 11 device to decode with. Fails if the decoder or
/// the GPU cannot.
unsafe fn use_gpu(
    transform: &IMFTransform,
    adapter: Option<LUID>,
) -> Result<(IMFDXGIDeviceManager, ID3D11Device)> {
    unsafe {
        let aware = transform.GetAttributes()?.GetUINT32(&MF_SA_D3D11_AWARE)?;
        if aware == 0 {
            return Err(Error::new(
                E_NOTIMPL,
                "Windows' H.264 decoder does not take a Direct3D 11 device",
            ));
        }
        let mut device = None;
        let chosen: Option<IDXGIAdapter> = match adapter {
            Some(luid) => Some(crate::adapters::by_luid(Some(luid))?.into()),
            None => None,
        };
        D3D11CreateDevice(
            chosen.as_ref(),
            if chosen.is_some() {
                D3D_DRIVER_TYPE_UNKNOWN
            } else {
                D3D_DRIVER_TYPE_HARDWARE
            },
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
        let device = device.ok_or_else(|| Error::new(E_FAIL, "no Direct3D 11 device was made"))?;
        // The decoder uses the device from its own threads.
        let _ = device
            .cast::<ID3D11Multithread>()?
            .SetMultithreadProtected(true);
        let (mut token, mut manager) = (0, None);
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager =
            manager.ok_or_else(|| Error::new(E_FAIL, "no DXGI device manager was made"))?;
        manager.ResetDevice(&device, token)?;
        transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
        Ok((manager, device))
    }
}

/// The texture and array slice behind a GPU picture's only buffer.
unsafe fn dxgi_texture(sample: &IMFSample) -> Option<(ID3D11Texture2D, u32)> {
    unsafe {
        if sample.GetBufferCount().ok()? != 1 {
            return None;
        }
        let dxgi = sample
            .GetBufferByIndex(0)
            .ok()?
            .cast::<IMFDXGIBuffer>()
            .ok()?;
        let mut raw = ptr::null_mut();
        dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw).ok()?;
        let texture = ID3D11Texture2D::from_raw(raw);
        Some((texture, dxgi.GetSubresourceIndex().ok()?))
    }
}

/// Chooses NV12 output and reads back its size.
pub(crate) unsafe fn select_nv12(transform: &IMFTransform) -> Result<Format> {
    unsafe {
        for index in 0.. {
            // Fails with MF_E_NO_MORE_TYPES after the last one.
            let offered = transform.GetOutputAvailableType(0, index)?;
            if offered.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                continue;
            }
            transform.SetOutputType(0, &offered, 0)?;
            let size = offered.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let (width, height) = ((size >> 32) as u32, size as u32);
            let stride = offered.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(width);
            return Ok(Format {
                width,
                height,
                stride,
            });
        }
        Err(Error::new(
            E_FAIL,
            "the H.264 decoder offers no NV12 pictures",
        ))
    }
}

/// The height of the texture behind a GPU picture, if it is one.
unsafe fn texture_rows(buffer: &IMFMediaBuffer) -> Option<u32> {
    unsafe {
        let dxgi = buffer.cast::<IMFDXGIBuffer>().ok()?;
        let mut raw = ptr::null_mut();
        dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw).ok()?;
        let texture = ID3D11Texture2D::from_raw(raw);
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        Some(desc.Height)
    }
}
