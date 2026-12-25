//! A Brain stream stays open across tool calls. Both the initiating Brain and
//! a local confirmer can receive the final outcome of a reviewed action.
use futures::{FutureExt, stream};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    task::Poll,
};
use tokio::sync::Notify;

use super::*;
use crate::frame::TransmittedObservations;
use crate::models::{
    AddressabilityVerdict, OutputId, PlaybackKey, SPEECH_STOP, TurnAuthority,
    brain::{self, PromptEpoch, history::SessionMemory},
};

const DEFERRED_LIMIT: usize = 256;
const MAX_QUEUED_UPDATES: usize = 8;
const MAX_TOTAL_QUEUED: usize = 32;
const MAX_PENDING_FEEDBACK: usize = 64;
const MAX_PENDING_AUDIO: usize = 64;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ToolCall {
    pub command_id: String,
    pub origin: ProposalOrigin,
}

pub(super) struct Destination {
    pub origin: ProposalOrigin,
    pub caller: Option<Reply<Submission>>,
    pub options: SubmitOptions,
    pub still: bool,
    pub post_frame: Option<Box<Observation>>,
    pub tool: Option<String>,
    pub grant: Option<GrantLease>,
    pub command_reply: Option<Reply<()>>,
    pub queued: Duration,
}

impl Destination {
    pub(super) fn new(origin: ProposalOrigin) -> Self {
        Self {
            origin,
            caller: None,
            options: SubmitOptions::default(),
            still: false,
            post_frame: None,
            tool: None,
            grant: None,
            command_reply: None,
            queued: Duration::ZERO,
        }
    }

    pub(super) fn active_tool(&self) -> Option<ToolCall> {
        self.tool.as_ref().map(|id| ToolCall {
            command_id: id.clone(),
            origin: self.origin.clone(),
        })
    }
}

pub(super) enum VoiceInput {
    Raw(Option<Result<SpeechEvent, ModelError>>),
    Decided {
        origin: ProposalOrigin,
        text: String,
        accepted: bool,
    },
}

pub(super) enum TurnWork {
    Dialogue(Result<BrainStep, String>),
    Playback(Result<(), AudioError>),
    Job(Box<Work>, Completion),
    Speech(VoiceInput),
}

pub(super) async fn next_work(
    dialogue: &mut Option<Dialogue>,
    playback: &mut Option<BoxFuture<'static, Result<(), AudioError>>>,
    job: &mut Option<Job>,
    speech: &mut Option<Microphone>,
    has_pending: bool,
    state: SessionState,
) -> TurnWork {
    let has_job = job.is_some();
    let busy = has_job || playback.is_some() || has_pending;
    let has_dialogue = dialogue.is_some();
    let (speech_ready, audio_sink) = {
        let active = dialogue.as_ref().filter(|brain| !brain.dormant);
        // Allow onset during a client capture, but keep PCM queued while
        // the waking prompt captures its own first frame.
        let ready = speech.is_some()
            && (has_pending
                || !has_job
                || active.is_some()
                || (has_dialogue && state == Listening));
        (
            ready,
            active
                .filter(|_| playback.is_some() && ready && !has_pending)
                .map(|brain| brain.input.clone()),
        )
    };
    let poll_dialogue = async {
        dialogue
            .as_mut()
            .unwrap()
            .next_event(has_job, has_pending, busy)
            .await
    };
    let poll_speech = async {
        let mic = speech.as_mut().unwrap();
        if has_pending {
            // A pending addressability request must never delay a local stop.
            mic.check = None;
        }
        mic.next_event(audio_sink).await
    };
    if busy {
        tokio::select! {
            biased;
            // Urgent withdrawals and errors must preempt busy work.
            event = poll_dialogue, if has_dialogue => TurnWork::Dialogue(event),
            result = async { playback.as_mut().unwrap().await }, if playback.is_some() => {
                TurnWork::Playback(result)
            }
            (work, completion) = async { job.as_mut().unwrap().await }, if job.is_some() => {
                TurnWork::Job(Box::new(work), completion)
            }
            event = poll_speech, if speech_ready => TurnWork::Speech(event),
        }
    } else {
        tokio::select! {
            biased;
            // While idle, queued user speech wins over an ordinary Brain completion.
            event = poll_speech, if speech_ready => TurnWork::Speech(event),
            event = poll_dialogue, if has_dialogue => TurnWork::Dialogue(event),
        }
    }
}

pub(super) enum BrainStep {
    Cancelled,
    Event(BrainEvent, ProposalOrigin),
    // Reserve the rejected call's place in the ordered response stream.
    Reject(Envelope, ProposalOrigin, bool),
}

impl BrainStep {
    fn envelope(&self) -> Option<(&Envelope, u64)> {
        match self {
            Self::Event(BrainEvent::Update { envelope, .. }, origin)
            | Self::Reject(envelope, origin, _) => Some((envelope, origin.turn_id)),
            _ => None,
        }
    }
}

struct Playing {
    turn: u64,
    key: PlaybackKey,
    submitted: usize,
}

pub(super) struct Dialogue {
    playing: Option<Playing>,
    pub(super) frames: TransmittedObservations,
    pub(super) epoch: Option<PromptEpoch>,
    memory_reload: Option<Arc<crate::config::EpochSnapshot>>,
    events: stream::Peekable<stream::Fuse<Output<BrainEvent>>>,
    deferred: VecDeque<BrainStep>,
    pending_feedback: VecDeque<BrainInput>,
    unread_feedback: Arc<AtomicUsize>,
    feedback_drained: Arc<Notify>,
    pending_audio: VecDeque<Vec<i16>>,
    finishing: u64,
    eof: bool,
    stream_generation: u64,
    opening_generation: u64,
    authority: TurnAuthority,
    execution_epoch: ExecutionEpoch,
    pub deadline: Option<Instant>,
    pub dormant: bool,
    pub still_enabled: bool,
    pub input: mpsc::Sender<BrainInput>,
    _cancel: tokio_util::sync::DropGuard,
}

impl Dialogue {
    fn flush_memory(&mut self) {
        if let Some(epoch) = self.epoch
            && let Some(replacement) = self.memory_reload.take()
        {
            let rotation = crate::models::brain::EpochRotation {
                connection_id: epoch.connection_id,
                prompt_epoch: epoch.prompt_epoch,
                reason: crate::models::brain::history::EpochRotationReason::MemoryReloaded,
            };
            self.pending_feedback.push_back(BrainInput::FlushEpoch {
                rotation,
                replacement,
            });
            self.flush_input();
        }
    }

    fn origin(&self) -> ProposalOrigin {
        ProposalOrigin {
            epoch: self.execution_epoch,
            session_id: self.authority.session_id.clone(),
            generation_id: self.authority.generation_id,
            turn_id: self.authority.turn_id,
        }
    }

    fn bind_turn(&self, envelope: &mut Envelope, status: &ControlStatus) {
        // The stream keeps its opening Ctx across interruptions. Rebind only
        // that stream's updates, retaining any explicit frame/scene checks.
        if (envelope.generation_id == self.stream_generation
            || envelope.generation_id == self.opening_generation)
            && envelope.generation_id != status.generation_id
        {
            envelope.generation_id = status.generation_id;
            if envelope.observation_id.is_none() && envelope.scene_revision == 0 {
                envelope.scene_revision = status.scene_revision;
            }
        }
    }

    fn defer(&mut self, event: BrainEvent) -> Result<(), String> {
        if self.deferred.len() == DEFERRED_LIMIT {
            // Stopping reads here could hide a withdrawal behind a full queue.
            return Err(ModelError::Protocol(
                "Too many queued events while waiting for the desktop".into(),
            )
            .to_string());
        }
        if let BrainEvent::Update { envelope, update } = &event {
            let waiting = self
                .deferred
                .iter()
                .filter(|entry| entry.envelope().is_some());
            if waiting.clone().count() >= MAX_TOTAL_QUEUED {
                return Err("Too many queued updates".into());
            }
            if waiting
                .filter(|entry| matches!(entry, BrainStep::Event(..)))
                .count()
                >= MAX_QUEUED_UPDATES
            {
                if !matches!(update, Update::Begin(_) | Update::Delta(_)) {
                    self.deferred.push_back(BrainStep::Reject(
                        envelope.clone(),
                        self.origin(),
                        ControlValidation::still_request(update),
                    ));
                }
                return Ok(());
            }
        }
        self.deferred
            .push_back(BrainStep::Event(event, self.origin()));
        Ok(())
    }

    fn prune(&mut self, envelope: &Envelope) -> bool {
        let before = self.deferred.len();
        self.deferred.retain(|entry| {
            !entry.envelope().is_some_and(|(queued, _)| {
                queued.command_id == envelope.command_id
                    && (queued.session_id == envelope.session_id
                        && queued.generation_id == envelope.generation_id
                        && queued.scene_revision == envelope.scene_revision
                        && (queued.observation_id.is_none()
                            || envelope.observation_id.is_none()
                            || queued.observation_id == envelope.observation_id))
            })
        });
        self.deferred.len() < before
    }

    fn advance_finished_turns(&mut self) {
        for _ in 0..std::mem::take(&mut self.finishing) {
            self.authority.advance();
        }
    }

    fn end_stream(&mut self) -> BrainStep {
        self.eof = true;
        self.pending_audio.clear();
        BrainStep::Event(BrainEvent::Finished, self.origin())
    }

