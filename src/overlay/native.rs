//! Single owner for native windows. Present/hide/restore acknowledgements are
//! sent only after the platform call completes, including server round trips.

use crate::{
    desktop::InputSource,
    i18n::{I18nCatalog, MsgKey},
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use tiny_skia::Pixmap;
use tokio::sync::{broadcast, oneshot};

use super::{render::Renderer, *};

#[cfg(test)]
mod clock_tests;
#[cfg(test)]
mod tests;

mod animation;
use crate::telemetry::history::HistorySteps;
pub(super) use animation::Animation;
pub(super) use animation::Cues;
use animation::{Canvas, FRAME, FeedbackInbox, MotionTrail, VisualReplay};

const LAYOUT_SETTLE: Duration = Duration::from_millis(250);
const SPEECH_EXPANSION: Duration = Duration::from_millis(160);

pub(super) use super::{DrawUpdate, Surfaces};

mod platform;
pub(super) use platform::*;
mod chrome;
use super::panel::QuickPanel;
use crate::{
    config::{HudAnchor, HudStyle, SkinId},
    control::CommandOutcome,
    i18n::Locale,
    tray::TrayAvailability,
};
pub(super) use chrome::Chrome;

/// Byte ranges refer to the marked text and the draft, respectively.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ImeEdit {
    pub text: String,
    pub selected: Option<std::ops::Range<usize>>,
    pub replacement: Option<std::ops::Range<usize>>,
}

#[allow(dead_code)] // Each backend produces a subset of the portable input events.
pub(super) enum UiInput {
    Click(i32, i32, InputSource, Instant),
    RootClick {
        source: InputSource,
        local: (i32, i32),
        root: (i32, i32),
        time: u32,
        predates: bool,
    },
    // Global physical pointer coordinates, local panel coordinates.
    Press(i32, i32),
    // Global pixels like Press, without an attested input source.
    PillPress(i32, i32),
    Motion(i32, i32),
    Release(i32, i32),
    CancelDrag,
    Leave,
    PillClick(i32, i32),
    PanelClick(i32, i32),
    PanelHover(Option<(i32, i32)>),
    PanelDrag(i32, i32, bool),
    PanelScroll(i32),
    CardScroll(i32),
    TogglePanel,
    Text(String),
    Preedit(ImeEdit),
    CommitText(ImeEdit),
    CancelComposition,
    Backspace,
    Enter,
    Escape,
    FocusLost,
    Redraw,
}

#[derive(Clone)]
pub(super) struct Events(broadcast::Sender<Result<OverlayEvent, String>>);

impl Default for Events {
    fn default() -> Self {
        Self(broadcast::channel(64).0)
    }
}

impl Events {
    pub(super) fn send(&self, event: OverlayEvent) {
        let _ = self.0.send(Ok(event));
    }

    pub(super) fn stream(&self) -> BoxStream<'static, ResultOf<OverlayEvent>> {
        Box::pin(futures::stream::unfold(
            self.0.subscribe(),
            |mut rx| async move {
                let item = match rx.recv().await {
                    Ok(value) => value.map_err(OverlayError::Backend),
                    Err(broadcast::error::RecvError::Closed) => return None,
                    Err(error) => Err(OverlayError::Backend(error.to_string())),
                };
                Some((item, rx))
            },
        ))
    }
}

enum Command {
    Replay(HistorySteps),
    CancelReplay,
    ClearTrusted(u64),
    Present(Scene, Option<HudContext>),
    Reserved(PresentationTicket, Scene, HudContext),
    Finish(Scene, HudContext),
    Wake,
    SkinReady,
    TogglePanel,
    Locale(Locale),
    Skin(SkinId),
    Anchor(HudAnchor),
    Style(HudStyle),
    Tray(TrayAvailability),
    Panel(Box<QuickPanel>),
    Outcome(CommandOutcome),
    #[allow(dead_code)]
    ForceHide,
    #[allow(dead_code)]
    ForceRestore,
    Hide,
    Restore,
}

type Reply = Box<dyn FnOnce(ResultOf<()>) + Send>;
type Request = (Command, Reply);

#[derive(Clone, Default)]
struct Shared {
    actions: PanelEvents,
    wake_pending: Arc<std::sync::atomic::AtomicBool>,
    notice_hidden: Arc<std::sync::atomic::AtomicBool>,
    slot: PresentationSlot,
    trusted: Arc<Mutex<Option<TrustedPresentation>>>,
    minimum_generation: Arc<AtomicU64>,
    feedback: Arc<Mutex<FeedbackInbox>>,
    trail: Arc<Mutex<MotionTrail>>,
    reply_text: Arc<Mutex<Option<Arc<str>>>>,
    reply_gen: Arc<AtomicU64>,
    diagnostics: Arc<Mutex<Option<(f32, CaptureStrategy)>>>,
}

pub struct NativeOverlay {
    requests: Option<Arc<mpsc::Sender<Request>>>,
    shared: Shared,
    events: Events,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
    supports_confirmation: bool,
    worker: Option<thread::JoinHandle<()>>,
}

fn closed() -> OverlayError {
    OverlayError::Unavailable("overlay thread".into())
}

impl NativeOverlay {
    pub fn new() -> ResultOf<Self> {
        Self::with_top_offset(DEFAULT_TOP_OFFSET)
    }

    pub fn with_top_offset(top_offset: u32) -> ResultOf<Self> {
        Self::with_options(HudOptions {
            top_offset,
            scale: None,
            ..Default::default()
        })
    }

    pub fn with_options(options: HudOptions) -> ResultOf<Self> {
        Self::start(Windows::new, options)
    }

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    pub(super) fn with_wayland_options(options: HudOptions) -> ResultOf<Self> {
        Self::start(wayland::Windows::new, options)
    }

    fn trigger_waker(&self) {
        if let Some(waker) = &self.waker {
            waker();
        }
    }

    fn wake(&self) {
        if !self.shared.wake_pending.swap(true, Ordering::AcqRel) {
            self.notify(Command::Wake);
        }
    }

    fn notify(&self, command: Command) {
        if let Some(tx) = &self.requests {
            let _ = tx.send((command, Box::new(|_| {})));
            self.trigger_waker();
        }
    }

    fn start<S: Surfaces + 'static>(
        create: impl FnOnce() -> ResultOf<S> + Send + 'static,
        options: HudOptions,
    ) -> ResultOf<Self> {
        type Startup = (Option<Arc<dyn Fn() + Send + Sync>>, bool);
        let (ready, started) = mpsc::sync_channel::<ResultOf<Startup>>(1);
        let (tx, rx) = mpsc::channel::<Request>();
        let tx = Arc::new(tx);
        let weak = Arc::downgrade(&tx);
        let shared = Shared::default();
        let worker_state = shared.clone();
        let events = Events::default();
        let sink = events.clone();
        let worker = thread::Builder::new()
            .name("deskdive-overlay".into())
            .spawn(move || {
                let windows = match create() {
                    Ok(w) => w,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                if options.share_annotations && !matches!(windows.capture_excluded(), Ok(true)) {
                    let _ = ready.send(Err(OverlayError::Unavailable(
                        I18nCatalog::new(options.locale)
                            .text(MsgKey::ShareAnnotationsUnavailable)
                            .into(),
                    )));
                    return;
                }
                let waker = windows.waker();
                let supports_confirmation = windows.supports_confirmation();
                let wake_pending = worker_state.wake_pending.clone();
                let mut hud = Hud::with_options(windows, sink.clone(), options, worker_state);
                if let Err(e) = platform::install(&mut hud.windows, weak.clone(), waker.clone()) {
                    let _ = ready.send(Err(e));
                    return;
                }
                let wake_tx = weak.clone();
                let wake_os = waker.clone();
                hud.windows.set_wake(Arc::new(move || {
                    if !wake_pending.swap(true, Ordering::AcqRel)
                        && let Some(tx) = wake_tx.upgrade()
                    {
                        let _ = tx.send((Command::Wake, Box::new(|_| {})));
                        if let Some(w) = &wake_os {
                            w();
                        }
                    }
                }));
                hud.chrome
                    .start_loader(weak, hud.options.skin.clone(), waker.clone());
                if ready
                    .send(Ok((waker.clone(), supports_confirmation)))
                    .is_err()
                {
                    return;
                }
                let has_waker = waker.is_some();
                let mut waiting = Vec::<Reply>::new();
                loop {
                    let request = match rx.try_recv() {
                        Ok(req) => Ok(req),
                        Err(mpsc::TryRecvError::Disconnected) => {
                            Err(mpsc::RecvTimeoutError::Disconnected)
                        }
                        Err(mpsc::TryRecvError::Empty) => {
                            if has_waker {
                                if let Err(e) = hud.windows.wait(hud.wait_duration(Instant::now()))
                                {
                                    let _ = sink.0.send(Err(e.to_string()));
                                    break;
                                }
                                match rx.try_recv() {
                                    Ok(req) => Ok(req),
                                    Err(mpsc::TryRecvError::Empty) => {
                                        Err(mpsc::RecvTimeoutError::Timeout)
                                    }
                                    Err(mpsc::TryRecvError::Disconnected) => {
                                        Err(mpsc::RecvTimeoutError::Disconnected)
                                    }
                                }
                            } else {
                                match hud.wait_duration(Instant::now()) {
                                    Some(timeout) => rx.recv_timeout(timeout),
                                    None => {
                                        rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                                    }
                                }
                            }
                        }
                    };
                    if matches!(&request, Ok((Command::Wake, _))) {
                        hud.shared.wake_pending.store(false, Ordering::Release);
                    }
                    if matches!(request, Err(mpsc::RecvTimeoutError::Disconnected)) {
                        break;
                    }
                    // Resolve pending clicks against the scene the person saw,
                    // before swapping review IDs or hiding the surfaces.
                    if let Err(e) = hud.poll() {
                        let _ = sink.0.send(Err(e.to_string()));
                        break;
                    }
                    if let Ok((command, done)) = request {
                        // Standalone callers use present() as a readiness barrier.
                        // Keep polling Stop while replacement controls settle.
                        let standalone = matches!(&command, Command::Present(_, None));
                        let result = hud.request(command);
                        if standalone
                            && result.is_ok()
                            && hud.mapped
                            && !hud.layout_settled(Instant::now())
                        {
                            waiting.push(done);
                        } else {
                            done(result);
                        }
                    }
                    if !waiting.is_empty() && hud.layout_settled(Instant::now()) {
                        for done in waiting.drain(..) {
                            done(Ok(()));
                        }
                    }
                }
                hud.shared.notice_hidden.store(true, Ordering::Release);
                let _ = hud.windows.set_editing(false);
            })
            .map_err(|e| OverlayError::Unavailable(e.to_string()))?;
        let (waker, supports_confirmation) = started.recv().map_err(|_| closed())??;
        Ok(Self {
            requests: Some(tx),
            shared,
            events,
            waker,
            supports_confirmation,
            worker: Some(worker),
        })
    }

    fn request(&self, command: Command) -> BoxFuture<'_, ResultOf<()>> {
        Box::pin(async move {
            let (done, ack) = oneshot::channel();
            self.requests
                .as_ref()
                .ok_or_else(closed)?
                .send((
                    command,
                    Box::new(move |result| {
                        let _ = done.send(result);
                    }),
                ))
                .map_err(|_| closed())?;
            self.trigger_waker();
            ack.await.map_err(|_| closed())?
        })
    }
}

