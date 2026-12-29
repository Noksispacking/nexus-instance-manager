//! The frame bus: one shared-memory frame per instance, written by the service and
//! read by the manager.
//!
//! Layout: a header of `HEADER` bytes (layout `VERSION`), then `width × height` RGBA pixels, rows packed. The
//! header's `seq` is a seqlock: odd while the writer is copying, even when the frame
//! is complete. A reader copies the pixels and keeps the copy only if `seq` did not
//! change meanwhile. The writer copies only the rectangle that changed since its last
//! publish; the rest of the frame is already in place, and records that rectangle
//! in a ring of recent changes, so a reader that keeps its own copy of the frame
//! also copies only what changed since its last read.
//!
//! When the manager draws an instance straight from the service's GPU textures
//! (`Request::OpenGpuScreen`), the pixels stay unchanged and the header's `gpu`
//! names the texture holding each new picture instead.

#![deny(clippy::undocumented_unsafe_blocks)]
// The header is shared with another process: a size or index cut short here
// would read or write the wrong place.
#![deny(clippy::cast_possible_truncation)]

use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering, fence};

pub const MAGIC: u32 = u32::from_le_bytes(*b"HVFB");
/// 2: the header grew to hold the ring of recent changes.
/// 3: and the GPU pictures (`gpu`).
/// 4: and the area each recent GPU picture changed (`gpu_changes`).
pub const VERSION: u32 = 4;
pub const BYTES_PER_PIXEL: usize = 4;
const HEADER: usize = 512;
/// How many recent publishes the header remembers the changed rectangle of.
const CHANGES: usize = 16;
/// How many recent GPU pictures the header remembers the changed area of. A
/// reader more than this many pictures behind copies the whole picture.
pub const GPU_CHANGES: usize = 8;

/// The area one GPU picture changed, written as a seqlock of its own: `count` is
/// 0 while `rect` is being written.
#[repr(C)]
struct GpuChange {
    /// The picture's count; 0 if none, or while being written.
    count: AtomicU32,
    /// `left`, `top`, `right`, `bottom`, 16 bits each; all 0 when nothing changed.
    rect: AtomicU64,
}

/// The rectangle one publish changed.
#[repr(C)]
struct Change {
    /// The `seq` that publish ended with; 0 if none yet.
    seq: AtomicU64,
    /// `left`, `top`, `right`, `bottom`, 16 bits each.
    rect: AtomicU64,
}

#[repr(C)]
struct Header {
    magic: AtomicU32,
    version: AtomicU32,
    width: AtomicU32,
    height: AtomicU32,
    /// Bytes available for pixels after the header.
    capacity: AtomicU64,
    /// Even when complete, odd while being written. Starts at 0: nothing published yet.
    seq: AtomicU64,
    written_at_ms: AtomicI64,
    /// Publish `seq / 2` is at `seq / 2 % CHANGES`.
    changes: [Change; CHANGES],
    /// The latest GPU picture: count (32 bits, 0: none yet), generation (24 bits)
    /// and slot (8 bits), from the high bits down. See [`GpuPicture`].
    gpu: AtomicU64,
    gpu_written_at_ms: AtomicI64,
    /// GPU picture `count` changed `gpu_changes[count % GPU_CHANGES]`.
    gpu_changes: [GpuChange; GPU_CHANGES],
}

const _: () = assert!(size_of::<Header>() <= HEADER);

/// Bytes needed for a frame of up to `width × height` pixels.
pub fn region_size(width: u32, height: u32) -> usize {
    HEADER + width as usize * height as usize * BYTES_PER_PIXEL
}

/// Memory holding one frame. Another process may map the same memory, so every
/// access goes through the header's atomics or the seqlock.
struct Region {
    base: *mut u8,
    len: usize,
}

// SAFETY: the region is shared memory; all access to it is coordinated by the seqlock.
unsafe impl Send for Region {}
// SAFETY: as for Send: every access to the shared memory goes through the seqlock's atomics or
// is a copy the reader checks.
unsafe impl Sync for Region {}

impl Region {
    /// # Safety
    /// `base` must be valid for reads (and for writes, for a writer) of `len` bytes
    /// for as long as the region is used.
    #[cfg_attr(not(windows), allow(dead_code))]
    unsafe fn new(base: *mut u8, len: usize) -> Option<Self> {
        (!base.is_null() && len >= HEADER && base.align_offset(8) == 0)
            .then_some(Self { base, len })
    }

    fn header(&self) -> &Header {
        // SAFETY: in bounds, 8-aligned, and only touched through atomics.
        unsafe { &*self.base.cast::<Header>() }
    }

    fn pixels(&self) -> *mut u8 {
        // SAFETY: `HEADER` bytes are inside the region (Region::new refuses a smaller one), so
        // the offset stays in bounds.
        unsafe { self.base.add(HEADER) }
    }

    fn capacity(&self) -> usize {
        self.len - HEADER
    }
}

/// A rectangle of pixels; `right` and `bottom` are exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

impl Rect {
    pub fn full(width: u32, height: u32) -> Self {
        Self {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        }
    }

    /// The smallest rectangle covering both.
    pub fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    fn pack(self) -> u64 {
        let part = |v: u32| u64::from(v.min(u32::from(u16::MAX)));
        part(self.left) | part(self.top) << 16 | part(self.right) << 32 | part(self.bottom) << 48
    }

    fn unpack(packed: u64) -> Self {
        let part = |shift: u32| ((packed >> shift) & 0xFFFF) as u32;
        Self {
            left: part(0),
            top: part(16),
            right: part(32),
            bottom: part(48),
        }
    }

    pub fn clip(self, width: u32, height: u32) -> Self {
        Self {
            left: self.left.min(width),
            top: self.top.min(height),
            right: self.right.min(width),
            bottom: self.bottom.min(height),
        }
    }

    pub fn is_empty(self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }
}

/// Publishes frames into a region. One writer per region.
pub struct Writer {
    region: Region,
    /// The next publish copies the whole image: the region is new or its size changed.
    needs_full: AtomicBool,
}