    pub async fn next_event(
        &mut self,
        has_job: bool,
        reviewing: bool,
        busy: bool,
    ) -> Result<BrainStep, String> {
        loop {
            let has_deferred_audio = self
                .deferred
                .iter()
                .any(|step| matches!(step, BrainStep::Event(BrainEvent::Audio(_), _)));
            let can_drain = !reviewing
                && ((!has_job && !self.deferred.is_empty())
                    || matches!(
                        self.deferred.front(),
                        Some(BrainStep::Event(BrainEvent::Audio(_), _))
                    ));
            // Give a self-waking transport another poll before dispatching a
            // queued action. A withdrawal may be waiting behind a cooperative yield.
            let incoming = tokio::select! {
                biased;
                event = self.events.next(), if !self.eof => event,
                _ = tokio::task::yield_now(), if can_drain => {
                    if !tokio::task::coop::has_budget_remaining() {
                        continue;
                    }
                    return Ok(self.deferred.pop_front().unwrap());
                }
                else => return std::future::pending().await,
            };
            let Some(event) = incoming else {
                return Ok(self.end_stream());
            };
            let event = match event {
                Ok(event) => event,
                Err(ModelError::Cancelled) => return Ok(BrainStep::Cancelled),
                Err(error) => return Err(error.to_string()),
            };
            if self.dormant {
                match event {
                    BrainEvent::BarrierReady(_)
                    | BrainEvent::EpochStarted { .. }
                    | BrainEvent::FrameDelivery { .. }
                    | BrainEvent::Update {
                        update: Update::Ready(Action::Stop),
                        ..
                    } => {}
                    // No turn owns this call. Retire the adapter with its pending ID.
                    BrainEvent::Update { .. } => return Ok(self.end_stream()),
                    BrainEvent::Finished | BrainEvent::Interrupted => {
                        self.authority.advance();
                        continue;
                    }
                    _ => continue,
                }
            }
            match &event {
                BrainEvent::Interrupted
                | BrainEvent::EpochStarted { .. }
                | BrainEvent::BarrierReady(_)
                | BrainEvent::FrameDelivery { .. }
                | BrainEvent::Update {
                    update: Update::Cancelled(_),
                    ..
                }
                | BrainEvent::Finished
                | BrainEvent::ToolWithdrawn { .. } => {}
                _ => {
                    // Count empty turns too, keeping the old authority until
                    // the next turn starts so late withdrawals still match.
                    self.advance_finished_turns();
                    let defer = match event {
                        BrainEvent::Update {
                            update: Update::Ready(Action::Stop),
                            ..
                        } => reviewing,
                        BrainEvent::Update { .. } | BrainEvent::TextDelta(_) => {
                            busy || !self.deferred.is_empty()
                        }
                        BrainEvent::Audio(_) => reviewing || has_deferred_audio,
                        BrainEvent::Finished
                        | BrainEvent::EpochStarted { .. }
                        | BrainEvent::BarrierReady(_)
                        | BrainEvent::FrameDelivery { .. }
                        | BrainEvent::Interrupted
                        | BrainEvent::ToolWithdrawn { .. } => false,
                    };
                    if defer {
                        self.defer(event)?;
                        continue;
                    }
                }
            }
            return Ok(BrainStep::Event(event, self.origin()));
        }
    }

    pub fn backlogged(&self) -> Option<mpsc::Sender<BrainInput>> {
        (!self.eof && (!self.pending_feedback.is_empty() || !self.pending_audio.is_empty()))
            .then(|| self.input.clone())
    }

    pub fn feedback_wakeup(&self) -> Option<impl Future<Output = ()> + use<>> {
        if self.finishing == 0 || self.feedback_consumed() {
            return None;
        }
        let drained = self.feedback_drained.clone();
        let input = self.input.clone();
        Some(async move {
            tokio::select! {
                _ = drained.notified() => {}
                _ = input.closed() => {}
            }
        })
    }

    pub fn flush_input(&mut self) {
        while let Ok(slot) = self.input.try_reserve() {
            if let Some(item) = self.pending_feedback.pop_front() {
                if feedback(&item) {
                    self.unread_feedback.fetch_add(1, Ordering::Release);
                }
                slot.send(item);
            } else if let Some(pcm) = self.pending_audio.pop_front() {
                slot.send(BrainInput::Audio(pcm));
            } else {
                break;
            }
        }
        if self.input.is_closed() {
            self.pending_feedback.clear();
            self.pending_audio.clear();
        }
    }

    fn send_audio(&mut self, pcm: Vec<i16>) {
        if self.pending_audio.len() == MAX_PENDING_AUDIO {
            self.pending_audio.pop_front();
        }
        self.pending_audio.push_back(pcm);
        self.flush_input();
    }

    fn bind_generation(&mut self, generation: u64) {
        self.authority.generation_id = generation;
        self.opening_generation = generation;
    }

    pub(super) fn connected(&self) -> bool {
        !self.eof && !self.input.is_closed()
    }

    pub(super) fn can_point(&self, observation_id: u64, revision: u64) -> bool {
        self.epoch.is_some()
            && self.connected()
            && !self.dormant
            && self.finishing == 0
            && self.frames.visible_id(observation_id, revision).is_some()
    }

    pub(super) fn enqueue(
        &mut self,
        input: BrainInput,
        latest: Option<&Observation>,
        revision: u64,
    ) {
        // Keep both edges of a short hold, coalescing only queued movement.
        if let BrainInput::Pointing {
            epoch,
            cue,
            scene_revision,
            ..
        } = &input
            && cue.point.is_some()
            && let Some(BrainInput::Pointing {
                epoch: last_epoch,
                cue: last,
                scene_revision: last_revision,
                ..
            }) = self.pending_feedback.back_mut()
            && last_epoch == epoch
            && last_revision == scene_revision
            && last.observation_id == cue.observation_id
            && last.point.is_some()
        {
            *last = *cue;
        } else {
            self.pending_feedback.push_back(input);
        }
        if let Some(observation) = latest {
            self.frames.offer(observation, revision);
            self.pending_feedback.push_back(BrainInput::Observation {
                observation: observation.clone(),
                scene_revision: revision,
            });
        }
        self.flush_input();
    }

    fn feedback_consumed(&self) -> bool {
        !self.connected() || self.unread_feedback.load(Ordering::Acquire) == 0
    }

    fn idle(&self) -> bool {
        self.deferred.is_empty()
            && (!self.connected() || self.pending_feedback.is_empty())
            && self.feedback_consumed()
    }

    // Idle speech has priority. If the previous stream is already finished,
    // apply the onset gate to this PCM instead of sending it to a retiring turn.
    fn finished_now(&mut self) -> bool {
        if self.dormant || !self.idle() {
            return false;
        }
        if self.finishing > 0 {
            return true;
        }
        match std::pin::Pin::new(&mut self.events).peek().now_or_never() {
            Some(None) => self.eof = true,
            Some(Some(Ok(BrainEvent::Finished))) => {
                let _ = self.events.next().now_or_never();
            }
            _ => return false,
        }
        true
    }
}

fn feedback(item: &BrainInput) -> bool {
    matches!(
        item,
        BrainInput::ToolResult { .. }
            | BrainInput::Observation { .. }
            | BrainInput::Pointing { .. }
    )
}

// Strip only the command and its separator. The payload is an original ASR
// slice, including repeated spaces, case, punctuation and trailing whitespace.
fn dictation(text: &str) -> Option<&str> {
    let text = text.trim_start();
    let (verb, rest) = text.split_once(|c: char| c.is_whitespace() || matches!(c, ':' | '：'))?;
    if !["type", "dictate", "输入", "听写"]
        .iter()
        .any(|v| verb.eq_ignore_ascii_case(v))
    {
        return None;
    }
    let rest = if text[verb.len()..].starts_with([':', '：']) {
        rest.strip_prefix(' ').unwrap_or(rest)
    } else {
        rest
    };
    (!rest.is_empty()).then_some(rest)
}

impl ControlHandle {
    /// Preflight attached prompts before borrowing execution authority. The
    /// owner still checks origin, live focus and permissions for local commands.
    pub(crate) fn can_route_prompt(&self, origin: CommandOrigin, text: &str) -> bool {
        !self.brain_disabled
            || (origin.can_remember() && RememberIntent::parse(text).is_some())
            || (origin == CommandOrigin::CommittedSpeech && dictation(text).is_some())
            || instant::parse(text).is_some()
            || browser_candidate(text)
    }
}

// Only these local phrases need foreground evidence before we know whether
// a Brain is required. The actual shortcut still comes from parse_browser.
fn browser_candidate(text: &str) -> bool {
    if text.trim().chars().count() > 80 {
        return false;
    }
    let phrase = text
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let phrase = phrase.trim_end_matches(['.', '!', '。', '！']);
    matches!(phrase, "next tab" | "下一个标签页")
        || matches!(phrase, "previous tab" | "prev tab" | "上一个标签页")
        || matches!(phrase, "select all" | "全选")
        || matches!(phrase, "reload" | "refresh" | "刷新" | "刷新页面")
        || matches!(phrase, "back" | "go back" | "后退" | "返回上一页")
        || matches!(phrase, "forward" | "go forward" | "前进")
        || matches!(phrase, "find" | "查找" | "页内查找")
}

struct RememberIntent<'a>(&'a str);

impl<'a> RememberIntent<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let mut parts = text
            .trim_start()
            .splitn(2, |c: char| c.is_whitespace() || c == ':');
        parts
            .next()?
            .trim_start_matches('/')
            .eq_ignore_ascii_case("remember")
            .then(|| Self(parts.next().unwrap_or_default().trim()))
    }

    async fn persist(
        &self,
        origin: CommandOrigin,
        config: &crate::config::MemoryConfig,
    ) -> Result<crate::config::MemorySnapshot, ControlError> {
        if !origin.can_remember() || !config.enabled || self.0.is_empty() {
            return Err(ControlError::InvalidRequest(
                "Remember requires enabled memory and explicit local text".into(),
            ));
        }
        let profile = config.profile.clone();
        let note = self.0.to_owned();
        tokio::task::spawn_blocking(move || {
            let root = crate::config::default_config_dir().ok_or(std::io::ErrorKind::NotFound)?;
            let store = crate::config::MemoryStore::new(root, &profile)?;
            let mut snapshot = store.load()?;
            if !snapshot.text.is_empty() && !snapshot.text.ends_with('\n') {
                snapshot.text.push('\n');
            }
            snapshot.text.push_str(&note);
            store.replace(snapshot.revision, &snapshot.text)
        })
        .await
        .map_err(|_| ControlError::InvalidRequest("Memory writer unavailable".into()))?
        .map_err(|e| ControlError::InvalidRequest(e.to_string()))
    }
}

