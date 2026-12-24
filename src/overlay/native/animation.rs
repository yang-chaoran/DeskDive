use super::*;
use crate::telemetry::history::{HistoryDescriptor, HistorySteps};
use std::collections::VecDeque;

pub(super) const FRAME: Duration = Duration::from_millis(40);
type Point = (i32, i32);
const ACTION_TTL: Duration = Duration::from_secs(2);
const TRAIL_LIFE: Duration = Duration::from_millis(700);
const TRAIL_CAPACITY: usize = 64;

/// Independent of the latest-per-kind inbox: keep the bends between frames.
#[derive(Default)]
pub(super) struct MotionTrail {
    enabled: bool,
    generation: Option<u64>,
    seq: Option<u64>,
    samples: VecDeque<(Point, Instant)>,
}

impl MotionTrail {
    pub(super) fn has_samples(&self) -> bool {
        !self.samples.is_empty()
    }
    pub(super) fn enable(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.samples.clear();
        }
    }

    pub(super) fn reset(&mut self, generation: Option<u64>) {
        self.generation = generation;
        self.samples.clear();
        self.seq = None;
    }

    pub(super) fn push(&mut self, cue: &HudCue, point: Point) {
        if !self.enabled
            || self.generation != Some(cue.generation_id)
            || self.seq.is_some_and(|seq| seq >= cue.seq)
        {
            return;
        }
        self.seq = Some(cue.seq);
        if self.samples.len() == TRAIL_CAPACITY {
            self.samples.pop_front();
        }
        self.samples.push_back((point, cue.at));
    }

    pub(super) fn paint(&mut self, now: Instant, cues: &mut Cues) {
        self.samples
            .retain(|&(_, at)| now.saturating_duration_since(at) < TRAIL_LIFE);
        for &(point, at) in &self.samples {
            let age = now.saturating_duration_since(at).as_secs_f32();
            cues.trail
                .push((point, 1. - age / TRAIL_LIFE.as_secs_f32()));
        }
    }
}

/// Resolve ledger geometry once. The player has neither a desktop handle nor an input path.
struct Leg {
    ordinal: usize,
    from: Point,
    to: Point,
}

pub(super) struct VisualReplay {
    legs: Vec<Leg>,
    started: Instant,
}

impl VisualReplay {
    pub(super) fn new(
        steps: HistorySteps,
        displays: &[crate::desktop::MonitorInfo],
        workspace: Rect,
        started: Instant,
    ) -> Option<Self> {
        let mut previous = None;
        let mut legs = Vec::new();
        for (i, step) in steps.steps().iter().enumerate() {
            let index = step.display_ref;
            let (from, to) = match step.descriptor {
                HistoryDescriptor::NonSpatial => continue,
                HistoryDescriptor::Point(p) => {
                    let to = NormPoint::from(p)
                        .to_pixel(displays.get(index as usize)?.bounds)
                        .ok()?;
                    let from = previous
                        .filter(|(id, _)| *id == index)
                        .map_or(to, |(_, p)| p);
                    (from, to)
                }
                HistoryDescriptor::Vector { from, to } => {
                    // Cross-output vectors store both ends against the whole desktop.
                    let from = NormPoint::from(from).to_pixel(workspace).ok()?;
                    let to = NormPoint::from(to).to_pixel(workspace).ok()?;
                    if !displays.get(index as usize)?.bounds.contains(to.0, to.1)
                        || !displays.iter().any(|m| m.bounds.contains(from.0, from.1))
                    {
                        return None;
                    }
                    (from, to)
                }
            };
            legs.push(Leg {
                ordinal: i + 1,
                from,
                to,
            });
            previous = Some((index, to));
        }
        (!legs.is_empty()).then_some(Self { legs, started })
    }

    pub(super) fn paint(&self, now: Instant, cues: &mut Cues) -> bool {
        const TRAVEL: u128 = 440;
        const ARRIVAL: u128 = 360;
        const PERIOD: u128 = TRAVEL + ARRIVAL;
        let elapsed = now.saturating_duration_since(self.started).as_millis();
        let index = (elapsed / PERIOD) as usize;
        if index >= self.legs.len() {
            return false;
        }
        *cues = Cues::default();
        let phase = elapsed % PERIOD;
        for (i, &Leg { ordinal, from, to }) in self
            .legs
            .iter()
            .enumerate()
            .take(index + 1)
            .skip(index.saturating_sub(2))
        {
            let arrival = if from == to { 0 } else { TRAVEL };
            let landed = i < index || phase >= arrival;
            let end = if landed {
                to
            } else {
                let t = phase as f64 / TRAVEL as f64;
                let ease = t * t * (3. - 2. * t);
                let axis =
                    |a: i32, b: i32| (a as f64 + (b as f64 - a as f64) * ease).round() as i32;
                (axis(from.0, to.0), axis(from.1, to.1))
            };
            if from != end {
                cues.paths.push((from, end));
            }
            if landed {
                cues.badges.push((end, ordinal));
                if i == index && phase - arrival < ARRIVAL {
                    cues.landing = Some((end, (phase - arrival) as f32 / ARRIVAL as f32));
                }
            }
        }
        true
    }
}

