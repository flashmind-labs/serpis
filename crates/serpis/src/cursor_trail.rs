//! Serpis-wide cursor trail animation modeled on Kitty's `cursor_trail`.
//!
//! Each corner of the trail quad decays exponentially toward the corresponding corner of the
//! active cursor rectangle (`1 - 2^(-10 * dt / decay)`). Leading corners (aligned with the
//! movement direction) use `decay_fast` and trailing corners use `decay_slow`, creating the
//! tapered comet/smear shape. The active cursor's own rectangle is excluded geometrically so
//! block cursors and the characters drawn inside them stay razor-sharp.

use std::cell::RefCell;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use egui::{Color32, Pos2, Rect, Vec2};
use serde_json::{Value, json};

use crate::editor::Editor;

/// Longest first-frame step after an idle gap or window switch (one frame at 60 FPS),
/// matching Kitty's `WINDOW_CHANGE_MAX_STEP` so trails never teleport after being idle.
const IDLE_MAX_STEP: f32 = 1.0 / 60.0;
/// Cap per-frame integration step so brief stalls don't snap the trail instantaneously.
const FRAME_MAX_STEP: f32 = 0.05;
/// Stop animating once every corner is within half a point of its target corner.
const SETTLE_THRESHOLD_PT: f32 = 0.5;
/// Cap animation wakeups to ~120 Hz so occluded/background windows never busy-spin at 0 ms.
const ANIM_REPAINT_INTERVAL: Duration = Duration::from_millis(8);

/// Active cursor reported by whichever view drew the focused cursor this frame.
#[derive(Clone, Copy, Debug)]
struct ReportedCursor {
    rect: Rect,
    cell: Vec2,
    color: Color32,
    context: u64,
}

#[derive(Clone, Copy, Debug)]
struct Config {
    /// Dwell time in ms before following a new cursor position (`0` disables the trail).
    dwell_ms: f64,
    decay_fast: f32,
    decay_slow: f32,
    threshold_x: f32,
    threshold_y: f32,
    opacity_scale: f32,
    color_override: Option<Color32>,
}

impl Config {
    fn from_editor(ed: &Editor) -> Self {
        let dwell_ms = match ed.var("cursor-trail") {
            Some(Value::Bool(false)) => 0.0,
            Some(Value::Bool(true)) => 3.0,
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0).max(0.0),
            _ => 3.0,
        };
        let (decay_fast, decay_slow) = match ed.var("cursor-trail-decay") {
            Some(Value::Array(a)) if a.len() >= 2 => {
                let f = a[0].as_f64().unwrap_or(0.1).clamp(0.005, 5.0) as f32;
                let s = a[1].as_f64().unwrap_or(0.4).clamp(f as f64, 5.0) as f32;
                (f, s)
            }
            Some(Value::Number(n)) => {
                let s = n.as_f64().unwrap_or(0.4).clamp(0.005, 5.0) as f32;
                ((s * 0.25).max(0.005), s)
            }
            _ => (0.1, 0.4),
        };
        let (threshold_x, threshold_y) = match ed.var("cursor-trail-start-threshold") {
            Some(Value::Array(a)) if a.len() >= 2 => (
                a[0].as_f64().unwrap_or(2.0).max(0.0) as f32,
                a[1].as_f64().unwrap_or(2.0).max(0.0) as f32,
            ),
            Some(Value::Number(n)) => {
                let v = n.as_f64().unwrap_or(2.0).max(0.0) as f32;
                (v, v)
            }
            _ => (2.0, 2.0),
        };
        let opacity_scale = ed
            .var("cursor-trail-opacity")
            .and_then(Value::as_f64)
            .unwrap_or(0.85)
            .clamp(0.0, 1.0) as f32;
        let color_override = ed
            .var_str("cursor-trail-color")
            .filter(|s| !s.is_empty() && s != "none" && s != "cursor")
            .and_then(|s| resolve_color(&ed.theme, &s));
        Config {
            dwell_ms,
            decay_fast,
            decay_slow,
            threshold_x,
            threshold_y,
            opacity_scale,
            color_override,
        }
    }
}

