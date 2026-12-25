//! The only writer of session state. Slow work is polled alongside input and
//! HUD events. A second operation cannot start until the first one has drained.
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::desktop::{InputEvent, InputKind, InputSource, TextEntryEvidence};
use crate::models::{BrainEvent, BrainInput, BudgetGuard, Ctx, Output, Pcm, SpeechEvent};
use crate::overlay::{HudContext, HudCue, HudCueKind, HudPhase, OverlayEvent, PillState, Scene};

use super::{work::Work, *};
use SessionState::*;
use gate::{Effect, effect};

pub(super) mod admission;
pub(super) mod authority;
mod dialogue;
use dialogue::{Destination, Dialogue, Microphone, ToolCall, TurnWork, next_work};
mod feedback;
mod intervention;
use intervention::InputUse;
pub(super) mod session;
use feedback::ActionFeedback;
use session::Step;
pub(super) mod review;
use review::Pending;

const MAX_AUDIO_CHUNKS: usize = 512;
const MAX_AUDIO_SAMPLES: usize = 24_000 * 60;

type Job = BoxFuture<'static, (Work, Completion)>;
type BrowserCheck = BoxFuture<
    'static,
    (
        CommandOrigin,
        String,
        Option<CommandReply>,
        Result<Update, ControlError>,
    ),
>;
type MemoryReloadTask = (
    Reply<()>,
    tokio::task::JoinHandle<Result<crate::config::MemorySnapshot, ControlError>>,
);

enum Completion {
    Prompt(
        ProposalOrigin,
        Option<Reply<()>>,
        Result<BrainInput, ControlError>,
    ),
    Admitted(Destination, Update, Result<AdmissionDecision, ControlError>),
    Proposed(Destination, Result<ResolvedAction, ControlError>),
    Rechecked(ReviewApproval, Result<(), ControlError>),
    Submitted(
        Destination,
        Option<ReviewApproval>,
        Option<gate::ActionProgress>,
        Result<ResultMsg, ControlError>,
    ),
    Observed(Reply<Observation>, Result<Observation, ControlError>),
    Annotated(
        Destination,
        Result<Vec<OverlayShape>, ControlError>,
        Option<ResultMsg>,
    ),
}

#[derive(PartialEq)]
enum MonitorState {
    Healthy,
    Failed,
    AwaitingPhysicalInput,
}

type Pricing = Arc<dyn Fn(crate::models::brain::Usage) -> Option<u64> + Send + Sync>;

// Bind the selected route only during construction. Concurrent control owners
// may use different providers and must never share a process-wide price.
tokio::task_local! { static ROUTE_PRICING: Pricing; }

impl ControlHandle {
    /// Start with a quote for cumulative Brain usage in micro-USD. Return
    /// None when the active route cannot be priced, including partial usage.
    pub async fn start_with_pricing(
        config: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        audio: Option<Arc<dyn AudioBackend>>,
        models: ModelBundle,
        quote: impl Fn(crate::models::brain::Usage) -> Option<u64> + Send + Sync + 'static,
    ) -> Result<Self, ControlError> {
        ROUTE_PRICING
            .scope(
                Arc::new(quote),
                start_control(config, desktop, overlay, audio, models),
            )
            .await
    }
}

pub(super) struct Owner {
    pub(super) outcomes: broadcast::Sender<ReviewOutcome>,
    budget: Option<BudgetGuard>,
    monitor: MonitorState,
    input_use: InputUse,
    review_ctrl: bool,
    status: ControlStatus,
    events: broadcast::Sender<SessionEvent>,
    job: Option<Job>,
    browser_check: Option<BrowserCheck>,
    last: Option<Observation>,
    client_observation: Option<Observation>,
    capture_request: CaptureRequest,
    token: CancellationToken,
    config: ControlConfig,
    brain_timeout: Duration,
    desktop: Arc<dyn DesktopBackend>,
    overlay: Arc<dyn Overlay>,
    audio: Option<Arc<dyn AudioBackend>>,
    models: ModelBundle,
    shapes: Vec<OverlayShape>,
    last_escape: Option<InputEvent>,
    takeover_until: Option<Instant>,
    progress: gate::ProgressGuard,
    verify_budget: work::VerifyBudget,
    decider_calls_saved: u64,
    bytes_avoided: u64,
    block: Option<block::BlockRun>,
    repeats: gate::RepeatGuard,
    pending: Option<Pending>,
    still_notice: Option<(StillExportNotice, Instant)>,
    active_command: Option<ToolCall>,
    hud_command: Option<Arc<str>>,
    hud_prompt: Option<String>,
    hud_status: Option<String>,
    hud_reply: String,
    hud_reply_break_pending: bool,
    hud_seq: Arc<AtomicU64>,
    has_partial: bool,
    review_observation: Option<u64>,
    instant_turn: bool,
    command_origin: Option<CommandOrigin>,
    command_acted: bool,
    turn_outcome: CommandOutcome,
    terminal: Option<(Reply<CommandOutcome>, CommandOutcome)>,
    audio_queue: VecDeque<(u64, Pcm)>,
    playing_turn: Option<u64>,
    dialogue: Option<Dialogue>,
    speech: Option<Microphone>,
    playback: Option<BoxFuture<'static, Result<(), AudioError>>>,
    runtime: ControlRuntime,
    muted: bool,
    authority: authority::Authority,
    voice_grant: Option<GrantLease>,
    memory_reload_task: Option<MemoryReloadTask>,
    pending_memory: Option<crate::config::MemorySnapshot>,
    local_locale: crate::i18n::Locale,
    local_skin: crate::config::SkinId,
    local_anchor: crate::config::HudAnchor,
    local_style: crate::config::HudStyle,
    turn: Option<session::Turn>,
    turn_id: u64,
    dry_run_steps: Vec<Step>,
    last_usage: crate::models::brain::Usage,
    active_step: Option<Step>,
}

