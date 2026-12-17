//! Frame rendering: the window tree (with draggable dividers and mouse controls in every
//! window header), the echo area / minibuffer, and the which-key popup.

use std::time::Duration;

use serde_json::Value;

use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};

use crate::buffer::WindowId;
use crate::editor::{Container, Kind, Level, Node, NodeRef};
use crate::minibuffer::{Preview, PreviewLayout};
use crate::packages::vim;
use crate::text::{CursorShape, PlainLines, ViewOptions};
use crate::theme::Face;
use crate::Editor;

/// Chrome heights at the default font size; they grow with `Theme::ui_scale`.
const HEADER_H: f32 = 30.0;
const GAP: f32 = 6.0;
const ECHO_H: f32 = 30.0;
/// Height of a tab bar (tabbed) or of one title bar (stacked).
const TAB_H: f32 = 24.0;

pub fn draw(ui: &mut egui::Ui, ed: &mut Editor) {
    let mut full = ui.max_rect();
    // UI tests at a set size (SERPIS_TEST_SIZE=WxH; ui-test.sh --narrow): serpis keeps to that
    // much of the window, whatever size the window manager gave it.
    if let Some(size) = ed.test_size {
        ui.painter().rect_filled(full, 0.0, Color32::BLACK);
        full.max = full.min + size.min(full.size());
    }
    ui.painter().rect_filled(full, 0.0, ed.theme.bg);
    let echo_h = (ECHO_H * ed.theme.ui_scale()).round();
    let mut body = Rect::from_min_max(full.min + Vec2::splat(GAP), egui::pos2(full.right() - GAP, full.bottom() - echo_h - GAP));
    ed.drop_targets.clear();
    crate::cursor_trail::begin_frame();
    if ed.var_bool("sidebar-visible") {
        // Set in points at the default font size; it grows with the text like the rest of the chrome.
        let w = ed.var("sidebar-width").and_then(Value::as_f64).unwrap_or(270.0) as f32 * ed.theme.ui_scale();
        let w = w.clamp(180.0, (body.width() - 200.0).max(180.0));
        // Flush with the window edge, on the app background like a native sidebar.
        let side = Rect::from_min_max(full.min, egui::pos2(full.left() + w, full.bottom() - echo_h));
        body.min.x = side.right() + GAP / 2.0;
        let acts = ed.timed(|_| "sidebar".into(), |ed| crate::sidebar::draw(ui, ed, side));
        crate::sidebar::apply(ed, acts);
        crate::sidebar::draw_handle(ui, ed, Rect::from_min_max(egui::pos2(side.right(), side.top()), egui::pos2(body.left(), side.bottom())));
    } else {
        ed.sidebar.focused = false;
    }
    draw_layout(ui, ed, body);
    let echo = Rect::from_min_max(egui::pos2(full.left() + GAP, full.bottom() - echo_h), egui::pos2(full.right() - GAP, full.bottom()));
    let palette = ed.var_str("minibuffer-style").as_deref() != Some("bottom");
    draw_echo(ui, ed, echo, palette);
    if ed.minibuffer.is_some() {
        if palette {
            draw_palette(ui, ed, full);
        } else {
            draw_minibuffer_popup(ui, ed, echo);
        }
    } else if let Some(t) = ed.pending_since {
        if !ed.pending_keys.is_empty() {
            if t.elapsed() > Duration::from_millis(350) {
                draw_which_key(ui, ed, echo);
            } else {
                ui.ctx().request_repaint_after(Duration::from_millis(360));
            }
        }
    }
    if !ed.busy.is_empty() && ed.var("busy-indicator").and_then(Value::as_bool).unwrap_or(true) {
        draw_busy(ui, ed, Rect::from_min_max(full.min, egui::pos2(full.right(), echo.top())));
    }
    crate::mouse::update_drag(ui, ed);
    crate::jump::draw(ui, ed);
    for o in &ed.overlays {
        let p = ui.painter();
        p.rect_filled(o.rect, 3.0, o.color);
        p.text(o.rect.center(), Align2::CENTER_CENTER, &o.label, FontId::monospace(ed.theme.mono_size - 1.0), Color32::BLACK);
    }
    crate::cursor_trail::draw(ui, ed, full);
}

/// Work in progress (`Editor::busy`): a small card per item, centered above the echo area, with a
/// spinner, its label and, after a few seconds, how long it has taken.
fn draw_busy(ui: &mut egui::Ui, ed: &mut Editor, above: Rect) {
    use crate::chrome;
    let t = &ed.theme;
    let k = t.ui_scale();
    let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("serpis-busy"));
    let painter = ui.ctx().layer_painter(layer);
    let font = FontId::proportional(t.font_size - 1.0);
    let time = ui.input(|i| i.time);
    let mut bottom = above.bottom() - 12.0 * k;
    let mut cards = Vec::new();
    for b in ed.busy.iter().rev() {
        let secs = b.since.elapsed().as_secs();
        let label = if secs >= 3 { format!("{} · {secs}s", b.label) } else { b.label.clone() };
        let tw = chrome::text_width(&painter, &label, font.clone());
        let (h, w) = ((34.0 * k).round(), tw + 52.0 * k);
        let card = Rect::from_min_size(egui::pos2(above.center().x - w / 2.0, bottom - h), egui::vec2(w, h));
        let shadow = egui::epaint::Shadow { offset: [0, 6], blur: 20, spread: 0, color: Color32::from_black_alpha(if t.dark { 110 } else { 36 }) };
        painter.add(shadow.as_shape(card, (h / 2.0) as u8));
        painter.rect_filled(card, h / 2.0, t.bg_elevated);
        painter.rect_stroke(card, h / 2.0, Stroke::new(1.0, t.border), StrokeKind::Inside);
        chrome::spinner(&painter, egui::pos2(card.left() + 20.0 * k, card.center().y), 6.0 * k, time, t.accent);
        chrome::text(&painter, egui::pos2(card.left() + 36.0 * k, card.center().y), &label, font.clone(), t.fg, tw + 1.0);
        cards.push(card);
        bottom = card.top() - 8.0 * k;
    }
    // Tests find the newest one.
    if let Some(c) = cards.first() {
        ed.debug_rects.insert("busy".into(), *c);
    }
    ui.ctx().request_repaint_after(Duration::from_millis(50));
}

fn draw_layout(ui: &mut egui::Ui, ed: &mut Editor, body: Rect) {
    if !ed.layout.contains(ed.focused) {
        ed.focused = ed.layout.leaves()[0];
    }
    ed.layout.note_focus(ed.focused);
    // Windows hidden behind tabs keep no rectangle (overlays and jumps skip them).
    for w in ed.layout.leaves() {
        ed.windows[w].rect = Rect::NOTHING;
    }
    if let Some(f) = ed.layout.fullscreen.filter(|f| ed.layout.contains(*f)) {
        draw_window(ui, ed, f, body);
        return;
    }
    let root = ed.layout.root.clone();
    let mut rects = Vec::new();
    draw_container(ui, ed, &root, body, &mut rects);
    if let Some(NodeRef::Container(id)) = ed.selected {
        if let Some((_, r)) = rects.iter().find(|(c, _)| *c == id) {
            ui.painter().rect_stroke(r.expand(GAP / 2.0 - 1.0), ed.theme.radius + 3, Stroke::new(2.0, ed.theme.accent), StrokeKind::Inside);
        }
    }
}

/// A short title for a tab or stack entry: the buffer name, or an i3-style summary.
fn node_title(ed: &Editor, n: &Node) -> String {
    match n {
        Node::Window(w) => ed.buffer_display_name(ed.windows[*w].buffer),
        Node::Container(c) => {
            let k = match c.kind {
                Kind::SplitH => "H",
                Kind::SplitV => "V",
                Kind::Tabbed => "T",
                Kind::Stacked => "S",
            };
            format!("{k}[{}]", c.children.iter().map(|ch| node_title(ed, ch)).collect::<Vec<_>>().join(" "))
        }
    }
}

fn draw_child(ui: &mut egui::Ui, ed: &mut Editor, n: &Node, rect: Rect, rects: &mut Vec<(u64, Rect)>) {
    match n {
        Node::Window(w) => draw_window(ui, ed, *w, rect),
        Node::Container(c) => draw_container(ui, ed, c, rect, rects),
    }
}

/// Something a tab bar asked for this frame (applied after drawing it).
enum TabAct {
    Focus(usize),
    Close(usize),
    Drag(usize),
    Menu(usize, crate::mouse::MenuAction),
    SelectGroup,
    DragGroup,
}

