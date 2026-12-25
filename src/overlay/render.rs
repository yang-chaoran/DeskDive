//! Both native windows and the in-memory preview use premultiplied RGBA.

#[cfg(any(target_os = "macos", test))]
use cosmic_text::Cursor;
use cosmic_text::{
    Align, Attrs, Buffer, Color, Ellipsize, EllipsizeHeightLimit, FontSystem, Metrics, Shaping,
    SwashCache, Weight, Wrap,
};
use tiny_skia::{FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};

use super::*;
use crate::i18n::{I18nCatalog, MsgKey};

const INK: Color = Color::rgb(244, 241, 234);
const MUTED: Color = Color::rgb(194, 191, 184);
const ACCENT: Color = Color::rgb(217, 78, 40);
const GLASS_GLOW: Color = Color::rgb(125, 211, 252);
const GLASS_LINE: Color = Color::rgb(240, 249, 255);
const SOFT_SHADOW: Color = Color::rgb(15, 23, 42);
const DARK: Color = Color::rgba(20, 21, 24, 250);
const RIM: Color = Color::rgb(116, 116, 119);
const COAL: Color = Color::rgb(20, 21, 24);
const AMBER: Color = Color::rgb(255, 211, 148);

// Font discovery scans the whole system. Share that immutable inventory
// between offscreen previews and the owner, keeping shaping caches local.
pub(super) fn font_system() -> FontSystem {
    static FONTS: std::sync::OnceLock<(String, cosmic_text::fontdb::Database)> =
        std::sync::OnceLock::new();
    let (locale, db) = FONTS.get_or_init(|| {
        let (locale, mut db) = FontSystem::new().into_locale_and_db();
        let families = if cfg!(target_os = "windows") {
            ["Segoe UI", "Arial"]
        } else if cfg!(target_os = "macos") {
            [".AppleSystemUIFont", "Helvetica Neue"]
        } else {
            ["Noto Sans", "DejaVu Sans"]
        };
        for name in families {
            if db
                .faces()
                .any(|f| f.families.iter().any(|(family, _)| family == name))
            {
                db.set_sans_serif_family(name);
                break;
            }
        }
        (locale, db)
    });
    FontSystem::new_with_locale_and_db(locale.clone(), db.clone())
}

fn line_path(a: (f32, f32), b: (f32, f32)) -> Option<Path> {
    let mut p = PathBuilder::new();
    p.move_to(a.0, a.1);
    p.line_to(b.0, b.1);
    p.finish()
}

pub(super) fn face(pixels: &mut Pixmap, radius_px: u32, s: f32, opacity: u8) {
    let b = Rect {
        x: 0,
        y: 0,
        width: pixels.width(),
        height: pixels.height(),
    };
    let edge = (0.75 * s).round().max(1.) as u32;
    let Some(outer) = rounded(b, radius_px as f32) else {
        return;
    };
    let Some(inner) = rounded(inset(b, edge, edge), radius_px.saturating_sub(edge) as f32) else {
        return;
    };
    let mut rim = PathBuilder::new();
    rim.push_path(&outer);
    rim.push_path(&inner);
    pixels.fill_path(
        &rim.finish().unwrap(),
        &paint(RIM),
        FillRule::EvenOdd,
        Transform::identity(),
        None,
    );
    fill(pixels, &inner, Color::rgba(20, 21, 24, opacity));
}

pub(super) fn label_size(
    fonts: &mut FontSystem,
    text: &str,
    s: f32,
    area: Rect,
    index: bool,
) -> (u32, u32) {
    let px = |n: f32| (n * s).round() as u32;
    let (pad, min, weight) = if index {
        (px(8.), px(28.), Weight::BOLD)
    } else {
        (px(10.), px(32.), Weight::NORMAL)
    };
    let natural = if index {
        measure_text(fonts, text, None, s, weight).0
    } else {
        crate::i18n::measure_width(fonts, text, 14. * s).ceil() as u32
    };
    let w = (natural + pad * 2).max(min).min(px(320.)).min(area.width);
    let (_, h) = measure_text(
        fonts,
        text,
        Some(w.saturating_sub(pad * 2).max(1)),
        s,
        weight,
    );
    (w, (h + px(8.)).max(min).min(area.height))
}

pub struct RenderedScene {
    pub canvas: Pixmap,
    pub pill: Pixmap,
    pub layout: PillLayout,
}

pub(super) struct Renderer {
    pub(super) fonts: FontSystem,
    cache: SwashCache,
    pub(super) displays: Vec<crate::desktop::MonitorInfo>,
    recording_type: Option<RecordingType>,
}

#[cfg(any(target_os = "macos", test))]
pub(super) struct EditorRanges {
    pub marked: std::ops::Range<usize>,
    pub selected: std::ops::Range<usize>,
}

// editor_draft, pill and draw_update run consecutively on the same HUD worker.
// Pass only the ranges and the resulting pixel bounds, never the draft itself.
#[cfg(any(target_os = "macos", test))]
thread_local! {
    pub(super) static EDITOR_RANGES: std::cell::Cell<Option<EditorRanges>> = const { std::cell::Cell::new(None) };
    pub(super) static CANDIDATE: std::cell::Cell<Option<Rect>> = const { std::cell::Cell::new(None) };
}

#[derive(Clone, Copy)]
struct RecordingType {
    scale: f32,
    label: &'static str,
    label_width: u32,
    digit: f32,
    colon: f32,
}

impl RecordingType {
    fn measure(fonts: &mut FontSystem, scale: f32, label: &'static str) -> Self {
        let size = scale * 12. / 14.;
        let label_width = measure_text(fonts, label, None, size, Weight::SEMIBOLD).0;
        // Reserve the 00:00 run once. Some system sans faces have proportional
        // figures, so give every digit the widest advance in that face.
        let sample = wrap_text(fonts, "00:00\n0123456789\n:", None, size, Weight::MEDIUM);
        let mut runs = sample.layout_runs();
        let width = runs.next().map_or(0., |run| run.line_w);
        let digits = runs.next().into_iter().flat_map(|run| run.glyphs);
        let colon = runs.next().map_or(0., |run| run.line_w);
        let digit = digits.fold((width - colon) / 4., |w, g| w.max(g.w));
        Self {
            scale,
            label,
            label_width,
            digit,
            colon,
        }
    }
}

fn paint(color: Color) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.r(), color.g(), color.b(), color.a());
    paint
}

pub(super) fn stroke(pixels: &mut Pixmap, path: &Path, color: Color, width: f32) {
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    pixels.stroke_path(path, &paint(color), &stroke, Transform::identity(), None);
}

fn outline(canvas: &mut Pixmap, path: &Path) {
    stroke(canvas, path, alpha(COAL, 0.9), 3.5);
    stroke(canvas, path, INK, 1.5);
}