impl Drop for NativeOverlay {
    fn drop(&mut self) {
        self.requests.take();
        self.trigger_waker();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Overlay for NativeOverlay {
    fn set_locale(&self, v: Locale) {
        self.notify(Command::Locale(v))
    }
    fn set_skin(&self, v: SkinId) {
        self.notify(Command::Skin(v))
    }
    fn set_hud_anchor(&self, v: HudAnchor) {
        self.notify(Command::Anchor(v))
    }
    fn set_hud_style(&self, v: HudStyle) {
        self.notify(Command::Style(v))
    }
    fn set_tray_availability(&self, v: TrayAvailability) {
        self.notify(Command::Tray(v))
    }
    fn set_quick_panel(&self, v: QuickPanel) {
        self.notify(Command::Panel(Box::new(v)))
    }
    fn set_companion_outcome(&self, v: CommandOutcome) {
        self.notify(Command::Outcome(v))
    }
    fn panel_actions(&self) -> BoxStream<'static, PanelAction> {
        self.shared.actions.stream()
    }
    fn presentation_slot(&self) -> &PresentationSlot {
        &self.shared.slot
    }

    fn active_trusted(&self) -> Option<TrustedPresentation> {
        self.shared.trusted.lock().unwrap().clone()
    }

    fn clear_trusted(&self, presentation_id: u64) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::ClearTrusted(presentation_id))
    }

    fn supports_confirmation(&self) -> bool {
        self.supports_confirmation
    }

    fn is_visible_surface(&self) -> bool {
        !self.shared.notice_hidden.load(Ordering::Acquire)
    }

    fn toggle_quick_panel(&self) {
        self.notify(Command::TogglePanel);
    }

    fn present(&self, scene: Scene) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Present(scene, None))
    }

    fn present_reserved(
        &self,
        scene: Scene,
        context: HudContext,
        ticket: PresentationTicket,
    ) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Reserved(ticket, scene, context))
    }

    fn present_hud(&self, scene: Scene, context: HudContext) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Present(scene, Some(context)))
    }
    fn finish_hud(&self, scene: Scene, context: HudContext) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Finish(scene, context))
    }
    fn invalidate_feedback(&self, generation_id: u64) {
        // Do not wait for a busy inbox or the native presentation thread.
        self.shared
            .minimum_generation
            .fetch_max(generation_id.saturating_add(1), Ordering::Release);
        self.wake();
    }
    fn feedback(&self, cue: HudCue) {
        if cue.generation_id < self.shared.minimum_generation.load(Ordering::Acquire) {
            return;
        }
        if let HudCueKind::Pointer { at } = cue.kind {
            let Ok(mut trail) = self.shared.trail.try_lock() else {
                return;
            };
            trail.push(&cue, at);
            if !trail.has_samples() {
                return;
            }
        } else if matches!(&cue.kind, HudCueKind::Partial(text) if text.trim().is_empty()) {
            // A retraction has no later sample to repair a missed update. Keep
            // it ordered by the same generation and sequence as the transcript.
            self.shared.feedback.lock().unwrap().push(cue);
        } else if let Ok(mut inbox) = self.shared.feedback.try_lock() {
            inbox.push(cue);
        } else {
            return;
        }
        self.wake();
    }
    fn set_motion_trail(&self, enabled: bool) {
        self.shared.trail.lock().unwrap().enable(enabled);
        self.wake();
    }
    fn set_reply_text(&self, text: Option<Arc<str>>) {
        let clean = text.filter(|s| !s.trim().is_empty());
        let changed = {
            let mut slot = self.shared.reply_text.lock().unwrap();
            if *slot == clean {
                false
            } else {
                *slot = clean.clone();
                true
            }
        };
        if changed {
            let next_gen = self.shared.reply_gen.fetch_add(1, Ordering::Release) + 1;
            tracing::info!(
                reply_gen = next_gen,
                chars = clean.as_ref().map_or(0, |s| s.chars().count()),
                "HUD reply card text updated"
            );
            self.wake();
        }
    }
    fn start_visual_replay(&self, steps: HistorySteps) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Replay(steps))
    }
    fn cancel_visual_replay(&self) {
        if let Some(tx) = &self.requests {
            let _ = tx.send((Command::CancelReplay, Box::new(|_| {})));
            self.trigger_waker();
        }
    }
    fn hud_diagnostics(&self) -> Option<(f32, CaptureStrategy)> {
        *self.shared.diagnostics.lock().unwrap()
    }
    fn events(&self) -> BoxStream<'static, ResultOf<OverlayEvent>> {
        self.events.stream()
    }
    fn hide_for_capture(&self) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Hide)
    }
    fn restore_after_capture(&self) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Restore)
    }
}

struct PriorStop {
    local: Rect,
    screen: Rect,
    expires: Instant,
    presented_at: Option<u32>,
    replaced_at: Option<u32>,
    drained: bool,
}

struct Hud<S> {
    chrome: Chrome,
    windows: S,
    events: Events,
    renderer: Renderer,
    scene: Option<Scene>,
    workspace: Rect,
    dock_id: String,
    layout: Option<PillLayout>,
    hidden: usize,
    mapped: bool,
    pending_remap: bool,
    displayed: Option<layout::InteractiveLayout>,
    prior_stops: Vec<PriorStop>,
    confirm_armed_at: Option<Instant>,
    pill_presented_time: Option<u32>,
    pill_presented_instant: Option<Instant>,
    confirm_presented_time: Option<u32>,
    desired_editing: bool,
    focused_editing: bool,
    // Local draft only. The accepted command lives in context.
    command: String,
    marked: Option<ImeEdit>,
    shared: Shared,
    context: HudContext,
    animation: Animation,
    expanding_since: Option<Instant>,
    replay: Option<VisualReplay>,
    fading: bool,
    canvas: Option<Canvas>,
    passive: Option<Pixmap>,
    canvas_presentation: HudPresentation,
    replay_visible: bool,
    pill: Option<Pixmap>,
    next_frame: Instant,
    transient: bool,
    live: bool,
    retired: bool,
    deferred: bool,
    captures: Vec<bool>,
    countdown: Option<String>,
    expired_presentation: Option<u64>,
    last_panel_gen: Option<u64>,
    reply_text: Option<Arc<str>>,
    seen_reply_gen: u64,
    options: HudOptions,
}

impl<S: Surfaces> Hud<S> {
    #[cfg(test)]
    fn new(windows: S, events: Events) -> Self {
        Self::with_top_offset(windows, events, DEFAULT_TOP_OFFSET)
    }

    #[cfg(test)]
    fn with_top_offset(windows: S, events: Events, top_offset: u32) -> Self {
        Self::with_options(
            windows,
            events,
            HudOptions {
                top_offset,
                style: HudStyle::Pill,
                scale: None,
                ..Default::default()
            },
            Shared::default(),
        )
    }

    fn with_options(windows: S, events: Events, options: HudOptions, shared: Shared) -> Self {
        Self {
            chrome: Chrome::default(),
            windows,
            events,
            renderer: Renderer::new(),
            scene: None,
            workspace: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            dock_id: String::new(),
            layout: None,
            hidden: 0,
            mapped: false,
            pending_remap: false,
            displayed: None,
            prior_stops: Vec::new(),
            confirm_armed_at: None,
            pill_presented_time: None,
            pill_presented_instant: None,
            confirm_presented_time: None,
            desired_editing: false,
            focused_editing: false,
            command: String::new(),
            marked: None,
            countdown: None,
            expired_presentation: None,
            last_panel_gen: Some(0),
            reply_text: None,
            seen_reply_gen: 0,
            options,
            shared,
            context: HudContext::default(),
            animation: Animation::default(),
            expanding_since: None,
            replay: None,
            fading: false,
            canvas: None,
            passive: None,
            canvas_presentation: HudPresentation::None,
            replay_visible: false,
            pill: None,
            next_frame: Instant::now(),
            transient: false,
            live: false,
            retired: false,
            deferred: false,
            captures: vec![],
        }
    }