fn addressed<'a>(config: &ControlConfig, text: &'a str) -> Option<&'a str> {
    if !config.wake_enabled {
        return Some(text);
    }
    let text = text.trim_start();
    let separator = |c: char| c.is_whitespace() || ",:，：!！".contains(c);
    config
        .wake_words
        .iter()
        .map(|w| w.trim())
        .filter(|w| !w.is_empty())
        .filter_map(|word| {
            let prefix = text.get(..word.len())?;
            let rest = &text[word.len()..];
            (prefix.eq_ignore_ascii_case(word)
                && (!word.is_ascii() || rest.starts_with(separator) || rest.is_empty()))
            .then(|| rest.trim_start_matches(separator))
        })
        .min_by_key(|s| s.len())
}

pub(super) struct Microphone {
    // One recognizer may outlive a turn. Never rebind a late ASR final to
    // the generation that replaced its onset.
    started_in: Option<u64>,
    check: Option<BoxFuture<'static, VoiceInput>>,
    recent: SessionMemory,
    stop: mpsc::Receiver<Result<SpeechEvent, ModelError>>,
    pub events: Output<SpeechEvent>,
    onset: SpeechOnset,
    _cancel: tokio_util::sync::DropGuard,
}

impl Microphone {
    pub(super) async fn next_event(
        &mut self,
        audio_sink: Option<mpsc::Sender<BrainInput>>,
    ) -> VoiceInput {
        tokio::select! {
            biased;
            Some(cue) = self.stop.recv() => VoiceInput::Raw(Some(cue)),
            event = async {
                if let Some(input) = audio_sink {
                    // Leave room for the outstanding tool result and its frame.
                    // A closed Brain channel is not microphone EOF.
                    let _ = input.reserve_many(3).await;
                }
                if let Some(check) = &mut self.check {
                    let decided = check.await;
                    self.check = None;
                    return decided;
                }
                VoiceInput::Raw(self.events.next().await)
            } => event,
        }
    }
}

impl Owner {
    pub(super) fn has_work(&self) -> bool {
        self.dialogue.is_some()
            || self.job.is_some()
            || self.playback.is_some()
            || self.speech.is_some()
    }

    fn deferred_withdrawn(&mut self) {
        if !self.command_acted {
            self.record_outcome(CommandOutcome::Cancelled);
        }
    }

    pub(super) fn apply_memory_snapshot(&mut self, snapshot: crate::config::MemorySnapshot) {
        if let Some(brain) = &mut self.dialogue {
            brain.memory_reload = Some(Arc::new(crate::config::EpochSnapshot {
                execution_mode: self.config.execution_mode,
                anchors: Default::default(),
                summary: self
                    .speech
                    .as_ref()
                    .map(|mic| mic.recent.summary())
                    .unwrap_or_default(),
                memory: Some(snapshot),
            }));
            brain.flush_memory();
        } else {
            self.pending_memory = Some(snapshot);
        }
    }

    pub(super) async fn command(
        &mut self,
        origin: CommandOrigin,
        text: String,
        reply: Option<CommandReply>,
    ) {
        let instant = if origin == CommandOrigin::CommittedSpeech
            && let Some(literal) = dictation(&text)
        {
            Some(Update::Ready(Action::Text(literal.into())))
        } else {
            self.desktop
                .capabilities()
                .capture
                .then(|| instant::parse(&text))
                .flatten()
        };
        self.admit_command(origin, text, reply, instant).await;
    }

    pub(super) fn reject_command(&self, reply: Option<CommandReply>, error: ControlError) {
        if let Some(reply) = reply {
            reply.reject(error);
        } else {
            self.report_error(error);
        }
    }

    pub(super) async fn admit_command(
        &mut self,
        origin: CommandOrigin,
        text: String,
        reply: Option<CommandReply>,
        instant: Option<Update>,
    ) {
        let external_voice_grant = origin == CommandOrigin::CommittedSpeech
            && reply.is_some()
            && self.voice_grant.is_none()
            && self.authority.current_owner() == Some(GrantOwner::Voice);
        let error = if blocked(self.status.state) || !self.authority.is_active() {
            Some(ControlError::Blocked(self.status.state))
        } else if origin == CommandOrigin::CommittedSpeech
            && self.voice_grant.is_none()
            && !external_voice_grant
            && let Some(holder) = self.authority.current_owner()
        {
            Some(ControlError::Busy(holder))
        } else if !origin.can_remember() && gate::local_command(&text) {
            Some(ControlError::InvalidRequest(
                "Local command requires trusted input".into(),
            ))
        } else if text.trim().is_empty() {
            Some(ControlError::InvalidRequest("Empty command".into()))
        } else {
            instant.as_ref().and_then(|update| self.input_error(update))
        };
        if let Some(error) = error {
            if let Some(reply) = reply {
                reply.reject(error);
            }
            return;
        }
        if let Some(intent) = RememberIntent::parse(&text) {
            let temporary = origin == CommandOrigin::CommittedSpeech
                && self.voice_grant.is_none()
                && !external_voice_grant;
            if temporary && let Err(error) = self.acquire_voice_grant() {
                if let Some(reply) = reply {
                    reply.reject(error);
                }
                return;
            }
            let result = intent.persist(origin, &self.config.memory).await;
            if temporary {
                self.release_voice_grant();
            }
            match result {
                Ok(snapshot) => {
                    self.apply_memory_snapshot(snapshot);
                    self.overlay
                        .set_companion_outcome(CommandOutcome::Completed);
                    match reply {
                        Some(CommandReply::Accepted(tx)) => {
                            let _ = tx.send(Ok(()));
                        }
                        Some(CommandReply::Terminal(tx)) => {
                            let _ = tx.send(Ok(CommandOutcome::Completed));
                        }
                        None => {}
                    }
                }
                Err(error) => self.reject_command(reply, error),
            }
            return;
        }
        if instant.is_none() && brain::is_disabled(&self.models.brain) {
            let caps = self.desktop.capabilities();
            if caps.capture
                && caps.input_injection
                && self.browser_check.is_none()
                && browser_candidate(&text)
            {
                // A shortcut needs live focus. Keep the check cancellable and
                // leave the client's observation and current Turn untouched.
                let work = self.work();
                let request = self.config.capture.clone();
                self.browser_check = Some(Box::pin(async move {
                    let shortcut = work
                        .wait(work.desktop.observe_passive(request))
                        .await
                        .and_then(|frame| {
                            instant::parse_browser(&text, frame.active_window.as_ref())
                                .ok_or_else(|| brain::no_brain_selected().into())
                        });
                    (origin, text, reply, shortcut)
                }));
            } else {
                self.reject_command(reply, brain::no_brain_selected().into());
            }
            return;
        }
        let mut mic = self.speech.take();
        if let Some(microphone) = &mut mic {
            microphone.onset = SpeechOnset::default();
            microphone.check = None;
        }
        if matches!(self.status.state, Ready | Listening)
            && self.job.is_none()
            && self.dialogue.as_ref().is_some_and(|brain| brain.dormant)
        {
            self.partial(String::new());
            self.repeats.reset();
            self.progress = gate::ProgressGuard::default();
            self.status.state = Running;
        } else if let Err(error) = self.interrupt(Running).await {
            if let Some(reply) = reply {
                reply.reject(error);
            }
            return;
        }
        if origin == CommandOrigin::CommittedSpeech
            && !external_voice_grant
            && let Err(error) = self.acquire_voice_grant()
        {
            if let Some(reply) = reply {
                reply.reject(error);
            }
            return;
        }
        self.begin_turn();
        self.command_origin = Some(origin);
        self.command_acted = false;
        let reply = match reply {
            Some(CommandReply::Accepted(tx)) => Some(tx),
            Some(CommandReply::Terminal(tx)) => {
                self.terminal = Some((tx, CommandOutcome::Completed));
                None
            }
            None => None,
        };
        self.speech = mic;
        if self.speech.is_none() {
            self.listen();
        }
        let Some(update) = instant else {
            self.prepare_brain(BrainInput::Text(text), reply);
            return;
        };
        self.set_hud_prompt(&text);
        self.hud_command = Some(Arc::from(text));
        self.submit_instant(update, reply).await;
    }

    pub(super) async fn submit_instant(&mut self, update: Update, reply: Option<Reply<()>>) {
        self.instant_turn = true;
        self.submit(
            Envelope {
                session_id: self.status.session_id.clone(),
                generation_id: self.status.generation_id,
                seq: self.status.next_seq,
                command_id: format!("instant-{}", self.status.next_seq),
                observation_id: self.local_observation_id(),
                scene_revision: self.status.scene_revision,
            },
            update,
            Destination {
                command_reply: reply,
                ..Destination::new(self.proposal_origin())
            },
        )
        .await;
    }

