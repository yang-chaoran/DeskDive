use super::*;
use crate::config::HudAnchor;
use crate::daemon::{AgentPermissionDecision, AgentPermissionRequest};
use crate::i18n::{I18nCatalog, Locale, MsgKey};
use crate::recording::{RecordingState, RecordingStatus};
use crate::ui_copy::*;
use cosmic_text::{FontSystem, Weight};

// Keep AppKit's bottom-left point coordinates out of the pixel layout.
#[cfg(any(target_os = "macos", test))]
pub(super) mod appkit_geometry {
    pub fn top_inset(
        (y, height): (f64, f64),
        (visible_y, visible_height): (f64, f64),
        safe_top: f64,
        scale: f64,
    ) -> u32 {
        let menu = (y + height) - (visible_y + visible_height);
        (menu.max(safe_top).max(0.0) * scale.max(0.0)).ceil() as u32
    }

    pub fn flip_y(primary_height: f64, top: f64, height: f64) -> f64 {
        primary_height - top - height
    }

    pub fn local_pixel(x: f64, y: f64, height: f64, scale: f64) -> (i32, i32) {
        (
            (x * scale).floor() as i32,
            ((height - y) * scale).floor() as i32,
        )
    }
}

impl PillState {
    pub fn status(&self) -> &'static str {
        match self {
            Self::Ready => STATUS_READY,
            Self::Listening => STATUS_LISTENING,
            Self::Running => STATUS_RUNNING,
            Self::Paused => STATUS_PAUSED,
            Self::Editing => STATUS_EDITING,
            Self::Reviewing(_) => STATUS_REVIEWING,
            Self::Terminated => STATUS_TERMINATED,
        }
    }

    pub fn countdown(&self, now: Instant) -> Option<String> {
        self.review_timer(now, false)
    }

    pub(super) fn review_timer(&self, now: Instant, compact: bool) -> Option<String> {
        let seconds = self.review_seconds(now)?;
        Some(if compact {
            format!("{seconds}s")
        } else {
            FMT_AUTO_CANCEL.replace("{}", &seconds.to_string())
        })
    }

    pub(super) fn review_seconds(&self, now: Instant) -> Option<u64> {
        let Self::Reviewing(prompt) = self else {
            return None;
        };
        let remaining = prompt.deadline.saturating_duration_since(now);
        Some(remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0))
    }
}

#[derive(Clone, Debug)]
pub(super) struct CardLayout {
    pub title: String,
    pub timer: Option<Rect>,
    pub detail: String,
    pub summary: Rect,
    recording_summary: Rect,
    pub accept: &'static str,
    pub decline: &'static str,
    pub scroll: u32,
    pub overflow: u32,
}

impl CardLayout {
    /// The same clipped detail rectangle used for drawing, in client pixels.
    pub(super) fn detail_viewport(&self, scale: f32) -> Rect {
        let mut viewport = self.summary;
        let bottom = self
            .summary
            .y
            .saturating_add_unsigned(self.summary.height)
            .saturating_sub_unsigned(self.overflow);
        if bottom < self.summary.y + render::line_height(scale) as i32 {
            viewport.y = self
                .summary
                .y
                .saturating_sub_unsigned(self.scroll)
                .max((14. * scale).round() as i32);
        }
        viewport.height = bottom.saturating_sub(viewport.y).max(0) as u32;
        viewport
    }

    pub fn scroll_by(&mut self, rows: i32, scale: f32) -> bool {
        let next = self
            .scroll
            .saturating_add_signed(rows.saturating_mul(render::line_height(scale) as i32))
            .min(self.overflow);
        let changed = self.scroll != next;
        self.scroll = next;
        changed
    }
}

fn line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn review_text(
    c: I18nCatalog,
    d: &ReviewDetails,
    preview: Option<&ConfirmPreview>,
) -> (String, String) {
    use crate::desktop::MouseButton;
    use MsgKey::*;
    use ReviewAction::*;
    let mut title = match &d.action {
        StillExport => c.text(ReviewStillExport).into(),
        Move => c.text(ReviewMove).into(),
        Click { button, count } => c
            .text(ReviewClick)
            .replace(
                "{button}",
                c.text(match button {
                    MouseButton::Left => ReviewLeftButton,
                    MouseButton::Middle => ReviewMiddleButton,
                    MouseButton::Right => ReviewRightButton,
                }),
            )
            .replace("{count}", &count.to_string()),
        Drag => c.text(ReviewDrag).into(),
        Scroll { delta } => c.text(ReviewScroll).replace("{delta}", &delta.to_string()),
        Key { chord } => c
            .text(ReviewKey)
            .replace("{chord}", &line(&chord.join("+"))),
        Text { characters } => c
            .text(ReviewText)
            .replace("{count}", &characters.to_string()),
        Paste { characters: None } => c.text(ReviewPaste).into(),
        Paste {
            characters: Some(n),
        } => c.text(ReviewPasteText).replace("{count}", &n.to_string()),
        Wait { ms } => c.text(ReviewWait).replace("{ms}", &ms.to_string()),
        LaunchApp => c.text(ReviewLaunchApp).into(),
        OpenUrl => c.text(ReviewOpenUrl).into(),
        FocusWindow => c.text(ReviewFocusWindow).into(),
        Block { steps } => c.text(ReviewBlock).replace("{count}", &steps.to_string()),
    };
    if let Some(target) = d.target.as_deref().map(line).filter(|s| !s.is_empty()) {
        let target = if matches!(d.action, OpenUrl) {
            target.split(['?', '#']).next().unwrap_or_default()
        } else {
            &target
        };
        title.push_str(&format!("  {target}"));
    }
    let mut context = Vec::new();
    if let Some(app) = d.application.as_deref().map(line).filter(|s| !s.is_empty()) {
        context.push(c.text(ReviewUnknownFocus).replace("{application}", &app));
    }
    if let Some(index) = d.display {
        context.push(
            c.text(ReviewDisplay)
                .replace("{number}", &index.saturating_add(1).to_string()),
        );
    }
    if let Some(preview) = preview {
        let point = |(x, y): (i32, i32)| {
            c.text(ReviewPoint)
                .replace("{x}", &x.to_string())
                .replace("{y}", &y.to_string())
        };
        context.push(match preview.geometry {
            PreviewGeometry::Target(target) => point(target.point),
            PreviewGeometry::Drag { from, to } => c
                .text(ReviewVector)
                .replace("{from}", &point(from))
                .replace("{to}", &point(to)),
        });
    }
    let mut lines = Vec::new();
    if !context.is_empty() {
        lines.push(context.join("  ·  "));
    }
    if let Some(effect) = d.effect.as_deref().map(line).filter(|s| !s.is_empty()) {
        lines.push(c.text(ReviewEffect).replace("{effect}", &effect));
    }
    lines.push(c.text(ReviewClickHint).to_owned());
    (title, lines.join("\n"))
}

