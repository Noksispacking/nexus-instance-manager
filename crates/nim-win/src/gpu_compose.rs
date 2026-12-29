//! The graphics pipeline's surfaces composed on the GPU (MS-RDPEGFX), for the open
//! instance: H.264 decoded by [`GpuH264`] and combined there, AVC444 included, and
//! every other surface command applied to the same textures, so no picture passes
//! through system memory. Pixel for pixel what IronRDP's CPU compositor makes
//! (`vendor/ironrdp-egfx`): the shaders in `shaders/compose.hlsl` port its code.
//!
//! Surfaces are RGBA8 textures. The service uses it with `gpu_compose = true` in
//! `service.toml`.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::collections::{HashMap, VecDeque};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{D3D_SRV_DIMENSION_TEXTURE2D, ID3DBlob, ID3DInclude};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BIND_UNORDERED_ACCESS, D3D11_BOX, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_READ,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_QUERY, D3D11_QUERY_DATA_TIMESTAMP_DISJOINT,
    D3D11_QUERY_DESC, D3D11_QUERY_EVENT, D3D11_QUERY_TIMESTAMP, D3D11_QUERY_TIMESTAMP_DISJOINT,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_SUBRESOURCE_DATA,
    D3D11_TEX2D_SRV, D3D11_TEX2D_UAV, D3D11_TEXTURE2D_DESC, D3D11_UAV_DIMENSION_TEXTURE2D,
    D3D11_UNORDERED_ACCESS_VIEW_DESC, D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, ID3D11Buffer, ID3D11ComputeShader, ID3D11Query, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11UnorderedAccessView,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UINT, DXGI_FORMAT_R8_UNORM,
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIResource1,
};
use windows::core::{Interface, PCSTR, PCWSTR, s};

use crate::gpu_fence::{Fence, ReadWaiter};
use crate::gpu_video::{GpuDevice, GpuH264, Picture, SharedGpu, Stopwatch};

fn failed(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

pub use nim_core::video::{Avc444Layout, Rect};
use nim_core::video::{Changed, CompositorTimes, GpuWait, Phase, SurfaceCompositor};

/// The kernels of `compose.hlsl`, compiled once per device ([`SharedGpu`]).
pub(crate) struct Kernels {
    main_view: ID3D11ComputeShader,
    aux_v1: ID3D11ComputeShader,
    aux_v2: ID3D11ComputeShader,
    convert444: ID3D11ComputeShader,
    convert420: ID3D11ComputeShader,
    fill: ID3D11ComputeShader,
}

/// The `Params` constant buffer.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Params {
    area: [u32; 4],
    luma: [u32; 4],
    view: [u32; 4],
    extra: [u32; 4],
}

/// A texture with the views the kernels use.
struct Plane {
    texture: ID3D11Texture2D,
    read: ID3D11ShaderResourceView,
    write: ID3D11UnorderedAccessView,
}

/// A surface's YUV 4:4:4 picture (avc444.rs's `Yuv444Frame`), padded to whole
/// macroblocks.
struct Yuv444 {
    y: Plane,
    u: Plane,
    v: Plane,
}

struct Surface {
    width: u16,
    height: u16,
    rgba: Plane,
    /// Made by the first AVC444 update.
    yuv: Option<Yuv444>,
    /// For reading changes back, made by the first.
    staging: Option<ID3D11Texture2D>,
}

/// A decoded picture copied where the kernels can read it.
struct View {
    size: (u32, u32),
    texture: ID3D11Texture2D,
    luma: ID3D11ShaderResourceView,
    chroma: ID3D11ShaderResourceView,
    /// The picture's own size, inside the texture.
    width: u32,
    height: u32,
}

struct Tile {
    texture: ID3D11Texture2D,
    width: u16,
    height: u16,
}

/// Every surface of one graphics pipeline, on the GPU.
///
/// Several compositors can share one [`SharedGpu`]: each sequence of calls that
/// sets the immediate context's state runs under the device's lock, taken once
/// per surface command (after decoding, which Media Foundation keeps apart
/// itself), so connections never see each other's bindings.
pub struct GpuCompositor {
    gpu: Arc<SharedGpu>,
    /// `gpu`'s device.
    device: GpuDevice,
    decoder: GpuH264,
    kernels: Arc<Kernels>,
    params: ID3D11Buffer,
    /// The main and auxiliary views of the update being applied.
    views: [Option<View>; 2],
    surfaces: HashMap<u16, Surface>,
    cache: HashMap<u16, Tile>,
    /// For copies within one surface: (width, height, texture).
    scratch: Option<(u16, u16, ID3D11Texture2D)>,
    /// What H.264 and copies changed on each surface since `take_changes`.
    dirty: HashMap<u16, Rect>,
    /// The graphics output's size.
    output: Option<(u16, u16)>,
    /// Where each surface mapped to the output has its top left.
    mapped: HashMap<u16, (u32, u32)>,
    /// Where the output goes when the manager draws it from the GPU.
    presenter: Option<Arc<dyn Presenter>>,
    screen: Option<Arc<SharedScreen>>,
    /// The slot the next picture goes into.
    next_slot: usize,
    /// The part of each slot that is out of date: what changed in the output since
    /// that slot was last presented into.
    slot_stale: [Stale; SCREEN_SLOTS],
    /// Pictures presented since the screen was made; picks the ones checked in
    /// debug builds.
    #[cfg(debug_assertions)]
    pictures: u64,
    /// Set while pictures go to the manager and not back to system memory: the
    /// next read-back reads everything.
    stale: bool,
    /// Whether the log already says nothing could be presented to this screen.
    empty_noted: bool,
    /// A picture was presented by `take_changes_nowait` since `take_presented`.
    presented_nowait: bool,
    /// Where the time went since `take_times`.
    times: CompositorTimes,
    /// Timestamps around each frame's GPU work.
    stamps: FrameStamps,
    /// A read-back the GPU is doing.
    reading: Option<Reading>,
    /// Signalled after each read-back, where the device has fences: waited on
    /// without spinning.
    read_fence: Option<Fence>,
    /// Woken when a read-back is done, for the connection's wait.
    read_waiter: Option<Arc<ReadWaiter>>,
    /// Whether the log already says pictures were skipped while the manager was
    /// behind.
    behind_noted: bool,
}

/// A read-back under way: the rectangle each surface's staging texture is
/// getting, and how to tell when the copies are done.
struct Reading {
    parts: Vec<(u16, Rect)>,
    done: ReadDone,
}

enum ReadDone {
    /// The compositor's read fence reaches this value.
    Fence(u64),
    /// Without fences: an event query.
    Query(ID3D11Query),
}

/// What [`GpuCompositor::present`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Presented {
    /// A picture went to the manager.
    Picture,
    /// Nothing is mapped to the output yet: nothing to present.
    Nothing,
    /// Every slot still holds a picture the manager has not copied: it is that
    /// far behind, so this picture is left out (the next one has everything).
    Behind,
}

/// Waits until the GPU has passed `query` (ended and flushed by the caller),
/// without holding the device between polls.
fn wait_for(device: &GpuDevice, query: &ID3D11Query) -> Result<(), String> {
    loop {
        let mut done = windows::core::BOOL(0);
        // SAFETY: `query` is a live query on this device, and `done` is a BOOL of the size
        // passed.
        unsafe {
            device
                .context
                .GetData(
                    query,
                    Some(ptr::from_mut(&mut done).cast()),
                    size_of::<windows::core::BOOL>() as u32,
                    D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
                )
                .map_err(failed("query"))?;
        }
        if done.as_bool() {
            return Ok(());
        }
        std::thread::yield_now();
    }
}

fn event_query(device: &GpuDevice) -> Result<ID3D11Query, String> {
    query(device, D3D11_QUERY_EVENT)
}

/// What part of a slot is out of date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stale {
    /// It holds the latest picture.
    Clean,
    /// This area of the output (output coordinates).
    Area(Rect),
    /// All of it: new textures, surfaces mapped or remade, or presenting
    /// resumed after reading back.
    Whole,
}

impl Stale {
    fn add(self, area: Rect) -> Self {
        match self {
            Stale::Clean => Stale::Area(area),
            Stale::Area(r) => Stale::Area(r.union(&area)),
            Stale::Whole => Stale::Whole,
        }
    }
}

/// Set by `set_full_present`: every present copies the whole output, as before
/// presents copied only what changed. For comparing.
static FULL_PRESENT: AtomicBool = AtomicBool::new(false);

/// With `true`, every picture presented to the manager is copied whole into its
/// slot (`full_present = true` in `service.toml`), not only what changed.
pub fn set_full_present(on: bool) {
    FULL_PRESENT.store(on, Ordering::Relaxed);
}

/// How many textures a [`SharedScreen`] presents into in turn. The manager copies
/// a picture out within a frame of its announcement, long before its slot comes
/// round again.
pub const SCREEN_SLOTS: usize = 4;

/// The last [`SharedScreen::generation`] made in this process: each is new, so the
/// manager never takes a reconnected instance's textures for its old ones.
static GENERATION: AtomicU32 = AtomicU32::new(0);

/// The textures an instance's output is presented into, shared by NT handle.
pub struct SharedScreen {
    pub generation: u32,
    pub width: u16,
    pub height: u16,
    /// The GPU they are on (its LUID: high part, low part).
    pub adapter: (i32, u32),
    textures: Vec<ID3D11Texture2D>,
    /// The NT handles, owned here.
    handles: Vec<HANDLE>,
    /// Shared fences, where the device has them (none for an agent's ring): `ready`
    /// is signalled with each picture's count once it is in its slot, and the
    /// manager's GPU waits for that before copying; the manager's GPU signals
    /// `released` with the count of each picture it copied.
    ready: Option<Fence>,
    released: Option<Fence>,
    /// `released` when the manager last opened the screen: once it is past
    /// this, the manager waits for `ready` and the service need not wait for its
    /// GPU before announcing.
    released_base: AtomicU64,
    /// The count of the picture in each slot (0: none the manager needs).
    slot_counts: [AtomicU64; SCREEN_SLOTS],
    /// Several managers draw it: `released` then says what one of them copied, not
    /// all, so it is not gone by.
    several: AtomicBool,
}

// SAFETY: the handles are process-wide; the textures are only copied into by the owning
// compositor, on its thread.
unsafe impl Send for SharedScreen {}
// SAFETY: as for Send: shared references only read the handle values and sizes.
unsafe impl Sync for SharedScreen {}