    pub(super) fn prepare_brain(&mut self, input: BrainInput, reply: Option<Reply<()>>) {
        if let BrainInput::Text(text) = &input {
            self.set_hud_prompt(text);
        }
        self.hud_command = match &input {
            BrainInput::Text(text) => Some(Arc::from(text.as_str())),
            _ => None,
        };
        let mut work = self.work();
        let request = self.config.capture.clone();
        let scene = self.scene();
        let context = self.hud_context();
        let cues = self.feedback();
        self.active_command = None;
        let origin = self.proposal_origin();
        self.job = Some(Box::pin(async move {
            let result = async {
                work.wait(work.overlay.present_hud(scene, context)).await?;
                cues.send(HudCueKind::Phase(HudPhase::Thinking));
                if work.desktop.capabilities().capture {
                    work.capture(request).await?;
                }
                Ok(input)
            }
            .await;
            (work, Completion::Prompt(origin, reply, result))
        }));
    }

    fn stream_context(&self, deadline: Instant) -> Ctx {
        let mut ctx = self.context(CancellationToken::new());
        if self.models.capabilities.brain_audio_input || self.config.memory.enabled {
            // The transport takes a fixed Instant. For retained streams only the
            // owner can enforce the renewable turn deadline, so park that timer
            // beyond the session lifetime. Dropping either stream cancels it.
            ctx.deadline = Instant::now() + Duration::from_secs(u32::MAX.into());
        } else {
            ctx.deadline = deadline;
        }
        ctx
    }

    pub(super) fn start_turn(&mut self, prompt: BrainInput) {
        let still_enabled = self.still_enabled();
        if let Some(brain) = &mut self.dialogue
            && brain.dormant
            && brain.still_enabled == still_enabled
            && brain.connected()
        {
            brain.dormant = false;
            brain.deadline = Some(Instant::now() + self.brain_timeout);
            brain.bind_generation(self.status.generation_id);
        } else {
            self.dialogue = Some(self.open_brain());
        }
        self.dialogue.as_mut().unwrap().enqueue(
            prompt,
            self.last.as_ref(),
            self.status.scene_revision,
        );
    }

    fn open_brain(&mut self) -> Dialogue {
        let (input, mut rx) = mpsc::channel(128);
        let unread_feedback = Arc::new(AtomicUsize::new(0));
        let feedback_drained = Arc::new(Notify::new());
        let deadline = Instant::now() + self.brain_timeout;
        let mut ctx = self.stream_context(deadline);
        ctx.memory.snapshot = self.pending_memory.take();
        ctx.command_origin = self.command_origin;
        let authority = TurnAuthority::first(&ctx);
        let cancel = ctx.cancellation_token.clone().drop_guard();
        let unread = unread_feedback.clone();
        let drained = feedback_drained.clone();
        let inputs = stream::poll_fn(move |cx| {
            let item = rx.poll_recv(cx);
            if matches!(&item, Poll::Ready(Some(input)) if feedback(input))
                && unread.fetch_sub(1, Ordering::AcqRel) == 1
            {
                drained.notify_one();
            }
            item
        });
        let still_enabled = self.still_enabled();
        let events = brain::STILL_EXPORT.sync_scope(still_enabled, || {
            self.models.brain.open(ctx, inputs.boxed())
        });
        Dialogue {
            still_enabled,
            playing: None,
            epoch: None,
            memory_reload: None,
            frames: TransmittedObservations::default(),
            input,
            events: events.fuse().peekable(),
            pending_feedback: VecDeque::new(),
            unread_feedback,
            feedback_drained,
            pending_audio: VecDeque::new(),
            finishing: 0,
            eof: false,
            deferred: VecDeque::new(),
            stream_generation: self.status.generation_id,
            opening_generation: self.status.generation_id,
            authority,
            execution_epoch: self.authority.epoch(),
            _cancel: cancel,
            deadline: Some(deadline),
            dormant: false,
        }
    }

    async fn stop_playback(&mut self) {
        self.audio_queue.clear();
        self.clear_playback();
        if let Some(audio) = &self.audio
            && let Err(error) = audio.flush_playback().await
        {
            self.report_error(error);
        }
    }

    fn record_heard_prefix(&mut self) {
        if let Some(playing) = self
            .dialogue
            .as_mut()
            .and_then(|brain| brain.playing.take())
            && let Some(audio) = &self.audio
        {
            audio.interrupted(crate::audio::heard_prefix(
                playing.key,
                playing.submitted,
                audio.playback_position(),
            ));
        }
    }

    async fn barge_in(&mut self) {
        self.record_heard_prefix();
        if let Some(pending) = &mut self.pending {
            if pending.withdraw(None) {
                self.record_outcome(CommandOutcome::Cancelled);
            }
            if let Some(brain) = &mut self.dialogue {
                brain.deferred.clear();
            }
            self.stop_playback().await;
            return;
        }
        if self.models.capabilities.brain_audio_input
            && let Some(mut brain) = self.dialogue.take()
        {
            // The opening PCM is already on this socket. Detach it during
            // cleanup so a drained job cannot reply to a withdrawn tool.
            let microphone = self.speech.take();
            brain.deferred.clear();
            brain.pending_feedback.clear();
            brain.frames = TransmittedObservations::default();
            // The old turn's frame is gone, but the retained connection still
            // requires delivery receipts. Legacy streams never start an epoch.
            if brain.epoch.is_some() {
                brain.frames.begin_epoch(None, self.status.scene_revision);
            }
            brain.finishing = 0;
            let voice = self.voice_grant.is_some();
            if self.interrupt(Running).await.is_ok() {
                if voice && let Err(error) = self.acquire_voice_grant() {
                    self.pause_with_error(error).await;
                    return;
                }
                self.begin_turn();
                brain.deadline = Some(Instant::now() + self.brain_timeout);
                brain.authority.generation_id = self.status.generation_id;
                self.dialogue = Some(brain);
                self.speech = microphone;
                if let Err(error) = self.present().await {
                    self.pause_with_error(error).await;
                }
            }
            return;
        }
        self.interrupt_speech().await;
    }

    async fn interrupt_speech(&mut self) {
        self.record_heard_prefix();
        // Local STT owns the start of the next utterance, even after closing
        // the previous HTTP brain.
        let microphone = self.speech.take();
        let state = if microphone.is_some() {
            Listening
        } else {
            Ready
        };
        if self.interrupt(state).await.is_ok() {
            self.speech = microphone;
        }
    }

    pub(super) fn respond(
        &mut self,
        mut reply: Destination,
        mut result: Result<ResultMsg, ControlError>,
    ) {
        if let Some(lease) = reply.grant.take() {
            self.authority.release(lease.id);
        }
        if reply.caller.is_none() && (self.instant_turn || reply.tool.is_some()) {
            match &result {
                Err(ControlError::Model(ModelError::Cancelled)) => {
                    self.record_outcome(CommandOutcome::Cancelled)
                }
                Ok(
                    ResultMsg::AppliedUnverified { .. }
                    | ResultMsg::Verified(Evidence {
                        verdict: Verdict::Uncertain { .. },
                        ..
                    }),
                ) => self.record_outcome(CommandOutcome::AppliedUnverified),
                Ok(ResultMsg::Planned { .. } | ResultMsg::Block(BlockOutcome::Planned { .. })) => {
                    self.record_outcome(CommandOutcome::Planned)
                }
                Ok(ResultMsg::Nack { .. }) if self.pending.is_some() => {}
                Ok(
                    ResultMsg::Verified(Evidence {
                        verdict: Verdict::Confirmed { .. },
                        ..
                    })
                    | ResultMsg::Executed { .. }
                    | ResultMsg::StillExported { .. }
                    | ResultMsg::Block(BlockOutcome::Completed {
                        completed_steps: 1..,
                    }),
                ) => self.command_acted = true,
                _ => self.record_outcome(CommandOutcome::Failed),
            }
        }
        if let Ok(ResultMsg::Executed { timings, .. }) = &mut result {
            timings.queued = reply.queued;
        }
        if let (Some(command_id), Some(brain)) = (reply.tool, &mut self.dialogue)
            && brain.connected()
        {
            // Even refusal must not implicitly upload the clean source or a local error.
            let result = match &result {
                Ok(msg @ ResultMsg::StillExported { .. }) => msg.clone(),
                _ if reply.still => ResultMsg::Failed(STILL_EXPORT_UNAVAILABLE.into()),
                Ok(msg) => msg.clone(),
                Err(error) => ResultMsg::Failed(error.to_string()),
            };
            let frame = self
                .last
                .as_ref()
                .filter(|_| !reply.still && !matches!(result, ResultMsg::StillExported { .. }));
            brain.enqueue(
                BrainInput::ToolResult { command_id, result },
                frame,
                self.status.scene_revision,
            );
        }
        if let Some(caller) = reply.caller {
            let _ =
                caller.send(result.map(|message| (message, reply.post_frame.map(|frame| *frame))));
        } else if reply.command_reply.is_some() || (self.instant_turn && self.pending.is_none()) {
            let outcome = result.and_then(|msg| match msg {
                ResultMsg::Failed(reason)
                | ResultMsg::AppliedUnverified { reason, .. }
                | ResultMsg::Block(BlockOutcome::Aborted { reason, .. }) => {
                    Err(ControlError::InvalidRequest(reason))
                }
                ResultMsg::Nack { reason, .. } if self.pending.is_none() => {
                    Err(ControlError::InvalidRequest(reason))
                }
                _ => Ok(()),
            });
            if let Some(caller) = reply.command_reply {
                let _ = caller.send(outcome);
            } else if let Err(error) = outcome {
                let msg = error.to_string();
                self.set_hud_error(&msg);
                self.report_error(msg);
            }
        }
    }

    async fn brain_error(&mut self, error: impl std::fmt::Display) {
        let msg = error.to_string();
        if let Some(pending) = &mut self.pending {
            pending.withdraw(None);
            self.record_outcome(CommandOutcome::Failed);
            self.dialogue = None;
            self.stop_playback().await;
            self.set_hud_error(&msg);
            self.report_error(msg);
        } else {
            self.pause_with_error(msg).await;
        }
    }