/// One pending sample per kind, in sequence order. The producer only tries
/// the lock once. Wake notifications coalesce independently of the samples.
#[derive(Default)]
pub(super) struct FeedbackInbox {
    generation: u64,
    seq: Option<u64>,
    pending: Vec<HudCue>,
}

impl FeedbackInbox {
    pub(super) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
    pub(super) fn push(&mut self, cue: HudCue) {
        if cue.generation_id != self.generation || self.seq.is_some_and(|seq| seq >= cue.seq) {
            return;
        }
        self.seq = Some(cue.seq);
        self.pending
            .retain(|old| std::mem::discriminant(&old.kind) != std::mem::discriminant(&cue.kind));
        self.pending.push(cue);
    }

    pub(super) fn drain(&mut self, generation: u64) -> Vec<HudCue> {
        if generation != self.generation {
            self.generation = generation;
            self.seq = None;
            self.pending.clear();
        }
        std::mem::take(&mut self.pending)
    }
}

#[derive(Default, PartialEq)]
pub(in crate::overlay) struct Cues {
    pub pointing: Option<Point>,
    pub trail: Vec<(Point, f32)>,
    pub landing: Option<(Point, f32)>,
    pub paths: Vec<(Point, Point)>,
    pub badges: Vec<(Point, usize)>,
    pub target: Option<(HudTarget, f32)>,
    pub drag: Option<(Point, Point)>,
    pub ripple: Option<(Point, f32)>,
    pub shortcut: Option<String>,
    pub reply: Option<std::sync::Arc<str>>,
}

#[derive(Default)]
pub(in crate::overlay) struct Animation {
    pub partial: String,
    phase: Option<(HudPhase, Instant)>,
    target: Option<(HudTarget, Instant)>,
    finished: Option<Instant>,
    drag: Option<(Point, Point, Instant)>,
    click: Option<(Point, Instant)>,
    shortcut: Option<(String, Instant)>,
}

impl Animation {
    pub(super) fn accept(&mut self, state: &PillState, cue: HudCue, partial_canvas: bool) {
        if *state == PillState::Listening {
            if let HudCueKind::Partial(text) = cue.kind {
                self.partial = text;
            }
            return;
        }
        if *state != PillState::Running {
            return;
        }
        match cue.kind {
            HudCueKind::Partial(_) | HudCueKind::Pointer { .. } => {}
            HudCueKind::Phase(p) => {
                self.phase = Some((p, cue.at));
                if p != HudPhase::Dragging {
                    self.drag = None;
                }
            }
            HudCueKind::Target(t) => {
                self.target = Some((t, cue.at));
                self.finished = None;
            }
            HudCueKind::Drag { from, to } => {
                // Full-frame surfaces keep one vector for the gesture. The
                // release receipt supplies the final target independently.
                if !partial_canvas
                    && let Some((origin, _, at)) = &mut self.drag
                    && *origin == from
                {
                    *at = cue.at;
                } else {
                    self.drag = Some((from, to, cue.at));
                }
            }
            HudCueKind::Click { at } => self.click = Some((at, cue.at)),
            HudCueKind::Shortcut(text) => self.shortcut = Some((text, cue.at)),
            HudCueKind::ActionFinished => {
                self.drag = None;
                self.finished = Some(cue.at);
                self.phase = None;
            }
        }
    }

    pub(super) fn finish_turn(&mut self) {
        *self = Self {
            click: self.click,
            shortcut: self.shortcut.take(),
            ..Self::default()
        };
    }

    pub(super) fn phase(&self) -> Option<HudPhase> {
        self.phase.map(|(phase, _)| phase)
    }

    pub(super) fn expire_phase(&mut self, now: Instant) -> bool {
        self.phase
            .take_if(|(_, at)| now.saturating_duration_since(*at) >= ACTION_TTL)
            .is_some()
    }

    pub(super) fn active(&self) -> bool {
        self.target.is_some()
            || self.click.is_some()
            || self.shortcut.is_some()
            || self.drag.is_some()
            || self.phase.is_some()
    }

