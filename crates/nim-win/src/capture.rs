//! The session's desktop captured on the GPU, for `nexus-instance-manager-agent`: Desktop
//! Duplication gives each new frame as a texture, and a compute shader converts it
//! (8-bit BGRA, or 16-bit float HDR to sRGB) straight into one of a small ring of
//! shared RGBA8 textures, which the service hands to the manager by NT handle. No
//! picture passes through system memory.

use std::ptr;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, ID3DBlob, ID3DInclude};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS, D3D11_BUFFER_DESC,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
    D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Buffer,
    ID3D11ComputeShader, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Query,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11UnorderedAccessView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter,
    IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication,
    IDXGIResource, IDXGIResource1,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::core::{Interface, PCWSTR, s};

pub use crate::gpu_compose::SCREEN_SLOTS;

fn failed(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// Converts a captured frame to RGBA8, one thread per pixel. A 16-bit float desktop
/// is scRGB (linear, 1.0 = SDR white): clamped and encoded to sRGB.
const SHADER: &str = r"
Texture2D<float4> source : register(t0);
RWTexture2D<unorm float4> target : register(u0);
cbuffer Params : register(b0) { uint hdr; uint3 pad; };

float3 to_srgb(float3 c) {
    c = saturate(c);
    return c <= 0.0031308 ? c * 12.92 : 1.055 * pow(c, 1.0 / 2.4) - 0.055;
}

[numthreads(16, 16, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint w, h;
    target.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    float4 c = source.Load(int3(id.xy, 0));
    if (hdr != 0) c.rgb = to_srgb(c.rgb);
    target[id.xy] = float4(c.rgb, 1.0);
}
";

/// Where the ring is, for the service: valid in this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RingInfo {
    pub width: u32,
    pub height: u32,
    /// The GPU it is on (its LUID: high part, low part).
    pub adapter: (i32, u32),
    /// One NT handle per slot, owned by the [`Capture`].
    pub handles: Vec<u64>,
}

/// What one look at the screen found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grab {
    /// A new picture is in `slot`, and the GPU is done drawing it; `took`: from
    /// the desktop image arriving to the picture being done (not the wait for a
    /// change).
    New { slot: usize, took: Duration },
    /// Nothing new on the screen.
    Unchanged,
    /// Only the pointer moved.
    PointerOnly,
    /// The capture was lost (a desktop switch or a mode change) and made again, at
    /// the same size.
    Restarted,
    /// The screen's size changed: a new ring ([`Capture::ring`]) replaces the old
    /// one, which must no longer be used.
    Resized,
}

/// The shared textures pictures are drawn into in turn.
struct Ring {
    width: u32,
    height: u32,
    targets: Vec<ID3D11UnorderedAccessView>,
    /// Kept alive with their views.
    _textures: Vec<ID3D11Texture2D>,
    handles: Vec<HANDLE>,
}

impl Drop for Ring {
    fn drop(&mut self) {
        for handle in &self.handles {
            unsafe {
                let _ = CloseHandle(*handle);
            }
        }
    }
}

impl Ring {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self, String> {
        let mut ring = Self {
            width,
            height,
            targets: Vec::new(),
            _textures: Vec::new(),
            handles: Vec::new(),
        };
        for _ in 0..SCREEN_SLOTS {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_UNORDERED_ACCESS.0
                    | D3D11_BIND_RENDER_TARGET.0
                    | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED.0)
                    as u32,
            };
            let mut texture = None;
            unsafe {
                device
                    .CreateTexture2D(&desc, None, Some(&mut texture))
                    .map_err(failed("cannot create a screen texture"))?;
            }
            let texture = texture.ok_or("no screen texture")?;
            // Not named, and with no security of its own: only a handle the service
            // copies reaches another process.
            let handle = unsafe {
                texture.cast::<IDXGIResource1>().and_then(|r| {
                    r.CreateSharedHandle(
                        None,
                        DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                        PCWSTR::null(),
                    )
                })
            }
            .map_err(failed("cannot share a screen texture"))?;
            ring.handles.push(handle);
            let mut view = None;
            unsafe {
                device
                    .CreateUnorderedAccessView(&texture, None, Some(&mut view))
                    .map_err(failed("screen texture view"))?;
            }
            ring.targets.push(view.ok_or("no screen texture view")?);
            ring._textures.push(texture);
        }
        Ok(ring)
    }
}

/// The desktop image Duplication last gave, with a view to read it.
struct Source {
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
}

pub struct Capture {
    output: IDXGIOutput,
    adapter: (i32, u32),
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    shader: ID3D11ComputeShader,
    params: ID3D11Buffer,
    /// The format the shader was last set up for.
    format: Option<DXGI_FORMAT>,
    /// Duplication usually hands out the same texture each time: its view is kept.
    source: Option<Source>,
    done: ID3D11Query,
    /// Waited on instead of `done`, where the device has fences: blocks without
    /// spinning.
    fence: Option<crate::gpu_fence::Fence>,
    ring: Ring,
    next: usize,
}