fn resolve_color(theme: &crate::theme::Theme, spec: &str) -> Option<Color32> {
    match spec.trim() {
        "accent" => Some(theme.accent),
        "fg" => Some(theme.fg),
        other => crate::themes::accent_color(theme, other),
    }
}

/// Snapshot exposed to tests via `serpis.debug.cursor_trail()`.
#[derive(Clone, Debug)]
pub struct DebugSnapshot {
    pub active: bool,
    pub opacity: f32,
    pub corners: [Pos2; 4],
    pub target: Rect,
}

#[derive(Default)]
struct State {
    /// Cursor reported during the current frame (cleared in `begin_frame`).
    reported: Option<ReportedCursor>,
    /// Last raw cursor rectangle observed (for Kitty's dwell timer).
    raw_rect: Option<Rect>,
    raw_context: u64,
    raw_changed_at: Option<Instant>,
    /// Committed target rectangle that the trail corners chase.
    target: Option<Rect>,
    target_cell: Vec2,
    target_color: Color32,
    target_context: u64,
    /// Trail quad corners: 0=top-right, 1=bottom-right, 2=bottom-left, 3=top-left.
    corners: [Pos2; 4],
    initialized: bool,
    needs_render: bool,
    opacity: f32,
    updated_at: Option<Instant>,
    viewport_size: Option<Vec2>,
}

thread_local! {
    static TRAIL: RefCell<State> = RefCell::new(State::default());
}

/// Corner order matching Kitty's `cursor_trail.c`: top-right, bottom-right, bottom-left, top-left.
#[inline]
fn rect_corners(r: Rect) -> [Pos2; 4] {
    [
        egui::pos2(r.max.x, r.min.y),
        egui::pos2(r.max.x, r.max.y),
        egui::pos2(r.min.x, r.max.y),
        egui::pos2(r.min.x, r.min.y),
    ]
}

fn id_hash(id: egui::Id) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut h);
    h.finish()
}

pub fn install(ed: &mut Editor) {
    ed.defvar(
        "cursor-trail",
        json!(3),
        "Cursor trail animation dwell time in milliseconds, like Kitty's cursor_trail (0 or false disables it). Smaller values (1–10) trigger immediately; larger values (e.g. 200) ignore brief cursor bounces during TUI redraws.",
    );
    ed.defvar(
        "cursor-trail-decay",
        json!([0.1, 0.4]),
        "Fast and slow decay times in seconds ([fast, slow]) for the cursor trail's leading and trailing corners, like Kitty's cursor_trail_decay.",
    );
    ed.defvar(
        "cursor-trail-start-threshold",
        json!(2),
        "Minimum distance in cursor cells (a number, or [x, y]) before starting a cursor trail within the same view. Switching windows, panes, or prompts always animates.",
    );
    ed.defvar(
        "cursor-trail-color",
        Value::Null,
        "Color of the cursor trail: null/\"none\" follows the active cursor color, or a palette name (\"accent\", \"blue\", \"cyan\", ...) or \"#rrggbb\".",
    );
    ed.defvar(
        "cursor-trail-opacity",
        json!(0.85),
        "Maximum opacity of the cursor trail (0.0 to 1.0).",
    );
}

/// Reset per-frame cursor capture at the start of `ui::draw`.
pub fn begin_frame() {
    TRAIL.with(|s| {
        s.borrow_mut().reported = None;
    });
}

/// Report the focused cursor drawn this frame so the global trail follows it.
///
/// `rect` is the exact painted cursor rectangle (block, bar, or underline), `cell` is the
/// surrounding character cell size (used for the cell-distance threshold), and `context` identifies
/// the window/pane/sub-view so switching panes always triggers a trail.
pub fn report(rect: Rect, cell: Vec2, color: Color32, context: egui::Id) {
    if !rect.is_positive() {
        return;
    }
    let cell = Vec2::new(cell.x.max(4.0), cell.y.max(8.0));
    TRAIL.with(|s| {
        s.borrow_mut().reported = Some(ReportedCursor {
            rect,
            cell,
            color,
            context: id_hash(context),
        });
    });
}