impl Drop for SharedScreen {
    fn drop(&mut self) {
        for handle in &self.handles {
            // SAFETY: each handle was made by CreateSharedHandle for this screen and is closed
            // only here.
            unsafe {
                let _ = CloseHandle(*handle);
            }
        }
    }
}

impl SharedScreen {
    fn new(device: &GpuDevice, generation: u32, width: u16, height: u16) -> Result<Self, String> {
        // Filled as made, so a failure part way still closes the handles made.
        let mut screen = Self {
            generation,
            width,
            height,
            adapter: (device.luid.HighPart, device.luid.LowPart),
            textures: Vec::new(),
            handles: Vec::new(),
            ready: None,
            released: None,
            released_base: AtomicU64::new(0),
            slot_counts: Default::default(),
            several: AtomicBool::new(false),
        };
        // Both or neither; without them the presenter waits for the GPU, as before.
        if let (Ok(Some(ready)), Ok(Some(released))) = (
            Fence::new(&device.device, &device.context, true),
            Fence::new(&device.device, &device.context, true),
        ) {
            screen.ready = Some(ready);
            screen.released = Some(released);
        }
        for _ in 0..SCREEN_SLOTS {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: u32::from(width),
                Height: u32::from(height),
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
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
            // SAFETY: `desc` and `texture` are locals that outlive the call; no initial data is
            // passed.
            unsafe {
                device
                    .device
                    .CreateTexture2D(&desc, None, Some(&mut texture))
                    .map_err(failed("cannot create a screen texture"))?;
            }
            let texture = texture.ok_or("no screen texture")?;
            // Not named, and with no security of its own: only a handle copied by
            // `handles_for` reaches another process.
            // SAFETY: `texture` is the live texture just made; no name or security attributes
            // are passed.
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
            screen.textures.push(texture);
            screen.handles.push(handle);
        }
        Ok(screen)
    }

    /// Another process's ring (`nexus-instance-manager-agent`'s, see [`crate::capture`]): its
    /// `handles`, valid in process `pid`, are copied into this one, under a new
    /// generation.
    ///
    /// # Errors
    ///
    /// When a handle cannot be copied from process `pid` or opened on this device; then
    /// nothing is adopted.
    pub fn adopt(
        pid: u32,
        handles: &[u64],
        width: u16,
        height: u16,
        adapter: (i32, u32),
    ) -> Result<Self, String> {
        if handles.is_empty() || handles.len() > SCREEN_SLOTS {
            return Err(format!("{} screen textures offered", handles.len()));
        }
        let mut screen = Self {
            generation: (GENERATION.fetch_add(1, Ordering::Relaxed) % 0xFF_FFFF) + 1,
            width,
            height,
            adapter,
            textures: Vec::new(),
            handles: Vec::with_capacity(handles.len()),
            // The agent waits for its GPU before announcing.
            ready: None,
            released: None,
            released_base: AtomicU64::new(0),
            slot_counts: Default::default(),
            several: AtomicBool::new(false),
        };
        // The agent runs as the instance's user: its values are checked (no
        // pseudo-handles), and what the handles are is checked where they are
        // opened (the manager's `gpu_import`).
        screen.handles = crate::handles::take_from(pid, handles, "the agent's process")?
            .into_iter()
            .map(crate::handles::OwnedHandle::into_raw)
            .collect();
        Ok(screen)
    }

    /// Copies of the handles, valid in process `pid`, which then owns them.
    /// All or none: on a failure, the copies already made there are closed.
    ///
    /// # Errors
    ///
    /// When a handle cannot be copied into process `pid`.
    pub fn handles_for(&self, pid: u32) -> Result<Vec<u64>, String> {
        crate::handles::hand_to(pid, &self.handles, "the manager's process")
    }

    /// Copies of the `ready` and `released` fence handles, valid in process `pid`,
    /// which then owns them; `None` without fences.
    ///
    /// # Errors
    ///
    /// When a fence handle cannot be copied into process `pid`.
    pub fn fence_handles_for(&self, pid: u32) -> Result<Option<(u64, u64)>, String> {
        let (Some(ready), Some(released)) = (&self.ready, &self.released) else {
            return Ok(None);
        };
        // Both or neither: a failure closes the copy already made there.
        let theirs = crate::handles::hand_to(
            pid,
            &[ready.shared()?, released.shared()?],
            "the manager's process",
        )?;
        Ok(Some((theirs[0], theirs[1])))
    }

    /// The manager (re)opened the textures: no slot holds a picture it still
    /// needs, and it has not copied anything since.
    pub fn opened(&self) {
        if let Some(released) = &self.released {
            self.released_base
                .store(released.completed(), Ordering::Relaxed);
        }
        for count in &self.slot_counts {
            count.store(0, Ordering::Relaxed);
        }
    }

    /// Notes how many managers draw the screen now. Back to one, it counts as opened
    /// anew: what the others copied says nothing about it.
    fn drawn_by(&self, managers: usize) {
        let several = managers > 1;
        if self.several.swap(several, Ordering::Relaxed) && !several {
            self.opened();
        }
    }

    /// The count of the last picture the manager copied, once it has copied one
    /// since opening the textures (so it is known to wait for `ready`).
    fn released(&self) -> Option<u64> {
        if self.several.load(Ordering::Relaxed) {
            return None;
        }
        let completed = self.released.as_ref()?.completed();
        // u64::MAX: its device was lost; the reconnection makes new textures.
        (completed > self.released_base.load(Ordering::Relaxed) && completed != u64::MAX)
            .then_some(completed)
    }
}

/// Where an instance's output goes when the manager draws it from the GPU.
pub trait Presenter: Send + Sync {
    /// Whether the manager draws the screen from the GPU now: pictures are then
    /// presented, and nothing is read back.
    fn wanted(&self) -> bool;
    /// How many managers draw it from the GPU now. With more than one, pictures go
    /// round the slots and are finished before they are announced, as without fences.
    fn managers(&self) -> usize {
        1
    }
    /// Whether every frame is presented (the open instance), rather than one
    /// picture each time the connection wants one (a preview).
    fn every_frame(&self) -> bool {
        true
    }
    /// New textures, after the output's size changed, or why there are none: the
    /// manager then reads the frame bus.
    fn screen(&self, screen: Result<Arc<SharedScreen>, String>);
    /// The count the next picture will be announced with.
    fn next_count(&self) -> u32 {
        1
    }
    /// Picture `count` is in `slot` of textures `generation`: finished, or with
    /// the textures' `ready` fence signalled with `count` once it is. `changed` is
    /// the area of the output that differs from the previous picture of
    /// `generation` (empty if nothing does); `None` when that is not known, and
    /// then the whole picture should be taken.
    fn presented(&self, generation: u32, slot: usize, count: u32, changed: Option<Rect>);
    /// The compositor that made textures `generation` is gone (its connection
    /// ended).
    fn gone(&self, _generation: u32) {}
    /// Something worth a line in the service's log.
    fn note(&self, _message: String) {}
    /// A new connection is about to make its compositor: textures from an earlier
    /// one are no longer fed, even if it cannot make one.
    fn connecting(&self) {}
}

impl Drop for GpuCompositor {
    fn drop(&mut self) {
        if let (Some(presenter), Some(screen)) = (&self.presenter, &self.screen) {
            presenter.gone(screen.generation);
        }
    }
}

// SAFETY: the device is multithread-protected; `&mut self` keeps the rest to one thread.
unsafe impl Send for GpuCompositor {}

impl GpuCompositor {
    /// On a device of its own.
    ///
    /// # Errors
    ///
    /// When the device's H.264 decoder or the compositor's shaders cannot be made.
    pub fn new(device: &GpuDevice) -> Result<Self, String> {
        Self::on(Arc::new(SharedGpu::with_device(device.clone())?))
    }

    /// On `gpu`'s device, which other compositors may share; with a decoder of its
    /// own.
    ///
    /// # Errors
    ///
    /// When the H.264 decoder or the compositor's shaders cannot be made on that
    /// device.
    pub fn on(gpu: Arc<SharedGpu>) -> Result<Self, String> {
        let device = gpu.device().clone();
        let decoder = GpuH264::on(&gpu)?;
        let kernels = shared_kernels(&gpu)?;
        let mut params = None;
        // SAFETY: the description and `params` are locals that outlive the call; no initial
        // data is passed.
        unsafe {
            device
                .device
                .CreateBuffer(
                    &D3D11_BUFFER_DESC {
                        ByteWidth: size_of::<Params>() as u32,
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                        CPUAccessFlags: 0,
                        MiscFlags: 0,
                        StructureByteStride: 0,
                    },
                    None,
                    Some(&mut params),
                )
                .map_err(failed("constant buffer"))?;
        }
        // On the shared device too: each compositor signals its own fence.
        let read_fence = Fence::new(&device.device, &device.context, false)
            .ok()
            .flatten();
        Ok(Self {
            gpu,
            device,
            decoder,
            kernels,
            params: params.ok_or("no constant buffer")?,
            views: [None, None],
            surfaces: HashMap::new(),
            cache: HashMap::new(),
            scratch: None,
            dirty: HashMap::new(),
            output: None,
            mapped: HashMap::new(),
            presenter: None,
            screen: None,
            next_slot: 0,
            slot_stale: [Stale::Whole; SCREEN_SLOTS],
            #[cfg(debug_assertions)]
            pictures: 0,
            stale: false,
            empty_noted: false,
            presented_nowait: false,
            times: CompositorTimes::default(),
            stamps: FrameStamps::default(),
            reading: None,
            read_fence,
            read_waiter: ReadWaiter::new().map(Arc::new),
            behind_noted: false,
        })
    }

    pub fn device(&self) -> &GpuDevice {
        &self.device
    }

    /// Runs `commands` holding the device, so no other connection's calls come
    /// between them, inside a pair of GPU timestamps.
    fn guarded<T>(&mut self, commands: impl FnOnce(&mut Self) -> T) -> T {
        let _held = self.gpu.lock();
        let stamp = self.stamps.begin(&self.gpu);
        let result = commands(self);
        if let Some(stamp) = stamp {
            self.stamps.end(&self.device, stamp);
        }
        result
    }

    /// Adds the GPU time of frames whose timestamps are ready to `times`.
    fn collect_stamps(&mut self) {
        let _held = self.gpu.lock();
        self.stamps.frame_end();
        if let Some((span, frames)) = self.stamps.collect(&self.gpu) {
            self.times.gpu_span += span;
            self.times.gpu_frames += frames;
        }
    }