    fn present_context(&mut self, scene: Scene, context: Option<HudContext>) -> ResultOf<()> {
        let live = context.is_some();
        let context = context.unwrap_or_default();
        if context.notice == Some(MsgKey::StillExportSaving)
            && (self.hidden != 0
                || self.chrome.resolved_style(self.options.style) == HudStyle::TrayOnly)
        {
            return Err(OverlayError::Unavailable(
                I18nCatalog::new(self.options.locale)
                    .text(MsgKey::StillExportUnavailable)
                    .into(),
            ));
        }
        if matches!(context.presentation, HudPresentation::Trusted(_))
            && !self.windows.supports_confirmation()
        {
            return Err(OverlayError::Unavailable(
                I18nCatalog::new(self.options.locale)
                    .text(MsgKey::CheckUnavailable)
                    .into(),
            ));
        }
        let replaced = self.context.generation_id != context.generation_id || self.live != live;
        if replaced {
            self.pill_presented_instant = None;
            self.chrome.cancel_drag();
            if scene.pill == PillState::Editing
                && self
                    .scene
                    .as_ref()
                    .is_some_and(|old| old.pill == PillState::Editing)
            {
                self.finish_edit()?;
            }
        }
        let reset = !live || replaced;
        self.live = live;
        self.retired = false;
        self.accept_pending(context.generation_id);
        if reset || self.scene.as_ref().is_none_or(|old| old.pill != scene.pill) {
            self.animation = Animation::default();
            if matches!(scene.pill, PillState::Running | PillState::Listening) {
                self.chrome.motion.done = None;
            }
            let running = live && scene.pill == PillState::Running;
            self.shared
                .trail
                .lock()
                .unwrap()
                .reset(running.then_some(context.generation_id));
        }
        let exclusive = !matches!(context.presentation, HudPresentation::None);
        if exclusive {
            self.animation.partial.clear();
        }
        if exclusive
            || !matches!(
                scene.pill,
                PillState::Ready | PillState::Listening | PillState::Paused
            )
        {
            self.replay = None;
        }
        self.context = context;
        if let Err(error) = self.present(scene, true) {
            if exclusive {
                // Discard the retained frame before releasing the ticket. A
                // partial map or a failed layout acknowledgement may already
                // have exposed pixels, even though the request failed.
                self.scene = None;
                self.context = HudContext::default();
                self.layout = None;
                self.displayed = None;
                self.deferred = false;
                self.desired_editing = false;
                self.set_mapped(false)?;
            }
            return Err(error);
        }
        *self.shared.trusted.lock().unwrap() = match &self.context.presentation {
            HudPresentation::Trusted(card) => Some(card.clone()),
            _ => None,
        };
        Ok(())
    }

    fn request(&mut self, command: Command) -> ResultOf<()> {
        match command {
            Command::Wake => Ok(()),
            Command::SkinReady => {
                if self.chrome.loaded() {
                    self.redraw_chrome()?;
                }
                Ok(())
            }
            Command::TogglePanel => {
                if self.scene.is_none() {
                    self.present_ready()?;
                }
                let can_open = self
                    .scene
                    .as_ref()
                    .is_some_and(|s| Chrome::allows_panel(&s.pill, &self.context.presentation));
                if can_open {
                    self.chrome.toggle(&self.options.skin);
                    self.redraw_chrome()?;
                }
                Ok(())
            }
            Command::Locale(v) => {
                if self.options.locale == v {
                    return Ok(());
                }
                self.options.locale = v;
                self.relayout()
            }
            Command::Skin(v) => {
                self.options.skin = v.clone();
                self.chrome.select(v);
                self.redraw_chrome()
            }
            Command::Style(v) => {
                self.chrome.remember_style(self.options.style);
                self.options.style = v;
                self.relayout()
            }
            Command::Anchor(v) => {
                self.options.anchor = v;
                self.relayout()
            }
            Command::Tray(v) => {
                if self.chrome.tray == v {
                    return Ok(());
                }
                self.chrome.tray = v;
                self.relayout()
            }
            Command::Panel(v) => {
                let mute_changed = self.chrome.model.settings.muted != v.settings.muted;
                if self.chrome.model == *v {
                    return Ok(());
                }
                let rec_changed = self.chrome.model.recording != v.recording;
                let rec_active_changed =
                    self.chrome.model.recording.is_active() != v.recording.is_active();
                if mute_changed {
                    self.accept_pending(self.context.generation_id);
                    self.animation.partial.clear();
                }
                self.chrome.model = *v;
                self.chrome.invalidate();
                if rec_active_changed {
                    // present() already paints and acknowledges this layout in one frame.
                    return self.relayout();
                }
                if rec_changed && let Some(layout) = &mut self.layout {
                    layout.update_recording(&self.chrome.model.recording);
                }
                if self.chrome.open || mute_changed || rec_changed {
                    self.redraw_chrome()?;
                }
                Ok(())
            }
            Command::Outcome(v) => {
                self.chrome.motion.done = v.is_success().then(Instant::now);
                if self.chrome.compact {
                    self.redraw_chrome()?;
                }
                Ok(())
            }
            Command::Replay(steps) => {
                if !self.windows.supports_transient_canvas()
                    || self.context.presentation != HudPresentation::None
                    || self.scene.as_ref().is_some_and(|s| {
                        !matches!(
                            s.pill,
                            PillState::Ready | PillState::Listening | PillState::Paused
                        )
                    })
                {
                    return Err(OverlayError::Unavailable(
                        I18nCatalog::new(self.options.locale)
                            .text(if self.windows.supports_transient_canvas() {
                                MsgKey::PanelReplayBusy
                            } else {
                                MsgKey::ActivityReplayUnavailable
                            })
                            .into(),
                    ));
                }
                if self.scene.is_none() {
                    self.live = true;
                    self.present(
                        Scene {
                            revision: 0,
                            bounds: self.windows.workspace()?,
                            shapes: vec![],
                            pill: PillState::Ready,
                        },
                        true,
                    )?;
                }
                let replay = VisualReplay::new(
                    steps,
                    &self.renderer.displays,
                    self.workspace,
                    Instant::now(),
                )
                .ok_or_else(|| {
                    OverlayError::Unavailable(
                        I18nCatalog::new(self.options.locale)
                            .text(MsgKey::ActivityReplayUnavailable)
                            .into(),
                    )
                })?;
                self.replay = Some(replay);
                self.redraw_replay()
            }
            Command::CancelReplay => {
                if self.replay.take().is_some() {
                    self.redraw_replay()?;
                }
                Ok(())
            }
            Command::ClearTrusted(id) => {
                if let HudPresentation::Trusted(card) = &self.context.presentation
                    && card.presentation_id() == id
                {
                    let was_agent = matches!(card, TrustedPresentation::AgentPermission { .. });
                    self.context.presentation = HudPresentation::None;
                    *self.shared.trusted.lock().unwrap() = None;
                    self.shared.slot.dismiss(None);
                    if let Some(mut scene) = self.scene.clone() {
                        if matches!(scene.pill, PillState::Reviewing(_)) || was_agent {
                            scene.pill = PillState::Ready;
                        }
                        self.present(scene, true)?;
                    }
                }
                Ok(())
            }
            Command::Reserved(ticket, scene, context) => {
                let slot = self.shared.slot.clone();
                slot.commit(ticket, || self.present_context(scene, Some(context)))
            }
            Command::Present(scene, context) => {
                self.present_context(scene, context)?;
                self.shared.slot.dismiss(None);
                Ok(())
            }
            Command::Finish(scene, context) => {
                self.retired = false;
                self.replay = None;
                self.accept_pending(self.context.generation_id);
                self.animation.finish_turn();
                self.shared
                    .feedback
                    .lock()
                    .unwrap()
                    .drain(context.generation_id);
                self.context = context;
                self.present(scene, true)?;
                *self.shared.trusted.lock().unwrap() = None;
                self.shared.slot.dismiss(None);
                Ok(())
            }
            Command::Hide => {
                let strategy = if self.options.share_annotations {
                    CaptureStrategy::Hide
                } else {
                    self.windows.capture_strategy()?
                };
                self.record_strategy(strategy);
                let hide = strategy == CaptureStrategy::Hide;
                self.captures.push(hide);
                if hide {
                    self.hide()?;
                }
                Ok(())
            }
            Command::Restore => {
                if self
                    .captures
                    .pop()
                    .unwrap_or(self.deferred || self.pending_remap || self.hidden > 0)
                {
                    self.restore()?;
                }
                Ok(())
            }
            Command::ForceHide => {
                self.record_strategy(CaptureStrategy::Hide);
                self.hide()
            }
            Command::ForceRestore => self.restore(),
        }
    }

    fn redraw_replay(&mut self) -> ResultOf<()> {
        if self.hidden > 0 {
            self.deferred = true;
            return Ok(());
        }
        self.paint(Instant::now(), false, false)
    }

    fn record_strategy(&self, strategy: CaptureStrategy) {
        if let Some(layout) = &self.layout {
            *self.shared.diagnostics.lock().unwrap() = Some((layout.scale, strategy));
        }
    }

    fn set_mapped(&mut self, visible: bool) -> ResultOf<()> {
        if self.mapped != visible || self.pending_remap {
            // Either transition can leave just one surface visible.
            self.mapped = false;
            self.pending_remap = true;
            if !visible {
                self.pill_presented_instant = None;
                self.shared.notice_hidden.store(true, Ordering::Release);
                self.windows.review_scroll_hit(None);
            }
            self.windows.set_visible(visible)?;
            self.mapped = visible;
            self.pending_remap = false;
        }
        Ok(())
    }

    fn set_focus(&mut self, editing: bool) -> ResultOf<()> {
        if self.focused_editing != editing {
            if editing && self.marked.is_some() {
                self.windows
                    .editor_draft(&self.command, self.marked.as_ref());
            }
            self.windows.set_editing(editing)?;
            self.focused_editing = editing;
        }
        Ok(())
    }