/// Current trail state for UI tests (`serpis.debug.cursor_trail()`).
pub fn debug_state() -> Option<DebugSnapshot> {
    TRAIL.with(|s| {
        let st = s.borrow();
        let target = st.target?;
        Some(DebugSnapshot {
            active: st.needs_render && st.opacity > 0.0,
            opacity: st.opacity,
            corners: st.corners,
            target,
        })
    })
}

/// Advance the cursor trail simulation and paint it onto the appropriate overlay layer.
pub fn draw(ui: &egui::Ui, ed: &Editor, full: Rect) {
    let cfg = Config::from_editor(ed);
    let now = Instant::now();
    let result = TRAIL.with(|cell| {
        let mut st = cell.borrow_mut();
        st.step(cfg, full.size(), now)
    });
    let Some(frame) = result else { return };
    if let Some(wait) = frame.repaint_after {
        if wait.is_zero() {
            ui.ctx().request_repaint();
        } else {
            ui.ctx().request_repaint_after(wait);
        }
    }
    if frame.render {
        let order = if ed.minibuffer.is_some() { egui::Order::Foreground } else { egui::Order::Middle };
        let layer = egui::LayerId::new(order, egui::Id::unique("serpis-cursor-trail"));
        let painter = ui.ctx().layer_painter(layer).with_clip_rect(full);
        paint_trail(&painter, frame.corners, frame.target, frame.color);
    }
}

struct StepResult {
    render: bool,
    corners: [Pos2; 4],
    target: Rect,
    color: Color32,
    repaint_after: Option<Duration>,
}

impl State {
    fn reset(&mut self) {
        self.initialized = false;
        self.needs_render = false;
        self.opacity = 0.0;
        self.target = None;
        self.raw_rect = None;
        self.raw_changed_at = None;
        self.updated_at = None;
    }