    /// Presents the output to `presenter` while it wants it.
    #[must_use]
    pub fn with_presenter(mut self, presenter: Arc<dyn Presenter>) -> Self {
        self.presenter = Some(presenter);
        self
    }

    /// The graphics output's size: textures to present into are made for it.
    pub fn output(&mut self, width: u16, height: u16) {
        if self.output == Some((width, height)) && self.screen.is_some() {
            return;
        }
        self.output = Some((width, height));
        let Some(presenter) = &self.presenter else {
            return;
        };
        // 24 bits on the frame bus; 0 is never used.
        let generation = (GENERATION.fetch_add(1, Ordering::Relaxed) % 0xFF_FFFF) + 1;
        self.screen = None;
        self.empty_noted = false;
        let screen = SharedScreen::new(&self.device, generation, width, height).map(Arc::new);
        self.screen = screen.as_ref().ok().cloned();
        presenter.screen(screen);
        self.next_slot = 0;
        self.invalidate_slots();
        self.behind_noted = false;
    }

    /// MapSurfaceToOutput.
    pub fn map_surface(&mut self, id: u16, x: u32, y: u32) {
        if self.mapped.insert(id, (x, y)) != Some((x, y)) {
            self.invalidate_slots();
        }
    }

    /// Every slot is out of date everywhere: the output's layout changed.
    fn invalidate_slots(&mut self) {
        self.slot_stale = [Stale::Whole; SCREEN_SLOTS];
    }

    /// Surface `id`'s RGBA texture and size.
    pub fn surface(&self, id: u16) -> Option<(&ID3D11Texture2D, u16, u16)> {
        self.surfaces
            .get(&id)
            .map(|s| (&s.rgba.texture, s.width, s.height))
    }

    /// ResetGraphics: every surface goes; the cache stays.
    pub fn reset(&mut self) {
        self.surfaces.clear();
        self.dirty.clear();
        self.mapped.clear();
        self.invalidate_slots();
    }

    /// # Errors
    ///
    /// When the surface's textures cannot be made (for example, the device was
    /// removed).
    pub fn create_surface(&mut self, id: u16, width: u16, height: u16) -> Result<(), String> {
        let rgba = plane(
            &self.device,
            u32::from(width),
            u32::from(height),
            DXGI_FORMAT_R8G8B8A8_UNORM,
            0,
            4,
        )?;
        self.surfaces.insert(
            id,
            Surface {
                width,
                height,
                rgba,
                yuv: None,
                staging: None,
            },
        );
        if self.mapped.contains_key(&id) {
            self.invalidate_slots();
        }
        Ok(())
    }

    pub fn delete_surface(&mut self, id: u16) {
        self.surfaces.remove(&id);
        self.dirty.remove(&id);
        if self.mapped.remove(&id).is_some() {
            self.invalidate_slots();
        }
    }

    /// Notes that `area` (already clipped) of `surface` changed.
    fn touch(&mut self, surface: u16, area: Rect) {
        self.dirty
            .entry(surface)
            .and_modify(|r| *r = r.union(&area))
            .or_insert(area);
    }

    /// Decodes `access_unit` into view `slot`.
    fn decode(&mut self, slot: usize, access_unit: &[u8]) -> Result<(), String> {
        let clock = Stopwatch::start();
        let picture = self.decoder.decode(access_unit);
        self.times.decode += clock.phase();
        let picture = picture?.ok_or("the decoder has no picture for this frame yet")?;
        self.copy_view(slot, &picture)
    }