impl Writer {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn new(region: Region) -> Self {
        let header = region.header();
        if header.magic.load(Ordering::Acquire) == MAGIC
            && header.version.load(Ordering::Relaxed) == VERSION
        {
            // Reused from an earlier run that a reader still holds open: keep the
            // sequence going so readers notice the next frame. A run that died
            // mid-write left it odd; the next publish rewrites the whole frame.
            let seq = header.seq.load(Ordering::Relaxed);
            header.seq.store((seq + 1) & !1, Ordering::Release);
        } else {
            header.seq.store(0, Ordering::Relaxed);
            header.width.store(0, Ordering::Relaxed);
            header.height.store(0, Ordering::Relaxed);
            header.written_at_ms.store(0, Ordering::Relaxed);
            for change in &header.changes {
                change.seq.store(0, Ordering::Relaxed);
            }
        }
        // Textures of an earlier run are gone.
        header.gpu.store(0, Ordering::Relaxed);
        for change in &header.gpu_changes {
            change.count.store(0, Ordering::Relaxed);
        }
        header
            .capacity
            .store(region.capacity() as u64, Ordering::Relaxed);
        header.version.store(VERSION, Ordering::Relaxed);
        header.magic.store(MAGIC, Ordering::Release);
        Self {
            region,
            needs_full: AtomicBool::new(true),
        }
    }

    /// Copies `dirty` from `image` (RGBA, rows `stride` bytes apart) and publishes
    /// the frame. Returns false if the image does not fit or is malformed.
    pub fn publish(
        &self,
        image: &[u8],
        stride: usize,
        width: u32,
        height: u32,
        dirty: Rect,
        at_ms: i64,
    ) -> bool {
        let row = width as usize * BYTES_PER_PIXEL;
        if width == 0
            || height == 0
            || stride < row
            || row * height as usize > self.region.capacity()
            || image.len() < stride * (height as usize - 1) + row
        {
            return false;
        }
        let header = self.region.header();
        let resized = header.width.load(Ordering::Relaxed) != width
            || header.height.load(Ordering::Relaxed) != height;
        let first = self.needs_full.swap(false, Ordering::Relaxed);
        let rect = if resized || first {
            Rect::full(width, height)
        } else {
            dirty.clip(width, height)
        };
        if rect.is_empty() {
            return true;
        }
        let seq = header.seq.load(Ordering::Relaxed);
        header.seq.store(seq + 1, Ordering::Relaxed);
        fence(Ordering::Release);
        header.width.store(width, Ordering::Relaxed);
        header.height.store(height, Ordering::Relaxed);
        let start = rect.left as usize * BYTES_PER_PIXEL;
        let length = (rect.right - rect.left) as usize * BYTES_PER_PIXEL;
        for y in rect.top as usize..rect.bottom as usize {
            let source = &image[y * stride + start..y * stride + start + length];
            // SAFETY: in bounds: the row fits the capacity checked above.
            unsafe {
                ptr::copy_nonoverlapping(
                    source.as_ptr(),
                    self.region.pixels().add(y * row + start),
                    length,
                );
            }
        }
        header.written_at_ms.store(at_ms, Ordering::Relaxed);
        let change = &header.changes[change_slot(seq + 2)];
        change.rect.store(rect.pack(), Ordering::Relaxed);
        change.seq.store(seq + 2, Ordering::Relaxed);
        header.seq.store(seq + 2, Ordering::Release);
        true
    }

    /// Announces a finished picture in texture `slot` of `generation` (see
    /// `Request::OpenGpuScreen`). The GPU must be done drawing it. `changed` is
    /// the area that differs from the previous picture of `generation` (empty if
    /// none); `None` if unknown, and then a reader copies the whole picture.
    pub fn present_gpu(&self, generation: u32, slot: u32, changed: Option<Rect>, at_ms: i64) {
        self.present_gpu_counted(generation, slot, self.next_gpu_count(), changed, at_ms);
    }

    /// The count the next [`present_gpu`](Self::present_gpu) announces: a GPU
    /// fence signalled with it tells the manager the picture is ready.
    pub fn next_gpu_count(&self) -> u32 {
        let header = self.region.header();
        GpuPicture::unpack(header.gpu.load(Ordering::Relaxed))
            .map_or(0, |p| p.count)
            .wrapping_add(1)
            .max(1)
    }

    /// As [`present_gpu`](Self::present_gpu), announced as picture `count` (from
    /// [`next_gpu_count`](Self::next_gpu_count)). The GPU need not be done
    /// drawing it if the textures' fence is signalled with `count` when it is
    /// (`GpuScreen::ready_fence`): the manager's GPU waits for that.
    pub fn present_gpu_counted(
        &self,
        generation: u32,
        slot: u32,
        count: u32,
        changed: Option<Rect>,
        at_ms: i64,
    ) {
        let header = self.region.header();
        let picture = GpuPicture {
            count: count.max(1),
            generation,
            slot,
            written_at_ms: at_ms,
        };
        let change = &header.gpu_changes[picture.count as usize % GPU_CHANGES];
        // A reader holding the old count sees it change and drops what it read.
        change.count.store(0, Ordering::Relaxed);
        fence(Ordering::Release);
        let rect = match changed {
            Some(r) if r.is_empty() => 0,
            Some(r) => r.pack(),
            None => Rect::full(u32::from(u16::MAX), u32::from(u16::MAX)).pack(),
        };
        change.rect.store(rect, Ordering::Relaxed);
        change.count.store(picture.count, Ordering::Release);
        header.gpu_written_at_ms.store(at_ms, Ordering::Relaxed);
        header.gpu.store(picture.pack(), Ordering::Release);
    }
}

/// A picture on the GPU, as the frame bus announces it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuPicture {
    /// Counts pictures: a new one has a new count.
    pub count: u32,
    /// Which textures (`GpuScreen::generation`), at most 24 bits.
    pub generation: u32,
    /// Which of them, at most 8 bits.
    pub slot: u32,
    /// When it was presented (may belong to the next picture, if read during one).
    pub written_at_ms: i64,
}

impl GpuPicture {
    fn pack(self) -> u64 {
        u64::from(self.count) << 32
            | u64::from(self.generation & 0xFF_FFFF) << 8
            | u64::from(self.slot & 0xFF)
    }