/// Global face, local controls. Layout, paint and native input use the same pixels.
#[derive(Debug, Clone)]
pub struct PillLayout {
    pub bounds: Rect,
    pub scale: f32,
    pub orb: Rect,
    pub editor: Option<Rect>,
    pub stop: Option<Rect>,
    pub resume: Option<Rect>,
    pub confirm: Option<Rect>,
    pub cancel: Option<Rect>,
    pub(super) card: Option<CardLayout>,
    pub(super) permission: Option<(u64, AgentPermissionRequest)>,
    pub(super) status: Rect,
    pub(super) notice: Option<MsgKey>,
    pub(super) host: Rect,
    pub(super) locale: Locale,
    pub(super) muted: bool,
    pub(super) recording: Option<RecordingMark>,
    live_width: u32,
}

#[derive(Debug, Clone)]
pub(super) struct RecordingMark {
    pub elapsed: String,
    pub paused: bool,
}

pub(super) fn intersection(a: Rect, b: Rect) -> Option<Rect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right =
        a.x.saturating_add_unsigned(a.width)
            .min(b.x.saturating_add_unsigned(b.width));
    let bottom =
        a.y.saturating_add_unsigned(a.height)
            .min(b.y.saturating_add_unsigned(b.height));
    (right > x && bottom > y).then(|| Rect {
        x,
        y,
        width: right.abs_diff(x),
        height: bottom.abs_diff(y),
    })
}

impl InputShape {
    pub(super) fn contains(self, x: i32, y: i32) -> bool {
        let b = self.rect;
        if !b.contains(x, y) {
            return false;
        }
        let r = self.radius_px.min(b.width / 2).min(b.height / 2) as f32;
        let dx = (x - b.x) as f32 + 0.5;
        let dy = (y - b.y) as f32 + 0.5;
        let dx = dx - dx.clamp(r, b.width as f32 - r);
        let dy = dy - dy.clamp(r, b.height as f32 - r);
        dx * dx + dy * dy <= r * r
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct InteractiveLayout {
    bounds: Rect,
    editor: Option<Rect>,
    resume: Option<Rect>,
    orb: Rect,
    pub stop: Option<(Rect, Rect)>,
    pub confirm: Option<(Rect, Rect)>,
    cancel: Option<Rect>,
    pub permission_id: Option<u64>,
    pub review: Option<(u64, u64)>,
}

pub(super) const REPLY_MAX_LOGICAL_WIDTH: f32 = 620.0;
pub(super) const REPLY_MIN_LOGICAL_WIDTH: f32 = 220.0;
pub(super) const REPLY_MAX_LINES: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReplyCardLayout {
    pub bounds: Rect,
    pub viewport: Rect,
    pub text: String,
    pub inner_width: u32,
    pub scroll_y: u32,
    pub overflow_px: u32,
    pub total_lines: usize,
    pub visible_lines: usize,
}

pub(super) fn sanitize_reply_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' => out.push('\n'),
            '\t' => out.push_str("  "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.trim().to_owned()
}

pub const DEFAULT_TOP_OFFSET: u32 = 18;

fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
    Rect {
        x: x as i32,
        y: y as i32,
        width,
        height,
    }
}

impl PillLayout {
    pub fn new(scene: &Scene, host: Rect) -> Self {
        Self::with_top_offset(scene, host, DEFAULT_TOP_OFFSET)
    }

    pub fn with_top_offset(scene: &Scene, host: Rect, top_offset: u32) -> Self {
        Self::with_options(
            scene,
            host,
            HudOptions {
                top_offset,
                ..Default::default()
            },
        )
    }

    pub fn with_options(scene: &Scene, host: Rect, options: HudOptions) -> Self {
        Self::live(scene, host, options, &HudPresentation::None)
    }

    pub(super) fn live(
        scene: &Scene,
        host: Rect,
        options: HudOptions,
        presentation: &HudPresentation,
    ) -> Self {
        Self::live_with_fonts(
            scene,
            host,
            options,
            presentation,
            &mut render::font_system(),
        )
    }

    pub(super) fn live_with_fonts(
        scene: &Scene,
        host: Rect,
        options: HudOptions,
        presentation: &HudPresentation,
        fonts: &mut FontSystem,
    ) -> Self {
        Self::layout(scene, host, options, presentation, fonts, true, None)
    }