    fn copy_view(&mut self, slot: usize, picture: &Picture) -> Result<(), String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `picture.texture` is a live texture and `desc` a local it writes.
        unsafe { picture.texture.GetDesc(&mut desc) };
        let size = (desc.Width, desc.Height);
        if self.views[slot].as_ref().is_none_or(|v| v.size != size) {
            self.views[slot] = Some(view(&self.device, size)?);
        }
        let view = self.views[slot].as_mut().ok_or("no view")?;
        view.width = picture.width;
        view.height = picture.height;
        // SAFETY: both textures are live; the source box is the picture's, which lies inside
        // its texture, and the view was made at least that size.
        unsafe {
            self.device.context.CopySubresourceRegion(
                &view.texture,
                0,
                0,
                0,
                0,
                &picture.texture,
                picture.index,
                None,
            );
        }
        Ok(())
    }

    /// An AVC420 update (client.rs `decode_avc420`).
    ///
    /// # Errors
    ///
    /// When the update names an unknown surface, or decoding or drawing it fails on the
    /// GPU.
    pub fn avc420(
        &mut self,
        surface: u16,
        destination: Rect,
        regions: &[Rect],
        access_unit: &[u8],
    ) -> Result<(), String> {
        self.decode(0, access_unit)?;
        self.guarded(|c| c.compose420(surface, destination, regions))
    }

    fn compose420(
        &mut self,
        surface: u16,
        destination: Rect,
        regions: &[Rect],
    ) -> Result<(), String> {
        let (width, height) = {
            let s = self.surfaces.get(&surface).ok_or("unknown surface")?;
            (s.width, s.height)
        };
        let view = self.views[0].as_ref().ok_or("no view")?;
        let (view_width, view_height) = (view.width, view.height);
        if view_width < u32::from(destination.width())
            || view_height < u32::from(destination.height())
        {
            return Err("decoded frame smaller than destination rectangle".into());
        }
        // (area, where in the picture it starts)
        let mut jobs = Vec::new();
        if regions.is_empty() {
            if let Some(area) = destination.clip(width, height) {
                jobs.push((area, [0, 0]));
            }
        } else {
            let frame_w = u16::try_from(view_width).unwrap_or(u16::MAX);
            let frame_h = u16::try_from(view_height).unwrap_or(u16::MAX);
            for region in regions {
                if let Some(area) = region.clip(width.min(frame_w), height.min(frame_h)) {
                    jobs.push((area, [u32::from(area.left), u32::from(area.top)]));
                }
            }
        }
        for (area, origin) in jobs {
            self.touch(surface, area);
            let view = self.views[0].as_ref().ok_or("no view")?;
            let rgba = &self.surfaces.get(&surface).ok_or("unknown surface")?.rgba;
            self.run(
                &self.kernels.convert420,
                Params {
                    area: area_of(area),
                    luma: [origin[0], origin[1], 0, 0],
                    view: [view_width, view_height, 0, 0],
                    extra: [0; 4],
                },
                [
                    Some(view.luma.clone()),
                    Some(view.chroma.clone()),
                    None,
                    None,
                    None,
                ],
                [None, None, None, Some(rgba.write.clone())],
            );
        }
        Ok(())
    }

    /// An AVC444 or AVC444v2 update (client.rs `decode_avc444`): both views decoded
    /// in order, combined within their own rectangles, then those rectangles
    /// converted.
    ///
    /// # Errors
    ///
    /// When the update names an unknown surface, or decoding or combining a view fails
    /// on the GPU.
    pub fn avc444(
        &mut self,
        surface: u16,
        layout: Avc444Layout,
        main: Option<(&[u8], &[Rect])>,
        auxiliary: Option<(&[u8], &[Rect])>,
    ) -> Result<(), String> {
        let (width, height) = {
            let s = self.surfaces.get(&surface).ok_or("unknown surface")?;
            (s.width, s.height)
        };
        if let Some((unit, _)) = main {
            self.decode(0, unit)?;
        }
        if let Some((unit, _)) = auxiliary {
            self.decode(1, unit)?;
        }
        let main = main.map(|(_, rects)| rects);
        let auxiliary = auxiliary.map(|(_, rects)| rects);
        self.guarded(|c| c.compose444(surface, (width, height), layout, main, auxiliary))
    }

    fn compose444(
        &mut self,
        surface: u16,
        (width, height): (u16, u16),
        layout: Avc444Layout,
        main: Option<&[Rect]>,
        auxiliary: Option<&[Rect]>,
    ) -> Result<(), String> {
        if self.surfaces.get(&surface).is_some_and(|s| s.yuv.is_none()) {
            let yuv = yuv444(&self.device, width, height)?;
            if let Some(s) = self.surfaces.get_mut(&surface) {
                s.yuv = Some(yuv);
            }
        }
        let s = self.surfaces.get(&surface).ok_or("unknown surface")?;
        let yuv = s.yuv.as_ref().ok_or("no YUV picture")?;
        let planes = [
            Some(yuv.y.write.clone()),
            Some(yuv.u.write.clone()),
            Some(yuv.v.write.clone()),
            None,
        ];
        if let Some(rects) = main {
            let view = self.views[0].as_ref().ok_or("no view")?;
            for rect in rects {
                let Some(area) = chroma_block_area(rect, width, height) else {
                    continue;
                };
                self.run(
                    &self.kernels.main_view,
                    Params {
                        area,
                        luma: [
                            u32::from(rect.left),
                            u32::from(rect.top),
                            u32::from(rect.right),
                            u32::from(rect.bottom.min(height)),
                        ],
                        view: [view.width, view.height, 0, 0],
                        extra: [0; 4],
                    },
                    [
                        Some(view.luma.clone()),
                        Some(view.chroma.clone()),
                        None,
                        None,
                        None,
                    ],
                    planes.clone(),
                );
            }
        }
        if let Some(rects) = auxiliary {
            let view = self.views[1].as_ref().ok_or("no view")?;
            // avc444.rs `v2_view_width`: the coded width, whole macroblocks.
            let half = view.width.next_multiple_of(16) / 2;
            let kernel = match layout {
                Avc444Layout::V1 => &self.kernels.aux_v1,
                Avc444Layout::V2 => &self.kernels.aux_v2,
            };
            for rect in rects {
                let Some(area) = chroma_block_area(rect, width, height) else {
                    continue;
                };
                self.run(
                    kernel,
                    Params {
                        area,
                        luma: [0; 4],
                        view: [view.width, view.height, half, half / 2],
                        extra: [0; 4],
                    },
                    [
                        Some(view.luma.clone()),
                        Some(view.chroma.clone()),
                        None,
                        None,
                        None,
                    ],
                    [
                        None,
                        Some(yuv.u.write.clone()),
                        Some(yuv.v.write.clone()),
                        None,
                    ],
                );
            }
        }
        let mut painted = Vec::new();
        for rect in main
            .iter()
            .chain(auxiliary.iter())
            .flat_map(|rects| rects.iter())
        {
            let Some(area) = rect.clip(width, height) else {
                continue;
            };
            if painted.contains(&area) {
                continue;
            }
            painted.push(area);
            self.run(
                &self.kernels.convert444,
                Params {
                    area: area_of(area),
                    ..Default::default()
                },
                [
                    None,
                    None,
                    Some(yuv.y.read.clone()),
                    Some(yuv.u.read.clone()),
                    Some(yuv.v.read.clone()),
                ],
                [None, None, None, Some(s.rgba.write.clone())],
            );
        }
        for area in painted {
            self.touch(surface, area);
        }
        Ok(())
    }

    /// SolidFill: opaque `rgb` in each rectangle.
    pub fn solid_fill(&mut self, surface: u16, rgb: [u8; 3], rects: &[Rect]) {
        self.guarded(|c| c.solid_fill_now(surface, rgb, rects));
    }

    fn solid_fill_now(&mut self, surface: u16, rgb: [u8; 3], rects: &[Rect]) {
        let Some(s) = self.surfaces.get(&surface) else {
            return;
        };
        for rect in rects {
            let Some(area) = rect.clip(s.width, s.height) else {
                continue;
            };
            let color = u32::from(rgb[0]) | u32::from(rgb[1]) << 8 | u32::from(rgb[2]) << 16;
            self.run(
                &self.kernels.fill,
                Params {
                    area: area_of(area),
                    extra: [0, 0, color, 0],
                    ..Default::default()
                },
                [None, None, None, None, None],
                [None, None, None, Some(s.rgba.write.clone())],
            );
        }
    }

    /// Decoded pixels (RGBA, `rect`'s size, tightly packed) into a rectangle.
    pub fn bitmap(&mut self, surface: u16, rect: Rect, rgba: &[u8]) {
        self.guarded(|c| c.bitmap_now(surface, rect, rgba));
    }

    fn bitmap_now(&mut self, surface: u16, rect: Rect, rgba: &[u8]) {
        let Some(s) = self.surfaces.get(&surface) else {
            return;
        };
        let Some(area) = rect.clip(s.width, s.height) else {
            return;
        };
        let pitch = usize::from(rect.width()) * 4;
        if rgba.len() < pitch * usize::from(area.height()) {
            return;
        }
        // SAFETY: `rgba` holds `pitch` bytes for each of the area's rows (checked above), and
        // the box is clipped to the texture.
        unsafe {
            self.device.context.UpdateSubresource(
                &s.rgba.texture,
                0,
                Some(&box_of(area)),
                rgba.as_ptr().cast(),
                pitch as u32,
                0,
            );
        }
    }

    /// SurfaceToSurface: `source` of surface `from` copied to each point of `to`.
    pub fn surface_to_surface(&mut self, from: u16, to: u16, source: Rect, points: &[(u16, u16)]) {
        self.guarded(|c| c.surface_to_surface_now(from, to, source, points));
    }

    fn surface_to_surface_now(&mut self, from: u16, to: u16, source: Rect, points: &[(u16, u16)]) {
        let Some(src) = self.surfaces.get(&from) else {
            return;
        };
        let Some(source) = source.clip(src.width, src.height) else {
            return;
        };
        let (w, h) = (source.width(), source.height());
        // Through a scratch texture: the regions may overlap (a scroll).
        if self
            .scratch
            .as_ref()
            .is_none_or(|(sw, sh, _)| *sw < w || *sh < h)
        {
            let (sw, sh) = self
                .scratch
                .as_ref()
                .map_or((w, h), |(sw, sh, _)| ((*sw).max(w), (*sh).max(h)));
            match texture(
                &self.device,
                u32::from(sw),
                u32::from(sh),
                DXGI_FORMAT_R8G8B8A8_UNORM,
                0,
                None,
            ) {
                Ok(t) => self.scratch = Some((sw, sh, t)),
                Err(_) => return,
            }
        }
        let Some((_, _, scratch)) = &self.scratch else {
            return;
        };
        let context = &self.device.context;
        // SAFETY: both resources are live; the boxes are clipped to the textures they name, and
        // D3D11 ignores a copy that falls outside.
        unsafe {
            context.CopySubresourceRegion(
                scratch,
                0,
                0,
                0,
                0,
                &src.rgba.texture,
                0,
                Some(&box_of(source)),
            );
        }
        let Some(dst) = self.surfaces.get(&to) else {
            return;
        };
        let mut touched = Vec::new();
        for &(x, y) in points {
            let target = Rect {
                left: x,
                top: y,
                right: x.saturating_add(w),
                bottom: y.saturating_add(h),
            };
            let Some(clipped) = target.clip(dst.width, dst.height) else {
                continue;
            };
            let part = Rect {
                left: 0,
                top: 0,
                right: clipped.width(),
                bottom: clipped.height(),
            };
            // SAFETY: both resources are live; the box is clipped to the destination.
            unsafe {
                context.CopySubresourceRegion(
                    &dst.rgba.texture,
                    0,
                    u32::from(x),
                    u32::from(y),
                    0,
                    scratch,
                    0,
                    Some(&box_of(part)),
                );
            }
            touched.push(clipped);
        }
        for area in touched {
            self.touch(to, area);
        }
    }

    /// SurfaceToCache: `source` of `surface` into cache `slot`.
    pub fn surface_to_cache(&mut self, surface: u16, slot: u16, source: Rect) {
        self.guarded(|c| c.surface_to_cache_now(surface, slot, source));
    }

    fn surface_to_cache_now(&mut self, surface: u16, slot: u16, source: Rect) {
        self.cache.remove(&slot);
        let Some(s) = self.surfaces.get(&surface) else {
            return;
        };
        let Some(source) = source.clip(s.width, s.height) else {
            return;
        };
        let Ok(tile) = texture(
            &self.device,
            u32::from(source.width()),
            u32::from(source.height()),
            DXGI_FORMAT_R8G8B8A8_UNORM,
            0,
            None,
        ) else {
            return;
        };
        // SAFETY: both resources are live; the boxes are clipped to the textures they name.
        unsafe {
            self.device.context.CopySubresourceRegion(
                &tile,
                0,
                0,
                0,
                0,
                &s.rgba.texture,
                0,
                Some(&box_of(source)),
            );
        }
        self.cache.insert(
            slot,
            Tile {
                texture: tile,
                width: source.width(),
                height: source.height(),
            },
        );
    }

    /// CacheToSurface: cache `slot` drawn at each point.
    pub fn cache_to_surface(&mut self, slot: u16, surface: u16, points: &[(u16, u16)]) {
        self.guarded(|c| c.cache_to_surface_now(slot, surface, points));
    }

    fn cache_to_surface_now(&mut self, slot: u16, surface: u16, points: &[(u16, u16)]) {
        let (Some(tile), Some(s)) = (self.cache.get(&slot), self.surfaces.get(&surface)) else {
            return;
        };
        let mut touched = Vec::new();
        for &(x, y) in points {
            let target = Rect {
                left: x,
                top: y,
                right: x.saturating_add(tile.width),
                bottom: y.saturating_add(tile.height),
            };
            let Some(clipped) = target.clip(s.width, s.height) else {
                continue;
            };
            let part = Rect {
                left: 0,
                top: 0,
                right: clipped.width(),
                bottom: clipped.height(),
            };
            // SAFETY: both resources are live; the box is clipped to the destination.
            unsafe {
                self.device.context.CopySubresourceRegion(
                    &s.rgba.texture,
                    0,
                    u32::from(x),
                    u32::from(y),
                    0,
                    &tile.texture,
                    0,
                    Some(&box_of(part)),
                );
            }
            touched.push(clipped);
        }
        for area in touched {
            self.touch(surface, area);
        }
    }

    pub fn evict_cache_entry(&mut self, slot: u16) {
        self.cache.remove(&slot);
    }

    /// The frame's end. While the presenter wants the screen, presents the output
    /// and reads nothing back; otherwise reads back what H.264 and copies changed
    /// since the last call (one rectangle per surface, holding every change), and
    /// everything after presenting. Waits for the GPU.
    ///
    /// # Errors
    ///
    /// When the GPU work or the read-back fails (for example, the device was removed).
    pub fn take_changes(&mut self) -> Result<Vec<Changed>, String> {
        self.times.frames += 1;
        // A read-back under way is dropped; what it was reading is read again.
        if let Some(reading) = self.reading.take() {
            for (id, rect) in reading.parts {
                self.touch(id, rect);
            }
        }
        self.collect_stamps();
        if self.presenter.as_ref().is_some_and(|p| p.wanted()) {
            // The first picture since the manager asked: checked and reported.
            let first = !self.stale;
            match self.present(first)? {
                Presented::Picture => {
                    self.dirty.clear();
                    self.stale = true;
                    return Ok(Vec::new());
                }
                // Left out: what changed stays marked, for the next picture.
                Presented::Behind => {
                    self.stale = true;
                    return Ok(Vec::new());
                }
                Presented::Nothing => {}
            }
            // Nothing mapped to the output yet: the frame bus stays current.
        }
        self.mark_stale();
        self.read_changes()
    }

    /// As `take_changes` when not presenting, without waiting: the first call
    /// starts the read-back and the GPU does it while the caller gets on; `None`
    /// until it is done, then what changed up to the call that started it.
    ///
    /// While the manager draws a preview from the GPU, presents instead (and
    /// hands back nothing to read): one picture each time the connection wants one.
    ///
    /// # Errors
    ///
    /// When the GPU work, the present or the read-back fails.
    pub fn take_changes_nowait(&mut self) -> Result<Option<Vec<Changed>>, String> {
        if self.reading.is_none() {
            self.collect_stamps();
            if self.presenter.as_ref().is_some_and(|p| p.wanted()) {
                let first = !self.stale;
                let presented = self.present(first)?;
                if presented != Presented::Nothing {
                    // Left out while the manager is behind: what changed stays
                    // marked, for the next picture.
                    if presented == Presented::Picture {
                        self.dirty.clear();
                    }
                    self.stale = true;
                    // A picture left out while the manager is behind counts too:
                    // the next is due at the next interval, as after any other.
                    self.presented_nowait = true;
                    return Ok(Some(Vec::new()));
                }
                // Nothing mapped to the output yet: the frame bus stays current.
            }
            self.mark_stale();
            self.start_read()?;
        }
        self.finish_read(false)
    }

    /// Copies what changed in the surfaces mapped to the output since the next
    /// free slot was last presented into, and tells the presenter.
    ///
    /// With fences, once the manager has copied a picture (and so waits on its GPU
    /// for each), the picture is announced at once: the `ready` fence tells the
    /// manager's GPU when it is in its slot. Until then, and without fences, the
    /// GPU is waited for first (without holding the device), as the manager copies
    /// whatever is in the slot.
    ///
    /// `Nothing` if nothing is mapped to the output, and then nothing is presented.
    /// `Behind` if every slot still holds a picture the manager has not copied; the
    /// caller keeps what changed for the next picture. With `check` (the first
    /// picture since reading back), the whole output is copied, and what the
    /// picture holds is reported through the presenter.
    fn present(&mut self, check: bool) -> Result<Presented, String> {
        let (Some(screen), Some(presenter)) = (self.screen.clone(), self.presenter.clone()) else {
            return Ok(Presented::Nothing);
        };
        let full = Rect {
            left: 0,
            top: 0,
            right: screen.width,
            bottom: screen.height,
        };
        // Where each surface mapped to the output lands in it, in the order the
        // copies have always been made, so overlaps resolve the same way.
        let placed: Vec<(u16, u16, u16, Rect)> = self
            .mapped
            .iter()
            .filter_map(|(id, &(x, y))| {
                let s = self.surfaces.get(id)?;
                let (x, y) = (u16::try_from(x).ok()?, u16::try_from(y).ok()?);
                if x >= screen.width || y >= screen.height {
                    return None;
                }
                let on = Rect {
                    left: x,
                    top: y,
                    right: x + s.width.min(screen.width - x),
                    bottom: y + s.height.min(screen.height - y),
                };
                (on.width() > 0 && on.height() > 0).then_some((*id, x, y, on))
            })
            .collect();
        if placed.is_empty() {
            if check && !std::mem::replace(&mut self.empty_noted, true) {
                presenter.note(format!(
                    "nothing to present yet: {} surfaces, {} mapped to the {}x{} output",
                    self.surfaces.len(),
                    self.mapped.len(),
                    screen.width,
                    screen.height
                ));
            }
            return Ok(Presented::Nothing);
        }
        // The slots the manager is done with: those whose picture it copied, or a
        // later one (it only ever copies the newest, in order on its GPU).
        screen.drawn_by(presenter.managers());
        let released = screen.released();
        let mut slot = self.next_slot % SCREEN_SLOTS;
        if let Some(released) = released {
            let free = (0..SCREEN_SLOTS)
                .map(|i| (slot + i) % SCREEN_SLOTS)
                .find(|&k| screen.slot_counts[k].load(Ordering::Relaxed) <= released);
            match free {
                Some(k) => slot = k,
                None => {
                    if !std::mem::replace(&mut self.behind_noted, true) {
                        presenter.note(format!(
                            "the manager is {SCREEN_SLOTS} pictures behind (generation {}): \
                             pictures are left out until it copies one",
                            screen.generation
                        ));
                    }
                    return Ok(Presented::Behind);
                }
            }
        }
        // What changed in the output since the last picture: `None` if it cannot
        // be told (the slots were all invalidated, or presenting resumes).
        if check || FULL_PRESENT.load(Ordering::Relaxed) {
            self.invalidate_slots();
        }
        let known = !self.slot_stale.iter().all(|s| *s == Stale::Whole);
        let mut changed: Option<Rect> = None;
        for (id, area) in &self.dirty {
            let Some(&(_, x, y, on)) = placed.iter().find(|p| p.0 == *id) else {
                continue;
            };
            let Some(area) = offset(*area, x, y).and_then(|a| intersect(a, on)) else {
                continue;
            };
            changed = Some(changed.map_or(area, |c| c.union(&area)));
        }
        if let Some(area) = changed {
            for stale in &mut self.slot_stale {
                *stale = stale.add(area);
            }
        }
        let copy = match self.slot_stale[slot] {
            Stale::Clean => None,
            Stale::Area(area) => Some(area),
            Stale::Whole => Some(full),
        };
        let target = &screen.textures[slot];
        let count = presenter.next_count();
        let held = self.gpu.lock();
        let mut copied_pixels = 0u64;
        if let Some(copy) = copy {
            for &(id, x, y, on) in &placed {
                let Some(s) = self.surfaces.get(&id) else {
                    continue;
                };
                let Some(part) = intersect(on, copy) else {
                    continue;
                };
                let source = Rect {
                    left: part.left - x,
                    top: part.top - y,
                    right: part.right - x,
                    bottom: part.bottom - y,
                };
                // SAFETY: both resources are live; the part is clipped to the target.
                unsafe {
                    self.device.context.CopySubresourceRegion(
                        target,
                        0,
                        u32::from(part.left),
                        u32::from(part.top),
                        0,
                        &s.rgba.texture,
                        0,
                        Some(&box_of(source)),
                    );
                }
                copied_pixels += u64::from(part.width()) * u64::from(part.height());
            }
        }
        // Always, so that a manager that waits for it never waits in vain; holding
        // the device, right after this picture's copies.
        if let Some(ready) = &screen.ready {
            ready.signal(u64::from(count))?;
        }
        let done = if screen.ready.is_some() && released.is_some() {
            // Submitted before it is announced, so the manager's GPU never waits
            // for work that is not on its way.
            // SAFETY: flushing a live context has no preconditions.
            unsafe { self.device.context.Flush() };
            None
        } else {
            // Submitted now; waited for without holding the device, so other
            // connections carry on meanwhile.
            Some(self.mark_queued()?)
        };
        drop(held);
        self.slot_stale[slot] = Stale::Clean;
        #[cfg(debug_assertions)]
        {
            self.pictures += 1;
            if self.pictures.is_multiple_of(100) {
                self.check_slot(&screen, slot, &placed);
            }
        }
        let clock = Stopwatch::start();
        if let Some(done) = &done {
            self.wait_marked(done)?;
        }
        self.times.wait += clock.phase();
        self.times.presented += 1;
        self.times.present_pixels += copied_pixels;
        self.times.present_full_pixels += u64::from(screen.width) * u64::from(screen.height);
        self.behind_noted = false;
        if check {
            let centre = (screen.width / 2, screen.height / 2);
            let pixel = match pixel_at(&self.device, target, centre.0, centre.1) {
                Ok(p) => format!("{p:?}"),
                Err(e) => format!("unreadable ({e})"),
            };
            presenter.note(format!(
                "first picture into the shared textures (generation {}, slot {slot}): \
                 {} of {} surfaces mapped, {}x{}, centre pixel RGBA {pixel}, {}",
                screen.generation,
                placed.len(),
                self.surfaces.len(),
                screen.width,
                screen.height,
                match (&screen.ready, released) {
                    (None, _) => "no GPU fences: the service waits for its GPU",
                    (Some(_), None) => "GPU fences once the manager has copied a picture",
                    (Some(_), Some(_)) => "ordered by GPU fences",
                }
            ));
        }
        let changed = known.then(|| {
            changed.unwrap_or(Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            })
        });
        screen.slot_counts[slot].store(u64::from(count), Ordering::Relaxed);
        presenter.presented(screen.generation, slot, count, changed);
        self.next_slot = (slot + 1) % SCREEN_SLOTS;
        Ok(Presented::Picture)
    }

    /// Debug builds: checks that `slot`, just presented into, matches a whole copy
    /// of the surfaces mapped to the output, pixel for pixel where they cover it.
    /// Waits for the GPU; reports a difference through the presenter.
    #[cfg(debug_assertions)]
    fn check_slot(&self, screen: &SharedScreen, slot: usize, placed: &[(u16, u16, u16, Rect)]) {
        let Some(presenter) = &self.presenter else {
            return;
        };
        let (w, h) = (u32::from(screen.width), u32::from(screen.height));
        let result = (|| -> Result<Option<(u16, u16)>, String> {
            let whole = staging(&self.device, w, h)?;
            let presented = staging(&self.device, w, h)?;
            let context = &self.device.context;
            // SAFETY: every texture is live; each source box is the placed surface's size,
            // clipped to the screen, and D3D11 ignores copies that fall outside.
            unsafe {
                for &(id, x, y, on) in placed {
                    let Some(s) = self.surfaces.get(&id) else {
                        continue;
                    };
                    let source = Rect {
                        left: 0,
                        top: 0,
                        right: on.width(),
                        bottom: on.height(),
                    };
                    context.CopySubresourceRegion(
                        &whole,
                        0,
                        u32::from(x),
                        u32::from(y),
                        0,
                        &s.rgba.texture,
                        0,
                        Some(&box_of(source)),
                    );
                }
                context.CopyResource(&presented, &screen.textures[slot]);
                let read = |t: &ID3D11Texture2D| -> Result<Vec<u8>, String> {
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    context
                        .Map(t, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .map_err(failed("map"))?;
                    let row = w as usize * 4;
                    let mut out = Vec::with_capacity(row * h as usize);
                    for y in 0..h as usize {
                        out.extend_from_slice(std::slice::from_raw_parts(
                            mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize),
                            row,
                        ));
                    }
                    context.Unmap(t, 0);
                    Ok(out)
                };
                let (whole, presented) = (read(&whole)?, read(&presented)?);
                for &(_, _, _, on) in placed {
                    for y in on.top..on.bottom {
                        let at = (usize::from(y) * w as usize + usize::from(on.left)) * 4;
                        let len = usize::from(on.width()) * 4;
                        if whole[at..at + len] != presented[at..at + len] {
                            let x = (0..usize::from(on.width()))
                                .find(|i| {
                                    whole[at + i * 4..at + i * 4 + 4]
                                        != presented[at + i * 4..at + i * 4 + 4]
                                })
                                .unwrap_or(0);
                            return Ok(Some((on.left + x as u16, y)));
                        }
                    }
                }
            }
            Ok(None)
        })();
        match result {
            Ok(None) => {}
            Ok(Some((x, y))) => presenter.note(format!(
                "presented picture differs from a whole copy at ({x}, {y}) in slot {slot} \
                 (generation {}): a change was missed",
                screen.generation
            )),
            Err(e) => presenter.note(format!("cannot check a presented picture: {e}")),
        }
    }

    /// Reads back what changed, as `take_changes` describes, waiting for the GPU.
    fn read_changes(&mut self) -> Result<Vec<Changed>, String> {
        self.start_read()?;
        Ok(self.finish_read(true)?.unwrap_or_default())
    }

    /// Marks every surface changed, after the pictures went to the manager.
    fn mark_stale(&mut self) {
        if std::mem::take(&mut self.stale) {
            for (id, s) in &self.surfaces {
                self.dirty.insert(
                    *id,
                    Rect {
                        left: 0,
                        top: 0,
                        right: s.width,
                        bottom: s.height,
                    },
                );
            }
        }
    }

    /// Marks the work queued on the device so far, and submits it: waited for with
    /// [`Self::wait_marked`], which need not hold the device. A fence where the
    /// device has them, so the wait blocks without spinning.
    fn mark_queued(&self) -> Result<ReadDone, String> {
        let done = match &self.read_fence {
            Some(fence) => ReadDone::Fence(fence.signal_next()?),
            None => {
                let query = event_query(&self.device)?;
                // SAFETY: `query` is a live event query on this device.
                unsafe { self.device.context.End(&query) };
                ReadDone::Query(query)
            }
        };
        // SAFETY: flushing a live context has no preconditions.
        unsafe { self.device.context.Flush() };
        Ok(done)
    }

    /// Waits until the GPU has done the work [`Self::mark_queued`] marked.
    fn wait_marked(&self, done: &ReadDone) -> Result<(), String> {
        match (done, &self.read_fence) {
            (ReadDone::Fence(value), Some(fence)) => fence.wait(*value),
            (ReadDone::Query(query), _) => wait_for(&self.device, query),
            (ReadDone::Fence(_), None) => Err("a fence value without a fence".into()),
        }
    }

    /// Asks the GPU to copy what changed since the last read-back to the staging
    /// textures, and to signal when that is done. Nothing if a read-back is
    /// already under way.
    fn start_read(&mut self) -> Result<(), String> {
        if self.reading.is_some() {
            return Ok(());
        }
        let dirty = std::mem::take(&mut self.dirty);
        let mut parts = Vec::with_capacity(dirty.len());
        let device = self.device.clone();
        let _held = self.gpu.lock();
        for (id, rect) in dirty {
            let Some(s) = self.surfaces.get_mut(&id) else {
                continue;
            };
            let Some(rect) = rect.clip(s.width, s.height) else {
                continue;
            };
            if s.staging.is_none() {
                s.staging = Some(staging(&device, u32::from(s.width), u32::from(s.height))?);
            }
            let staging = s.staging.as_ref().ok_or("no staging texture")?;
            // SAFETY: `rect` is clipped to the surface, and the staging texture is the
            // surface's size.
            unsafe {
                device.context.CopySubresourceRegion(
                    staging,
                    0,
                    u32::from(rect.left),
                    u32::from(rect.top),
                    0,
                    &s.rgba.texture,
                    0,
                    Some(&box_of(rect)),
                );
            }
            parts.push((id, rect));
        }
        if parts.is_empty() {
            return Ok(());
        }
        self.times.read_back += 1;
        let done = match &self.read_fence {
            Some(fence) => {
                let value = fence.signal_next()?;
                // Submitted now, not at the next wait.
                // SAFETY: flushing a live context has no preconditions.
                unsafe { device.context.Flush() };
                // Wakes the connection as soon as the copies are done.
                if let Some(waiter) = &self.read_waiter {
                    fence.notify(value, &waiter.event)?;
                }
                ReadDone::Fence(value)
            }
            None => {
                let done = event_query(&device)?;
                // SAFETY: `done` is a live event query on this device.
                unsafe {
                    device.context.End(&done);
                    device.context.Flush();
                }
                ReadDone::Query(done)
            }
        };
        self.reading = Some(Reading { parts, done });
        Ok(())
    }

    /// The read-back `start_read` asked for, once the GPU has done it: `None`
    /// while it has not (with `wait`, waits for it). Empty with none under way.
    fn finish_read(&mut self, wait: bool) -> Result<Option<Vec<Changed>>, String> {
        let Some(reading) = &self.reading else {
            return Ok(Some(Vec::new()));
        };
        let clock = Stopwatch::start();
        match (&reading.done, &self.read_fence) {
            (ReadDone::Fence(value), Some(fence)) => {
                if fence.completed() < *value {
                    if !wait {
                        self.times.wait += clock.phase();
                        return Ok(None);
                    }
                    // Blocks without spinning.
                    fence.wait(*value)?;
                }
            }
            (ReadDone::Query(query), _) => loop {
                let mut done = windows::core::BOOL(0);
                // SAFETY: `query` is a live query on this device, and `done` is a BOOL of the
                // size passed.
                unsafe {
                    self.device
                        .context
                        .GetData(
                            query,
                            Some(ptr::from_mut(&mut done).cast()),
                            size_of::<windows::core::BOOL>() as u32,
                            D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
                        )
                        .map_err(failed("query"))?;
                }
                if done.as_bool() {
                    break;
                }
                if !wait {
                    self.times.wait += clock.phase();
                    return Ok(None);
                }
                std::thread::yield_now();
            },
            (ReadDone::Fence(_), None) => return Err("a read-back fence without a fence".into()),
        }
        self.times.wait += clock.phase();
        let Some(reading) = self.reading.take() else {
            return Ok(Some(Vec::new()));
        };
        let clock = Stopwatch::start();
        let mut changes = Vec::with_capacity(reading.parts.len());
        let context = &self.device.context;
        for (id, rect) in reading.parts {
            // Gone or remade since: its new pictures are marked changed anyway.
            let Some(staging) = self
                .surfaces
                .get(&id)
                .and_then(|s| s.staging.as_ref())
                .filter(|_| {
                    self.surfaces
                        .get(&id)
                        .is_some_and(|s| rect.clip(s.width, s.height) == Some(rect))
                })
            else {
                continue;
            };
            let (w, h) = (usize::from(rect.width()), usize::from(rect.height()));
            let mut rgba = Vec::with_capacity(w * h * 4);
            // SAFETY: the copy into `staging` is finished, so Map does not wait; `rect` equals
            // its clip to the surface, whose size the staging texture has, so each row read
            // lies inside the mapped memory (RowPitch bytes a row); the view is unmapped before
            // the block ends.
            unsafe {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                // The copy is done: this does not wait.
                context
                    .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(failed("map"))?;
                let pitch = mapped.RowPitch as usize;
                let base = mapped.pData.cast::<u8>().cast_const();
                for y in usize::from(rect.top)..usize::from(rect.bottom) {
                    rgba.extend_from_slice(std::slice::from_raw_parts(
                        base.add(y * pitch + usize::from(rect.left) * 4),
                        w * 4,
                    ));
                }
                context.Unmap(staging, 0);
            }
            self.times.read_back_bytes += rgba.len() as u64;
            changes.push(Changed {
                surface: id,
                rect,
                rgba,
            });
        }
        self.times.copy += clock.phase();
        Ok(Some(changes))
    }

    /// Surface `id`'s pixels in system memory (RGBA, tightly packed), waiting for
    /// the GPU. For checking only.
    ///
    /// # Errors
    ///
    /// When `id` is not a surface or the read-back fails.
    pub fn read_back(&self, id: u16) -> Result<Vec<u8>, String> {
        let s = self.surfaces.get(&id).ok_or("unknown surface")?;
        let (w, h) = (u32::from(s.width), u32::from(s.height));
        let staging = staging(&self.device, w, h)?;
        let context = &self.device.context;
        // SAFETY: `staging` is the surface's size, so `h` rows of `row` bytes, RowPitch apart,
        // lie inside the mapped memory; it is unmapped before the block ends.
        unsafe {
            context.CopyResource(&staging, &s.rgba.texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(failed("map"))?;
            let row = w as usize * 4;
            let mut out = Vec::with_capacity(row * h as usize);
            for y in 0..h as usize {
                out.extend_from_slice(std::slice::from_raw_parts(
                    mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize),
                    row,
                ));
            }
            context.Unmap(&staging, 0);
            Ok(out)
        }
    }

    /// Runs `kernel` over `params.area`, then unbinds everything, so a texture
    /// written here can be read by the next kernel.
    fn run(
        &self,
        kernel: &ID3D11ComputeShader,
        params: Params,
        reads: [Option<ID3D11ShaderResourceView>; 5],
        writes: [Option<ID3D11UnorderedAccessView>; 4],
    ) {
        let [left, top, right, bottom] = params.area;
        if left >= right || top >= bottom {
            return;
        }
        let context = &self.device.context;
        // SAFETY: `params` is a Params, the size `self.params` was made with; the views and the
        // kernel are live, and `writes` is a live array whose length is passed; everything
        // bound is unbound before the block ends.
        unsafe {
            context.UpdateSubresource(&self.params, 0, None, ptr::from_ref(&params).cast(), 0, 0);
            context.CSSetShader(kernel, None);
            context.CSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            context.CSSetShaderResources(0, Some(&reads));
            context.CSSetUnorderedAccessViews(0, writes.len() as u32, Some(writes.as_ptr()), None);
            context.Dispatch((right - left).div_ceil(8), (bottom - top).div_ceil(8), 1);
            let no_reads: [Option<ID3D11ShaderResourceView>; 5] = Default::default();
            let no_writes: [Option<ID3D11UnorderedAccessView>; 4] = Default::default();
            context.CSSetShaderResources(0, Some(&no_reads));
            context.CSSetUnorderedAccessViews(
                0,
                no_writes.len() as u32,
                Some(no_writes.as_ptr()),
                None,
            );
        }
    }
}