    fn step(&mut self, cfg: Config, viewport: Vec2, now: Instant) -> Option<StepResult> {
        if cfg.dwell_ms <= 0.0 || cfg.opacity_scale <= 0.0 {
            self.reset();
            return None;
        }

        let live_resize = self.viewport_size.is_some_and(|v| (v.x - viewport.x).abs() > 0.5 || (v.y - viewport.y).abs() > 0.5);
        self.viewport_size = Some(viewport);

        let reported = self.reported;
        let visible = reported.is_some();
        let mut pending_dwell: Option<Duration> = None;
        let mut window_changed = false;
        let mut target_changed = false;

        if let Some(rep) = reported {
            let raw_moved = self.raw_rect != Some(rep.rect) || self.raw_context != rep.context;
            if raw_moved {
                self.raw_rect = Some(rep.rect);
                self.raw_context = rep.context;
                self.raw_changed_at = Some(now);
            }
            let dwell = Duration::from_secs_f64(cfg.dwell_ms / 1000.0);
            let elapsed_since_move = self.raw_changed_at.map_or(dwell, |t| now.saturating_duration_since(t));
            let context_switched = self.initialized && self.target_context != rep.context;

            // Context switches and first-frame initialization commit immediately; same-view moves
            // honor the dwell timer (`cursor-trail` ms), matching Kitty.
            if !self.initialized || context_switched || elapsed_since_move >= dwell {
                if !self.initialized {
                    self.corners = rect_corners(rep.rect);
                    self.target = Some(rep.rect);
                    self.target_cell = rep.cell;
                    self.target_color = rep.color;
                    self.target_context = rep.context;
                    self.opacity = 1.0;
                    self.initialized = true;
                    self.needs_render = false;
                    self.updated_at = Some(now);
                    return None;
                }
                if self.target != Some(rep.rect) || self.target_context != rep.context {
                    target_changed = true;
                    window_changed = self.target_context != rep.context;
                    self.target = Some(rep.rect);
                    self.target_context = rep.context;
                }
                self.target_cell = rep.cell;
                self.target_color = rep.color;
            } else {
                pending_dwell = Some(dwell - elapsed_since_move);
            }
        }

        if !self.initialized {
            return None;
        }
        let target = self.target?;

        let raw_dt = self.updated_at.map_or(IDLE_MAX_STEP, |t| now.saturating_duration_since(t).as_secs_f32());
        // Clamp first step after an idle gap or context switch so the trail animates instead of
        // jumping straight to the target (Kitty's `WINDOW_CHANGE_MAX_STEP`).
        let corner_dt = if (window_changed || (target_changed && !self.needs_render)) && raw_dt > IDLE_MAX_STEP {
            IDLE_MAX_STEP
        } else {
            raw_dt.min(FRAME_MAX_STEP)
        };

        let target_corners = rect_corners(target);
        let skip = live_resize
            || (!visible && self.opacity <= 0.0)
            || (!window_changed && !self.needs_render && below_threshold(&self.corners, &target_corners, self.target_cell, cfg.threshold_x, cfg.threshold_y));

        if skip {
            self.corners = target_corners;
        } else if corner_dt > 0.0 {
            advance_corners(&mut self.corners, target, target_corners, corner_dt, cfg.decay_fast, cfg.decay_slow);
        }

        // Smoothly fade opacity in when cursor is visible and out when hidden (Kitty's DECTCEM fade).
        let opacity_dt = raw_dt.min(FRAME_MAX_STEP);
        if visible {
            self.opacity = (self.opacity + opacity_dt / cfg.decay_slow).min(1.0);
        } else {
            self.opacity = (self.opacity - opacity_dt / cfg.decay_slow).max(0.0);
        }

        let mut still_moving = false;
        for i in 0..4 {
            if (target_corners[i].x - self.corners[i].x).abs() >= SETTLE_THRESHOLD_PT
                || (target_corners[i].y - self.corners[i].y).abs() >= SETTLE_THRESHOLD_PT
            {
                still_moving = true;
                break;
            }
        }
        if !still_moving {
            self.corners = target_corners;
        }
        self.needs_render = still_moving && self.opacity > 0.001;
        self.updated_at = Some(now);

        let alpha = (self.opacity * cfg.opacity_scale).clamp(0.0, 1.0);
        let base_color = cfg.color_override.unwrap_or(self.target_color);
        let color = base_color.gamma_multiply(alpha);

        let repaint_after = if self.needs_render {
            Some(ANIM_REPAINT_INTERVAL)
        } else {
            pending_dwell
        };

        Some(StepResult {
            render: self.needs_render,
            corners: self.corners,
            target,
            color,
            repaint_after,
        })
    }
}

fn below_threshold(corners: &[Pos2; 4], target_corners: &[Pos2; 4], cell: Vec2, tx: f32, ty: f32) -> bool {
    if tx <= 0.0 && ty <= 0.0 {
        return false;
    }
    let dx = ((corners[0].x - target_corners[0].x) / cell.x).round().abs();
    let dy = ((corners[0].y - target_corners[0].y) / cell.y).round().abs();
    dx <= tx && dy <= ty
}

