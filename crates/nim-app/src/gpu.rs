//! Draws instance screens with the GPU: the open view and the live previews.
//! What changed is copied once, straight from the service's shared frame into
//! wgpu's upload memory, and copied on the GPU into a texture of the full screen;
//! a shader scales it to the size shown by averaging every screen pixel under each
//! window pixel. Previews used to be shrunk on the CPU, which pegged every core
//! once several instances were on screen.
//!
//! The instances shown can skip shared memory altogether: when the window draws
//! with Direct3D 12 and the service composes on the GPU, the window opens the
//! service's screen textures (`Request::OpenGpuScreen`) of the open instance and of
//! each preview on screen, and copies each new picture from there, GPU to GPU.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use eframe::egui;
use eframe::egui_wgpu::{self, CallbackResources, CallbackTrait, ScreenDescriptor, wgpu};

use nim_win::framebus::{FrameInfo, Reader, Rect};
use nim_win::gpu_import::{self, OwnedGpuScreen};

/// Reads of a frame the service overwrote during the copy are tried again this often
/// before the window moves on (the next publish wakes it again).
const ATTEMPTS: usize = 4;

const SHADER: &str = r"
struct View {
    // Top left of the picture, in framebuffer pixels.
    origin: vec2<f32>,
    // Its size in framebuffer pixels, and the screen's size in pixels.
    dest: vec2<f32>,
    source: vec2<f32>,
    // 1 when the framebuffer encodes to sRGB itself.
    srgb: u32,
    // 1 for a hidden preview: blurred past recognition, and dimmed.
    blur: u32,
}

@group(0) @binding(0) var screen: texture_2d<f32>;
// Each draw's own place in a ring of views (a dynamic offset), so an instance drawn
// twice in one window frame (its preview and the open view, a dragged card) gets
// each geometry.
@group(1) @binding(0) var<uniform> view: View;

// One triangle covering the viewport, which egui sets to the picture's rectangle.
@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let x = f32((i << 1u) & 2u) * 2.0 - 1.0;
    let y = f32(i & 2u) * 2.0 - 1.0;
    return vec4<f32>(x, y, 0.0, 1.0);
}

// The most screen pixels averaged across each way: enough for pictures down to a
// fifteenth of the screen's size (previews are at least an eighth).
const MAX_TAPS: i32 = 16;

// Taps each side of the centre for a blurred picture: (2 × 6 + 1)² in all.
const BLUR_TAPS: i32 = 6;

// A Gaussian blur a few percent of the picture's width across, sampled on a grid
// of screen pixels around this window pixel.
fn blurred(pixel: vec2<f32>, scale: vec2<f32>) -> vec3<f32> {
    let radius = max(view.dest.x * 0.04, 4.0);
    let last = vec2<i32>(view.source) - 1;
    var sum = vec3<f32>(0.0);
    var total = 0.0;
    for (var j = -BLUR_TAPS; j <= BLUR_TAPS; j++) {
        for (var i = -BLUR_TAPS; i <= BLUR_TAPS; i++) {
            let offset = vec2<f32>(f32(i), f32(j)) / f32(BLUR_TAPS);
            let at = (pixel + 0.5 + offset * radius) * scale;
            let p = clamp(vec2<i32>(at), vec2<i32>(0), last);
            let w = exp(-2.0 * dot(offset, offset));
            sum += textureLoad(screen, p, 0).rgb * w;
            total += w;
        }
    }
    return sum / total * 0.8;
}

fn to_linear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(high, low, c <= vec3<f32>(0.04045));
}

@fragment
fn fs(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let pixel = floor(position.xy - view.origin);
    let scale = view.source / view.dest;
    if view.blur != 0u {
        var soft = blurred(pixel, scale);
        if view.srgb != 0u {
            soft = to_linear(soft);
        }
        return vec4<f32>(soft, 1.0);
    }
    // The screen pixels under this window pixel: [start, end).
    let start = pixel * scale;
    let end = start + scale;
    let first = max(vec2<i32>(floor(start)), vec2<i32>(0));
    let last = min(vec2<i32>(ceil(end)) - 1, vec2<i32>(view.source) - 1);
    // [start, end) spans at most ceil(scale) + 1 screen pixels each way.
    let taps = min(vec2<i32>(ceil(scale)) + 1, vec2<i32>(MAX_TAPS));
    var sum = vec3<f32>(0.0);
    var total = 0.0;
    for (var j = 0; j < taps.y; j++) {
        let y = first.y + j;
        if y > last.y {
            break;
        }
        let wy = min(end.y, f32(y + 1)) - max(start.y, f32(y));
        for (var i = 0; i < taps.x; i++) {
            let x = first.x + i;
            if x > last.x {
                break;
            }
            let wx = min(end.x, f32(x + 1)) - max(start.x, f32(x));
            sum += textureLoad(screen, vec2<i32>(x, y), 0).rgb * (wx * wy);
            total += wx * wy;
        }
    }
    var color = sum / max(total, 1e-6);
    if view.srgb != 0u {
        color = to_linear(color);
    }
    return vec4<f32>(color, 1.0);
}
";