/// `rect` moved by (`x`, `y`); `None` if it leaves the 16-bit range entirely.
fn offset(rect: Rect, x: u16, y: u16) -> Option<Rect> {
    let r = Rect {
        left: rect.left.checked_add(x)?,
        top: rect.top.checked_add(y)?,
        right: rect.right.saturating_add(x),
        bottom: rect.bottom.saturating_add(y),
    };
    (r.left < r.right && r.top < r.bottom).then_some(r)
}

/// The part both rectangles cover, if any.
fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let r = Rect {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    };
    (r.left < r.right && r.top < r.bottom).then_some(r)
}

fn area_of(rect: Rect) -> [u32; 4] {
    [
        u32::from(rect.left),
        u32::from(rect.top),
        u32::from(rect.right),
        u32::from(rect.bottom),
    ]
}

fn box_of(rect: Rect) -> D3D11_BOX {
    D3D11_BOX {
        left: u32::from(rect.left),
        top: u32::from(rect.top),
        front: 0,
        right: u32::from(rect.right),
        bottom: u32::from(rect.bottom),
        back: 1,
    }
}

/// avc444.rs `chroma_block_area`: the part of `rect` inside the picture, widened to
/// whole 2x2 chroma blocks.
fn chroma_block_area(rect: &Rect, width: u16, height: u16) -> Option<[u32; 4]> {
    let left = u32::from(rect.left) & !1;
    let top = u32::from(rect.top) & !1;
    let right = u32::from(rect.right.min(width)).next_multiple_of(2);
    let bottom = u32::from(rect.bottom.min(height)).next_multiple_of(2);
    (left < right && top < bottom).then_some([left, top, right, bottom])
}