impl Owner {
    pub(super) fn new(
        config: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        audio: Option<Arc<dyn AudioBackend>>,
        models: ModelBundle,
        runtime: ControlRuntime,
    ) -> Self {
        let events = broadcast::channel(256).0;
        // A bound session meter checks each route at dispatch, including its FreeLocal exemption.
        let brain_limit = config
            .max_session_micro_usd
            .filter(|_| runtime.session_meter.is_none());
        let budget = brain_limit.map(|limit| {
            let pricing = runtime
                .pricing
                .clone()
                .or_else(|| ROUTE_PRICING.try_with(Arc::clone).ok());
            let brain = models.brain.clone();
            let events = events.clone();
            let spent = Mutex::new((0_u64, 0_u64));
            let warned = AtomicBool::new(false);
            BudgetGuard::new(move || {
                let (retired_base, current_meter) = &mut *spent.lock().unwrap();
                if let Some(total) = pricing.as_ref().and_then(|price| price(brain.usage())) {
                    // A lower cumulative quote starts a new meter after retirement.
                    if total < *current_meter {
                        *retired_base = retired_base.saturating_add(*current_meter);
                    }
                    *current_meter = total;
                } else if limit != 0 && !warned.swap(true, Ordering::Relaxed) {
                    let _ = events.send(SessionEvent::Error(
                        "Brain pricing unavailable. The session spending limit cannot be verified."
                            .into(),
                    ));
                }
                retired_base.saturating_add(*current_meter) >= limit
            })
        });
        Self {
            outcomes: broadcast::channel(16).0,
            budget,
            monitor: MonitorState::Healthy,
            input_use: InputUse::Free,
            review_ctrl: false,
            events,
            status: ControlStatus {
                session_id: Uuid::new_v4().to_string(),
                generation_id: 1,
                scene_revision: 0,
                observation_id: None,
                next_seq: 1,
                state: Ready,
                review_id: None,
                execution_epoch: ExecutionEpoch(1),
                grant_owner: None,
                pause_cause: None,
            },
            token: CancellationToken::new(),
            job: None,
            browser_check: None,
            last: None,
            client_observation: None,
            capture_request: config.capture.clone(),
            brain_timeout: models.brain.turn_timeout().unwrap_or(config.model_timeout),
            config,
            desktop,
            overlay,
            audio,
            models,
            shapes: Vec::new(),
            last_escape: None,
            takeover_until: None,
            progress: gate::ProgressGuard::default(),
            verify_budget: work::VerifyBudget::default(),
            decider_calls_saved: 0,
            bytes_avoided: 0,
            block: None,
            repeats: gate::RepeatGuard::default(),
            pending: None,
            still_notice: None,
            active_command: None,
            hud_command: None,
            hud_prompt: None,
            hud_status: None,
            hud_reply: String::new(),
            hud_reply_break_pending: false,
            hud_seq: Arc::default(),
            has_partial: false,
            review_observation: None,
            instant_turn: false,
            command_origin: None,
            command_acted: false,
            turn_outcome: CommandOutcome::Completed,
            terminal: None,
            audio_queue: VecDeque::new(),
            playing_turn: None,
            dialogue: None,
            speech: None,
            playback: None,
            runtime,
            muted: false,
            authority: authority::Authority::new(),
            voice_grant: None,
            memory_reload_task: None,
            pending_memory: None,
            local_locale: crate::i18n::Locale::default(),
            local_skin: crate::config::SkinId::default(),
            local_anchor: crate::config::HudAnchor::default(),
            local_style: crate::config::HudStyle::default(),
            turn: None,
            turn_id: 0,
            dry_run_steps: Vec::new(),
            last_usage: crate::models::brain::Usage::default(),
            active_step: None,
        }
    }

    fn spending_limit_reached(&self) -> bool {
        self.budget.as_ref().is_some_and(BudgetGuard::exceeded)
    }

