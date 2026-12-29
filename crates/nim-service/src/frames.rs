//! Publishes each instance's screen on the frame bus, where the manager reads it,
//! only as often as the manager shows it. With `gpu_compose`, the screens the
//! manager shows (the open instance and the previews on screen) can instead stay
//! on the GPU: the manager opens their textures (`Request::OpenGpuScreen`) and the
//! frame bus only announces each picture. With `capture_agent`, an agent in the
//! session captures it on the GPU instead: while the manager draws its
//! textures, the connection is held to the hidden rate and publishes nothing.
//!
//! Several Windows users may each have a manager open, and every one says what it
//! shows for itself ([`Viewer`]). An instance is published as often as the manager
//! that wants it most often needs, and leaves the frame bus only while every manager
//! that shows it draws it from the GPU.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use nim_core::protocol::GpuScreen;
use nim_core::security::{frame_ready_sddl, frame_sddl};
use nim_core::view::{
    DEFAULT_PREVIEW_FPS, FOCUSED_FPS, HIDDEN_PICTURE_MS, MAX_RESOLUTION, frame_interval_ms,
};
use nim_rdp::{Dirty, FrameSink};
use nim_win::framebus::{FrameSignal, Rect, SharedWriter, frame_name, frame_ready_name};
use nim_win::gpu_compose::{Presenter, Rect as GpuRect, SharedScreen};
use nim_win::process::Running;
use tracing::{info, warn};

use crate::history::now_ms;

/// What one manager shows, as it last said (`set_view`).
struct View {
    preview_ms: u64,
    /// Between the open instance's pictures.
    open_ms: u64,
    focused: Option<String>,
    /// The instances on screen; `None`: all of them.
    visible: Option<Vec<String>>,
}

impl Default for View {
    fn default() -> Self {
        Self {
            preview_ms: frame_interval_ms(DEFAULT_PREVIEW_FPS),
            open_ms: frame_interval_ms(FOCUSED_FPS),
            focused: None,
            visible: None,
        }
    }
}

impl View {
    fn focuses(&self, instance: &str) -> bool {
        self.focused.as_deref() == Some(instance)
    }

    fn lists(&self, instance: &str) -> bool {
        self.visible
            .as_ref()
            .is_none_or(|v| v.iter().any(|n| n == instance))
    }

    /// Whether the manager shows `instance`: open, or a preview on screen.
    fn shows(&self, instance: &str) -> bool {
        self.focuses(instance) || self.lists(instance)
    }

    fn interval_ms(&self, instance: &str) -> u64 {
        interval_ms(
            self.focuses(instance),
            self.lists(instance),
            self.preview_ms,
            self.open_ms,
        )
    }
}

/// One open manager.
struct Viewer {
    pid: u32,
    /// The Windows user it runs as.
    user: String,
    /// `None` if it could not be opened: then it counts as gone once a connection of
    /// its ends.
    process: Option<Arc<Running>>,
    view: View,
    /// The generation of the textures it was handed, by instance, until it closes them
    /// or shows something else.
    offered: HashMap<String, u32>,
    /// The instances it draws from the GPU: it said it opened the textures.
    draws: HashSet<String>,
    /// The agent's textures it was handed, by instance.
    handed: HashMap<String, u32>,
    /// Those it could not draw (another GPU): not offered to it again.
    refused: HashMap<String, u32>,
}

impl Viewer {
    fn new(pid: u32, user: String, process: Option<Arc<Running>>, view: View) -> Self {
        Self {
            pid,
            user,
            process,
            view,
            offered: HashMap::new(),
            draws: HashSet::new(),
            handed: HashMap::new(),
            refused: HashMap::new(),
        }
    }

    /// It opened textures `generation` of `instance`. `false` if they are not the ones
    /// it was handed last, or it closed them since: a late message must not stop the
    /// frame bus.
    fn draw(&mut self, instance: &str, generation: u32) -> bool {
        if self.offered.get(instance) != Some(&generation) {
            return false;
        }
        self.draws.insert(instance.to_owned());
        true
    }

    /// Forgets what it was handed of the instances `keep` refuses; whether it drew any
    /// of them.
    fn withdraw(&mut self, keep: impl Fn(&str) -> bool) -> bool {
        self.offered.retain(|name, _| keep(name));
        let before = self.draws.len();
        self.draws.retain(|name| keep(name));
        self.draws.len() != before
    }