    pub(super) fn layout(
        scene: &Scene,
        host: Rect,
        options: HudOptions,
        presentation: &HudPresentation,
        fonts: &mut FontSystem,
        can_edit: bool,
        notice: Option<MsgKey>,
    ) -> Self {
        let c = I18nCatalog::new(options.locale);
        let state = &scene.pill;
        let trusted = matches!(presentation, HudPresentation::Trusted(_))
            || matches!(state, PillState::Reviewing(_));
        let requested = options
            .scale
            .filter(|s| s.is_finite())
            .unwrap_or(1.)
            .clamp(0.5, 3.);
        let s = requested
            .min(host.width.max(1) as f32 / if trusted { 280. } else { 204. })
            .min(host.height.max(1) as f32 / if trusted { 200. } else { 44. });
        let px = |n: u32| (s * n as f32).round() as u32;
        let empty = rect(0, 0, 0, 0);
        let mut l = Self {
            bounds: empty,
            scale: s,
            host,
            orb: empty,
            status: empty,
            notice,
            editor: None,
            stop: None,
            resume: None,
            confirm: None,
            cancel: None,
            card: None,
            permission: None,
            locale: options.locale,
            muted: false,
            recording: None,
            live_width: 0,
        };
        let stop_w = (34.
            + (render::measure_text(fonts, c.text(MsgKey::BtnStop), None, s, Weight::SEMIBOLD).0
                as f32
                / s))
            .ceil() as u32;
        let stop_w = stop_w.max(68);
        if trusted {
            l.trusted_card(state, presentation, fonts, px(stop_w));
        } else {
            use MsgKey::*;
            let label_width = |fonts: &mut FontSystem, key| {
                (render::measure_text(fonts, c.text(key), None, s, Weight::SEMIBOLD).0 as f32 / s)
                    .ceil() as u32
            };
            let stopped = *state == PillState::Terminated;
            let editing = *state == PillState::Editing;
            let paused = *state == PillState::Paused;
            let mut labels = [
                StatusReady,
                StatusListening,
                StatusMicMuted,
                StatusRunning,
                StatusPausedShort,
                PhaseThinking,
                PhaseLocating,
                PhaseMoving,
                PhaseClicking,
                PhaseDragging,
                PhaseScrolling,
                PhaseTyping,
                PhaseChecking,
            ];
            if let Some(key) = notice {
                labels.fill(key);
            } else if stopped {
                labels.fill(StatusStopped);
            }
            let longest = labels
                .iter()
                .map(|&k| label_width(fonts, k))
                .max()
                .unwrap()
                .max(72);
            let available = (host.width as f32 / s).floor() as u32;
            let secondary = !stopped && (can_edit || paused) && 94 + longest + stop_w <= available;
            let reserved = if stopped {
                54
            } else if secondary {
                94 + stop_w
            } else {
                54 + stop_w
            };
            let live_w = (reserved + longest).min(available);
            let w = if editing { 448.min(available) } else { live_w };
            let h = if !editing && live_w < reserved + longest && host.height >= px(64) {
                64
            } else {
                44
            };
            l.bounds = rect(0, 0, px(w), px(h));
            l.live_width = px(live_w);
            let control = |x: u32, width: u32| {
                rect(
                    px(x),
                    px((h - 32) / 2),
                    px(x + width) - px(x),
                    px((h + 32) / 2) - px((h - 32) / 2),
                )
            };
            l.orb = control(5, 32);
            l.status = rect(px(36), 0, px(w - reserved + 36) - px(36), px(h));
            if !stopped {
                let x = w - 6 - stop_w;
                l.stop = Some(control(x, stop_w));
                if editing {
                    l.editor = Some(control(36, x - 48));
                } else if secondary {
                    let action = control(x - 40, 32);
                    if paused {
                        l.resume = Some(action);
                    } else {
                        l.editor = Some(action);
                    }
                }
            }
            l.place_pill(options.top_offset, None, None);
            return l;
        }
        let room = host.height.saturating_sub(l.bounds.height);
        let left = host.width.saturating_sub(l.bounds.width) / 2;
        l.bounds.x = host.x.saturating_add_unsigned(left);
        let clear_y = px(8);
        // Only a height-capped card needs to override a zero top offset.
        let min_top = if room == 2 * clear_y { clear_y } else { 0 };
        let max_top = if room >= 2 * clear_y {
            room - clear_y
        } else {
            room
        };
        let top = options.top_offset.clamp(min_top, max_top);
        l.bounds.y = host.y.saturating_add_unsigned(top);
        if let HudPresentation::Trusted(TrustedPresentation::DesktopReview {
            preview: Some(preview),
            ..
        }) = presentation
        {
            let covered = |(x, y)| l.bounds.contains(x, y);
            if match preview.geometry {
                PreviewGeometry::Target(t) => covered(t.point),
                PreviewGeometry::Drag { from, to } => covered(from) || covered(to),
            } {
                l.bounds.y = host.y.saturating_add_unsigned(if top < room / 2 {
                    room.saturating_sub(top).min(max_top)
                } else {
                    min_top
                });
            }
        }
        l
    }