    fn hide(&mut self) -> ResultOf<()> {
        if self.hidden == 0 && (self.mapped || self.pending_remap) {
            self.set_focus(false)?;
            self.set_mapped(false)?;
            self.deferred |= self.chrome.drag_position().is_some();
            self.chrome.cancel_drag();
        }
        self.hidden += 1;
        Ok(())
    }

    fn layout_settled(&self, now: Instant) -> bool {
        self.confirm_ready(now) && self.prior_stops.iter().all(|p| now >= p.expires)
    }

    fn confirm_ready(&self, now: Instant) -> bool {
        self.confirm_armed_at.is_none_or(|until| now >= until)
    }

    /// Commit only what the user can see. Hidden or failed frames cannot
    /// move the input barrier or grant keyboard focus.
    fn acknowledge_layout(&mut self) -> ResultOf<()> {
        if self.hidden != 0 || !self.mapped || self.pending_remap || self.deferred {
            return Ok(());
        }
        let next = self
            .layout
            .as_ref()
            .unwrap()
            .interactive(&self.scene.as_ref().unwrap().pill);
        // A new generation, monitor or mapping can reuse identical rectangles.
        if self.displayed != Some(next) || self.pill_presented_instant.is_none() {
            let old_presented_at = self.pill_presented_time;
            self.pill_presented_time = self.windows.presentation_time()?;
            let now = Instant::now();
            self.pill_presented_instant = Some(now);
            let until = now + LAYOUT_SETTLE;
            if let Some((local, screen)) = self.displayed.and_then(|old| old.stop) {
                if self.prior_stops.len() == 8 {
                    self.prior_stops.remove(0);
                }
                self.prior_stops.push(PriorStop {
                    local,
                    screen,
                    // A growing Pill changes local coordinates only. Fresh
                    // presses on its body must not hit an old local Stop.
                    expires: if next.stop.is_some_and(|(_, target)| target == screen) {
                        now
                    } else {
                        until
                    },
                    presented_at: old_presented_at,
                    replaced_at: self.pill_presented_time,
                    drained: false,
                });
            }
            if next.confirm.is_none() && next.permission_id.is_none() {
                self.confirm_armed_at = None;
                self.confirm_presented_time = None;
            } else if self.displayed.is_none_or(|old| {
                old.confirm != next.confirm
                    || old.review != next.review
                    || next.permission_id.is_some()
            }) {
                self.confirm_armed_at = Some(until);
                self.confirm_presented_time = self.pill_presented_time;
            }
            self.displayed = Some(next);
        }
        self.set_focus(self.desired_editing)?;
        self.shared.notice_hidden.store(
            self.chrome.resolved_style(self.options.style) == HudStyle::TrayOnly,
            Ordering::Release,
        );
        let hit = if self.retired {
            None
        } else {
            platform::card_scroll_hit(
                &self.context.presentation,
                &self.scene.as_ref().unwrap().pill,
                self.layout.as_ref().unwrap(),
            )
        };
        if let Some(hit) = hit
            && matches!(
                self.context.presentation,
                HudPresentation::Trusted(TrustedPresentation::AgentPermission { .. })
            )
        {
            self.windows.permission_scroll_hit(hit);
        } else {
            self.windows.review_scroll_hit(hit);
        }
        Ok(())
    }

    fn restore(&mut self) -> ResultOf<()> {
        self.hidden = self.hidden.saturating_sub(1);
        if self.hidden != 0 || self.scene.is_none() {
            return Ok(());
        }
        // Expire transient marks against the current clock while still
        // unmapped. Canvas::update repairs only the affected regions.
        let now = Instant::now();
        let full = self.deferred || !self.mapped || self.pending_remap;
        let retired = self.retire_cues();
        let reply_changed = self.sync_reply();
        let changed = (self.live && !self.retired && self.accept_pending(self.context.generation_id))
            || reply_changed;
        self.pending_remap |= !self.mapped;
        let due = self.chrome.motion.next.is_some_and(|at| now >= at);
        if full
            || changed
            || self.animation.active()
            || self.replay.is_some()
            || self.fading
            || retired
            || due
        {
            self.deferred = true;
            self.paint(now, full || changed || retired || due, full)?;
        }
        self.deferred = false;
        self.set_mapped(true)?;
        self.acknowledge_layout()
    }

    fn sync_reply(&mut self) -> bool {
        let current_gen = self.shared.reply_gen.load(Ordering::Acquire);
        if current_gen == self.seen_reply_gen {
            return false;
        }
        let next = self.shared.reply_text.lock().unwrap().clone();
        self.seen_reply_gen = self.shared.reply_gen.load(Ordering::Acquire);
        if self.reply_text != next {
            self.reply_text = next;
            return true;
        }
        false
    }

    fn accept_pending(&mut self, generation: u64) -> bool {
        let pending = self.shared.feedback.lock().unwrap().drain(generation);
        let Some(scene) = &self.scene else {
            return false;
        };
        let mut repaint = false;
        for mut cue in pending {
            repaint |= match &mut cue.kind {
                HudCueKind::Partial(text) => {
                    if scene.pill != PillState::Listening
                        || self.chrome.model.settings.muted
                        || self.context.presentation != HudPresentation::None
                    {
                        continue;
                    }
                    if text.contains(char::is_control) || text.trim() != text {
                        *text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    }
                    if *text == self.animation.partial {
                        continue;
                    }
                    if self.animation.partial.is_empty() && !self.chrome.compact {
                        let now = Instant::now();
                        self.expanding_since = Some(now);
                        self.next_frame = now + FRAME;
                    }
                    true
                }
                HudCueKind::Phase(_) | HudCueKind::ActionFinished => true,
                _ => false,
            };
            self.animation.accept(
                &scene.pill,
                cue,
                self.windows.supports_partial_canvas_updates(),
            );
        }
        repaint
    }

    fn layout(&mut self, scene: &Scene) -> ResultOf<PillLayout> {
        let mut displays = self.windows.displays()?;
        for m in &mut displays {
            m.scale_factor = match self.options.scale {
                Some(s) if s.is_finite() => s as f64,
                _ => self.windows.ui_scale(m)? as f64,
            };
        }
        displays
            .sort_by(|a, b| (a.bounds.x, a.bounds.y, &a.id).cmp(&(b.bounds.x, b.bounds.y, &b.id)));
        if displays != self.renderer.displays {
            self.pill_presented_instant = None;
            self.chrome.cancel_drag();
            self.replay = None;
            self.canvas = None;
        }
        let chosen = self
            .options
            .monitor_id
            .as_deref()
            .and_then(|id| displays.iter().find(|d| d.id == id))
            .or_else(|| displays.iter().find(|d| d.primary))
            .or_else(|| displays.first())
            .cloned()
            .unwrap_or(crate::desktop::MonitorInfo {
                id: String::new(),
                bounds: self.workspace,
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            });
        self.dock_id = chosen.id.clone();
        let dock = chosen
            .work_area
            .and_then(|work| layout::intersection(chosen.bounds, work))
            .unwrap_or(chosen.bounds);
        let mut options = self.options.clone();
        options.scale = Some(chosen.scale_factor as f32);
        self.renderer.displays = displays;
        let notice = match scene.pill {
            PillState::Paused => self
                .context
                .pause_cause
                .map(crate::control::PauseCause::message_key),
            PillState::Running => self.context.notice,
            _ => None,
        };
        let mut layout = |notice| {
            PillLayout::layout(
                scene,
                dock,
                options.clone(),
                &self.context.presentation,
                &mut self.renderer.fonts,
                self.windows.supports_confirmation(),
                notice,
            )
        };
        let face = layout(notice);
        // A long explanation must not cost the operator the Resume target.
        if scene.pill == PillState::Paused && notice.is_some() && face.resume.is_none() {
            return Ok(layout(None));
        }
        Ok(face)
    }

    fn present(&mut self, scene: Scene, authoritative: bool) -> ResultOf<()> {
        let workspace = self.windows.workspace()?;
        let mut layout = self.layout(&scene)?;
        self.windows.review_scroll_hit(None);
        self.chrome.invalidate();
        let mut options = self.options.clone();
        if layout.notice.is_some()
            || (scene.pill == PillState::Paused && self.context.pause_cause.is_some())
        {
            options.style = HudStyle::Pill;
        }
        self.chrome.configure(
            &scene.pill,
            &self.context.presentation,
            self.live,
            &options,
            &mut layout,
        );
        if self.canvas_presentation == self.context.presentation
            && let Some(previous) = self.layout.as_ref().and_then(|l| l.card.as_ref())
            && let Some(card) = &mut layout.card
        {
            card.scroll = previous.scroll.min(card.overflow);
        }
        let transient = self.windows.supports_transient_canvas();

        let share = self.options.share_annotations
            && !scene.shapes.is_empty()
            && !matches!(scene.pill, PillState::Reviewing(_) | PillState::Terminated)
            && self.context.presentation == HudPresentation::None
            && !self.windows.clean_recording();
        let full = self.canvas.is_none()
            || self.passive.is_some() != share
            || workspace != self.workspace
            || self.canvas_presentation != self.context.presentation
            || self
                .layout
                .as_ref()
                .is_none_or(|old| old.scale != layout.scale || old.locale != layout.locale)
            || transient != self.transient
            || self.scene.as_ref().is_none_or(|old| {
                (!scene.shapes.is_empty() && old.bounds != scene.bounds)
                    || matches!(old.pill, PillState::Reviewing(_))
                        != matches!(scene.pill, PillState::Reviewing(_))
                    || old.shapes != scene.shapes
            });
        if full {
            self.replay_visible = false;
            let pixels = self.renderer.annotations(
                &scene,
                workspace,
                &self.context.presentation,
                layout.scale,
            )?;
            // Split only the model's static marks, before any trusted or transient paint.
            let (base, passive) = if share {
                (render::raster(workspace)?, Some(pixels))
            } else {
                (pixels, None)
            };
            self.passive = passive;
            self.canvas = Some(Canvas::new(base));
            self.canvas_presentation = self.context.presentation.clone();
        }
        if authoritative {
            self.desired_editing = scene.pill == PillState::Editing;
            if !self.desired_editing {
                self.command.clear();
                self.marked = None;
                self.windows.editor_draft("", None);
            }
        }
        let now = Instant::now();
        self.countdown = scene.pill.countdown(now);
        self.transient = transient;
        self.workspace = workspace;
        self.layout = Some(layout);
        self.scene = Some(scene);
        self.sync_reply();
        self.next_frame = now + FRAME;
        let upload_canvas = full || self.deferred || self.windows.take_canvas_reset();
        // The retained pixels may already differ from the server's copy.
        // Clear this flag only once the entire presentation has succeeded.
        self.deferred = true;
        if self.hidden == 0 {
            self.pending_remap |= !self.mapped;
            self.paint(now, true, upload_canvas)?;
            self.deferred = false;
            self.set_mapped(true)?;
            self.acknowledge_layout()?;
        }
        Ok(())
    }