/// Tabs side by side (tabbed) or one title bar per child (stacked), then the focused child.
/// Tabs click to focus, drag to move, close with × or the middle button, right-click for
/// `window-menu`; the grip at the end drags (or, clicked, selects) the whole group; the wheel
/// over the bar switches tabs.
fn draw_tabs(ui: &mut egui::Ui, ed: &mut Editor, c: &Container, rect: Rect, rects: &mut Vec<(u64, Rect)>) {
    let n = c.children.len();
    let tabbed = c.kind == Kind::Tabbed;
    let k = ed.theme.ui_scale();
    let tab_h = (TAB_H * k * if tabbed { 1.3 } else { 1.15 }).round();
    let bar_h = tab_h * if tabbed { 1.0 } else { n as f32 } + if tabbed { 0.0 } else { 4.0 * k };
    let bar = Rect::from_min_size(rect.min, egui::vec2(rect.width(), bar_h));
    let grip_w = 20.0;
    let theme = ed.theme.clone();
    let focused_child = c.focus.min(n - 1);
    let holds_focus = |ch: &Node| {
        let mut ws = Vec::new();
        ch.leaves(&mut ws);
        ws.contains(&ed.focused)
    };
    let items = ed.var("window-menu").cloned().unwrap_or(Value::Null);
    let mut acts = Vec::new();
    let mut tab_rects = Vec::new();
    let font = FontId::proportional(theme.font_size - 1.5);
    let mut active_tab = None;
    for (i, ch) in c.children.iter().enumerate() {
        let r = if tabbed {
            // Browser-style tabs: content-sized up to a cap, left-aligned.
            let w = ((rect.width() - grip_w) / n as f32).min(220.0 * k);
            Rect::from_min_size(egui::pos2(rect.left() + w * i as f32, rect.top()), egui::vec2(w - 2.0, tab_h))
        } else {
            Rect::from_min_size(egui::pos2(rect.left(), rect.top() + tab_h * i as f32), egui::vec2(rect.width() - grip_w - 2.0, tab_h - 2.0))
        };
        tab_rects.push(r);
        let active = i == focused_child;
        let resp = ui.interact(r, ui.scope_id().with(("tab", c.id, i)), Sense::click_and_drag());
        let p = ui.painter();
        let radius = (8.0 * k).round() as u8;
        if tabbed && active {
            // The active tab is part of the window below: same surface, joined outline.
            let cr = CornerRadius { nw: radius, ne: radius, sw: 0, se: 0 };
            p.rect_filled(r, cr, theme.bg_alt);
            let outline = if holds_focus(ch) { crate::chrome::tint(theme.accent, 0.55) } else { theme.border };
            p.rect_stroke(r, cr, Stroke::new(1.0, outline), StrokeKind::Inside);
            active_tab = Some((r, outline));
        } else if active {
            p.rect_filled(r, radius, if holds_focus(ch) { crate::chrome::selected_bg(&theme) } else { crate::chrome::hover_bg(&theme) });
        } else if resp.hovered() {
            p.rect_filled(r.shrink2(egui::vec2(0.0, 3.0 * k)), radius, crate::chrome::hover_bg(&theme));
        }
        let show_x = active || resp.hovered();
        let leaf = ch.focus_leaf().and_then(|w| ed.windows.get(w)).map(|w| w.buffer);
        let kind = leaf.and_then(|b| ed.meta(b)).map(|m| m.major.clone()).unwrap_or_default();
        let ic = egui::pos2(r.left() + 14.0 * k, r.center().y);
        let icol = if active && holds_focus(ch) { theme.accent } else { theme.fg_faint };
        crate::chrome::kind_icon(p, ic, 10.0 * k, if matches!(ch, Node::Container(_)) { "" } else { &kind }, icol);
        let text_right = r.right() - if show_x { 26.0 * k } else { 8.0 * k };
        crate::chrome::text(p, egui::pos2(r.left() + 26.0 * k, r.center().y), &node_title(ed, ch), font.clone(), if active { theme.fg } else { theme.fg_dim }, text_right - r.left() - 26.0 * k);
        if show_x {
            let xr = Rect::from_center_size(egui::pos2(r.right() - 14.0 * k, r.center().y), Vec2::splat(20.0 * k));
            let xresp = crate::chrome::ghost_button(ui, xr, ui.scope_id().with(("tab-x", c.id, i)), &theme, "Close", crate::chrome::cross);
            if xresp.clicked() {
                acts.push(TabAct::Close(i));
                continue;
            }
        }
        if resp.drag_started() {
            acts.push(TabAct::Drag(i));
        } else if resp.middle_clicked() && ed.var_bool("mouse-middle-click-closes") {
            acts.push(TabAct::Close(i));
        } else if resp.clicked() {
            acts.push(TabAct::Focus(i));
        }
        let mut chosen = None;
        resp.context_menu(|ui| crate::mouse::menu_ui(ui, ed, &items, &mut chosen));
        if let Some(a) = chosen {
            acts.push(TabAct::Menu(i, a));
        }
    }
    // The group grip.
    let grip = Rect::from_min_size(egui::pos2(rect.right() - grip_w, rect.top()), egui::vec2(grip_w, tab_h - 2.0));
    let gresp = ui.interact(grip, ui.scope_id().with(("tab-grip", c.id)), Sense::click_and_drag()).on_hover_text("Drag to move this group; click to select it");
    let selected = ed.selected == Some(NodeRef::Container(c.id));
    crate::mouse::paint_grip(ui.painter(), grip, if gresp.hovered() || selected { theme.accent } else { theme.fg_faint });
    if gresp.drag_started() {
        acts.push(TabAct::DragGroup);
    } else if gresp.clicked() {
        acts.push(TabAct::SelectGroup);
    }
    if gresp.hovered() && ed.drag.is_none() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }
    // The wheel over the bar steps through tabs.
    if ui.rect_contains_pointer(bar) && ed.drag.is_none() {
        // One tab per wheel event, so a trackpad fling doesn't race through them.
        let step = ui.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::MouseWheel { delta, .. } => Some(if delta.y.abs() > delta.x.abs() { delta.y } else { delta.x }),
                _ => None,
            })
        }).unwrap_or(0.0);
        if step.abs() > 0.5 {
            let next = if step < 0.0 { (focused_child + 1).min(n - 1) } else { focused_child.saturating_sub(1) };
            if next != focused_child {
                acts.push(TabAct::Focus(next));
            }
        }
    }
    ed.drop_targets.push(crate::mouse::DropTarget::Tabs { cid: c.id, rect: bar, tabs: tab_rects, horizontal: tabbed });

    let body = Rect::from_min_max(egui::pos2(rect.left(), rect.top() + bar_h), rect.max);
    if let Some(ch) = c.children.get(focused_child) {
        draw_child(ui, ed, ch, body, rects);
    }
    // Open the window's top edge under the active tab so they read as one surface.
    if let Some((r, _)) = active_tab {
        let seam = Rect::from_min_max(egui::pos2(r.left() + 1.0, body.top() - 1.0), egui::pos2(r.right() - 1.0, body.top() + 1.5));
        ui.painter().rect_filled(seam, 0.0, theme.bg_alt);
    }

    for act in acts {
        match act {
            TabAct::Focus(i) | TabAct::Close(i) | TabAct::Drag(i) | TabAct::Menu(i, _) if i >= c.children.len() => {}
            TabAct::Focus(i) => {
                if let Some(w) = c.children[i].focus_leaf() {
                    ed.focus_window(w);
                }
            }
            TabAct::Close(i) => match c.children[i].as_ref() {
                NodeRef::Window(w) => {
                    ed.focus_window(w);
                    ed.close_window();
                }
                r => {
                    ed.delete_node(r);
                }
            },
            TabAct::Drag(i) => {
                let node = c.children[i].as_ref();
                ed.drag = Some(crate::mouse::Drag { node, label: ed.node_label(node) });
            }
            TabAct::Menu(i, a) => {
                let ch = &c.children[i];
                if let Some(w) = ch.focus_leaf() {
                    ed.focus_window(w);
                }
                if let NodeRef::Container(_) = ch.as_ref() {
                    ed.selected = Some(ch.as_ref());
                }
                crate::mouse::run_action(ed, a);
            }
            TabAct::SelectGroup => {
                if let Some(w) = c.children[focused_child].focus_leaf() {
                    ed.focus_window(w);
                }
                ed.selected = Some(NodeRef::Container(c.id));
            }
            TabAct::DragGroup => {
                let node = NodeRef::Container(c.id);
                ed.drag = Some(crate::mouse::Drag { node, label: ed.node_label(node) });
            }
        }
    }
}