    fn refuses(&self, instance: &str, generation: u32) -> bool {
        self.refused.get(instance) == Some(&generation)
    }
}

/// The open managers, the one open longest first.
#[derive(Default)]
struct Viewers {
    open: Vec<Viewer>,
    /// Stands in for a manager until the first one says what it shows.
    before: Option<View>,
}

impl Viewers {
    fn new() -> Self {
        Self {
            open: Vec::new(),
            before: Some(View::default()),
        }
    }

    fn get(&mut self, pid: Option<u32>) -> Option<&mut Viewer> {
        let pid = pid?;
        self.open.iter_mut().find(|v| v.pid == pid)
    }

    fn views(&self) -> impl Iterator<Item = &View> {
        self.open.iter().map(|v| &v.view).chain(&self.before)
    }

    /// The managers that show `instance`.
    fn showing<'a>(&'a self, instance: &'a str) -> impl Iterator<Item = &'a Viewer> {
        self.open.iter().filter(move |v| v.view.shows(instance))
    }

    fn shows(&self, instance: &str) -> bool {
        self.views().any(|v| v.shows(instance))
    }

    fn focuses(&self, instance: &str) -> bool {
        self.views().any(|v| v.focuses(instance))
    }

    /// Between `instance`'s pictures: as often as the manager that needs it most.
    fn interval_ms(&self, instance: &str) -> u64 {
        self.views()
            .map(|v| v.interval_ms(instance))
            .min()
            .unwrap_or(HIDDEN_PICTURE_MS)
    }

    /// Whether every manager that shows `instance` draws it from the GPU, and at least
    /// one does.
    fn all_draw(&self, instance: &str) -> bool {
        let mut showing = self.showing(instance).peekable();
        showing.peek().is_some() && showing.all(|v| v.draws.contains(instance))
    }

    /// Whether the agent's textures `generation` of `instance` are of use: not once
    /// every manager that shows it (or every one, if none does) refused them.
    fn takes_agent(&self, instance: &str, generation: u32) -> bool {
        let mut any = false;
        let shown = self.showing(instance).next().is_some();
        for viewer in &self.open {
            if shown && !viewer.view.shows(instance) {
                continue;
            }
            if !viewer.refuses(instance, generation) {
                return true;
            }
            any = true;
        }
        !any
    }
}

/// How far apart an instance's pictures are: the open view's rate when open, the
/// preview rate when on screen, otherwise only now and then (never more often than
/// previews).
fn interval_ms(focused: bool, visible: bool, preview_ms: u64, open_ms: u64) -> u64 {
    if focused {
        open_ms
    } else if visible {
        preview_ms
    } else {
        preview_ms.max(HIDDEN_PICTURE_MS)
    }
}

struct Publisher {
    instance: String,
    writer: SharedWriter,
    /// Set after each publish, by the manager's process. One that could not be made is
    /// missing, and then that manager reads on its own timer.
    ready: Mutex<HashMap<u32, FrameSignal>>,
    gpu: Arc<GpuScreens>,
}

impl Publisher {
    /// Makes the signal the manager `pid`, which runs as `user`, waits for.
    fn signal_to(&self, pid: u32, user: &str) {
        let Some(sddl) = frame_ready_sddl(user) else {
            return;
        };
        match FrameSignal::create(&frame_ready_name(&self.instance, pid), &sddl) {
            Ok(signal) => {
                self.signals().insert(pid, signal);
            }
            Err(e) => warn!(
                instance = self.instance,
                "no frame-changed signal, so the manager polls: {e}"
            ),
        }
    }

    fn signals(&self) -> MutexGuard<'_, HashMap<u32, FrameSignal>> {
        self.ready.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Tells every manager that the frame changed.
    fn changed(&self) {
        for signal in self.signals().values() {
            signal.set();
        }
    }

    /// Announces a picture in `slot` of textures `generation`, which changed
    /// `changed` of the previous one (`None`: unknown, so everything); as picture
    /// `count` if given (the value its textures' `ready` fence is signalled with).
    fn present_gpu(&self, generation: u32, slot: usize, count: Option<u32>, changed: Option<Rect>) {
        let writer = self.writer.writer();
        let at = now_ms();
        match count {
            Some(count) => writer.present_gpu_counted(generation, slot as u32, count, changed, at),
            None => writer.present_gpu(generation, slot as u32, changed, at),
        }
        self.changed();
    }
}