// Used by one thread at a time; the device is multithread-protected.
unsafe impl Send for Capture {}

fn wide(text: &[u16]) -> String {
    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}

/// The first output attached to this session's desktop, with its adapter.
fn attached_output() -> Result<(IDXGIAdapter1, IDXGIOutput), String> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(failed("DXGI factory"))?;
        for a in 0.. {
            let adapter = match factory.EnumAdapters1(a) {
                Ok(adapter) => adapter,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(format!("adapter {a}: {e}")),
            };
            for o in 0.. {
                let output = match adapter.EnumOutputs(o) {
                    Ok(output) => output,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(e) => return Err(format!("output {o}: {e}")),
                };
                if output
                    .GetDesc()
                    .is_ok_and(|d| d.AttachedToDesktop.as_bool())
                {
                    return Ok((adapter, output));
                }
            }
        }
    }
    Err("no output is attached to this session's desktop".into())
}

/// Duplicates `output`: `DuplicateOutput1` (which can deliver HDR) if the system
/// has it, otherwise `DuplicateOutput` (always 8-bit BGRA).
fn duplicate(
    output: &IDXGIOutput,
    device: &ID3D11Device,
) -> Result<IDXGIOutputDuplication, String> {
    unsafe {
        let first = match output.cast::<IDXGIOutput5>() {
            Ok(output5) => match output5.DuplicateOutput1(
                device,
                0,
                &[DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT],
            ) {
                Ok(duplication) => return Ok(duplication),
                Err(e) => format!("DuplicateOutput1 failed: {e}"),
            },
            Err(_) => "DuplicateOutput1 is not available".to_string(),
        };
        let output1: IDXGIOutput1 = output
            .cast()
            .map_err(|e| format!("{first}; IDXGIOutput1: {e}"))?;
        output1
            .DuplicateOutput(device)
            .map_err(|e| format!("{first}; DuplicateOutput failed: {e}"))
    }
}

fn blob_text(blob: &ID3DBlob) -> String {
    unsafe {
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        String::from_utf8_lossy(bytes)
            .trim_end_matches('\0')
            .to_string()
    }
}

fn convert_shader(device: &ID3D11Device) -> Result<ID3D11ComputeShader, String> {
    unsafe {
        let (mut code, mut errors): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
        let compiled = D3DCompile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            s!("capture.hlsl"),
            None,
            None::<&ID3DInclude>,
            s!("main"),
            s!("cs_5_0"),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        );
        if let Err(e) = compiled {
            let detail = errors.map(|b| blob_text(&b)).unwrap_or_default();
            return Err(format!("the capture shader did not compile: {e} {detail}"));
        }
        let code = code.ok_or("no shader code")?;
        let bytes =
            std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
        let mut shader = None;
        device
            .CreateComputeShader(bytes, None, Some(&mut shader))
            .map_err(failed("compute shader"))?;
        shader.ok_or_else(|| "no compute shader".into())
    }
}