fn draw_container(ui: &mut egui::Ui, ed: &mut Editor, c: &Container, rect: Rect, rects: &mut Vec<(u64, Rect)>) {
    rects.push((c.id, rect));
    if c.children.is_empty() {
        return;
    }
    if c.kind.single() {
        draw_tabs(ui, ed, c, rect, rects);
        return;
    }
    let horizontal = c.kind.horizontal();
    let n = c.children.len();
    let len = if horizontal { rect.width() } else { rect.height() } - GAP * (n - 1) as f32;
    let start = if horizontal { rect.left() } else { rect.top() };
    let mut pos = start;
    for (i, ch) in c.children.iter().enumerate() {
        let size = len * c.sizes.get(i).copied().unwrap_or(1.0 / n as f32);
        let r = if horizontal {
            Rect::from_min_max(egui::pos2(pos, rect.top()), egui::pos2(pos + size, rect.bottom()))
        } else {
            Rect::from_min_max(egui::pos2(rect.left(), pos), egui::pos2(rect.right(), pos + size))
        };
        draw_child(ui, ed, ch, r, rects);
        pos += size;
        if i + 1 < n {
            // Dividers resize the two children around them; double-click evens the container.
            let divider = if horizontal {
                Rect::from_min_max(egui::pos2(pos, rect.top()), egui::pos2(pos + GAP, rect.bottom()))
            } else {
                Rect::from_min_max(egui::pos2(rect.left(), pos), egui::pos2(rect.right(), pos + GAP))
            };
            let resp = ui.interact(divider, ui.scope_id().with(("divider", c.id, i)), Sense::click_and_drag());
            if resp.hovered() || resp.dragged() {
                ui.ctx().set_cursor_icon(if horizontal { egui::CursorIcon::ResizeHorizontal } else { egui::CursorIcon::ResizeVertical });
                ui.painter().rect_filled(divider.shrink2(if horizontal { egui::vec2(2.0, 0.0) } else { egui::vec2(0.0, 2.0) }), 2.0, ed.theme.border_focused.gamma_multiply(0.6));
            }
            if resp.dragged() {
                if let Some(p) = resp.interact_pointer_pos() {
                    // Fraction of the usable length up to the pointer, minus the gaps before it.
                    let along = if horizontal { p.x } else { p.y } - start - GAP * i as f32 - GAP / 2.0;
                    ed.layout.set_divider(c.id, i, along / len);
                }
            }
            if resp.double_clicked() {
                if let Some(path) = ed.layout.path(NodeRef::Container(c.id)) {
                    if let Some(cc) = ed.layout.container_mut(&path) {
                        let k = cc.sizes.len().max(1) as f32;
                        cc.sizes.iter_mut().for_each(|s| *s = 1.0 / k);
                    }
                }
            }
            pos += GAP;
        }
    }
}