    pub(super) fn cues(&mut self, now: Instant, animate: bool) -> Cues {
        let elapsed = |start| now.saturating_duration_since(start).as_secs_f32();
        let fade = self.finished.map_or(0., |t| elapsed(t) / 0.22);
        // The inbox is deliberately lossy. Bound stale locks even if the
        // verifier stalls or ActionFinished is dropped.
        if self
            .drag
            .is_some_and(|(_, _, at)| now.saturating_duration_since(at) >= ACTION_TTL)
        {
            self.drag = None;
        }
        if fade >= 1.
            || self
                .target
                .is_some_and(|(_, at)| now.saturating_duration_since(at) >= ACTION_TTL)
        {
            self.target = None;
        }
        if self.click.is_some_and(|(_, t)| elapsed(t) >= 0.32) {
            self.click = None;
        }
        if self
            .shortcut
            .as_ref()
            .is_some_and(|(_, t)| elapsed(*t) >= 1.1)
        {
            self.shortcut = None;
        }
        Cues {
            target: self
                .target
                .map(|(target, _)| (target, if animate { 1. - fade } else { 1. })),
            drag: self.drag.map(|(from, to, _)| (from, to)),
            ripple: self.click.map(|(point, t)| (point, elapsed(t) / 0.32)),
            shortcut: self.shortcut.as_ref().map(|(s, _)| s.clone()),
            ..Default::default()
        }
    }
}

// Shadows go on the click-through plane. Rebuild just their old and new
// patches when a silhouette changes. Moving the helmet never touches them.
fn shadow(
    pixels: &mut Pixmap,
    bounds: Rect,
    radius: u32,
    s: f32,
    workspace: Rect,
) -> Option<(Rect, Pixmap)> {
    let pad = (12. * s).ceil() as u32;
    let dy = (3. * s).round() as i32;
    let patch = layout::intersection(
        Rect {
            x: bounds.x.saturating_sub_unsigned(pad),
            y: bounds.y.saturating_sub_unsigned(pad).saturating_add(dy),
            width: bounds.width + 2 * pad,
            height: bounds.height + 2 * pad,
        },
        workspace,
    )?;
    let local = Rect {
        x: patch.x - workspace.x,
        y: patch.y - workspace.y,
        ..patch
    };
    let before = pixels.clone_rect(tiny_skia::IntRect::from_xywh(
        local.x,
        local.y,
        patch.width,
        patch.height,
    )?)?;
    let r = radius as f32;
    let (w, h) = (bounds.width as f32 / 2., bounds.height as f32 / 2.);
    let stride = pixels.width() as usize;
    for row in 0..patch.height {
        let y = (patch.y - bounds.y) as f32 + row as f32 + 0.5 - h;
        let start = (local.y as u32 + row) as usize * stride + local.x as usize;
        for (i, pixel) in pixels.pixels_mut()[start..start + patch.width as usize]
            .iter_mut()
            .enumerate()
        {
            let x = ((patch.x - bounds.x) as f32 + i as f32 + 0.5 - w).abs() - w + r;
            let edge = y.abs() - h + r;
            if x.max(0.).powi(2) + edge.max(0.).powi(2) <= r * r || pixel.alpha() != 0 {
                continue;
            }
            let offset = (y - dy as f32).abs() - h + r;
            // Integrated Gaussian across the rounded edge, sigma 4 LU.
            let z = (x.max(0.).hypot(offset.max(0.)) - r) / (4. * s);
            let a = (28. * (1. - (0.797885 * (z + 0.044715 * z.powi(3))).tanh())).round() as u8;
            *pixel = tiny_skia::PremultipliedColorU8::from_rgba(0, 0, 0, a).unwrap();
        }
    }
    Some((local, before))
}

/// Restore the previous patches from the immutable annotation layer before
/// painting any new marks. A distant jump never dirties the gap between them.
pub(super) struct Canvas {
    base: Pixmap,
    pub pixels: Pixmap,
    previous: Vec<Rect>,
    cues: Cues,
    geometry: Option<(Rect, Rect, f32)>,
    shadows: [Option<(Rect, u32)>; 2],
    clean: Vec<(Rect, Pixmap)>,
}

impl Canvas {
    pub(super) fn new(base: Pixmap) -> Self {
        Self {
            pixels: base.clone(),
            base,
            previous: Vec::new(),
            cues: Cues::default(),
            geometry: None,
            shadows: [None, None],
            clean: vec![],
        }
    }