    /// Move the surface only. All control rectangles stay in bitmap coordinates.
    pub(super) fn place_pill(
        &mut self,
        top_offset: u32,
        anchor: Option<HudAnchor>,
        drag: Option<(i32, i32)>,
    ) {
        use HudAnchor::*;
        let host = self.host;
        let dx = host.width.saturating_sub(self.bounds.width);
        let dy = host.height.saturating_sub(self.bounds.height);
        if let Some((x, y)) = drag {
            self.bounds.x = x.clamp(host.x, host.x.saturating_add_unsigned(dx));
            self.bounds.y = y.clamp(host.y, host.y.saturating_add_unsigned(dy));
            return;
        }
        let left = match anchor {
            Some(TopLeft | MiddleLeft | BottomLeft) => 0,
            Some(_) => dx,
            // Keep the live Stop edge when the editor or transcript grows.
            None => (host.width.saturating_sub(self.live_width) / 2 + self.live_width)
                .saturating_sub(self.bounds.width),
        };
        let top = match anchor {
            Some(MiddleLeft | MiddleRight) => dy / 2,
            Some(BottomLeft | BottomRight) => dy,
            _ => top_offset.min(dy),
        };
        self.bounds.x = host.x.saturating_add_unsigned(left);
        self.bounds.y = host.y.saturating_add_unsigned(top);
    }

    /// Grow into the usable space to the left of Stop. Translate the local
    /// controls by exactly the same physical pixels, even at fractional DPI.
    pub(super) fn speech_width(&mut self, fraction: f32) -> bool {
        let available = self.bounds.x.abs_diff(self.host.x) + self.bounds.width;
        let cap = ((448. * self.scale).round() as u32).min(available);
        let extra = cap.saturating_sub(self.live_width);
        let width = self.live_width + (extra as f32 * fraction).round() as u32;
        let delta = width as i32 - self.bounds.width as i32;
        self.bounds.x -= delta;
        self.bounds.width = width;
        self.status.width = self.status.width.saturating_add_signed(delta);
        for control in self.editor.iter_mut().chain(&mut self.stop) {
            control.x += delta;
        }
        width < cap
    }

    pub(super) fn update_recording(&mut self, recording: &RecordingStatus) {
        self.recording = recording.is_active().then(|| RecordingMark {
            elapsed: recording.formatted_elapsed(),
            paused: recording.state == RecordingState::ProtectedPaused,
        });
    }

    pub(super) fn reserve_recording(&mut self, state: &PillState) {
        let px = |n: f32| (self.scale * n).round() as u32;
        if let Some(card) = &mut self.card {
            // Keep the original viewport and footer. Additional wrapped lines
            // are reachable through the card's existing scroll region.
            card.overflow += card
                .recording_summary
                .height
                .saturating_sub(card.summary.height);
            card.summary = card.recording_summary;
            return;
        }
        // Use a second baseline in the leading zone. Neither the desktop
        // bounds nor the local action targets depend on the elapsed digits.
        self.status.height = self.bounds.height.saturating_sub(px(16.));
        if *state == PillState::Editing
            && let Some(field) = &mut self.editor
        {
            field.y = px(2.) as i32;
            field.height = px(24.);
        }
    }

    pub(super) fn radius(&self) -> u32 {
        (if self.card.is_some() { 18. } else { 22. } * self.scale).round() as u32
    }

    pub(super) fn local_point(&self, (x, y): (i32, i32)) -> (i32, i32) {
        (
            x.saturating_sub(self.bounds.x),
            y.saturating_sub(self.bounds.y),
        )
    }