/// The RGBA pixel at (`x`, `y`) of `texture`, waiting for the GPU. For reports only.
fn pixel_at(
    device: &GpuDevice,
    texture: &ID3D11Texture2D,
    x: u16,
    y: u16,
) -> Result<[u8; 4], String> {
    let one = staging(device, 1, 1)?;
    let context = &device.context;
    let area = Rect {
        left: x,
        top: y,
        right: x + 1,
        bottom: y + 1,
    };
    let done = event_query(device)?;
    // SAFETY: both textures are live; the box is the one pixel `one` holds.
    unsafe {
        context.CopySubresourceRegion(&one, 0, 0, 0, 0, texture, 0, Some(&box_of(area)));
        context.End(&done);
        context.Flush();
    }
    // Not holding the device: `Map` would hold it while the GPU catches up.
    wait_for(device, &done)?;
    // SAFETY: `one` is a 1x1 staging texture whose copy has finished, so 4 bytes are mapped; it
    // is unmapped before the block ends.
    unsafe {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&one, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(failed("map"))?;
        let mut pixel = [0; 4];
        std::ptr::copy_nonoverlapping(mapped.pData.cast::<u8>(), pixel.as_mut_ptr(), 4);
        context.Unmap(&one, 0);
        Ok(pixel)
    }
}