fn draw_window(ui: &mut egui::Ui, ed: &mut Editor, w: WindowId, rect: Rect) {
    if !ed.windows.contains_key(w) {
        return;
    }
    ed.windows[w].rect = rect;
    ed.drop_targets.push(crate::mouse::DropTarget::Window(w, rect));
    let is_focus_win = ed.focused == w;
    // A prompt previewing in the window (minibuffer-preview "window"): what it previews, in
    // its place, until the prompt closes.
    let preview = if is_focus_win { ed.window_preview() } else { None }.filter(|p| match p {
        Preview::Buffer(b) => *b != ed.windows[w].buffer && ed.buffers.contains_key(*b),
        Preview::Text { .. } => true,
    });
    let id = match &preview {
        Some(Preview::Buffer(b)) => *b,
        _ => ed.windows[w].buffer,
    };
    let theme = ed.theme.clone();
    let k = theme.ui_scale();
    let r = theme.radius + 4;
    let p = ui.painter();
    // The focused window gets a soft accent outline; the others a hairline.
    p.rect_filled(rect, r, theme.bg_alt);
    let outline = if is_focus_win { crate::chrome::tint(theme.accent, 0.55) } else { theme.border };
    p.rect_stroke(rect, r, Stroke::new(1.0, outline), StrokeKind::Inside);

    // Header: what the buffer is (a chat's title, else its name), where it works (project and
    // branch), its status, then ghost buttons.
    let header = Rect::from_min_size(rect.min, egui::vec2(rect.width(), (HEADER_H * 1.2 * k).round()));
    p.line_segment([egui::pos2(header.left() + 1.0, header.bottom()), egui::pos2(header.right() - 1.0, header.bottom())], Stroke::new(1.0, theme.border));
    let meta = ed.meta(id).cloned().unwrap_or_default();
    let header_extra = ed.header_text(id);
    let (modeline, modified) = ed
        .buffers
        .get(id)
        .and_then(|s| s.buf.as_ref())
        .map(|b| (b.modeline(), b.is_modified()))
        .unwrap_or_default();
    // The same name the sidebar and the buffer pickers use.
    let primary = match &preview {
        Some(Preview::Text { title, .. }) => title.clone(),
        _ => ed.buffer_display_name(id),
    };
    let secondary = String::new();
    let place = match ed.local_directory(id) {
        Some(d) => {
            let repo = ed.repo_of(&d);
            let root = repo.as_ref().map(|r| r.main.clone()).or_else(|| ed.marked_root_of(&d)).unwrap_or(d);
            let name = root.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
            Some((name, repo.map(|r| r.head_label())))
        }
        // A folder on another machine: its name, nothing looked up here.
        None => ed.buffer_directory(id).map(|d| (d.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(), None)),
    };
    let p = ui.painter();
    let small = FontId::proportional(theme.font_size - 2.0);
    let cy = header.center().y;
    let mut x = header.left() + 14.0 * k;
    let icon_color = if modeline.busy { theme.yellow } else if is_focus_win { theme.accent } else { theme.fg_faint };
    crate::chrome::kind_icon(p, egui::pos2(x + 6.0 * k, cy), 12.0 * k, &meta.major, icon_color);
    // The header's row, checked in UI tests (Editor::check_row).
    let mut row: Vec<(&str, Rect)> = vec![("icon", Rect::from_center_size(egui::pos2(x + 6.0 * k, cy), Vec2::splat(12.0 * k)))];
    x += 22.0 * k;

    // Right side first: buttons, badges, status pills; the title gets what is left.
    let bsz = (26.0 * k).round();
    let mut bx = header.right() - 6.0 * k - bsz;
    let wid = ui.scope_id().with(("win", format!("{w:?}")));
    let button = |ui: &mut egui::Ui, bx: f32, name: &str, tip: &str, paint: fn(&egui::Painter, Rect, Color32)| {
        crate::chrome::ghost_button(ui, Rect::from_min_size(egui::pos2(bx, cy - bsz / 2.0), Vec2::splat(bsz)), wid.with(name), &theme, tip, paint)
    };
    // A narrow window keeps room for some of its title: the split buttons, then the badges, are
    // left out first (the close button stays).
    let badge_font = FontId::proportional(theme.font_size - 3.0);
    let measure = ui.painter().clone();
    let badge_w = |label: &str| crate::chrome::text_width(&measure, label, badge_font.clone()) + (badge_font.size + 8.0).round() * 0.8 + 6.0 * k;
    let mut spare = bx - 8.0 * k - x - 40.0 * k;
    let close = button(ui, bx, "close", "Close window (the buffer stays open)", crate::chrome::cross);
    row.push(("close", close.rect));
    let (mut below, mut right) = (None, None);
    if spare >= 2.0 * bsz {
        spare -= 2.0 * bsz;
        bx -= bsz;
        let b = button(ui, bx, "below", "Split below", crate::chrome::split_below);
        bx -= bsz;
        let r = button(ui, bx, "right", "Split right", crate::chrome::split_right);
        row.extend([("split-below", b.rect), ("split-right", r.rect)]);
        (below, right) = (Some(b), Some(r));
    }
    let buttons_left = bx - 2.0;
    bx -= 8.0 * k;
    let p = ui.painter();
    // Fullscreen (monocle): say so, with how many windows it hides; clicking restores.
    let mut fullscreen_badge = None;
    let indicator = ed.var_str("fullscreen-indicator").unwrap_or_default();
    let hidden = ed.layout.leaves().len().saturating_sub(1);
    let label = if hidden > 0 { format!("{indicator} +{hidden}") } else { indicator.clone() };
    if ed.layout.fullscreen == Some(w) && !indicator.is_empty() && badge_w(&label) <= spare {
        spare -= badge_w(&label);
        let badge = crate::chrome::pill(p, bx, cy, &label, badge_font.clone(), theme.yellow, crate::chrome::tint(theme.yellow, 0.16), true);
        row.push(("fullscreen", badge));
        bx = badge.left() - 6.0 * k;
        fullscreen_badge = Some(badge);
    }
    if preview.is_some() && badge_w("Preview") <= spare {
        spare -= badge_w("Preview");
        let badge = crate::chrome::pill(p, bx, cy, "Preview", badge_font.clone(), theme.accent, crate::chrome::tint(theme.accent, 0.16), true);
        row.push(("preview", badge));
        bx = badge.left() - 6.0 * k;
    }
    if let Some(st) = vim::state_of(ed, id).filter(|st| badge_w(st.label()) <= spare && preview.is_none()) {
        let color = match st {
            vim::State::Normal => theme.accent,
            vim::State::Insert => theme.green,
            _ => theme.purple,
        };
        let color = if is_focus_win { color } else { theme.fg_faint };
        let badge = crate::chrome::pill(p, bx, cy, st.label(), badge_font.clone(), color, crate::chrome::tint(color, 0.14), true);
        row.push(("vim-state", badge));
        bx = badge.left() - 6.0 * k;
    }
    let name_font = FontId::proportional(theme.font_size - 0.5);
    let min_title = 80.0 * k;
    let mut status_left = bx;
    let entries: Vec<(&String, Option<&String>)> = header_extra
        .iter()
        .map(|(s, cmd)| (s, cmd.as_ref()))
        .chain(modeline.status.iter().enumerate().map(|(i, s)| (s, modeline.status_commands.get(i).and_then(Option::as_ref))))
        .collect();
    // Entries with a command become buttons once the header's own click area exists (they
    // must be on top of it to get clicks).
    let mut buttons: Vec<(Rect, String, usize)> = Vec::new();
    for (i, (st, cmd)) in entries.iter().enumerate().rev() {
        if crate::chrome::text_width(ui.painter(), st, small.clone()) + 20.0 > bx - (x + min_title) {
            break;
        }
        let pr = crate::chrome::pill(ui.painter(), bx, cy, st, small.clone(), theme.fg_dim, theme.chip(), true);
        row.push(("status", pr));
        if let Some(cmd) = cmd {
            buttons.push((pr, (*cmd).clone(), i));
        }
        bx = pr.left() - 6.0 * k;
        status_left = pr.left();
    }
    let p = ui.painter();
    // Where it works: project · branch, quietly.
    if let Some((proj, branch)) = place.filter(|(n, _)| !n.is_empty()) {
        let label = match branch.filter(|b| !b.is_empty()) {
            Some(b) => format!("{proj}  ·  {b}"),
            None => proj,
        };
        let w = crate::chrome::text_width(p, &label, small.clone());
        if w + 20.0 < status_left - (x + min_title) {
            let right_edge = status_left - 10.0 * k;
            crate::chrome::text(p, egui::pos2(right_edge - w, cy), &label, small.clone(), theme.fg_faint, w + 1.0);
            row.push(("place", Rect::from_min_size(egui::pos2(right_edge - w, cy - 8.0 * k), egui::vec2(w, 16.0 * k))));
            status_left = right_edge - w;
        }
    }
    let label = format!("{primary}{}", if modified { "  ●" } else { "" });
    let title_room = status_left - 16.0 * k - x;
    let name_w = crate::chrome::text(p, egui::pos2(x, cy), &label, name_font.clone(), if is_focus_win { theme.fg } else { theme.fg_dim }, title_room);
    let name_rect = Rect::from_min_size(egui::pos2(x, cy - 9.0), egui::vec2(name_w, 18.0));
    row.push(("title", name_rect));
    ed.check_row("header", header, &row);
    if !secondary.is_empty() && title_room - name_w > 40.0 {
        crate::chrome::text(p, egui::pos2(x + name_w + 10.0 * k, cy), &secondary, small.clone(), theme.fg_faint, title_room - name_w - 10.0 * k);
    }

    // Header interactions: click the name for the buffer switcher, drag to move the window
    // (Alt: its container), double-click for fullscreen, middle-click to close, right-click
    // for `window-menu`.
    let head_resp = ui.interact(Rect::from_min_max(header.min, egui::pos2(buttons_left, header.bottom())), wid.with("head"), Sense::click_and_drag());
    // Status entries with a command (a chat's model): a click runs it in this window.
    for (pr, cmd, i) in buttons {
        let resp = ui.interact(pr, wid.with(("status", i)), Sense::click()).on_hover_text(cmd.as_str()).on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.hovered() {
            ui.painter().rect_filled(pr, pr.height() / 2.0, crate::chrome::hover_bg(&theme));
        }
        // Tests find each by its command, and the leftmost of the buffer's own entries (a
        // chat's model, or its cache) and the folder by name. Segments (a chat's pin) are left
        // of those, so they have only the first.
        ed.debug_rects.insert(format!("header-button:{cmd}"), pr);
        if i >= header_extra.len() {
            ed.debug_rects.insert(if cmd == "chat-select-folder" { "header-folder-button" } else { "header-status-button" }.into(), pr);
        }
        if resp.clicked() {
            ed.focus_window(w);
            ed.defer(move |ed| ed.call(&cmd));
        }
    }
    let on_name = head_resp.interact_pointer_pos().or(head_resp.hover_pos()).is_some_and(|p| p.x <= name_rect.right() + 8.0);
    if head_resp.drag_started() {
        let alt = ui.input(|i| i.modifiers.alt);
        let node = match ed.selected {
            Some(sel) if ed.layout.within(NodeRef::Window(w), sel) => sel,
            _ if alt => ed.layout.parent_of(NodeRef::Window(w)).map(NodeRef::Container).filter(|c| ed.layout.path(*c).is_some_and(|p| !p.is_empty())).unwrap_or(NodeRef::Window(w)),
            _ => NodeRef::Window(w),
        };
        ed.drag = Some(crate::mouse::Drag { node, label: ed.node_label(node) });
    }
    if head_resp.double_clicked() && ed.var_bool("mouse-double-click-fullscreen") {
        ed.focus_window(w);
        ed.call("window-fullscreen-toggle");
    } else if head_resp.clicked() {
        ed.focus_window(w);
        let on_badge = head_resp.interact_pointer_pos().zip(fullscreen_badge).is_some_and(|(p, b)| b.contains(p));
        if on_badge {
            ed.call("window-fullscreen-toggle");
        } else if on_name {
            ed.call("switch-to-buffer");
        }
    }
    if head_resp.middle_clicked() && ed.var_bool("mouse-middle-click-closes") {
        ed.focus_window(w);
        ed.close_window();
        return;
    }
    if head_resp.hovered() && ed.drag.is_none() {
        ui.ctx().set_cursor_icon(if on_name { egui::CursorIcon::PointingHand } else { egui::CursorIcon::Grab });
    }
    let items = ed.var("window-menu").cloned().unwrap_or(Value::Null);
    let mut chosen = None;
    head_resp.context_menu(|ui| crate::mouse::menu_ui(ui, ed, &items, &mut chosen));
    if let Some(a) = chosen {
        if !(ed.selected.is_some_and(|sel| ed.layout.within(NodeRef::Window(w), sel))) {
            ed.focus_window(w);
        }
        crate::mouse::run_action(ed, a);
        return;
    }
    if close.clicked() {
        ed.focus_window(w);
        ed.close_window();
        return;
    }
    if right.as_ref().is_some_and(|r| r.clicked()) {
        ed.focus_window(w);
        ed.split_window(false);
        return;
    }
    if below.as_ref().is_some_and(|r| r.clicked()) {
        ed.focus_window(w);
        ed.split_window(true);
        return;
    }

    // Body.
    let body = Rect::from_min_max(egui::pos2(rect.left() + 1.0, header.bottom() + 1.0), rect.max - Vec2::splat(1.0));
    if ui.input(|i| i.pointer.any_pressed()) && ui.rect_contains_pointer(body) && (ed.focused != w || ed.selected.is_some() || ed.sidebar.focused) {
        ed.focus_window(w);
    }
    let focused = ed.focused == w && ed.minibuffer.is_none() && !ed.sidebar.focused;
    let outline = if ed.focused == w { crate::chrome::tint(theme.accent, 0.55) } else { theme.border };
    if let Some(p) = &preview {
        ui.painter().rect_filled(body, 0.0, theme.bg_alt);
        ed.debug_rects.insert("minibuffer-preview".into(), body);
        ed.timed(|_| "draw preview".into(), |ed| draw_preview_body(ui, ed, body, p));
    } else {
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(body).id_salt(("body", format!("{w:?}"))));
        child.set_clip_rect(body);
        ed.timed(|ed| format!("draw {}", ed.buffer_display_name(id)), |ed| ed.with_buffer(id, |b, ed| b.ui(&mut child, body, focused, ed)));
    }
    // The body is clipped square, so content backgrounds (a terminal's, a chat's) fill the
    // window's bottom corners: round them off again with what is behind the windows, and draw
    // the outline over the content.
    let p = ui.painter();
    let rr = r as f32;
    if rr > 0.0 {
        // Unit quarter-circle (cos(i * pi/20), sin(i * pi/20)) for i = 0..=10.
        const ARC: [(f32, f32); 11] = [
            (1.0, 0.0),
            (0.98768834, 0.15643447),
            (0.95105652, 0.30901699),
            (0.89100652, 0.45399050),
            (0.80901699, 0.58778525),
            (0.70710678, 0.70710678),
            (0.58778525, 0.80901699),
            (0.45399050, 0.89100652),
            (0.30901699, 0.95105652),
            (0.15643447, 0.98768834),
            (0.0, 1.0),
        ];
        let mut mesh = egui::Mesh::default();
        mesh.vertices.reserve(24);
        mesh.indices.reserve(60);
        for (corner, dx) in [(rect.left_bottom(), 1.0f32), (rect.right_bottom(), -1.0)] {
            let c = egui::pos2(corner.x + dx * rr, corner.y - rr);
            let base = mesh.vertices.len() as u32;
            mesh.vertices.push(egui::epaint::Vertex { pos: corner, uv: egui::epaint::WHITE_UV, color: theme.bg });
            for &(ca, sa) in &ARC {
                mesh.vertices.push(egui::epaint::Vertex {
                    pos: egui::pos2(c.x - dx * rr * ca, c.y + rr * sa),
                    uv: egui::epaint::WHITE_UV,
                    color: theme.bg,
                });
            }
            for i in 0..10u32 {
                mesh.indices.extend_from_slice(&[base, base + 1 + i, base + 2 + i]);
            }
        }
        p.add(egui::Shape::mesh(mesh));
    }
    p.rect_stroke(rect, r, Stroke::new(1.0, outline), StrokeKind::Inside);
    draw_flashes(ui, ed, id, body);
}