    pub(super) fn contains(&self, x: i32, y: i32) -> bool {
        InputShape {
            rect: rect(0, 0, self.bounds.width, self.bounds.height),
            radius_px: self.radius(),
        }
        .contains(x, y)
    }
    fn trusted_card(
        &mut self,
        state: &PillState,
        presentation: &HudPresentation,
        fonts: &mut FontSystem,
        stop_w: u32,
    ) {
        use MsgKey::*;
        let c = I18nCatalog::new(self.locale);
        let s = self.scale;
        let px = |n: u32| (s * n as f32).round() as u32;
        let (title, detail, accept, decline, allow) =
            if let HudPresentation::Trusted(TrustedPresentation::AgentPermission {
                presentation_id,
                uplink_name,
                request,
            }) = presentation
            {
                self.permission = Some((*presentation_id, request.clone()));
                let title = c.text(ReviewUplink).replace("{name}", &line(uplink_name));
                let mut detail = line(&request.title);
                if detail.is_empty() {
                    detail = c.text(ReviewRequestUntitled).into();
                }
                (
                    title,
                    detail,
                    BtnAllowOnce,
                    BtnDeny,
                    request.allow_once.as_ref().is_some_and(|id| {
                        !id.trim().is_empty() && Some(id) != request.reject_once.as_ref()
                    }),
                )
            } else {
                let (prompt, preview) = match presentation {
                    HudPresentation::Trusted(TrustedPresentation::DesktopReview {
                        prompt,
                        preview,
                    }) => (prompt, preview.as_ref()),
                    _ => {
                        let PillState::Reviewing(prompt) = state else {
                            unreachable!()
                        };
                        (prompt, None)
                    }
                };
                let (title, detail) = review_text(c, &prompt.details, preview);
                (title, detail, BtnConfirm, BtnCancel, true)
            };
        let (accept, decline) = (c.text(accept), c.text(decline));
        let margin = px(18);
        let gap = px(8);
        let header_scale = s * 16. / 14.;
        let natural = render::measure_text(fonts, &title, None, header_scale, Weight::SEMIBOLD).0;
        let w = (natural + 2 * margin + stop_w + px(12))
            .clamp(px(432), px(504))
            .min(self.host.width);
        let inner = w.saturating_sub(2 * margin);
        let right = w - margin;
        let title_w = inner.saturating_sub(stop_w + px(12));
        let title_h =
            render::measure_text(fonts, &title, Some(title_w), header_scale, Weight::SEMIBOLD).1;
        let head_h = title_h.max(px(32));
        let mut button_w =
            |t| (render::measure_text(fonts, t, None, s, Weight::SEMIBOLD).0 + px(28)).max(px(80));
        let (yes, no) = (button_w(accept), button_w(decline));
        let stack = allow && yes + gap + no > inner;
        let buttons = if allow { yes + gap + no } else { no };
        let row_h = px(36);
        let timer_w = if self.permission.is_none() {
            let seconds = state
                .review_seconds(Instant::now())
                .unwrap_or_default()
                .max(99);
            render::measure_text(
                fonts,
                &c.format_auto_cancel(seconds),
                None,
                s * 13. / 14.,
                Weight::MEDIUM,
            )
            .0 + px(4)
        } else {
            0
        };
        let separate = timer_w > 0 && buttons + px(12) + timer_w > inner;
        let footer =
            row_h + if stack { row_h + gap } else { 0 } + if separate { px(26) } else { 0 };
        let body = px(14) + head_h + px(4);
        let mut summary = |width| {
            let height = render::measure_text(fonts, &detail, Some(width), s, Weight::NORMAL).1;
            rect(margin, body, width, height)
        };
        let full_summary = summary(inner);
        // Leave space for the dot, HH:MM:SS and a gap, even in the first minute.
        let recording_summary = summary(inner.saturating_sub(px(84)));
        let detail_h = full_summary.height;
        let max_height = if self.host.height > px(200) + 2 * gap {
            self.host.height - 2 * gap
        } else {
            self.host.height
        };
        let height = (body + detail_h + 2 * px(14) + footer).min(max_height);
        let bottom = height.saturating_sub(px(14) + row_h);
        let start = height.saturating_sub(px(14) + footer);
        let viewport = start.saturating_sub(px(14));
        let line_h = render::line_height(s);
        let mut scroll_bottom = viewport;
        if body + detail_h > viewport && viewport >= body + line_h {
            scroll_bottom = body + (viewport - body) / line_h * line_h;
        }
        self.bounds = rect(0, 0, w, height);
        self.status = rect(margin, px(14) + (head_h - title_h) / 2, title_w, title_h);
        self.stop = Some(rect(right - stop_w, px(14), stop_w, px(32)));
        self.confirm = allow.then(|| {
            if stack {
                rect(margin, bottom, inner, row_h)
            } else {
                rect(right - yes, bottom, yes, row_h)
            }
        });
        self.cancel = Some(if stack {
            rect(margin, bottom - row_h - gap, inner, row_h)
        } else {
            rect(right - buttons, bottom, no, row_h)
        });
        let timer = (timer_w > 0).then(|| {
            rect(
                margin,
                if separate { start } else { bottom + px(8) },
                timer_w,
                px(20),
            )
        });
        self.card = Some(CardLayout {
            title,
            detail,
            summary: full_summary,
            recording_summary,
            timer,
            accept,
            decline,
            scroll: 0,
            overflow: (body + detail_h).saturating_sub(scroll_bottom),
        });
    }