    fn unpack(packed: u64) -> Option<Self> {
        let count = (packed >> 32) as u32;
        (count != 0).then_some(Self {
            count,
            generation: ((packed >> 8) & 0xFF_FFFF) as u32,
            slot: (packed & 0xFF) as u32,
            written_at_ms: 0,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameInfo {
    pub width: u32,
    pub height: u32,
    /// Pass back to `Reader::read` to skip unchanged frames.
    pub seq: u64,
    pub written_at_ms: i64,
}

/// Reads frames from a region written by another process.
pub struct Reader {
    region: Region,
}

impl Reader {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn new(region: Region) -> Option<Self> {
        let header = region.header();
        let valid = header.magic.load(Ordering::Acquire) == MAGIC
            && header.version.load(Ordering::Relaxed) == VERSION
            // A capacity too big for this process's address space is not valid:
            // cut to `usize`, it could look small enough.
            && usize::try_from(header.capacity.load(Ordering::Relaxed))
                .is_ok_and(|capacity| capacity <= region.capacity());
        valid.then_some(Self { region })
    }

    /// When the newest frame was published here (not on the GPU); 0: none yet.
    pub fn written_at_ms(&self) -> i64 {
        self.region.header().written_at_ms.load(Ordering::Relaxed)
    }

    /// The latest picture presented on the GPU, if any.
    pub fn gpu_picture(&self) -> Option<GpuPicture> {
        let header = self.region.header();
        let mut picture = GpuPicture::unpack(header.gpu.load(Ordering::Acquire))?;
        picture.written_at_ms = header.gpu_written_at_ms.load(Ordering::Relaxed);
        Some(picture)
    }

    /// The area GPU pictures `after + 1 ..= upto` changed, together: what a copy of
    /// picture `after` needs to become picture `upto`. `Some` of an empty rectangle
    /// if none changed anything. `None` (copy everything) when `after` is 0, the
    /// header no longer remembers every picture in between (more than
    /// [`GPU_CHANGES`] went by), or the count wrapped. Pictures of one generation
    /// only: the caller checks `upto` is of the generation it copied `after` from,
    /// and a new generation starts with a picture that changed everything.
    pub fn gpu_changes(&self, after: u32, upto: u32) -> Option<Rect> {
        if after == 0 || upto <= after || (upto - after) as usize > GPU_CHANGES {
            return None;
        }
        let header = self.region.header();
        let mut union: Option<Rect> = None;
        for count in after + 1..=upto {
            let change = &header.gpu_changes[count as usize % GPU_CHANGES];
            let before = change.count.load(Ordering::Acquire);
            let rect = Rect::unpack(change.rect.load(Ordering::Relaxed));
            fence(Ordering::Acquire);
            if before != count || change.count.load(Ordering::Relaxed) != count {
                return None;
            }
            if !rect.is_empty() {
                union = Some(union.map_or(rect, |u| u.union(rect)));
            }
        }
        Some(union.unwrap_or(Rect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        }))
    }

    /// Copies the frame into `out` (RGBA, rows packed) if it changed since `since`.
    /// `None` if unchanged, nothing was published yet, or the writer kept it busy.
    pub fn read(&self, since: u64, out: &mut Vec<u8>) -> Option<FrameInfo> {
        let header = self.region.header();
        for _ in 0..16 {
            let seq = header.seq.load(Ordering::Acquire);
            if seq == since || seq == 0 {
                return None;
            }
            if seq & 1 == 1 {
                std::thread::yield_now();
                continue;
            }
            let width = header.width.load(Ordering::Relaxed);
            let height = header.height.load(Ordering::Relaxed);
            let length = width as usize * height as usize * BYTES_PER_PIXEL;
            if length > self.region.capacity() {
                return None;
            }
            out.resize(length, 0);
            // SAFETY: the bytes may be changing; the seq check below throws such a copy away.
            unsafe { ptr::copy_nonoverlapping(self.region.pixels(), out.as_mut_ptr(), length) };
            let written_at_ms = header.written_at_ms.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if header.seq.load(Ordering::Relaxed) == seq {
                return Some(FrameInfo {
                    width,
                    height,
                    seq,
                    written_at_ms,
                });
            }
        }
        None
    }

    /// Brings `frame` up to date: the copy of the frame (RGBA, rows packed) that the
    /// call returning `previous` left there, or anything if `previous` is `None`.
    /// Copies only the rectangle changed since `previous` when the header still
    /// remembers every publish since, otherwise the whole frame. Returns the frame
    /// and the rectangle copied, or `None` if nothing changed, nothing was published
    /// yet, or the writer kept it busy (then `frame` may be partly updated, and the
    /// next call with the same `previous` finishes it).
    pub fn update(
        &self,
        previous: Option<FrameInfo>,
        frame: &mut Vec<u8>,
    ) -> Option<(FrameInfo, Rect)> {
        // Only a frame the size `previous` left can be updated in part.
        let previous = previous
            .filter(|p| frame.len() == p.width as usize * p.height as usize * BYTES_PER_PIXEL);
        for _ in 0..16 {
            let changes = self.changes(previous)?;
            let info = changes.info();
            let row = info.width as usize * BYTES_PER_PIXEL;
            frame.resize(row * info.height as usize, 0);
            let rect = changes.rect();
            // Each changed row lands where it belongs in `frame`.
            let at = rect.top as usize * row + rect.left as usize * BYTES_PER_PIXEL;
            let copied = changes.copy_into(frame.get_mut(at..).unwrap_or_default(), row);
            if copied && changes.finish() {
                return Some((info, rect));
            }
        }
        None
    }

    /// Starts a read of what changed since `previous`, for copying straight to where
    /// it is needed (with [`Changes::copy_into`] or [`Changes::copy_to`]) and then
    /// checking with [`Changes::finish`]. Whatever was copied is only whole if
    /// `finish` says so; otherwise start again. The whole frame if `previous` is
    /// `None`, of another size, or older than the header remembers. `None` if
    /// nothing changed, nothing was published yet, or the writer kept it busy.
    pub fn changes(&self, previous: Option<FrameInfo>) -> Option<Changes<'_>> {
        let header = self.region.header();
        for _ in 0..16 {
            let seq = header.seq.load(Ordering::Acquire);
            if seq == 0 || previous.is_some_and(|p| p.seq == seq) {
                return None;
            }
            if seq & 1 == 1 {
                std::thread::yield_now();
                continue;
            }
            let width = header.width.load(Ordering::Relaxed);
            let height = header.height.load(Ordering::Relaxed);
            let length = width as usize * height as usize * BYTES_PER_PIXEL;
            if length > self.region.capacity() {
                return None;
            }
            let rect = previous
                .filter(|p| p.width == width && p.height == height)
                .and_then(|p| changed_since(header, p.seq, seq))
                .map_or(Rect::full(width, height), |r| r.clip(width, height));
            let written_at_ms = header.written_at_ms.load(Ordering::Relaxed);
            return Some(Changes {
                region: &self.region,
                info: FrameInfo {
                    width,
                    height,
                    seq,
                    written_at_ms,
                },
                rect,
            });
        }
        None
    }
}

/// A read in progress: the rectangle of the shared frame that changed, ready to be
/// copied once, straight to its destination. See [`Reader::changes`].
pub struct Changes<'a> {
    region: &'a Region,
    info: FrameInfo,
    rect: Rect,
}

impl Changes<'_> {
    /// The frame this read is of.
    pub fn info(&self) -> FrameInfo {
        self.info
    }