/// The screen rectangles covering `start..end` (end exclusive) of a surface, as a selection is
/// painted: each wrapped row its own part, to the character; lines off screen have none.
pub fn region_rects(s: &dyn crate::text::TextSurface, start: crate::text::Pos, end: crate::text::Pos) -> Vec<Rect> {
    let vis = s.visible_lines();
    let mut out = Vec::new();
    for l in start.line.max(vis.start)..=end.line.min(vis.end.saturating_sub(1)) {
        let s_col = if l == start.line { start.col } else { 0 };
        let e_col = if l == end.line { end.col } else { s.line_len(l) };
        if l == end.line && e_col == 0 && l > start.line {
            continue; // exclusive end at a line start
        }
        out.extend(s.range_rects(l, s_col, e_col.max(s_col + 1)));
    }
    out
}

/// Paint fading highlights for `id` on top of its window.
fn draw_flashes(ui: &mut egui::Ui, ed: &mut Editor, id: crate::BufferId, clip: Rect) {
    ed.flashes.retain(|f| f.born.elapsed() < f.duration);
    let flashes: Vec<_> = ed.flashes.iter().filter(|f| f.buffer == id).cloned().collect();
    if flashes.is_empty() {
        return;
    }
    let painter = ui.painter_at(clip);
    let rects: Vec<(Rect, Color32)> = ed
        .with_buffer(id, |b, _| {
            let mut out = Vec::new();
            let Some(s) = b.surface() else { return out };
            s.undo_boundary();
            for f in &flashes {
                // Fade out over the second half of the duration.
                let t = f.born.elapsed().as_secs_f32() / f.duration.as_secs_f32();
                let alpha = if t < 0.5 { 1.0 } else { (1.0 - t) * 2.0 };
                let color = f.color.gamma_multiply(alpha.clamp(0.0, 1.0));
                out.extend(region_rects(s, f.start, f.end).into_iter().map(|r| (r, color)));
            }
            out
        })
        .unwrap_or_default();
    for (r, c) in rects {
        painter.rect_filled(r, 2.0, c);
    }
    ui.ctx().request_repaint();
}

fn draw_echo(ui: &mut egui::Ui, ed: &mut Editor, rect: Rect, palette: bool) {
    let theme = ed.theme.clone();
    let font = FontId::proportional(theme.font_size - 1.0);
    if let Some(mb) = ed.minibuffer.as_mut().filter(|_| !palette) {
        let p = ui.painter();
        p.rect_filled(rect, theme.radius, theme.bg_elevated);
        p.rect_stroke(rect, theme.radius, Stroke::new(1.0, theme.border_focused), StrokeKind::Inside);
        let pg = p.layout_no_wrap(mb.prompt.clone(), font.clone(), theme.accent);
        p.galley(egui::pos2(rect.left() + 12.0, rect.center().y - pg.size().y / 2.0), pg.clone(), theme.accent);
        let input_rect = Rect::from_min_max(egui::pos2(rect.left() + 12.0 + pg.size().x, rect.top()), rect.max);
        mb.input.view.padding = egui::vec2(4.0, (rect.height() - 18.0) / 2.0);
        mb.input.view.wrap = false;
        let src = PlainLines { lines: &mb.input.doc.lines, face: Face::Default };
        mb.input.view.show(ui, input_rect, &src, &theme, &ViewOptions { focused: true, cursor: CursorShape::Bar, show_cursor: true, selection: Default::default() });
        let count = format!("{}/{}", mb.filtered.len(), mb.candidates.len());
        if !mb.candidates.is_empty() || mb.dynamic.is_some() {
            ui.painter().text(rect.right_center() - egui::vec2(12.0, 0.0), Align2::RIGHT_CENTER, count, FontId::proportional(theme.font_size - 2.0), theme.fg_faint);
        }
        return;
    }
    // The sidebar toggle, always reachable at the bottom left.
    let k = theme.ui_scale();
    let bsz = (rect.height() - 4.0).min(26.0 * k);
    let toggle = Rect::from_min_size(egui::pos2(rect.left(), rect.center().y - bsz / 2.0), Vec2::splat(bsz));
    let shown = ed.var_bool("sidebar-visible");
    ed.debug_rects.insert("sidebar-toggle".into(), toggle);
    let keys = crate::commands::all_bindings(ed);
    let tip = crate::chrome::with_key(if shown { "Hide the sidebar" } else { "Show the sidebar" }, &keys, "sidebar-toggle");
    if crate::chrome::ghost_button(ui, toggle, ui.scope_id().with("sidebar-toggle"), &theme, &tip, |p, r, c| crate::chrome::sidebar_icon(p, r.expand(2.0), c, shown)).clicked() {
        crate::sidebar::set_visible(ed, !shown);
    }
    let rect = Rect::from_min_max(egui::pos2(toggle.right() + 2.0, rect.top()), rect.max);
    let p = ui.painter();
    let mut right = String::new();
    if !ed.pending_keys.is_empty() {
        right.push_str(&format!("{}-   ", crate::keys::format_seq(&ed.pending_keys)));
    }
    if let Some(p) = ed.prefix_arg {
        right.push_str(&format!("C-u {p}   "));
    }
    for seg in &ed.status_cache {
        right.push_str(seg);
        right.push_str("   ");
    }
    right.push_str(&ed.var_str("keybinding-scheme").unwrap_or_else(|| "regular".into()));
    let r = p.text(rect.right_center() - egui::vec2(8.0, 0.0), Align2::RIGHT_CENTER, right, FontId::proportional(theme.font_size - 2.0), theme.fg_faint);
    let chips_left = crate::mouse::workspace_chips(ui, ed, r.left() - 12.0, rect.center().y);
    // The message gets the room left of the status and workspace chips.
    if let Some((msg, level, _)) = &ed.echo {
        let color = match level {
            Level::Info => theme.fg_dim,
            Level::Warn => theme.yellow,
            Level::Error => theme.red,
        };
        let line = msg.lines().next().unwrap_or("");
        let clip = Rect::from_min_max(rect.min, egui::pos2(chips_left - 12.0, rect.bottom()));
        ui.painter().with_clip_rect(clip.intersect(ui.clip_rect())).text(egui::pos2(rect.left() + 8.0, rect.center().y), Align2::LEFT_CENTER, line, font.clone(), color);
    }
}

