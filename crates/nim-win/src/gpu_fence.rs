//! Direct3D 11 fences: how the service learns, without spinning, that the GPU has
//! done something, and how it tells another process's GPU queue (the manager's)
//! that a picture is ready, and learns that the manager has finished with a slot.
//!
//! Fences need `ID3D11Device5` and `ID3D11DeviceContext4` (WDDM 2.2, Windows 10
//! 1703 or newer), which current AMD, NVIDIA and Intel drivers all provide. Where
//! they are missing, [`Fence::new`] gives `None` and callers keep their event-query
//! wait.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::cell::RefCell;
use std::sync::Mutex;
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE, WAIT_FAILED, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_FENCE_FLAG, D3D11_FENCE_FLAG_NONE, D3D11_FENCE_FLAG_SHARED, ID3D11Device, ID3D11Device5,
    ID3D11DeviceContext, ID3D11DeviceContext4, ID3D11Fence,
};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, INFINITE,
    ResetEvent, SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::{Interface, PCWSTR};

use nim_core::video::GpuWait;

fn failed(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// A fence on one device, signalled from its immediate context.
pub struct Fence {
    fence: ID3D11Fence,
    /// Asked, while waiting long, whether it was lost.
    device: ID3D11Device5,
    context: ID3D11DeviceContext4,
    /// The highest value signalled. Held while signalling, so that threads
    /// sharing the device signal in order and the value never goes back.
    last: Mutex<u64>,
    /// Its NT handle, owned here, when made to be shared.
    shared: Option<HANDLE>,
}

// SAFETY: fences and the multithread-protected context may be used from any thread; the
// handle is process-wide.
unsafe impl Send for Fence {}
// SAFETY: as for Send: the context is multithread-protected, and `last` is behind a mutex.
unsafe impl Sync for Fence {}

impl Drop for Fence {
    fn drop(&mut self) {
        if let Some(handle) = self.shared {
            // SAFETY: the shared handle was made by CreateSharedHandle for this fence and is
            // closed only here.
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

impl Fence {
    /// A fence starting at 0, shared by NT handle if `shared`. `Ok(None)` when the
    /// device has no fences (older drivers or Windows): the caller keeps its query.
    ///
    /// # Errors
    ///
    /// When the device has fences but the fence or its shared handle cannot be made.
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        shared: bool,
    ) -> Result<Option<Self>, String> {
        let (Ok(device5), Ok(context4)) = (
            device.cast::<ID3D11Device5>(),
            context.cast::<ID3D11DeviceContext4>(),
        ) else {
            return Ok(None);
        };
        let flags: D3D11_FENCE_FLAG = if shared {
            D3D11_FENCE_FLAG_SHARED
        } else {
            D3D11_FENCE_FLAG_NONE
        };
        let mut fence: Option<ID3D11Fence> = None;
        // SAFETY: `device5` is a live device; `fence` is written.
        unsafe { device5.CreateFence(0, flags, &mut fence) }.map_err(failed("fence"))?;
        let fence = fence.ok_or("no fence")?;
        let shared = if shared {
            // Not named, and with no security of its own: only a handle copied by
            // `handle_for` reaches another process.
            Some(
                // SAFETY: `fence` is a live fence; no name or security attributes are passed.
                unsafe { fence.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null()) }
                    .map_err(failed("cannot share a fence"))?,
            )
        } else {
            None
        };
        Ok(Some(Self {
            fence,
            device: device5,
            context: context4,
            last: Mutex::new(0),
            shared,
        }))
    }

    /// Asks the GPU to set the fence to `value` once the work queued so far is
    /// done. Not submitted until the context is flushed.
    ///
    /// # Errors
    ///
    /// When the context refuses the signal (for example, the device was removed).
    pub fn signal(&self, value: u64) -> Result<(), String> {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the context is multithread-protected and the fence is alive while `self` is.
        unsafe { self.context.Signal(&self.fence, value) }.map_err(failed("signal"))?;
        *last = (*last).max(value);
        Ok(())
    }

    /// Signals the next value, after the work queued so far, and returns it.
    ///
    /// # Errors
    ///
    /// As [`Fence::signal`].
    pub fn signal_next(&self) -> Result<u64, String> {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        let value = *last + 1;
        // SAFETY: the context is multithread-protected and the fence is alive while `self` is.
        unsafe { self.context.Signal(&self.fence, value) }.map_err(failed("signal"))?;
        *last = value;
        Ok(value)
    }

    /// The value the GPU (or, for a shared fence, any GPU) has reached.
    pub fn completed(&self) -> u64 {
        // SAFETY: the fence is alive while `self` is; reading its value has no preconditions.
        unsafe { self.fence.GetCompletedValue() }
    }

    /// Sets `event` once the fence reaches `value` (at once if it has).
    ///
    /// # Errors
    ///
    /// When the fence refuses the event.
    pub fn notify(&self, value: u64, event: &Event) -> Result<(), String> {
        // SAFETY: the fence is alive, and `event` is an open event borrowed for the call.
        unsafe { self.fence.SetEventOnCompletion(value, event.0) }.map_err(failed("fence event"))
    }

    /// Blocks this thread, without spinning, until the fence reaches `value`. The
    /// signal must have been flushed.
    ///
    /// # Errors
    ///
    /// When the fence cannot be asked to set the event, or the wait fails.
    pub fn wait(&self, value: u64) -> Result<(), String> {
        if self.completed() >= value {
            return Ok(());
        }
        WAITING.with(|event| {
            let mut event = event.borrow_mut();
            if event.is_none() {
                *event = Some(Event::new()?);
            }
            let event = event.as_ref().ok_or("no event")?;
            // A registration from an earlier wait that ended on its timeout (or
            // a lost device) may have set the event since: cleared, it cannot
            // end this wait before the fence gets there.
            // SAFETY: `event` is a valid event handle owned by this thread.
            let _ = unsafe { ResetEvent(event.0) };
            self.notify(value, event)?;
            loop {
                // SAFETY: `event` is an open event borrowed for the whole wait.
                match unsafe { WaitForSingleObject(event.0, LOST_CHECK_MS) } {
                    // Woken: done only if the fence is there; else it was such a
                    // late signal, and this wait's own is still to come.
                    WAIT_OBJECT_0 if self.completed() >= value => return Ok(()),
                    WAIT_OBJECT_0 => {}
                    WAIT_FAILED => {
                        return Err(format!(
                            "cannot wait for the GPU: {}",
                            windows::core::Error::from_thread()
                        ));
                    }
                    // Still going after this long: a lost device never gets there.
                    _ => {
                        // SAFETY: the device is alive while `self` is; the call only reads its
                        // state.
                        unsafe { self.device.GetDeviceRemovedReason() }
                            .map_err(failed("the GPU was lost"))?;
                        if self.completed() >= value {
                            return Ok(());
                        }
                    }
                }
            }
        })
    }

    /// The shared handle, to hand to another process (`handles::hand_to`).
    pub(crate) fn shared(&self) -> Result<HANDLE, String> {
        self.shared
            .ok_or_else(|| "the fence is not shared".to_string())
    }
}

/// How long [`Fence::wait`] waits before checking the device was not lost.
const LOST_CHECK_MS: u32 = 500;

thread_local! {
    /// The event [`Fence::wait`] blocks on, one per thread.
    static WAITING: RefCell<Option<Event>> = const { RefCell::new(None) };
}

/// An auto-reset event.
pub struct Event(HANDLE);

// SAFETY: an event handle may be used from any thread; Event only closes it on drop.
unsafe impl Send for Event {}
// SAFETY: setting and waiting on an event are thread-safe.
unsafe impl Sync for Event {}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the event is owned by this value and closed only here.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

impl Event {
    /// # Errors
    ///
    /// When Windows cannot create the event.
    pub fn new() -> Result<Self, String> {
        // SAFETY: creates a new unnamed event; no pointers are passed.
        unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map(Self)
            .map_err(failed("event"))
    }
}

/// What a connection waits on while the GPU reads a picture back: woken as soon
/// as the read-back is done, or after the timeout (to check its socket), whichever
/// comes first. The timeout is kept to the microsecond by a high-resolution timer.
pub struct ReadWaiter {
    pub event: Event,
    timer: HANDLE,
}

// SAFETY: the event and timer handles may be used from any thread; they are closed only on
// drop.
unsafe impl Send for ReadWaiter {}
// SAFETY: `wait` only sets the timer and waits on both handles, which is thread-safe.
unsafe impl Sync for ReadWaiter {}

impl Drop for ReadWaiter {
    fn drop(&mut self) {
        // SAFETY: the timer is owned by this value and closed only here.
        unsafe {
            let _ = CloseHandle(self.timer);
        }
    }
}

impl ReadWaiter {
    /// `None` without high-resolution timers (before Windows 10 1803): a coarser
    /// timeout would read the socket less often than today's sleep does.
    pub fn new() -> Option<Self> {
        let event = Event::new().ok()?;
        // SAFETY: no name or security attributes are passed.
        let timer = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .ok()?;
        Some(Self { event, timer })
    }
}

impl GpuWait for ReadWaiter {
    fn wait(&self, timeout: Duration) {
        // Relative, in 100 ns units.
        let due = -i64::try_from(timeout.as_nanos() / 100)
            .unwrap_or(i64::MAX)
            .max(1);
        // SAFETY: `due` outlives the call, and both handles are open while `self` lives.
        unsafe {
            if SetWaitableTimer(self.timer, &due, 0, None, None, false).is_err() {
                std::thread::sleep(timeout);
                return;
            }
            if WaitForMultipleObjects(&[self.event.0, self.timer], false, INFINITE) == WAIT_FAILED {
                std::thread::sleep(timeout);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Multithread,
    };
    use windows::Win32::System::Threading::SetEvent;

    /// A software device whose context any thread may use.
    fn device() -> Option<(ID3D11Device, ID3D11DeviceContext)> {
        let mut device = None;
        let mut context = None;
        // SAFETY: the out pointers are locals that outlive the call.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .ok()?;
        }
        let (device, context) = (device?, context?);
        // SAFETY: the context is the live one just made.
        let _ = unsafe {
            context
                .cast::<ID3D11Multithread>()
                .ok()?
                .SetMultithreadProtected(true)
        };
        Some((device, context))
    }

    /// An earlier wait's registration that set this thread's event late must not
    /// end the next wait before the fence gets there.
    #[test]
    fn a_stale_signal_does_not_end_a_wait_early() {
        let Some((device, context)) = device() else {
            eprintln!("no WARP device: skipped");
            return;
        };
        let Some(fence) = Fence::new(&device, &context, false).unwrap() else {
            eprintln!("no D3D11 fences: skipped");
            return;
        };
        // As left behind by an earlier wait that ended on its timeout.
        WAITING.with(|event| {
            let mut event = event.borrow_mut();
            let event = event.get_or_insert_with(|| Event::new().unwrap());
            // SAFETY: the event lives in this thread's slot, open for the test.
            unsafe { SetEvent(event.0) }.unwrap();
        });
        let fence = std::sync::Arc::new(fence);
        let signaller = {
            let fence = fence.clone();
            let context = context.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                fence.signal(1).unwrap();
                // SAFETY: the context is multithread-protected.
                unsafe { context.Flush() };
            })
        };
        let started = Instant::now();
        fence.wait(1).unwrap();
        assert!(
            fence.completed() >= 1,
            "returned before the fence got there"
        );
        assert!(started.elapsed() >= Duration::from_millis(250));
        signaller.join().unwrap();
    }
}