impl Capture {
    /// Duplicates the session's desktop on the GPU it is on, and makes the ring.
    ///
    /// # Errors
    ///
    /// When the session has no desktop to duplicate here, or the GPU device or the
    /// ring's textures cannot be made.
    pub fn new() -> Result<Self, String> {
        // `DuplicateOutput1` needs it; already set is fine.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let (adapter, output) = attached_output()?;
        let luid = unsafe { adapter.GetDesc1() }
            .map(|d| (d.AdapterLuid.HighPart, d.AdapterLuid.LowPart))
            .map_err(failed("adapter"))?;
        let name = unsafe { adapter.GetDesc1() }
            .map(|d| wide(&d.Description))
            .unwrap_or_default();
        let adapter: IDXGIAdapter = adapter.cast().map_err(failed("adapter"))?;
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|e| format!("no Direct3D 11 device on {name}: {e}"))?;
        let device: ID3D11Device = device.ok_or("no device")?;
        let context: ID3D11DeviceContext = context.ok_or("no device context")?;
        if let Ok(multithread) = context.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = multithread.SetMultithreadProtected(true);
            }
        }
        let duplication = duplicate(&output, &device)?;
        let mode = unsafe { duplication.GetDesc() }.ModeDesc;
        let shader = convert_shader(&device)?;
        let mut params = None;
        unsafe {
            device
                .CreateBuffer(
                    &D3D11_BUFFER_DESC {
                        ByteWidth: 16,
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                        ..Default::default()
                    },
                    None,
                    Some(&mut params),
                )
                .map_err(failed("constant buffer"))?;
        }
        let mut done = None;
        unsafe {
            device
                .CreateQuery(
                    &D3D11_QUERY_DESC {
                        Query: D3D11_QUERY_EVENT,
                        MiscFlags: 0,
                    },
                    Some(&mut done),
                )
                .map_err(failed("query"))?;
        }
        let ring = Ring::new(&device, mode.Width, mode.Height)?;
        let fence = crate::gpu_fence::Fence::new(&device, &context, false)
            .ok()
            .flatten();
        Ok(Self {
            output,
            adapter: luid,
            device,
            context,
            duplication,
            shader,
            params: params.ok_or("no constant buffer")?,
            format: None,
            source: None,
            done: done.ok_or("no query")?,
            fence,
            ring,
            next: 0,
        })
    }

    /// The ring pictures are drawn into.
    pub fn ring(&self) -> RingInfo {
        RingInfo {
            width: self.ring.width,
            height: self.ring.height,
            adapter: self.adapter,
            handles: self.ring.handles.iter().map(|h| h.0 as u64).collect(),
        }
    }

    /// Waits up to `timeout_ms` for the screen to change, and draws a new picture
    /// into the next slot of the ring.
    ///
    /// # Errors
    ///
    /// When the duplication is lost (desktop switch, mode change or device removed) or
    /// the picture cannot be drawn; the caller then makes a new `Capture`.
    pub fn grab(&mut self, timeout_ms: u32) -> Result<Grab, String> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        match unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Grab::Unchanged),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                // A desktop switch or a mode change: duplicate again, at the new size.
                self.source = None;
                self.duplication = duplicate(&self.output, &self.device)?;
                return self.fit();
            }
            Err(e) => return Err(format!("AcquireNextFrame: {e}")),
        }
        let started = Instant::now();
        let result = if info.LastPresentTime == 0 {
            Ok(Grab::PointerOnly)
        } else {
            self.draw(resource)
        };
        unsafe {
            let _ = self.duplication.ReleaseFrame();
        }
        result.map(|grab| match grab {
            Grab::New { slot, .. } => Grab::New {
                slot,
                took: started.elapsed(),
            },
            other => other,
        })
    }

    /// Makes a new ring if the duplicated desktop's size is not the ring's.
    fn fit(&mut self) -> Result<Grab, String> {
        let mode = unsafe { self.duplication.GetDesc() }.ModeDesc;
        if (mode.Width, mode.Height) == (self.ring.width, self.ring.height) {
            return Ok(Grab::Restarted);
        }
        self.ring = Ring::new(&self.device, mode.Width, mode.Height)?;
        self.next = 0;
        Ok(Grab::Resized)
    }

    fn draw(&mut self, resource: Option<IDXGIResource>) -> Result<Grab, String> {
        let frame: ID3D11Texture2D = resource
            .ok_or("no desktop image")?
            .cast()
            .map_err(failed("the desktop image is not a texture"))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { frame.GetDesc(&mut desc) };
        if (desc.Width, desc.Height) != (self.ring.width, self.ring.height) {
            self.source = None;
            self.ring = Ring::new(&self.device, desc.Width, desc.Height)?;
            self.next = 0;
            return Ok(Grab::Resized);
        }
        if self.source.as_ref().is_none_or(|s| s.texture != frame) {
            let mut view = None;
            unsafe {
                self.device
                    .CreateShaderResourceView(&frame, None, Some(&mut view))
                    .map_err(failed("desktop image view"))?;
            }
            self.source = Some(Source {
                texture: frame,
                view: view.ok_or("no desktop image view")?,
            });
        }
        if self.format != Some(desc.Format) {
            let hdr = [
                u32::from(desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT),
                0,
                0,
                0,
            ];
            unsafe {
                self.context
                    .UpdateSubresource(&self.params, 0, None, hdr.as_ptr().cast(), 0, 0);
            }
            self.format = Some(desc.Format);
        }
        let source = self.source.as_ref().ok_or("no desktop image")?;
        let slot = self.next;
        let target = self.ring.targets[slot].clone();
        unsafe {
            let context = &self.context;
            context.CSSetShader(&self.shader, None);
            context.CSSetShaderResources(0, Some(&[Some(source.view.clone())]));
            context.CSSetUnorderedAccessViews(0, 1, Some(&Some(target)), None);
            context.CSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            context.Dispatch(
                self.ring.width.div_ceil(16),
                self.ring.height.div_ceil(16),
                1,
            );
            context.CSSetShaderResources(0, Some(&[None]));
            context.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
            if self.fence.is_none() {
                context.End(&self.done);
            }
        }
        // Done before it is announced: the manager copies it on another device.
        if let Some(fence) = &self.fence {
            let value = fence.signal_next()?;
            unsafe { self.context.Flush() };
            fence.wait(value)?;
        } else {
            unsafe { self.context.Flush() };
        }
        while self.fence.is_none() {
            let mut done = windows::core::BOOL(0);
            unsafe {
                self.context
                    .GetData(
                        &self.done,
                        Some(ptr::from_mut(&mut done).cast()),
                        size_of::<windows::core::BOOL>() as u32,
                        D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
                    )
                    .map_err(failed("query"))?;
            }
            if done.as_bool() {
                break;
            }
            std::thread::yield_now();
        }
        self.next = (slot + 1) % SCREEN_SLOTS;
        Ok(Grab::New {
            slot,
            took: Duration::ZERO,
        })
    }
}