    fn retire_cues(&mut self) -> bool {
        let minimum = self.shared.minimum_generation.load(Ordering::Acquire);
        if !self.live || self.retired || self.context.generation_id >= minimum {
            return false;
        }
        self.retired = true;
        self.windows.review_scroll_hit(None);
        self.chrome.cancel_drag();
        if self.desired_editing {
            self.desired_editing = false;
            self.command.clear();
            self.marked = None;
            self.windows.editor_draft("", None);
        }
        self.shared.feedback.lock().unwrap().drain(minimum);
        self.shared.trail.lock().unwrap().reset(None);
        self.animation = Animation::default();
        self.context.command = None;
        self.context.presentation = HudPresentation::None;
        true
    }

    fn paint(&mut self, now: Instant, repaint: bool, full: bool) -> ResultOf<()> {
        let retired = self.retire_cues();
        let expired = self.animation.expire_phase(now);
        if expired && self.chrome.compact {
            self.chrome.motion.request_frame(now);
        }
        let repaint = retired || (expired && !self.chrome.compact) || repaint;
        let scene = self.scene.as_ref().unwrap();
        let state = &scene.pill;
        let layout = self.layout.as_ref().unwrap();
        // A generation can retire between presentations, including while hidden.
        // Remove the pinned pixels from the retained base before uploading again.
        let clear_preview = self.retired && self.canvas_presentation != HudPresentation::None;
        if clear_preview {
            self.canvas = Some(Canvas::new(self.renderer.annotations(
                scene,
                self.workspace,
                &HudPresentation::None,
                layout.scale,
            )?));
            self.canvas_presentation = HudPresentation::None;
        }
        let full = full || clear_preview || (self.retired && self.passive.is_some());
        let partial = self.windows.supports_partial_canvas_updates();
        let mut cues = self.animation.cues(now, partial);
        if !self.live
            || !self.transient
            || matches!(state, PillState::Reviewing(_))
            || self.context.presentation != HudPresentation::None
        {
            cues = Cues::default();
        } else if !self.retired {
            self.shared.trail.lock().unwrap().paint(now, &mut cues);
        }
        // The local canvas is updated after splitting off passive annotations.
        if !self.retired
            && *state == PillState::Running
            && self.context.presentation == HudPresentation::None
            && let Some(point) = self.context.pointing_cue
        {
            cues.pointing = Some(
                point
                    .to_pixel(scene.bounds)
                    .map_err(|e| OverlayError::Backend(e.to_string()))?,
            );
        }
        self.fading = !cues.trail.is_empty();
        if let Some(replay) = &self.replay
            && (!self.transient || !replay.paint(now, &mut cues))
        {
            self.replay = None;
        }
        let transition = self.replay_visible != self.replay.is_some();
        if transition {
            self.replay_visible = self.replay.is_some();
            let base = if self.replay_visible || self.passive.is_some() {
                Pixmap::new(self.workspace.width, self.workspace.height).unwrap()
            } else {
                self.renderer.annotations(
                    scene,
                    self.workspace,
                    &self.canvas_presentation,
                    layout.scale,
                )?
            };
            self.canvas = Some(Canvas::new(base));
        }
        let full = full || transition;
        let passive = self
            .passive
            .as_ref()
            .filter(|_| !self.replay_visible && !self.retired);
        let cause = self
            .context
            .pause_cause
            .filter(|_| *state == PillState::Paused && !self.retired);
        let repaint = self.chrome.panel_status(cause, passive.is_some()) || repaint;
        let compact = self.chrome.compact;
        if compact && repaint {
            self.pill = Some(self.chrome.draw(
                self.layout.as_mut().unwrap(),
                &self.options,
                state,
                &self.animation,
                now,
                &mut self.renderer.fonts,
            )?);
        }
        let layout = self.layout.as_mut().unwrap();
        let moving = self.chrome.drag_position().is_some();
        if self.animation.partial.is_empty() || compact || moving {
            self.expanding_since = None;
        }
        if repaint && !compact {
            layout.muted = self.chrome.model.settings.muted;
            let reflow = *state == PillState::Listening && layout.card.is_none() && !moving;
            if reflow {
                // Measure from the quiet face at the destination dock. Speech can
                // grow left of Stop only where the new work area has room.
                layout.speech_width(0.);
            }
            self.chrome.place_pill(layout, &self.options);
            if reflow {
                let fraction = if self.animation.partial.is_empty() {
                    0.
                } else if let Some(start) = self.expanding_since {
                    let t = now.saturating_duration_since(start).as_secs_f32()
                        / SPEECH_EXPANSION.as_secs_f32();
                    1. - (1. - t.min(1.)).powi(2)
                } else {
                    1.
                };
                if !layout.speech_width(fraction) {
                    self.expanding_since = None;
                }
            }
            self.chrome.ensure_panel_view(
                layout,
                &self.options,
                state,
                &mut self.renderer.fonts,
            )?;
            let mut draft;
            let text = match state {
                PillState::Editing => {
                    self.windows
                        .editor_draft(&self.command, self.marked.as_ref());
                    if let Some(edit) = &self.marked {
                        draft = self.command.clone();
                        let end = draft.len();
                        draft.replace_range(
                            edit.replacement.clone().unwrap_or(end..end),
                            &edit.text,
                        );
                        &draft
                    } else {
                        self.command.as_str()
                    }
                }
                PillState::Listening => &self.animation.partial,
                _ => "",
            };
            self.pill = Some(
                self.renderer
                    .pill(state, layout, text, self.animation.phase())?,
            );
        }
        let show_reply = self.live
            && !matches!(state, PillState::Reviewing(_) | PillState::Terminated)
            && self.context.presentation == HudPresentation::None
            && !self.chrome.open
            && self.chrome.view.is_none()
            && self.replay.is_none()
            && self.chrome.resolved_style(self.options.style) != HudStyle::TrayOnly;
        cues.reply = if show_reply {
            self.reply_text.clone()
        } else {
            None
        };
        let canvas = self.canvas.as_mut().unwrap();
        let damage = canvas.update(
            &mut self.renderer,
            cues,
            self.workspace,
            layout,
            &self.chrome,
        );
        let pill = self.pill.as_ref().unwrap();
        let panel_dirty = self.last_panel_gen != Some(self.chrome.panel_gen);
        if full || repaint || panel_dirty || !damage.is_empty() {
            let face = if matches!(state, PillState::Reviewing(_))
                || matches!(self.context.presentation, HudPresentation::Trusted(_))
            {
                FaceKind::Trusted
            } else if self.chrome.compact {
                FaceKind::Companion
            } else {
                FaceKind::Pill
            };
            let pill_input = self
                .chrome
                .input(layout)
                .filter(|_| *state != PillState::Terminated)
                .map(|rect| InputShape {
                    rect,
                    radius_px: if compact { 0 } else { layout.radius() },
                });
            let panel_input = self.chrome.view.as_ref().map(|p| InputShape {
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: p.pixels.width(),
                    height: p.pixels.height(),
                },
                radius_px: p.radius_px,
            });
            if let Err(error) = self.windows.draw_with_annotations(
                DrawUpdate {
                    canvas: (full || !damage.is_empty()).then_some(&canvas.pixels),
                    damage: (!full).then_some(&damage),
                    workspace: self.workspace,
                    pill_bounds: layout.bounds,
                    pill,
                    panel: self.chrome.view.as_ref().map(|p| (&p.pixels, p.bounds)),
                    panel_dirty,
                    pill_dirty: repaint,
                    pill_damage: None,
                    dock_id: &self.dock_id,
                    face,
                    pill_input,
                    panel_input,
                },
                passive,
            ) {
                // A deferred repaint must not retry a refused passive layer.
                if passive.is_some()
                    && let Some(marks) = self.passive.take()
                {
                    self.canvas = Some(Canvas::new(marks));
                }
                return Err(error);
            }
            self.last_panel_gen = Some(self.chrome.panel_gen);
        }
        Ok(())
    }

    fn compose(&mut self, mut edit: ImeEdit, commit: bool) -> bool {
        if edit.replacement.is_none() {
            edit.replacement = self
                .marked
                .as_ref()
                .and_then(|previous| previous.replacement.clone());
        }
        if edit.text.chars().any(char::is_control)
            || edit
                .replacement
                .as_ref()
                .is_some_and(|r| self.command.get(r.clone()).is_none())
            || edit
                .selected
                .as_ref()
                .is_some_and(|r| edit.text.get(r.clone()).is_none())
        {
            return false;
        }
        if commit {
            let end = self.command.len();
            self.command
                .replace_range(edit.replacement.unwrap_or(end..end), &edit.text);
            self.marked = None;
        } else {
            self.marked = (!edit.text.is_empty()).then_some(edit);
        }
        true
    }

    fn finish_edit(&mut self) -> ResultOf<String> {
        self.marked = None;
        self.windows.editor_draft("", None);
        self.desired_editing = false;
        self.set_focus(false)?;
        Ok(std::mem::take(&mut self.command))
    }

    fn emit(&mut self, event: OverlayEvent) -> ResultOf<()> {
        if matches!(
            event,
            OverlayEvent::StopClicked | OverlayEvent::BeginEdit | OverlayEvent::ResumeClicked
        ) {
            self.chrome.cancel_drag();
            self.chrome.close();
        }
        match event {
            OverlayEvent::StopClicked => {
                if self.replay.take().is_some() {
                    self.deferred = true;
                }
                // A disappearing focus target must never swallow Stop.
                let result = self.finish_edit();
                self.events.send(event);
                return result.map(drop);
            }
            OverlayEvent::BeginEdit if self.desired_editing => return Ok(()),
            _ => {}
        }
        self.events.send(event);
        Ok(())
    }

    fn click(
        &mut self,
        state: &PillState,
        local: (i32, i32),
        root: Option<(i32, i32)>,
        server: Option<(u32, bool)>,
        (source, captured_at, press): (InputSource, Instant, Option<(i32, i32)>),
        active: bool,
    ) -> ResultOf<()> {
        let Some(layout) = &self.layout else {
            return Ok(());
        };
        let now = Instant::now();
        let time = server.map(|(time, _)| time);
        let queued_before_marker = server.is_some_and(|(_, before)| before);
        let delta_ms = time
            .zip(self.pill_presented_time)
            .map(|(e, p)| e.wrapping_sub(p) as i32);
        let predates = queued_before_marker
            || delta_ms.is_some_and(|d| d < 0)
            || (time.is_none() && self.pill_presented_instant.is_some_and(|p| captured_at < p));
        let confirm_settled = self.confirm_ready(captured_at)
            && time
                .zip(self.confirm_presented_time)
                .is_none_or(|(event, presented)| {
                    (event.wrapping_sub(presented) as i32) >= LAYOUT_SETTLE.as_millis() as i32
                });
        let hits_stop = |(button, screen): (Rect, Rect)| match root {
            Some((x, y)) => screen.contains(x, y) && button.contains(local.0, local.1),
            None => button.contains(local.0, local.1),
        };
        let old_stop = self.prior_stops.iter().any(|prior| {
            let eligible = match time.zip(prior.replaced_at) {
                Some((e, r)) => {
                    let d = e.wrapping_sub(r) as i32;
                    let before_replace = d < 0
                        || (queued_before_marker
                            && prior.replaced_at == self.pill_presented_time
                            && d == 0);
                    let after_present = prior
                        .presented_at
                        .is_none_or(|p| (e.wrapping_sub(p) as i32) >= 0);
                    before_replace && after_present
                }
                None => captured_at < prior.expires,
            };
            eligible && hits_stop((prior.local, prior.screen))
        });
        let current = self.displayed == Some(layout.interactive(state));
        let displayed_stop =
            !current && !predates && self.displayed.and_then(|d| d.stop).is_some_and(hits_stop);
        // A queued X11 event carries both origins. Never authorize a
        // confirmation if its local coordinates belong to a different frame.
        let point = root.map_or(local, |root| layout.local_point(root));
        let event = layout.hit_test(state, point.0, point.1, now, source);
        let stationary_stop_screen = root.is_some_and(|(x, y)| {
            self.prior_stops.iter().any(|prior| {
                prior.replaced_at == self.pill_presented_time
                    && prior.screen.contains(x, y)
                    && prior
                        .presented_at
                        .zip(time)
                        .is_none_or(|(p, e)| (e.wrapping_sub(p) as i32) >= 0)
            })
        });
        let current_stop = current
            && point == local
            && event == Some(OverlayEvent::StopClicked)
            && (!predates || stationary_stop_screen);
        if old_stop || displayed_stop || current_stop {
            return self.emit(OverlayEvent::StopClicked);
        }
        if !active || predates || point != local || !current {
            return Ok(());
        }
        if matches!(
            event,
            Some(OverlayEvent::ConfirmClicked(_) | OverlayEvent::AgentPermissionDecided { .. })
        ) && !confirm_settled
        {
            return Ok(());
        }
        if let Some(event) = event {
            self.emit(event)?;
        } else if source == InputSource::Physical
            && Chrome::allows_panel(state, &self.context.presentation)
        {
            self.chrome
                .body_press(layout, point, press, &self.options.skin);
        }
        Ok(())
    }

    fn poll(&mut self) -> ResultOf<()> {
        let inputs = self.windows.poll()?;
        let retired = self.retire_cues();
        if self.scene.is_none()
            && self.shared.reply_gen.load(Ordering::Acquire) != self.seen_reply_gen
        {
            self.present_ready()?;
        }
        let Some(scene) = &self.scene else {
            return Ok(());
        };
        let state = scene.pill.clone();
        let now = Instant::now();
        let countdown = state.countdown(now);
        let mut repaint = retired || self.countdown != countdown;
        if let PillState::Reviewing(prompt) = &state
            && now >= prompt.deadline
            && self.expired_presentation != Some(prompt.presentation_id)
        {
            self.expired_presentation = Some(prompt.presentation_id);
            self.windows.review_scroll_hit(None);
            self.emit(OverlayEvent::CancelClicked(prompt.review_id))?;
        }
        // Input coordinates are local to the bitmap visible at collection.
        // Commit any DPI/dock change once, after resolving this whole batch.
        let mut redraw = false;
        // Focus loss or display replacement invalidates the remaining hits.
        // Still resolve queued Stop presses against the frame that showed them.
        let mut active = self.mapped
            && !self.deferred
            && !self.retired
            && self.hidden == 0
            && self.pill_presented_instant.is_some()
            && self.displayed == Some(self.layout.as_ref().unwrap().interactive(&state));
        let panel_gen = self.chrome.panel_gen;
        let drag_position = self.chrome.drag_position();
        let hovered = self.chrome.motion.hovered;
        let mut committed_candidate = false;
        let mut inputs = inputs.into_iter().peekable();
        while let Some(input) = inputs.next() {
            // One native down carries both the click's provenance and the
            // drag origin. AppKit/X11 send Press first, Win32 sends it last.
            let (input, press) = match (input, inputs.peek()) {
                (UiInput::PillPress(x, y), _) => {
                    let local = self.layout.as_ref().unwrap().local_point((x, y));
                    (UiInput::PillClick(local.0, local.1), Some((x, y)))
                }
                (UiInput::Press(x, y), Some(UiInput::Click(..) | UiInput::RootClick { .. })) => {
                    (inputs.next().unwrap(), Some((x, y)))
                }
                (
                    click @ (UiInput::Click(..) | UiInput::RootClick { .. }),
                    Some(&UiInput::Press(x, y)),
                ) => {
                    inputs.next();
                    (click, Some((x, y)))
                }
                (input, _) => (input, None),
            };
            match input {
                UiInput::Redraw => {
                    // A scale change invalidates pointer coordinates, not the
                    // focused editor's pending text or composition.
                    active &= self.desired_editing && self.focused_editing;
                    self.chrome.cancel_drag();
                    redraw = true;
                }
                UiInput::Click(x, y, source, captured_at) => {
                    self.click(
                        &state,
                        (x, y),
                        None,
                        None,
                        (source, captured_at, press),
                        active,
                    )?;
                }
                UiInput::RootClick {
                    source,
                    local,
                    root,
                    time,
                    predates,
                } => {
                    self.click(
                        &state,
                        local,
                        Some(root),
                        Some((time, predates)),
                        (source, now, press),
                        active,
                    )?;
                }
                _ if self.hidden != 0 => {}
                UiInput::Press(x, y)
                    if Chrome::allows_panel(&state, &self.context.presentation) =>
                {
                    let local = self.layout.as_ref().unwrap().local_point((x, y));
                    self.click(
                        &state,
                        local,
                        Some((x, y)),
                        None,
                        (InputSource::Physical, now, Some((x, y))),
                        active,
                    )?;
                }
                UiInput::PillClick(x, y)
                    if !self.chrome.compact
                        && Chrome::allows_panel(&state, &self.context.presentation) =>
                {
                    // Layer-shell can operate ordinary controls but cannot attest a decision.
                    let layout = self.layout.as_ref().unwrap();
                    if layout.contains(x, y) {
                        match layout.hit_test(&state, x, y, now, InputSource::Synthetic) {
                            Some(OverlayEvent::StopClicked) => {
                                self.emit(OverlayEvent::StopClicked)?
                            }
                            Some(OverlayEvent::ResumeClicked) if active => {
                                self.emit(OverlayEvent::ResumeClicked)?
                            }
                            None if active => {
                                self.chrome
                                    .body_press(layout, (x, y), press, &self.options.skin)
                            }
                            _ => continue,
                        }
                        repaint = true;
                    }
                }
                UiInput::FocusLost => {
                    active = false;
                    self.pill_presented_instant = None;
                    self.chrome.cancel_drag();
                    self.chrome.close();
                    if self.desired_editing {
                        self.finish_edit()?;
                        self.emit(OverlayEvent::CancelEdit)?;
                        repaint = true;
                    }
                }
                UiInput::CancelDrag => self.chrome.cancel_drag(),
                _ if !active => {}
                UiInput::PanelClick(x, y) if self.last_panel_gen == Some(panel_gen) => {
                    if let Some(action) = self.chrome.panel_click(x, y) {
                        self.shared.actions.send(action);
                    }
                }
                UiInput::PanelScroll(rows) => repaint |= self.chrome.panel_scroll(rows),
                UiInput::PanelHover(point) => repaint |= self.chrome.panel_hover(point),
                UiInput::PanelDrag(x, y, end) => repaint |= self.chrome.panel_drag(x, y, end),
                UiInput::CardScroll(rows) if rows != 0 => {
                    let layout = self.layout.as_mut().unwrap();
                    if platform::card_scroll_hit(&self.context.presentation, &state, layout)
                        .is_some()
                        && let Some(card) = &mut layout.card
                    {
                        repaint |= card.scroll_by(rows, layout.scale);
                    }
                }
                UiInput::Leave if self.chrome.compact => {
                    let layout = self.layout.as_ref().unwrap();
                    repaint |= self.chrome.hover(layout, None);
                }
                UiInput::TogglePanel
                    if Chrome::allows_panel(&state, &self.context.presentation) =>
                {
                    self.chrome.toggle(&self.options.skin);
                    repaint = true;
                }
                UiInput::Motion(x, y) | UiInput::Release(x, y)
                    if Chrome::allows_panel(&state, &self.context.presentation) =>
                {
                    self.chrome
                        .hover(self.layout.as_ref().unwrap(), Some((x, y)));
                    if let Some(anchor) = self.chrome.pointer(&input, &mut self.options) {
                        self.shared.actions.send(PanelAction::SetHudAnchor(anchor));
                        repaint = true;
                    }
                }
                UiInput::Escape if self.chrome.open || self.chrome.dragging() => {
                    self.chrome.cancel_drag();
                    self.chrome.close();
                    repaint = true;
                }
                _ if self.desired_editing && !self.focused_editing => {}
                UiInput::Preedit(edit) if self.desired_editing => {
                    repaint |= self.compose(edit, false)
                }
                UiInput::CommitText(edit) if self.desired_editing => {
                    committed_candidate = true;
                    repaint |= self.compose(edit, true);
                }
                UiInput::CancelComposition | UiInput::Escape if self.marked.is_some() => {
                    self.marked = None;
                    repaint = true;
                }
                UiInput::Enter if committed_candidate || self.marked.is_some() => {}
                UiInput::Text(_) | UiInput::Backspace if self.marked.is_some() => {}
                UiInput::Text(s) if self.desired_editing => {
                    self.command.extend(s.chars().filter(|c| !c.is_control()));
                    repaint = true;
                }
                UiInput::Backspace if self.desired_editing => {
                    self.command.pop();
                    repaint = true;
                }
                UiInput::Enter if self.desired_editing && !self.command.trim().is_empty() => {
                    let command = self.finish_edit()?;
                    self.emit(OverlayEvent::SubmitCommand(command))?;
                    repaint = true;
                }
                UiInput::Escape if self.desired_editing => {
                    self.finish_edit()?;
                    self.emit(OverlayEvent::CancelEdit)?;
                    repaint = true;
                }
                UiInput::Escape => {
                    if let PillState::Reviewing(p) = &state {
                        self.emit(OverlayEvent::CancelClicked(p.review_id))?;
                    }
                }
                _ => {}
            }
        }
        repaint |= self.last_panel_gen != Some(self.chrome.panel_gen);
        repaint |= hovered != self.chrome.motion.hovered;
        repaint |= !self.chrome.compact && drag_position != self.chrome.drag_position();
        // A redraw can displace another Stop after this batch has drained.
        for prior in &mut self.prior_stops {
            prior.drained = true;
        }
        self.prior_stops.retain(|p| !p.drained || now < p.expires);
        if redraw {
            return self.present(self.scene.clone().unwrap(), false);
        }
        if self.hidden != 0 {
            self.deferred |= repaint;
            return Ok(());
        }
        self.refresh(now, state, countdown, repaint)
    }

    fn present_ready(&mut self) -> ResultOf<()> {
        let scene = Scene {
            revision: 0,
            bounds: self.windows.workspace()?,
            shapes: vec![],
            pill: PillState::Ready,
        };
        self.live = true;
        self.present(scene, true)
    }

    fn relayout(&mut self) -> ResultOf<()> {
        if let Some(scene) = self.scene.clone() {
            self.present(scene, false)?;
        } else if self.chrome.model.recording.is_active() {
            self.present_ready()?;
        }
        Ok(())
    }

    fn redraw_chrome(&mut self) -> ResultOf<()> {
        if self.scene.is_none() {
            return Ok(());
        }
        if self.hidden > 0 {
            self.deferred = true;
            return Ok(());
        }
        self.paint(Instant::now(), true, false)?;
        self.acknowledge_layout()
    }

    fn wait_duration(&self, now: Instant) -> Option<Duration> {
        let mut wait = self.windows.poll_interval();
        let mut until = |at: Instant| {
            let delay = at.saturating_duration_since(now);
            wait = Some(wait.map_or(delay, |old| old.min(delay)));
        };
        let Some(scene) = &self.scene else {
            return wait;
        };
        for at in self
            .confirm_armed_at
            .into_iter()
            .chain(self.prior_stops.iter().map(|p| p.expires))
        {
            if at > now {
                until(at);
            }
        }
        if let PillState::Reviewing(prompt) = &scene.pill
            && self.expired_presentation != Some(prompt.presentation_id)
        {
            let left = prompt.deadline.saturating_duration_since(now);
            until(
                prompt.deadline
                    - Duration::from_secs(left.saturating_sub(Duration::from_nanos(1)).as_secs()),
            );
        }
        if self.hidden == 0 {
            if self.pending_remap || self.deferred {
                until(now + FRAME);
            }
            if self.chrome.compact
                && let Some(deadline) = self.chrome.motion.next
            {
                until(deadline);
            }
            let partial = self.windows.supports_partial_canvas_updates();
            let continuous = self.live
                && !self.retired
                && self.context.presentation == HudPresentation::None
                && self.transient
                && (self.fading || self.shared.trail.lock().unwrap().has_samples());
            if self.replay.is_some() || continuous || self.expanding_since.is_some() {
                until(self.next_frame);
            }
            if let Some(at) = self.animation.deadline(self.next_frame, partial) {
                until(at);
            }
        }
        wait
    }

    fn refresh(
        &mut self,
        now: Instant,
        state: PillState,
        countdown: Option<String>,
        mut repaint: bool,
    ) -> ResultOf<()> {
        let partial = self.windows.supports_partial_canvas_updates();
        let live = self.live && !self.retired;
        let reply_changed = self.sync_reply();
        repaint |= reply_changed;
        let pending = live && self.shared.feedback.lock().unwrap().has_pending();
        let trail = live && self.shared.trail.lock().unwrap().has_samples();
        let expanding = self.expanding_since.is_some() && now >= self.next_frame;
        let tick = expanding
            || (now >= self.next_frame
                && (self.replay.is_some()
                    || (live && (self.animation.active() || self.fading || trail))))
            || self
                .animation
                .deadline(self.next_frame, partial)
                .is_some_and(|at| at <= now);
        if tick || pending {
            if tick {
                self.next_frame = now + FRAME;
            }
            let changed = self.accept_pending(self.context.generation_id);
            if changed
                && self.chrome.compact
                && matches!(state, PillState::Running | PillState::Listening)
            {
                self.chrome.motion.request_frame(now);
            }
            repaint |= expanding || (changed && !self.chrome.compact);
        }
        if self.chrome.compact {
            if let Ok(Some(p)) = self.windows.pointer_position() {
                repaint |= self.chrome.hover(self.layout.as_ref().unwrap(), Some(p));
            }
            repaint |= self.chrome.motion.next.is_some_and(|at| now >= at);
        }
        if repaint
            || tick
            || pending
            || self.deferred
            || (self.pending_remap && self.animation.active())
        {
            self.paint(now, repaint || self.deferred, self.deferred)?;
            self.deferred = false;
            self.countdown = countdown;
        }
        if self.pending_remap
            && let Err(error) = self.set_mapped(true)
        {
            // A transient map failure must not terminate the polling worker.
            tracing::debug!(%error, "HUD remap still pending");
        }
        if let Err(error) = self.acknowledge_layout() {
            tracing::debug!(%error, "HUD presentation acknowledgement still pending");
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct PanelEvents(broadcast::Sender<PanelAction>);
impl Default for PanelEvents {
    fn default() -> Self {
        Self(broadcast::channel(64).0)
    }
}
impl PanelEvents {
    pub(super) fn send(&self, action: PanelAction) {
        let _ = self.0.send(action);
    }
    pub(super) fn stream(&self) -> BoxStream<'static, PanelAction> {
        Box::pin(futures::stream::unfold(
            self.0.subscribe(),
            |mut rx| async move {
                loop {
                    match rx.recv().await {
                        Ok(item) => return Some((item, rx)),
                        Err(broadcast::error::RecvError::Closed) => return None,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    }
                }
            },
        ))
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use futures::{FutureExt, StreamExt};

    const BOUNDS: Rect = Rect {
        x: -600,
        y: 0,
        width: 600,
        height: 320,
    };

    #[derive(Default)]
    struct Display {
        input: Vec<UiInput>,
        focus_changes: Vec<bool>,
        visible: bool,
        passive: bool,
        hit: Option<(u64, Rect)>,
        fail: bool,
    }

    impl Surfaces for Display {
        fn workspace(&self) -> ResultOf<Rect> {
            Ok(BOUNDS)
        }
        fn displays(&self) -> ResultOf<Vec<crate::desktop::MonitorInfo>> {
            Ok(vec![crate::desktop::MonitorInfo {
                id: "fixture".into(),
                bounds: BOUNDS,
                scale_factor: 1.,
                primary: true,
                work_area: None,
            }])
        }
        fn capture_excluded(&self) -> ResultOf<bool> {
            Ok(true)
        }
        fn draw(&mut self, _: Option<&Pixmap>, _: &Pixmap, _: Rect, _: Rect) -> ResultOf<()> {
            unreachable!()
        }
        fn draw_with_annotations(
            &mut self,
            u: DrawUpdate<'_>,
            marks: Option<&Pixmap>,
        ) -> ResultOf<()> {
            if self.fail {
                return Err(OverlayError::Unavailable("paint".into()));
            }
            self.passive = marks.is_some_and(|m| m.data().iter().any(|v| *v != 0));
            if self.passive {
                // The Pill shadow belongs to Canvas. No annotation pixel belongs to both layers.
                assert!(u.canvas.is_none_or(|c| {
                    c.pixels()
                        .iter()
                        .zip(marks.unwrap().pixels())
                        .all(|(trusted, passive)| trusted.alpha() == 0 || passive.alpha() == 0)
                }));
                assert_ne!(u.face, FaceKind::Trusted);
            }
            Ok(())
        }
        fn set_visible(&mut self, visible: bool) -> ResultOf<()> {
            self.visible = visible;
            Ok(())
        }
        fn set_editing(&mut self, editing: bool) -> ResultOf<()> {
            self.focus_changes.push(editing);
            Ok(())
        }
        fn poll(&mut self) -> ResultOf<Vec<UiInput>> {
            Ok(std::mem::take(&mut self.input))
        }
        fn review_scroll_hit(&mut self, hit: Option<(u64, Rect)>) {
            assert!(self.visible || hit.is_none());
            self.hit = hit;
        }
    }

    fn scene(pill: PillState) -> Scene {
        Scene {
            revision: 1,
            bounds: BOUNDS,
            shapes: vec![],
            pill,
        }
    }

    #[test]
    fn replacing_an_editing_generation_resets_native_composition_and_draft() {
        let mut hud = Hud::new(Display::default(), Events::default());
        let editing = |generation_id| {
            Some(HudContext {
                generation_id,
                ..Default::default()
            })
        };
        hud.present_context(scene(PillState::Editing), editing(1))
            .unwrap();
        hud.windows.input = vec![
            UiInput::Text("draft".into()),
            UiInput::Preedit(ImeEdit {
                text: "ni".into(),
                selected: None,
                replacement: None,
            }),
        ];
        hud.poll().unwrap();
        hud.request(Command::Hide).unwrap();
        hud.present_context(scene(PillState::Editing), editing(1))
            .unwrap();
        hud.request(Command::Restore).unwrap();
        assert_eq!(hud.command, "draft");
        assert_eq!(hud.marked.as_ref().unwrap().text, "ni");
        hud.windows.focus_changes.clear();
        hud.present_context(scene(PillState::Editing), editing(2))
            .unwrap();
        assert_eq!(hud.windows.focus_changes, [false, true]);
        assert!(hud.command.is_empty() && hud.marked.is_none());
    }

    #[test]
    fn marked_text_survives_capture_and_only_explicit_enter_submits() {
        let mut hud = Hud::new(Display::default(), Events::default());
        let mut events = hud.events.stream();
        hud.present(scene(PillState::Editing), true).unwrap();
        let edit = |text: &str, replacement| ImeEdit {
            text: text.into(),
            selected: Some(0..text.len()),
            replacement,
        };
        hud.windows.input = vec![
            UiInput::Text("a😀b".into()),
            UiInput::Preedit(edit("x", Some(2..4))),
        ];
        hud.poll().unwrap();
        assert!(hud.marked.is_none());
        hud.windows.input = vec![UiInput::Preedit(edit("ni", Some(1..5)))];
        hud.poll().unwrap();
        hud.request(Command::Hide).unwrap();
        hud.request(Command::Restore).unwrap();
        assert_eq!(hud.command, "a😀b");
        assert_eq!(hud.marked.as_ref().unwrap().text, "ni");
        hud.windows.input = vec![UiInput::CommitText(edit("你", None)), UiInput::Enter];
        hud.poll().unwrap();
        assert!(events.next().now_or_never().is_none());
        assert_eq!(hud.command, "a你b");
        hud.windows.input = vec![
            UiInput::Preedit(edit("ka", None)),
            UiInput::CancelComposition,
            UiInput::Enter,
        ];
        hud.poll().unwrap();
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::SubmitCommand("a你b".into())
        );
        assert!(hud.marked.is_none());
    }

    #[test]
    fn passive_marks_and_review_hits_follow_successful_visible_paint() {
        let mut hud = Hud::new(Display::default(), Events::default());
        hud.options.share_annotations = true;
        let mut marked = scene(PillState::Running);
        marked.shapes.push(OverlayShape::Circle {
            center: NormPoint { x: 0.5, y: 0.5 },
            radius_px: 10.0,
        });
        hud.present_context(marked, Some(HudContext::default()))
            .unwrap();
        assert!(hud.windows.passive);
        hud.request(Command::Hide).unwrap();
        hud.request(Command::Hide).unwrap();
        hud.request(Command::Restore).unwrap();
        assert!(!hud.windows.visible);
        hud.request(Command::Restore).unwrap();
        assert!(hud.windows.visible);
        let prompt = ReviewPrompt {
            review_id: 1,
            presentation_id: 81,
            deadline: Instant::now() + Duration::from_secs(30),
            details: Arc::new(ReviewDetails {
                action: ReviewAction::Move,
                target: None,
                application: None,
                display: None,
                effect: Some("long detail ".repeat(240)),
            }),
        };
        let review = scene(PillState::Reviewing(prompt.clone()));
        let context = HudContext {
            presentation: HudPresentation::Trusted(TrustedPresentation::DesktopReview {
                prompt,
                preview: None,
            }),
            ..Default::default()
        };
        hud.present_context(review.clone(), Some(context.clone()))
            .unwrap();
        assert!(!hud.windows.passive);
        let (id, viewport) = hud.windows.hit.unwrap();
        assert_eq!(id, 81);
        assert!(viewport.x > 0 && viewport.y > 0 && viewport.height < BOUNDS.height);
        hud.request(Command::Hide).unwrap();
        assert_eq!(hud.windows.hit, None);
        hud.request(Command::Restore).unwrap();
        assert_eq!(hud.windows.hit, Some((id, viewport)));
        hud.request(Command::ClearTrusted(id)).unwrap();
        assert_eq!(hud.windows.hit, None);
        hud.windows.fail = true;
        assert!(hud.present_context(review, Some(context)).is_err());
        assert!(hud.windows.hit.is_none());
    }

    #[test]
    fn reply_card_paints_on_canvas_persists_after_finish_and_hides_on_review_or_clear() {
        let mut hud = Hud::new(Display::default(), Events::default());
        let ctx = HudContext {
            generation_id: 1,
            ..Default::default()
        };
        hud.present_context(scene(PillState::Running), Some(ctx.clone()))
            .unwrap();

        let has_reply_pixels = |hud: &Hud<Display>| -> bool {
            let layout = hud.layout.as_ref().unwrap();
            let pill_bottom = (layout.bounds.y + layout.bounds.height as i32)
                .saturating_sub(BOUNDS.y)
                .max(0) as u32;
            let start_y = (pill_bottom + 14).min(BOUNDS.height);
            let canvas = hud.canvas.as_ref().unwrap();
            // Reply card body uses alpha >= 234, whereas Quick Panel ambient shadow is <= 28.
            (start_y..BOUNDS.height).any(|y| {
                (0..BOUNDS.width).any(|x| canvas.pixels.pixel(x, y).unwrap().alpha() >= 200)
            })
        };
        assert!(!has_reply_pixels(&hud));

        // Stream reply text while Running
        *hud.shared.reply_text.lock().unwrap() =
            Some(Arc::from("已为你找到桌面图标并完成点击操作。"));
        hud.shared.reply_gen.fetch_add(1, Ordering::Release);
        hud.poll().unwrap();
        assert!(has_reply_pixels(&hud));

        // Finish turn into Listening: reply card stays visible on screen
        hud.request(Command::Finish(scene(PillState::Listening), ctx.clone()))
            .unwrap();
        assert!(has_reply_pixels(&hud));

        // DesktopReview confirmation card temporarily hides reply card
        let prompt = ReviewPrompt {
            review_id: 9,
            presentation_id: 99,
            deadline: Instant::now() + Duration::from_secs(30),
            details: ReviewDetails::from_summary("Delete file"),
        };
        let review_ctx = HudContext {
            generation_id: 1,
            presentation: HudPresentation::Trusted(TrustedPresentation::DesktopReview {
                prompt: prompt.clone(),
                preview: None,
            }),
            ..Default::default()
        };
        hud.present_context(scene(PillState::Reviewing(prompt)), Some(review_ctx))
            .unwrap();
        assert!(!has_reply_pixels(&hud));

        // Dismissing review restores reply card
        hud.request(Command::ClearTrusted(99)).unwrap();
        assert!(has_reply_pixels(&hud));

        // Expanding Quick Panel hides reply card; closing Quick Panel restores it
        hud.request(Command::TogglePanel).unwrap();
        assert!(hud.chrome.open);
        assert!(!has_reply_pixels(&hud));
        hud.request(Command::TogglePanel).unwrap();
        assert!(!hud.chrome.open);
        assert!(has_reply_pixels(&hud));

        // New topic clears reply text -> canvas pixels below pill return to transparent
        *hud.shared.reply_text.lock().unwrap() = None;
        hud.shared.reply_gen.fetch_add(1, Ordering::Release);
        hud.poll().unwrap();
        assert!(!has_reply_pixels(&hud));
    }
}