/// Kitty's dot-product per-corner exponential ease-out (`cursor_trail.c:129-163`).
fn advance_corners(corners: &mut [Pos2; 4], target: Rect, target_corners: [Pos2; 4], dt: f32, decay_fast: f32, decay_slow: f32) {
    let center = target.center();
    let diag_half = (target.size().length() * 0.5).max(1e-4);
    let mut d = [Vec2::ZERO; 4];
    let mut dot = [0.0f32; 4];
    let mut min_dot = f32::MAX;
    let mut max_dot = f32::NEG_INFINITY;

    for i in 0..4 {
        let delta = target_corners[i] - corners[i];
        let len = delta.length();
        if len < 1e-4 {
            continue;
        }
        d[i] = delta;
        let to_corner = target_corners[i] - center;
        let v = (delta.x * to_corner.x + delta.y * to_corner.y) / (diag_half * len);
        dot[i] = v;
        min_dot = min_dot.min(v);
        max_dot = max_dot.max(v);
    }

    if min_dot == f32::MAX {
        return;
    }
    let span = max_dot - min_dot;
    for i in 0..4 {
        if d[i] == Vec2::ZERO {
            continue;
        }
        let decay = if span.abs() < 1e-6 {
            decay_slow
        } else {
            decay_slow + (decay_fast - decay_slow) * (dot[i] - min_dot) / span
        };
        let step = (1.0 - (-10.0 * dt as f64 / (decay as f64).max(1e-4)).exp2()) as f32;
        corners[i] += d[i] * step;
    }
}

/// Paint the convex envelope of `corners` with `exclude` (the active cursor rect) subtracted out,
/// using a single `egui::Mesh` so there are zero double-blending seams.
fn paint_trail(painter: &egui::Painter, corners: [Pos2; 4], exclude: Rect, color: Color32) {
    let hull = convex_hull_4(corners);
    if hull.len() < 3 {
        return;
    }
    let mut mesh = egui::Mesh::default();
    let mut scratch_a = Vec::with_capacity(8);
    let mut scratch_b = Vec::with_capacity(8);

    // Partition the plane outside `exclude` into 4 pairwise-disjoint convex half-plane regions:
    //   1) x <= exclude.min.x
    //   2) x >= exclude.max.x
    //   3) exclude.min.x <= x <= exclude.max.x && y <= exclude.min.y
    //   4) exclude.min.x <= x <= exclude.max.x && y >= exclude.max.y
    let mut emit = |poly: &[Pos2]| {
        if poly.len() < 3 {
            return;
        }
        let base = mesh.vertices.len() as u32;
        for &pos in poly {
            mesh.vertices.push(egui::epaint::Vertex { pos, uv: egui::epaint::WHITE_UV, color });
        }
        for i in 1..(poly.len() as u32 - 1) {
            mesh.indices.extend_from_slice(&[base, base + i, base + i + 1]);
        }
    };

    // 1. Left of cursor.
    clip_half_plane(&hull, &mut scratch_a, |p| exclude.min.x - p.x);
    emit(&scratch_a);

    // 2. Right of cursor.
    clip_half_plane(&hull, &mut scratch_a, |p| p.x - exclude.max.x);
    emit(&scratch_a);

    // Middle vertical band: exclude.min.x <= x <= exclude.max.x.
    clip_half_plane(&hull, &mut scratch_a, |p| p.x - exclude.min.x);
    clip_half_plane(&scratch_a, &mut scratch_b, |p| exclude.max.x - p.x);

    // 3. Above cursor inside the band.
    clip_half_plane(&scratch_b, &mut scratch_a, |p| exclude.min.y - p.y);
    emit(&scratch_a);

    // 4. Below cursor inside the band.
    clip_half_plane(&scratch_b, &mut scratch_a, |p| p.y - exclude.max.y);
    emit(&scratch_a);

    if !mesh.indices.is_empty() {
        painter.add(egui::Shape::mesh(mesh));
    }
}

/// Sutherland–Hodgman clip of a convex polygon against the half-plane `eval(p) >= 0`.
fn clip_half_plane(poly: &[Pos2], out: &mut Vec<Pos2>, eval: impl Fn(Pos2) -> f32) {
    out.clear();
    if poly.is_empty() {
        return;
    }
    let mut prev = *poly.last().unwrap();
    let mut prev_d = eval(prev);
    for &cur in poly {
        let cur_d = eval(cur);
        let prev_in = prev_d >= 0.0;
        let cur_in = cur_d >= 0.0;
        if cur_in != prev_in {
            let denom = prev_d - cur_d;
            if denom.abs() > 1e-6 {
                let t = (prev_d / denom).clamp(0.0, 1.0);
                out.push(egui::pos2(prev.x + (cur.x - prev.x) * t, prev.y + (cur.y - prev.y) * t));
            }
        }
        if cur_in {
            out.push(cur);
        }
        prev = cur;
        prev_d = cur_d;
    }
}