/// A texture the CPU can read, for read-back.
fn staging(device: &GpuDevice, width: u32, height: u32) -> Result<ID3D11Texture2D, String> {
    let mut t = None;
    // SAFETY: the description and `t` are locals that outlive the call.
    unsafe {
        device
            .device
            .CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                },
                None,
                Some(&mut t),
            )
            .map_err(failed("staging texture"))?;
    }
    t.ok_or_else(|| "no staging texture".into())
}

fn kernel(device: &GpuDevice, entry: PCSTR) -> Result<ID3D11ComputeShader, String> {
    const SOURCE: &str = include_str!("shaders/compose.hlsl");
    // SAFETY: SOURCE is a static string whose length is passed; the blobs are written by
    // D3DCompile and read only within their reported size.
    unsafe {
        let (mut code, mut errors): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
        let compiled = D3DCompile(
            SOURCE.as_ptr().cast(),
            SOURCE.len(),
            s!("compose.hlsl"),
            None,
            None::<&ID3DInclude>,
            entry,
            s!("cs_5_0"),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        );
        if let Err(e) = compiled {
            let detail = errors
                .map(|b| {
                    String::from_utf8_lossy(std::slice::from_raw_parts(
                        b.GetBufferPointer().cast::<u8>(),
                        b.GetBufferSize(),
                    ))
                    .into_owned()
                })
                .unwrap_or_default();
            return Err(format!("cannot compile {}: {e} {detail}", entry.display()));
        }
        let code = code.ok_or("no shader code")?;
        let bytes =
            std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
        let mut shader = None;
        device
            .device
            .CreateComputeShader(bytes, None, Some(&mut shader))
            .map_err(failed("compute shader"))?;
        shader.ok_or_else(|| "no compute shader".into())
    }
}

/// A texture of `format`, its every byte `fill` (`bytes` per pixel) if given.
fn texture(
    device: &GpuDevice,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    bind: u32,
    fill: Option<(u8, usize)>,
) -> Result<ID3D11Texture2D, String> {
    let initial = fill.map(|(value, bytes)| vec![value; width as usize * height as usize * bytes]);
    let data = fill
        .zip(initial.as_ref())
        .map(|((_, bytes), pixels)| D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: width * bytes as u32,
            SysMemSlicePitch: 0,
        });
    // SAFETY: the description and the initial data, whose pitch is the row's size, outlive the
    // call.
    unsafe {
        let mut t = None;
        device
            .device
            .CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: bind,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                },
                data.as_ref().map(ptr::from_ref),
                Some(&mut t),
            )
            .map_err(failed("texture"))?;
        t.ok_or_else(|| "no texture".into())
    }
}

/// A texture the kernels read and write, every byte starting as `fill`.
fn plane(
    device: &GpuDevice,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    fill: u8,
    bytes: usize,
) -> Result<Plane, String> {
    let bind = (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_UNORDERED_ACCESS.0) as u32;
    let texture = texture(device, width, height, format, bind, Some((fill, bytes)))?;
    // SAFETY: `texture` is live; the descriptions and out pointers are locals that outlive the
    // calls.
    unsafe {
        let (mut read, mut write) = (None, None);
        device
            .device
            .CreateShaderResourceView(&texture, Some(&srv_desc(format)), Some(&mut read))
            .map_err(failed("shader resource view"))?;
        device
            .device
            .CreateUnorderedAccessView(
                &texture,
                Some(&D3D11_UNORDERED_ACCESS_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
                    },
                }),
                Some(&mut write),
            )
            .map_err(failed("unordered access view"))?;
        Ok(Plane {
            texture,
            read: read.ok_or("no view")?,
            write: write.ok_or("no view")?,
        })
    }
}

fn srv_desc(format: DXGI_FORMAT) -> D3D11_SHADER_RESOURCE_VIEW_DESC {
    D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    }
}

/// avc444.rs `Yuv444Frame::new`: black, padded to whole macroblocks.
fn yuv444(device: &GpuDevice, width: u16, height: u16) -> Result<Yuv444, String> {
    let w = u32::from(width).next_multiple_of(16);
    let h = u32::from(height).next_multiple_of(16);
    Ok(Yuv444 {
        y: plane(device, w, h, DXGI_FORMAT_R8_UINT, 0, 1)?,
        u: plane(device, w, h, DXGI_FORMAT_R8_UINT, 128, 1)?,
        v: plane(device, w, h, DXGI_FORMAT_R8_UINT, 128, 1)?,
    })
}

/// An NV12 texture of the decoder's size the kernels can read, by plane.
fn view(device: &GpuDevice, (width, height): (u32, u32)) -> Result<View, String> {
    let texture = texture(
        device,
        width,
        height,
        DXGI_FORMAT_NV12,
        D3D11_BIND_SHADER_RESOURCE.0 as u32,
        None,
    )?;
    // SAFETY: `texture` is live; the descriptions and out pointers are locals that outlive the
    // calls.
    unsafe {
        let (mut luma, mut chroma) = (None, None);
        // Direct3D 11 picks the plane by the view's format.
        device
            .device
            .CreateShaderResourceView(
                &texture,
                Some(&srv_desc(DXGI_FORMAT_R8_UNORM)),
                Some(&mut luma),
            )
            .map_err(failed("luma view"))?;
        device
            .device
            .CreateShaderResourceView(
                &texture,
                Some(&srv_desc(DXGI_FORMAT_R8G8_UNORM)),
                Some(&mut chroma),
            )
            .map_err(failed("chroma view"))?;
        Ok(View {
            size: (width, height),
            texture,
            luma: luma.ok_or("no luma view")?,
            chroma: chroma.ok_or("no chroma view")?,
            width: 0,
            height: 0,
        })
    }
}

impl SurfaceCompositor for GpuCompositor {
    fn describe(&self) -> String {
        if self.presenter.is_some() {
            "GPU: H.264 decoded by Media Foundation, converted and composed by Direct3D 11 compute shaders, handed to the manager as a GPU texture when it asks".into()
        } else {
            "GPU: H.264 decoded by Media Foundation, converted and composed by Direct3D 11 compute shaders, read back for the frame bus".into()
        }
    }

    fn reset(&mut self) {
        GpuCompositor::reset(self);
    }

    fn output(&mut self, width: u16, height: u16) {
        GpuCompositor::output(self, width, height);
    }

    fn map_surface(&mut self, id: u16, x: u32, y: u32) {
        GpuCompositor::map_surface(self, id, x, y);
    }

    fn create_surface(&mut self, id: u16, width: u16, height: u16) -> Result<(), String> {
        GpuCompositor::create_surface(self, id, width, height)
    }

    fn delete_surface(&mut self, id: u16) {
        GpuCompositor::delete_surface(self, id);
    }

    fn avc420(
        &mut self,
        surface: u16,
        destination: Rect,
        regions: &[Rect],
        access_unit: &[u8],
    ) -> Result<(), String> {
        self.composing(|c| GpuCompositor::avc420(c, surface, destination, regions, access_unit))
    }

    fn avc444(
        &mut self,
        surface: u16,
        layout: Avc444Layout,
        main: Option<(&[u8], &[Rect])>,
        auxiliary: Option<(&[u8], &[Rect])>,
    ) -> Result<(), String> {
        self.composing(|c| GpuCompositor::avc444(c, surface, layout, main, auxiliary))
    }

    fn bitmap(&mut self, surface: u16, rect: Rect, rgba: &[u8]) {
        self.composing(|c| GpuCompositor::bitmap(c, surface, rect, rgba));
    }

    fn solid_fill(&mut self, surface: u16, rgb: [u8; 3], rects: &[Rect]) {
        self.composing(|c| GpuCompositor::solid_fill(c, surface, rgb, rects));
    }

    fn surface_to_surface(&mut self, from: u16, to: u16, source: Rect, points: &[(u16, u16)]) {
        self.composing(|c| GpuCompositor::surface_to_surface(c, from, to, source, points));
    }

    fn surface_to_cache(&mut self, surface: u16, slot: u16, source: Rect) {
        self.composing(|c| GpuCompositor::surface_to_cache(c, surface, slot, source));
    }

    fn cache_to_surface(&mut self, slot: u16, surface: u16, points: &[(u16, u16)]) {
        self.composing(|c| GpuCompositor::cache_to_surface(c, slot, surface, points));
    }