/// The minibuffer as a floating command palette: a card near the top with the prompt and
/// input, then ranked candidates (matched characters highlighted, details on the right).
fn draw_palette(ui: &mut egui::Ui, ed: &mut Editor, full: Rect) {
    use crate::chrome;
    let theme = ed.theme.clone();
    let t = &theme;
    let k = t.ui_scale();
    let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("serpis-palette"));
    let mut pui = ui.new_child(egui::UiBuilder::new().layer_id(layer).max_rect(full));
    let painter = pui.painter().clone();
    // The selected candidate's preview, and where it goes (minibuffer-preview).
    let wide = full.width() >= ed.var("minibuffer-preview-min-width").and_then(Value::as_f64).unwrap_or(1000.0) as f32 * k;
    if let Some(mb) = ed.minibuffer.as_mut() {
        mb.preview.wide = wide;
    }
    let shown = ed.preview_shown(wide);
    let layout = shown.as_ref().map(|(_, l)| *l);
    let ratio = ed.var("minibuffer-preview-width").and_then(Value::as_f64).unwrap_or(0.58).clamp(0.3, 0.8) as f32;
    // Dim what is behind, like a modal; barely when the window behind is the preview.
    let dim = if layout == Some(PreviewLayout::Window) { if t.dark { 24 } else { 10 } } else if t.dark { 70 } else { 30 };
    painter.rect_filled(full, 0.0, Color32::from_black_alpha(dim));
    let Some(mb) = ed.minibuffer.as_mut() else { return };
    let row_h = (34.0 * k).round();
    let input_h = (46.0 * k).round();
    let mut top = full.top() + (full.height() * 0.12).max(40.0);
    // Beside the list: a wider card of a steady height (it doesn't jump as the list narrows).
    // Under it: a few rows, then the preview.
    let (w, list_w, mut max_rows, side_h) = match layout {
        Some(PreviewLayout::Right) => {
            let w = (1120.0 * k).min(full.width() - 40.0);
            let side_h = (full.bottom() - 40.0 - top - input_h).min(600.0 * k).max(4.0 * row_h);
            (w, (w * (1.0 - ratio)).round(), 10usize, side_h)
        }
        Some(PreviewLayout::Down) => {
            let w = (760.0 * k).min(full.width() - 40.0);
            (w, w, 5usize, 0.0)
        }
        _ => {
            let w = (680.0 * k).min(full.width() - 40.0);
            (w, w, 10usize, 0.0)
        }
    };
    let section_h = (28.0 * k).round();
    let hint_h = if !mb.searchable || mb.alternate_accept.is_some() { (30.0 * k).round() } else { 0.0 };
    let (n, start, headings, list_h) = loop {
        let n = mb.filtered.len().min(max_rows);
        let start = mb.selected.saturating_sub(max_rows - 1);
        // Section headings, above the first shown row of each.
        let mut headings = vec![None; n];
        let mut last = None;
        for (slot, (ci, _)) in headings.iter_mut().zip(mb.filtered.iter().skip(start)) {
            let section = mb.candidates[*ci].section.clone();
            if section.is_some() && section != last {
                *slot = section.clone();
            }
            last = section;
        }
        let headings_h = headings.iter().flatten().count() as f32 * section_h;
        let list_h = if n > 0 { n as f32 * row_h + headings_h + 12.0 * k } else { 0.0 } + hint_h;
        // The list fits beside the preview.
        if side_h > 0.0 && list_h > side_h && max_rows > 1 {
            max_rows -= 1;
            continue;
        }
        break (n, start, headings, list_h);
    };
    let card_h = match layout {
        Some(PreviewLayout::Right) => input_h + side_h,
        Some(PreviewLayout::Down) => {
            // The preview takes what is left, within reason; the card moves up if it must.
            let pane_h = (full.bottom() - 32.0 - top - input_h - list_h).clamp(160.0 * k, 460.0 * k);
            top = top.min(full.bottom() - 24.0 - input_h - list_h - pane_h).max(full.top() + 8.0);
            input_h + list_h + pane_h
        }
        _ => input_h + list_h,
    };
    let card = Rect::from_min_size(egui::pos2(full.center().x - w / 2.0, top), egui::vec2(w, card_h));
    let radius = (12.0 * k).round() as u8;
    let shadow = egui::epaint::Shadow { offset: [0, 12], blur: 40, spread: 0, color: Color32::from_black_alpha(if t.dark { 140 } else { 50 }) };
    painter.add(shadow.as_shape(card, radius));
    painter.rect_filled(card, radius, t.bg_elevated);
    painter.rect_stroke(card, radius, Stroke::new(1.0, t.border), StrokeKind::Inside);

    // Input row: icon, prompt, text, count.
    let input = Rect::from_min_size(card.min, egui::vec2(w, input_h));
    let cy = input.center().y;
    if mb.searchable {
        chrome::magnifier(&painter, egui::pos2(input.left() + 20.0 * k, cy - 1.0), 5.5 * k, t.fg_faint);
    }
    let prompt = mb.prompt.trim_end().trim_end_matches(':').trim_end().to_string();
    let small = FontId::proportional(t.font_size - 2.0);
    let mut x = input.left() + if mb.searchable { 38.0 } else { 18.0 } * k;
    if !mb.searchable {
        x += chrome::text(&painter, egui::pos2(x, cy), &prompt, FontId::proportional(t.font_size), t.fg, w / 2.0);
    } else if !prompt.is_empty() {
        let pr = chrome::pill(&painter, x, cy, &prompt, small.clone(), t.accent, chrome::tint(t.accent, 0.14), false);
        x = pr.right() + 8.0 * k;
    }
    let ticked = mb.candidates.iter().filter(|c| c.checked == Some(true)).count();
    let count = if mb.candidates.iter().any(|c| c.checked.is_some()) && !mb.searchable {
        format!("{ticked} of {} done", mb.candidates.len())
    } else if !mb.candidates.is_empty() || mb.dynamic.is_some() { format!("{} of {}", mb.filtered.len(), mb.candidates.len()) } else { String::new() };
    let count_w = chrome::text_width(&painter, &count, small.clone());
    let input_rect = Rect::from_min_max(egui::pos2(x, input.top()), egui::pos2(input.right() - count_w - 24.0 * k, input.bottom()));
    mb.input.view.padding = egui::vec2(2.0, (input_h - t.font_size * 1.4) / 2.0);
    mb.input.view.wrap = false;
    if mb.searchable {
        let src = PlainLines { lines: &mb.input.doc.lines, face: Face::Default };
        mb.input.view.show(&mut pui, input_rect, &src, t, &ViewOptions { focused: true, cursor: CursorShape::Bar, show_cursor: true, selection: Default::default() });
    }
    if !count.is_empty() {
        chrome::text(&painter, egui::pos2(input.right() - 16.0 * k - count_w, cy), &count, small.clone(), t.fg_faint, count_w + 1.0);
    }

    // More candidates on their way: a moving bar under the input.
    if mb.loading {
        let bar = Rect::from_min_max(egui::pos2(card.left() + radius as f32, input.bottom() - 2.0 * k), egui::pos2(card.right() - radius as f32, input.bottom()));
        chrome::loading_bar(&painter, bar, pui.input(|i| i.time), &[t.accent, t.purple, t.cyan, t.green]);
        pui.ctx().request_repaint();
    }

    // Candidates.
    let mut clicked = None;
    if n > 0 || shown.is_some() {
        painter.hline(card.left()..=card.right(), input.bottom(), Stroke::new(1.0, t.border));
    }
    if n > 0 {
        let font = FontId::proportional(t.font_size - 0.5);
        let mut y = input.bottom() + 6.0 * k;
        for (i, (ci, positions)) in mb.filtered.iter().enumerate().skip(start).take(max_rows) {
            let c = &mb.candidates[*ci];
            if let Some(section) = &headings[i - start] {
                chrome::text(&painter, egui::pos2(card.left() + 18.0 * k, y + section_h * 0.58), section, small.clone(), t.fg_faint, list_w - 36.0 * k);
                y += section_h;
            }
            let row_y = y;
            y += row_h;
            let y = row_y;
            let r = Rect::from_min_size(egui::pos2(card.left() + 6.0 * k, y), egui::vec2(list_w - 12.0 * k, row_h));
            let resp = pui.interact(r, egui::Id::unique(("palette-row", i)), Sense::click());
            if i == mb.selected {
                painter.rect_filled(r, 8.0 * k, chrome::selected_bg(t));
                ed.debug_rects.insert("palette-selected-row".into(), r);
            } else if resp.hovered() {
                painter.rect_filled(r, 8.0 * k, chrome::hover_bg(t));
            }
            if resp.clicked() {
                clicked = Some(i);
            }
            let mut label_x = r.left() + 12.0 * k;
            if let Some(checked) = c.checked {
                chrome::checkbox(&painter, egui::pos2(label_x + 8.0 * k, r.center().y), 16.0 * k, checked, t);
                label_x += 26.0 * k;
            }
            let mut job = egui::text::LayoutJob::default();
            for (ix, ch) in c.label.chars().enumerate() {
                let mut f = t.format(if positions.contains(&ix) { Face::Bold } else { Face::Default });
                f.font_id = font.clone();
                f.color = if positions.contains(&ix) { t.accent } else if c.checked == Some(true) { t.fg_dim } else { t.fg };
                job.append(&ch.to_string(), 0.0, f);
            }
            if c.checked.is_some() {
                let detail_w = if c.detail.is_empty() { 0.0 } else { chrome::text_width(&painter, &c.detail, small.clone()) + 24.0 * k };
                job.wrap = egui::text::TextWrapping::truncate_at_width((r.right() - 10.0 * k - detail_w - label_x).max(40.0));
            }
            let g = painter.layout_job(job);
            let label_w = g.size().x + label_x - (r.left() + 12.0 * k);
            painter.galley(egui::pos2(label_x, r.center().y - g.size().y / 2.0), g, t.fg);
            if !c.detail.is_empty() {
                // "s-| Split the window" → a keycap on the right, the description before it.
                let (keys, doc) = match c.detail.split_once("   ") {
                    Some((k, d)) if !k.is_empty() && !k.contains(' ') || k.split(' ').all(|t| t.len() <= 8 && t.contains('-')) => (Some(k.to_string()), d.to_string()),
                    _ => (None, c.detail.clone()),
                };
                let mut right = r.right() - 10.0 * k;
                if let Some(keys) = &keys {
                    let kc = chrome::keycap(&painter, right, r.center().y, &keys, t);
                    right = kc.left() - 10.0 * k;
                }
                let max_w = right - (r.left() + 12.0 * k + label_w) - 24.0 * k;
                let n = c.label.chars().count();
                if max_w > 40.0 && keys.is_none() && positions.iter().any(|p| *p >= n) {
                    // Typed words found in the detail (a buffer's project) light up there.
                    let g = painter.layout_job(detail_job(&doc, positions, n, small.clone(), t.fg_faint, t.accent, max_w));
                    painter.galley(egui::pos2(right - g.size().x, r.center().y - g.size().y / 2.0), g, t.fg_faint);
                } else if max_w > 40.0 {
                    let dw = chrome::text_width(&painter, &doc, small.clone()).min(max_w);
                    chrome::text(&painter, egui::pos2(right - dw, r.center().y), &doc, small.clone(), t.fg_faint, max_w);
                }
            }
        }
    }
    // The list's bottom edge (the preview is beside it, or under it).
    let list_bottom = if layout == Some(PreviewLayout::Right) { card.bottom() } else { input.bottom() + list_h };
    if hint_h > 0.0 {
        // What the keys do, along the bottom: there's no search field to say it's a prompt.
        let cy = list_bottom - hint_h / 2.0;
        painter.hline(card.left()..=card.left() + list_w, list_bottom - hint_h, Stroke::new(1.0, t.border));
        let hint = mb.alternate_accept.as_ref().map(|(hint, _)| hint.as_str()).unwrap_or("SPC or RET ticks  ·  j k move  ·  ESC closes");
        chrome::text(&painter, egui::pos2(card.left() + 18.0 * k, cy), hint, small.clone(), t.fg_faint, list_w - 36.0 * k);
    }
    let selected = mb.current().cloned();
    // The preview, beside or under the list.
    let pane = match (&shown, layout) {
        (Some(_), Some(PreviewLayout::Right)) => {
            let pane = Rect::from_min_max(egui::pos2(card.left() + list_w, input.bottom()), card.max);
            painter.vline(pane.left(), pane.y_range(), Stroke::new(1.0, t.border));
            Some((pane, CornerRadius { se: radius, ..Default::default() }))
        }
        (Some(_), Some(PreviewLayout::Down)) => {
            let pane = Rect::from_min_max(egui::pos2(card.left(), list_bottom), card.max);
            painter.hline(card.left()..=card.right(), pane.top(), Stroke::new(1.0, t.border));
            Some((pane, CornerRadius { sw: radius, se: radius, ..Default::default() }))
        }
        _ => None,
    };
    if let (Some((pane, corners)), Some((preview, _))) = (pane, &shown) {
        let pane = pane.shrink2(egui::vec2(0.0, 0.5));
        let (label, detail) = selected.map(|c| (c.label, c.detail)).unwrap_or_default();
        draw_preview_pane(&mut pui, ed, pane, corners, preview, &label, &detail);
    }
    // A click outside the palette dismisses it.
    let outside = pui.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !card.contains(p)));
    if let Some(i) = clicked {
        if let Some(mb) = &mut ed.minibuffer {
            mb.selected = i;
        }
        crate::minibuffer::accept(ed);
    } else if outside {
        crate::minibuffer::cancel(ed);
    }
}