    /// What changed; the whole frame when there is no earlier read to build on.
    pub fn rect(&self) -> Rect {
        self.rect
    }

    /// Bytes from the first changed pixel to the last when rows are `stride` bytes
    /// apart; `None` if a row does not fit in `stride`.
    fn span(&self, stride: usize) -> Option<usize> {
        let row = (self.rect.right.saturating_sub(self.rect.left)) as usize * BYTES_PER_PIXEL;
        let rows = self.rect.bottom.saturating_sub(self.rect.top) as usize;
        if rows == 0 || row == 0 {
            return Some(0);
        }
        (stride >= row).then(|| (rows - 1) * stride + row)
    }

    /// Copies the changed rectangle into `out`, its rows `stride` bytes apart and
    /// its first pixel at `out[0]`. False if `out` is too small.
    pub fn copy_into(&self, out: &mut [u8], stride: usize) -> bool {
        match self.span(stride) {
            Some(span) if span <= out.len() => {
                // SAFETY: `out` holds `span` bytes, checked just above.
                unsafe { self.copy_raw(out.as_mut_ptr(), stride) };
                true
            }
            _ => false,
        }
    }

    /// Like [`copy_into`](Self::copy_into), into wgpu's upload memory, which may only
    /// be written: the one copy between the shared frame and the GPU.
    #[cfg(feature = "gpu")]
    pub fn copy_to(&self, mut out: wgpu_types::WriteOnly<'_, [u8]>, stride: usize) -> bool {
        match self.span(stride) {
            Some(span) if span <= out.len() => {
                // SAFETY: `out` holds `span` writable bytes, checked just above; it is only
                // written, never read.
                unsafe { self.copy_raw(out.as_raw_element_ptr().as_ptr(), stride) };
                true
            }
            _ => false,
        }
    }

    /// # Safety
    /// `out` must be valid for writes of `self.span(stride)` bytes.
    unsafe fn copy_raw(&self, out: *mut u8, stride: usize) {
        let row = self.info.width as usize * BYTES_PER_PIXEL;
        let start = self.rect.left as usize * BYTES_PER_PIXEL;
        let length = self.rect.right.saturating_sub(self.rect.left) as usize * BYTES_PER_PIXEL;
        for (i, y) in (self.rect.top as usize..self.rect.bottom as usize).enumerate() {
            // SAFETY: the source is inside the frame, which fits the region's capacity
            // (checked when the read started); the bytes may be changing, which
            // `finish` detects.
            unsafe {
                ptr::copy_nonoverlapping(
                    self.region.pixels().add(y * row + start),
                    out.add(i * stride),
                    length,
                );
            }
        }
    }

    /// True if the writer left the frame alone while it was copied: only then is
    /// the copy whole.
    pub fn finish(self) -> bool {
        fence(Ordering::Acquire);
        self.region.header().seq.load(Ordering::Relaxed) == self.info.seq
    }
}

/// Where publish `seq / 2` keeps its changed rectangle in the header's `changes`.
/// Worked out in `u64`, so writer and reader agree whatever the pointer width.
fn change_slot(seq: u64) -> usize {
    // Below CHANGES, so the conversion cannot fail.
    usize::try_from(seq / 2 % CHANGES as u64).unwrap_or(0)
}

/// The union of the rectangles publishes after `since` up to `seq` changed, or
/// `None` if the ring no longer holds all of them.
fn changed_since(header: &Header, since: u64, seq: u64) -> Option<Rect> {
    if since == 0 || since & 1 == 1 || since >= seq || (seq - since) / 2 > CHANGES as u64 {
        return None;
    }
    let mut union: Option<Rect> = None;
    let mut at = since + 2;
    while at <= seq {
        let change = &header.changes[change_slot(at)];
        if change.seq.load(Ordering::Relaxed) != at {
            return None;
        }
        let rect = Rect::unpack(change.rect.load(Ordering::Relaxed));
        union = Some(union.map_or(rect, |u| u.union(rect)));
        at += 2;
    }
    union
}

#[cfg(windows)]
pub use shared::{FrameSignal, SharedReader, SharedWriter, frame_name, frame_ready_name};