    pub(super) fn badge(&self, fonts: &mut FontSystem, text: &str) -> Rect {
        let scale = self.scale;
        let gap = (10. * scale).round() as i32;
        let (width, height) = render::label_size(fonts, text, scale, self.host, false);
        let b = self.bounds;
        let max_x = self.host.x.saturating_add_unsigned(self.host.width - width);
        let max_y = self
            .host
            .y
            .saturating_add_unsigned(self.host.height - height);
        let x =
            b.x.saturating_add((b.width as i32 - width as i32) / 2)
                .clamp(self.host.x, max_x);
        let below_edge = b.y.saturating_add_unsigned(b.height);
        let above = b.y.saturating_sub_unsigned(height).saturating_sub(gap);
        let y = if below_edge.saturating_add(gap) <= max_y {
            below_edge.saturating_add(gap)
        } else if below_edge <= max_y {
            max_y
        } else if above >= self.host.y {
            above
        } else if b.y.saturating_sub_unsigned(height) >= self.host.y {
            self.host.y
        } else {
            above.max(self.host.y)
        };
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    pub(super) fn reply_card(
        &self,
        fonts: &mut FontSystem,
        raw_text: &str,
    ) -> Option<ReplyCardLayout> {
        let text = sanitize_reply_text(raw_text);
        if text.is_empty() || self.host.width < 40 || self.host.height < 28 {
            return None;
        }
        let s = self.scale;
        let px = |n: f32| (n * s).round() as u32;
        let gap = (10. * s).round() as i32;
        let edge = px(12.).min(self.host.width / 16).min(self.host.height / 16);
        let usable_w = self.host.width.saturating_sub(2 * edge).max(1);
        let usable_h = self.host.height.saturating_sub(2 * edge).max(1);

        let pad_left = px(18.).min(usable_w / 6);
        let pad_right = px(16.).min(usable_w / 6);
        let pad_y = px(12.).min(usable_h / 6);
        let max_card_w = px(REPLY_MAX_LOGICAL_WIDTH).min(usable_w).max(1);
        let min_card_w = px(REPLY_MIN_LOGICAL_WIDTH).min(max_card_w);
        let max_inner_w = max_card_w.saturating_sub(pad_left + pad_right).max(1);

        let buffer = render::wrap_text(fonts, &text, Some(max_inner_w), s, Weight::NORMAL);
        let line_h = render::line_height(s);
        let mut line_tops = Vec::<u32>::new();
        let mut line_bottoms = Vec::<u32>::new();
        let mut natural_w = 0_u32;
        for run in buffer.layout_runs() {
            natural_w = natural_w.max(run.line_w.ceil() as u32);
            line_tops.push(run.line_top.floor().max(0.) as u32);
            line_bottoms.push((run.line_top + run.line_height).ceil().max(0.) as u32);
        }
        let total_lines = line_tops.len().max(1);
        let total_text_h = line_bottoms.last().copied().unwrap_or(line_h).max(line_h);

        let card_w = if total_lines > 1 {
            max_card_w
        } else {
            (natural_w.min(max_inner_w) + pad_left + pad_right + px(6.)).clamp(min_card_w, max_card_w)
        };
        let inner_width = if total_lines > 1 {
            max_inner_w
        } else {
            card_w.saturating_sub(pad_left + pad_right).max(1)
        };

        let host_line_cap = (usable_h.saturating_sub(2 * pad_y) / line_h).max(1) as usize;
        let max_lines = REPLY_MAX_LINES.min(host_line_cap).max(1);
        let visible_lines = total_lines.min(max_lines);
        let scroll_y = if total_lines > visible_lines {
            line_tops[total_lines - visible_lines]
        } else {
            0
        };
        let visible_text_h = total_text_h
            .saturating_sub(scroll_y)
            .min((visible_lines as u32) * line_h)
            .max(line_h.min(usable_h.saturating_sub(2 * pad_y).max(1)));
        let overflow_px = total_text_h.saturating_sub(visible_text_h);
        let card_h = (visible_text_h + 2 * pad_y).min(usable_h).max(1);

        let b = self.bounds;
        let min_x = self.host.x.saturating_add_unsigned(edge);
        let max_x = self
            .host
            .x
            .saturating_add_unsigned(self.host.width.saturating_sub(edge).saturating_sub(card_w))
            .max(min_x);
        let host_right = self.host.x.saturating_add_unsigned(self.host.width);
        let pill_right = b.x.saturating_add_unsigned(b.width);
        let near = px(48.) as i32;
        let raw_x = if b.x <= self.host.x.saturating_add(near)
            && pill_right < host_right.saturating_sub(near)
        {
            b.x
        } else if pill_right >= host_right.saturating_sub(near)
            && b.x > self.host.x.saturating_add(near)
        {
            pill_right.saturating_sub_unsigned(card_w)
        } else {
            b.x.saturating_add((b.width as i32 - card_w as i32) / 2)
        };
        let x = raw_x.clamp(min_x, max_x);

        let min_y = self.host.y.saturating_add_unsigned(edge);
        let max_y = self
            .host
            .y
            .saturating_add_unsigned(self.host.height.saturating_sub(edge).saturating_sub(card_h))
            .max(min_y);
        let below_y = b.y.saturating_add_unsigned(b.height).saturating_add(gap);
        let above_y = b.y.saturating_sub_unsigned(card_h).saturating_sub(gap);
        let y = if below_y <= max_y {
            below_y
        } else if above_y >= min_y {
            above_y
        } else {
            below_y.clamp(min_y, max_y)
        };

        let bounds = Rect {
            x,
            y,
            width: card_w,
            height: card_h,
        };
        let viewport = Rect {
            x: x.saturating_add_unsigned(pad_left),
            y: y.saturating_add_unsigned(pad_y),
            width: card_w.saturating_sub(pad_left + pad_right).max(1),
            height: card_h.saturating_sub(2 * pad_y).max(1),
        };
        Some(ReplyCardLayout {
            bounds,
            viewport,
            text,
            inner_width,
            scroll_y,
            overflow_px,
            total_lines,
            visible_lines,
        })
    }

    pub(super) fn interactive(&self, state: &PillState) -> InteractiveLayout {
        let local_and_screen = |r: Rect| {
            (
                r,
                Rect {
                    x: self.bounds.x.saturating_add(r.x),
                    y: self.bounds.y.saturating_add(r.y),
                    ..r
                },
            )
        };
        InteractiveLayout {
            bounds: self.bounds,
            editor: self.editor,
            resume: self.resume,
            orb: self.orb,
            stop: self.stop.map(local_and_screen),
            confirm: self.confirm.map(local_and_screen),
            cancel: self.cancel,
            permission_id: self.permission.as_ref().map(|(id, _)| *id),
            review: match state {
                PillState::Reviewing(p) => Some((p.review_id, p.presentation_id)),
                _ => None,
            },
        }
    }

    pub fn hit_test(
        &self,
        state: &PillState,
        x: i32,
        y: i32,
        now: Instant,
        source: crate::desktop::InputSource,
    ) -> Option<OverlayEvent> {
        use OverlayEvent::*;
        if !self.contains(x, y) {
            return None;
        }
        let hit = |r: Option<Rect>| r.is_some_and(|rect| rect.contains(x, y));
        if hit(self.stop) {
            return Some(StopClicked);
        }
        if let Some((presentation_id, request)) = &self.permission {
            if source != crate::desktop::InputSource::Physical {
                return None;
            }
            let decision = if hit(self.confirm) {
                AgentPermissionDecision::AllowOnce {
                    option_id: request.allow_once.clone()?,
                }
            } else if hit(self.cancel) {
                request
                    .reject_once
                    .as_ref()
                    .filter(|id| !id.trim().is_empty())
                    .map_or(AgentPermissionDecision::Cancelled, |id| {
                        AgentPermissionDecision::RejectOnce {
                            option_id: id.clone(),
                        }
                    })
            } else {
                return None;
            };
            return Some(AgentPermissionDecided {
                presentation_id: *presentation_id,
                decision,
            });
        }
        if let PillState::Reviewing(p) = state {
            if hit(self.cancel) || (hit(self.confirm) && p.deadline <= now) {
                return (source == crate::desktop::InputSource::Physical)
                    .then_some(CancelClicked(p.review_id));
            }
            if hit(self.confirm) {
                return Some(ConfirmClicked(ReviewActivation {
                    review_id: p.review_id,
                    presentation_id: p.presentation_id,
                    verified_origin: source == crate::desktop::InputSource::Physical,
                }));
            }
            return None;
        }
        // The compact surface routes its only hit through the Quick Panel.
        // It has no editor, resume control or standalone Stop button.
        self.stop?;
        if hit(self.resume) {
            return Some(ResumeClicked);
        }
        if *state != PillState::Editing && hit(self.editor) {
            return Some(BeginEdit);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_focus_review_names_the_application_in_the_localized_warning() {
        let details = ReviewDetails {
            action: ReviewAction::Text { characters: 6 },
            application: Some("Editor".into()),
            target: None,
            display: None,
            effect: None,
        };
        let c = I18nCatalog::new(crate::i18n::Locale::De);
        let (_, body) = review_text(c, &details, None);
        assert!(
            body.contains(
                &c.text(MsgKey::ReviewUnknownFocus)
                    .replace("{application}", "Editor")
            )
        );
    }

    fn scene() -> Scene {
        Scene {
            revision: 0,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1512,
                height: 982,
            },
            shapes: vec![],
            pill: PillState::Ready,
        }
    }

    #[test]
    fn top_offset_moves_the_pill_below_a_notch() {
        let workspace = Rect {
            x: 0,
            y: 0,
            width: 1512,
            height: 982,
        };
        assert_eq!(PillLayout::new(&scene(), workspace).bounds.y, 18);
        // ~32pt notch at 2x plus a small gap.
        assert_eq!(
            PillLayout::with_top_offset(&scene(), workspace, 72)
                .bounds
                .y,
            72
        );
    }

    #[test]
    fn pill_docks_on_the_host_display_not_the_virtual_desktop() {
        // A 1920x1080 primary beside a taller portrait display: the union
        // is 3000x1920, but the Pill must stay on the primary even with a
        // large offset, never in the dead space below it.
        let host = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let layout = PillLayout::with_top_offset(&scene(), host, 10_000);
        assert_eq!(layout.bounds.y + layout.bounds.height as i32, 1080);
        assert!(layout.bounds.x >= host.x);
        assert!(layout.bounds.x + layout.bounds.width as i32 <= host.x + host.width as i32);
    }

    #[test]
    fn top_offset_is_clamped_inside_the_workspace() {
        let workspace = Rect {
            x: 10,
            y: 20,
            width: 800,
            height: 100,
        };
        let layout = PillLayout::with_top_offset(&scene(), workspace, 10_000);
        assert_eq!(layout.bounds.y + layout.bounds.height as i32, 120);
    }

    #[test]
    fn fractional_edges_and_safe_area_stay_in_backing_pixels() {
        let now = Instant::now();
        for scale in [0.5, 0.75, 1., 1.25, 1.5, 2., 2.5, 3.] {
            for width in [160, 280, 320, 511, 2560] {
                let host = Rect {
                    x: -2800,
                    y: 430,
                    width,
                    height: 1440,
                };
                let options = HudOptions {
                    top_offset: 76 + 18,
                    scale: Some(scale),
                    ..Default::default()
                };
                for pill in [
                    PillState::Running,
                    PillState::Editing,
                    PillState::Paused,
                    PillState::Reviewing(ReviewPrompt {
                        review_id: 1,
                        presentation_id: 2,
                        details: ReviewDetails::from_summary(""),
                        deadline: now,
                    }),
                ] {
                    let s = Scene { pill, ..scene() };
                    let l = PillLayout::with_options(&s, host, options.clone());
                    assert_eq!(l.bounds.y, 524);
                    assert!(
                        l.bounds.x >= host.x
                            && l.bounds.x + l.bounds.width as i32 <= host.x + width as i32
                    );
                    let mut regions = Vec::new();
                    for r in [l.editor, l.resume, l.confirm, l.cancel, l.stop]
                        .into_iter()
                        .flatten()
                    {
                        assert!(r.x >= 0 && r.width > 0 && r.x as u32 + r.width <= l.bounds.width);
                        assert!(
                            regions
                                .iter()
                                .all(|other| intersection(*other, r).is_none())
                        );
                        regions.push(r);
                    }
                    let r = l.stop.unwrap();
                    let edge = r.x + r.width as i32;
                    assert_eq!(
                        l.hit_test(
                            &s.pill,
                            edge - 1,
                            r.y + r.height as i32 / 2,
                            now,
                            crate::desktop::InputSource::Physical
                        ),
                        Some(OverlayEvent::StopClicked)
                    );
                    assert_eq!(
                        l.hit_test(
                            &s.pill,
                            edge,
                            r.y + r.height as i32 / 2,
                            now,
                            crate::desktop::InputSource::Physical
                        ),
                        None
                    );
                }
            }
        }
    }

    #[test]
    fn unit_scale_keeps_stop_fixed_through_live_states_and_expands_only_for_typing() {
        let mut edge = None;
        for pill in [
            PillState::Ready,
            PillState::Listening,
            PillState::Running,
            PillState::Paused,
            PillState::Editing,
        ] {
            let scene = Scene { pill, ..scene() };
            let l = PillLayout::new(&scene, scene.bounds);
            let stop = l.stop.unwrap();
            assert_eq!(l.bounds.height, 44);
            assert_eq!(
                *edge.get_or_insert(l.bounds.x + stop.x),
                l.bounds.x + stop.x
            );
            if scene.pill == PillState::Editing {
                assert_eq!(l.bounds.width, 448);
            } else {
                assert!((234..320).contains(&l.bounds.width));
                assert!(l.editor.or(l.resume).is_some());
            }
        }
    }

    #[test]
    fn narrow_review_uses_seconds_and_badge_moves_above_bottom_dock() {
        let now = Instant::now();
        let pill = PillState::Reviewing(ReviewPrompt {
            review_id: 1,
            presentation_id: 2,
            details: ReviewDetails::from_summary(""),
            deadline: now + std::time::Duration::from_millis(4200),
        });
        let host = Rect {
            x: -470,
            y: 200,
            width: 280,
            height: 460,
        };
        let s = Scene { pill, ..scene() };
        let layout = PillLayout::live(
            &s,
            host,
            HudOptions {
                top_offset: u32::MAX,
                scale: Some(1.),
                ..Default::default()
            },
            &HudPresentation::None,
        );
        assert_eq!(layout.bounds.width, 280);
        assert_eq!(s.pill.review_timer(now, true).as_deref(), Some("5s"));
        let b = layout.badge(
            &mut render::font_system(),
            "Ctrl+Alt+Shift+VeryLongShortcut",
        );
        assert!(b.x >= host.x && b.x + b.width as i32 <= host.x + host.width as i32);
        assert!(b.y >= host.y && b.y + (b.height as i32) < layout.bounds.y);
    }

    #[test]
    fn high_scale_badge_shrinks_gap_instead_of_overlapping_pill_when_space_remains_below() {
        let host = Rect {
            x: 0,
            y: 0,
            width: 840,
            height: 480,
        };
        let s = Scene {
            pill: PillState::Running,
            bounds: host,
            ..scene()
        };
        let layout = PillLayout::live(
            &s,
            host,
            HudOptions {
                top_offset: 0,
                scale: Some(3.),
                ..Default::default()
            },
            &HudPresentation::None,
        );
        let b = layout.badge(&mut render::font_system(), "Ctrl+A");
        assert!(b.x >= host.x && b.x + b.width as i32 <= host.x + host.width as i32);
        assert!(b.y >= layout.bounds.y + layout.bounds.height as i32);
        assert!(b.y + b.height as i32 <= host.y + host.height as i32);
    }

    #[test]
    fn reply_card_positions_below_pill_at_4k_175x_and_clamps_to_screen_bounds() {
        let host = Rect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
        };
        let s = Scene {
            pill: PillState::Running,
            bounds: host,
            ..scene()
        };
        let mut fonts = render::font_system();
        let layout = PillLayout::live_with_fonts(
            &s,
            host,
            HudOptions {
                top_offset: 18,
                scale: Some(1.75),
                ..Default::default()
            },
            &HudPresentation::None,
            &mut fonts,
        );
        assert!(layout.reply_card(&mut fonts, "   \n\t  ").is_none());

        let short = layout
            .reply_card(&mut fonts, "已为你打开浏览器并搜索今日天气。")
            .expect("short Chinese reply card");
        assert!(short.bounds.y >= layout.bounds.y + layout.bounds.height as i32 + 16);
        assert!(short.bounds.x >= host.x);
        assert!(short.bounds.x + short.bounds.width as i32 <= host.x + host.width as i32);
        assert!(short.bounds.width <= (REPLY_MAX_LOGICAL_WIDTH * 1.75).round() as u32);
        assert_eq!(short.scroll_y, 0);
        assert_eq!(short.overflow_px, 0);

        // Right-anchored pill clamps card cleanly inside right display edge
        let mut right_layout = layout.clone();
        right_layout.place_pill(18, Some(HudAnchor::TopRight), None);
        let paragraph = "这是一段用于验证四K一点七五倍缩放下简体中文自动换行与右边界钳位表现的较长回复内容。".repeat(3);
        let right_card = right_layout
            .reply_card(&mut fonts, &paragraph)
            .expect("wrapped Chinese reply card");
        assert!(right_card.total_lines >= 2);
        assert!(right_card.bounds.x >= host.x + 20);
        assert!(
            right_card.bounds.x + right_card.bounds.width as i32 <= host.x + host.width as i32 - 20
        );
    }

    #[test]
    fn reply_card_caps_visible_lines_and_auto_scrolls_to_latest_tail() {
        let host = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let s = Scene {
            pill: PillState::Listening,
            bounds: host,
            ..scene()
        };
        let mut fonts = render::font_system();
        let layout = PillLayout::live_with_fonts(
            &s,
            host,
            HudOptions {
                scale: Some(1.0),
                ..Default::default()
            },
            &HudPresentation::None,
            &mut fonts,
        );
        let long_text = (1..=18)
            .map(|i| format!("第 {i} 行：正在执行多步桌面视觉分析与结果汇报"))
            .collect::<Vec<_>>()
            .join("\n");
        let card = layout
            .reply_card(&mut fonts, &long_text)
            .expect("long reply card");
        assert_eq!(card.total_lines, 18);
        assert_eq!(card.visible_lines, REPLY_MAX_LINES);
        assert!(card.scroll_y > 0);
        assert!(card.overflow_px > 0);
        assert!(card.bounds.height <= (REPLY_MAX_LINES as u32) * render::line_height(1.0) + 32);
    }
}