    pub(super) async fn brain_event(&mut self, step: Result<BrainStep, String>) {
        let (event, origin) = match step {
            Ok(BrainStep::Cancelled) => {
                self.record_outcome(CommandOutcome::Cancelled);
                if let Some(pending) = &mut self.pending {
                    pending.withdraw(None);
                    self.dialogue = None;
                    self.stop_playback().await;
                } else {
                    let _ = self
                        .interrupt_with(Paused, ModelError::Cancelled.into())
                        .await;
                }
                return;
            }
            Ok(BrainStep::Event(event, origin)) => (event, origin),
            Ok(BrainStep::Reject(envelope, origin, still)) => {
                self.respond(
                    Destination {
                        tool: Some(envelope.command_id),
                        still,
                        ..Destination::new(origin)
                    },
                    Ok(self.nack("Too many queued updates")),
                );
                return;
            }
            Err(error) => {
                self.brain_error(error).await;
                return;
            }
        };
        if matches!(event, BrainEvent::Update { ref update, .. }
            if !matches!(update, Update::Cancelled(_) | Update::Ready(Action::Stop)))
            && self.spending_limit_reached()
        {
            self.pause_with_error("Session spending limit reached")
                .await;
            return;
        }
        match event {
            BrainEvent::FrameDelivery { epoch, delivery } => {
                let brain = self.dialogue.as_mut().unwrap();
                if brain.epoch == Some(epoch) {
                    let revision = self.status.scene_revision;
                    let skipped = self.last.as_ref().filter(|frame| {
                        matches!(delivery, crate::frame::FrameDelivery::Unchanged { observation_id, .. }
                            if observation_id == frame.observation_id && brain.frames.visible_id(observation_id, revision).is_none())
                    });
                    brain.frames.acknowledge(delivery);
                    if let Some(frame) = skipped
                        && brain
                            .frames
                            .visible_id(frame.observation_id, revision)
                            .is_some()
                    {
                        // Count the actual RGBA payload suppressed before encoding.
                        self.bytes_avoided += frame.frame.as_raw().len() as u64;
                    }
                }
            }
            BrainEvent::EpochStarted {
                connection_id,
                prompt_epoch,
            } => {
                let brain = self.dialogue.as_mut().unwrap();
                let started = PromptEpoch {
                    connection_id,
                    prompt_epoch,
                };
                if brain.epoch != Some(started) {
                    brain
                        .frames
                        .begin_epoch(self.last.as_ref(), self.status.scene_revision);
                    brain.epoch = Some(started);
                    brain.flush_memory();
                    if matches!(self.input_use, InputUse::Pointing(_)) {
                        self.input_use = InputUse::Free;
                        if let Err(error) = self.paint_pointing().await {
                            self.report_error(error);
                        }
                    }
                }
            }
            BrainEvent::BarrierReady(rotation) => {
                // The socket can revoke a grant without emitting a turn event.
                // Recheck each offer. An empty input queue excludes a queued grant.
                let brain = self.dialogue.as_mut().unwrap();
                if brain.epoch == Some(rotation.epoch())
                    && brain.idle()
                    && brain.pending_audio.is_empty()
                    && brain.input.capacity() == brain.input.max_capacity()
                    && self.job.is_none()
                    && self.pending.is_none()
                    && self.active_command.is_none()
                    && !self.has_partial
                    && self.playback.is_none()
                    && self.audio_queue.is_empty()
                    && !self.audio.as_ref().is_some_and(|audio| audio.is_playing())
                {
                    let _ = brain.input.try_send(BrainInput::RotateEpoch(rotation));
                }
            }
            BrainEvent::Update {
                mut envelope,
                update,
            } => {
                // Match the queued stream envelope before rebinding its generation.
                if matches!(update, Update::Cancelled(_))
                    && self
                        .dialogue
                        .as_mut()
                        .is_some_and(|brain| brain.prune(&envelope))
                {
                    self.deferred_withdrawn();
                    return;
                }
                if let Some(brain) = &self.dialogue {
                    brain.bind_turn(&mut envelope, &self.status);
                }
                if matches!(update, Update::Cancelled(_))
                    && let Some(pending) = &mut self.pending
                {
                    if pending.withdraw(Some(&envelope.command_id)) {
                        self.record_outcome(CommandOutcome::Cancelled);
                    }
                    return;
                }
                let tool = (!matches!(
                    update,
                    Update::Begin(_) | Update::Delta(_) | Update::Cancelled(_)
                ))
                .then(|| envelope.command_id.clone());
                if tool.is_some() && !self.hud_reply.is_empty() {
                    self.hud_reply_break_pending = true;
                }
                self.submit(
                    envelope,
                    update,
                    Destination {
                        tool,
                        ..Destination::new(origin)
                    },
                )
                .await;
            }
            BrainEvent::Audio(pcm) => {
                if self.audio.is_none() {
                    return;
                }
                let queued_samples: usize = self.audio_queue.iter().map(|(_, pcm)| pcm.len()).sum();
                if self.audio_queue.len() >= MAX_AUDIO_CHUNKS
                    || queued_samples.saturating_add(pcm.len()) > MAX_AUDIO_SAMPLES
                {
                    self.brain_error("Too many queued audio chunks").await;
                    return;
                }
                self.audio_queue.push_back((origin.turn_id, pcm));
                self.start_playback();
            }
            BrainEvent::Finished => {
                if matches!(self.input_use, InputUse::Pointing(_)) {
                    self.retire_pointing();
                    if let Err(error) = self.paint_pointing().await {
                        self.report_error(error);
                    }
                }
                let brain = self.dialogue.as_mut().unwrap();
                if brain.dormant && brain.eof {
                    self.dialogue = None;
                } else {
                    brain.finishing += 1;
                }
            }
            BrainEvent::Interrupted => {
                let brain = self.dialogue.as_mut().unwrap();
                brain.advance_finished_turns();
                brain.authority.advance();
                self.barge_in().await;
            }
            BrainEvent::ToolWithdrawn {
                command_id,
                turn_id,
            } => {
                let Some(brain) = &mut self.dialogue else {
                    return;
                };
                let authority = &brain.authority;
                if authority.session_id != self.status.session_id
                    || authority.generation_id != self.status.generation_id
                {
                    return;
                }
                let tool = ToolCall {
                    command_id,
                    origin: ProposalOrigin { turn_id, ..origin },
                };
                if let Some(pending) = &mut self.pending
                    && pending.matches_withdrawal(&tool)
                {
                    pending.withdraw(None);
                    self.record_outcome(CommandOutcome::Cancelled);
                    return;
                }
                if self.active_command.as_ref() == Some(&tool) {
                    // Sibling calls in the same turn still need their own results.
                    brain.deferred.retain(|step| {
                        !step.envelope().is_some_and(|(e, queued_turn)| {
                            queued_turn == turn_id && e.command_id == tool.command_id
                        })
                    });
                    brain.deadline = Some(Instant::now() + self.brain_timeout);
                    self.cancel_work();
                    self.audio_queue
                        .retain(|(chunk_turn, _)| *chunk_turn != turn_id);
                    let stop_audio = self.playing_turn == Some(turn_id);
                    if stop_audio {
                        self.clear_playback();
                    }
                    if self
                        .drain_cancelled(stop_audio, ModelError::Cancelled.into())
                        .await
                        .is_err()
                    {
                        let _ = self.interrupt(Paused).await;
                    } else {
                        self.start_playback();
                        self.feedback().send(HudCueKind::ActionFinished);
                    }
                    return;
                }
                let queued = brain.deferred.len();
                brain.deferred.retain(|step| {
                    !step.envelope().is_some_and(|(e, queued_turn)| {
                        queued_turn == turn_id
                            && e.command_id == tool.command_id
                            && e.session_id == authority.session_id
                            && (e.generation_id == authority.generation_id
                                || e.generation_id == brain.opening_generation
                                || e.generation_id == brain.stream_generation)
                    })
                });
                if brain.deferred.len() != queued {
                    self.deferred_withdrawn();
                }
            }
            BrainEvent::TextDelta(text) => {
                self.append_hud_reply(&text);
                let _ = self.events.send(SessionEvent::Text(text));
            }
        }
    }

    pub(super) fn start_playback(&mut self) {
        if self.playback.is_none()
            && let Some((turn_id, pcm)) = self.audio_queue.pop_front()
            && let Some(audio) = self.audio.clone()
        {
            self.playing_turn = Some(turn_id);
            let brain = self.dialogue.as_mut().expect("queued brain audio");
            let epoch = brain.epoch.map(|e| e.prompt_epoch).unwrap_or_default();
            if brain
                .playing
                .as_ref()
                .is_none_or(|p| p.turn != turn_id || p.key.epoch != epoch)
            {
                static NEXT_OUTPUT: AtomicU64 = AtomicU64::new(1);
                brain.playing = Some(Playing {
                    turn: turn_id,
                    key: PlaybackKey {
                        epoch,
                        output_id: OutputId(NEXT_OUTPUT.fetch_add(1, Ordering::Relaxed)),
                    },
                    submitted: 0,
                });
            }
            let playing = brain.playing.as_mut().unwrap();
            playing.submitted += pcm.len();
            let key = playing.key;
            self.playback = Some(Box::pin(
                async move { audio.play_keyed_24k(key, pcm).await },
            ));
        }
    }

    pub(super) fn draining_audio(&self) -> bool {
        self.dialogue
            .as_ref()
            .is_some_and(|brain| brain.finishing > 0 && brain.idle())
            && self.job.is_none()
            && self.pending.is_none()
            && self.playback.is_none()
            && self.audio.as_ref().is_some_and(|audio| audio.is_playing())
    }