impl FrameSink for Publisher {
    fn frame(&self, image: &[u8], stride: usize, width: u16, height: u16, dirty: Dirty) {
        // The manager draws the agent's pictures.
        if self.gpu.agent_delivers(&self.instance) {
            return;
        }
        let area = Rect {
            left: dirty.left.into(),
            top: dirty.top.into(),
            right: dirty.right.into(),
            bottom: dirty.bottom.into(),
        };
        let published = self.writer.writer().publish(
            image,
            stride,
            width.into(),
            height.into(),
            area,
            now_ms(),
        );
        if published {
            self.changed();
        }
    }

    fn interval(&self) -> Duration {
        // Pictures come from the agent: Windows' encoder all but stops.
        if self.gpu.agent_delivers(&self.instance) {
            return Duration::from_millis(HIDDEN_PICTURE_MS);
        }
        Duration::from_millis(self.gpu.viewers().interval_ms(&self.instance))
    }
}

/// The instances whose screens are on the GPU, and the managers that draw them.
struct GpuScreens {
    viewers: Mutex<Viewers>,
    screens: Mutex<HashMap<String, Arc<SharedScreen>>>,
    /// The textures each instance's agent captures into.
    agents: Mutex<HashMap<String, Arc<SharedScreen>>>,
}

impl GpuScreens {
    /// Locked on its own: never while holding `screens` or `agents`.
    fn viewers(&self) -> MutexGuard<'_, Viewers> {
        self.viewers.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn agents(&self) -> MutexGuard<'_, HashMap<String, Arc<SharedScreen>>> {
        self.agents.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `instance`'s agent textures, unless the managers refused them.
    fn agent(&self, instance: &str) -> Option<Arc<SharedScreen>> {
        let screen = self.agents().get(instance).cloned()?;
        self.viewers()
            .takes_agent(instance, screen.generation)
            .then_some(screen)
    }

    /// Whether every manager that shows `instance` draws it from its agent's textures
    /// (or is about to): its connection then only needs to stay alive.
    fn agent_delivers(&self, instance: &str) -> bool {
        self.agent(instance).is_some() && self.viewers().all_draw(instance)
    }
}

/// One instance's [`Presenter`]: the GPU compositor of its connection presents
/// there.
struct ScreenPresenter {
    instance: String,
    publisher: Option<Arc<Publisher>>,
    gpu: Arc<GpuScreens>,
}

impl Presenter for ScreenPresenter {
    fn wanted(&self) -> bool {
        // Not while a manager reads the frame bus, nor while the agent's pictures are
        // drawn instead.
        let all_draw = self.gpu.viewers().all_draw(&self.instance);
        all_draw && self.gpu.agent(&self.instance).is_none()
    }

    fn managers(&self) -> usize {
        self.gpu.viewers().showing(&self.instance).count()
    }

    /// The open instance gets every frame; a preview one picture per interval.
    fn every_frame(&self) -> bool {
        self.gpu.viewers().focuses(&self.instance)
    }

    fn screen(&self, screen: Result<Arc<SharedScreen>, String>) {
        let mut screens = self.gpu.screens.lock().unwrap_or_else(|e| e.into_inner());
        match screen {
            Ok(screen) => {
                screens.insert(self.instance.clone(), screen);
            }
            Err(e) => {
                warn!(
                    instance = self.instance,
                    "the screen cannot be drawn from the GPU: {e}"
                );
                screens.remove(&self.instance);
            }
        }
    }

    fn gone(&self, generation: u32) {
        let mut screens = self.gpu.screens.lock().unwrap_or_else(|e| e.into_inner());
        // Not a newer connection's.
        if screens
            .get(&self.instance)
            .is_some_and(|s| s.generation == generation)
        {
            screens.remove(&self.instance);
        }
    }

    fn connecting(&self) {
        let removed = self
            .gpu
            .screens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.instance);
        if let Some(screen) = removed {
            info!(
                instance = self.instance,
                generation = screen.generation,
                "new connection: the earlier screen textures are no longer offered"
            );
        }
    }

    fn note(&self, message: String) {
        info!(instance = self.instance, "{message}");
    }

    fn next_count(&self) -> u32 {
        self.publisher
            .as_ref()
            .map_or(1, |p| p.writer.writer().next_gpu_count())
    }

    fn presented(&self, generation: u32, slot: usize, count: u32, changed: Option<GpuRect>) {
        if let Some(publisher) = &self.publisher {
            let changed = changed.map(|r| Rect {
                left: u32::from(r.left),
                top: u32::from(r.top),
                right: u32::from(r.right),
                bottom: u32::from(r.bottom),
            });
            publisher.present_gpu(generation, slot, Some(count), changed);
        }
    }
}