/// A picker's preview pane: what is previewed (its icon, name and where it is), then the
/// buffer or text itself. `corners`: the card's rounded corners the pane takes.
fn draw_preview_pane(ui: &mut egui::Ui, ed: &mut Editor, rect: Rect, corners: CornerRadius, preview: &Preview, label: &str, detail: &str) {
    let t = ed.theme.clone();
    let k = t.ui_scale();
    let painter = ui.painter().clone();
    painter.rect_filled(rect, corners, t.bg_alt);
    let head = Rect::from_min_size(rect.min, egui::vec2(rect.width(), (36.0 * k).round()));
    painter.hline(rect.x_range(), head.bottom(), Stroke::new(1.0, t.border));
    let cy = head.center().y;
    let kind = match preview {
        Preview::Buffer(id) => ed.meta(*id).map(|m| m.major.clone()).unwrap_or_default(),
        Preview::Text { .. } => "text".into(),
    };
    let title = match preview {
        Preview::Text { title, .. } if !title.is_empty() => title.as_str(),
        _ => label,
    };
    let mut x = head.left() + 14.0 * k;
    crate::chrome::kind_icon(&painter, egui::pos2(x + 6.0 * k, cy), 12.0 * k, &kind, t.accent);
    x += 22.0 * k;
    // The keys for it, on the right while there is room.
    let keys = crate::commands::all_bindings(ed);
    let hint = [("minibuffer-toggle-preview", "hide"), ("minibuffer-cycle-preview-layout", "move")]
        .iter()
        .filter_map(|(cmd, what)| keys.get(*cmd).map(|k| format!("{} {what}", crate::chrome::pretty_keys(k))))
        .collect::<Vec<_>>()
        .join("  ·  ");
    let small = FontId::proportional(t.font_size - 2.5);
    let hint_w = crate::chrome::text_width(&painter, &hint, small.clone());
    let mut right = head.right() - 14.0 * k;
    if !hint.is_empty() && hint_w < head.width() * 0.4 {
        crate::chrome::text(&painter, egui::pos2(right - hint_w, cy), &hint, small.clone(), t.fg_faint, hint_w + 1.0);
        right -= hint_w + 16.0 * k;
    }
    let name_w = crate::chrome::text(&painter, egui::pos2(x, cy), title, FontId::proportional(t.font_size - 1.0), t.fg, (right - x).max(0.0));
    let detail_x = x + name_w + 12.0 * k;
    if !detail.is_empty() && right - detail_x > 40.0 * k {
        crate::chrome::text(&painter, egui::pos2(detail_x, cy), detail, small, t.fg_faint, right - detail_x);
    }
    let body = Rect::from_min_max(egui::pos2(rect.left(), head.bottom() + 1.0), rect.max);
    ed.debug_rects.insert("minibuffer-preview".into(), body);
    // The body is clipped square: keep the card's rounded corners clear of it.
    let r = corners.sw.max(corners.se) as f32;
    let body = if r > 0.0 { Rect::from_min_max(body.min, egui::pos2(body.right(), body.bottom() - r * 0.4)) } else { body };
    ed.timed(|_| "draw preview".into(), |ed| draw_preview_body(ui, ed, body, preview));
}

/// What a preview shows, in `rect`: a buffer painted read-only (`Buffer::preview`), or text.
fn draw_preview_body(ui: &mut egui::Ui, ed: &mut Editor, rect: Rect, preview: &Preview) {
    let (pages, fresh) = ed.take_preview_motion();
    let args = crate::buffer::PreviewArgs { scroll: pages * rect.height(), fresh };
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).id_salt("minibuffer-preview"));
    child.set_clip_rect(rect.intersect(ui.clip_rect()));
    match preview {
        Preview::Buffer(id) => {
            ed.with_buffer(*id, |b, ed| b.preview(&mut child, rect, args, ed));
        }
        Preview::Text { lines, .. } => {
            let Some(mb) = ed.minibuffer.as_mut() else { return };
            let mut view = std::mem::take(&mut mb.preview.view);
            view.scroll_y += args.scroll;
            let src = PlainLines { lines, face: Face::Code };
            view.show(&mut child, rect, &src, &ed.theme, &ViewOptions { focused: false, cursor: CursorShape::Bar, show_cursor: false, selection: Default::default() });
            if let Some(mb) = ed.minibuffer.as_mut() {
                mb.preview.view = view;
            }
        }
    }
}

/// A candidate's detail with the characters a typed word matched in accent (`positions` past
/// `label_len` index into it), cut to `max_w` with an ellipsis.
fn detail_job(detail: &str, positions: &[usize], label_len: usize, font: FontId, color: Color32, accent: Color32, max_w: f32) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    for (i, ch) in detail.chars().enumerate() {
        let hit = positions.contains(&(label_len + i));
        job.append(&ch.to_string(), 0.0, egui::TextFormat { font_id: font.clone(), color: if hit { accent } else { color }, ..Default::default() });
    }
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_w);
    job
}