    fn evict_cache_entry(&mut self, slot: u16) {
        GpuCompositor::evict_cache_entry(self, slot);
    }

    fn take_changes(&mut self) -> Result<Vec<Changed>, String> {
        GpuCompositor::take_changes(self)
    }

    fn take_changes_nowait(&mut self) -> Result<Option<Vec<Changed>>, String> {
        GpuCompositor::take_changes_nowait(self)
    }

    fn presenting(&self) -> bool {
        self.presenter
            .as_ref()
            .is_some_and(|p| p.wanted() && p.every_frame())
    }

    fn take_presented(&mut self) -> bool {
        std::mem::take(&mut self.presented_nowait)
    }

    fn gpu_wait(&self) -> Option<Arc<dyn GpuWait>> {
        // Only woken by the read fence: without one, the connection sleeps.
        self.read_fence.as_ref()?;
        self.read_waiter.clone().map(|w| -> Arc<dyn GpuWait> { w })
    }

    fn take_times(&mut self) -> Option<CompositorTimes> {
        let mut times = std::mem::take(&mut self.times);
        times.decode_input = std::mem::take(&mut self.decoder.input_time);
        times.decode_output = std::mem::take(&mut self.decoder.output_time);
        Some(times)
    }
}

impl GpuCompositor {
    /// Runs a surface command, its time (less any decoding) counted as composing.
    fn composing<T>(&mut self, command: impl FnOnce(&mut Self) -> T) -> T {
        let decoding = self.times.decode;
        let clock = Stopwatch::start();
        let result = command(self);
        let total = clock.phase();
        let decoded = self.times.decode;
        self.times.compose += Phase {
            wall: total
                .wall
                .saturating_sub(decoded.wall.saturating_sub(decoding.wall)),
            cpu: total
                .cpu
                .saturating_sub(decoded.cpu.saturating_sub(decoding.cpu)),
        };
        result
    }
}

/// `gpu`'s kernels, compiled on its device by the first compositor to ask.
fn shared_kernels(gpu: &SharedGpu) -> Result<Arc<Kernels>, String> {
    let mut compiled = gpu.kernels.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(kernels) = compiled.as_ref() {
        return Ok(kernels.clone());
    }
    let device = gpu.device();
    let kernels = Arc::new(Kernels {
        main_view: kernel(device, s!("main_view"))?,
        aux_v1: kernel(device, s!("aux_v1"))?,
        aux_v2: kernel(device, s!("aux_v2"))?,
        convert444: kernel(device, s!("convert444"))?,
        convert420: kernel(device, s!("convert420"))?,
        fill: kernel(device, s!("fill"))?,
    });
    *compiled = Some(kernels.clone());
    Ok(kernels)
}

fn query(device: &GpuDevice, kind: D3D11_QUERY) -> Result<ID3D11Query, String> {
    let mut q = None;
    // SAFETY: the description and `q` are locals that outlive the call.
    unsafe {
        device
            .device
            .CreateQuery(
                &D3D11_QUERY_DESC {
                    Query: kind,
                    MiscFlags: 0,
                },
                Some(&mut q),
            )
            .map_err(failed("query"))?;
    }
    q.ok_or_else(|| "no query".to_string())
}

/// How long a device's timestamp window stays open: timestamps taken in it can be
/// read only after it ends.
const CLOCK_WINDOW: Duration = Duration::from_millis(50);

/// A disjoint query: the timestamps taken while it is open are read against its
/// frequency. On a shared device one is open at a time for every connection,
/// since disjoint queries cannot overlap on a context.
pub(crate) struct ClockWindow {
    disjoint: ID3D11Query,
    ended: AtomicBool,
    /// Ticks per second once read; 0 if the GPU's clock was not steady.
    frequency: OnceLock<u64>,
}

// SAFETY: used only holding the device.
unsafe impl Send for ClockWindow {}
// SAFETY: as for Send: used only by threads that hold the device.
unsafe impl Sync for ClockWindow {}

impl ClockWindow {
    /// `None` until the GPU has finished the window.
    fn frequency(&self, device: &GpuDevice) -> Option<u64> {
        if let Some(&frequency) = self.frequency.get() {
            return Some(frequency);
        }
        if !self.ended.load(Ordering::Relaxed) {
            return None;
        }
        let mut data = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
        // S_FALSE (not ready yet) is Ok too: ready once the frequency is filled in.
        // SAFETY: `self.disjoint` is a live query, and `data` has the size passed.
        let read = unsafe {
            device.context.GetData(
                &self.disjoint,
                Some(ptr::from_mut(&mut data).cast()),
                size_of::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>() as u32,
                D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
            )
        };
        if read.is_err() || data.Frequency == 0 {
            return None;
        }
        let frequency = if data.Disjoint.as_bool() {
            0
        } else {
            data.Frequency
        };
        Some(*self.frequency.get_or_init(|| frequency))
    }
}

/// A device's timestamp window ([`ClockWindow`]); used only holding the device.
#[derive(Default)]
pub(crate) struct GpuClock {
    open: Option<(Arc<ClockWindow>, Instant)>,
}

impl GpuClock {
    /// The window to take timestamps in now: a new one if the open one is old.
    fn window(&mut self, device: &GpuDevice) -> Option<Arc<ClockWindow>> {
        self.rotate(device);
        if self.open.is_none() {
            let disjoint = query(device, D3D11_QUERY_TIMESTAMP_DISJOINT).ok()?;
            // SAFETY: `disjoint` is a live query just made.
            unsafe { device.context.Begin(&disjoint) };
            let window = ClockWindow {
                disjoint,
                ended: AtomicBool::new(false),
                frequency: OnceLock::new(),
            };
            self.open = Some((Arc::new(window), Instant::now()));
        }
        self.open.as_ref().map(|(window, _)| window.clone())
    }

    /// Ends the open window if it has been open `CLOCK_WINDOW`, so its timestamps
    /// become readable.
    fn rotate(&mut self, device: &GpuDevice) {
        if self
            .open
            .as_ref()
            .is_some_and(|(_, opened)| opened.elapsed() >= CLOCK_WINDOW)
            && let Some((window, _)) = self.open.take()
        {
            // SAFETY: the query is live; it was begun on this context.
            unsafe { device.context.End(&window.disjoint) };
            window.ended.store(true, Ordering::Relaxed);
        }
    }
}

/// Timestamps on either side of one guarded run of commands.
struct Stamp {
    start: ID3D11Query,
    end: ID3D11Query,
    window: Arc<ClockWindow>,
}

/// Timestamps around each guarded run of a compositor's commands, grouped by
/// frame and read a few frames later without waiting. Runs of commands are never
/// interleaved with another connection's, so each pair times this connection's
/// GPU work only. Used only holding the device.
#[derive(Default)]
struct FrameStamps {
    /// Query pairs not in use.
    spare: Vec<(ID3D11Query, ID3D11Query)>,
    /// Query pairs made so far.
    made: usize,
    /// The frame being recorded.
    current: Vec<Stamp>,
    /// Frames ended, oldest first, not yet read.
    finished: VecDeque<Vec<Stamp>>,
}

impl FrameStamps {
    /// At most this many query pairs per compositor: past it, runs go untimed.
    const PAIRS: usize = 64;
    /// At most this many frames wait to be read: older ones are dropped.
    const FRAMES: usize = 8;

    /// Before a run of commands.
    fn begin(&mut self, gpu: &SharedGpu) -> Option<Stamp> {
        let device = gpu.device();
        let window = gpu
            .clock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .window(device)?;
        let (start, end) = match self.spare.pop() {
            Some(pair) => pair,
            None if self.made < Self::PAIRS => {
                let pair = (
                    query(device, D3D11_QUERY_TIMESTAMP).ok()?,
                    query(device, D3D11_QUERY_TIMESTAMP).ok()?,
                );
                self.made += 1;
                pair
            }
            None => return None,
        };
        // SAFETY: `start` is a live timestamp query.
        unsafe { device.context.End(&start) };
        Some(Stamp { start, end, window })
    }

    /// After the run `begin` stamped.
    fn end(&mut self, device: &GpuDevice, stamp: Stamp) {
        // SAFETY: `stamp.end` is a live timestamp query.
        unsafe { device.context.End(&stamp.end) };
        self.current.push(stamp);
    }

    /// At a frame's end.
    fn frame_end(&mut self) {
        if self.current.is_empty() {
            return;
        }
        self.finished.push_back(std::mem::take(&mut self.current));
        while self.finished.len() > Self::FRAMES {
            if let Some(dropped) = self.finished.pop_front() {
                self.recycle(dropped);
            }
        }
    }

    fn recycle(&mut self, stamps: Vec<Stamp>) {
        self.spare
            .extend(stamps.into_iter().map(|stamp| (stamp.start, stamp.end)));
    }

    /// The GPU time of frames finished since the last call, and how many.
    fn collect(&mut self, gpu: &SharedGpu) -> Option<(Duration, u64)> {
        let device = gpu.device();
        gpu.clock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rotate(device);
        let mut total = Duration::ZERO;
        let mut frames = 0;
        while let Some(frame) = self.finished.front() {
            let mut span = Duration::ZERO;
            let mut steady = true;
            for stamp in frame {
                let Some(frequency) = stamp.window.frequency(device) else {
                    return (frames > 0).then_some((total, frames));
                };
                let (Some(start), Some(end)) = (
                    timestamp(device, &stamp.start),
                    timestamp(device, &stamp.end),
                ) else {
                    return (frames > 0).then_some((total, frames));
                };
                if frequency == 0 || end < start {
                    steady = false;
                    continue;
                }
                let ns = u128::from(end - start) * 1_000_000_000 / u128::from(frequency);
                span += Duration::from_nanos(ns as u64);
            }
            if steady {
                total += span;
                frames += 1;
            }
            if let Some(frame) = self.finished.pop_front() {
                self.recycle(frame);
            }
        }
        (frames > 0).then_some((total, frames))
    }
}

/// A timestamp query's value, once the GPU has written it.
fn timestamp(device: &GpuDevice, query: &ID3D11Query) -> Option<u64> {
    let mut value = 0u64;
    // SAFETY: `query` is a live timestamp query, and `value` is the 8 bytes passed.
    let read = unsafe {
        device.context.GetData(
            query,
            Some(ptr::from_mut(&mut value).cast()),
            8,
            D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
        )
    };
    (read.is_ok() && value != 0).then_some(value)
}