    pub(super) fn update(
        &mut self,
        renderer: &mut Renderer,
        cues: Cues,
        workspace: Rect,
        layout: &PillLayout,
        chrome: &Chrome,
    ) -> Vec<Rect> {
        // Shortcut badges and reply cards are positioned relative to the HUD.
        // Moving the companion cannot dirty a stationary pointer or a pinned target.
        let dock = if cues.shortcut.is_some() || cues.reply.is_some() {
            layout.bounds
        } else {
            layout.host
        };
        let geometry = (dock, layout.host, layout.scale);
        let dock_changed = self.geometry.replace(geometry) != Some(geometry);
        let shadows = if cfg!(target_os = "macos") {
            [None, None]
        } else {
            [
                (!chrome.compact).then_some((layout.bounds, layout.radius())),
                chrome.view.as_ref().map(|v| (v.bounds, v.radius_px)),
            ]
        };
        if self.cues == cues && !dock_changed && self.shadows == shadows {
            return vec![];
        }
        let mut damage = std::mem::take(&mut self.previous);
        if self.shadows != shadows {
            for (rect, patch) in self.clean.drain(..).rev() {
                let style = tiny_skia::PixmapPaint {
                    blend_mode: tiny_skia::BlendMode::Source,
                    ..Default::default()
                };
                self.base.draw_pixmap(
                    rect.x,
                    rect.y,
                    patch.as_ref(),
                    &style,
                    tiny_skia::Transform::identity(),
                    None,
                );
                damage.push(rect);
            }
            for (bounds, radius) in shadows.into_iter().flatten() {
                if let Some((rect, patch)) =
                    shadow(&mut self.base, bounds, radius, layout.scale, workspace)
                {
                    damage.push(rect);
                    self.clean.push((rect, patch));
                }
            }
            self.shadows = shadows;
        }
        let stride = self.base.width() as usize;
        for r in &damage {
            for y in r.y as usize..r.y as usize + r.height as usize {
                let start = y * stride + r.x as usize;
                let range = start..start + r.width as usize;
                self.pixels.pixels_mut()[range.clone()].copy_from_slice(&self.base.pixels()[range]);
            }
        }
        self.previous = renderer.cues(&mut self.pixels, &cues, workspace, layout);
        for r in &self.previous {
            if !damage.contains(r) {
                damage.push(*r);
            }
        }
        self.cues = cues;
        damage
    }
}

#[test]
fn trail_evicts_oldest_samples_and_expires_at_700_ms() {
    let mut trail = MotionTrail::default();
    trail.reset(Some(7));
    let now = Instant::now();
    trail.push(
        &HudCue {
            generation_id: 7,
            seq: 0,
            at: now,
            kind: HudCueKind::Pointer { at: (0, 0) },
        },
        (0, 0),
    );
    assert!(!trail.has_samples());
    trail.enable(true);
    for seq in 0..=TRAIL_CAPACITY as u64 {
        let at = (seq as i32, 0);
        trail.push(
            &HudCue {
                generation_id: 7,
                seq,
                at: now,
                kind: HudCueKind::Pointer { at },
            },
            at,
        );
    }
    let mut frame = Cues::default();
    trail.paint(now + Duration::from_millis(699), &mut frame);
    assert_eq!(frame.trail.len(), TRAIL_CAPACITY);
    assert_eq!(frame.trail[0].0, (1, 0));
    let mut frame = Cues::default();
    trail.paint(now + Duration::from_millis(700), &mut frame);
    assert!(frame.trail.is_empty() && frame.landing.is_none());
}

impl Animation {
    pub(super) fn direction(&self, sprite: Rect) -> (f32, f32) {
        let Some((x, y)) = self
            .drag
            .map(|(_, to, _)| to)
            .or_else(|| self.target.map(|(t, _)| t.point))
            .or_else(|| self.click.map(|(p, _)| p))
        else {
            return (1., 0.);
        };
        let dx = (x - sprite.x) as f32 - sprite.width as f32 / 2.;
        let dy = (y - sprite.y) as f32 - sprite.height as f32 / 2.;
        let len = dx.hypot(dy).max(1.);
        (dx / len, dy / len)
    }

    pub(super) fn deadline(&self, frame: Instant, partial: bool) -> Option<Instant> {
        let impact = |at: Instant, ms: u64| {
            if partial {
                frame
            } else {
                at + Duration::from_millis(ms)
            }
        };
        [
            self.phase.map(|(_, at)| at + ACTION_TTL),
            self.drag.map(|(_, _, at)| at + ACTION_TTL),
            self.click.map(|_| frame),
            self.shortcut
                .as_ref()
                .map(|(_, at)| *at + Duration::from_millis(1100)),
            self.target.map(|(_, at)| {
                self.finished
                    .map_or(at + ACTION_TTL, |end| impact(end, 220))
            }),
        ]
        .into_iter()
        .flatten()
        .min()
    }
}