    pub(super) async fn finish_if_idle(&mut self) -> bool {
        if let Some(brain) = &self.dialogue
            && !brain.dormant
        {
            if brain.pending_feedback.len() > MAX_PENDING_FEEDBACK {
                self.brain_error("Too many pending responses").await;
                return false;
            }
            if brain.finishing == 0 || !brain.idle() {
                return false;
            }
        } else if self.turn.is_none() {
            return false;
        }
        if self.job.is_some() || self.pending.is_some() || self.playback.is_some() {
            return false;
        }
        if self.draining_audio() {
            return true;
        }
        // Standalone submissions keep the client's observation, work generation
        // and progress guard across calls, including a series of queued steps.
        if !self.instant_turn && self.dialogue.as_ref().is_none_or(|brain| brain.dormant) {
            self.settle_turn().await;
            return false;
        }
        // Keep the epoch channel available for local memory reloads between turns.
        if (self.models.capabilities.brain_audio_input || self.config.memory.enabled)
            && self
                .dialogue
                .as_ref()
                .is_some_and(|brain| brain.epoch.is_some() && brain.connected())
        {
            self.clear_turn();
            let brain = self.dialogue.as_mut().unwrap();
            brain.advance_finished_turns();
            brain.playing = None;
            brain.pending_audio.clear();
            brain.dormant = true;
            brain.deadline = None;
            brain.bind_generation(self.status.generation_id);
            self.progress = gate::ProgressGuard::default();
        } else if self.dialogue.is_some() {
            // The recognizer owns the next utterance, even as the old turn ends.
            let microphone = self.speech.take();
            self.retire_generation();
            self.speech = microphone;
        } else if self.instant_turn {
            self.status.generation_id += 1;
            self.repeats.reset();
            self.progress = gate::ProgressGuard::default();
            self.hud_command = None;
        }
        self.instant_turn = false;
        self.settle_turn().await;
        false
    }
}

impl Owner {
    pub(in crate::control) fn listen(&mut self) {
        if self.muted {
            return;
        }
        let Some(audio) = self.audio.clone() else {
            return;
        };
        if !self.models.capabilities.speech_input {
            return;
        }
        let duplex = self.models.capabilities.brain_audio_input;
        let events = self.events.clone();
        let pcm = audio
            .capture_16k()
            .inspect(move |chunk| {
                if let Err(error) = chunk {
                    tracing::warn!("Microphone stopped. {error}");
                    let _ = events.send(SessionEvent::Error(error.to_string()));
                }
            })
            .take_while(|chunk| futures::future::ready(chunk.is_ok()))
            .filter_map(move |chunk| {
                // A duplex adapter distinguishes speaker echo from near-end speech.
                futures::future::ready(chunk.ok().filter(|_| duplex || !audio.is_playing()))
            })
            .boxed();
        let ctx = self.context(CancellationToken::new());
        let (signal, stop) = mpsc::channel(1);
        self.speech = Some(Microphone {
            _cancel: ctx.cancellation_token.clone().drop_guard(),
            started_in: None,
            check: None,
            recent: SessionMemory::default(),
            onset: SpeechOnset::default(),
            stop,
            events: SPEECH_STOP.sync_scope(signal, || {
                crate::models::speech::open_controlled(
                    self.models.speech.as_ref(),
                    ctx,
                    pcm,
                    &self.config,
                )
            }),
        });
        if self.status.state == Ready {
            self.status.state = Listening;
        }
    }

    pub(super) fn partial(&mut self, text: String) {
        if self.status.state != Listening || (text.is_empty() && !self.has_partial) {
            return;
        }
        // Do NOT clear the previous turn's HUD reply card on speculative/uncommitted
        // partial transcripts (ambient mic noise); clear only when a new turn begins.
        self.has_partial = !text.is_empty();
        self.feedback().send(HudCueKind::Partial(text));
    }

    fn check_address(&mut self, check_text: String, command_text: String) {
        if command_text.trim().is_empty() {
            return;
        }
        let token = CancellationToken::new();
        let mut ctx = self.context(token.clone());
        ctx.command_origin = Some(CommandOrigin::CommittedSpeech);
        let origin = self.proposal_origin();
        let mic = self.speech.as_mut().unwrap();
        let deadline = ctx.deadline;
        let decision = self.models.decider.addressability_with_context(
            ctx,
            check_text,
            mic.recent.recent_lines().to_vec(),
        );
        let cancel = token.drop_guard();
        mic.check = Some(Box::pin(async move {
            let _cancel = cancel;
            let accepted = matches!(
                tokio::time::timeout_at(deadline, decision).await,
                Ok(Ok(
                    AddressabilityVerdict::Command | AddressabilityVerdict::Uncertain
                ))
            );
            VoiceInput::Decided {
                origin,
                text: command_text,
                accepted,
            }
        }));
    }

    pub(super) async fn speech_event(&mut self, input: VoiceInput) {
        let event = match input {
            VoiceInput::Raw(Some(Ok(SpeechEvent::EmergencyStop))) => {
                let _ = self.interrupt(Terminated).await;
                return;
            }
            VoiceInput::Raw(event) => event,
            VoiceInput::Decided {
                origin,
                text,
                accepted,
            } => {
                if !accepted
                    || !self.permits(&origin)
                    || self.status.state == Reviewing
                    || (self.voice_grant.is_none() && self.authority.current_owner().is_some())
                {
                    return;
                }
                if brain::is_disabled(&self.models.brain) {
                    self.command(CommandOrigin::CommittedSpeech, text, None)
                        .await;
                    return;
                }
                self.speech
                    .as_mut()
                    .unwrap()
                    .recent
                    .append(format!("user: {text}"));
                if self.status.state == Running
                    || self.job.is_some()
                    || (self.desktop.capabilities().capture && instant::parse(&text).is_some())
                {
                    self.command(CommandOrigin::CommittedSpeech, text, None)
                        .await;
                } else {
                    if self.acquire_voice_grant().is_err() {
                        return;
                    }
                    self.begin_turn();
                    self.command_acted = false;
                    self.command_origin = Some(CommandOrigin::CommittedSpeech);
                    self.status.state = Running;
                    self.prepare_brain(BrainInput::Text(text), None);
                }
                return;
            }
        };
        if matches!(self.status.state, Running | Reviewing)
            && let Some(Ok(speech)) = &event
        {
            if let SpeechEvent::Partial(text) | SpeechEvent::Final(text) = speech {
                match addressed(&self.config, text)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(text)
                    .trim()
                    .trim_end_matches(['.', '!', '。', '！'])
                    .to_lowercase()
                    .as_str()
                {
                    "stop"
                    | "emergency stop"
                    | "停止"
                    | "停"
                    | "стоп"
                    | "остановись"
                    | "экстренная остановка" => {
                        let _ = self.interrupt(Terminated).await;
                        return;
                    }
                    "cancel" | "取消" | "отмена" | "отмени" | "отменить" => {
                        let _ = self.interrupt(Paused).await;
                        return;
                    }
                    _ => {}
                }
            }
            if self.status.state == Reviewing {
                self.speech.as_mut().unwrap().check = None;
                return;
            }
        }
        let prompt = match event {
            Some(Ok(SpeechEvent::Partial(text))) => {
                let generation = self.status.generation_id;
                let mic = self.speech.as_mut().unwrap();
                if *mic.started_in.get_or_insert(generation) != generation {
                    return;
                }
                let command = addressed(&self.config, &text)
                    .unwrap_or_default()
                    .to_owned();
                self.partial(command);
                return;
            }
            Some(Ok(SpeechEvent::Final(text))) => {
                self.partial(String::new());
                let mic = self.speech.as_mut().unwrap();
                if mic
                    .started_in
                    .take()
                    .is_some_and(|generation| generation != self.status.generation_id)
                {
                    mic.check = None;
                    return;
                }
                let command = addressed(&self.config, &text)
                    .unwrap_or_default()
                    .to_owned();
                if RememberIntent::parse(&command).is_some() || dictation(&command).is_some() {
                    mic.check = None;
                    self.record_heard_prefix();
                    self.command(CommandOrigin::CommittedSpeech, command, None)
                        .await;
                } else {
                    self.check_address(text, command);
                }
                return;
            }
            Some(Ok(SpeechEvent::SpeechEnded)) => {
                let mic = self.speech.as_mut().unwrap();
                mic.started_in = None;
                mic.check = None;
                self.partial(String::new());
                return;
            }
            Some(Ok(SpeechEvent::Audio(pcm)))
                if self.models.capabilities.brain_audio_input && !self.config.wake_enabled =>
            {
                if self.dialogue.as_ref().is_some_and(|brain| !brain.dormant)
                    && self.spending_limit_reached()
                {
                    self.pause_with_error("Session spending limit reached")
                        .await;
                    return;
                }
                let audio_playing = self.audio.as_ref().is_some_and(|audio| audio.is_playing());
                if self.job.is_none()
                    && self.playback.is_none()
                    && !audio_playing
                    && let Some(brain) = &mut self.dialogue
                    && brain.finished_now()
                {
                    brain.finishing = brain.finishing.max(1);
                    let _ = self.finish_if_idle().await;
                }
                if let Some(brain) = &mut self.dialogue
                    && !brain.dormant
                    && !brain.eof
                    && matches!(
                        self.authority.current_owner(),
                        None | Some(crate::control::GrantOwner::Voice)
                    )
                {
                    brain.send_audio(pcm);
                    return;
                }
                let gate = &mut self.speech.as_mut().unwrap().onset;
                if audio_playing {
                    *gate = SpeechOnset::default();
                    return;
                }
                let Some(onset) = gate.push(pcm) else {
                    return;
                };
                if self.voice_grant.is_none() && self.authority.current_owner().is_some() {
                    return;
                }
                self.partial(String::new());
                if self.job.is_some() || self.dialogue.as_ref().is_some_and(|brain| !brain.dormant)
                {
                    let microphone = self.speech.take();
                    if self.interrupt(Running).await.is_err() {
                        return;
                    }
                    self.speech = microphone;
                }
                if self.acquire_voice_grant().is_err() {
                    return;
                }
                self.begin_turn();
                BrainInput::Audio(onset)
            }
            Some(Ok(SpeechEvent::SpeechStarted)) => {
                self.partial(String::new());
                self.speech.as_mut().unwrap().check = None;
                if self.status.state == Running && !self.config.wake_enabled {
                    self.interrupt_speech().await;
                }
                if let Some(mic) = &mut self.speech {
                    mic.started_in = Some(self.status.generation_id);
                }
                return;
            }
            Some(Err(ModelError::DeadlineExceeded)) => {
                self.partial(String::new());
                self.speech = None;
                self.listen();
                return;
            }
            None | Some(Err(_)) => {
                self.partial(String::new());
                if let Some(Err(error)) = event {
                    tracing::warn!("Voice input stopped. {error}");
                }
                self.speech = None;
                if self.status.state == Listening {
                    self.status.state = Ready;
                    let _ = self.present().await;
                }
                return;
            }
            _ => return,
        };
        self.command_acted = false;
        self.command_origin = None;
        self.status.state = Running;
        self.prepare_brain(prompt, None);
    }
}