/// Lives in egui's renderer, where the paint callback finds it.
struct Resources {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    /// Each instance's texture, by instance.
    slots: HashMap<String, wgpu::BindGroup>,
    /// Every draw's view in this window frame, each at its own offset.
    views: ViewRing,
    srgb: bool,
}

/// One uniform buffer holding a view per draw of the window frame being prepared,
/// read with a dynamic offset. An instance can be drawn more than once in a frame
/// (its preview under the open view, a card being dragged), each with its own
/// rectangle; one buffer per instance gave every draw the last one's.
struct ViewRing {
    layout: wgpu::BindGroupLayout,
    buffer: wgpu::Buffer,
    group: wgpu::BindGroup,
    /// Bytes between views: `VIEW_BYTES` rounded up to the device's alignment.
    stride: u64,
    capacity: u32,
    /// The views of the frame being prepared, in draw order.
    frame: Vec<[u8; VIEW_BYTES]>,
}

/// Views the ring holds at first; it doubles when a frame needs more.
const FIRST_VIEWS: u32 = 64;

impl ViewRing {
    fn new(device: &wgpu::Device) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nim screen views"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(VIEW_BYTES as u64),
                },
                count: None,
            }],
        });
        let alignment = u64::from(device.limits().min_uniform_buffer_offset_alignment);
        let stride = (VIEW_BYTES as u64).next_multiple_of(alignment.max(1));
        let (buffer, group) = Self::make(device, &layout, stride, FIRST_VIEWS);
        Self {
            layout,
            buffer,
            group,
            stride,
            capacity: FIRST_VIEWS,
            frame: Vec::new(),
        }
    }

    fn make(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        stride: u64,
        capacity: u32,
    ) -> (wgpu::Buffer, wgpu::BindGroup) {
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nim screen views"),
            size: stride * u64::from(capacity),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nim screen views"),
            layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &buffer,
                    offset: 0,
                    size: wgpu::BufferSize::new(VIEW_BYTES as u64),
                }),
            }],
        });
        (buffer, group)
    }

    /// Writes `view` at the frame's next place, growing the ring (and writing the
    /// frame's earlier views into the new one) when it is full; the place's index.
    fn push(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, view: [u8; VIEW_BYTES]) -> u32 {
        let index = self.frame.len() as u32;
        self.frame.push(view);
        if index >= self.capacity {
            self.capacity = (index + 1).next_power_of_two();
            (self.buffer, self.group) =
                Self::make(device, &self.layout, self.stride, self.capacity);
            for (i, earlier) in self.frame.iter().enumerate() {
                queue.write_buffer(&self.buffer, i as u64 * self.stride, earlier);
            }
        } else {
            queue.write_buffer(&self.buffer, u64::from(index) * self.stride, &view);
        }
        index
    }

    /// The dynamic offset of place `index`.
    fn offset(&self, index: u32) -> u32 {
        (u64::from(index) * self.stride) as u32
    }
}

/// The texture holding one instance's screen.
struct Uploaded {
    size: [usize; 2],
    texture: wgpu::Texture,
    /// Where changed rows go on their way to the texture, rows padded to wgpu's
    /// alignment.
    staging: wgpu::Buffer,
    /// The frame the texture shows; `None` until the first whole upload.
    last: Option<FrameInfo>,
    /// The picture the texture holds, from either source; `None` until the first.
    /// Unlike `last`, kept when a picture comes from the service's GPU textures.
    shown: Option<FrameInfo>,
    /// The service's GPU picture the texture holds whole (generation, count), so
    /// the next one needs only what changed since; `None` after anything else
    /// wrote to it.
    gpu: Option<(u32, u32)>,
}

