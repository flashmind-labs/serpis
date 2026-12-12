//! The eframe application: routes all keyboard input through the editor before egui sees it.

use egui::Event;

use crate::editor::Editor;
use crate::keys::{KeyChord, Mods, chord_from_egui_with_super};
use crate::packages::vim;

pub struct App {
    pub ed: Editor,
    frame_start: Option<std::time::Instant>,
    last_title: String,
    // Track Super/Win keys on non-macOS: egui::Modifiers only exposes `mac_cmd` on macOS,
    // while egui 0.38 surfaces physical `SuperLeft`/`SuperRight` key events on every platform.
    super_left: bool,
    super_right: bool,
    _rt: Option<tokio::runtime::Runtime>,
}

impl App {
    pub fn new(ed: Editor, rt: tokio::runtime::Runtime) -> Self {
        App { ed, frame_start: None, last_title: String::new(), super_left: false, super_right: false, _rt: Some(rt) }
    }
}

fn command_chord(c: char) -> KeyChord {
    // Clipboard events stand for Cmd-<c> on macOS and Ctrl-<c> elsewhere.
    let mods = if cfg!(target_os = "macos") {
        Mods { sup: true, ..Mods::NONE }
    } else {
        Mods { ctrl: true, ..Mods::NONE }
    };
    KeyChord::ch(c).with(mods)
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        self.frame_start = Some(std::time::Instant::now());
        self.ed.frame_parts.clear();
        // Context menus are egui popups: let them see ESC so it closes them.
        let popup_open = egui::Popup::is_any_open(ctx);
        if !raw.focused {
            self.super_left = false;
            self.super_right = false;
        }
        let ed = &mut self.ed;
        let super_left = &mut self.super_left;
        let super_right = &mut self.super_right;
        let mut keep = Vec::with_capacity(raw.events.len());
        let mut events = std::mem::take(&mut raw.events);
        events.append(&mut ed.injected_events);
        // The text a key produces arrives in the same batch; never carry the skip over.
        ed.skip_text = false;
        for ev in events {
            if matches!(ev, Event::Key { pressed: true, .. } | Event::Text(_) | Event::Paste(_) | Event::Copy | Event::Cut) {
                tracing::debug!(target: "serpis::input", "{ev:?}");
            }
            match ev {
                Event::WindowFocused(false) => {
                    *super_left = false;
                    *super_right = false;
                    ed.skip_text = false;
                    keep.push(ev);
                }
                Event::Key { key: egui::Key::SuperLeft, pressed, .. } => {
                    *super_left = pressed;
                    ed.skip_text = false;
                }
                Event::Key { key: egui::Key::SuperRight, pressed, .. } => {
                    *super_right = pressed;
                    ed.skip_text = false;
                }
                // ESC drops a window drag without moving anything.
                Event::Key { key: egui::Key::Escape, pressed: true, .. } if ed.drag.is_some() => {
                    ed.drag = None;
                    ed.skip_text = false;
                }
                ev @ Event::Key { key: egui::Key::Escape, .. } if popup_open => {
                    ed.skip_text = false;
                    keep.push(ev);
                }
                Event::Key { key, pressed: true, repeat, modifiers, .. } => {
                    let super_down = *super_left || *super_right;
                    let Some(chord) = chord_from_egui_with_super(key, modifiers, super_down) else {
                        ed.skip_text = false;
                        continue;
                    };
                    // Option+letter types characters on macOS unless the chord is bound
                    // (or the buffer is a terminal, where Meta is meaningful).
                    let meta_only = chord.mods.meta && !chord.mods.ctrl && !chord.mods.sup;
                    if meta_only && chord.printable().is_none() && matches!(chord.key, crate::keys::Key::Char(_)) {
                        let is_terminal = ed.meta(ed.current_buffer()).is_some_and(|m| m.major == "terminal");
                        if !ed.is_bound(&chord) && !is_terminal {
                            ed.skip_text = false;
                            continue;
                        }
                    }
                    // Option+key also emits its character (e.g. "å"); on non-macOS, Super+key
                    // also emits `Event::Text` because egui-winit only suppresses text for Ctrl/Cmd.
                    let emits_text = matches!(chord.key, crate::keys::Key::Char(_)) || chord.is("space");
                    let non_mac_super_text = !cfg!(target_os = "macos") && chord.mods.sup && !chord.mods.ctrl;
                    ed.skip_text = (meta_only || non_mac_super_text) && emits_text;
                    ed.key_repeat = repeat;
                    ed.handle_chord(chord);
                    ed.key_repeat = false;
                }
                Event::Key { key, pressed: false, modifiers, .. } => {
                    ed.skip_text = false;
                    if ed.minibuffer.is_none() && !ed.sidebar.focused {
                        let id = ed.current_buffer();
                        let super_down = *super_left || *super_right;
                        ed.with_buffer_as::<crate::buffers::terminal::TerminalBuffer, _>(id, |t, _| {
                            t.handle_key_release(key, modifiers, super_down);
                        });
                    }
                }
                Event::Text(t) => {
                    if std::mem::take(&mut ed.skip_text) {
                        continue;
                    }
                    ed.handle_text_input(&t);
                }
                // Cmd/Ctrl-V arrives as a paste event: route it through the `s-v`/`C-v`
                // binding when there is one (the clipboard already holds `t`).
                Event::Paste(t) => {
                    let chord = command_chord('v');
                    if ed.is_bound(&chord) {
                        ed.handle_chord(chord);
                    } else {
                        ed.handle_paste(&t);
                    }
                }
                // Cmd-V with only an image on the clipboard (a screenshot).
                Event::PasteImage(img) => {
                    let rgba: Vec<u8> = img.pixels().iter().flat_map(|c| c.to_srgba_unmultiplied()).collect();
                    let [w, h] = img.resolution();
                    if let Some(png) = crate::images::png_from_rgba(w as u32, h as u32, &rgba) {
                        ed.paste_image(&png);
                    }
                }
                Event::Copy => ed.handle_chord(command_chord('c')),
                Event::Cut => ed.handle_chord(command_chord('x')),
                other => keep.push(other),
            }
            vim::flush_replay(ed);
        }
        raw.events = keep;
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ed.tick();
        let (dropped, at) = ctx.input(|i| (i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect::<Vec<_>>(), i.pointer.latest_pos()));
        if !dropped.is_empty() {
            self.ed.drop_files(dropped, at);
        }
        if self.ed.quit_requested {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        let title = {
            let id = self.ed.current_buffer();
            if self.ed.meta(id).is_some() { format!("{} — serpis", self.ed.buffer_display_name(id)) } else { "serpis".into() }
        };
        if title != self.last_title {
            self.last_title = title.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Controls not drawn this frame have no rectangle (tests see them disappear).
        self.ed.debug_rects.clear();
        crate::ui::draw(ui, &mut self.ed);
        self.ed.frames_drawn += 1;
        if let Some(t) = self.frame_start.take() {
            let ms = t.elapsed().as_secs_f32() * 1000.0;
            let mut parts = std::mem::take(&mut self.ed.frame_parts);
            let limit = self.ed.var("perf-slow-frame-ms").and_then(serde_json::Value::as_f64).unwrap_or(100.0) as f32;
            if ms > limit {
                // Where the time went, biggest first.
                parts.sort_by(|a, b| b.1.total_cmp(&a.1));
                parts.truncate(6);
                let said: Vec<String> = parts.iter().map(|(n, t)| format!("{n}: {t:.0} ms")).collect();
                tracing::warn!(target: "serpis::perf", "slow frame: {ms:.0} ms ({})", if said.is_empty() { "nothing measured stood out: input or painting".into() } else { said.join(", ") });
                let slow = &mut self.ed.slow_frames;
                slow.push_back((ms, parts));
                if slow.len() > 50 {
                    slow.pop_front();
                }
            }
            let times = &mut self.ed.frame_times;
            times.push_back(ms);
            if times.len() > 240 {
                times.pop_front();
            }
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.ed.theme.bg.to_normalized_gamma_f32()
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        crate::session_ui::save_open(&mut self.ed);
        // However the window was closed: buffers tell quitting from being killed by it.
        self.ed.quit_requested = true;
        let ids: Vec<_> = self.ed.buffers.keys().collect();
        for id in ids {
            self.ed.kill_buffer(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use eframe::App as _;
    use egui::{Event, Key, Modifiers, RawInput};

    use super::*;

    fn key_ev(key: Key, pressed: bool, modifiers: Modifiers) -> Event {
        Event::Key { key, physical_key: Some(key), pressed, repeat: false, modifiers }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn linux_super_key_bindings_and_text_suppression() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let ctx = egui::Context::default();
        let mut ed = Editor::new(ctx.clone(), rt.handle().clone());
        ed.define_buffer_kind("text", "test", |_, _| Ok(Box::new(crate::buffers::text::TextBuffer::new(""))));
        let buf = ed.create_buffer("text", Some("scratch"), &serde_json::Value::Null).unwrap();
        ed.show_buffer(buf);

        let fired: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        for (seq, label) in [("s-p", "s-p"), ("s-P", "s-P"), ("s-SPC", "s-SPC")] {
            let f = fired.clone();
            ed.define_command(label, "", "test", move |_, _| {
                f.lock().unwrap().push(label);
                Ok(())
            });
            ed.bind("global", seq, label, "test");
        }

        let mut app = App::new(ed, rt);
        let send = |app: &mut App, events: Vec<Event>| {
            let mut raw = RawInput { focused: true, events, ..Default::default() };
            app.raw_input_hook(&ctx, &mut raw);
        };

        let text_of = |app: &mut App| {
            app.ed.with_buffer_as::<crate::buffers::text::TextBuffer, _>(buf, |b, _| b.area.text()).unwrap()
        };

        // SuperLeft + p triggers s-p and suppresses companion Event::Text("p").
        send(&mut app, vec![
            key_ev(Key::SuperLeft, true, Modifiers::NONE),
            key_ev(Key::P, true, Modifiers::NONE),
            Event::Text("p".into()),
            key_ev(Key::P, false, Modifiers::NONE),
            key_ev(Key::SuperLeft, false, Modifiers::NONE),
        ]);
        assert_eq!(*fired.lock().unwrap(), vec!["s-p"]);
        assert_eq!(text_of(&mut app), "");

        // SuperRight + Space triggers s-SPC and suppresses companion Event::Text(" ").
        send(&mut app, vec![
            key_ev(Key::SuperRight, true, Modifiers::NONE),
            key_ev(Key::Space, true, Modifiers::NONE),
            Event::Text(" ".into()),
            key_ev(Key::Space, false, Modifiers::NONE),
            key_ev(Key::SuperRight, false, Modifiers::NONE),
        ]);
        assert_eq!(*fired.lock().unwrap(), vec!["s-p", "s-SPC"]);
        assert_eq!(text_of(&mut app), "");

        // SuperLeft + Shift + P triggers s-P and suppresses companion Event::Text("P").
        send(&mut app, vec![
            key_ev(Key::SuperLeft, true, Modifiers::NONE),
            key_ev(Key::P, true, Modifiers::SHIFT),
            Event::Text("P".into()),
            key_ev(Key::P, false, Modifiers::SHIFT),
            key_ev(Key::SuperLeft, false, Modifiers::NONE),
        ]);
        assert_eq!(*fired.lock().unwrap(), vec!["s-p", "s-SPC", "s-P"]);
        assert_eq!(text_of(&mut app), "");

        // Holding both Super keys and releasing one keeps Super active until both are released.
        send(&mut app, vec![
            key_ev(Key::SuperLeft, true, Modifiers::NONE),
            key_ev(Key::SuperRight, true, Modifiers::NONE),
            key_ev(Key::SuperRight, false, Modifiers::NONE),
            key_ev(Key::P, true, Modifiers::NONE),
            Event::Text("p".into()),
            key_ev(Key::P, false, Modifiers::NONE),
            key_ev(Key::SuperLeft, false, Modifiers::NONE),
        ]);
        assert_eq!(*fired.lock().unwrap(), vec!["s-p", "s-SPC", "s-P", "s-p"]);
        assert_eq!(text_of(&mut app), "");

        // Focus loss clears Super so it never sticks; subsequent plain typing inserts text.
        send(&mut app, vec![
            key_ev(Key::SuperLeft, true, Modifiers::NONE),
            Event::WindowFocused(false),
            Event::WindowFocused(true),
            key_ev(Key::P, true, Modifiers::NONE),
            Event::Text("p".into()),
            key_ev(Key::P, false, Modifiers::NONE),
        ]);
        assert_eq!(*fired.lock().unwrap(), vec!["s-p", "s-SPC", "s-P", "s-p"]);
        assert_eq!(text_of(&mut app), "p");
    }
}