pub struct Frames {
    /// The Windows users who may read the frames, as a security descriptor.
    readers: Mutex<String>,
    publishers: Mutex<HashMap<String, Arc<Publisher>>>,
    gpu: Arc<GpuScreens>,
}

/// How long a manager that closed its connection has to end.
const ENDS_WITHIN: Duration = Duration::from_secs(5);

impl Frames {
    /// `users`: the SIDs of the Windows users who may read the frames.
    pub fn new(users: &[String]) -> Self {
        Self {
            readers: Mutex::new(frame_sddl(users)),
            publishers: Mutex::new(HashMap::new()),
            gpu: Arc::new(GpuScreens {
                viewers: Mutex::new(Viewers::new()),
                screens: Mutex::default(),
                agents: Mutex::default(),
            }),
        }
    }

    fn publishers(&self) -> MutexGuard<'_, HashMap<String, Arc<Publisher>>> {
        self.publishers.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lets `users`, and nobody else, read the frames from now on.
    pub fn allow(&self, users: &[String]) {
        // `readers` first and until the end, as `sink` does: no frame is made with the
        // old users meanwhile.
        let mut readers = self.readers.lock().unwrap_or_else(|e| e.into_inner());
        *readers = frame_sddl(users);
        for (instance, publisher) in self.publishers().iter() {
            if let Err(e) = publisher.writer.allow(&readers) {
                warn!(instance, "a new Windows user cannot see the screen: {e}");
            }
        }
    }

    /// The manager `pid`, which runs as `user`, shows previews at `preview_fps`;
    /// `focused`, if any, at up to `open_fps`; instances not in `visible` (when given)
    /// only now and then.
    pub fn set_view(
        &self,
        pid: Option<u32>,
        user: &str,
        preview_fps: u32,
        open_fps: u32,
        focused: Option<String>,
        visible: Option<Vec<String>>,
    ) {
        let Some(pid) = pid else {
            return;
        };
        let view = View {
            preview_ms: frame_interval_ms(preview_fps),
            open_ms: frame_interval_ms(open_fps),
            focused,
            visible,
        };
        {
            let mut viewers = self.gpu.viewers();
            // An earlier process with the same id.
            viewers.open.retain(|v| {
                v.pid != pid || v.process.as_ref().is_none_or(|p| !p.ended(Duration::ZERO))
            });
            if let Some(viewer) = viewers.get(Some(pid)) {
                viewer.view = view;
                // It draws from the GPU only instances it shows.
                let Viewer {
                    view,
                    offered,
                    draws,
                    ..
                } = viewer;
                offered.retain(|name, _| view.shows(name));
                draws.retain(|name| view.shows(name));
                return;
            }
            let process = Running::open(pid).ok().map(Arc::new);
            viewers.before = None;
            viewers
                .open
                .push(Viewer::new(pid, user.to_owned(), process, view));
            info!(pid, open = viewers.open.len(), "a manager opened");
        }
        // A frame made meanwhile makes its own (`sink`).
        let publishers: Vec<_> = self.publishers().values().cloned().collect();
        for publisher in publishers {
            publisher.signal_to(pid, user);
        }
    }