/// The service's screen textures of an instance shown, opened here.
struct GpuSource {
    generation: u32,
    size: [usize; 2],
    /// One per slot.
    textures: Vec<wgpu::Texture>,
    /// Order each copy after the service's GPU drew the picture, and tell it when
    /// the slot is free again; `None`: the service waits for its GPU instead.
    fences: Option<gpu_import::ScreenFences>,
    /// The last picture copied from them (0: none yet).
    last_count: u32,
    opened_at: Instant,
}

pub struct Screen {
    state: egui_wgpu::RenderState,
    uploaded: HashMap<String, Uploaded>,
    /// Set when the window draws with Direct3D 12: the GPU it is on.
    direct3d12: Option<(i32, u32)>,
    /// By instance.
    gpu: HashMap<String, GpuSource>,
}

/// How much newer the frame bus must be than the last GPU picture to be drawn instead.
const BUS_TAKES_OVER_MS: i64 = 250;

/// Whether the service went back to the frame bus, last written at `bus_ms`, after the
/// GPU picture of `gpu_ms`. It does while another user's manager shows the instance and
/// cannot draw the textures, or has not opened them yet. When both go on (an agent's
/// pictures), the two are written moments apart and the GPU's are kept.
fn bus_took_over(gpu_ms: i64, bus_ms: i64) -> bool {
    bus_ms.saturating_sub(gpu_ms) > BUS_TAKES_OVER_MS
}