/// Measure 10 ms windows across capture packets. Trigger after 100 ms of
/// voiced speech, allowing up to 100 ms between syllables, and keep the
/// preceding 300 ms of pre-roll.
struct SpeechOnset {
    recent: VecDeque<i16>,
    voiced: usize,
    active_span: usize,
    gap: usize,
    window: OnsetWindow,
    quiet: usize,
    quiet_energy: u64,
    last_voiced_rms: f64,
    floor: f64,
}

#[derive(Default)]
struct OnsetWindow {
    samples: usize,
    hits: usize,
    energy: u64,
}

impl OnsetWindow {
    fn rms(&self) -> f64 {
        (self.energy as f64 / self.samples as f64).sqrt()
    }

    fn voiced(&self, threshold: f64) -> bool {
        self.hits >= 2 && self.rms() >= threshold
    }
}

impl Default for SpeechOnset {
    fn default() -> Self {
        Self {
            recent: VecDeque::new(),
            voiced: 0,
            active_span: 0,
            gap: 0,
            window: OnsetWindow::default(),
            quiet: 0,
            quiet_energy: 0,
            last_voiced_rms: 0.,
            floor: Self::MIN_FLOOR,
        }
    }
}

impl SpeechOnset {
    const WINDOW: usize = 160;
    const ONSET: usize = 1_600;
    const PREROLL: usize = 4_800;
    const MAX_GAP: usize = 1_600;
    const MIN_FLOOR: f64 = 100.0;
    const MAX_FLOOR: f64 = 360.0;

    fn threshold(&self) -> f64 {
        2.8 * self.floor
    }

    fn reset_candidate(&mut self) {
        self.voiced = 0;
        self.active_span = 0;
        self.gap = 0;
        self.window = OnsetWindow::default();
        self.quiet = 0;
        self.quiet_energy = 0;
        self.last_voiced_rms = 0.;
    }

    fn background(&mut self, rms: f64) {
        if rms < self.threshold() {
            let alpha = if rms > self.floor { 0.08 } else { 0.12 };
            self.floor =
                (self.floor + alpha * (rms - self.floor)).clamp(Self::MIN_FLOOR, Self::MAX_FLOOR);
        }
        self.reset_candidate();
    }

    fn credit(&mut self, window: OnsetWindow) {
        self.voiced = (self.voiced + window.samples).min(Self::ONSET);
        self.gap = 0;
        if window.samples >= 2 {
            self.last_voiced_rms = window.rms();
        }
    }

    fn finish_window(&mut self, threshold: f64) {
        let window = std::mem::take(&mut self.window);
        if window.voiced(threshold) {
            self.credit(window);
        } else if self.voiced > 0 {
            self.gap += Self::WINDOW;
            if self.gap > Self::MAX_GAP {
                self.reset_candidate();
            }
        } else {
            self.background(window.rms());
        }
    }

    fn measure(&mut self, sample: i16) {
        let threshold = self.threshold();
        let amplitude = sample.unsigned_abs();
        let hit = f64::from(amplitude) >= threshold;
        if self.active_span == 0 && hit {
            self.window = OnsetWindow::default();
            self.active_span = 1;
        } else if self.active_span != 0 {
            self.active_span += 1;
        }
        self.window.samples += 1;
        self.window.hits += usize::from(hit);
        self.window.energy += u64::from(amplitude).pow(2);
        if self.window.samples == Self::WINDOW {
            self.finish_window(threshold);
        } else if self.voiced > 0
            && self.voiced + self.window.samples >= Self::ONSET
            && self.window.voiced(threshold)
        {
            self.voiced = Self::ONSET;
        }
    }

    fn close_tail(&mut self) {
        let window = std::mem::take(&mut self.window);
        let sustained = self.voiced > 0
            && self.gap == 0
            && window.samples == 1
            && window.hits == 1
            && window.rms() <= 4.0 * self.last_voiced_rms;
        // A single hit can continue a syllable, but cannot finish onset.
        if window.voiced(self.threshold()) || (sustained && self.voiced + 1 < Self::ONSET) {
            self.credit(window);
        } else if self.voiced == 0 {
            self.reset_candidate();
        } else {
            self.gap += window.samples;
        }
    }

    fn observe(&mut self, sample: i16) {
        // Hold a trailing valley apart until we know whether it spans 10 ms.
        let threshold = self.threshold();
        if self.active_span != 0 && f64::from(sample.unsigned_abs()) < threshold {
            self.quiet += 1;
            self.quiet_energy += u64::from(sample.unsigned_abs()).pow(2);
            if self.voiced == 0 && self.window.samples + self.quiet == Self::WINDOW {
                let combined_rms =
                    ((self.window.energy + self.quiet_energy) as f64 / Self::WINDOW as f64).sqrt();
                if self.window.hits < 2 || combined_rms < threshold {
                    self.background(combined_rms);
                    return;
                }
            }
            if self.quiet == Self::WINDOW && self.window.samples > 0 {
                self.close_tail();
            }
            if self.quiet >= Self::WINDOW && self.gap + self.quiet > Self::MAX_GAP {
                self.reset_candidate();
            }
            return;
        }
        let quiet = std::mem::take(&mut self.quiet);
        self.quiet_energy = 0;
        if self.voiced > 0 && quiet >= Self::WINDOW {
            self.gap += quiet;
            self.active_span += quiet;
        } else {
            // Short valleys belong in the RMS measurement, including those
            // split across packets. The original samples are in the pre-roll.
            for offset in (1..=quiet).rev() {
                self.measure(self.recent[self.recent.len() - 1 - offset]);
                if self.voiced == Self::ONSET {
                    return;
                }
            }
        }
        self.measure(sample);
    }

    fn push(&mut self, pcm: Vec<i16>) -> Option<Vec<i16>> {
        let mut samples = pcm.into_iter();
        while let Some(sample) = samples.next() {
            self.recent.push_back(sample);
            self.observe(sample);
            // Replaying a short valley can complete onset before the current
            // sample. Return its tail before trimming any more pre-roll.
            if self.voiced == Self::ONSET {
                self.reset_candidate();
                return Some(self.recent.drain(..).chain(samples).collect());
            }
            let keep = Self::PREROLL + self.active_span + self.quiet;
            if self.recent.len() > keep {
                self.recent.drain(..self.recent.len() - keep);
            }
        }
        None
    }
}

#[cfg(test)]
mod speech_onset {
    use super::SpeechOnset;

    const ONSET: usize = SpeechOnset::ONSET;
    const GAP: usize = SpeechOnset::MAX_GAP;
    const W: usize = SpeechOnset::WINDOW;
    const PREROLL: usize = SpeechOnset::PREROLL;

    #[test]
    fn slow_and_rapid_counting_words_trigger_the_gate() {
        // Recorded counting words credited 130-280 ms each, separated by
        // pauses longer than the old 40 ms limit.
        for word in [2_080, 2_400, 4_480] {
            for pause in [640, 7_200] {
                let mut gate = SpeechOnset::default();
                assert!(gate.push(vec![12; PREROLL]).is_none());
                let pcm = [vec![800; word], vec![0; pause]].concat();
                let captured = gate.push(pcm.clone()).expect("word should start a turn");
                assert!(captured.ends_with(&pcm), "{word} then {pause}");
            }
        }
    }

    #[test]
    fn words_shorter_than_the_old_gate_accumulate_across_a_natural_pause() {
        let mut gate = SpeechOnset::default();
        let pcm = [vec![600; ONSET / 2], vec![0; 800], vec![600; ONSET / 2]].concat();
        assert_eq!(gate.push(pcm.clone()), Some(pcm));
    }

    #[test]
    fn repeated_utterances_and_their_dips_do_not_raise_the_floor() {
        let mut gate = SpeechOnset::default();
        assert!(gate.push(vec![140; 16_000]).is_none());
        let floor = gate.floor;
        for _ in 0..4 {
            let utterance = [vec![600; ONSET / 2], vec![270; W * 4], vec![450; ONSET / 2]].concat();
            assert!(gate.push(utterance).is_some());
            assert_eq!(gate.floor, floor);
        }
    }

