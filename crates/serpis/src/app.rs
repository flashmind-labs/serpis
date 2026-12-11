//! The eframe application: routes all keyboard input through the editor before egui sees it.

use egui::Event;

use crate::editor::Editor;
use crate::keys::{KeyChord, Mods, chord_from_egui};
use crate::packages::vim;

pub struct App {
    pub ed: Editor,
    frame_start: Option<std::time::Instant>,
    last_title: String,
    _rt: Option<tokio::runtime::Runtime>,
}

impl App {
    pub fn new(ed: Editor, rt: tokio::runtime::Runtime) -> Self {
        App { ed, frame_start: None, last_title: String::new(), _rt: Some(rt) }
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
        let ed = &mut self.ed;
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
                // ESC drops a window drag without moving anything.
                Event::Key { key: egui::Key::Escape, pressed: true, .. } if ed.drag.is_some() => {
                    ed.drag = None;
                }
                ev @ Event::Key { key: egui::Key::Escape, .. } if popup_open => keep.push(ev),
                Event::Key { key, pressed: true, repeat, modifiers, .. } => {
                    let Some(chord) = chord_from_egui(key, modifiers) else { continue };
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
                    // Option+key also emits its character (e.g. "å"); Ctrl/Cmd do not.
                    ed.skip_text = meta_only && matches!(chord.key, crate::keys::Key::Char(_));
                    ed.key_repeat = repeat;
                    ed.handle_chord(chord);
                    ed.key_repeat = false;
                }
                Event::Key { key, pressed: false, modifiers, .. } => {
                    if ed.minibuffer.is_none() && !ed.sidebar.focused {
                        let id = ed.current_buffer();
                        ed.with_buffer_as::<crate::buffers::terminal::TerminalBuffer, _>(id, |t, _| {
                            t.handle_key_release(key, modifiers);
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
                    let rgba: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_srgba_unmultiplied()).collect();
                    if let Some(png) = crate::images::png_from_rgba(img.size[0] as u32, img.size[1] as u32, &rgba) {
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