impl Screen {
    pub fn new(state: &egui_wgpu::RenderState) -> Self {
        let device = &state.device;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nim screen"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nim screen"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let views = ViewRing::new(device);
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nim screen"),
            bind_group_layouts: &[Some(&layout), Some(&views.layout)],
            immediate_size: 0,
        });
        // eframe's defaults: no depth buffer and no multisampling, so the pipeline
        // matches egui's render pass.
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nim screen"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: state.target_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        state.renderer.write().callback_resources.insert(Resources {
            pipeline,
            layout,
            slots: HashMap::new(),
            views,
            srgb: state.target_format.is_srgb(),
        });
        let direct3d12 = gpu_import::direct3d12_adapter(device);
        Self {
            state: state.clone(),
            uploaded: HashMap::new(),
            direct3d12,
            gpu: HashMap::new(),
        }
    }

    /// Whether the window can draw instances from the service's GPU textures (it
    /// draws with Direct3D 12).
    pub fn can_open_gpu(&self) -> bool {
        self.direct3d12.is_some()
    }

    /// Opens `instance`'s screen textures, as the service handed them over.
    ///
    /// # Errors
    ///
    /// As [`gpu_import::open`].
    pub fn open_gpu(
        &mut self,
        instance: &str,
        screen: OwnedGpuScreen,
    ) -> Result<(), gpu_import::OpenError> {
        self.gpu.remove(instance);
        let (generation, width, height) = (screen.generation, screen.width, screen.height);
        let opened = gpu_import::open(&self.state.device, screen)?;
        if let Some(e) = &opened.fence_error {
            tracing::warn!(
                instance,
                generation,
                "the service's GPU fences cannot be used, so it waits for its GPU: {e}"
            );
        }
        self.gpu.insert(
            instance.to_owned(),
            GpuSource {
                generation,
                size: [width as usize, height as usize],
                textures: opened.textures,
                fences: opened.fences,
                last_count: 0,
                opened_at: Instant::now(),
            },
        );
        Ok(())
    }

    /// Forgets the service's textures of `instance`.
    pub fn close_gpu(&mut self, instance: &str) {
        self.gpu.remove(instance);
    }

    /// The service presents into `instance`'s textures from now on: the wait for a
    /// picture (`gpu_stalled`) starts here.
    pub fn gpu_presenting(&mut self, instance: &str) {
        if let Some(source) = self.gpu.get_mut(instance) {
            source.opened_at = Instant::now();
        }
    }

    /// Whether `instance`'s textures have been open longer than `wait` without a
    /// picture in them.
    pub fn gpu_stalled(&self, instance: &str, wait: Duration) -> bool {
        self.gpu
            .get(instance)
            .is_some_and(|g| g.last_count == 0 && g.opened_at.elapsed() > wait)
    }

    /// Forgets the service's textures of instances not in `names`.
    pub fn keep_gpu<'a>(&mut self, names: impl IntoIterator<Item = &'a str>) {
        let keep: std::collections::HashSet<&str> = names.into_iter().collect();
        self.gpu.retain(|name, _| keep.contains(name.as_str()));
    }

    /// Which of the service's textures of `instance` are open here.
    pub fn gpu_generation(&self, instance: &str) -> Option<u32> {
        self.gpu.get(instance).map(|g| g.generation)
    }

    /// Whether `instance`'s picture comes from the service's GPU textures.
    pub fn draws_from_gpu(&self, instance: &str) -> bool {
        self.gpu.get(instance).is_some_and(|g| g.last_count != 0)
    }

    /// Copies the service's newest picture of `instance`, GPU to GPU, if it has one
    /// in the textures open here.
    fn sync_gpu(&mut self, instance: &str, reader: &Reader) -> Option<FrameInfo> {
        let source = self.gpu.get(instance)?;
        let picture = reader
            .gpu_picture()
            .filter(|p| p.generation == source.generation && p.count != source.last_count)?;
        let from = source.textures.get(picture.slot as usize)?.clone();
        let size = source.size;
        let held = (source.generation, source.last_count);
        if size[0] == 0 || size[1] == 0 {
            return None;
        }
        if self.uploaded.get(instance).is_none_or(|u| u.size != size) {
            let uploaded = self.create(instance, size);
            self.uploaded.insert(instance.to_owned(), uploaded);
        }
        let uploaded = self.uploaded.get_mut(instance)?;
        // Only what changed since the picture the texture holds, when it holds
        // one of these textures' and the frame bus still remembers every picture
        // since; otherwise all of it.
        let changed = uploaded
            .gpu
            .filter(|&holds| holds == held)
            .and_then(|(_, count)| reader.gpu_changes(count, picture.count))
            .map(|r| r.clip(size[0] as u32, size[1] as u32));
        let area = changed.unwrap_or(Rect::full(size[0] as u32, size[1] as u32));
        let _span = tracing::trace_span!(
            "copy screen from the service",
            w = area.right - area.left,
            h = area.bottom - area.top
        )
        .entered();
        let mut encoder =
            self.state
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("nim screen from the service"),
                });
        if !area.is_empty() {
            // RGBA8 has 1 × 1 blocks: any rectangle can be copied as it is.
            let origin = wgpu::Origin3d {
                x: area.left,
                y: area.top,
                z: 0,
            };
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    origin,
                    ..from.as_image_copy()
                },
                wgpu::TexelCopyTextureInfo {
                    origin,
                    ..uploaded.texture.as_image_copy()
                },
                wgpu::Extent3d {
                    width: area.right - area.left,
                    height: area.bottom - area.top,
                    depth_or_array_layers: 1,
                },
            );
        }
        // After the service's GPU has drawn the picture; and the service learns when
        // the copy is done, so it never draws into the slot meanwhile. Submitted
        // even when nothing changed, so the slot is released at once.
        if let Some(fences) = self.gpu.get(instance).and_then(|g| g.fences.as_ref())
            && !fences.order_copy(&self.state.queue, picture.count)
        {
            tracing::debug!(instance, "the copy could not be ordered by fences");
        }
        self.state.queue.submit(std::iter::once(encoder.finish()));
        uploaded.gpu = Some((picture.generation, picture.count));
        // The frame bus is behind now: a later read of it takes all of it.
        uploaded.last = None;
        let info = FrameInfo {
            width: size[0] as u32,
            height: size[1] as u32,
            seq: u64::from(picture.count),
            written_at_ms: picture.written_at_ms,
        };
        uploaded.shown = Some(info);
        if let Some(source) = self.gpu.get_mut(instance) {
            if source.last_count == 0 {
                tracing::info!(
                    instance,
                    generation = picture.generation,
                    slot = picture.slot,
                    count = picture.count,
                    fences = source.fences.is_some(),
                    "first picture copied from the service's GPU textures"
                );
            }
            source.last_count = picture.count;
        }
        Some(info)
    }

    /// Brings the texture up to date with `instance`'s shared frame, copying only
    /// what changed since the last upload. Returns the frame uploaded, or `None` if
    /// nothing changed (or the service kept overwriting it; its next publish wakes
    /// the window to try again).
    pub fn sync(&mut self, instance: &str, reader: &Reader) -> Option<FrameInfo> {
        if let Some(info) = self.sync_gpu(instance, reader) {
            return Some(info);
        }
        // Drawing from the GPU: the frame bus is not kept up to date meanwhile, unless
        // another user's manager reads it.
        if self.draws_from_gpu(instance)
            && reader.gpu_picture().is_some_and(|p| {
                !bus_took_over(p.written_at_ms, reader.written_at_ms())
                    && self
                        .gpu
                        .get(instance)
                        .is_some_and(|g| g.generation == p.generation)
            })
        {
            return None;
        }
        for _ in 0..ATTEMPTS {
            let previous = self.uploaded.get(instance).and_then(|u| u.last);
            let changes = reader.changes(previous)?;
            let info = changes.info();
            let size = [info.width as usize, info.height as usize];
            if size[0] == 0 || size[1] == 0 {
                return None;
            }
            let current = self.uploaded.get(instance).is_some_and(|u| u.size == size);
            if !current {
                let uploaded = self.create(instance, size);
                self.uploaded.insert(instance.to_owned(), uploaded);
                if previous.is_some() {
                    // A new texture needs the whole frame.
                    continue;
                }
            }
            let uploaded = self.uploaded.get_mut(instance)?;
            let rect = changes.rect();
            let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
            if width == 0 || height == 0 {
                if changes.finish() {
                    uploaded.last = Some(info);
                    uploaded.shown = Some(info);
                    uploaded.gpu = None;
                    return Some(info);
                }
                continue;
            }
            let _span = tracing::trace_span!("upload screen", w = width, h = height).entered();
            let stride = padded_row(width);
            let bytes = wgpu::BufferSize::new(u64::from(stride) * u64::from(height))?;
            let mut view = self
                .state
                .queue
                .write_buffer_with(&uploaded.staging, 0, bytes)?;
            let copied = changes.copy_to(view.slice(..), stride as usize);
            drop(view);
            // A torn copy is never copied to the texture; the next attempt's
            // write replaces it in the staging buffer.
            if !(copied && changes.finish()) {
                continue;
            }
            let mut encoder =
                self.state
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("nim screen upload"),
                    });
            encoder.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: &uploaded.staging,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(stride),
                        rows_per_image: Some(height),
                    },
                },
                wgpu::TexelCopyTextureInfo {
                    texture: &uploaded.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: rect.left,
                        y: rect.top,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
            self.state.queue.submit(std::iter::once(encoder.finish()));
            uploaded.last = Some(info);
            uploaded.shown = Some(info);
            uploaded.gpu = None;
            return Some(info);
        }
        None
    }

    fn create(&self, instance: &str, size: [usize; 2]) -> Uploaded {
        let device = &self.state.device;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("nim screen"),
            size: wgpu::Extent3d {
                width: size[0] as u32,
                height: size[1] as u32,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            // The bytes as the session drew them (sRGB-encoded); averaged as they
            // are, like the CPU did.
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut renderer = self.state.renderer.write();
        if let Some(resources) = renderer.callback_resources.get_mut::<Resources>() {
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nim screen"),
                layout: &resources.layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                }],
            });
            resources.slots.insert(instance.to_owned(), bind_group);
        }
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nim screen staging"),
            size: u64::from(padded_row(size[0] as u32)) * size[1] as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        Uploaded {
            size,
            texture,
            staging,
            last: None,
            shown: None,
            gpu: None,
        }
    }

    /// Drops textures that are not in `names` (the instances on screen).
    pub fn keep(&mut self, names: impl IntoIterator<Item = impl AsRef<str>>) {
        let keep: std::collections::HashSet<String> =
            names.into_iter().map(|n| n.as_ref().to_owned()).collect();
        self.uploaded.retain(|name, _| keep.contains(name));
        let mut renderer = self.state.renderer.write();
        if let Some(resources) = renderer.callback_resources.get_mut::<Resources>() {
            resources.slots.retain(|name, _| keep.contains(name));
        }
    }

    /// The picture of `instance` already in its texture, whoever uploaded it: the
    /// open view shares the texture with the instance's preview, so a screen that
    /// stopped changing has nothing new for `sync` to hand back when it opens.
    pub fn shown(&self, instance: &str) -> Option<FrameInfo> {
        self.uploaded.get(instance).and_then(|u| u.shown)
    }

    /// Whether `instance`'s screen is uploaded and can be painted.
    pub fn shows(&self, instance: &str) -> bool {
        self.uploaded.contains_key(instance)
    }

    /// Paints `instance`'s uploaded screen into `rect`, which should sit on whole
    /// pixels; `blur`: blurred past recognition, for a hidden preview.
    pub fn paint(&self, instance: &str, painter: &egui::Painter, rect: egui::Rect, blur: bool) {
        let Some(uploaded) = self.uploaded.get(instance) else {
            return;
        };
        painter.add(egui_wgpu::Callback::new_paint_callback(
            rect,
            Draw {
                instance: instance.to_owned(),
                rect,
                source: [uploaded.size[0] as f32, uploaded.size[1] as f32],
                blur,
                place: AtomicU32::new(u32::MAX),
            },
        ));
    }
}