pub(super) fn fill(pixels: &mut Pixmap, path: &Path, color: Color) {
    pixels.fill_path(
        path,
        &paint(color),
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

pub(super) fn rounded(b: Rect, radius: f32) -> Option<Path> {
    let (x, y, w, h) = (b.x as f32, b.y as f32, b.width as f32, b.height as f32);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.min(w.min(h) * 0.5);
    let mut p = PathBuilder::new();
    let d = r * 0.44771525;
    p.move_to(x + r, y);
    p.line_to(x + w - r, y);
    p.cubic_to(x + w - d, y, x + w, y + d, x + w, y + r);
    p.line_to(x + w, y + h - r);
    p.cubic_to(x + w, y + h - d, x + w - d, y + h, x + w - r, y + h);
    p.line_to(x + r, y + h);
    p.cubic_to(x + d, y + h, x, y + h - d, x, y + h - r);
    p.line_to(x, y + r);
    p.cubic_to(x, y + d, x + d, y, x + r, y);
    p.close();
    p.finish()
}

fn inset(b: Rect, dx: u32, dy: u32) -> Rect {
    Rect {
        x: b.x.saturating_add_unsigned(dx),
        y: b.y.saturating_add_unsigned(dy),
        width: b.width.saturating_sub(2 * dx),
        height: b.height.saturating_sub(2 * dy),
    }
}

pub(super) fn raster(bounds: Rect) -> Result<Pixmap, OverlayError> {
    Pixmap::new(bounds.width, bounds.height)
        .ok_or_else(|| OverlayError::Backend(format!("pixmap {bounds:?}")))
}

fn arrow(a: (f32, f32), b: (f32, f32), scale: f32) -> Option<Path> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = dx.hypot(dy);
    if len < 1.0 {
        return PathBuilder::from_circle(a.0, a.1, 2.0);
    }
    let (ux, uy) = (dx / len, dy / len);
    let head = (0.42 * len).min(14.0 * scale);
    let mut p = PathBuilder::new();
    p.move_to(a.0, a.1);
    p.line_to(b.0, b.1);
    for side in [-0.55, 0.55] {
        p.move_to(b.0, b.1);
        p.line_to(b.0 - head * (ux + side * uy), b.1 - head * (uy - side * ux));
    }
    p.finish()
}

/// Source-over compositing into the premultiplied tiny-skia byte buffer.
pub(super) fn draw_text(
    (fonts, cache): (&mut FontSystem, &mut SwashCache),
    pixels: &mut Pixmap,
    b: Rect,
    text: &str,
    color: Color,
    style: (f32, Weight, Align),
    keep_end: bool,
) -> i32 {
    if b.width == 0 || b.height == 0 || text.is_empty() {
        return 0;
    }
    let (size, weight, align) = style;
    let mut buffer = Buffer::new_empty(Metrics::new(size, b.height as f32));
    buffer.set_size(Some(b.width as f32), Some(b.height as f32));
    buffer.set_wrap(Wrap::None);
    let limit = EllipsizeHeightLimit::Lines(1);
    buffer.set_ellipsize(if keep_end {
        Ellipsize::Start(limit)
    } else {
        Ellipsize::End(limit)
    });
    buffer.set_text(
        text.lines().next().unwrap_or_default(),
        &Attrs::new().weight(weight),
        Shaping::Advanced,
        Some(align),
    );
    buffer.shape_until_scroll(fonts, false);
    let width = buffer
        .layout_runs()
        .next()
        .map_or(0, |r| r.line_w.ceil() as i32);
    draw_buffer((fonts, cache), pixels, b, color, &mut buffer);
    width
}

// Keep shaping, clipping and wheel steps on the same pixel grid at fractional DPI.
pub(super) fn line_height(scale: f32) -> u32 {
    ((20. * scale).round() as u32).max(1)
}

pub(super) fn wrap_text(
    fonts: &mut FontSystem,
    text: &str,
    width: Option<u32>,
    scale: f32,
    weight: Weight,
) -> Buffer {
    let mut buffer = Buffer::new_empty(Metrics::new(14. * scale, line_height(scale) as f32));
    buffer.set_size(width.map(|value| value as f32), None);
    buffer.set_wrap(Wrap::WordOrGlyph);
    buffer.set_text(
        text,
        &Attrs::new().weight(weight),
        Shaping::Advanced,
        Some(Align::Left),
    );
    buffer.shape_until_scroll(fonts, false);
    buffer
}

pub(super) fn measure_text(
    fonts: &mut FontSystem,
    text: &str,
    width: Option<u32>,
    scale: f32,
    weight: Weight,
) -> (u32, u32) {
    wrap_text(fonts, text, width, scale, weight)
        .layout_runs()
        .fold((0, 0), |(w, _), r| {
            (
                w.max(r.line_w.ceil() as u32),
                (r.line_top + r.line_height).ceil() as u32,
            )
        })
}

pub(super) fn draw_buffer(
    (fonts, cache): (&mut FontSystem, &mut SwashCache),
    pixels: &mut Pixmap,
    b: Rect,
    color: Color,
    buffer: &mut Buffer,
) {
    let (pw, ph) = (pixels.width() as i32, pixels.height() as i32);
    let dst = pixels.data_mut();
    // cosmic-text's draw callback reports unscrolled glyph coordinates.
    let left = buffer.scroll().horizontal.round() as i32;
    buffer.draw(fonts, cache, color, |x, y, w, h, c| {
        let x = x - left;
        for py in y..y + h as i32 {
            for px in x..x + w as i32 {
                let (dx, dy) = (b.x + px, b.y + py);
                if px < 0
                    || py < 0
                    || px >= b.width as i32
                    || py >= b.height as i32
                    || !(0..pw).contains(&dx)
                    || !(0..ph).contains(&dy)
                {
                    continue;
                }
                let i = 4 * (dy as usize * pw as usize + dx as usize);
                let alpha = u32::from(c.a());
                for (d, s) in dst[i..i + 4].iter_mut().zip([c.r(), c.g(), c.b(), 255]) {
                    *d = ((u32::from(s) * alpha + u32::from(*d) * (255 - alpha) + 127) / 255) as u8;
                }
            }
        }
    });
}

impl Renderer {
    pub(super) fn new() -> Self {
        Self {
            fonts: font_system(),
            cache: SwashCache::new(),
            displays: vec![],
            recording_type: None,
        }
    }

    fn text(
        &mut self,
        pixels: &mut Pixmap,
        b: Rect,
        text: &str,
        color: Color,
        style: (f32, Weight, Align),
        keep_end: bool,
    ) -> i32 {
        draw_text(
            (&mut self.fonts, &mut self.cache),
            pixels,
            b,
            text,
            color,
            style,
            keep_end,
        )
    }

    fn editor(
        &mut self,
        pixels: &mut Pixmap,
        field: Rect,
        text: &str,
        placeholder: &str,
        scale: f32,
    ) {
        let style = (14. * scale, Weight::NORMAL, Align::Left);
        if text.is_empty() {
            self.text(pixels, field, placeholder, MUTED, style, false);
        }
        #[cfg(any(target_os = "macos", test))]
        if let Some(ranges) = EDITOR_RANGES.take() {
            CANDIDATE.set(Some(self.composition(pixels, field, text, ranges, scale)));
            return;
        }
        let width = self.text(pixels, field, text, INK, style, true);
        let caret = field.x + width.min(field.width as i32);
        let y = field.y as f32 + field.height as f32 / 2.;
        if let Some(cursor) =
            tiny_skia::Rect::from_xywh(caret as f32, y - 9. * scale, 1.5 * scale, 18. * scale)
        {
            pixels.fill_rect(cursor, &paint(INK), Transform::identity(), None);
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn composition(
        &mut self,
        pixels: &mut Pixmap,
        field: Rect,
        text: &str,
        ranges: EditorRanges,
        scale: f32,
    ) -> Rect {
        let mut buffer = Buffer::new_empty(Metrics::new(14. * scale, field.height as f32));
        buffer.set_wrap(Wrap::None);
        buffer.set_text(text, &Attrs::new(), Shaping::Advanced, Some(Align::Left));
        buffer.shape_until_scroll(&mut self.fonts, false);
        let run = buffer.layout_runs().next();
        let position = |index| {
            run.as_ref()
                .and_then(|r| r.cursor_position(&Cursor::new(0, index)))
                .unwrap_or_default()
                .round() as i32
        };
        let start = position(ranges.selected.start);
        let end = position(ranges.selected.end);
        let thickness = (1.5 * scale).round().max(1.) as u32;
        let width = field.width.saturating_sub(thickness) as i32;
        // Keep the entire mark visible when it fits, then prefer the selection
        // and finally the insertion edge when either is wider than the field.
        let right = if ranges.marked.is_empty() {
            start.max(end)
        } else {
            position(ranges.marked.start).max(position(ranges.marked.end))
        };
        let scroll = (right - width).min(start.min(end)).max(end - width).max(0);
        let local = |x: i32| field.x + (x - scroll).clamp(0, width);
        let height = ((18. * scale).round() as u32).min(field.height);
        let y = field.y + ((field.height - height) / 2) as i32;
        let selection = Rect {
            x: local(start.min(end)),
            y,
            width: local(start).abs_diff(local(end)),
            height,
        };
        let mut bar = |x: i32, y: i32, w: u32, h: u32, color| {
            if let Some(b) = tiny_skia::Rect::from_xywh(x as f32, y as f32, w as f32, h as f32) {
                pixels.fill_rect(b, &paint(color), Transform::identity(), None);
            }
        };
        if let Some(run) = run {
            for (range, top, h, color) in [
                (ranges.selected, y, height, alpha(GLASS_GLOW, 0.32)),
                (
                    ranges.marked,
                    y + height as i32,
                    scale.ceil() as u32,
                    GLASS_GLOW,
                ),
            ] {
                if !range.is_empty() {
                    for (x, w) in
                        run.highlight(Cursor::new(0, range.start), Cursor::new(0, range.end))
                    {
                        let left = local(x.round() as i32);
                        let right = local((x + w).round() as i32);
                        bar(left, top, left.abs_diff(right), h, color);
                    }
                }
            }
        }
        bar(local(end), y, thickness.min(field.width), height, INK);
        let mut offset = buffer.scroll();
        offset.horizontal = scroll as f32;
        buffer.set_scroll(offset);
        draw_buffer(
            (&mut self.fonts, &mut self.cache),
            pixels,
            field,
            INK,
            &mut buffer,
        );
        selection
    }

    #[cfg(test)]
    pub(super) fn render(
        &mut self,
        scene: &Scene,
        workspace: Rect,
        dock: Rect,
        presentation: &HudPresentation,
        top_offset: u32,
    ) -> Result<RenderedScene, OverlayError> {
        let layout = PillLayout::live_with_fonts(
            scene,
            dock,
            HudOptions {
                top_offset,
                ..Default::default()
            },
            presentation,
            &mut self.fonts,
        );
        let canvas = self.annotations(scene, workspace, presentation, layout.scale)?;
        let pill = self.pill(&scene.pill, &layout, "", None)?;
        Ok(RenderedScene {
            canvas,
            pill,
            layout,
        })
    }

    fn scale_at(&self, (x, y): (i32, i32), fallback: f32) -> f32 {
        self.displays
            .iter()
            .find(|m| m.bounds.contains(x, y))
            .map_or(fallback, |m| (m.scale_factor as f32).clamp(0.5, 3.))
    }

    // Physical displays need not tile their bounding rectangle. Only clear
    // scanline spans in gaps that a new path could have crossed.
    fn clip_outputs(&self, pixels: &mut Pixmap, workspace: Rect, damage: &[Rect]) {
        if self.displays.len() < 2 {
            return;
        }
        let stride = pixels.width() as usize;
        for rect in damage {
            let end = rect.x as usize + rect.width as usize;
            for row in rect.y as usize..rect.y as usize + rect.height as usize {
                let y = workspace.y + row as i32;
                let mut x = rect.x as usize;
                for m in &self.displays {
                    if !m.bounds.contains(m.bounds.x, y) {
                        continue;
                    }
                    let left = (m.bounds.x - workspace.x).max(0) as usize;
                    if left > x {
                        pixels.pixels_mut()[row * stride + x..row * stride + left.min(end)]
                            .fill(tiny_skia::PremultipliedColorU8::TRANSPARENT);
                    }
                    x = x.max(left + m.bounds.width as usize);
                    if x >= end {
                        break;
                    }
                }
                if x < end {
                    pixels.pixels_mut()[row * stride + x..row * stride + end]
                        .fill(tiny_skia::PremultipliedColorU8::TRANSPARENT);
                }
            }
        }
    }

    fn area(&self, workspace: Rect, (x, y): (i32, i32)) -> Rect {
        let b = self
            .displays
            .iter()
            .find(|m| m.bounds.contains(x, y))
            .map_or(workspace, |m| m.bounds);
        let b = layout::intersection(b, workspace).unwrap_or(workspace);
        Rect {
            x: b.x - workspace.x,
            y: b.y - workspace.y,
            ..b
        }
    }

    fn marker(
        &mut self,
        marks: &mut Marks<'_>,
        workspace: Rect,
        point: (i32, i32),
        text: &str,
        color: Color,
        occupied: &mut Vec<Rect>,
    ) {
        let s = marks.scale;
        let area = self.area(workspace, point);
        let (width, height) = label_size(&mut self.fonts, text, s, area, true);
        let x = point.0 - workspace.x;
        let y = point.1 - workspace.y;
        let (w, h) = (width as i32, height as i32);
        let gap = (27. * s).round() as i32;
        let candidates = [
            (x - w / 2, y - h - gap),
            (x - w / 2, y + gap),
            (x + gap, y - h / 2),
            (x - w - gap, y - h / 2),
        ];
        let position = |(x, y): (i32, i32)| Rect {
            x: x.clamp(area.x, area.x + (area.width - width) as i32),
            y: y.clamp(area.y, area.y + (area.height - height) as i32),
            width,
            height,
        };
        let b = candidates
            .into_iter()
            .map(position)
            .find(|b| {
                !b.contains(x, y)
                    && !occupied
                        .iter()
                        .any(|r| layout::intersection(*b, *r).is_some())
            })
            .unwrap_or_else(|| position(candidates[0]));
        occupied.push(b);
        if let Some(path) = rounded(b, height as f32 * 0.5) {
            marks.mark(&path, 2.);
            fill(marks.pixels, &path, DARK);
            stroke(marks.pixels, &path, color, 1.5 * s);
            self.wrapped(
                marks.pixels,
                inset(b, (8. * s).round() as u32, 0),
                text,
                s,
                Weight::BOLD,
                Align::Center,
            );
        }
    }

    fn previews(
        &mut self,
        canvas: &mut Pixmap,
        workspace: Rect,
        steps: &[ConfirmPreview],
        scale: f32,
        numbered: bool,
    ) {
        let local = |(x, y): (i32, i32)| {
            (
                (x - workspace.x) as f32 + 0.5,
                (y - workspace.y) as f32 + 0.5,
            )
        };
        let ends = |step: &ConfirmPreview| match step.geometry {
            PreviewGeometry::Target(t) => (t.point, t.point),
            PreviewGeometry::Drag { from, to } => (from, to),
        };
        for pair in steps.windows(2) {
            let from = local(ends(&pair[0]).1);
            let to = local(ends(&pair[1]).0);
            if let Some(path) = line_path(from, to) {
                let mut style = Stroke {
                    dash: tiny_skia::StrokeDash::new(vec![5. * scale, 4. * scale], 0.),
                    ..Default::default()
                };
                for (width, color) in [(3.5, alpha(COAL, 0.9)), (1.5, ACCENT)] {
                    style.width = width * scale;
                    canvas.stroke_path(&path, &paint(color), &style, Transform::identity(), None);
                }
            }
        }
        let mut marks = Marks {
            pixels: canvas,
            damage: vec![],
            scale,
        };
        let mut occupied = Vec::new();
        for step in steps {
            let scale = self.scale_at(ends(step).1, scale);
            marks.scale = scale;
            let mut draw = |path: Option<Path>, width: f32| {
                if let Some(path) = path {
                    stroke(marks.pixels, &path, alpha(COAL, 0.9), (width + 2.) * scale);
                    stroke(marks.pixels, &path, ACCENT, width * scale);
                }
            };
            match step.geometry {
                PreviewGeometry::Target(HudTarget {
                    bounds: Some(b), ..
                }) => {
                    draw(
                        rounded(
                            Rect {
                                x: b.x - workspace.x,
                                y: b.y - workspace.y,
                                ..b
                            },
                            4. * scale,
                        ),
                        2.,
                    );
                }
                PreviewGeometry::Drag { from, to } => {
                    let (x, y) = local(from);
                    let (u, v) = local(to);
                    let len = (u - x).hypot(v - y);
                    if len > 5. * scale {
                        let t = 5. * scale / len;
                        draw(
                            arrow((x + t * (u - x), y + t * (v - y)), (u, v), scale),
                            2.5,
                        );
                    }
                    draw(PathBuilder::from_circle(x, y, 5. * scale), 2.5);
                }
                _ => {}
            }
            let point = ends(step).1;
            let (x, y) = local(point);
            draw(PathBuilder::from_circle(x, y, 21. * scale), 2.5);
            if numbered && let Some(index) = step.step_index {
                let label = match step.label.as_deref().filter(|t| !t.trim().is_empty()) {
                    Some(t) => format!("{index}  {t}"),
                    None => index.to_string(),
                };
                self.marker(&mut marks, workspace, point, &label, ACCENT, &mut occupied);
            }
        }
    }
    pub(super) fn annotations(
        &mut self,
        scene: &Scene,
        workspace: Rect,
        presentation: &HudPresentation,
        scale: f32,
    ) -> Result<Pixmap, OverlayError> {
        let mut canvas = raster(workspace)?;
        if let HudPresentation::Trusted(TrustedPresentation::DesktopReview {
            preview: Some(preview),
            ..
        }) = presentation
        {
            self.previews(
                &mut canvas,
                workspace,
                std::slice::from_ref(preview),
                scale,
                false,
            );
        }
        if let HudPresentation::DryRun(steps) = presentation {
            self.previews(&mut canvas, workspace, steps, scale, true);
        }
        if !matches!(presentation, HudPresentation::None)
            || matches!(scene.pill, PillState::Reviewing(_))
        {
            self.clip_outputs(
                &mut canvas,
                workspace,
                &[Rect {
                    x: 0,
                    y: 0,
                    ..workspace
                }],
            );
            return Ok(canvas);
        }
        // Annotation sizes and coordinates are physical desktop pixels.
        let pos = |p: NormPoint| -> Result<_, OverlayError> {
            let (x, y) = p
                .to_pixel(scene.bounds)
                .map_err(|e| OverlayError::Backend(e.to_string()))?;
            Ok((
                (i64::from(x) - i64::from(workspace.x)) as f32 + 0.5,
                (i64::from(y) - i64::from(workspace.y)) as f32 + 0.5,
            ))
        };
        for shape in &scene.shapes {
            let path = match shape {
                OverlayShape::Circle { center, radius_px } => {
                    let (x, y) = pos(*center)?;
                    if !radius_px.is_finite() || *radius_px <= 0.0 {
                        return Err(OverlayError::Backend(format!("radius_px {radius_px}")));
                    }
                    PathBuilder::from_circle(x, y, *radius_px as f32)
                }
                OverlayShape::Box { bounds } => rounded(
                    Rect {
                        x: bounds.x.saturating_sub(workspace.x),
                        y: bounds.y.saturating_sub(workspace.y),
                        ..*bounds
                    },
                    6.0,
                ),
                OverlayShape::Arrow { from, to } => arrow(pos(*from)?, pos(*to)?, 1.),
                OverlayShape::Label { at, text } => {
                    let (x, y) = pos(*at)?;
                    let anchor = (workspace.x + x as i32, workspace.y + y as i32);
                    let scale = self.scale_at(anchor, scale);
                    let area = self.area(workspace, anchor);
                    let (width, height) = label_size(&mut self.fonts, text, scale, area, false);
                    let b = Rect {
                        x: (x as i32).clamp(area.x, area.x + (area.width - width) as i32),
                        y: (y as i32).clamp(area.y, area.y + (area.height - height) as i32),
                        width,
                        height,
                    };
                    if let Some(bg) = rounded(b, 9. * scale) {
                        fill(&mut canvas, &bg, DARK);
                        stroke(&mut canvas, &bg, RIM, scale);
                        self.wrapped(
                            &mut canvas,
                            inset(b, (10. * scale).round() as u32, 0),
                            text,
                            scale,
                            Weight::NORMAL,
                            Align::Center,
                        );
                    }
                    continue;
                }
            }
            .ok_or_else(|| OverlayError::Backend("annotation path".into()))?;
            outline(&mut canvas, &path);
        }
        Ok(canvas)
    }

    fn recording_mark(
        &mut self,
        p: &mut Pixmap,
        layout: &PillLayout,
        mark: &layout::RecordingMark,
    ) {
        let s = layout.scale;
        let px = |n: f32| (n * s).round() as u32;
        let label = I18nCatalog::new(layout.locale)
            .text(MsgKey::RecActive)
            .trim_end_matches("{elapsed}")
            .trim_end();
        let metrics = match self.recording_type {
            Some(m) if m.scale == s && m.label == label => m,
            _ => {
                let m = RecordingType::measure(&mut self.fonts, s, label);
                self.recording_type = Some(m);
                m
            }
        };
        let (x, y) = if let Some(card) = &layout.card {
            let summary = card.summary;
            let bottom = summary.y as f32 + summary.height as f32 - card.overflow as f32;
            (
                summary.x as f32 + summary.width as f32 + 12. * s,
                (summary.y as f32 + 10. * s).min(bottom - 8. * s),
            )
        } else {
            (21. * s, p.height() as f32 - 13. * s)
        };
        if mark.paused {
            for dx in [-2., 2.] {
                let x = x + dx * s;
                stroke(
                    p,
                    &line_path((x, y - 3. * s), (x, y + 3. * s)).unwrap(),
                    AMBER,
                    2. * s,
                );
            }
        } else {
            fill(p, &PathBuilder::from_circle(x, y, 4. * s).unwrap(), ACCENT);
        }
        let mut cell = Rect {
            x: if layout.card.is_some() {
                (x + 10. * s).round() as i32
            } else {
                layout.status.x
            },
            y: (y - 8. * s).round() as i32,
            width: metrics.label_width,
            height: px(16.),
        };
        let mut left = cell.x as f32;
        if layout.card.is_none() {
            self.text(
                p,
                cell,
                label,
                INK,
                (12. * s, Weight::SEMIBOLD, Align::Left),
                false,
            );
            left += cell.width as f32 + 4. * s;
        }
        for (i, byte) in mark.elapsed.bytes().enumerate() {
            let advance = if byte == b':' {
                metrics.colon
            } else {
                metrics.digit
            };
            cell.x = left.round() as i32;
            cell.width = advance.ceil() as u32;
            self.text(
                p,
                cell,
                &mark.elapsed[i..i + 1],
                MUTED,
                (12. * s, Weight::MEDIUM, Align::Center),
                false,
            );
            left += advance;
        }
    }

    pub(super) fn pill(
        &mut self,
        state: &PillState,
        layout: &PillLayout,
        command: &str,
        phase: Option<HudPhase>,
    ) -> Result<Pixmap, OverlayError> {
        use MsgKey::*;
        let s = layout.scale;
        let px = |n: f32| (s * n).round() as u32;
        let c = I18nCatalog::new(layout.locale);
        let mut p = raster(layout.bounds)?;
        let radius = layout.radius();
        face(
            &mut p,
            radius,
            s,
            if layout.card.is_some() { 250 } else { 240 },
        );
        if let Some(card) = &layout.card {
            let b = Rect {
                x: 0,
                y: 0,
                ..layout.bounds
            };
            let pad = px(2.) + px(0.75).max(1);
            if let Some(path) = rounded(inset(b, pad, pad), radius.saturating_sub(pad) as f32) {
                stroke(&mut p, &path, ACCENT, 2. * s);
            }
            let bottom =
                (card.summary.y as u32 + card.summary.height).saturating_sub(card.overflow);
            let line_h = line_height(s);
            let pinned = card.summary.y as u32 + line_h <= bottom;
            // A display change can carry over a scroll offset from another DPI.
            let scroll_y = if pinned {
                card.scroll / line_h * line_h
            } else {
                card.scroll
            };
            let vp = card.detail_viewport(s);
            let mut write = |b: Rect, text: &str, color, weight, size| {
                let mut y = b.y;
                if !pinned || b == card.summary {
                    y -= scroll_y as i32;
                }
                let viewport = if b == card.summary {
                    vp
                } else {
                    let top = y.max(px(14.) as i32);
                    let end = (y + b.height as i32).min(bottom as i32);
                    Rect {
                        y: top,
                        height: (end - top).max(0) as u32,
                        ..b
                    }
                };
                if viewport.height == 0 {
                    return;
                }
                let mut buffer = wrap_text(&mut self.fonts, text, Some(b.width), size, weight);
                let mut scroll = buffer.scroll();
                scroll.vertical = (viewport.y - y) as f32;
                buffer.set_size(Some(b.width as f32), Some(viewport.height as f32));
                buffer.set_scroll(scroll);
                buffer.shape_until_scroll(&mut self.fonts, false);
                draw_buffer(
                    (&mut self.fonts, &mut self.cache),
                    &mut p,
                    viewport,
                    color,
                    &mut buffer,
                );
            };
            write(
                layout.status,
                &card.title,
                INK,
                Weight::SEMIBOLD,
                s * 16. / 14.,
            );
            write(card.summary, &card.detail, MUTED, Weight::NORMAL, s);
            if card.overflow > 0 && vp.height > 0 {
                let top = vp.y as u32;
                let height = vp.height;
                let thumb = height as f32 * height as f32 / (height + card.overflow) as f32;
                let y =
                    top as f32 + (height as f32 - thumb) * scroll_y as f32 / card.overflow as f32;
                if let Some(r) =
                    tiny_skia::Rect::from_xywh((b.width - px(9.)) as f32, y, 2. * s, thumb)
                {
                    p.fill_rect(r, &paint(MUTED), Transform::identity(), None);
                }
            }
            if let Some(timer) = card.timer
                && let Some(secs) = state.review_seconds(Instant::now())
            {
                self.text(
                    &mut p,
                    timer,
                    &c.format_auto_cancel(secs),
                    AMBER,
                    (13. * s, Weight::MEDIUM, Align::Left),
                    false,
                );
            }
            for (r, label, bg, fg) in [
                (layout.cancel, card.decline, Color::rgb(53, 53, 57), INK),
                (layout.confirm, card.accept, INK, COAL),
            ] {
                if let Some(r) = r
                    && let Some(path) = rounded(r, 10. * s)
                {
                    fill(&mut p, &path, bg);
                    self.text(
                        &mut p,
                        r,
                        label,
                        fg,
                        (14. * s, Weight::SEMIBOLD, Align::Center),
                        false,
                    );
                }
            }
        } else {
            let (x, y) = (21. * s, layout.status.height as f32 / 2.);
            let center = p.height() as f32 / 2.;
            let segment = |p: &mut Pixmap, a, b, color, width| {
                if let Some(path) = line_path(a, b) {
                    stroke(p, &path, color, width * s);
                }
            };
            let pencil = |p: &mut Pixmap, x: f32, y: f32| {
                segment(
                    p,
                    (x - 5. * s, y + 5. * s),
                    (x + 4. * s, y - 4. * s),
                    INK,
                    3.,
                );
                segment(
                    p,
                    (x + 6. * s, y - 6. * s),
                    (x + 6.2 * s, y - 6.2 * s),
                    INK,
                    3.,
                );
            };
            if let Some(r) = layout.editor {
                if *state == PillState::Editing {
                    pencil(&mut p, x, y);
                    self.editor(&mut p, r, command, c.text(PlaceholderInput), s);
                } else {
                    pencil(&mut p, r.x as f32 + r.width as f32 / 2., center);
                }
            }
            let key = match state {
                PillState::Listening if layout.muted => {
                    segment(&mut p, (x, y - 6. * s), (x, y + 1. * s), MUTED, 4.);
                    segment(&mut p, (x, y + 4. * s), (x, y + 7. * s), INK, 1.6);
                    segment(
                        &mut p,
                        (x - 6. * s, y - 6. * s),
                        (x + 6. * s, y + 6. * s),
                        COAL,
                        4.,
                    );
                    segment(
                        &mut p,
                        (x - 6. * s, y - 6. * s),
                        (x + 6. * s, y + 6. * s),
                        INK,
                        1.6,
                    );
                    StatusMicMuted
                }
                PillState::Listening => {
                    for dx in [-5., 0., 5.] {
                        let h = if dx == 0. { 6. } else { 3. };
                        let color = if dx == 0. && !command.is_empty() {
                            ACCENT
                        } else {
                            INK
                        };
                        segment(
                            &mut p,
                            (x + dx * s, y - h * s),
                            (x + dx * s, y + h * s),
                            color,
                            2.4,
                        );
                    }
                    StatusListening
                }
                PillState::Paused => {
                    for dx in [-3., 3.] {
                        segment(
                            &mut p,
                            (x + dx * s, y - 5. * s),
                            (x + dx * s, y + 5. * s),
                            AMBER,
                            3.,
                        );
                    }
                    if let Some(r) = layout.resume {
                        let cx = r.x as f32 + r.width as f32 / 2.;
                        let y = center;
                        let mut triangle = PathBuilder::new();
                        triangle.move_to(cx - 4. * s, y - 6. * s);
                        triangle.line_to(cx + 6. * s, y);
                        triangle.line_to(cx - 4. * s, y + 6. * s);
                        triangle.close();
                        fill(&mut p, &triangle.finish().unwrap(), INK);
                    }
                    StatusPausedShort
                }
                PillState::Running => {
                    fill(
                        &mut p,
                        &PathBuilder::from_circle(x, y, 6. * s).unwrap(),
                        ACCENT,
                    );
                    stroke(
                        &mut p,
                        &line_path((x - 2. * s, y), (x + 2. * s, y)).unwrap(),
                        INK,
                        2. * s,
                    );
                    match phase {
                        Some(HudPhase::Thinking) => PhaseThinking,
                        Some(HudPhase::Locating) => PhaseLocating,
                        Some(HudPhase::Moving) => PhaseMoving,
                        Some(HudPhase::Clicking) => PhaseClicking,
                        Some(HudPhase::Dragging) => PhaseDragging,
                        Some(HudPhase::Scrolling) => PhaseScrolling,
                        Some(HudPhase::Typing) => PhaseTyping,
                        Some(HudPhase::Checking) => PhaseChecking,
                        None => StatusRunning,
                    }
                }
                PillState::Ready | PillState::Terminated => {
                    let path = PathBuilder::from_circle(x, y, 5. * s).unwrap();
                    if *state == PillState::Terminated {
                        fill(&mut p, &path, MUTED);
                        StatusStopped
                    } else {
                        stroke(&mut p, &path, INK, 1.8 * s);
                        StatusReady
                    }
                }
                PillState::Editing | PillState::Reviewing(_) => StatusEditing,
            };
            if *state == PillState::Listening && !layout.muted && !command.is_empty() {
                self.text(
                    &mut p,
                    layout.status,
                    command,
                    INK,
                    (14. * s, Weight::SEMIBOLD, Align::Right),
                    true,
                );
            } else if *state != PillState::Editing {
                self.wrapped(
                    &mut p,
                    layout.status,
                    c.text(layout.notice.unwrap_or(key)),
                    s,
                    Weight::SEMIBOLD,
                    Align::Left,
                );
            }
        }
        if let Some(mark) = &layout.recording {
            self.recording_mark(&mut p, layout, mark);
        }
        if let Some(b) = layout.stop {
            let square = Rect {
                x: b.x + px(8.) as i32,
                y: b.y + (b.height.saturating_sub(px(10.)) / 2) as i32,
                width: px(10.),
                height: px(10.),
            };
            if let Some(path) = rounded(square, 2. * s) {
                fill(&mut p, &path, ACCENT);
            }
            let label = Rect {
                x: b.x + px(26.) as i32,
                width: b.width.saturating_sub(px(26.)),
                ..b
            };
            self.text(
                &mut p,
                label,
                c.text(BtnStop),
                Color::rgb(255, 182, 156),
                (14. * s, Weight::SEMIBOLD, Align::Left),
                false,
            );
        }
        Ok(p)
    }

    fn wrapped(
        &mut self,
        pixels: &mut Pixmap,
        mut b: Rect,
        text: &str,
        s: f32,
        weight: Weight,
        align: Align,
    ) {
        let mut buffer = wrap_text(&mut self.fonts, text, Some(b.width), s, weight);
        if align == Align::Center {
            for line in &mut buffer.lines {
                line.set_align(Some(align));
            }
            buffer.shape_until_scroll(&mut self.fonts, false);
        }
        let h = buffer
            .layout_runs()
            .last()
            .map_or(0, |r| (r.line_top + r.line_height).ceil() as u32);
        let inset = b.height.saturating_sub(h) / 2;
        b.y += inset as i32;
        b.height -= inset;
        draw_buffer(
            (&mut self.fonts, &mut self.cache),
            pixels,
            b,
            INK,
            &mut buffer,
        );
    }
}

fn alpha(c: Color, opacity: f32) -> Color {
    Color::rgba(c.r(), c.g(), c.b(), (c.a() as f32 * opacity) as u8)
}

struct Marks<'a> {
    pixels: &'a mut Pixmap,
    damage: Vec<Rect>,
    scale: f32,
}

impl Marks<'_> {
    fn mark(&mut self, path: &Path, padding: f32) {
        let b = path.bounds();
        let pad = padding * self.scale + 1.;
        let x = (b.left() - pad).floor().max(0.) as i32;
        let y = (b.top() - pad).floor().max(0.) as i32;
        let right = ((b.right() + pad).ceil() as u32).min(self.pixels.width());
        let bottom = ((b.bottom() + pad).ceil() as u32).min(self.pixels.height());
        if right > x as u32 && bottom > y as u32 {
            self.damage.push(Rect {
                x,
                y,
                width: right - x as u32,
                height: bottom - y as u32,
            });
        }
    }

    fn ring(&mut self, (x, y): (f32, f32), radius: f32, opacity: f32) {
        let s = self.scale;
        if let Some(path) = PathBuilder::from_circle(x, y, radius * s) {
            self.mark(&path, 3.);
            stroke(self.pixels, &path, alpha(COAL, opacity), 3.5 * s);
            stroke(self.pixels, &path, alpha(INK, opacity), 1.5 * s);
        }
    }

    fn target(&mut self, b: Option<Rect>, (x, y): (f32, f32), opacity: f32) {
        let s = self.scale;
        if let Some(rect) = b {
            if let Some(path) = rounded(rect, 8. * s) {
                self.mark(&path, 3.);
                fill(self.pixels, &path, alpha(GLASS_GLOW, opacity * 0.08));
                stroke(
                    self.pixels,
                    &path,
                    alpha(SOFT_SHADOW, opacity * 0.18),
                    2.6 * s,
                );
                stroke(
                    self.pixels,
                    &path,
                    alpha(GLASS_LINE, opacity * 0.85),
                    1.4 * s,
                );
            }
        } else if let Some(path) = PathBuilder::from_circle(x, y, 21.0 * s) {
            self.mark(&path, 4.);
            stroke(
                self.pixels,
                &path,
                alpha(GLASS_GLOW, opacity * 0.22),
                4. * s,
            );
            stroke(
                self.pixels,
                &path,
                alpha(SOFT_SHADOW, opacity * 0.18),
                2.4 * s,
            );
            stroke(
                self.pixels,
                &path,
                alpha(GLASS_LINE, opacity * 0.78),
                1.35 * s,
            );
        }
    }
}

impl Renderer {
    pub(super) fn cues(
        &mut self,
        pixels: &mut Pixmap,
        cues: &native::Cues,
        workspace: Rect,
        layout: &PillLayout,
    ) -> Vec<Rect> {
        let s = layout.scale;
        let point = |(x, y): (i32, i32)| {
            (
                x.saturating_sub(workspace.x) as f32 + 0.5,
                y.saturating_sub(workspace.y) as f32 + 0.5,
            )
        };
        let mut marks = Marks {
            pixels,
            damage: vec![],
            scale: s,
        };
        if let Some(p) = cues.pointing {
            let (x, y) = point(p);
            if let Some(ring) = PathBuilder::from_circle(x, y, 10.) {
                marks.mark(&ring, 4.);
                outline(marks.pixels, &ring);
            }
        }
        // #7DD3FC. Taper by sample order even for a single burst of equal timestamps.
        for (i, pair) in cues.trail.windows(2).enumerate() {
            let (x, y) = point(pair[0].0);
            let (u, v) = point(pair[1].0);
            let weight = (i + 1) as f32 / (cues.trail.len() - 1) as f32;
            let mut line = PathBuilder::new();
            line.move_to(x, y);
            line.line_to(u, v);
            if let Some(path) = line.finish() {
                marks.mark(&path, 3.);
                stroke(
                    marks.pixels,
                    &path,
                    alpha(GLASS_GLOW, (0.2 + 0.6 * weight) * pair[0].1),
                    (1. + 4. * weight) * s,
                );
            }
        }
        if let Some(&(p, opacity)) = cues.trail.last() {
            let (x, y) = point(p);
            if let Some(dot) = PathBuilder::from_circle(x, y, 3. * s) {
                marks.mark(&dot, 1.);
                fill(marks.pixels, &dot, alpha(GLASS_GLOW, opacity));
            }
        }
        for &(from, to) in &cues.paths {
            let s = self.scale_at(to, s);
            marks.scale = s;
            if let Some(path) = arrow(point(from), point(to), s) {
                marks.mark(&path, 3.);
                stroke(marks.pixels, &path, alpha(COAL, 0.9), 4.5 * s);
                stroke(marks.pixels, &path, alpha(GLASS_GLOW, 0.9), 2.5 * s);
            }
        }
        if let Some((p, t)) = cues.landing {
            let s = self.scale_at(p, s);
            marks.scale = s;
            let (x, y) = point(p);
            if let Some(ring) = PathBuilder::from_circle(x, y, (8. + 24. * t) * s) {
                marks.mark(&ring, 2.);
                stroke(marks.pixels, &ring, alpha(GLASS_GLOW, 1. - t), 2. * s);
            }
        }
        let mut occupied = Vec::new();
        for &(p, index) in &cues.badges {
            marks.scale = self.scale_at(p, s);
            marks.ring(point(p), 12., 1.);
            self.marker(
                &mut marks,
                workspace,
                p,
                &index.to_string(),
                GLASS_GLOW,
                &mut occupied,
            );
        }
        marks.scale = s;
        if let Some((target, opacity)) = cues.target {
            let b = target.bounds.map(|r| Rect {
                x: r.x.saturating_sub(workspace.x),
                y: r.y.saturating_sub(workspace.y),
                ..r
            });
            marks.target(b, point(target.point), opacity);
        }
        if let Some((from, to)) = cues.drag {
            let (x, y) = point(from);
            let (u, v) = point(to);
            let mut path = PathBuilder::new();
            path.move_to(x, y);
            path.line_to(u, v);
            if let Some(path) = path.finish() {
                marks.mark(&path, 2.);
                stroke(marks.pixels, &path, alpha(SOFT_SHADOW, 0.22), 2.4 * s);
                stroke(marks.pixels, &path, alpha(GLASS_GLOW, 0.85), 1.5 * s);
            }
            marks.ring((u, v), 8., 1.);
        }
        if let Some((p, t)) = cues.ripple {
            marks.ring(point(p), 28. - 20. * (1. - t).powi(3), 1. - t);
        }
        if let Some(text) = &cues.shortcut {
            let mut badge = layout.badge(&mut self.fonts, text);
            badge.x -= workspace.x;
            badge.y -= workspace.y;
            if let Some(path) = rounded(badge, 10. * s) {
                marks.mark(&path, 2.);
                fill(marks.pixels, &path, DARK);
                stroke(marks.pixels, &path, RIM, 1.5 * s);
                self.wrapped(
                    marks.pixels,
                    inset(badge, (10. * s).round() as u32, 0),
                    text,
                    s,
                    Weight::NORMAL,
                    Align::Center,
                );
            }
        }
        if let Some(reply) = cues.reply.as_deref()
            && let Some(mut card) = layout.reply_card(&mut self.fonts, reply)
        {
            card.bounds.x -= workspace.x;
            card.bounds.y -= workspace.y;
            card.viewport.x -= workspace.x;
            card.viewport.y -= workspace.y;
            self.draw_reply_card(&mut marks, &card);
        }
        if !cues.paths.is_empty() {
            self.clip_outputs(marks.pixels, workspace, &marks.damage);
        }
        marks.damage
    }

    fn draw_reply_card(&mut self, marks: &mut Marks<'_>, card: &layout::ReplyCardLayout) {
        let s = marks.scale;
        let b = card.bounds;
        let shadow_pad = (2. * s).round().max(1.) as u32;
        let shadow_rect = Rect {
            x: b.x.saturating_sub_unsigned(shadow_pad),
            y: b.y.saturating_sub_unsigned(shadow_pad / 2),
            width: b.width + 2 * shadow_pad,
            height: b.height + 2 * shadow_pad,
        };
        if let Some(shadow_path) = rounded(shadow_rect, 16. * s) {
            marks.mark(&shadow_path, 3.);
            fill(marks.pixels, &shadow_path, Color::rgba(10, 12, 16, 76));
        }
        if let Some(body_path) = rounded(b, 14. * s) {
            marks.mark(&body_path, 2.);
            fill(marks.pixels, &body_path, Color::rgba(20, 21, 24, 234));
            stroke(
                marks.pixels,
                &body_path,
                Color::rgba(116, 116, 119, 195),
                (1.1 * s).max(1.),
            );
        }
        let bar_w = (3. * s).round().max(2.);
        let bar_x = (b.x as f32 + (9. * s).round()).min((card.viewport.x - 2) as f32);
        let bar_top = card.viewport.y as f32 + (2. * s);
        let bar_h = (card.viewport.height as f32 - 4. * s).max(6. * s);
        if bar_x >= b.x as f32
            && let Some(bar_rect) = tiny_skia::Rect::from_xywh(bar_x, bar_top, bar_w, bar_h)
        {
            marks
                .pixels
                .fill_rect(bar_rect, &paint(ACCENT), Transform::identity(), None);
        }
        if card.viewport.width > 0 && card.viewport.height > 0 {
            let mut buffer = wrap_text(
                &mut self.fonts,
                &card.text,
                Some(card.inner_width),
                s,
                Weight::NORMAL,
            );
            let mut scroll = buffer.scroll();
            scroll.vertical = card.scroll_y as f32;
            buffer.set_size(
                Some(card.inner_width as f32),
                Some(card.viewport.height as f32),
            );
            buffer.set_scroll(scroll);
            buffer.shape_until_scroll(&mut self.fonts, false);

            let header_end_y = card
                .text
                .starts_with("你：")
                .then(|| card.text.split_once('\n'))
                .flatten()
                .map_or(0_i32, |(head, _)| {
                    measure_text(
                        &mut self.fonts,
                        head,
                        Some(card.inner_width),
                        s,
                        Weight::NORMAL,
                    )
                    .1 as i32
                        - card.scroll_y as i32
                });
            let is_warn = card.text.contains("\n⚠ ") || card.text.starts_with("⚠ ");
            let header_tint = Color::rgb(138, 212, 252);
            let body_tint = if is_warn { AMBER } else { INK };

            let (pw, ph) = (marks.pixels.width() as i32, marks.pixels.height() as i32);
            let vp = card.viewport;
            let dst = marks.pixels.data_mut();
            let left = buffer.scroll().horizontal.round() as i32;
            buffer.draw(&mut self.fonts, &mut self.cache, INK, |x, y, w, h, c| {
                let x = x - left;
                for py in y..y + h as i32 {
                    let tint = if py < header_end_y {
                        header_tint
                    } else {
                        body_tint
                    };
                    for px in x..x + w as i32 {
                        let (dx, dy) = (vp.x + px, vp.y + py);
                        if px < 0
                            || py < 0
                            || px >= vp.width as i32
                            || py >= vp.height as i32
                            || !(0..pw).contains(&dx)
                            || !(0..ph).contains(&dy)
                        {
                            continue;
                        }
                        let i = 4 * (dy as usize * pw as usize + dx as usize);
                        let alpha = u32::from(c.a());
                        for (d, src_ch) in dst[i..i + 4]
                            .iter_mut()
                            .zip([tint.r(), tint.g(), tint.b(), 255])
                        {
                            *d = ((u32::from(src_ch) * alpha + u32::from(*d) * (255 - alpha) + 127)
                                / 255) as u8;
                        }
                    }
                }
            });

            if header_end_y > 2
                && (header_end_y as u32 + 4) < card.viewport.height
                && let Some(div) = tiny_skia::Rect::from_xywh(
                    card.viewport.x as f32,
                    (card.viewport.y + header_end_y) as f32,
                    card.viewport.width as f32,
                    (1.0 * s).max(1.0),
                )
            {
                marks.pixels.fill_rect(
                    div,
                    &paint(Color::rgba(148, 163, 184, 54)),
                    Transform::identity(),
                    None,
                );
            }
            if card.overflow_px > 0 {
                let track_h = card.viewport.height as f32;
                let total_h = track_h + card.overflow_px as f32;
                let thumb_h = (track_h * track_h / total_h).max(10. * s).min(track_h);
                let ratio = (card.scroll_y as f32 / card.overflow_px as f32).clamp(0., 1.);
                let thumb_y = card.viewport.y as f32 + (track_h - thumb_h) * ratio;
                let thumb_x = (b.x + b.width as i32) as f32 - (7. * s).round();
                if let Some(r) =
                    tiny_skia::Rect::from_xywh(thumb_x, thumb_y, (2. * s).max(1.5), thumb_h)
                {
                    marks
                        .pixels
                        .fill_rect(r, &paint(MUTED), Transform::identity(), None);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::{AgentPermissionRequest, JobRef};

    fn cards(summary: &str) -> [(PillState, HudPresentation); 2] {
        let prompt = ReviewPrompt {
            review_id: 1,
            presentation_id: 12,
            details: ReviewDetails::from_summary(summary),
            deadline: Instant::now() + std::time::Duration::from_secs(30),
        };
        [
            (
                PillState::Reviewing(prompt.clone()),
                HudPresentation::Trusted(TrustedPresentation::DesktopReview {
                    prompt,
                    preview: None,
                }),
            ),
            (
                PillState::Running,
                HudPresentation::Trusted(TrustedPresentation::AgentPermission {
                    presentation_id: 13,
                    uplink_name: "codex".into(),
                    request: AgentPermissionRequest {
                        job_ref: JobRef(uuid::Uuid::nil()),
                        request_id: "request".into(),
                        title: summary.into(),
                        allow_once: Some("once".into()),
                        reject_once: None,
                    },
                }),
            ),
        ]
    }

    #[test]
    fn scrolled_preedit_keeps_the_mark_and_selection_in_the_editor() {
        let mut renderer = Renderer::new();
        for scale in [1., 2.] {
            let px = |v: f32| (v * scale) as u32;
            let field = Rect {
                x: 8,
                y: 4,
                width: px(96.),
                height: px(32.),
            };
            let prefix = "a😀".repeat(24);
            let text = format!("{prefix}にほん suffix");
            let start = prefix.len();
            let mark = start..start + "にほん".len();
            let mut paint = |selected| {
                let mut image = Pixmap::new(field.width + 16, field.height + 8).unwrap();
                EDITOR_RANGES.set(Some(EditorRanges {
                    marked: mark.clone(),
                    selected,
                }));
                renderer.editor(&mut image, field, &text, "", scale);
                assert!(EDITOR_RANGES.take().is_none());
                let anchor = CANDIDATE.take().unwrap();
                (image, anchor)
            };
            let (image, left) = paint(start..start);
            let (_, selection) = paint(start..mark.end);
            let (_, right) = paint(mark.end..mark.end);
            assert_eq!(left.width, 0);
            assert_eq!(right.width, 0);
            assert!(selection.width > 0);
            assert_eq!(left.x, selection.x);
            assert_eq!(right.x, selection.x + selection.width as i32);
            let y = (left.y + left.height as i32) as u32;
            let underline = |x| image.pixel(x, y).unwrap().blue() == GLASS_GLOW.b();
            assert!((left.x as u32..right.x as u32).all(underline));
            assert!((0..image.width()).all(|x| {
                (0..image.height()).all(|y| {
                    field.contains(x as i32, y as i32) || image.pixel(x, y).unwrap().alpha() == 0
                })
            }));
        }
    }

    #[test]
    fn speech_preview_keeps_stop_and_the_spoken_end_at_the_trailing_edge() {
        let mut renderer = Renderer::new();
        for (width, scale) in [(1200, 1.), (1200, 1.5), (320, 1.), (220, 1.)] {
            let host = Rect {
                x: -800,
                y: 22,
                width,
                height: 600,
            };
            let scene = Scene {
                revision: 0,
                bounds: host,
                shapes: vec![],
                pill: PillState::Listening,
            };
            let mut layout = PillLayout::live_with_fonts(
                &scene,
                host,
                HudOptions {
                    scale: Some(scale),
                    ..Default::default()
                },
                &HudPresentation::None,
                &mut renderer.fonts,
            );
            let rest = layout.clone();
            let anchor = rest.bounds.x + rest.stop.unwrap().x;
            let mut previous = rest.bounds.width;
            for t in [0.25, 0.5, 0.75, 1.] {
                layout.speech_width(t);
                let b = layout.bounds;
                assert_eq!((b.y, b.height), (rest.bounds.y, rest.bounds.height));
                if width >= 320 {
                    assert_eq!(b.height, (44. * scale).round() as u32);
                }
                assert!(b.x >= host.x && b.width >= previous);
                assert_eq!(b.x + layout.stop.unwrap().x, anchor);
                assert_eq!(
                    b.y + layout.stop.unwrap().y,
                    rest.bounds.y + rest.stop.unwrap().y
                );
                previous = b.width;
            }
            assert_eq!(
                previous,
                ((448. * scale) as u32).min((width + rest.bounds.width) / 2)
            );
            if width == 1200 && scale == 1. {
                let mut paint =
                    |text: &str| renderer.pill(&scene.pill, &layout, text, None).unwrap();
                let short = paint("last");
                let mic = short.pixel(21, 22).unwrap();
                assert_eq!([mic.red(), mic.green(), mic.blue()], [217, 78, 40]);
                let text = layout.status;
                let right = (text.x as u32) + text.width;
                let has_ink = |x| (3..41).any(|y| short.pixel(x, y).unwrap().red() > 140);
                assert!(!(text.x as u32..right - 64).any(has_ink));
                assert!((right - 8..right).any(has_ink));
                let long = "speech ".repeat(40);
                let a = paint(&format!("A {long}today"));
                let b = paint(&format!("B {long}today"));
                let c = paint(&format!("A {long}later"));
                assert!(a.data() == b.data());
                assert!(a.data() != c.data());
            }
            layout.speech_width(0.);
            assert_eq!(layout.bounds, rest.bounds);
            assert_eq!(layout.status, rest.status);
            assert_eq!(layout.editor, rest.editor);
            assert_eq!(layout.stop, rest.stop);
        }
    }

    #[test]
    fn hud_sans_shapes_russian_letters_at_body_and_control_weights() {
        let mut fonts = font_system();
        for weight in [Weight::NORMAL, Weight::MEDIUM, Weight::SEMIBOLD] {
            let text = "ЁёЙйЩщЪъЫы";
            let buffer = wrap_text(&mut fonts, text, None, 1., weight);
            let glyphs = buffer.layout_runs().flat_map(|run| run.glyphs);
            assert_eq!(
                glyphs.filter(|g| g.glyph_id != 0).count(),
                text.chars().count()
            );
        }
    }

    #[test]
    fn trusted_cards_start_with_text_inside_a_perimeter_halo() {
        let mut renderer = Renderer::new();
        let host = Rect {
            x: -800,
            y: 40,
            width: 800,
            height: 600,
        };
        for (pill, presentation) in cards("Send report") {
            let scene = Scene {
                revision: 1,
                bounds: host,
                shapes: vec![],
                pill,
            };
            let frame = renderer
                .render(&scene, host, host, &presentation, 0)
                .unwrap();
            let color = |x, y| frame.pill.pixel(x, y).unwrap();
            let vermilion = |x, y| {
                let c = color(x, y);
                (c.red(), c.green(), c.blue()) == (217, 78, 40)
            };
            assert!((0..12).any(|x| vermilion(x, 38)));
            let (w, h) = (frame.pill.width(), frame.pill.height());
            assert!((w - 8..w).any(|x| vermilion(x, 38)));
            assert!((h - 8..h).any(|y| vermilion(40, y)));
            assert!((14..46).any(|y| (18..60).any(|x| color(x, y).green() > 190)));
            assert_eq!(frame.layout.status.x, 18);
        }
    }

    #[test]
    fn localized_card_controls_fit_and_stop_stays_put() {
        use crate::{desktop::InputSource, i18n::Locale};
        let mut renderer = Renderer::new();
        for scale in [1., 1.5, 2.] {
            for logical_width in [280, 640, 800] {
                let host = Rect {
                    x: -2048,
                    y: 10,
                    width: (logical_width as f32 * scale) as u32,
                    height: 1080,
                };

                for locale in Locale::ALL {
                    for (pill, presentation) in
                        cards("Enviar informe | 送信前に内容を確認してください")
                    {
                        let scene = Scene {
                            revision: 1,
                            bounds: host,
                            shapes: vec![],
                            pill,
                        };
                        let layout = PillLayout::live_with_fonts(
                            &scene,
                            host,
                            HudOptions {
                                locale,
                                scale: Some(scale),
                                ..Default::default()
                            },
                            &presentation,
                            &mut renderer.fonts,
                        );
                        let card = layout.card.as_ref().unwrap();

                        let stop = layout.stop.unwrap();
                        assert_eq!(
                            stop.x as u32 + stop.width + (18. * scale).round() as u32,
                            layout.bounds.width
                        );
                        let buttons = [
                            (layout.confirm.unwrap(), card.accept),
                            (layout.cancel.unwrap(), card.decline),
                            (stop, I18nCatalog::new(locale).text(MsgKey::BtnStop)),
                        ];
                        for (r, label) in buttons {
                            assert!(r.x >= 0 && r.x as u32 + r.width <= layout.bounds.width);
                            assert!(r.y >= 0 && r.y as u32 + r.height <= layout.bounds.height);
                            let mut sample =
                                Buffer::new_empty(Metrics::new(14. * scale, 36. * scale));
                            sample.set_text(
                                label,
                                &Attrs::new().weight(Weight::BOLD),
                                Shaping::Advanced,
                                None,
                            );
                            sample.shape_until_scroll(&mut renderer.fonts, false);
                            assert!(
                                sample.layout_runs().all(|run| run.line_w <= r.width as f32),
                                "{label:?} {r:?}"
                            );
                            for b in [
                                Some(layout.status),
                                card.timer,
                                Some(card.summary),
                                layout.confirm,
                                layout.cancel,
                                layout.stop,
                            ]
                            .into_iter()
                            .flatten()
                            .filter(|b| *b != r)
                            {
                                assert!(
                                    r.x + r.width as i32 <= b.x
                                        || b.x + b.width as i32 <= r.x
                                        || r.y + r.height as i32 <= b.y
                                        || b.y + b.height as i32 <= r.y,
                                    "{locale:?} {r:?} overlaps {b:?}"
                                );
                            }
                        }
                        assert_eq!(
                            layout.hit_test(
                                &scene.pill,
                                stop.x + 5,
                                stop.y + 5,
                                Instant::now(),
                                InputSource::Physical
                            ),
                            Some(OverlayEvent::StopClicked)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn narrow_cards_display_the_end_of_a_wrapped_summary() {
        let mut renderer = Renderer::new();
        let host = Rect {
            x: -280,
            y: 50,
            width: 280,
            height: 600,
        };
        let a = cards("Enviar el informe del proyecto al equipo de revisión A");
        let b = cards("Enviar el informe del proyecto al equipo de revisión B");
        for (first, second) in a.into_iter().zip(b) {
            let mut paint = |(pill, presentation)| {
                let scene = Scene {
                    revision: 1,
                    bounds: host,
                    shapes: vec![],
                    pill,
                };
                let layout = PillLayout::live_with_fonts(
                    &scene,
                    host,
                    HudOptions {
                        locale: crate::i18n::Locale::Es,
                        ..Default::default()
                    },
                    &presentation,
                    &mut renderer.fonts,
                );
                renderer.pill(&scene.pill, &layout, "", None).unwrap()
            };
            assert!(paint(first).data() != paint(second).data());
        }
    }
}