/// 2D convex hull of 4 points (Andrew's monotone chain) so mid-air direction reversals never
/// produce a self-intersecting bowtie quad.
fn convex_hull_4(mut pts: [Pos2; 4]) -> Vec<Pos2> {
    pts.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y)));
    let cross = |o: Pos2, a: Pos2, b: Pos2| (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x);
    let mut hull: Vec<Pos2> = Vec::with_capacity(6);
    for p in pts {
        while hull.len() >= 2 && cross(hull[hull.len() - 2], hull[hull.len() - 1], p) <= 1e-4 {
            hull.pop();
        }
        hull.push(p);
    }
    let lower_len = hull.len();
    for p in pts.into_iter().rev().skip(1) {
        while hull.len() > lower_len && cross(hull[hull.len() - 2], hull[hull.len() - 1], p) <= 1e-4 {
            hull.pop();
        }
        hull.push(p);
    }
    if hull.len() > 1 {
        hull.pop();
    }
    hull
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> Config {
        Config {
            dwell_ms: 1.0,
            decay_fast: 0.1,
            decay_slow: 0.4,
            threshold_x: 2.0,
            threshold_y: 2.0,
            opacity_scale: 0.85,
            color_override: None,
        }
    }

    #[test]
    fn leading_corners_move_faster_than_trailing_corners() {
        let start = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(10.0, 20.0));
        let target = Rect::from_min_size(egui::pos2(200.0, 0.0), Vec2::new(10.0, 20.0));
        let mut corners = rect_corners(start);
        advance_corners(&mut corners, target, rect_corners(target), 0.016, 0.1, 0.4);
        // Moving right: corners 0 & 1 (right edge) lead and travel further than corners 2 & 3 (left edge).
        let lead_progress = corners[0].x - start.max.x;
        let trail_progress = corners[3].x - start.min.x;
        assert!(lead_progress > trail_progress * 1.5, "lead={lead_progress}, trail={trail_progress}");
        // Top and bottom of the same edge stay aligned.
        assert!((corners[0].x - corners[1].x).abs() < 1e-3);
        assert!((corners[2].x - corners[3].x).abs() < 1e-3);
    }

    #[test]
    fn small_same_window_move_skips_but_window_switch_animates() {
        let cfg = test_cfg();
        let vp = Vec2::new(1000.0, 800.0);
        let t0 = Instant::now();
        let mut st = State::default();

        // First cursor report initializes without a trail.
        let r0 = Rect::from_min_size(egui::pos2(100.0, 100.0), Vec2::new(10.0, 20.0));
        st.reported = Some(ReportedCursor { rect: r0, cell: Vec2::new(10.0, 20.0), color: Color32::YELLOW, context: 1 });
        assert!(st.step(cfg, vp, t0).is_none());

        // 1-cell move in the same window is below threshold (2) -> no trail.
        let r1 = Rect::from_min_size(egui::pos2(110.0, 100.0), Vec2::new(10.0, 20.0));
        st.reported = Some(ReportedCursor { rect: r1, cell: Vec2::new(10.0, 20.0), color: Color32::YELLOW, context: 1 });
        let _ = st.step(cfg, vp, t0 + Duration::from_millis(16));
        let res = st.step(cfg, vp, t0 + Duration::from_millis(32)).unwrap();
        assert!(!res.render, "1-cell move should not trigger trail");

        // 1-cell move to a DIFFERENT window ALWAYS starts a trail.
        let r2 = Rect::from_min_size(egui::pos2(120.0, 100.0), Vec2::new(10.0, 20.0));
        st.reported = Some(ReportedCursor { rect: r2, cell: Vec2::new(10.0, 20.0), color: Color32::YELLOW, context: 2 });
        let res = st.step(cfg, vp, t0 + Duration::from_millis(500)).unwrap();
        assert!(res.render, "window switch must trigger trail even after idle gap");
    }

    #[test]
    fn dwell_timer_waits_and_large_jump_settles() {
        let mut cfg = test_cfg();
        cfg.dwell_ms = 50.0;
        let vp = Vec2::new(1000.0, 800.0);
        let t0 = Instant::now();
        let mut st = State::default();

        let r0 = Rect::from_min_size(egui::pos2(20.0, 20.0), Vec2::new(10.0, 20.0));
        st.reported = Some(ReportedCursor { rect: r0, cell: Vec2::new(10.0, 20.0), color: Color32::YELLOW, context: 1 });
        st.step(cfg, vp, t0);

        let r1 = Rect::from_min_size(egui::pos2(400.0, 300.0), Vec2::new(10.0, 20.0));
        st.reported = Some(ReportedCursor { rect: r1, cell: Vec2::new(10.0, 20.0), color: Color32::YELLOW, context: 1 });
        // At 10ms (< 50ms dwell), trail hasn't started yet but schedules a repaint.
        let early = st.step(cfg, vp, t0 + Duration::from_millis(10)).unwrap();
        assert!(!early.render);
        assert!(early.repaint_after.is_some());

        // Past 50ms dwell, trail animates smoothly and eventually settles.
        let active = st.step(cfg, vp, t0 + Duration::from_millis(70)).unwrap();
        assert!(active.render);
        let mut now = t0 + Duration::from_millis(70);
        let mut settled = false;
        for _ in 0..80 {
            now += Duration::from_millis(16);
            if !st.step(cfg, vp, now).unwrap().render {
                settled = true;
                break;
            }
        }
        assert!(settled, "trail should settle within ~1.2s");
    }

    #[test]
    fn cursor_rect_exclusion_leaves_zero_area_inside_cursor() {
        let hull = convex_hull_4([
            egui::pos2(210.0, 100.0),
            egui::pos2(210.0, 120.0),
            egui::pos2(100.0, 120.0),
            egui::pos2(100.0, 100.0),
        ]);
        let cursor = Rect::from_min_max(egui::pos2(200.0, 100.0), egui::pos2(210.0, 120.0));
        let mut left = Vec::new();
        clip_half_plane(&hull, &mut left, |p| cursor.min.x - p.x);
        assert_eq!(left.len(), 4);
        assert!(left.iter().all(|p| p.x <= cursor.min.x + 1e-4));

        // Total area of excluded regions must equal area(hull) - area(cursor).
        let area = |pts: &[Pos2]| -> f32 {
            if pts.len() < 3 {
                return 0.0;
            }
            let mut sum = 0.0;
            for i in 0..pts.len() {
                let a = pts[i];
                let b = pts[(i + 1) % pts.len()];
                sum += a.x * b.y - b.x * a.y;
            }
            (sum * 0.5).abs()
        };
        let mut right = Vec::new();
        let mut band_a = Vec::new();
        let mut band_b = Vec::new();
        let mut top = Vec::new();
        let mut bot = Vec::new();
        clip_half_plane(&hull, &mut right, |p| p.x - cursor.max.x);
        clip_half_plane(&hull, &mut band_a, |p| p.x - cursor.min.x);
        clip_half_plane(&band_a, &mut band_b, |p| cursor.max.x - p.x);
        clip_half_plane(&band_b, &mut top, |p| cursor.min.y - p.y);
        clip_half_plane(&band_b, &mut bot, |p| p.y - cursor.max.y);
        let kept = area(&left) + area(&right) + area(&top) + area(&bot);
        let expected = area(&hull) - cursor.area();
        assert!((kept - expected).abs() < 0.01, "kept={kept}, expected={expected}");
    }
}