/// Bytes per row of `width` RGBA pixels in a buffer copied to a texture: padded to
/// wgpu's 256-byte alignment.
fn padded_row(width: u32) -> u32 {
    (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
}

const VIEW_BYTES: usize = 32;

struct Draw {
    instance: String,
    rect: egui::Rect,
    source: [f32; 2],
    blur: bool,
    /// Its view's place in the ring, set by `prepare` (`u32::MAX`: not prepared).
    place: AtomicU32,
}

impl CallbackTrait for Draw {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        screen: &ScreenDescriptor,
        _encoder: &mut wgpu::CommandEncoder,
        resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(resources) = resources.get_mut::<Resources>() else {
            return Vec::new();
        };
        if !resources.slots.contains_key(&self.instance) {
            return Vec::new();
        }
        // Rounded as egui rounds the viewport it sets for this callback.
        let ppp = screen.pixels_per_point;
        let min = (self.rect.min.to_vec2() * ppp).round();
        let max = (self.rect.max.to_vec2() * ppp).round();
        let size = (max - min).max(egui::Vec2::splat(1.0));
        let mut bytes = [0u8; VIEW_BYTES];
        let values = [min.x, min.y, size.x, size.y, self.source[0], self.source[1]];
        for (chunk, value) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(values) {
            chunk.copy_from_slice(&value.to_ne_bytes());
        }
        bytes[24..28].copy_from_slice(&u32::from(resources.srgb).to_ne_bytes());
        bytes[28..32].copy_from_slice(&u32::from(self.blur).to_ne_bytes());
        let place = resources.views.push(device, queue, bytes);
        self.place.store(place, Ordering::Relaxed);
        Vec::new()
    }

    /// Every draw of the frame is prepared: the next frame starts the ring again.
    fn finish_prepare(
        &self,
        _device: &wgpu::Device,
        _queue: &wgpu::Queue,
        _encoder: &mut wgpu::CommandEncoder,
        resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        if let Some(resources) = resources.get_mut::<Resources>() {
            resources.views.frame.clear();
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        resources: &CallbackResources,
    ) {
        let Some(resources) = resources.get::<Resources>() else {
            return;
        };
        let Some(texture) = resources.slots.get(&self.instance) else {
            return;
        };
        let place = self.place.load(Ordering::Relaxed);
        if place == u32::MAX {
            return;
        }
        render_pass.set_pipeline(&resources.pipeline);
        render_pass.set_bind_group(0, texture, &[]);
        render_pass.set_bind_group(1, &resources.views.group, &[resources.views.offset(place)]);
        render_pass.draw(0..3, 0..1);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_frame_bus_is_drawn_once_the_gpu_pictures_stopped() {
        assert!(!super::bus_took_over(10_000, 9_000), "drawn from the GPU");
        assert!(!super::bus_took_over(10_000, 10_016), "both go on");
        assert!(super::bus_took_over(10_000, 10_300));
        assert!(!super::bus_took_over(10_000, 0), "never written");
    }

    #[test]
    fn rows_are_padded_for_copies_to_textures() {
        assert_eq!(super::padded_row(1920), 7680);
        assert_eq!(super::padded_row(1366), 5632);
        assert_eq!(super::padded_row(1), 256);
    }

    #[test]
    fn shader_is_valid() {
        let module = naga::front::wgsl::parse_str(super::SHADER).expect("WGSL parses");
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .expect("WGSL validates");
    }
}