    pub(super) async fn run(
        mut self,
        mut controls: mpsc::Receiver<Control>,
        mut requests: mpsc::Receiver<Request>,
        mut inputs: BoxStream<'static, Result<InputEvent, DesktopError>>,
        hud: BoxStream<'static, Result<OverlayEvent, OverlayError>>,
    ) {
        let mut hud = hud.fuse();
        let mut panel = self.overlay.panel_actions().fuse();
        let mut tray_actions = self
            .runtime
            .tray
            .as_ref()
            .map(|tray| tray.actions())
            .unwrap_or_else(|| Box::pin(futures::stream::pending()))
            .fuse();
        let mut tray_avail = match self.runtime.tray.as_ref() {
            Some(tray) => {
                let mut rx = tray.availability();
                self.overlay.set_tray_availability(*rx.borrow_and_update());
                rx
            }
            None => tokio::sync::watch::channel(crate::tray::TrayAvailability::Unavailable).1,
        };
        let mut watch_tray = self.runtime.tray.is_some();
        self.overlay.set_motion_trail(self.config.motion_trail);
        let mut state = self.status.state;
        loop {
            // Arm before testing idle so the last read cannot fall between
            // the idle check and registration of the receiver wakeup.
            let feedback_wakeup = self.dialogue.as_ref().and_then(Dialogue::feedback_wakeup);
            let draining_audio = self.finish_if_idle().await;
            if state != self.status.state {
                state = self.status.state;
                let _ = self.events.send(SessionEvent::State(state));
                self.refresh_local_panel();
            }
            let deadline = match &self.pending {
                // Preparation has its own cancellable work deadline. Neither the
                // turn timer nor the review timer runs while the card is drawing.
                Some(review) => review.pin.as_ref().map(|_| review.prompt.deadline),
                None => self.dialogue.as_ref().and_then(|brain| brain.deadline),
            };
            let backlogged = self.dialogue.as_ref().and_then(Dialogue::backlogged);
            let has_pending = self.pending.is_some();
            let can_request = self.job.is_none() && self.browser_check.is_none();
            let has_work = self.has_work();
            let entry_watch = self.pending.as_mut().and_then(|p| p.entry_watch.as_mut());
            tokio::select! {
                biased;
                _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                    let reason = if has_pending {
                        self.status.pause_cause = Some(PauseCause::Review(ReviewRejection::Expired));
                        "Confirmation expired. The action was cancelled.".into()
                    } else {
                        ModelError::DeadlineExceeded.to_string()
                    };
                    self.pause_with_error(reason).await;
                }
                input = inputs.next(), if self.monitor != MonitorState::Failed => match input {
                    Some(Ok(event)) => {
                        if self.monitor == MonitorState::AwaitingPhysicalInput
                            && event.source == InputSource::Physical
                            && self.intervention_available()
                        {
                            self.monitor = MonitorState::Healthy;
                        }
                        self.input(event).await;
                    }
                    failure => {
                        self.monitor = MonitorState::Failed;
                        let caps = self.desktop.capabilities();
                        if caps.capture && !caps.input_injection {
                            // The optional monitor cannot revoke read-only observation.
                            continue;
                        }
                        self.status.pause_cause = Some(PauseCause::MonitorLost);
                        let reason = failure.and_then(Result::err).map_or_else(|| "disconnected".into(), |e| e.to_string());
                        self.pause_with_error(format!("Physical input monitor unavailable: {reason}")).await;
                    }
                },
                Some(event) = hud.next() => match event {
                    Ok(event) => self.overlay_event(event, &mut inputs).await,
                    Err(_) => { let _ = self.interrupt(Terminated).await; }
                },
                reason = async { entry_watch.unwrap().await }, if can_request && entry_watch.is_some() => {
                    self.reject_review(reason).await;
                }
                control = controls.recv() => match control {
                    Some(control) => self.control(control, &mut inputs).await,
                    None => break,
                },
                (origin, text, reply, shortcut) = async { self.browser_check.as_mut().unwrap().await }, if self.browser_check.is_some() => {
                    self.browser_check = None;
                    match shortcut {
                        Ok(update) => self.admit_command(origin, text, reply, Some(update)).await,
                        Err(error) => self.reject_command(reply, error),
                    }
                }
                Some(action) = panel.next(), if self.runtime.handle_panel_locally => {
                    self.handle_panel_action(action).await;
                }
                Some(action) = tray_actions.next(), if self.runtime.handle_panel_locally => {
                    self.handle_panel_action(action).await;
                }
                res = tray_avail.changed(), if watch_tray && self.runtime.handle_panel_locally => match res {
                    Ok(()) => self.overlay.set_tray_availability(*tray_avail.borrow_and_update()),
                    Err(_) => watch_tray = false,
                },
                work = next_work(
                    &mut self.dialogue,
                    &mut self.playback,
                    &mut self.job,
                    &mut self.speech,
                    has_pending,
                    self.status.state,
                ), if has_work => match work {
                    TurnWork::Dialogue(event) => self.brain_event(event).await,
                    TurnWork::Playback(Ok(())) => {
                        // The sink can still hold samples after submission completes.
                        self.playback = None;
                        self.start_playback();
                    }
                    TurnWork::Playback(Err(error)) => {
                        self.clear_playback();
                        self.pause_with_error(error).await;
                    }
                    TurnWork::Job(work, completion) => {
                        let work = *work;
                        self.record_work(&work);
                        self.job = None;
                        if self.input_use == InputUse::Actuating { self.input_use = InputUse::Free; }
                        self.active_command = None;
                        self.review_observation = match completion {
                            Completion::Admitted(_, _, Ok(AdmissionDecision::Review { .. }))
                                if self.overlay.supports_confirmation() =>
                            {
                                self.status.observation_id
                            }
                            Completion::Proposed(..) | Completion::Rechecked(..) => {
                                self.review_observation
                            }
                            _ => None,
                        };
                        if let Completion::Observed(reply, Err(error)) = completion {
                            let _ = reply.send(Err(error));
                            continue;
                        }
                        if let Some(current) = &work.last {
                            let settled = self.progress.captured(current);
                            // A deferred action consumes its next sample above. An
                            // automatic frame is a baseline only while it is current.
                            if !settled && matches!(completion, Completion::Observed(..))
                                && let Some(previous) = self.client_observation.as_ref().or_else(|| {
                                    self.last.as_ref().filter(|last| {
                                        self.status.observation_id == Some(last.observation_id)
                                    })
                                })
                            {
                                self.progress.observe(previous, current);
                            }
                        }
                        if work.client_frame {
                            self.client_observation = work.last;
                            if self.dialogue.is_none() {
                                self.status.observation_id = self.client_id();
                            }
                        } else {
                            self.last = work.last;
                            self.capture_request = work.capture_request;
                            self.status.observation_id = self.last.as_ref().map(|o| o.observation_id);
                            self.client_observation = None;
                        }
                        match (work.marker, completion) {
                            (Some(marker), Completion::Submitted(reply, None, None, Ok(receipt))) => {
                                // Motor-generated annotations did not pass through submit.
                                match ControlValidation::shape(&marker) {
                                    Ok(()) => self.annotate(reply, vec![marker], Some(receipt)),
                                    Err(error) => self.finish_step(reply, None, Err(error)),
                                }
                            }
                            (_, completion) => self.complete(completion, work.entry).await,
                        }
                    }
                    TurnWork::Speech(speech) => self.speech_event(speech).await,
                },
                _ = async { feedback_wakeup.unwrap().await }, if feedback_wakeup.is_some() => {}
                permit = async { backlogged.as_ref().unwrap().reserve().await }, if backlogged.is_some() => {
                    // Release the reservation before the sole producer drains feedback first.
                    drop(permit);
                    self.dialogue.as_mut().unwrap().flush_input();
                }
                request = requests.recv(), if can_request => match request {
                    Some(Request::Submit(queued_at, owner, envelope, update, options, reply)) => {
                        let grant = match owner.filter(|_| self.authority.is_active()) {
                            Some(owner) => {
                                match self.authority.acquire(owner, None, Instant::now().into()) {
                                    Ok(lease) => Some(lease),
                                    Err(holder) => {
                                        let _ = reply.send(Err(ControlError::Busy(holder)));
                                        continue;
                                    }
                                }
                            }
                            None => None,
                        };
                        let reply = Destination {
                            queued: queued_at.elapsed(),
                            options,
                            grant,
                            caller: Some(reply),
                            ..Destination::new(self.proposal_origin())
                        };
                        self.submit(envelope, update, reply).await;
                    }
                    Some(Request::Observe(request, roi, reply)) => {
                        if blocked(self.status.state) {
                            let _ = reply.send(Err(ControlError::Blocked(self.status.state)));
                            continue;
                        }
                        let mut work = self.client_work();
                        self.job = Some(Box::pin(async move {
                            let result = work.capture(request).await.and_then(|frame| {
                                let bounds = frame.bounds;
                                if let Some(roi) = roi
                                    && (roi.width == 0 || roi.height == 0
                                        || !bounds.contains(roi.x, roi.y)
                                        || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
                                        || roi.height > bounds.height - roi.y.abs_diff(bounds.y))
                                {
                                    return Err(ControlError::InvalidRoi {
                                        monitor_id: work.capture_request.monitor_id.take(),
                                        bounds,
                                    });
                                }
                                Ok(frame)
                            });
                            (work, Completion::Observed(reply, result))
                        }));
                    }
                    None => break,
                },
                reloaded = async { (&mut self.memory_reload_task.as_mut().unwrap().1).await }, if self.memory_reload_task.is_some() => {
                    let (reply, _) = self.memory_reload_task.take().unwrap();
                    let result = if self.status.state == Reviewing {
                        Err(ControlError::Blocked(Reviewing))
                    } else {
                        match reloaded {
                            Ok(Ok(snapshot)) => {
                                self.apply_memory_snapshot(snapshot);
                                Ok(())
                            }
                            Ok(Err(error)) => Err(error),
                            Err(_) => Err(ControlError::InvalidRequest("Memory loader unavailable".into())),
                        }
                    };
                    let _ = reply.send(result);
                }
                _ = tokio::time::sleep(Duration::from_millis(50)), if draining_audio => {}
            }
        }
        let _ = self.interrupt(Terminated).await;
    }

    async fn control(
        &mut self,
        control: Control,
        inputs: &mut BoxStream<'static, Result<InputEvent, DesktopError>>,
    ) {
        match control {
            Control::Cancel(id, reply) => {
                let _ = reply.send(self.cancel_review(id).await);
            }
            Control::Status(reply) => {
                let status = self.status_snapshot();
                let _ = reply.send(Ok(status));
            }
            Control::ClientStatus(reply) => {
                let mut status = self.status_snapshot();
                if self.dialogue.is_some() || self.client_observation.is_some() {
                    status.observation_id = self.client_id();
                }
                let notice = self.still_notice.and_then(|(notice, since)| {
                    (matches!(
                        notice,
                        StillExportNotice::Reviewing | StillExportNotice::Saving
                    ) || since.elapsed() < Duration::from_secs(3))
                    .then_some(notice)
                });
                let _ = reply.send(Ok((status, notice)));
            }
            Control::AcquireGrant(owner, ttl, reply) => {
                let result = if !self.authority.is_active() {
                    Err(ControlError::Blocked(self.status.state))
                } else {
                    self.require_monitor()
                        .map(|()| self.authority.acquire(owner, ttl, Instant::now().into()))
                };
                let _ = reply.send(result);
            }
            Control::ReleaseGrant(id, reply) => {
                self.authority.release(id);
                if let Some(reply) = reply {
                    let _ = reply.send(Ok(()));
                }
            }
            Control::Subscribe(reply) => {
                let _ = reply.send(Ok(self.events.subscribe()));
            }
            Control::Stop(reply) => {
                let _ = reply.send(self.interrupt(Terminated).await);
            }
            Control::BeginEdit(reply) => {
                let _ = reply.send(self.begin_edit().await);
            }
            Control::ReconnectMonitor(reply) => {
                if self.monitor == MonitorState::Failed {
                    *inputs = self.desktop.events();
                    self.monitor = MonitorState::AwaitingPhysicalInput;
                }
                let _ = reply.send(Ok(()));
            }
            Control::Resume(reply) => {
                let _ = reply.send(self.resume().await);
            }
            Control::Interrupt(envelope, update, reply) => {
                let destination = Destination {
                    caller: Some(reply),
                    ..Destination::new(self.proposal_origin())
                };
                self.submit(envelope, update, destination).await;
            }
            Control::Command(origin, text, reply) => self.command(origin, text, Some(reply)).await,
            Control::ResetSession(reason, reply) => {
                let _ = reply.send(self.reset_session(reason).await);
            }
            Control::Pause(cause, reply) => {
                let result = if self.status.state == Terminated {
                    Err(ControlError::Blocked(Terminated))
                } else if self.status.state == Paused {
                    Ok(())
                } else {
                    self.pause_for(cause).await
                };
                let _ = reply.send(result);
            }
            Control::SetExecutionMode(mode, reply) => {
                let result = self.apply_execution_mode(mode).await;
                self.refresh_local_panel();
                let _ = reply.send(result);
            }
            Control::SetPacing(pacing, reply) => {
                self.config.pacing = pacing;
                self.refresh_local_panel();
                let _ = reply.send(Ok(()));
            }
            Control::SetMotionTrail(enabled, reply) => {
                self.config.motion_trail = enabled;
                self.overlay.set_motion_trail(enabled);
                self.refresh_local_panel();
                let _ = reply.send(Ok(()));
            }
            Control::SetMuted(muted, reply) => {
                self.set_muted(muted).await;
                self.refresh_local_panel();
                let _ = reply.send(Ok(()));
            }
            Control::ReloadMemory(reply) => {
                if self.status.state == Reviewing {
                    let _ = reply.send(Err(ControlError::Blocked(Reviewing)));
                } else if !self.config.memory.enabled {
                    let _ = reply.send(Ok(()));
                } else if self.memory_reload_task.is_some() {
                    let _ = reply.send(Err(ControlError::Blocked(self.status.state)));
                } else {
                    let profile = self.config.memory.profile.clone();
                    let handle = tokio::task::spawn_blocking(move || {
                        let root = crate::config::default_config_dir().ok_or_else(|| {
                            ControlError::InvalidRequest("Home directory unavailable".into())
                        })?;
                        crate::config::MemoryStore::new(root, &profile)
                            .map_err(|e| ControlError::InvalidRequest(e.to_string()))?
                            .load()
                            .map_err(|e| ControlError::InvalidRequest(e.to_string()))
                    });
                    self.memory_reload_task = Some((reply, handle));
                }
            }
        }
    }

    async fn overlay_event(
        &mut self,
        event: OverlayEvent,
        inputs: &mut BoxStream<'static, Result<InputEvent, DesktopError>>,
    ) {
        match event {
            OverlayEvent::StopClicked => {
                let _ = self.interrupt(Terminated).await;
            }
            OverlayEvent::BeginEdit => {
                let _ = self.begin_edit().await;
            }
            OverlayEvent::CancelEdit => {
                if self.status.state == Editing {
                    let _ = self.interrupt(Paused).await;
                }
            }
            OverlayEvent::ResumeClicked => {
                if self.monitor == MonitorState::Failed {
                    *inputs = self.desktop.events();
                    self.monitor = MonitorState::AwaitingPhysicalInput;
                    return;
                }
                if matches!(self.status.state, Paused | Editing) {
                    let _ = self.resume().await;
                }
            }
            OverlayEvent::ConfirmClicked(click) => {
                if click.verified_origin
                    && self.overlay.supports_confirmation()
                    && self.intervention_available()
                    && self.pending.as_ref().is_none_or(|pending| {
                        pending.prompt.presentation_id == click.presentation_id
                    })
                {
                    self.activate_review(click.review_id, ReviewOrigin::PhysicalHud)
                        .await;
                }
            }
            OverlayEvent::CancelClicked(id) => {
                let _ = self.cancel_review(id).await;
            }
            // Only the pending ACP request may consume this event. It can never
            // activate a desktop review, even if both UI identifiers coincide.
            OverlayEvent::AgentPermissionDecided { .. } => {}
            OverlayEvent::SubmitCommand(text) => {
                // Only an explicit commit from the local editor can resume editing.
                if self.status.state == Editing {
                    match self.resume().await {
                        Ok(()) => self.command(CommandOrigin::LocalText, text, None).await,
                        Err(error) => self.report_error(error),
                    }
                }
            }
        }
    }

    pub(super) fn refresh_local_panel(&self) {
        if !self.runtime.handle_panel_locally {
            return;
        }
        let settings = crate::daemon::RuntimeSettings {
            revision: 0,
            mode: self.config.execution_mode,
            pacing: self.config.pacing,
            motion_trail: self.config.motion_trail,
            skin: self.local_skin.clone(),
            locale: self.local_locale,
            hud_anchor: self.local_anchor,
            hud_style: self.local_style,
            muted: self.muted,
        };
        let panel = crate::overlay::panel::QuickPanel {
            session_state: Some(self.status.state),
            settings,
            ..Default::default()
        };
        if let Some(tray) = &self.runtime.tray {
            let _ = tray.update(panel.clone());
        }
        self.overlay.set_quick_panel(panel);
    }

    async fn handle_panel_action(&mut self, action: crate::overlay::panel::PanelAction) {
        use crate::overlay::panel::PanelAction::*;
        match action {
            TogglePanel => {
                self.overlay.toggle_quick_panel();
                return;
            }
            Pause => {
                if self.status.state != Terminated {
                    let _ = self.pause_for(PauseCause::Operator).await;
                }
            }
            StartRecording | StopRecording => return,
            Resume => {
                let _ = self.resume().await;
            }
            Stop | Quit => {
                let _ = self.interrupt(Terminated).await;
            }
            ToggleMute => {
                self.set_muted(!self.muted).await;
            }
            SetMode(mode) => {
                let _ = self.apply_execution_mode(mode).await;
            }
            SetPacing(pacing) => {
                self.config.pacing = pacing;
            }
            SetLocale(locale) => {
                self.local_locale = locale;
                self.overlay.set_locale(locale);
            }
            SetHudAnchor(anchor) => {
                self.local_anchor = anchor;
                self.overlay.set_hud_anchor(anchor);
            }
            SetHudStyle(style) => {
                self.local_style = style;
                self.overlay.set_hud_style(style);
            }
            SelectSkin(skin) => {
                self.local_skin = skin.clone();
                self.overlay.set_skin(skin);
            }
            ResetSession => {
                let _ = self.reset_session(SessionResetReason::UserRequested).await;
            }
            ShowAgentPermission | ReplayHistory { .. } | OpenConsole => return,
        }
        self.refresh_local_panel();
    }

    pub(super) fn present(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.overlay.present_hud(self.scene(), self.hud_context())
    }

    fn hud_context(&self) -> HudContext {
        HudContext {
            generation_id: self.status.generation_id,
            command: self.hud_command.clone(),
            pause_cause: self.status.pause_cause,
            pointing_cue: match self.input_use {
                InputUse::Pointing(cue) => cue.point,
                _ => None,
            },
            notice: matches!(self.input_use, InputUse::Pointing(_))
                .then_some(crate::i18n::MsgKey::PointingActive),
            ..Default::default()
        }
    }

    fn scene(&self) -> Scene {
        let pill = match self.status.state {
            Ready => PillState::Ready,
            Listening => PillState::Listening,
            Running => PillState::Running,
            Paused => PillState::Paused,
            Editing => PillState::Editing,
            Reviewing => PillState::Reviewing(self.pending.as_ref().unwrap().prompt.clone()),
            Terminated => PillState::Terminated,
        };
        // The reference rectangle is only used by canvas shapes after a capture.
        let bounds = self.last.as_ref().map(|o| o.bounds).unwrap_or(Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        });
        Scene {
            revision: self.status.scene_revision,
            bounds,
            shapes: self.shapes.clone(),
            pill,
        }
    }

    async fn complete(&mut self, completion: Completion, entry: Option<TextEntryEvidence>) {
        match completion {
            Completion::Prompt(origin, reply, result) => {
                if !self.permits(&origin) {
                    if let Some(reply) = reply {
                        let _ = reply.send(Err(ModelError::Cancelled.into()));
                    }
                    return;
                }
                if let Ok(BrainInput::Text(text)) = &result {
                    let caps = self.desktop.capabilities();
                    let active = self.last.as_ref().and_then(|o| o.active_window.as_ref());
                    if caps.capture
                        && caps.input_injection
                        && let Some(update) = instant::parse_browser(text, active)
                    {
                        self.submit_instant(update, reply).await;
                        return;
                    }
                }
                if let Err(error) = &result {
                    self.pause_with_error(error).await;
                }
                let result = if result.is_ok() && self.spending_limit_reached() {
                    let error = ControlError::InvalidRequest("Session spending limit reached".into());
                    self.pause_with_error(&error).await;
                    Err(error)
                } else {
                    result.map(|input| self.start_turn(input))
                };
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
            }
            Completion::Admitted(reply, update, result) => match result {
                Ok(AdmissionDecision::Allow) => self.execute(update, reply, None),
                Ok(AdmissionDecision::Plan(action)) => {
                    let work = self.work_for(&reply);
                    let frame = work.last.as_ref().expect("plan needs a source frame");
                    let mut step = Step::new(&update, false).expect("admitted desktop action");
                    let mut preview = action.preview();
                    if let Some(preview) = &preview {
                        let (from, to) = match preview.geometry {
                            crate::overlay::PreviewGeometry::Target(target) => (None, target.point),
                            crate::overlay::PreviewGeometry::Drag { from, to } => (Some(from), to),
                        };
                        match session::Location::new(frame, from, to) {
                            Ok(location) => step.location = Some(location),
                            Err(error) => {
                                self.finish_step(reply, None, Err(error.into()));
                                return;
                            }
                        }
                    }
                    self.dry_run_steps.push(step);
                    let previews = if let Some(run) = &mut self.block {
                        run.preview(preview.take(), &frame.monitors);
                        if let Some(next) = run.next() {
                            self.admit(next, reply);
                            return;
                        }
                        run.take_previews()
                    } else {
                        if let Some(step) = &mut preview {
                            step.step_index = std::num::NonZeroUsize::new(1);
                        }
                        preview.clone().into_iter().collect()
                    };
                    let mut scene = self.scene();
                    scene.bounds = frame.bounds;
                    let context = self.hud_context();
                    self.active_command = reply.active_tool();
                    self.job = Some(Box::pin(async move {
                        let result = work
                            .wait(work.overlay.present_dry_run(scene, context, previews))
                            .await
                            .map(|()| ResultMsg::Planned { observation_id: action.observation_id, preview });
                        (work, Completion::Submitted(reply, None, None, result))
                    }));
                }
                Ok(AdmissionDecision::Review { review_id }) => {
                    if !self.overlay.supports_confirmation() {
                        self.finish_step(
                            reply,
                            None,
                            Ok(ResultMsg::Failed(
                                crate::ui_copy::ERR_REVIEW_UNAVAILABLE.into(),
                            )),
                        );
                        return;
                    }
                    self.propose(update, reply, review_id, entry);
                }
                Ok(AdmissionDecision::Block(reason)) => {
                    self.finish_step(reply, None, Ok(ResultMsg::Failed(reason)));
                }
                Ok(AdmissionDecision::RepeatBlocked) => self.finish_step(reply, None, Ok(self.nack(
                    "Repeated identical desktop action blocked. Inspect the screen or try a different approach.",
                ))),
                Err(error) => self.finish_step(reply, None, Err(error)),
            },
            Completion::Proposed(reply, result) => {
                let result = result.map(|pin| {
                    // Both the trusted presentation and its HUD update have returned.
                    let pending = self.pending.as_mut().expect("active proposal");
                    pending.prompt.deadline = Instant::now() + self.config.review_timeout;
                    pending.pin = Some(pin);
                    if matches!(pending.update, Update::StillExport) {
                        self.still_notice = Some((StillExportNotice::Reviewing, Instant::now()));
                    }
                });
                if let Err(error) = &result {
                    self.status.pause_cause = Some(PauseCause::Review(match error {
                        ControlError::ReviewRejected(reason) => *reason,
                        _ => ReviewRejection::EvidenceUnavailable,
                    }));
                    self.pause_with_error(error).await;
                }
                // A tool has one response, delivered after review. Retain only
                // the counts until then. A local submitter gets the pause now.
                if result.is_ok() && reply.caller.is_none() && let Some(run) = &mut self.block {
                    run.discard_tail();
                    return;
                }
                self.finish_step(
                    reply, None,
                    result.map(|()| self.nack("Awaiting confirmation on the desktop")),
                );
            }
            Completion::Rechecked(approval, result) => {
                self.rechecked(approval, result).await;
            }
            Completion::Submitted(reply, approval, progress, result) => {
                if reply.still {
                    let notice = if matches!(result, Ok(ResultMsg::StillExported { .. })) {
                        StillExportNotice::Saved
                    } else {
                        StillExportNotice::Failed
                    };
                    self.still_notice = Some((notice, Instant::now()));
                }
                if let Err(ControlError::ReviewRejected(reason)) = result {
                    let failure = self.reject_review(reason).await;
                    self.finish_step(reply, approval, Ok(failure));
                    return;
                }
                let halt = if progress.is_some_and(|progress| self.progress.record(progress)) {
                    self.status.pause_cause = Some(PauseCause::NoProgress);
                    Some(gate::INEFFECTIVE_REASON)
                } else if self.verify_budget.exhausted(&result) {
                    self.status.pause_cause = Some(PauseCause::NoProgress);
                    Some("Paused after three unsuccessful verifications")
                } else if matches!(result, Err(ControlError::Desktop(DesktopError::Cancelled))) {
                    Some("Desktop action cancelled")
                } else {
                    None
                };
                if let Some(reason) = halt {
                    self.finalize_active_step(&result);
                    if matches!(result, Ok(ResultMsg::AppliedUnverified { .. } | ResultMsg::Verified(Evidence { verdict: Verdict::Uncertain { .. }, .. }))) {
                        self.record_outcome(CommandOutcome::AppliedUnverified);
                    }
                    self.pause_with_error(reason).await;
                } else if result.is_err() && let Err(error) = self.desktop.release_all_inputs().await {
                    self.pause_with_error(error).await;
                }
                let result = match result {
                    Err(ControlError::Desktop(DesktopError::StaleObservation(_))) => {
                        Ok(self.nack("Stale observation"))
                    }
                    result => result,
                };
                self.finish_step(reply, approval, result);
            }
            Completion::Observed(reply, result) => {
                let _ = reply.send(result);
            }
            Completion::Annotated(reply, result, receipt) => {
                let result = result.map(|shapes| {
                    self.shapes = shapes;
                    self.status.scene_revision += 1;
                    receipt.unwrap_or_else(|| self.ack())
                });
                self.finish_step(reply, None, result);
            }
        }
    }

    fn context(&self, cancellation_token: CancellationToken) -> Ctx {
        Ctx {
            budget: self.budget.clone(),
            memory: self.config.memory.clone(),
            execution_mode: self.config.execution_mode,
            command_origin: None,
            session_id: self.status.session_id.clone(),
            generation_id: self.status.generation_id,
            deadline: Instant::now() + self.config.model_timeout,
            cancellation_token,
        }
    }

    fn client_id(&self) -> Option<u64> {
        self.client_observation
            .as_ref()
            .map(|frame| frame.observation_id)
    }

    fn local_observation_id(&self) -> Option<u64> {
        self.client_id().or(self.status.observation_id)
    }

    fn client_work(&self) -> Work {
        Work {
            client_frame: true,
            last: self.client_observation.clone(),
            ..self.work()
        }
    }

    fn work_for(&self, reply: &Destination) -> Work {
        if reply.caller.is_some()
            && (self.client_observation.is_some()
                || self.progress.awaiting_capture()
                || self
                    .last
                    .as_ref()
                    .is_some_and(|frame| Some(frame.observation_id) != self.status.observation_id))
        {
            Work {
                capture_request: self.target_capture(reply),
                ..self.client_work()
            }
        } else {
            self.work()
        }
    }

    fn work(&self) -> Work {
        Work {
            ctx: self.context(self.token.child_token()),
            pacing: self.config.pacing,
            post_action: PostAction::Automatic,
            entry: None,
            verify: self.models.verify.clone(),
            motor: self.models.motor.clone(),
            decider: self.models.decider.clone(),
            decider_calls_saved: 0,
            continuous: self.models.capabilities.continuous_motor,
            marker: None,
            location: None,
            desktop: self.desktop.clone(),
            overlay: self.overlay.clone(),
            capture_request: self.capture_request.clone(),
            client_frame: false,
            last: self.last.clone(),
        }
    }

    fn ack(&self) -> ResultMsg {
        let now = Instant::now();
        work::executed(
            Receipt {
                observation_id: self.status.observation_id.unwrap_or_default(),
                started_at: now,
                completed_at: now,
            },
            None,
        )
    }

    fn nack(&self, reason: &str) -> ResultMsg {
        ResultMsg::Nack {
            reason: reason.into(),
            current_generation: self.status.generation_id,
            current_revision: self.status.scene_revision,
        }
    }

    fn reject(
        &self,
        envelope: &Envelope,
        update: &Update,
        from_brain: bool,
    ) -> Option<Result<ResultMsg, ControlError>> {
        let status = &self.status;
        if envelope.session_id != status.session_id
            || envelope.generation_id != status.generation_id
        {
            return Some(Ok(self.nack("Stale session or generation")));
        }
        if envelope.scene_revision != status.scene_revision
            || matches!(update, Update::SceneDelta { base_revision, .. } if *base_revision != status.scene_revision)
        {
            return Some(Ok(self.nack("Stale scene revision")));
        }
        // Confirmation captures a fresh frame; multi-step blocks can also advance
        // observations after step one. Cancellation still matches the command's
        // starting frame for the active tool.
        let cancels_reviewed = matches!(update, Update::Cancelled(_))
            && self
                .active_command
                .as_ref()
                .is_some_and(|tool| tool.command_id == envelope.command_id)
            && (envelope.observation_id == self.review_observation
                || self
                    .block
                    .as_ref()
                    .is_some_and(|block| block.observation_id() == envelope.observation_id));
        let expected = if from_brain && let Some(dialogue) = &self.dialogue {
            self.last.as_ref().and_then(|frame| {
                dialogue
                    .frames
                    .visible_id(frame.observation_id, status.scene_revision)
            })
        } else {
            self.local_observation_id()
        };
        let stale = match envelope.observation_id {
            Some(id) => Some(id) != expected && !cancels_reviewed,
            None => from_brain && admission::uses_frame_coordinates(update),
        };
        if stale {
            return Some(Ok(self.nack("Stale observation")));
        }
        if blocked(status.state) && !matches!(update, Update::Ready(Action::Stop)) {
            return Some(Err(ControlError::Blocked(status.state)));
        }
        None
    }

    fn input_error(&self, update: &Update) -> Option<ControlError> {
        if self
            .config
            .execution_mode
            .is_stricter_than(ExecutionMode::StepConfirm)
        {
            return None;
        }
        if effect(update) != Effect::DesktopInput {
            return None;
        }
        let caps = self.desktop.capabilities();
        if !caps.input_injection {
            return Some(
                DesktopError::Unavailable(
                    "Input control is not available on this desktop. It can be observed only"
                        .into(),
                )
                .into(),
            );
        }
        self.require_monitor().err()
    }

    fn still_enabled(&self) -> bool {
        !matches!(
            self.command_origin,
            Some(
                CommandOrigin::Mcp
                    | CommandOrigin::Acp
                    | CommandOrigin::ProvisionalSpeech
                    | CommandOrigin::Model
            )
        ) && self
            .config
            .screenshots
            .dir
            .as_ref()
            .is_some_and(|d| !d.as_os_str().is_empty())
            && self.desktop.capabilities().capture
            && self.overlay.is_visible_surface()
            && match self.config.execution_mode {
                ExecutionMode::Standard => true,
                ExecutionMode::StepConfirm => {
                    self.overlay.supports_confirmation() && self.intervention_available()
                }
                ExecutionMode::DryRun | ExecutionMode::Guide => false,
            }
    }

    async fn submit(&mut self, envelope: Envelope, update: Update, mut reply: Destination) {
        reply.still = ControlValidation::still_request(&update);
        let from_brain = reply.caller.is_none() && !self.instant_turn && self.dialogue.is_some();
        if let Some(rejected) = self.reject(&envelope, &update, from_brain) {
            self.respond(reply, rejected);
            return;
        }
        let still = matches!(update, Update::StillExport)
            && from_brain
            && reply.tool.is_some()
            && self
                .dialogue
                .as_ref()
                .is_some_and(|brain| brain.connected() && !brain.dormant && brain.still_enabled)
            && self.turn.as_ref().is_some_and(|turn| !turn.still_requested)
            && self.still_enabled()
            && self.permits(&reply.origin);
        if !still && let Err(error) = ControlValidation::update(&update) {
            if from_brain && matches!(update, Update::StillExport) && reply.tool.is_some() {
                self.still_notice = Some((StillExportNotice::Unavailable, Instant::now()));
            }
            let result = match error {
                ControlError::InvalidRequest(reason) if reply.tool.is_some() => {
                    Ok(ResultMsg::Failed(reason))
                }
                other => Err(other),
            };
            self.respond(reply, result);
            return;
        }
        if matches!(update, Update::Block(_))
            && (!self.config.action_block_enabled
                || self.config.execution_mode == ExecutionMode::Guide)
        {
            self.respond(
                reply,
                Ok(ResultMsg::Failed("Action blocks are disabled".into())),
            );
            return;
        }
        if !self.desktop.capabilities().capture
            && !matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_))
        {
            self.respond(
                reply,
                Err(DesktopError::Unavailable("No display connected".into()).into()),
            );
            return;
        }
        // A capture-only desktop can be watched but not driven. This runs before
        // anything is proposed for review or handed to a motor or the launcher,
        // so no route to the desktop is left open, semantic actions included.
        if let Some(error) = self.input_error(&update) {
            self.respond(reply, Err(error));
            return;
        }
        if reply.caller.is_some()
            && reply.grant.is_none()
            && effect(&update) != Effect::ReadOnly
            && let Some(holder) = self.authority.current_owner()
        {
            self.respond(reply, Err(ControlError::Busy(holder)));
            return;
        }
        if matches!(self.input_use, InputUse::Pointing(_)) {
            self.retire_pointing();
            if !matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_))
                && let Err(error) = self.paint_pointing().await
            {
                self.respond(reply, Err(error.into()));
                return;
            }
        }
        self.status.next_seq += 1;
        if matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_)) {
            let state = if matches!(update, Update::Cancelled(_)) {
                Paused
            } else {
                Terminated
            };
            let result = self.interrupt(state).await.map(|_| self.ack());
            self.respond(reply, result);
            return;
        }
        if reply.caller.is_some() && !matches!(update, Update::Begin(_) | Update::Delta(_)) {
            self.begin_turn();
        }
        if effect(&update) == Effect::ReadOnly {
            self.execute(update, reply, None);
            return;
        }
        let update = if let Update::Block(block) = update {
            let block_obs = envelope
                .observation_id
                .or_else(|| self.local_observation_id());
            let (run, first) = block::BlockRun::start(block, block_obs);
            self.block = Some(run);
            first
        } else {
            update
        };
        self.admit(update, reply);
    }

    fn finish_step(
        &mut self,
        reply: Destination,
        approval: Option<ReviewApproval>,
        mut result: Result<ResultMsg, ControlError>,
    ) {
        self.finalize_active_step(&result);
        if self.block.is_none() {
            self.flush_dry_run_steps(&result);
        }
        if let Some(mut run) = self.block.take() {
            if matches!(
                result,
                Ok(ResultMsg::AppliedUnverified { .. }
                    | ResultMsg::Verified(Evidence {
                        verdict: Verdict::Uncertain { .. },
                        ..
                    }))
            ) {
                self.record_outcome(CommandOutcome::AppliedUnverified);
            }
            match run.advance(result, self.status.state) {
                std::ops::ControlFlow::Continue(next) => {
                    self.block = Some(run);
                    self.admit(next, reply);
                    return;
                }
                std::ops::ControlFlow::Break(message) => {
                    result = Ok(message);
                    self.flush_dry_run_steps(&result);
                }
            }
        }
        if let Some(approval) = approval {
            self.finish_review(approval, Some(reply), result);
        } else {
            self.respond(reply, result);
        }
    }

    fn admit(&mut self, mut update: Update, reply: Destination) {
        if !self.permits(&reply.origin) {
            self.finish_step(reply, None, Ok(self.nack("Execution authority expired")));
            return;
        }
        if matches!(update, Update::StillExport) {
            if !reply.still
                || reply.caller.is_some()
                || reply.tool.is_none()
                || !self.still_enabled()
                || self
                    .turn
                    .as_mut()
                    .is_none_or(|turn| std::mem::replace(&mut turn.still_requested, true))
            {
                self.finish_step(
                    reply,
                    None,
                    Ok(ResultMsg::Failed(STILL_EXPORT_UNAVAILABLE.into())),
                );
            } else if self.config.execution_mode == ExecutionMode::StepConfirm {
                self.propose(update, reply, self.status.next_seq - 1, None);
            } else {
                self.execute(update, reply, None);
            }
            return;
        }
        ControlValidation::normalize(&mut update);
        self.active_command = reply.active_tool();
        let admission = admission::SafetyAdmission {
            review_id: self.status.next_seq - 1,
            repeated: reply.tool.is_some()
                && effect(&update) == Effect::DesktopInput
                && self.repeats.blocks(&update),
            visual_context: self.last.is_none()
                || self.dialogue.is_some()
                || self.client_observation.is_some(),
        };
        let mut work = self.work_for(&reply);
        let outstanding = self.progress.awaiting_capture();
        self.job = Some(Box::pin(async move {
            let mut result = admission.decide(&update, &mut work).await;
            // Settle the previous deferred comparison against this action's
            // pre-frame. Its post-frame must count only toward the current input.
            if outstanding
                && matches!(result, Ok(AdmissionDecision::Allow))
                && let Err(error) = work.before().await
            {
                result = Err(error);
            }
            (work, Completion::Admitted(reply, update, result))
        }));
    }

    fn execute(
        &mut self,
        update: Update,
        mut reply: Destination,
        review: Option<(ReviewApproval, ResolvedAction, Option<TextEntryEvidence>)>,
    ) {
        let (mut approval, pin, entry) = match review {
            Some((approval, pin, entry)) => (Some(approval), Some(pin), entry),
            None => (None, None, None),
        };
        if !self.permits(&reply.origin) {
            self.finish_step(
                reply,
                approval,
                Ok(self.nack("Execution authority expired")),
            );
            return;
        }
        if let Some(error) = self.input_error(&update) {
            self.finish_step(reply, approval, Err(error));
            return;
        }
        let entering = self.status.state != Running;
        self.status.state = Running;
        if effect(&update) == Effect::StillExport {
            let original = approval.as_mut().and_then(|a| a.still_source.take());
            if !self.still_enabled()
                || self.dialogue.as_ref().is_none_or(|d| !d.connected())
                || (self.config.execution_mode == ExecutionMode::StepConfirm && original.is_none())
            {
                self.still_notice = Some((StillExportNotice::Unavailable, Instant::now()));
                self.finish_step(
                    reply,
                    approval,
                    Ok(ResultMsg::Failed(STILL_EXPORT_UNAVAILABLE.into())),
                );
                return;
            }
            let work = self.work();
            let settings = self.config.screenshots.clone();
            self.still_notice = Some((StillExportNotice::Saving, Instant::now()));
            let scene = self.scene();
            let context = self.hud_context();
            self.active_command = reply.active_tool();
            self.job = Some(Box::pin(async move {
                let result = work.export_still(settings, original, scene, context).await;
                (
                    work,
                    Completion::Submitted(reply, approval, None, Ok(result)),
                )
            }));
            return;
        }
        let acts = effect(&update) == Effect::DesktopInput;
        if acts {
            self.input_use = InputUse::Actuating;
        }
        if let Some(changes) = canvas::changes(&update) {
            self.annotate(reply, changes, None);
            return;
        }
        if !matches!(update, Update::Begin(_) | Update::Delta(_)) {
            self.active_step = Step::new(&update, approval.is_some());
        }
        let mut work = self.work_for(&reply);
        let instant = self.instant_turn;
        // The next review capture can also measure a local key/text action.
        // Always refresh immediately when this input could trigger the halt.
        work.post_action = reply.options.post_action;
        work.entry = entry;
        let managed = work.post_action == PostAction::ClientManaged;
        let defer = self.progress.can_defer()
            && !reply.options.return_observation
            && (managed
                || (approval.is_some()
                    && reply.tool.is_none()
                    && matches!(update, Update::Ready(Action::Key { .. } | Action::Text(_)))));
        let presentation = (entering || instant).then(|| (self.scene(), self.hud_context()));
        let cues = self.feedback();
        let fragment = matches!(update, Update::Begin(_) | Update::Delta(_));
        let ack = self.ack();
        self.active_command = reply.active_tool();
        self.job = Some(Box::pin(async move {
            let mut progress = None;
            let result = async {
                if let Some((scene, context)) = presentation {
                    work.wait(work.overlay.present_hud(scene, context)).await?;
                }
                if fragment {
                    return Ok(ack);
                }
                let raw_desktop = work.desktop.clone();
                ActionFeedback::attach(&mut work, cues.clone());
                let is_move = matches!(update, Update::Ready(Action::Move { .. }));
                let waits = matches!(update, Update::Ready(Action::Wait(_)));
                let mut before = if acts {
                    Some(work.before().await?)
                } else {
                    None
                };
                let result = work
                    .execute(update, instant, pin.as_ref(), before.as_mut())
                    .await?;
                if instant {
                    work.last = None;
                    return Ok(result);
                }
                if waits
                    && reply.tool.is_some()
                    && let ResultMsg::Executed { receipt, .. } = result
                    && let Err(failure) = work.after(receipt).await
                {
                    return Ok(failure);
                }
                if let Some(before) = before {
                    if defer && matches!(result, ResultMsg::Executed { .. }) {
                        progress = Some(gate::ActionProgress::AwaitingCapture {is_move, before:Box::new(before)});
                        work.last = None;
                        return Ok(result);
                    }
                    if reply.tool.is_none() {
                        work.desktop = raw_desktop;
                    }
                    let already_refreshed = reply.tool.is_none()
                        && work.continuous
                        && matches!(result, ResultMsg::Executed { receipt, .. } if work.last.as_ref().is_some_and(
                            |after| after.observation_id != before.observation_id
                                && (!reply.options.return_observation || after.captured_at >= receipt.completed_at)
                        ));
                    // Verified actions already captured their post-action observation.
                    if !already_refreshed
                        && let ResultMsg::Executed { receipt, .. } = result
                        && let Err(failure) = work.after(receipt).await
                    {
                        // A missing compulsory sample cannot buy another action.
                        progress = Some(gate::ActionProgress::Compared(false));
                        return Ok(failure);
                    }
                    if matches!(
                        result,
                        ResultMsg::Executed { .. }
                            | ResultMsg::Verified(_)
                            | ResultMsg::AppliedUnverified { .. }
                    ) && let Some(after) = &work.last
                        && before.observation_id != after.observation_id
                    {
                        if reply.options.return_observation && reply.caller.is_some() {
                            reply.post_frame = Some(Box::new(after.clone()));
                        }
                        let made_progress = gate::progressed_for(is_move, &before, after);
                        progress = Some(gate::ActionProgress::Compared(made_progress));
                    }
                }
                Ok(result)
            }
            .await;
            if !fragment {
                cues.send(HudCueKind::ActionFinished);
            }
            (
                work,
                Completion::Submitted(reply, approval, progress, result),
            )
        }));
    }

    fn annotate(
        &mut self,
        reply: Destination,
        changes: Vec<OverlayShape>,
        receipt: Option<ResultMsg>,
    ) {
        let mut scene = self.scene();
        let context = self.hud_context();
        scene.revision += 1;
        if changes.is_empty() {
            scene.shapes.clear();
        }
        scene.shapes.extend(changes);
        let mut work = self.work_for(&reply);
        self.active_command = reply.active_tool();
        self.job = Some(Box::pin(async move {
            let result = async {
                if !scene.shapes.is_empty() {
                    scene.bounds = work.before().await?.bounds;
                }
                work.wait(work.overlay.present_hud(scene.clone(), context))
                    .await?;
                Ok(scene.shapes)
            }
            .await;
            (work, Completion::Annotated(reply, result, receipt))
        }));
    }
}