    #[test]
    fn quiet_syllables_keep_short_dips_without_counting_them_as_voice() {
        let mut gate = SpeechOnset::default();
        assert!(gate.push(vec![47; 5_127]).is_none());
        let utterance = [
            vec![450; 480],
            vec![80; 320],
            vec![600; 480],
            vec![55; 640],
            vec![500; ONSET - 480 - 480 - 1],
        ]
        .concat();
        for chunk in utterance.chunks(237) {
            assert!(gate.push(chunk.to_vec()).is_none());
        }
        let tail = vec![500, 17, 25];
        let pcm = gate.push(tail.clone()).expect("one onset of speech");
        assert_eq!(pcm, [vec![47; PREROLL], utterance, tail].concat());
    }

    #[test]
    fn a_valley_at_onset_preserves_the_full_pre_roll_and_packet_tail() {
        let mut gate = SpeechOnset::default();
        let pcm = [vec![7; PREROLL], vec![600; ONSET - 1], vec![0, 600, 19]].concat();
        let captured = gate.push(pcm.clone()).unwrap();
        assert_eq!(captured, pcm);
    }

    #[test]
    fn a_pause_longer_than_max_gap_breaks_the_run() {
        let mut gate = SpeechOnset::default();
        let candidate = ONSET - W;
        let pause = GAP + W + 1;
        assert!(gate.push(vec![20; PREROLL]).is_none());
        assert!(gate.push(vec![550; candidate]).is_none());
        assert!(gate.push(vec![20; pause]).is_none());
        assert_eq!(gate.voiced, 0);
        let fresh = vec![450; ONSET];
        let captured = gate.push(fresh.clone()).expect("a fresh run");
        assert_eq!(
            captured,
            [
                vec![20; PREROLL - candidate - pause],
                vec![550; candidate],
                vec![20; pause],
                fresh,
            ]
            .concat()
        );
    }

    #[test]
    fn a_mixed_window_neither_shortens_a_long_gap_nor_erases_a_quiet_syllable() {
        for level in [300, 4000] {
            for first in [640, 641, 720, 799] {
                let mut gate = SpeechOnset::default();
                let separated =
                    [vec![level; first], vec![0; GAP + W + 1], vec![level; first]].concat();
                assert!(
                    gate.push(separated).is_none(),
                    "{level}: {first} then long gap"
                );

                let mut gate = SpeechOnset::default();
                let needed = ONSET - first;
                let needed = needed + usize::from(needed % W == 1);
                let speech = [vec![level; first], vec![0; GAP], vec![level; needed]].concat();
                assert_eq!(
                    gate.push(speech.clone()),
                    Some(speech),
                    "{level}: {first} then max-gap quiet syllable"
                );
            }
        }
    }

    #[test]
    fn single_peaks_separated_by_a_pause_do_not_complete_onset() {
        for gap in [GAP / 2, GAP] {
            let mut gate = SpeechOnset::default();
            let pcm = [
                vec![600; ONSET - W],
                vec![0; W / 2],
                vec![600],
                vec![0; gap],
                vec![i16::MIN],
                vec![0; W - 1],
                vec![600],
            ]
            .concat();
            assert!(gate.push(pcm).is_none(), "{gap}");
        }
    }

    #[test]
    fn loud_partial_tail_is_retained_across_a_max_gap_pause() {
        for level in [4000, i16::MAX] {
            let mut gate = SpeechOnset::default();
            let pcm = [vec![level; ONSET - 1], vec![0; GAP], vec![level; 2]].concat();
            assert_eq!(gate.push(pcm.clone()), Some(pcm));
        }
    }

    #[test]
    fn quiet_gaps_at_max_gap_boundary_use_sample_boundaries() {
        for level in [300, 4000] {
            for first in [640, 641, 720, 799] {
                for gap in [GAP - 1, GAP, GAP + 1] {
                    let mut gate = SpeechOnset::default();
                    let needed = if gap <= GAP { ONSET - first } else { ONSET };
                    // With a one-sample remainder the last window needs a second hit.
                    let needed = needed + usize::from(needed % W == 1);
                    let pcm = [vec![level; first], vec![0; gap], vec![level; needed]].concat();
                    for chunk in pcm[..pcm.len() - 1].chunks(137) {
                        assert!(
                            gate.push(chunk.to_vec()).is_none(),
                            "{level}: {first} then {gap} quiet"
                        );
                    }
                    assert!(
                        gate.push(vec![level]).as_ref() == Some(&pcm),
                        "{level}: {first} then {gap} quiet"
                    );
                }
            }
        }
    }

    #[test]
    fn a_single_final_hit_cannot_trigger_on_the_following_silence() {
        let mut gate = SpeechOnset::default();
        let pcm = [vec![600; 799], vec![0; GAP], vec![600; 801]].concat();
        assert!(gate.push(pcm).is_none());
        assert_eq!((gate.voiced, gate.window.hits), (ONSET - 1, 1));
        assert!(gate.push(vec![0; W]).is_none());
    }

    #[test]
    fn opening_partial_window_preserves_the_exact_pause_length() {
        let mut gate = SpeechOnset::default();
        assert!(
            gate.push(
                [
                    vec![4000; W / 2],
                    vec![0; GAP + W + 1],
                    vec![4000; ONSET - W],
                ]
                .concat()
            )
            .is_none()
        );
        let mut gate = SpeechOnset::default();
        let pcm = [vec![4000; W / 2], vec![0; GAP], vec![4000; ONSET - W / 2]].concat();
        assert_eq!(gate.push(pcm.clone()), Some(pcm));
        let mut gate = SpeechOnset::default();
        assert!(
            gate.push([vec![4000; W / 2], vec![0; W / 2], vec![4000]].concat())
                .is_none()
        );
        assert_eq!((gate.voiced, gate.window.samples), (160, 1));
    }

    #[test]
    fn short_voiced_syllable_separates_two_max_gap_pauses() {
        let pcm = [
            vec![600; ONSET / 2],
            vec![0; GAP],
            vec![600; W / 2],
            vec![0; GAP],
            vec![600; ONSET - ONSET / 2 - W / 2],
        ]
        .concat();
        assert_eq!(SpeechOnset::default().push(pcm.clone()), Some(pcm));
    }

    #[test]
    fn isolated_spikes_do_not_extend_the_next_utterance() {
        // Even a full-scale impulse can exceed the RMS threshold on its own.
        for peak in [1_000, i16::MIN] {
            let mut gate = SpeechOnset::default();
            assert!(gate.push(vec![peak]).is_none());
            assert!(gate.push(vec![0; W - 1]).is_none());
            assert_eq!((gate.voiced, gate.active_span, gate.gap), (0, 0, 0));
            assert!(gate.push(vec![600; ONSET - 1]).is_none());
            assert!(gate.push(vec![600]).is_some());
        }
    }

    #[test]
    fn a_full_scale_impulse_cannot_complete_a_sustained_utterance() {
        for peak in [i16::MAX, i16::MIN] {
            for quiet in [W - 1, W, 2 * W, GAP - 1, GAP, GAP + 1] {
                let mut candidate = SpeechOnset::default();
                assert!(candidate.push(vec![600; ONSET - W]).is_none());
                assert!(candidate.push(vec![peak]).is_none());
                assert!(candidate.push(vec![0; quiet]).is_none());
                assert!(
                    candidate.push(vec![600; W - 1]).is_none(),
                    "{peak} then {quiet}"
                );
            }
        }
        let impulse = [vec![i16::MIN], vec![0; W - 1]].concat();
        let mut gate = SpeechOnset::default();
        assert!(gate.push(vec![600; ONSET - W]).is_none());
        assert!(gate.push(impulse.clone()).is_none());
        assert!(gate.push(vec![600; W - 1]).is_none());
        assert!(gate.push(vec![600]).is_some());

        let mut gate = SpeechOnset::default();
        assert!(gate.push(vec![600; ONSET - W]).is_none());
        assert!(gate.push(impulse.repeat(32)).is_none());
        assert!(gate.push(vec![600; ONSET - 1]).is_none());
        assert!(gate.push(vec![600]).is_some());
    }

    #[test]
    fn a_zero_crossing_at_a_window_edge_is_still_part_of_the_waveform() {
        let mut gate = SpeechOnset::default();
        let speech: Vec<_> = (0..ONSET)
            .map(|i| (600.0 * (std::f64::consts::TAU * i as f64 / 128.0).cos()) as i16)
            .collect();
        assert_eq!(gate.push(speech.clone()), Some(speech));
    }

    #[test]
    fn a_single_peak_during_a_dip_neither_counts_as_voice_nor_restarts_the_gap() {
        for offset in [0, 79, 159] {
            let mut gate = SpeechOnset::default();
            assert!(gate.push(vec![600; ONSET - W]).is_none());
            assert!(gate.push(vec![0; 800]).is_none());
            let mut impulse = vec![0; W];
            impulse[offset] = i16::MIN;
            assert!(gate.push(impulse).is_none());
            assert!(gate.push(vec![0; 800]).is_none());
            assert_eq!(gate.voiced, 0);
            assert!(gate.push(vec![600; ONSET - 1]).is_none());
            assert!(gate.push(vec![600]).is_some());
        }
    }

    #[test]
    fn steady_ambient_noise_and_a_step_up_stay_quiet() {
        let mut gate = SpeechOnset::default();
        // The peaks cross the instantaneous threshold, but each full window
        // measures about 188 RMS before the step and 501 RMS afterwards.
        for peak in [420, 1_120] {
            let noise = [peak, 0, 0, 0, 0, -peak, 0, 0, 0, 0].repeat(1_600);
            assert!(gate.push(noise).is_none());
        }
        assert_eq!(gate.floor, 360.0);
        assert!(gate.push(vec![1_100; ONSET]).is_some());
    }
}