#[cfg(windows)]
mod shared {
    use std::time::Duration;
    use windows::Win32::Foundation::{CloseHandle, E_UNEXPECTED, HANDLE, INVALID_HANDLE_VALUE};

    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::Security::SECURITY_ATTRIBUTES;
    use windows::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_ALL_ACCESS, FILE_MAP_READ, MEMORY_BASIC_INFORMATION,
        MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, PAGE_READWRITE,
        UnmapViewOfFile, VirtualQuery,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, OpenEventW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForMultipleObjects,
        WaitForSingleObject,
    };
    use windows::core::{Error, PCWSTR, Result};

    use super::{Reader, Region, Writer, region_size};
    use crate::security::SecurityDescriptor;
    use crate::wide;

    /// The shared-memory name of an instance's frame. `Global\` so the service in
    /// session 0 and the manager in the user's session see the same object; only
    /// services and administrators can create objects there.
    pub fn frame_name(instance: &str) -> String {
        format!("Global\\NIM.Frame.{instance}")
    }

    /// The name of the signal set each time an instance's frame changes, for the
    /// manager that runs as process `pid`: each has its own, since a wait resets it.
    pub fn frame_ready_name(instance: &str, pid: u32) -> String {
        format!("Global\\NIM.FrameReady.{instance}.{pid}")
    }

    /// Set by the service after each publish, so the manager reads a frame the
    /// moment it is complete instead of on a timer of its own: two unsynchronised
    /// timers drop and repeat pictures, and Windows rounds timed waits up to its
    /// 15.6 ms clock tick. Auto-reset: one wait returns per publish (or per several,
    /// if they come faster than the reader).
    pub struct FrameSignal(HANDLE);

    // SAFETY: an event handle may be used from any thread.
    unsafe impl Send for FrameSignal {}
    // SAFETY: waiting on and setting an event are thread-safe; nothing else is done through
    // `&self`.
    unsafe impl Sync for FrameSignal {}

    impl Drop for FrameSignal {
        fn drop(&mut self) {
            // SAFETY: the event is owned by this value and closed only here.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    impl FrameSignal {
        /// The service's side; `sddl` decides who may wait for it. An existing
        /// signal of that name, held open by a reader, is reused.
        ///
        /// # Errors
        ///
        /// When `sddl` is not valid or the event cannot be created or opened.
        pub fn create(name: &str, sddl: &str) -> Result<Self> {
            let descriptor = SecurityDescriptor::from_sddl(sddl)?;
            let attributes = attributes(&descriptor);
            let name = wide(name);
            let handle =
                // SAFETY: `attributes` and `name` (NUL-terminated) outlive the call.
                unsafe { CreateEventW(Some(&attributes), false, false, PCWSTR(name.as_ptr()))? };
            Ok(Self(handle))
        }

        /// The manager's side, allowed only to wait. `None` if the service has not
        /// made it (the instance is not running, or an older service).
        pub fn open(name: &str) -> Option<Self> {
            let name = wide(name);
            let handle =
                // SAFETY: `name` is NUL-terminated and outlives the call.
                unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) }
                    .ok()?;
            Some(Self(handle))
        }

        pub fn set(&self) {
            // SAFETY: the event is open while `self` lives.
            unsafe {
                let _ = SetEvent(self.0);
            }
        }

        /// Waits up to `timeout` for the next publish. True if one happened.
        pub fn wait(&self, timeout: Duration) -> bool {
            let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
            // SAFETY: the event is open while `self` lives.
            unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
        }

        /// Waits up to `timeout` for any of `signals` to be set. True if one was.
        /// At most 64 (Windows' wait limit); the rest are not waited on.
        pub fn wait_any(signals: &[&Self], timeout: Duration) -> bool {
            if signals.is_empty() {
                std::thread::sleep(timeout);
                return false;
            }
            let handles: Vec<HANDLE> = signals.iter().take(64).map(|s| s.0).collect();
            let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
            // At most 64.
            let n = u32::try_from(handles.len()).unwrap_or(u32::MAX);
            // SAFETY: every handle in `handles` is an event that lives as long as `signals`.
            unsafe {
                let r = WaitForMultipleObjects(&handles, false, ms);
                r.0.wrapping_sub(WAIT_OBJECT_0.0) < n
            }
        }
    }

    /// Not inherited, with `descriptor`'s rights; it must outlive the attributes' use.
    fn attributes(descriptor: &SecurityDescriptor) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>())
                .expect("SECURITY_ATTRIBUTES is a few bytes"),
            lpSecurityDescriptor: descriptor.as_ptr(),
            bInheritHandle: false.into(),
        }
    }

    /// `size`'s high and low 32 bits, as CreateFileMappingW takes it.
    fn halves(size: u64) -> (u32, u32) {
        let [l0, l1, l2, l3, h0, h1, h2, h3] = size.to_le_bytes();
        (
            u32::from_le_bytes([h0, h1, h2, h3]),
            u32::from_le_bytes([l0, l1, l2, l3]),
        )
    }

    struct Mapping {
        handle: HANDLE,
        view: MEMORY_MAPPED_VIEW_ADDRESS,
        len: usize,
    }

    // SAFETY: the handle and view belong to this value; the memory is shared by design.
    unsafe impl Send for Mapping {}
    // SAFETY: as for Send: the view is only read and written through Region, whose seqlock
    // orders access.
    unsafe impl Sync for Mapping {}

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: the view and handle are owned by this value and released once, here.
            unsafe {
                let _ = UnmapViewOfFile(self.view);
                let _ = CloseHandle(self.handle);
            }
        }
    }

    fn map(handle: HANDLE, access: windows::Win32::System::Memory::FILE_MAP) -> Result<Mapping> {
        // SAFETY: `handle` is a mapping this module just made or opened.
        let view = unsafe { MapViewOfFile(handle, access, 0, 0, 0) };
        if view.Value.is_null() {
            let error = Error::from_thread();
            // SAFETY: the view failed, so `handle` is still ours to close.
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(error);
        }
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: `view` was just mapped, and `info` is a MEMORY_BASIC_INFORMATION of the size
        // passed.
        let filled = unsafe {
            VirtualQuery(
                Some(view.Value.cast_const()),
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        let len = if filled == 0 { 0 } else { info.RegionSize };
        Ok(Mapping { handle, view, len })
    }

    /// The service's side: creates the shared frame for an instance.
    pub struct SharedWriter {
        writer: Writer,
        mapping: Mapping,
    }

    impl SharedWriter {
        /// Creates the frame `name` for up to `width × height` pixels; `sddl` decides
        /// who may open it. If it still exists from an earlier run, because a reader
        /// holds it open, it is reused: only services and administrators can create
        /// objects in `Global\`, so it was made by this service.
        ///
        /// # Errors
        ///
        /// When `sddl` is not valid or the mapping cannot be created or mapped.
        pub fn create(name: &str, sddl: &str, width: u32, height: u32) -> Result<Self> {
            let size = region_size(width, height) as u64;
            let (high, low) = halves(size);
            let descriptor = SecurityDescriptor::from_sddl(sddl)?;
            let attributes = attributes(&descriptor);
            let name = wide(name);
            // SAFETY: `attributes` and `name` (NUL-terminated) outlive the call;
            // INVALID_HANDLE_VALUE asks for memory backed by the page file.
            let handle = unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    Some(&attributes),
                    PAGE_READWRITE,
                    high,
                    low,
                    PCWSTR(name.as_ptr()),
                )?
            };
            let mapping = map(handle, FILE_MAP_ALL_ACCESS)?;
            // A reused frame keeps its old size; publish refuses frames that do not fit.
            // SAFETY: the view is `mapping.len` bytes, writable (FILE_MAP_ALL_ACCESS), and
            // mapped as long as `mapping`, which is kept with the writer.
            let region = unsafe { Region::new(mapping.view.Value.cast(), mapping.len) }
                .ok_or_else(|| Error::from_hresult(E_UNEXPECTED))?;
            let shared = Self {
                writer: Writer::new(region),
                mapping,
            };
            // A reused frame has its rights from the earlier run.
            shared.allow(sddl)?;
            Ok(shared)
        }

        /// Lets those `sddl` names open the frame from now on, and nobody else.
        ///
        /// # Errors
        ///
        /// When `sddl` is not valid or Windows refuses it.
        pub fn allow(&self, sddl: &str) -> Result<()> {
            SecurityDescriptor::from_sddl(sddl)?.apply_to_object(self.mapping.handle)
        }

        pub fn writer(&self) -> &Writer {
            &self.writer
        }
    }

    /// The manager's side: opens an instance's frame read-only.
    pub struct SharedReader {
        reader: Reader,
        _mapping: Mapping,
    }

    impl SharedReader {
        /// `None` if the frame does not exist (the instance is not running) or is not valid.
        pub fn open(name: &str) -> Option<Self> {
            let name = wide(name);
            let handle =
                // SAFETY: `name` is NUL-terminated and outlives the call.
                unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(name.as_ptr())) }.ok()?;
            let mapping = map(handle, FILE_MAP_READ).ok()?;
            // SAFETY: the view is `mapping.len` bytes, readable, and mapped as long as
            // `mapping`, which is kept with the reader.
            let region = unsafe { Region::new(mapping.view.Value.cast(), mapping.len) }?;
            Some(Self {
                reader: Reader::new(region)?,
                _mapping: mapping,
            })
        }

        pub fn reader(&self) -> &Reader {
            &self.reader
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    impl Reader {
        fn new_unchecked(region: Region) -> Self {
            Self { region }
        }
    }

    #[cfg(windows)]
    #[test]
    fn who_may_open_a_frame_changes_while_it_is_shared() {
        let name = format!("Local\\NIM.Frame.test-{}", std::process::id());
        let frame = SharedWriter::create(&name, "D:(A;;GA;;;WD)", 4, 3).unwrap();
        let earlier = SharedReader::open(&name).expect("everyone may");
        frame.allow("D:P(A;;GA;;;SY)").unwrap();
        assert!(SharedReader::open(&name).is_none(), "SYSTEM only now");
        frame.allow("D:P(A;;GA;;;SY)(A;;GR;;;WD)").unwrap();
        assert!(SharedReader::open(&name).is_some(), "allowed again");
        // Made again while a reader holds it: the new rights count, not the old. (This
        // test is not SYSTEM: it needs rights of its own to make it again.)
        frame.allow("D:P(A;;GA;;;WD)").unwrap();
        drop(frame);
        let _again = SharedWriter::create(&name, "D:P(A;;GA;;;SY)", 4, 3).unwrap();
        assert!(SharedReader::open(&name).is_none());
        assert_eq!(earlier.reader().written_at_ms(), 0);
    }

    /// A region backed by an aligned heap buffer.
    struct Buffer(Vec<u64>);

    impl Buffer {
        fn new(width: u32, height: u32) -> Self {
            Self(vec![0; region_size(width, height).div_ceil(8)])
        }

        fn region(&mut self) -> Region {
            let len = self.0.len() * 8;
            // SAFETY: the buffer is `len` bytes, u64-aligned, and outlives the region in each
            // test.
            unsafe { Region::new(self.0.as_mut_ptr().cast(), len) }.unwrap()
        }
    }

    fn image(width: u32, height: u32, value: u8) -> Vec<u8> {
        vec![value; width as usize * height as usize * BYTES_PER_PIXEL]
    }

    #[test]
    fn publishes_and_reads_whole_frames() {
        let mut buffer = Buffer::new(4, 3);
        let writer = Writer::new(buffer.region());
        let reader = Reader::new(buffer.region()).unwrap();
        let mut out = Vec::new();
        assert_eq!(reader.read(0, &mut out), None, "nothing published yet");

        let first = image(4, 3, 7);
        // The first publish copies everything, whatever the dirty rectangle says.
        assert!(writer.publish(&first, 16, 4, 3, Rect::full(0, 0), 5));
        let info = reader.read(0, &mut out).unwrap();
        assert_eq!((info.width, info.height, info.written_at_ms), (4, 3, 5));
        assert_eq!(out, first);
        assert_eq!(reader.read(info.seq, &mut out), None, "unchanged");
    }

    #[test]
    fn copies_only_the_dirty_rectangle() {
        let mut buffer = Buffer::new(4, 3);
        let writer = Writer::new(buffer.region());
        let reader = Reader::new(buffer.region()).unwrap();
        writer.publish(&image(4, 3, 1), 16, 4, 3, Rect::full(4, 3), 1);
        let dirty = Rect {
            left: 1,
            top: 1,
            right: 3,
            bottom: 2,
        };
        writer.publish(&image(4, 3, 9), 16, 4, 3, dirty, 2);
        let mut out = Vec::new();
        reader.read(0, &mut out).unwrap();
        let pixel = |x: usize, y: usize| out[(y * 4 + x) * BYTES_PER_PIXEL];
        assert_eq!(
            (
                pixel(0, 0),
                pixel(1, 1),
                pixel(2, 1),
                pixel(3, 1),
                pixel(1, 2)
            ),
            (1, 9, 9, 1, 1)
        );
    }

    #[test]
    fn handles_strides_and_size_changes() {
        let mut buffer = Buffer::new(4, 4);
        let writer = Writer::new(buffer.region());
        let reader = Reader::new(buffer.region()).unwrap();
        // 2×2 image with 4 bytes of padding per row.
        let padded = [1, 1, 1, 1, 2, 2, 2, 2, 0, 0, 0, 0, 3, 3, 3, 3, 4, 4, 4, 4];
        assert!(writer.publish(&padded, 12, 2, 2, Rect::full(2, 2), 1));
        let mut out = Vec::new();
        let info = reader.read(0, &mut out).unwrap();
        assert_eq!((info.width, info.height), (2, 2));
        assert_eq!(out, [1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4]);
        // Too big for the region, or a short buffer.
        assert!(!writer.publish(&image(5, 4, 0), 20, 5, 4, Rect::full(5, 4), 2));
        assert!(!writer.publish(&[0; 8], 8, 2, 2, Rect::full(2, 2), 2));
    }

    #[test]
    fn a_new_writer_on_a_used_region_keeps_readers_going() {
        let mut buffer = Buffer::new(2, 2);
        let reader = Reader::new_unchecked(buffer.region());
        let first = Writer::new(buffer.region());
        first.publish(&image(2, 2, 1), 8, 2, 2, Rect::full(2, 2), 1);
        let mut out = Vec::new();
        let seen = reader.read(0, &mut out).unwrap();
        // The service restarts while the reader holds the region open.
        let _ = first;
        let second = Writer::new(buffer.region());
        assert_eq!(reader.read(seen.seq, &mut out), None, "nothing new yet");
        second.publish(&image(2, 2, 5), 8, 2, 2, Rect::full(0, 0), 2);
        let next = reader.read(seen.seq, &mut out).unwrap();
        assert!(next.seq > seen.seq);
        assert_eq!(
            out,
            image(2, 2, 5),
            "the first publish of a new writer is whole"
        );
    }

    #[test]
    fn announces_gpu_pictures() {
        let mut buffer = Buffer::new(2, 2);
        let writer = Writer::new(buffer.region());
        let reader = Reader::new(buffer.region()).unwrap();
        assert_eq!(reader.gpu_picture(), None);
        writer.present_gpu(7, 2, None, 40);
        let first = reader.gpu_picture().unwrap();
        assert_eq!(
            (
                first.count,
                first.generation,
                first.slot,
                first.written_at_ms
            ),
            (1, 7, 2, 40)
        );
        writer.present_gpu(7, 3, None, 41);
        let second = reader.gpu_picture().unwrap();
        assert_eq!((second.count, second.slot), (2, 3));
        // A fence is signalled with the count before the picture is announced.
        let next = writer.next_gpu_count();
        assert_eq!(next, 3);
        assert_eq!(writer.next_gpu_count(), 3, "asking does not announce");
        writer.present_gpu_counted(7, 0, next, None, 42);
        let third = reader.gpu_picture().unwrap();
        assert_eq!((third.count, third.slot), (3, 0));
        // A service restarting forgets its textures.
        let _ = Writer::new(buffer.region());
        assert_eq!(reader.gpu_picture(), None);
        // The pixels are untouched.
        let mut out = Vec::new();
        assert_eq!(reader.read(0, &mut out), None);
    }

    #[test]
    fn remembers_what_gpu_pictures_changed() {
        let mut buffer = Buffer::new(2, 2);
        let writer = Writer::new(buffer.region());
        let reader = Reader::new(buffer.region()).unwrap();
        let rect = |left, top, right, bottom| Rect {
            left,
            top,
            right,
            bottom,
        };
        let empty = rect(0, 0, 0, 0);
        writer.present_gpu(7, 0, None, 1);
        writer.present_gpu(7, 1, Some(rect(10, 10, 20, 20)), 2);
        writer.present_gpu(7, 2, Some(empty), 3);
        writer.present_gpu(7, 3, Some(rect(5, 15, 12, 30)), 4);
        assert_eq!(reader.gpu_picture().unwrap().count, 4);
        assert_eq!(reader.gpu_changes(0, 4), None, "no earlier copy");
        assert_eq!(reader.gpu_changes(1, 2), Some(rect(10, 10, 20, 20)));
        assert_eq!(reader.gpu_changes(2, 3), Some(empty), "nothing changed");
        assert_eq!(reader.gpu_changes(1, 4), Some(rect(5, 10, 20, 30)));
        assert_eq!(reader.gpu_changes(4, 4), None, "nothing to add up");
        for _ in 0..GPU_CHANGES {
            writer.present_gpu(7, 0, Some(rect(1, 1, 2, 2)), 5);
        }
        let last = reader.gpu_picture().unwrap().count;
        assert_eq!(
            reader.gpu_changes(last - u32::try_from(GPU_CHANGES).unwrap(), last),
            Some(rect(1, 1, 2, 2))
        );
        assert_eq!(
            reader.gpu_changes(last - u32::try_from(GPU_CHANGES).unwrap() - 1, last),
            None,
            "too far behind"
        );
        writer.present_gpu(7, 0, None, 6);
        assert_eq!(
            reader.gpu_changes(last, last + 1),
            Some(Rect::full(u32::from(u16::MAX), u32::from(u16::MAX))),
            "an unknown change covers everything"
        );
    }

    #[test]
    fn updates_copy_only_what_changed() {
        let mut buffer = Buffer::new(4, 3);
        let writer = Writer::new(buffer.region());
        let reader = Reader::new(buffer.region()).unwrap();
        let mut frame = Vec::new();
        assert_eq!(
            reader.update(None, &mut frame),
            None,
            "nothing published yet"
        );
        writer.publish(&image(4, 3, 1), 16, 4, 3, Rect::full(4, 3), 1);
        let (first, rect) = reader.update(None, &mut frame).unwrap();
        assert_eq!(rect, Rect::full(4, 3));
        assert_eq!(frame, image(4, 3, 1));
        assert_eq!(reader.update(Some(first), &mut frame), None, "unchanged");

        let a = Rect {
            left: 1,
            top: 0,
            right: 2,
            bottom: 1,
        };
        let b = Rect {
            left: 2,
            top: 2,
            right: 3,
            bottom: 3,
        };
        writer.publish(&image(4, 3, 5), 16, 4, 3, a, 2);
        writer.publish(&image(4, 3, 6), 16, 4, 3, b, 3);
        let (second, rect) = reader.update(Some(first), &mut frame).unwrap();
        assert_eq!(rect, a.union(b), "both publishes since the last read");
        assert_eq!(second.written_at_ms, 3);
        let pixel = |frame: &[u8], x: usize, y: usize| frame[(y * 4 + x) * BYTES_PER_PIXEL];
        assert_eq!(
            (
                pixel(&frame, 0, 0),
                pixel(&frame, 1, 0),
                pixel(&frame, 2, 2)
            ),
            (1, 5, 6)
        );

        // More publishes than the ring remembers: the whole frame again.
        for at in 0..CHANGES as i64 + 1 {
            writer.publish(&image(4, 3, 8), 16, 4, 3, a, 10 + at);
        }
        frame.fill(0);
        let (_, rect) = reader.update(Some(second), &mut frame).unwrap();
        assert_eq!(rect, Rect::full(4, 3));
        assert_eq!(
            (
                pixel(&frame, 0, 0),
                pixel(&frame, 1, 0),
                pixel(&frame, 2, 2)
            ),
            (1, 8, 6)
        );
    }

    #[test]
    fn updates_read_everything_after_a_size_change() {
        let mut buffer = Buffer::new(4, 4);
        let writer = Writer::new(buffer.region());
        let reader = Reader::new(buffer.region()).unwrap();
        let mut frame = Vec::new();
        writer.publish(&image(4, 4, 1), 16, 4, 4, Rect::full(4, 4), 1);
        let (first, _) = reader.update(None, &mut frame).unwrap();
        writer.publish(&image(2, 2, 3), 8, 2, 2, Rect::full(0, 0), 2);
        let (info, rect) = reader.update(Some(first), &mut frame).unwrap();
        assert_eq!((info.width, info.height, rect), (2, 2, Rect::full(2, 2)));
        assert_eq!(frame, image(2, 2, 3));
    }

    #[test]
    fn changes_copy_straight_to_a_padded_destination() {
        let mut buffer = Buffer::new(4, 3);
        let writer = Writer::new(buffer.region());
        let reader = Reader::new(buffer.region()).unwrap();
        assert!(reader.changes(None).is_none(), "nothing published yet");
        let mut first = image(4, 3, 0);
        for (i, byte) in first.iter_mut().enumerate() {
            *byte = i.to_le_bytes()[0];
        }
        writer.publish(&first, 16, 4, 3, Rect::full(4, 3), 1);

        // The whole frame, rows padded to 20 bytes as GPU uploads want.
        let changes = reader.changes(None).unwrap();
        assert_eq!(changes.rect(), Rect::full(4, 3));
        let mut out = vec![0xEE; 20 * 3];
        assert!(!changes.copy_into(&mut out[..20 * 2 + 15], 20), "too small");
        assert!(
            !changes.copy_into(&mut out, 12),
            "a row does not fit the stride"
        );
        assert!(changes.copy_into(&mut out, 20));
        let info = changes.info();
        assert!(changes.finish());
        for y in 0..3 {
            assert_eq!(out[y * 20..y * 20 + 16], first[y * 16..y * 16 + 16]);
            assert_eq!(
                out[y * 20 + 16..y * 20 + 20],
                [0xEE; 4],
                "padding untouched"
            );
        }
        assert!(reader.changes(Some(info)).is_none(), "unchanged");

        // Then only the changed rectangle, packed from the start of `out`.
        let dirty = Rect {
            left: 1,
            top: 1,
            right: 3,
            bottom: 3,
        };
        writer.publish(&image(4, 3, 9), 16, 4, 3, dirty, 2);
        let changes = reader.changes(Some(info)).unwrap();
        assert_eq!(changes.rect(), dirty);
        let mut out = vec![0; 8 * 2];
        assert!(changes.copy_into(&mut out, 8));
        assert!(changes.finish());
        assert_eq!(out, vec![9; 16]);
    }

    #[test]
    fn a_copy_overtaken_by_a_publish_is_refused() {
        let mut buffer = Buffer::new(2, 2);
        let writer = Writer::new(buffer.region());
        let reader = Reader::new(buffer.region()).unwrap();
        writer.publish(&image(2, 2, 1), 8, 2, 2, Rect::full(2, 2), 1);
        let changes = reader.changes(None).unwrap();
        writer.publish(&image(2, 2, 2), 8, 2, 2, Rect::full(2, 2), 2);
        let mut out = vec![0; 16];
        assert!(changes.copy_into(&mut out, 8));
        assert!(!changes.finish(), "the frame changed during the copy");
    }

    #[cfg(feature = "gpu")]
    #[test]
    fn changes_copy_into_write_only_memory() {
        let mut buffer = Buffer::new(2, 2);
        let writer = Writer::new(buffer.region());
        let reader = Reader::new(buffer.region()).unwrap();
        writer.publish(&image(2, 2, 7), 8, 2, 2, Rect::full(2, 2), 1);
        let changes = reader.changes(None).unwrap();
        let mut out = vec![0u8; 256 + 8];
        assert!(changes.copy_to(wgpu_types::WriteOnly::from_mut(out.as_mut_slice()), 256));
        assert!(changes.finish());
        assert_eq!(out[..8], [7; 8]);
        assert_eq!(out[256..], [7; 8]);
        assert!(out[8..256].iter().all(|&b| b == 0));
    }

    #[test]
    fn rects_pack_losslessly() {
        let rect = Rect {
            left: 1,
            top: 1080,
            right: 1920,
            bottom: 65_535,
        };
        assert_eq!(Rect::unpack(rect.pack()), rect);
    }

    #[test]
    fn rejects_regions_without_a_frame() {
        let mut buffer = Buffer::new(2, 2);
        assert!(Reader::new(buffer.region()).is_none());
        let mut tiny = [0u64; 4];
        // SAFETY: `tiny` is 32 bytes and outlives the call, which refuses it.
        assert!(unsafe { Region::new(tiny.as_mut_ptr().cast(), 32) }.is_none());
    }

    #[test]
    fn readers_never_see_a_torn_frame() {
        const W: u32 = 64;
        const H: u32 = 64;
        let buffer = Arc::new(std::sync::Mutex::new(Buffer::new(W, H)));
        let region = buffer.lock().unwrap().region();
        let reader_region = buffer.lock().unwrap().region();
        let writer = Writer::new(region);
        let reader = Reader::new(reader_region).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let finished = done.clone();
        let writing = thread::spawn(move || {
            for value in 1..=2000u32 {
                let frame = image(W, H, (value % 251) as u8);
                writer.publish(
                    &frame,
                    (W * 4) as usize,
                    W,
                    H,
                    Rect::full(W, H),
                    i64::from(value),
                );
            }
            finished.store(true, Ordering::Release);
        });
        let mut out = Vec::new();
        let mut seen = 0;
        let mut since = 0;
        while !done.load(Ordering::Acquire) {
            if let Some(info) = reader.read(since, &mut out) {
                since = info.seq;
                let first = out[0];
                assert!(out.iter().all(|&b| b == first), "torn frame");
                seen += 1;
            }
        }
        writing.join().unwrap();
        // On a busy machine the writer can finish before the reader gets a clean
        // copy; once it has stopped, the last frame always reads whole.
        if let Some(info) = reader.read(since, &mut out) {
            let first = out[0];
            assert!(out.iter().all(|&b| b == first), "torn frame");
            assert_eq!(info.written_at_ms, 2000);
            seen += 1;
        }
        assert!(seen > 0);
        drop(buffer);
    }
}