fn draw_minibuffer_popup(ui: &mut egui::Ui, ed: &mut Editor, echo: Rect) {
    let theme = ed.theme.clone();
    // A preview beside the list or above it ("down": toward the window, the list stays by the
    // echo area); in the window by default (draw_window).
    let screen = ui.max_rect();
    let wide = screen.width() >= ed.var("minibuffer-preview-min-width").and_then(Value::as_f64).unwrap_or(1000.0) as f32 * theme.ui_scale();
    if let Some(mb) = ed.minibuffer.as_mut() {
        mb.preview.wide = wide;
    }
    let shown = ed.preview_shown(wide).filter(|(_, l)| matches!(l, PreviewLayout::Right | PreviewLayout::Down));
    let ratio = ed.var("minibuffer-preview-width").and_then(Value::as_f64).unwrap_or(0.58).clamp(0.3, 0.8) as f32;
    let Some(mb) = &ed.minibuffer else { return };
    // More candidates on their way: a moving bar along the top of the echo area.
    if mb.loading {
        let bar = Rect::from_min_max(egui::pos2(echo.left(), echo.top()), egui::pos2(echo.right(), echo.top() + 2.0));
        crate::chrome::loading_bar(ui.painter(), bar, ui.input(|i| i.time), &[theme.accent, theme.purple, theme.cyan, theme.green]);
        ui.ctx().request_repaint();
    }
    if mb.filtered.is_empty() && shown.is_none() {
        return;
    }
    let row = theme.font_size + 10.0;
    let max_rows = 14usize;
    let n = mb.filtered.len().min(max_rows);
    let start = mb.selected.saturating_sub(max_rows - 1);
    let hint_h = if mb.alternate_accept.is_some() { row } else { 0.0 };
    let list_h = n as f32 * row + 12.0 + hint_h;
    let room = echo.top() - 6.0 - screen.top() - 12.0;
    let (h, list_w, pane) = match &shown {
        Some((_, PreviewLayout::Right)) => {
            let h = list_h.max((screen.height() * 0.36).min(room));
            let list_w = (echo.width() * (1.0 - ratio)).round();
            let top = echo.top() - 6.0 - h;
            (h, list_w, Some((Rect::from_min_max(egui::pos2(echo.left() + list_w, top), egui::pos2(echo.right(), echo.top() - 6.0)), CornerRadius { ne: theme.radius + 2, se: theme.radius + 2, ..Default::default() })))
        }
        Some((_, _)) => {
            let pane_h = (screen.height() * 0.4).min(room - list_h).max(120.0);
            let h = list_h + pane_h;
            let top = echo.top() - 6.0 - h;
            (h, echo.width(), Some((Rect::from_min_size(egui::pos2(echo.left(), top), egui::vec2(echo.width(), pane_h)), CornerRadius { nw: theme.radius + 2, ne: theme.radius + 2, ..Default::default() })))
        }
        None => (list_h, echo.width(), None),
    };
    let rect = Rect::from_min_max(egui::pos2(echo.left(), echo.top() - h - 6.0), egui::pos2(echo.right(), echo.top() - 6.0));
    // The list, at the bottom of the popup.
    let list = Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - list_h.min(h)), egui::pos2(rect.left() + list_w, rect.bottom()));
    let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("minibuffer-popup"));
    let painter = ui.ctx().layer_painter(layer);
    painter.rect_filled(rect.expand(1.0), theme.radius + 2, theme.border);
    painter.rect_filled(rect, theme.radius + 2, theme.bg_elevated);
    let font = FontId::proportional(theme.font_size);
    let small = FontId::proportional(theme.font_size - 2.0);
    let mut clicked = None;
    for (k, (ci, positions)) in mb.filtered.iter().enumerate().skip(start).take(max_rows) {
        let c = &mb.candidates[*ci];
        let y = list.top() + 6.0 + (k - start) as f32 * row;
        let rrect = Rect::from_min_size(egui::pos2(list.left() + 6.0, y), egui::vec2(list.width() - 12.0, row));
        let resp = ui.interact(rrect, egui::Id::unique(("mb-row", k)), Sense::click());
        if k == mb.selected {
            painter.rect_filled(rrect, theme.radius, theme.selection);
        } else if resp.hovered() {
            painter.rect_filled(rrect, theme.radius, theme.border);
        }
        if resp.clicked() {
            clicked = Some(k);
        }
        let mut label_x = rrect.left() + 10.0;
        if let Some(checked) = c.checked {
            crate::chrome::checkbox(&painter, egui::pos2(label_x + 7.0, rrect.center().y), 14.0, checked, &theme);
            label_x += 22.0;
        }
        // Highlight matched characters.
        let mut job = egui::text::LayoutJob::default();
        for (i, ch) in c.label.chars().enumerate() {
            let hit = positions.contains(&i);
            job.append(&ch.to_string(), 0.0, egui::TextFormat {
                font_id: font.clone(),
                color: if hit { theme.accent } else { theme.fg },
                ..Default::default()
            });
        }
        let g = painter.layout_job(job);
        let label_w = g.size().x + label_x - (rrect.left() + 10.0);
        painter.galley(egui::pos2(label_x, rrect.center().y - g.size().y / 2.0), g, theme.fg);
        if !c.detail.is_empty() {
            let max_w = rrect.width() - label_w - 40.0;
            let n = c.label.chars().count();
            if max_w > 40.0 && positions.iter().any(|p| *p >= n) {
                let g = painter.layout_job(detail_job(&c.detail, positions, n, small.clone(), theme.fg_faint, theme.accent, max_w));
                painter.galley(egui::pos2(rrect.right() - 10.0 - g.size().x, rrect.center().y - g.size().y / 2.0), g, theme.fg_faint);
            } else if max_w > 40.0 {
                let mut d = c.detail.clone();
                let dg = painter.layout_no_wrap(d.clone(), small.clone(), theme.fg_faint);
                if dg.size().x > max_w {
                    let keep = ((max_w / dg.size().x) * d.chars().count() as f32) as usize;
                    d = d.chars().take(keep.saturating_sub(1)).collect::<String>() + "…";
                }
                painter.text(rrect.right_center() - egui::vec2(10.0, 0.0), Align2::RIGHT_CENTER, d, small.clone(), theme.fg_faint);
            }
        }
    }
    if let Some((hint, _)) = &mb.alternate_accept {
        painter.text(egui::pos2(rect.left() + 16.0, rect.bottom() - hint_h / 2.0), Align2::LEFT_CENTER, hint, small, theme.fg_faint);
    }
    let selected = mb.current().cloned();
    if let (Some((pane, corners)), Some((preview, _))) = (pane, &shown) {
        let mut pui = ui.new_child(egui::UiBuilder::new().layer_id(layer).max_rect(pane));
        let (label, detail) = selected.map(|c| (c.label, c.detail)).unwrap_or_default();
        draw_preview_pane(&mut pui, ed, pane, corners, preview, &label, &detail);
    }
    if let Some(k) = clicked {
        if let Some(mb) = &mut ed.minibuffer {
            mb.selected = k;
        }
        crate::minibuffer::accept(ed);
    }
}

fn draw_which_key(ui: &mut egui::Ui, ed: &mut Editor, echo: Rect) {
    let theme = ed.theme.clone();
    let items = ed.pending_bindings();
    if items.is_empty() {
        return;
    }
    let font = FontId::monospace(theme.mono_size - 0.5);
    let col_w = 260.0;
    let cols = ((echo.width() - 24.0) / col_w).floor().max(1.0) as usize;
    let rows = items.len().div_ceil(cols);
    let row_h = theme.mono_size + 8.0;
    let h = rows as f32 * row_h + 34.0;
    let rect = Rect::from_min_max(egui::pos2(echo.left(), echo.top() - h - 6.0), egui::pos2(echo.right(), echo.top() - 6.0));
    let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("which-key")));
    painter.rect_filled(rect.expand(1.0), theme.radius + 2, theme.border);
    painter.rect_filled(rect, theme.radius + 2, theme.bg_elevated);
    painter.text(rect.left_top() + egui::vec2(12.0, 8.0), Align2::LEFT_TOP, format!("{}-", crate::keys::format_seq(&ed.pending_keys)), font.clone(), theme.accent);
    for (i, (k, c)) in items.iter().enumerate() {
        let col = i / rows;
        let row = i % rows;
        let pos = Pos2::new(rect.left() + 12.0 + col as f32 * col_w, rect.top() + 28.0 + row as f32 * row_h);
        painter.text(pos, Align2::LEFT_TOP, k, font.clone(), theme.yellow);
        let color = if c == "+prefix" { theme.purple } else { theme.fg_dim };
        let mut label = c.clone();
        if label.chars().count() > 20 {
            label = label.chars().take(19).collect::<String>() + "…";
        }
        painter.text(pos + egui::vec2(70.0, 0.0), Align2::LEFT_TOP, label, font.clone(), color);
    }
}