    /// The connection on which manager `pid` said what it shows ended. If the manager
    /// ends too, that no longer counts; waits for it a little.
    pub fn hung_up(&self, pid: Option<u32>) {
        let process = match self.gpu.viewers().get(pid) {
            Some(viewer) => viewer.process.clone(),
            None => return,
        };
        if process.as_ref().is_some_and(|p| !p.ended(ENDS_WITHIN)) {
            return;
        }
        let Some(pid) = pid else {
            return;
        };
        let left = {
            let mut viewers = self.gpu.viewers();
            let before = viewers.open.len();
            // Not a later process that got the same id.
            viewers.open.retain(|v| {
                v.pid != pid
                    || match (&v.process, &process) {
                        (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
                        (a, b) => a.is_some() != b.is_some(),
                    }
            });
            if viewers.open.len() == before {
                return;
            }
            viewers.open.len()
        };
        for publisher in self.publishers().values() {
            publisher.signals().remove(&pid);
        }
        info!(pid, open = left, "a manager closed");
    }

    /// Where `instance`'s GPU compositor presents its screen.
    pub fn presenter(&self, instance: &str) -> Arc<dyn Presenter> {
        Arc::new(ScreenPresenter {
            instance: instance.to_owned(),
            publisher: self.publishers().get(instance).cloned(),
            gpu: self.gpu.clone(),
        })
    }

    /// Hands `instance`'s screen textures to process `pid` (the manager, on the
    /// pipe). The frame bus still gets every picture until it says it could open
    /// them (`draw_gpu_screen`): they may be on another GPU than its window.
    pub fn open_gpu_screen(&self, instance: &str, pid: Option<u32>) -> Result<GpuScreen, String> {
        let pid = pid.ok_or("cannot tell which process asks")?;
        let not_shown = || format!("{instance} is not on the manager's screen");
        let refused = {
            let mut viewers = self.gpu.viewers();
            let viewer = viewers
                .get(Some(pid))
                .filter(|v| v.view.shows(instance))
                .ok_or_else(not_shown)?;
            viewer.refused.get(instance).copied()
        };
        // The agent's pictures first: they cost no encoding or decoding.
        let agent = self.gpu.agent(instance);
        if let Some(agent) = &agent
            && refused == Some(agent.generation)
        {
            // Another manager draws them: this one reads the frame bus.
            return Err(format!("the manager could not draw {instance}'s textures"));
        }
        let screen = agent
            .clone()
            .or_else(|| {
                self.gpu
                    .screens
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(instance)
                    .cloned()
            })
            .ok_or_else(|| {
                format!(
                    "{instance}'s screen is not on the GPU (needs graphics h264 and gpu-compose on)"
                )
            })?;
        let handles = screen.handles_for(pid)?;
        // Without them the service waits for its GPU before each announcement.
        let fences = screen.fence_handles_for(pid).unwrap_or_else(|e| {
            warn!(
                instance,
                "the screen's GPU fences cannot be handed over: {e}"
            );
            None
        });
        screen.opened();
        {
            let mut viewers = self.gpu.viewers();
            // Gone or showing something else since: the handles go with its process.
            let viewer = viewers
                .get(Some(pid))
                .filter(|v| v.view.shows(instance))
                .ok_or_else(not_shown)?;
            viewer
                .offered
                .insert(instance.to_owned(), screen.generation);
            if agent.is_some() {
                viewer.handed.insert(instance.to_owned(), screen.generation);
            }
        }
        info!(
            instance,
            generation = screen.generation,
            from = if agent.is_some() {
                "agent"
            } else {
                "connection"
            },
            fences = fences.is_some(),
            adapter = %format_args!("{:08X}:{:08X}", screen.adapter.0, screen.adapter.1),
            "screen textures handed to the manager"
        );
        Ok(GpuScreen {
            generation: screen.generation,
            adapter: screen.adapter,
            width: screen.width.into(),
            height: screen.height.into(),
            handles,
            ready_fence: fences.map(|f| f.0),
            released_fence: fences.map(|f| f.1),
        })
    }

    /// The manager `pid` opened the textures `generation` of `instance` it was handed,
    /// and draws from them from now on.
    ///
    /// # Errors
    ///
    /// When it closed them, or no longer shows the instance.
    pub fn draw_gpu_screen(
        &self,
        instance: &str,
        generation: u32,
        pid: Option<u32>,
    ) -> Result<(), String> {
        let drawn = self
            .gpu
            .viewers()
            .get(pid)
            .is_some_and(|v| v.draw(instance, generation));
        if !drawn {
            return Err(format!(
                "{instance}'s textures {generation} are no longer handed to the manager"
            ));
        }
        info!(
            instance,
            generation, "the manager draws the screen from the GPU"
        );
        Ok(())
    }

    /// The manager `pid` no longer draws `instance` from the GPU.
    pub fn close_gpu_screen(&self, instance: &str, pid: Option<u32>) {
        let agent = self.gpu.agents().get(instance).map(|s| s.generation);
        let mut viewers = self.gpu.viewers();
        let Some(viewer) = viewers.get(pid) else {
            return;
        };
        // It gives up only on textures it cannot draw: not the agent's again.
        if let Some(generation) = agent
            && viewer.handed.get(instance) == Some(&generation)
            && viewer.refused.insert(instance.to_owned(), generation) != Some(generation)
        {
            warn!(
                instance,
                generation,
                "the manager cannot draw the agent's textures (another GPU?): \
                 the connection's pictures are used"
            );
        }
        if viewer.withdraw(|name| name != instance) {
            info!(
                instance,
                "the manager draws the screen from the frame bus again"
            );
        }
    }

    /// Whether a manager has `instance` open (shown at the full frame rate).
    pub fn is_open(&self, instance: &str) -> bool {
        self.gpu.viewers().focuses(instance)
    }

    /// The sink for `instance`'s screen, creating its shared frame the first time.
    /// `None` if it cannot be created; the instance then runs without a live view.
    pub fn sink(&self, instance: &str) -> Option<Arc<dyn FrameSink>> {
        let readers = self.readers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(publisher) = self.publishers().get(instance) {
            return Some(publisher.clone());
        }
        // Made for the largest resolution, so changing resolution needs no new frame.
        match SharedWriter::create(
            &frame_name(instance),
            &readers,
            MAX_RESOLUTION.width.into(),
            MAX_RESOLUTION.height.into(),
        ) {
            Ok(writer) => {
                let publisher = Arc::new(Publisher {
                    instance: instance.to_owned(),
                    writer,
                    ready: Mutex::default(),
                    gpu: self.gpu.clone(),
                });
                // Before the signals: a manager that opens meanwhile makes its own.
                self.publishers()
                    .insert(instance.to_owned(), publisher.clone());
                let open: Vec<(u32, String)> = self
                    .gpu
                    .viewers()
                    .open
                    .iter()
                    .map(|v| (v.pid, v.user.clone()))
                    .collect();
                for (pid, user) in open {
                    publisher.signal_to(pid, &user);
                }
                Some(publisher)
            }
            Err(e) => {
                warn!(
                    instance,
                    "no live view: cannot create the shared frame: {e}"
                );
                None
            }
        }
    }

    /// Textures `instance`'s agent captures into from now on; `None`: it stopped.
    pub fn agent_screen(&self, instance: &str, screen: Option<SharedScreen>) {
        let mut agents = self.gpu.agents();
        match screen {
            Some(screen) => {
                agents.insert(instance.to_owned(), Arc::new(screen));
            }
            None => {
                agents.remove(instance);
            }
        }
    }

    /// `instance`'s agent finished a picture in `slot` of its textures.
    pub fn agent_presented(&self, instance: &str, slot: usize) {
        let Some(screen) = self.gpu.agent(instance) else {
            return;
        };
        if !self.gpu.viewers().shows(instance) {
            return;
        }
        let publisher = self.publishers().get(instance).cloned();
        if let Some(publisher) = publisher {
            // The agent does not say what changed: the manager copies it all.
            publisher.present_gpu(screen.generation, slot, None, None);
        }
    }

    /// How often `instance`'s agent should capture: as often as the manager shows
    /// it (zero: not at all).
    pub fn agent_pace_ms(&self, instance: &str) -> u64 {
        if self.gpu.agent(instance).is_none() {
            return 0;
        }
        let viewers = self.gpu.viewers();
        if viewers.shows(instance) {
            viewers.interval_ms(instance)
        } else {
            0
        }
    }

    /// Whether the manager can draw `instance` from its agent's textures: the
    /// agent has some, and the manager did not refuse them. Whether it shows the
    /// instance now makes no difference.
    pub fn agent_drawable(&self, instance: &str) -> bool {
        self.gpu.agent(instance).is_some()
    }

    /// Releases `instance`'s shared frame.
    pub fn remove(&self, instance: &str) {
        self.gpu.agents().remove(instance);
        self.publishers().remove(instance);
        self.gpu
            .screens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(instance);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewer(pid: u32, focused: Option<&str>, visible: &[&str]) -> Viewer {
        let view = View {
            preview_ms: 500,
            open_ms: 33,
            focused: focused.map(str::to_owned),
            visible: Some(visible.iter().map(|&n| n.to_owned()).collect()),
        };
        Viewer::new(pid, format!("S-1-5-21-{pid}"), None, view)
    }

    fn open(viewers: impl IntoIterator<Item = Viewer>) -> Viewers {
        Viewers {
            open: viewers.into_iter().collect(),
            before: None,
        }
    }

    #[test]
    fn the_frame_bus_stops_only_for_textures_the_manager_opened() {
        let mut v = viewer(1, None, &["a", "b"]);
        assert!(!v.draw("a", 1), "never handed over");
        v.offered.insert("a".into(), 1);
        v.offered.insert("b".into(), 2);
        assert!(!v.draws.contains("a"), "handed over is not drawn");
        assert!(!v.draw("a", 2), "not a's");
        assert!(v.draw("a", 1) && v.draw("b", 2));
        assert!(v.withdraw(|name| name != "a"));
        assert!(!v.draws.contains("a") && v.draws.contains("b"));
        assert!(!v.draw("a", 1), "a message that comes after the close");
        assert!(!v.withdraw(|name| name != "a"), "closed already");
    }

    #[test]
    fn the_frame_bus_goes_on_while_one_manager_reads_it() {
        let mut viewers = open([viewer(1, Some("a"), &["a"]), viewer(2, None, &["a"])]);
        viewers.open[0].draws.insert("a".into());
        assert!(!viewers.all_draw("a"), "the second reads the frame bus");
        viewers.open[1].draws.insert("a".into());
        assert!(viewers.all_draw("a"));
        // One that does not show it has no say.
        viewers.open.push(viewer(3, None, &["b"]));
        assert!(viewers.all_draw("a"));
        assert!(!viewers.all_draw("b") && !viewers.all_draw("c"));
        assert!(!Viewers::new().all_draw("a"), "nobody draws");
    }

    #[test]
    fn an_instance_is_as_frequent_as_the_manager_that_needs_it_most() {
        let viewers = open([viewer(1, Some("a"), &[]), viewer(2, Some("b"), &["a", "b"])]);
        assert_eq!(viewers.interval_ms("a"), 33, "open in the first");
        assert_eq!(viewers.interval_ms("b"), 33, "open in the second");
        assert_eq!(viewers.interval_ms("c"), HIDDEN_PICTURE_MS);
        assert!(viewers.focuses("a") && viewers.focuses("b"));
        assert!(viewers.shows("a") && !viewers.shows("c"));
        // Closed: only what the other shows is left.
        let viewers = open([viewer(1, Some("a"), &[])]);
        assert!(!viewers.shows("b"));
        assert!(!open([]).shows("a"), "every manager closed");
        assert!(Viewers::new().shows("a"), "none has opened yet");
    }

    #[test]
    fn an_agent_is_used_while_one_manager_can_draw_it() {
        let mut viewers = open([viewer(1, None, &["a"]), viewer(2, None, &["a"])]);
        viewers.open[0].refused.insert("a".into(), 7);
        assert!(viewers.takes_agent("a", 7), "the second can");
        viewers.open[1].refused.insert("a".into(), 7);
        assert!(!viewers.takes_agent("a", 7));
        assert!(
            viewers.takes_agent("a", 8),
            "new textures are offered again"
        );
        // One that does not show the instance does not keep the others from the
        // connection's textures; one that opens and shows it does.
        viewers.open.push(viewer(3, None, &["b"]));
        assert!(!viewers.takes_agent("a", 7));
        viewers.open.push(viewer(4, None, &["a"]));
        assert!(viewers.takes_agent("a", 7));
        assert!(open([]).takes_agent("a", 7));
    }

    #[test]
    fn a_manager_that_ends_no_longer_counts() {
        let frames = Frames::new(&[]);
        let me = std::process::id();
        frames.set_view(Some(me), "S-1-5-21-1", 5, 60, Some("a".into()), None);
        assert!(frames.is_open("a"));
        // One whose process cannot be watched goes with its connection.
        frames.gpu.viewers().open[0].process = None;
        frames.hung_up(Some(me + 1));
        assert!(frames.is_open("a"), "another's connection");
        frames.hung_up(Some(me));
        assert!(!frames.is_open("a"));
    }

    #[test]
    fn intervals_follow_what_is_shown() {
        let open = frame_interval_ms(FOCUSED_FPS);
        assert_eq!(interval_ms(true, false, 500, open), open);
        assert_eq!(interval_ms(true, true, 500, 33), 33, "the open view's cap");
        assert_eq!(interval_ms(false, true, 500, open), 500);
        assert_eq!(interval_ms(false, false, 500, open), HIDDEN_PICTURE_MS);
        // A slower preview rate than the hidden one is kept.
        assert_eq!(interval_ms(false, false, 10_000, open), 10_000);
    }
}
