//! Terminal buffer backed by libghostty-vt.
//!
//! Its program runs as a child of the window on a PTY of its own (this machine's terminals,
//! unless `terminal-persistent`), or in a machine's terminal host ([`crate::terminals`]: it
//! outlives the window, and other devices reach it). Either way bytes arrive on a background thread or task and are fed to the
//! VT engine on the UI thread.
//! Unbound keys are encoded by libghostty's key encoder (honouring application cursor mode,
//! the Kitty keyboard protocol, ...). The scrollback is exposed as a [`TextSurface`]
//! ("copy mode"), so vim normal state, search and yank work on terminal output.
//!
//! On the live input line (the shell's command line, or a full-screen app's prompt row such as
//! Claude Code's) the surface is editable: motions move the copy cursor locally, and edits are replayed to the
//! program as cursor keys, backspaces and pastes, each step confirmed by the echoed cursor.

use std::ops::Range;
use std::os::fd::{AsRawFd, OwnedFd};
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, Pos2, Rect, Stroke, Vec2};
use libghostty_vt::key::{self, Key as GKey};
use libghostty_vt::render::{CellIterator, CursorVisualStyle, RenderState, RowIterator};
use libghostty_vt::screen::{CellSemanticContent, CellWide, RowSemanticPrompt, Screen};
use libghostty_vt::style::{RgbColor, StyleColor};
use libghostty_vt::terminal::{Mode, Point, PointCoordinate, ScrollViewport, Terminal};

use crate::buffer::{Activity, ActivityState, Buffer, Modeline, PreviewArgs, ProcessStatus};
use crate::editor::Editor;
use crate::impl_any;
use crate::keys::{Key, KeyChord};
use crate::text::{CursorShape, Pos, TextSurface, char_len, ordered, surface_text_range};

const TERM: &str = "xterm-256color";
const PAD: f32 = 6.0;
const SCROLLBACK_LINES: usize = 20_000;
/// How long to wait for the program to echo an editing key before giving up on it.
const ECHO_TIMEOUT: Duration = Duration::from_millis(400);
const MAX_INPUT_ROWS: usize = 100;
/// Fallback prompt detection when the shell doesn't mark prompts with OSC 133.
pub const DEFAULT_PROMPT_REGEXP: &str = "^[^#$%>λ❯→➜]{0,60}[#$%>λ❯→➜]+[ \\x{a0}]*";

pub enum PtyMsg {
    Data(Vec<u8>),
    Exit,
    /// Attached to it, or not (connecting, or a dropped connection being retried).
    Online(bool),
}

/// Where the program runs.
enum Io {
    /// A child of this window, on a PTY it holds.
    Pty { master: Arc<OwnedFd>, child: nix::unistd::Pid, shell: Option<String> },
    /// A terminal a machine's terminal node holds.
    Node(Box<crate::terminals::Link>),
}

/// Where bytes for the program go (the VT engine answers queries through one, too).
#[derive(Clone)]
enum Sink {
    Fd(Arc<OwnedFd>),
    Node(crate::terminals::Input),
}

impl Sink {
    fn write(&self, data: &[u8]) {
        match self {
            Sink::Fd(fd) => {
                let _ = nix::unistd::write(fd.as_ref(), data);
            }
            Sink::Node(input) => input.write(data),
        }
    }
}

pub struct TerminalBuffer {
    term: Terminal<'static, 'static>,
    render: RenderState<'static>,
    rows_it: RowIterator<'static>,
    cells_it: CellIterator<'static>,
    key_enc: key::Encoder<'static>,
    key_ev: key::Event<'static>,
    io: Io,
    sink: Sink,
    rx: mpsc::Receiver<PtyMsg>,
    grid: Arc<AtomicU32>,
    /// A cell's size in pixels as programs are told (CSI 16 t; image sizes), width << 16 | height.
    cell_px: Arc<AtomicU32>,
    pub images: super::term_images::Images,
    cell: Vec2,
    cols: u16,
    rows: u16,
    pub exited: bool,
    /// Copy mode: a cursor and selection over the scrollback, driven by motions.
    pub copy_mode: bool,
    cursor: Pos,
    anchor: Option<Pos>,
    /// A selection made with the mouse (cleared by typing).
    mouse_sel: Cell<Option<MouseSel>>,
    /// Recent presses, for double and triple clicks: (time, cell, count).
    last_press: Option<(Instant, Pos, u8)>,
    /// Whether the pointer press that is down started a selection here.
    selecting: bool,
    /// Row text, filled on demand. Rows that scrolled off stay valid as output arrives.
    row_cache: RefCell<Vec<Option<RowText>>>,
    /// Scrollback length when `row_cache` was last invalidated.
    cached_scrollback: usize,
    /// Bumped on every chunk of output.
    output_gen: u64,
    origin: Pos2,
    out: Vec<u8>,
    title: String,
    cwd: std::path::PathBuf,
    /// Theme generation whose colors were applied to the VT engine.
    theme_gen: Option<u64>,
    /// The PTY closed while an edit was waiting for echo; `poll` reports it.
    exit_seen: bool,
    prompt_re: Option<regex::Regex>,
    seen_prompt: bool,
    last_feed: Instant,
    insert_move: Option<InsertMove>,
    /// Last output that wasn't the echo of our own input (activity detection).
    last_output: Option<Instant>,
    last_input: Cell<Option<Instant>>,
    /// Foreground program (sampled in `poll`) and whether it is a coding agent.
    fg: Option<String>,
    fg_agent: bool,
    fg_checked: Option<Instant>,
    busy_title_re: Option<regex::Regex>,
    /// Seconds of quiet after which an agent counts as waiting for input.
    quiet_after: f64,
    /// How far a picker's preview has scrolled into the scrollback, in rows (negative: up).
    preview_scroll: isize,
    /// Our own edits of the input line as (before, after) snapshots, so `u` undoes them whole:
    /// line editors undo the backspaces they were replayed as one at a time.
    undo_log: Vec<(Vec<String>, Vec<String>)>,
    redo_log: Vec<(Vec<String>, Vec<String>)>,
    /// Edits since the last undo boundary join the newest `undo_log` entry.
    undo_open: bool,
}

struct CellSpan {
    col: usize,
    width: usize,
    offset: usize,
    len: usize,
}

struct RowText {
    text: String,
    len: usize,
    spans: Vec<CellSpan>,
}

impl RowText {
    fn to_cell(&self, offset: usize, end: bool) -> usize {
        let (mut col, mut ch) = (0, 0);
        for span in &self.spans {
            if offset <= span.offset {
                break;
            }
            if offset < span.offset + span.len {
                return span.col + if end { span.width } else { 0 };
            }
            col = span.col + span.width;
            ch = span.offset + span.len;
        }
        col + (offset - ch)
    }

    fn to_text(&self, col: usize) -> usize {
        let (mut cell, mut ch) = (0, 0);
        for span in &self.spans {
            if col <= span.col {
                break;
            }
            if col < span.col + span.width {
                return span.offset;
            }
            cell = span.col + span.width;
            ch = span.offset + span.len;
        }
        ch + (col - cell)
    }
}

#[derive(Clone, Copy)]
enum MoveStep {
    Rows(usize),
    Columns(usize),
    Character,
}

struct InsertMove {
    target: Pos,
    step: Option<(Pos, MoveStep, Instant)>,
    queued: Vec<QueuedInput>,
    ready: bool,
}

enum QueuedInput {
    Bytes(Vec<u8>),
    Key(KeyChord),
}

/// The editable input on the terminal cursor's logical line (soft-wrapped rows included).
#[derive(Debug, Clone, Copy)]
struct Input {
    /// First input character, just past the prompt.
    start: Pos,
    /// Just past the last typed character (excludes a trailing autosuggestion).
    end: Pos,
    first_line: usize,
    last_line: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum SelUnit {
    Char,
    Word,
    Line,
}

#[derive(Debug, Clone, Copy)]
struct MouseSel {
    anchor: Pos,
    head: Pos,
    unit: SelUnit,
}

/// The word around column `col` of `line` as (start, end exclusive) columns: a run of
/// characters other than spaces and brackets/quotes, so paths and URLs select whole.
fn word_at(line: &str, col: usize) -> (usize, usize) {
    let cs: Vec<char> = line.chars().collect();
    if col >= cs.len() {
        return (col, col);
    }
    let sep = |c: char| c.is_whitespace() || "\"'`()[]{}<>|│,;".contains(c);
    if sep(cs[col]) {
        return (col, col + 1);
    }
    let start = (0..col).rev().take_while(|&i| !sep(cs[i])).last().unwrap_or(col);
    let end = (col..cs.len()).take_while(|&i| !sep(cs[i])).last().map_or(col, |i| i + 1);
    (start, end)
}

fn rgb(c: RgbColor) -> Color32 {
    Color32::from_rgb(c.r, c.g, c.b)
}


/// The user's shell on a new PTY: a login shell, or one that runs `command` and ends.
fn spawn_shell(cwd: &std::path::Path, cols: u16, rows: u16, integration: bool, command: Option<&str>) -> anyhow::Result<(OwnedFd, nix::unistd::Pid, Option<String>)> {
    use nix::pty::{ForkptyResult, Winsize, forkpty};
    let ws = Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
    // Build everything the child needs before forking (no allocation after fork).
    let prog = std::ffi::CString::new(shell.clone())?;
    let base = std::path::Path::new(&shell).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| "sh".into());
    let argv = match command {
        Some(c) => vec![std::ffi::CString::new(base.clone())?, std::ffi::CString::new("-c")?, std::ffi::CString::new(c)?],
        None => vec![std::ffi::CString::new(format!("-{base}"))?],
    };
    let cwd_c = std::ffi::CString::new(cwd.as_os_str().as_encoded_bytes())?;
    let mut env: Vec<std::ffi::CString> = std::env::vars()
        .filter(|(k, _)| !matches!(k.as_str(), "TERM" | "COLORTERM" | "TERM_PROGRAM"))
        .filter_map(|(k, v)| std::ffi::CString::new(format!("{k}={v}")).ok())
        .collect();
    env.push(std::ffi::CString::new(format!("TERM={TERM}"))?);
    env.push(std::ffi::CString::new("COLORTERM=truecolor")?);
    env.push(std::ffi::CString::new("TERM_PROGRAM=serpis")?);
    // zsh reads $ZDOTDIR/.zshenv first; ours restores ZDOTDIR and loads the prompt marks.
    if let Some(dir) = (integration && command.is_none() && base == "zsh").then(serpis_node::terminals::install_shell_integration).flatten() {
        env.retain(|e| !e.as_bytes().starts_with(b"ZDOTDIR="));
        if let Some(z) = std::env::var_os("ZDOTDIR") {
            env.push(std::ffi::CString::new(format!("SERPIS_ZDOTDIR={}", z.to_string_lossy()))?);
        }
        env.push(std::ffi::CString::new(format!("ZDOTDIR={}", dir.join("zsh").display()))?);
        env.push(std::ffi::CString::new(format!("SERPIS_SHELL_DIR={}", dir.display()))?);
    }
    // SAFETY: the child only calls async-signal-safe functions (chdir, execve, _exit).
    match unsafe { forkpty(&ws, None)? } {
        ForkptyResult::Child => {
            unsafe {
                nix::libc::chdir(cwd_c.as_ptr());
            }
            let _ = nix::unistd::execve(&prog, &argv, &env);
            unsafe { nix::libc::_exit(127) }
        }
        ForkptyResult::Parent { child, master } => Ok((master, child, command.is_none().then_some(base))),
    }
}

impl TerminalBuffer {
    /// A shell in `params.cwd` (else the editor's directory) on `params.machine` (else this
    /// one), or the terminal `params.terminal` running there already. `params.command` runs
    /// that (in the shell, on this machine, as a child of the window) instead, and ends with it.
    pub fn new(ed: &mut Editor, params: &serde_json::Value) -> anyhow::Result<Self> {
        let (cols, rows) = (100u16, 30u16);
        let integration = ed.var("terminal-shell-integration").and_then(serde_json::Value::as_bool).unwrap_or(true);
        let machine = params.get("machine").and_then(serde_json::Value::as_str).map(str::to_string);
        let attach = params.get("terminal").and_then(serde_json::Value::as_str).map(str::to_string);
        let persistent = ed.var("terminal-persistent").and_then(serde_json::Value::as_bool).unwrap_or(false);
        let (tx, rx) = mpsc::channel();
        let remote_cwd = params.get("cwd").and_then(serde_json::Value::as_str).filter(|_| machine.as_deref().is_some_and(|m| m != crate::remote::LOCAL)).map(str::to_string);
        let cwd = params.get("cwd").and_then(serde_json::Value::as_str).map(crate::expand_home).filter(|d| d.is_dir()).unwrap_or_else(|| ed.cwd.clone());
        let command = params.get("command").and_then(serde_json::Value::as_str).map(str::to_string);
        let (io, sink) = if command.is_none() && (machine.is_some() || attach.is_some() || persistent) {
            let machine = machine.unwrap_or_else(|| crate::remote::LOCAL.to_string());
            let open = match attach {
                Some(name) => crate::terminals::Open::Attach { name },
                None => crate::terminals::Open::New { cwd: remote_cwd.clone().unwrap_or_else(|| cwd.to_string_lossy().into_owned()), integration },
            };
            let link = crate::terminals::Link::open(ed, &machine, open, (cols, rows), tx);
            let sink = Sink::Node(link.input());
            (Io::Node(Box::new(link)), sink)
        } else {
            Self::spawn_child(ed, &cwd, cols, rows, integration, command.as_deref(), tx)?
        };
        let cwd = remote_cwd.map(std::path::PathBuf::from).unwrap_or(cwd);
        Self::with_io(ed, io, sink, rx, cwd, cols, rows)
    }

    /// A shell as a child of this window, read on a thread of its own.
    fn spawn_child(ed: &mut Editor, cwd: &std::path::Path, cols: u16, rows: u16, integration: bool, command: Option<&str>, tx: mpsc::Sender<PtyMsg>) -> anyhow::Result<(Io, Sink)> {
        let (master, child, shell) = spawn_shell(cwd, cols, rows, integration, command)?;
        let master = Arc::new(master);
        let reader = nix::unistd::dup(master.as_raw_fd())?;
        let repaint = ed.main_sender();
        std::thread::Builder::new().name("serpis-pty".into()).spawn(move || {
            let mut buf = vec![0u8; 65536];
            loop {
                match nix::unistd::read(reader, &mut buf) {
                    Ok(0) | Err(nix::errno::Errno::EIO) => break,
                    Ok(n) => {
                        if tx.send(PtyMsg::Data(buf[..n].to_vec())).is_err() {
                            break;
                        }
                        repaint.repaint();
                    }
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(_) => break,
                }
            }
            let _ = nix::unistd::close(reader);
            let _ = tx.send(PtyMsg::Exit);
            repaint.repaint();
        })?;
        Ok((Io::Pty { master: master.clone(), child, shell }, Sink::Fd(master)))
    }

    fn with_io(ed: &mut Editor, io: Io, sink: Sink, rx: mpsc::Receiver<PtyMsg>, cwd: std::path::PathBuf, cols: u16, rows: u16) -> anyhow::Result<Self> {

        let grid = Arc::new(AtomicU32::new(((cols as u32) << 16) | rows as u32));
        let cell_px = Arc::new(AtomicU32::new((8 << 16) | 16));
        let mut term = Terminal::new(cols, rows).map_err(|e| anyhow::anyhow!("libghostty: {e:?}"))?;
        term.set_scrollback_max_lines(Some(SCROLLBACK_LINES)).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let _ = term.set_terminfo_name(TERM);
        // Images (Kitty graphics protocol), sent inline, from files or from shared memory as
        // local programs do (kitten icat, yazi).
        let mb = ed.var("terminal-image-storage-mb").and_then(serde_json::Value::as_u64).unwrap_or(320);
        if mb > 0 {
            super::term_images::init();
            let _ = term.set_kitty_image_storage_limit(mb * 1024 * 1024);
            let _ = term.set_kitty_image_from_file_allowed(true);
            let _ = term.set_kitty_image_from_shared_mem_allowed(true);
            let _ = term.set_kitty_image_temp_file_dir(Some(&std::env::temp_dir()));
        }
        {
            let w = sink.clone();
            let g = grid.clone();
            let px = cell_px.clone();
            term.on_pty_write(move |_t, data| w.write(data))
            .map_err(|e| anyhow::anyhow!("{e:?}"))?
            .on_size(move |_t| {
                let v = g.load(Ordering::Relaxed);
                let c = px.load(Ordering::Relaxed);
                Some(libghostty_vt::terminal::SizeReportSize {
                    rows: (v & 0xffff) as u16,
                    columns: (v >> 16) as u16,
                    cell_width: c >> 16,
                    cell_height: c & 0xffff,
                })
            })
            .map_err(|e| anyhow::anyhow!("{e:?}"))?
            .on_xtversion(|_t| Some("serpis"))
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        }
        Ok(TerminalBuffer {
            term,
            render: RenderState::new().map_err(|e| anyhow::anyhow!("{e:?}"))?,
            rows_it: RowIterator::new().map_err(|e| anyhow::anyhow!("{e:?}"))?,
            cells_it: CellIterator::new().map_err(|e| anyhow::anyhow!("{e:?}"))?,
            key_enc: key::Encoder::new().map_err(|e| anyhow::anyhow!("{e:?}"))?,
            key_ev: key::Event::new().map_err(|e| anyhow::anyhow!("{e:?}"))?,
            io,
            sink,
            rx,
            grid,
            cell_px,
            images: Default::default(),
            cell: Vec2::new(8.0, 16.0),
            cols,
            rows,
            exited: false,
            copy_mode: false,
            mouse_sel: Cell::new(None),
            last_press: None,
            selecting: false,
            cursor: Pos::ZERO,
            anchor: None,
            row_cache: RefCell::new(Vec::new()),
            cached_scrollback: 0,
            output_gen: 0,
            origin: Pos2::ZERO,
            out: Vec::new(),
            title: String::new(),
            cwd,
            theme_gen: None,
            exit_seen: false,
            prompt_re: regex::Regex::new(&ed.var_str("terminal-prompt-regexp").unwrap_or_else(|| DEFAULT_PROMPT_REGEXP.into())).ok(),
            seen_prompt: false,
            last_feed: Instant::now(),
            insert_move: None,
            last_output: None,
            last_input: Cell::new(None),
            fg: None,
            fg_agent: false,
            fg_checked: None,
            busy_title_re: None,
            quiet_after: 1.5,
            undo_log: Vec::new(),
            redo_log: Vec::new(),
            undo_open: false,
            preview_scroll: 0,
        })
    }

    /// The machine's terminal it shows, when a terminal node holds it.
    pub fn link(&self) -> Option<&crate::terminals::Link> {
        match &self.io {
            Io::Node(l) => Some(l),
            Io::Pty { .. } => None,
        }
    }

    /// A cell's size in points.
    pub fn cell_size(&self) -> Vec2 {
        self.cell
    }

    pub fn write(&self, data: &[u8]) {
        if !self.exited {
            self.mouse_sel.set(None);
            self.last_input.set(Some(Instant::now()));
            self.sink.write(data);
        }
    }

    pub fn interrupt(&mut self) {
        self.insert_move = None;
        self.write(b"\x03");
    }

    pub fn send_text(&mut self, text: &str) {
        for c in text.chars() {
            let chord = KeyChord::ch(c);
            self.encode(&chord, Some(c.to_string()));
        }
        self.flush_input();
    }

    pub fn paste(&mut self, text: &str) {
        let data = self.paste_bytes(text);
        self.send_input(&data);
    }

    fn paste_bytes(&self, text: &str) -> Vec<u8> {
        let bracketed = self.supports_newlines();
        let mut data = Vec::new();
        if bracketed {
            data.extend_from_slice(b"\x1b[200~");
        }
        data.extend_from_slice(text.replace('\n', "\r").as_bytes());
        if bracketed {
            data.extend_from_slice(b"\x1b[201~");
        }
        data
    }

    fn send_input(&mut self, data: &[u8]) {
        if let Some(m) = &mut self.insert_move {
            m.queued.push(QueuedInput::Bytes(data.to_vec()));
        } else {
            self.write(data);
        }
    }

    fn flush_input(&mut self) {
        if !self.out.is_empty() {
            let out = std::mem::take(&mut self.out);
            self.send_input(&out);
        }
    }

    fn flush(&mut self) {
        if !self.out.is_empty() {
            let out = std::mem::take(&mut self.out);
            self.write(&out);
        }
    }

    /// Encode one chord through libghostty's key encoder.
    fn encode(&mut self, chord: &KeyChord, text: Option<String>) -> bool {
        let (k, ucp) = map_key(chord);
        if k == GKey::Unidentified && text.is_none() && chord.printable().is_none() {
            return false;
        }
        let mut mods = key::Mods::empty();
        if chord.mods.ctrl {
            mods |= key::Mods::CTRL;
        }
        if chord.mods.meta {
            mods |= key::Mods::ALT;
        }
        if chord.mods.shift {
            mods |= key::Mods::SHIFT;
        }
        if chord.mods.sup {
            mods |= key::Mods::SUPER;
        }
        let mut consumed = key::Mods::empty();
        let text = text.or_else(|| chord.printable().map(|c| c.to_string()));
        if let Some(t) = &text {
            if t.chars().any(char::is_uppercase) {
                mods |= key::Mods::SHIFT;
                consumed |= key::Mods::SHIFT;
            }
        }
        let utf8 = if chord.mods.ctrl || chord.mods.meta { None } else { text.as_deref() };
        self.key_ev
            .set_action(key::Action::Press)
            .set_key(k)
            .set_mods(mods)
            .set_consumed_mods(consumed)
            .set_unshifted_codepoint(ucp)
            .set_utf8(utf8);
        let before = self.out.len();
        // libghostty's retry on a full buffer under-reserves and drops the key; leave room.
        self.out.reserve(64);
        let _ = self.key_enc.set_options_from_terminal(&self.term).encode_to_vec(&self.key_ev, &mut self.out);
        if self.out.len() == before {
            if let Some(t) = utf8 {
                self.out.extend_from_slice(t.as_bytes());
            }
        }
        true
    }

    /// Note the foreground program and re-read the activity settings.
    fn sample_foreground(&mut self, ed: &Editor) {
        self.fg_checked = Some(Instant::now());
        let fg = match self.process_status() {
            ProcessStatus::Running(p) => Some(p),
            _ => None,
        };
        self.fg = fg;
        self.fg_agent = self.fg.as_ref().is_some_and(|p| crate::sidebar::is_agent_program(ed, p));
        let re = ed.var_str("terminal-busy-title-regexp").unwrap_or_default();
        if self.busy_title_re.as_ref().map(regex::Regex::as_str) != Some(re.as_str()) {
            self.busy_title_re = (!re.is_empty()).then(|| regex::Regex::new(&re).ok()).flatten();
        }
        self.quiet_after = ed.var("terminal-quiet-seconds").and_then(serde_json::Value::as_f64).unwrap_or(1.5);
    }

    /// Whether a full-screen program (vim, less, htop, Claude Code) has the alternate screen.
    pub fn alt_screen(&self) -> bool {
        self.term.active_screen().is_ok_and(|s| s == Screen::Alternate)
    }

    /// The mouse selection as (start, end exclusive) over the scrollback, words and lines
    /// expanded; None when empty.
    pub fn mouse_selection(&self) -> Option<(Pos, Pos)> {
        let m = self.mouse_sel.get()?;
        let (a, b) = ordered(m.anchor, m.head);
        match m.unit {
            SelUnit::Char if a == b => None,
            SelUnit::Char => Some((a, Pos::new(b.line, b.col + 1))),
            SelUnit::Word => {
                let (s, _) = word_at(&self.line(a.line), a.col);
                let (_, e) = word_at(&self.line(b.line), b.col);
                Some((Pos::new(a.line, s), Pos::new(b.line, e)))
            }
            SelUnit::Line => Some((Pos::new(a.line, 0), Pos::new(b.line, char_len(&self.line(b.line))))),
        }
    }

    /// The cell under `p` (screen), clamped to the grid, as a scrollback position.
    fn cell_at(&self, p: Pos2) -> Pos {
        let col = ((p.x - self.origin.x) / self.cell.x).floor().clamp(0.0, self.cols.saturating_sub(1) as f32) as usize;
        let row = ((p.y - self.origin.y) / self.cell.y).floor().clamp(0.0, self.rows.saturating_sub(1) as f32) as usize;
        self.to_text(Pos::new(self.viewport_top() + row, col))
    }

    /// Select with the mouse: press (double: words, triple: lines), drag, release. Dragging past
    /// the top or bottom edge scrolls.
    fn mouse_select(&mut self, ui: &egui::Ui, resp: &egui::Response, rect: Rect) {
        let (pressed, down, pos) = ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.pointer.interact_pos()));
        let Some(pos) = pos else { return };
        if pressed && resp.hovered() {
            let at = self.cell_at(pos);
            let count = match self.last_press {
                Some((t, p, n)) if t.elapsed() < Duration::from_millis(400) && p.line == at.line && p.col.abs_diff(at.col) <= 1 => n % 3 + 1,
                _ => 1,
            };
            self.last_press = Some((Instant::now(), at, count));
            let unit = [SelUnit::Char, SelUnit::Word, SelUnit::Line][count as usize - 1];
            self.mouse_sel.set(Some(MouseSel { anchor: at, head: at, unit }));
            self.selecting = true;
        } else if self.selecting && down {
            if pos.y < rect.top() {
                self.term.scroll_viewport(ScrollViewport::Delta(-1));
            } else if pos.y > rect.bottom() {
                self.term.scroll_viewport(ScrollViewport::Delta(1));
            }
            if let Some(mut m) = self.mouse_sel.get() {
                m.head = self.cell_at(pos);
                self.mouse_sel.set(Some(m));
            }
            ui.ctx().request_repaint();
        } else if self.selecting && !down {
            self.selecting = false;
            if self.mouse_selection().is_none() {
                self.mouse_sel.set(None);
            }
        }
    }

    pub fn exit_copy_mode(&mut self, ctx: &egui::Context) {
        if !self.copy_mode {
            return;
        }
        let target = self.input().filter(|inp| (inp.first_line..=inp.last_line).contains(&self.cursor.line))
            .map(|inp| self.to_cell(self.cursor, false).clamp(inp.start, inp.end));
        self.leave_copy_mode();
        if let Some(target) = target.filter(|&p| p != self.term_cursor()) {
            self.insert_move = Some(InsertMove { target, step: None, queued: Vec::new(), ready: false });
            ctx.request_repaint();
        }
    }

    pub fn leave_copy_mode(&mut self) {
        if self.copy_mode {
            self.copy_mode = false;
            self.anchor = None;
            self.term.scroll_viewport(ScrollViewport::Bottom);
        }
    }

    pub fn enter_copy_mode(&mut self) {
        if !self.copy_mode {
            let p = self.insert_move.take().map_or_else(|| self.term_cursor(), |m| m.target);
            self.copy_mode = true;
            self.cursor = self.to_text(p);
        }
    }

    fn feed(&mut self, data: &[u8]) {
        // Output right after a key is mostly its echo, not the program working.
        let echo = self.last_input.get().is_some_and(|t| t.elapsed() < Duration::from_millis(300));
        if !echo {
            self.last_output = Some(Instant::now());
        }
        self.term.vt_write(data);
        self.seen_prompt |= self.term.is_cursor_at_prompt().unwrap_or(false);
        self.last_feed = Instant::now();
        self.output_gen += 1;
        self.invalidate_rows(false);
    }

    /// Drop cached rows that output may have changed: the active screen, or everything after a
    /// resize, a cleared scrollback, or once the scrollback is full and old rows shift out.
    fn invalidate_rows(&mut self, all: bool) {
        let sb = self.term.scrollback_rows().unwrap_or(0);
        let total = self.term.total_rows().unwrap_or(0);
        let full = sb + self.rows as usize >= SCROLLBACK_LINES;
        let keep = if all || full || sb < self.cached_scrollback { 0 } else { self.cached_scrollback };
        let rows = self.row_cache.get_mut();
        rows.truncate(keep);
        rows.resize_with(total, || None);
        self.cached_scrollback = sb;
    }

    fn row_text(&self, y: usize) -> RowText {
        let mut buf = ['\0'; 16];
        let mut text = String::new();
        let mut spans = Vec::new();
        let (mut x, mut offset) = (0, 0);
        while x < self.cols as usize {
            let r = self.term.grid_ref(Self::point(Pos::new(y, x)));
            let n = r.as_ref().ok().and_then(|r| r.graphemes(&mut buf).ok()).unwrap_or(0);
            let (len, width) = if n == 0 {
                text.push(' ');
                (1, 1)
            } else {
                text.extend(&buf[..n]);
                let wide = r.and_then(|r| r.cell()).and_then(|c| c.wide()).is_ok_and(|w| w == CellWide::Wide);
                (n, if wide { 2 } else { 1 })
            };
            if len != 1 || width != 1 {
                spans.push(CellSpan { col: x, width, offset, len });
            }
            x += width;
            offset += len;
        }
        text.truncate(text.trim_end().len());
        let len = char_len(&text);
        RowText { text, len, spans }
    }

    fn with_row<R>(&self, line: usize, f: impl FnOnce(&RowText) -> R) -> R {
        let mut rows = self.row_cache.borrow_mut();
        match rows.get_mut(line) {
            Some(r) => f(r.get_or_insert_with(|| self.row_text(line))),
            None => f(&self.row_text(line)),
        }
    }

    fn to_cell(&self, p: Pos, end: bool) -> Pos {
        Pos::new(p.line, self.with_row(p.line, |r| r.to_cell(p.col, end)))
    }

    fn to_text(&self, p: Pos) -> Pos {
        Pos::new(p.line, self.with_row(p.line, |r| r.to_text(p.col)))
    }

    fn cell_line_len(&self, line: usize) -> usize {
        self.to_cell(Pos::new(line, self.line_len(line)), true).col
    }

    fn point(p: Pos) -> Point {
        Point::Screen(PointCoordinate { x: p.col as u16, y: p.line as u32 })
    }

    /// The terminal cursor in cell coordinates.
    fn term_cursor(&self) -> Pos {
        let sb = self.term.scrollback_rows().unwrap_or(0);
        Pos::new(sb + self.term.cursor_y().unwrap_or(0) as usize, self.term.cursor_x().unwrap_or(0) as usize)
    }

    /// Take in what came from the program; true when it was output.
    fn take(&mut self, msg: PtyMsg) -> bool {
        match msg {
            PtyMsg::Data(d) => {
                self.feed(&d);
                return true;
            }
            PtyMsg::Exit => self.exit_seen = true,
            PtyMsg::Online(on) => {
                if let Io::Node(l) = &mut self.io {
                    l.online = on;
                }
            }
        }
        false
    }

    /// Feed PTY output until `done` holds or `timeout` passes; returns whether `done` held.
    fn wait_until(&mut self, timeout: Duration, done: impl Fn(&Self) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while !done(self) {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else { return false };
            match self.rx.recv_timeout(left) {
                Ok(PtyMsg::Exit) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.exit_seen = true;
                    return false;
                }
                Ok(msg) => {
                    self.take(msg);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => return false,
            }
        }
        true
    }

    fn wait_echo(&mut self, from: Pos) {
        if self.wait_until(ECHO_TIMEOUT, |t| t.term_cursor() != from) {
            self.settle();
        }
    }

    fn settle(&mut self) {
        let deadline = Instant::now() + ECHO_TIMEOUT;
        while Instant::now() < deadline {
            let seen = self.output_gen;
            if !self.wait_until(Duration::from_millis(5), |t| t.output_gen != seen) {
                break;
            }
        }
    }

    fn line_start(&self, p: Pos) -> Pos {
        let mut y = p.line;
        while y > 0 && self.row_wraps(y).0 {
            y -= 1;
        }
        Pos::new(y, 0)
    }

    fn send_key(&mut self, name: &str, times: usize) {
        for _ in 0..times {
            self.encode(&KeyChord::named(name), None);
        }
        self.flush();
    }

    fn row_wraps(&self, y: usize) -> (bool, bool) {
        let row = self.term.grid_ref(Self::point(Pos::new(y, 0))).and_then(|r| r.row());
        row.map(|r| (r.is_wrap_continuation().unwrap_or(false), r.is_wrapped().unwrap_or(false))).unwrap_or((false, false))
    }

    fn at_hard_break(&self, p: Pos, last: usize) -> bool {
        p.line < last && !self.row_wraps(p.line).1 && p.col >= self.cell_line_len(p.line)
    }

    fn hard_breaks(&self, a: Pos, b: Pos) -> usize {
        let (a, b) = ordered(a, b);
        (a.line..b.line).filter(|&y| !self.row_wraps(y).1).count()
    }

    /// Keys between `a` and `b` (a <= b), if each key can be expected to span one character.
    fn cell_distance(&self, a: Pos, b: Pos, cursor_only: bool) -> (usize, bool) {
        let cols = self.cols as usize;
        let mut n = 0;
        let mut buf = ['\0'; 16];
        let mut p = a;
        while p < b {
            n += 1;
            if self.at_hard_break(p, b.line) {
                p = Pos::new(p.line + 1, 0);
                continue;
            }
            if let Ok(r) = self.term.grid_ref(Self::point(p)) {
                let k = r.graphemes(&mut buf).unwrap_or(0);
                let wide = r.cell().and_then(|c| c.wide()).ok();
                if k > 1 || !cursor_only && (wide.is_some_and(|w| w != CellWide::Narrow) || (k == 1 && !buf[0].is_ascii())) {
                    return (n, false);
                }
                if matches!(wide, Some(CellWide::SpacerHead | CellWide::SpacerTail)) {
                    n -= 1;
                }
            }
            p = if p.col + 1 >= cols { Pos::new(p.line + 1, 0) } else { Pos::new(p.line, p.col + 1) };
        }
        (n, true)
    }

    fn marked_lines(&self, cur: usize, total: usize) -> Option<(usize, usize)> {
        let kind = |y: usize| self.term.grid_ref(Self::point(Pos::new(y, 0))).and_then(|r| r.row()).and_then(|r| r.semantic_prompt()).unwrap_or(RowSemanticPrompt::None);
        let prompt_cell = |y: usize| self.term.grid_ref(Self::point(Pos::new(y, 0))).and_then(|r| r.cell()).and_then(|c| c.semantic_content()).is_ok_and(|c| c == CellSemanticContent::Prompt);
        let starts = |y: usize| kind(y) == RowSemanticPrompt::Prompt || prompt_cell(y);
        let mut first = cur;
        while !starts(first) {
            if first == 0 || cur - first >= MAX_INPUT_ROWS || kind(first) != RowSemanticPrompt::Continuation {
                return None;
            }
            first -= 1;
        }
        let (mut last, mut y) = (cur, cur);
        while y + 1 < total.min(cur + MAX_INPUT_ROWS) && kind(y + 1) == RowSemanticPrompt::Continuation && !prompt_cell(y + 1) {
            y += 1;
            if self.line_len(y) > 0 {
                last = y;
            }
        }
        Some((first, last))
    }

    /// The live input region on the cursor's line, while the process runs.
    fn input(&self) -> Option<Input> {
        if self.exited || self.exit_seen {
            return None;
        }
        let alt = self.term.active_screen().ok()? == Screen::Alternate;
        let marked = self.term.is_cursor_at_prompt().unwrap_or(false);
        let at_prompt = if alt {
            self.fg_agent && self.term.is_cursor_visible().unwrap_or(false)
        } else {
            match &self.io {
                Io::Pty { master, child, shell: Some(shell) } => {
                    nix::unistd::tcgetpgrp(master.as_ref()).is_ok_and(|pg| pg == *child)
                        && (marked || !self.seen_prompt)
                        && process_name(child.as_raw()).is_some_and(|name| name.trim_start_matches('-') == shell)
                }
                Io::Node(link) => link.online && marked && link.info.as_ref().is_none_or(|i| i.foreground.is_empty()),
                _ => false,
            }
        };
        if !at_prompt {
            return None;
        }
        let cur = self.term_cursor();
        let total = self.term.total_rows().ok()?;
        let mut first = cur.line;
        while first > 0 && self.row_wraps(first).0 {
            first -= 1;
        }
        let mut last = cur.line;
        while last + 1 < total && self.row_wraps(last).1 {
            last += 1;
        }
        if let Some((top, bottom)) = self.marked_lines(cur.line, total) {
            first = first.min(top);
            while first > 0 && self.row_wraps(first).0 {
                first -= 1;
            }
            last = last.max(bottom);
            while last + 1 < total && self.row_wraps(last).1 {
                last += 1;
            }
        }
        // Prompt end: past the last OSC 133 prompt cell before the cursor, else the regexp.
        let mut start = None;
        let mut p = Pos::new(first, 0);
        while p < cur {
            let prompt = self.term.grid_ref(Self::point(p)).and_then(|r| r.cell()).and_then(|c| c.semantic_content());
            if prompt.is_ok_and(|c| c == CellSemanticContent::Prompt) {
                start = Some(p);
            }
            p = if p.col + 1 >= self.cols as usize { Pos::new(p.line + 1, 0) } else { Pos::new(p.line, p.col + 1) };
        }
        let start = match start {
            Some(p) if p.col + 1 >= self.cols as usize => Pos::new(p.line + 1, 0),
            Some(p) => Pos::new(p.line, p.col + 1),
            None => {
                let text = self.line(first);
                let prompt = self.prompt_re.as_ref().and_then(|re| re.find(&text));
                if alt && !prompt.as_ref().is_some_and(|p| p.as_str().contains('❯')) {
                    return None;
                }
                let offset = if marked { prompt.map_or(0, |p| char_len(p.as_str())) } else { char_len(prompt?.as_str()) };
                self.to_cell(Pos::new(first, offset), true)
            }
        };
        if start > cur {
            return None;
        }
        let mut end = Pos::new(last, self.cell_line_len(last)).max(cur);
        if end > cur && self.is_suggestion(cur, end) {
            end = cur;
        }
        Some(Input { start, end, first_line: first, last_line: last })
    }

    /// Whether `from..to` is a greyed-out autosuggestion (zsh-autosuggestions, fish): one dim,
    /// unsaturated color run that differs from the typed text before it. Moving right into it
    /// would accept it.
    fn is_suggestion(&self, from: Pos, to: Pos) -> bool {
        let style = |p: Pos| self.term.grid_ref(Self::point(p)).and_then(|r| r.style()).ok();
        let grey = |st: &libghostty_vt::style::Style| {
            st.faint
                || match st.fg_color {
                    StyleColor::Palette(i) => i.0 == 8,
                    StyleColor::Rgb(c) => {
                        let (mx, mn) = (c.r.max(c.g).max(c.b), c.r.min(c.g).min(c.b));
                        mx < 192 && mx - mn < 51
                    }
                    StyleColor::None => false,
                }
        };
        let Some(first) = style(from) else { return false };
        if !grey(&first) || from.col == 0 || style(Pos::new(from.line, from.col - 1)).is_some_and(|b| b.fg_color == first.fg_color && b.faint == first.faint) {
            return false;
        }
        let mut p = from;
        while p < to {
            if style(p).is_none_or(|st| st.fg_color != first.fg_color || st.faint != first.faint) && self.term.grid_ref(Self::point(p)).and_then(|r| r.cell()).and_then(|c| c.has_text()).unwrap_or(false) {
                return false;
            }
            p = if p.col + 1 >= self.cols as usize { Pos::new(p.line + 1, 0) } else { Pos::new(p.line, p.col + 1) };
        }
        true
    }

    pub fn defer_key(&mut self, key: &KeyChord) -> bool {
        if let Some(m) = &mut self.insert_move {
            m.queued.push(QueuedInput::Key(key.clone()));
            true
        } else {
            false
        }
    }

    fn move_step(&self, from: Pos, target: Pos) -> MoveStep {
        let rows = self.hard_breaks(from, target);
        if rows > 0 {
            return MoveStep::Rows(rows);
        }
        let (a, b) = ordered(from, target);
        let (n, batch) = self.cell_distance(a, b, true);
        if batch { MoveStep::Columns(n.max(1)) } else { MoveStep::Character }
    }

    fn send_step(&mut self, step: MoveStep, fwd: bool) {
        let arrow = if fwd { "right" } else { "left" };
        match step {
            MoveStep::Rows(n) => self.send_key(if fwd { "down" } else { "up" }, n),
            MoveStep::Columns(n) => self.send_key(arrow, n),
            MoveStep::Character => self.send_key(arrow, 1),
        }
    }

    fn step_reached(&self, step: MoveStep, from: Pos, target: Pos) -> bool {
        let cur = self.term_cursor();
        match step {
            MoveStep::Rows(_) => self.hard_breaks(cur, target) == 0,
            MoveStep::Columns(_) => cur == target,
            MoveStep::Character => cur != from,
        }
    }

    fn step_progressed(&self, step: MoveStep, from: Pos, target: Pos) -> bool {
        let cur = self.term_cursor();
        match step {
            MoveStep::Rows(n) => self.hard_breaks(cur, target) < n,
            _ if target > from => cur > from && cur <= target,
            _ => cur < from && cur >= target,
        }
    }

    fn drive_to(&mut self, target: Pos) -> bool {
        loop {
            let cur = self.term_cursor();
            if cur == target {
                return true;
            }
            if !self.input().is_some_and(|inp| (inp.start..=inp.end).contains(&target)) {
                return false;
            }
            let step = self.move_step(cur, target);
            self.send_step(step, target > cur);
            if matches!(step, MoveStep::Character) {
                self.wait_echo(cur);
            } else {
                self.wait_until(ECHO_TIMEOUT, |t| t.step_reached(step, cur, target));
            }
            if !self.step_progressed(step, cur, target) {
                return false;
            }
        }
    }

    fn poll_insert_move(&mut self, ed: &mut Editor) {
        let Some(mut m) = self.insert_move.take() else { return };
        if !self.input().is_some_and(|inp| (inp.start..=inp.end).contains(&m.target)) {
            ed.warn("Terminal prompt changed before moving into Insert");
            return;
        }
        let now = Instant::now();
        if let Some((from, step, deadline)) = m.step {
            let wake = if !self.step_reached(step, from, m.target) {
                deadline
            } else if matches!(step, MoveStep::Character) {
                (self.last_feed + Duration::from_millis(5)).min(deadline)
            } else {
                now
            };
            if now < wake {
                self.insert_move = Some(m);
                ed.ctx.request_repaint_after(wake - now);
                return;
            }
            if !self.step_progressed(step, from, m.target) {
                ed.warn("Terminal cursor did not reach the Insert position");
                return;
            }
        }
        let cur = self.term_cursor();
        if cur == m.target {
            if !m.queued.is_empty() && let Some(id) = ed.this_buffer() {
                m.ready = true;
                self.insert_move = Some(m);
                ed.defer(move |ed| {
                    let queued = ed.with_buffer_as::<Self, _>(id, |t, _| {
                        if t.insert_move.as_ref().is_some_and(|m| m.ready) {
                            t.insert_move.take().map(|m| m.queued)
                        } else {
                            None
                        }
                    }).flatten();
                    let Some(queued) = queued else { return };
                    let accepts_keys = ed.current_buffer() == id && ed.minibuffer.is_none() && !ed.sidebar.focused;
                    if !accepts_keys && queued.iter().any(|i| matches!(i, QueuedInput::Key(_))) {
                        ed.warn("Queued terminal keys were dropped because focus changed");
                    }
                    for input in queued {
                        match input {
                            QueuedInput::Bytes(bytes) => {
                                ed.with_buffer_as::<Self, _>(id, |t, _| t.send_input(&bytes));
                            }
                            QueuedInput::Key(key) if accepts_keys && ed.current_buffer() == id => ed.handle_chord(key),
                            QueuedInput::Key(_) => {}
                        }
                    }
                });
            }
        } else {
            let step = self.move_step(cur, m.target);
            self.send_step(step, m.target > cur);
            m.step = Some((cur, step, now + ECHO_TIMEOUT));
            self.insert_move = Some(m);
            ed.ctx.request_repaint_after(ECHO_TIMEOUT);
        }
    }

    /// The input's cells from its start, as (position, grapheme); wide characters' spacers left out.
    fn input_cells(&self, inp: &Input) -> Vec<(Pos, String)> {
        let mut cells = Vec::new();
        let mut buf = ['\0'; 16];
        let mut p = inp.start;
        while p < inp.end {
            if self.at_hard_break(p, inp.end.line) {
                cells.push((p, "\n".to_string()));
                p = Pos::new(p.line + 1, 0);
                continue;
            }
            if let Ok(r) = self.term.grid_ref(Self::point(p)) {
                let spacer = r.cell().and_then(|c| c.wide()).is_ok_and(|w| matches!(w, CellWide::SpacerTail | CellWide::SpacerHead));
                if !spacer {
                    let g = match r.graphemes(&mut buf).unwrap_or(0) {
                        0 => " ".to_string(),
                        n => buf[..n].iter().collect(),
                    };
                    cells.push((p, g));
                }
            }
            p = if p.col + 1 >= self.cols as usize { Pos::new(p.line + 1, 0) } else { Pos::new(p.line, p.col + 1) };
        }
        cells
    }

    fn text_cells(&self, inp: &Input) -> (Vec<(Pos, String)>, Pos) {
        let mut cells = self.input_cells(inp);
        let mut end = inp.end;
        while cells.last().is_some_and(|(_, g)| g == "\n") {
            end = cells.pop().map_or(end, |c| c.0);
        }
        (cells, end)
    }

    fn input_text(&self) -> Option<Vec<String>> {
        let inp = self.input()?;
        Some(self.text_cells(&inp).0.into_iter().map(|(_, g)| g).collect())
    }

    /// Note an edit of ours that turned the input from `before` into what it is now.
    fn record_edit(&mut self, before: Option<Vec<String>>) {
        let (Some(before), Some(after)) = (before, self.input_text()) else { return };
        if before == after {
            return;
        }
        self.redo_log.clear();
        if self.undo_open
            && let Some(last) = self.undo_log.last_mut()
            && last.1 == before
        {
            last.1 = after;
            return;
        }
        self.undo_log.push((before, after));
        if self.undo_log.len() > 100 {
            self.undo_log.remove(0);
        }
        self.undo_open = true;
    }

    /// Turn the input from `from` into `to`, editing only the part between their common prefix
    /// and suffix, and leave the copy cursor where the change starts. False when the input isn't `from`.
    fn retype_input(&mut self, from: &[String], to: &[String]) -> bool {
        let Some(inp) = self.input() else { return false };
        let (cells, end) = self.text_cells(&inp);
        if cells.iter().map(|(_, g)| g).ne(from.iter()) {
            return false;
        }
        let pre = from.iter().zip(to).take_while(|(a, b)| a == b).count();
        let suf = from[pre..].iter().rev().zip(to[pre..].iter().rev()).take_while(|(a, b)| a == b).count();
        let at = |i: usize| cells.get(i).map_or(end, |c| c.0);
        let (a, b) = (at(pre), at(from.len() - suf));
        let mid: String = to[pre..to.len() - suf].concat();
        if mid.contains('\n') && !self.supports_newlines() {
            return false;
        }
        if a < b {
            self.raw_delete(a, b);
        }
        if !mid.is_empty() {
            self.raw_insert(a, &mid);
        }
        self.cursor = self.to_text(a);
        true
    }

    fn viewport_top(&self) -> usize {
        self.term.scrollbar().map(|s| s.offset as usize).unwrap_or(0)
    }

    fn scroll_cursor_into_view(&mut self) {
        let top = self.viewport_top();
        let rows = self.rows as usize;
        let l = self.cursor.line;
        if l < top {
            self.term.scroll_viewport(ScrollViewport::Row(l));
        } else if l >= top + rows {
            self.term.scroll_viewport(ScrollViewport::Row(l + 1 - rows));
        }
    }
}

/// The executable name of process `pid`.
fn process_name(pid: i32) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let mut buf = [0u8; 256];
        let n = unsafe { nix::libc::proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::read_to_string(format!("/proc/{pid}/comm")).ok().map(|s| s.trim().to_string())
    }
}

/// Draw a cursor in cell `r`; a block repaints the character under it in the background color.
fn paint_cursor(painter: &egui::Painter, r: Rect, shape: CursorShape, color: Color32, ch: Option<char>, font: &FontId, bg: Color32) {
    match shape {
        CursorShape::Block => {
            painter.rect_filled(r, 1.0, color);
            if let Some(c) = ch {
                painter.text(r.left_top(), egui::Align2::LEFT_TOP, c, font.clone(), bg);
            }
        }
        CursorShape::Bar => {
            painter.rect_filled(Rect::from_min_size(r.min, egui::vec2(2.0, r.height())), 0.0, color);
        }
        CursorShape::Underline => {
            painter.rect_filled(Rect::from_min_max(egui::pos2(r.min.x, r.max.y - 2.0), r.max), 0.0, color);
        }
        CursorShape::Hollow => {
            painter.rect_stroke(r, 1.0, Stroke::new(1.0, color), egui::StrokeKind::Inside);
        }
    }
}

/// Map a chord to a libghostty key and its unshifted codepoint.
fn map_key(chord: &KeyChord) -> (GKey, char) {
    match &chord.key {
        Key::Named(n) => (
            match n.as_str() {
                "return" => GKey::Enter,
                "tab" => GKey::Tab,
                "backspace" => GKey::Backspace,
                "escape" => GKey::Escape,
                "space" => GKey::Space,
                "delete" => GKey::Delete,
                "insert" => GKey::Insert,
                "home" => GKey::Home,
                "end" => GKey::End,
                "pageup" => GKey::PageUp,
                "pagedown" => GKey::PageDown,
                "up" => GKey::ArrowUp,
                "down" => GKey::ArrowDown,
                "left" => GKey::ArrowLeft,
                "right" => GKey::ArrowRight,
                "f1" => GKey::F1,
                "f2" => GKey::F2,
                "f3" => GKey::F3,
                "f4" => GKey::F4,
                "f5" => GKey::F5,
                "f6" => GKey::F6,
                "f7" => GKey::F7,
                "f8" => GKey::F8,
                "f9" => GKey::F9,
                "f10" => GKey::F10,
                "f11" => GKey::F11,
                "f12" => GKey::F12,
                _ => GKey::Unidentified,
            },
            if n == "space" { ' ' } else { '\0' },
        ),
        Key::Char(c) => {
            let l = c.to_ascii_lowercase();
            let k = match l {
                'a' => GKey::A,
                'b' => GKey::B,
                'c' => GKey::C,
                'd' => GKey::D,
                'e' => GKey::E,
                'f' => GKey::F,
                'g' => GKey::G,
                'h' => GKey::H,
                'i' => GKey::I,
                'j' => GKey::J,
                'k' => GKey::K,
                'l' => GKey::L,
                'm' => GKey::M,
                'n' => GKey::N,
                'o' => GKey::O,
                'p' => GKey::P,
                'q' => GKey::Q,
                'r' => GKey::R,
                's' => GKey::S,
                't' => GKey::T,
                'u' => GKey::U,
                'v' => GKey::V,
                'w' => GKey::W,
                'x' => GKey::X,
                'y' => GKey::Y,
                'z' => GKey::Z,
                '0' => GKey::Digit0,
                '1' => GKey::Digit1,
                '2' => GKey::Digit2,
                '3' => GKey::Digit3,
                '4' => GKey::Digit4,
                '5' => GKey::Digit5,
                '6' => GKey::Digit6,
                '7' => GKey::Digit7,
                '8' => GKey::Digit8,
                '9' => GKey::Digit9,
                '-' => GKey::Minus,
                '=' => GKey::Equal,
                '[' => GKey::BracketLeft,
                ']' => GKey::BracketRight,
                '\\' => GKey::Backslash,
                ';' => GKey::Semicolon,
                '\'' => GKey::Quote,
                ',' => GKey::Comma,
                '.' => GKey::Period,
                '/' => GKey::Slash,
                '`' => GKey::Backquote,
                _ => GKey::Unidentified,
            };
            (k, if k == GKey::Unidentified { '\0' } else { l })
        }
    }
}

impl TerminalBuffer {
    /// Paint the screen into `rect`, its first cell at `origin`, `cell` big in `font` (a
    /// preview's smaller than the window's).
    #[allow(clippy::too_many_arguments)]
    fn paint(&mut self, ui: &mut egui::Ui, rect: Rect, origin: Pos2, cell: Vec2, font: FontId, focused: bool, ed: &mut Editor) {
        let theme = ed.theme.clone();
        // Theme colors become the terminal's defaults (apps can still override via OSC).
        if self.theme_gen != Some(ed.theme_generation) {
            self.theme_gen = Some(ed.theme_generation);
            let c = |c: egui::Color32| RgbColor { r: c.r(), g: c.g(), b: c.b() };
            if let Ok(mut pal) = self.term.default_color_palette() {
                for (i, a) in theme.ansi.iter().enumerate() {
                    pal.0[i] = c(*a);
                }
                let _ = self.term.set_default_color_palette(Some(pal));
            }
            let _ = self.term.set_default_fg_color(Some(c(theme.fg)));
            let _ = self.term.set_default_bg_color(Some(c(theme.bg_alt)));
            let _ = self.term.set_default_cursor_color(Some(c(theme.cursor)));
        }
        let painter = ui.painter_at(rect);
        // Vim's state picks the shape (bar in insert); full-screen apps keep the one they ask for.
        let vim_shape = if focused { ed.cursor_shape(ed.current_buffer()) } else { None };
        let alt = self.term.active_screen().is_ok_and(|s| s == Screen::Alternate);
        let top = self.viewport_top();
        // A mouse selection, inclusive for painting (whole lines reach the right edge).
        let mouse_lines = self.mouse_sel.get().is_some_and(|m| m.unit == SelUnit::Line);
        let mouse_paint = self.mouse_selection().map(|(a, b)| {
            let end = if mouse_lines { usize::MAX } else { self.to_cell(b, true).col.saturating_sub(1) };
            (self.to_cell(a, false), Pos::new(b.line, end))
        });
        // The copy-mode (vim visual) selection is a cell background, so its text stays readable.
        let lines = focused && crate::packages::vim::selection_kind(ed, ed.current_buffer()) == crate::text::SelectionKind::Lines;
        let sel = if self.copy_mode { self.anchor.map(|a| ordered(a, self.cursor)) } else { None };
        // Visual-line selects whole rows.
        let sel = sel.map(|(a, b)| {
            if lines {
                (Pos::new(a.line, 0), Pos::new(b.line, usize::MAX))
            } else {
                let end = self.to_cell(Pos::new(b.line, b.col.saturating_add(1)), true);
                (self.to_cell(a, false), Pos::new(b.line, end.col.saturating_sub(1)))
            }
        }).or(mouse_paint);
        let Ok(snapshot) = self.render.update(&self.term) else { return };
        let colors = snapshot.colors().ok();
        let default_bg = colors.as_ref().map(|c| rgb(c.background)).unwrap_or(theme.bg);
        let default_fg = colors.as_ref().map(|c| rgb(c.foreground)).unwrap_or(theme.fg);
        let bg = default_bg;
        painter.rect_filled(rect, 0.0, bg);
        let px = self.cell_px.load(Ordering::Relaxed);
        let image_grid = super::term_images::Grid { origin, cell, cell_px: (px >> 16, px & 0xffff), clip: rect };
        self.images.begin(&self.term);
        for layer in [libghostty_vt::kitty::graphics::Layer::BelowBg, libghostty_vt::kitty::graphics::Layer::BelowText] {
            self.images.paint(&self.term, layer, &painter, &image_grid);
        }
        let Ok(mut row_iter) = self.rows_it.update(&snapshot) else { return };
        let mut y = origin.y;
        let mut text = String::new();
        let mut line = top;
        let mut placeholders = Vec::new();
        let mut row_cells = Vec::new();
        // Text is painted after every cell background, so glyphs that overhang their cell
        // (icons, italics) aren't cut by the next cell's background.
        let mut glyphs: Vec<egui::Shape> = Vec::new();
        // Nerd Font icons wait for the end of their row: they may spread into a blank next cell.
        let mut icons: Vec<(usize, f32, char, Color32)> = Vec::new();
        let mut blank: Vec<bool> = Vec::new();
        let ppp = ui.ctx().pixels_per_point();
        while let Some(row) = row_iter.next() {
            row_cells.clear();
            icons.clear();
            blank.clear();
            let Ok(mut cell_iter) = self.cells_it.update(row) else { break };
            let mut x = origin.x;
            let mut col = 0;
            let mut job = LayoutJob::default();
            let mut run_start_x = x;
            let flush = |job: &mut LayoutJob, run_x: f32, glyphs: &mut Vec<egui::Shape>| {
                if !job.text.is_empty() {
                    let g = painter.layout_job(std::mem::take(job));
                    glyphs.push(egui::Shape::galley(egui::pos2(run_x, y), g, default_fg));
                }
            };
            while let Some(gc) = cell_iter.next() {
                let n = gc.graphemes_len().unwrap_or(0);
                let mut fg = gc.fg_color().ok().flatten().map(rgb).unwrap_or(default_fg);
                let mut cbg = gc.bg_color().ok().flatten().map(rgb);
                let mut bold = false;
                let mut italic = false;
                let mut underline = false;
                if gc.has_styling().unwrap_or(false) {
                    if let Ok(s) = gc.style() {
                        if s.inverse {
                            let b = cbg.unwrap_or(bg);
                            cbg = Some(fg);
                            fg = b;
                        }
                        if s.faint {
                            fg = fg.gamma_multiply(0.6);
                        }
                        bold = s.bold;
                        italic = s.italic;
                        underline = !matches!(s.underline, libghostty_vt::style::Underline::None);
                    }
                }
                let p = Pos::new(line, col);
                if gc.is_selected().unwrap_or(false) || sel.is_some_and(|(a, b)| a <= p && p <= b) {
                    cbg = Some(theme.selection);
                }
                if let Some(b) = cbg {
                    painter.rect_filled(Rect::from_min_size(egui::pos2(x, y), cell), 0.0, b);
                }
                if n > 0 {
                    let _ = gc.graphemes_utf8(&mut text);
                }
                blank.push(n == 0 || text.trim().is_empty());
                if n > 0 {
                    // Kitty image placeholders show part of an image instead of a glyph.
                    if text.starts_with(super::term_images::PLACEHOLDER) {
                        if let Ok(s) = gc.style()
                            && let Some(c) = super::term_images::PlaceholderCell::parse(col as u32, (line - top) as i32, &text, &s.fg_color, &s.underline_color)
                        {
                            row_cells.push(c);
                        }
                        flush(&mut job, run_start_x, &mut glyphs);
                        x += cell.x;
                        col += 1;
                        continue;
                    }
                    // Powerline separators, blocks and box lines are shapes filling the cell; icons
                    // are fitted later.
                    let mut chars = text.chars();
                    if let (Some(ch), None) = (chars.next(), chars.next()) {
                        let cell_rect = Rect::from_min_size(egui::pos2(x, y), cell);
                        if super::term_glyphs::powerline(ch, cell_rect, fg, &mut glyphs)
                            || super::term_glyphs::block_or_box(ch, cell_rect, ppp, fg, &mut glyphs)
                        {
                            flush(&mut job, run_start_x, &mut glyphs);
                            x += cell.x;
                            col += 1;
                            continue;
                        }
                        if super::term_glyphs::is_icon(ch) {
                            flush(&mut job, run_start_x, &mut glyphs);
                            icons.push((col, x, ch, fg));
                            x += cell.x;
                            col += 1;
                            continue;
                        }
                    }
                    let fmt = TextFormat {
                        font_id: font.clone(),
                        color: if bold { fg.gamma_multiply(1.0) } else { fg },
                        italics: italic,
                        underline: if underline { Stroke::new(1.0, fg) } else { Stroke::NONE },
                        ..Default::default()
                    };
                    if text.is_ascii() && text.len() == 1 {
                        if job.text.is_empty() {
                            run_start_x = x;
                        }
                        job.append(&text, 0.0, fmt);
                    } else {
                        // Wide or complex graphemes are placed at their exact cell.
                        flush(&mut job, run_start_x, &mut glyphs);
                        let mut single = LayoutJob::default();
                        single.append(&text, 0.0, fmt);
                        glyphs.push(egui::Shape::galley(egui::pos2(x, y), painter.layout_job(single), fg));
                    }
                    if bold {
                        // Fake bold: a second pass offset by a fraction of a pixel.
                    }
                } else {
                    flush(&mut job, run_start_x, &mut glyphs);
                }
                x += cell.x;
                col += 1;
            }
            flush(&mut job, run_start_x, &mut glyphs);
            for &(c, ix, ch, color) in &icons {
                let cells = if blank.get(c + 1).copied().unwrap_or(false) { 2 } else { 1 };
                if !super::term_glyphs::icon(ui.ctx(), ch, egui::pos2(ix, y), cell, cells, color, &mut glyphs) {
                    let g = painter.layout_no_wrap(ch.to_string(), font.clone(), color);
                    glyphs.push(egui::Shape::galley(egui::pos2(ix, y), g, color));
                }
            }
            placeholders.extend(super::term_images::runs(&row_cells));
            y += cell.y;
            line += 1;
        }

        painter.extend(glyphs);
        self.images.paint_virtual(&self.term, &placeholders, &painter, &image_grid);
        self.images.paint(&self.term, libghostty_vt::kitty::graphics::Layer::AboveText, &painter, &image_grid);

        // Terminal cursor (hidden in copy mode), painted after the snapshot is released.
        let mut live = None;
        if !self.copy_mode {
            if let Ok(c) = snapshot.cursor() {
                if c.visible {
                    if let Some(vp) = c.viewport {
                        let r = Rect::from_min_size(origin + egui::vec2(vp.x as f32 * cell.x, vp.y as f32 * cell.y), cell);
                        let color = colors.as_ref().and_then(|c| c.cursor).map(rgb).unwrap_or(theme.cursor);
                        let program = match c.visual_style {
                            CursorVisualStyle::Bar => CursorShape::Bar,
                            CursorVisualStyle::Underline => CursorShape::Underline,
                            CursorVisualStyle::BlockHollow => CursorShape::Hollow,
                            _ => CursorShape::Block,
                        };
                        let shape = match vim_shape {
                            _ if !focused => CursorShape::Hollow,
                            Some(s) if !alt => s,
                            _ => program,
                        };
                        live = Some((r, shape, color, Pos::new(top + vp.y as usize, vp.x as usize)));
                    }
                }
            }
        }
        let _ = snapshot.clean();
        let cursor_char = |p: Pos| self.char_at(p).filter(|c| !c.is_whitespace() && *c != '\n');
        if let Some((r, shape, color, p)) = live {
            paint_cursor(&painter, r, shape, color, cursor_char(self.to_text(p)), &font, default_bg);
        }

        // Copy-mode cursor.
        if self.copy_mode {
            if self.cursor.line >= top && self.cursor.line < top + self.rows as usize {
                let col = self.to_cell(self.cursor, false).col;
                let r = Rect::from_min_size(
                    origin + egui::vec2(col as f32 * cell.x, (self.cursor.line - top) as f32 * cell.y),
                    cell,
                );
                let shape = if focused { vim_shape.unwrap_or(CursorShape::Block) } else { CursorShape::Hollow };
                paint_cursor(&painter, r, shape, theme.cursor, cursor_char(self.cursor), &font, default_bg);
            }
            painter.text(rect.right_top() + egui::vec2(-10.0, 6.0), egui::Align2::RIGHT_TOP, "COPY", FontId::monospace(10.0), theme.yellow);
        }
        if self.exited {
            painter.text(rect.center_bottom() - egui::vec2(0.0, 18.0), egui::Align2::CENTER_CENTER, "[process exited]", theme.mono(), theme.fg_dim);
        }
    }

    /// Paint the screen as it is, scaled down to fit `rect` if it must be (to a point, then
    /// its bottom rows), without resizing the terminal. `scroll` moves into the scrollback.
    fn paint_preview(&mut self, ui: &mut egui::Ui, rect: Rect, args: PreviewArgs, ed: &mut Editor) {
        let size = ed.theme.mono_size;
        let measure = |ui: &mut egui::Ui, font: &FontId| ui.fonts_mut(|f| (f.glyph_width(font, 'M'), f.row_height(font)));
        let (cw, ch) = measure(ui, &FontId::monospace(size));
        let (cols, rows) = (self.cols.max(2) as f32, self.rows.max(2) as f32);
        // The rows in use: a full-screen program's all of them, a shell's up to its cursor (a
        // cleared screen's output is at its top, a busy one's at its bottom).
        let alt = self.term.active_screen().is_ok_and(|s| s == Screen::Alternate);
        let used = if alt { rows } else { (self.term.cursor_y().unwrap_or(0) as f32 + 2.0).min(rows) };
        let room = rect.size() - Vec2::splat(2.0 * PAD);
        // A full-screen program keeps its shape (scaled to fit); a shell's lines are cut at the
        // pane's edge rather than shrunk to nothing.
        let fit_w = if alt { room.x / (cols * cw.max(1.0)) } else { 1.0 };
        let scale = fit_w.min(room.y / (used * ch.max(1.0))).clamp(0.6, 1.0);
        let font = FontId::monospace((size * scale).max(6.0));
        let (cw, ch) = measure(ui, &font);
        let cell = Vec2::new(cw.max(1.0), ch.max(1.0));
        // Too tall even so: the rows above the cursor's go.
        let over = (used * cell.y - room.y).max(0.0);
        let origin = rect.min + Vec2::splat(PAD) - Vec2::new(0.0, over);
        if args.fresh {
            self.preview_scroll = 0;
        }
        self.preview_scroll += (args.scroll / cell.y).round() as isize;
        // Into the scrollback and back again, so its windows keep their place.
        let top = self.viewport_top();
        if self.preview_scroll != 0 {
            self.term.scroll_viewport(ScrollViewport::Delta(self.preview_scroll));
            // As far as it went (the scrollback has an end).
            self.preview_scroll = self.viewport_top() as isize - top as isize;
        }
        self.paint(ui, rect, origin, cell, font, false, ed);
        if self.viewport_top() != top {
            self.term.scroll_viewport(ScrollViewport::Row(top));
        }
    }
}

impl Buffer for TerminalBuffer {
    fn kind(&self) -> &str {
        "terminal"
    }

    fn poll(&mut self, ed: &mut Editor) {
        let mut got = false;
        while let Ok(msg) = self.rx.try_recv() {
            got |= self.take(msg);
        }
        if self.exit_seen && !self.exited {
            self.exited = true;
            if let Io::Pty { child, .. } = &self.io {
                let pid = *child;
                std::thread::spawn(move || {
                    let _ = nix::sys::wait::waitpid(pid, None);
                });
            }
            ed.run_hook("terminal-exited", &serde_json::Value::Null);
        }
        if let Io::Node(l) = &mut self.io
            && let Some(name) = l.name()
        {
            l.info = crate::terminals::info(ed, &l.machine, &name);
        }
        if got {
            if let Ok(t) = self.term.title() {
                self.title = t.to_string();
            }
        }
        if self.fg_checked.is_none_or(|t| t.elapsed() > Duration::from_millis(400)) {
            self.sample_foreground(ed);
        }
        self.poll_insert_move(ed);
    }

    fn preview(&mut self, ui: &mut egui::Ui, rect: Rect, args: PreviewArgs, ed: &mut Editor) {
        self.paint_preview(ui, rect, args, ed);
    }

    fn ui(&mut self, ui: &mut egui::Ui, rect: Rect, focused: bool, ed: &mut Editor) {
        let theme = ed.theme.clone();
        let font = FontId::monospace(theme.mono_size);
        let (cw, ch) = ui.fonts_mut(|f| (f.glyph_width(&font, 'M'), f.row_height(&font)));
        self.cell = Vec2::new(cw.max(1.0), ch.max(1.0));
        let cols = (((rect.width() - 2.0 * PAD) / self.cell.x).floor() as u16).max(2);
        let rows = (((rect.height() - 2.0 * PAD) / self.cell.y).floor() as u16).max(2);
        let ppp = ui.ctx().pixels_per_point();
        let px = (((self.cell.x * ppp).round() as u32) << 16) | (self.cell.y * ppp).round() as u32;
        // Font size changes resize cells without changing the grid: images need the new size.
        if (cols, rows) != (self.cols, self.rows) || px != self.cell_px.load(Ordering::Relaxed) {
            if (cols, rows) != (self.cols, self.rows) && self.insert_move.take().is_some() {
                ed.warn("Terminal resized before moving into Insert");
            }
            self.cols = cols;
            self.rows = rows;
            self.cell_px.store(px, Ordering::Relaxed);
            let _ = self.term.resize(cols, rows, px >> 16, px & 0xffff);
            self.grid.store(((cols as u32) << 16) | rows as u32, Ordering::Relaxed);
            let cell = self.cell;
            match &mut self.io {
                Io::Pty { master, .. } => {
                    let ws = nix::pty::Winsize {
                        ws_row: rows,
                        ws_col: cols,
                        ws_xpixel: (cols as f32 * cell.x * ppp) as u16,
                        ws_ypixel: (rows as f32 * cell.y * ppp) as u16,
                    };
                    unsafe {
                        nix::libc::ioctl(master.as_raw_fd(), nix::libc::TIOCSWINSZ, &ws);
                    }
                }
                Io::Node(l) => l.resize(cols, rows),
            }
            self.invalidate_rows(true);
        }

        // Mouse wheel scrolls the scrollback (or is sent to apps that track the mouse).
        let resp = ui.interact(rect, ui.scope_id().with(("term", rect.min.x as i32, rect.min.y as i32)), egui::Sense::click_and_drag());
        self.origin = rect.min + Vec2::splat(PAD);
        self.mouse_select(ui, &resp, rect);
        if resp.hovered() {
            let dy = ui.input(|i| i.smooth_scroll_delta.y);
            if dy.abs() > 0.5 {
                let lines = (-dy / self.cell.y).round() as isize;
                if self.term.is_mouse_tracking().unwrap_or(false) && !self.copy_mode {
                    let seq: &[u8] = if lines < 0 { b"\x1b[A" } else { b"\x1b[B" };
                    if self.term.mode(Mode::new(1007, libghostty_vt::terminal::ModeKind::Dec)).unwrap_or(false) {
                        for _ in 0..lines.unsigned_abs().min(10) {
                            self.write(seq);
                        }
                    }
                } else if lines != 0 {
                    self.term.scroll_viewport(ScrollViewport::Delta(lines));
                }
            }
        }

        let origin = rect.min + Vec2::splat(PAD);
        self.origin = origin;
        self.paint(ui, rect, origin, self.cell, font, focused, ed);
    }

    fn handle_key(&mut self, chord: &KeyChord, ed: &mut Editor) -> bool {
        if self.exited {
            return false;
        }
        if self.copy_mode {
            if chord.is("escape") || chord.key == Key::Char('q') {
                self.exit_copy_mode(&ed.ctx);
            }
            return true;
        }
        let ok = self.encode(chord, None);
        self.flush_input();
        if ok {
            self.term.scroll_viewport(ScrollViewport::Bottom);
        }
        ok
    }

    fn handle_text(&mut self, text: &str, _ed: &mut Editor) -> bool {
        if self.exited {
            return false;
        }
        self.send_text(text);
        true
    }

    fn handle_paste(&mut self, text: &str, ed: &mut Editor) -> bool {
        if self.copy_mode && !self.supports_newlines() && text.contains(['\n', '\r']) {
            ed.message("Pasting multiple lines in copy mode requires bracketed paste");
        } else {
            self.paste(text);
        }
        true
    }

    fn surface(&mut self) -> Option<&mut dyn TextSurface> {
        Some(self)
    }

    fn modeline(&self) -> Modeline {
        let mut status = Vec::new();
        if let Ok(pwd) = self.term.pwd() {
            if !pwd.is_empty() {
                status.push(pwd.rsplit('/').next().unwrap_or(pwd).to_string());
            }
        }
        if let Io::Node(l) = &self.io {
            if l.machine != crate::remote::LOCAL {
                status.push(format!("on {}", l.machine));
            }
            if !l.online && !self.exited {
                status.push(if l.name().is_some() { "connecting…".into() } else { "starting…".into() });
            }
        }
        Modeline {
            title: self.title.clone(),
            status,
            busy: false,
            ..Default::default()
        }
    }

    /// Agents work while their output flows (or their title shows a spinner) and wait for
    /// the user when quiet; other programs work until they exit, unless they are full-screen.
    fn activity(&self) -> Activity {
        if self.exited {
            return Activity::new(ActivityState::Exited, "exited");
        }
        let Some(p) = self.fg.clone() else { return Activity::default() };
        let busy_title = self.busy_title_re.as_ref().is_some_and(|r| r.is_match(&self.title));
        let quiet = self.last_output.is_none_or(|t| t.elapsed().as_secs_f64() > self.quiet_after);
        let state = if self.fg_agent {
            if busy_title || !quiet { ActivityState::Working } else { ActivityState::Waiting }
        } else if self.alt_screen() {
            ActivityState::Idle
        } else {
            ActivityState::Working
        };
        Activity { state, detail: p.clone(), since: None, program: Some(p) }
    }

    fn title(&self) -> String {
        self.title.clone()
    }

    fn directory(&self) -> Option<std::path::PathBuf> {
        // The shell reports its directory via OSC 7 (file://host/path) when integrated.
        let pwd = self.term.pwd().ok().filter(|p| !p.is_empty()).map(|p| {
            url::Url::parse(p).ok().and_then(|u| u.to_file_path().ok()).unwrap_or_else(|| std::path::PathBuf::from(p))
        });
        Some(pwd.unwrap_or_else(|| self.cwd.clone()))
    }

    fn process_status(&self) -> ProcessStatus {
        if self.exited {
            return ProcessStatus::None;
        }
        match &self.io {
            // The terminal's foreground process group is the shell itself while it waits for input.
            Io::Pty { master, child, .. } => match nix::unistd::tcgetpgrp(master.as_ref()) {
                Ok(pg) if pg != *child => ProcessStatus::Running(process_name(pg.as_raw()).unwrap_or_else(|| format!("pid {pg}"))),
                _ => ProcessStatus::Idle,
            },
            // As its machine last said (empty at the prompt).
            Io::Node(l) => match l.info.as_ref().and_then(|i| i.foreground.first()) {
                Some(p) => ProcessStatus::Running(p.rsplit('/').next().unwrap_or(p).trim_start_matches('-').to_string()),
                None => ProcessStatus::Idle,
            },
        }
    }

    fn on_kill(&mut self, ed: &mut Editor) {
        match &self.io {
            Io::Pty { child, .. } if !self.exited => {
                let pid = *child;
                let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGHUP);
                std::thread::spawn(move || {
                    let _ = nix::sys::wait::waitpid(pid, None);
                });
            }
            // Quitting leaves it running there, to show again next time.
            Io::Node(l) if !self.exited => l.close(ed, !ed.quit_requested),
            _ => {}
        }
    }

    fn machine(&self) -> Option<String> {
        match &self.io {
            Io::Node(l) if l.machine != crate::remote::LOCAL => Some(l.machine.clone()),
            _ => None,
        }
    }

    fn outlives_window(&self) -> bool {
        matches!(self.io, Io::Node(_))
    }

    impl_any!();
}

impl TextSurface for TerminalBuffer {
    fn line_count(&self) -> usize {
        self.term.total_rows().unwrap_or(0).max(1)
    }
    fn line(&self, i: usize) -> String {
        let len = self.line_len(i);
        self.with_row(i, |row| {
            let mut text = row.text.clone();
            text.extend(std::iter::repeat_n(' ', len.saturating_sub(row.len)));
            text
        })
    }
    fn line_len(&self, i: usize) -> usize {
        let cur = self.term_cursor();
        self.with_row(i, |row| {
            if i == cur.line && !self.exited { row.len.max(row.to_text(cur.col)) } else { row.len }
        })
    }
    fn text_range(&self, from: Pos, to: Pos) -> String {
        let (a, b) = ordered(from, to);
        if a == b {
            return String::new();
        }
        surface_text_range(self, self.to_text(self.to_cell(a, false)), self.to_text(self.to_cell(b, true)))
    }
    fn cursor(&self) -> Pos {
        if self.copy_mode { self.cursor } else { self.to_text(self.term_cursor()) }
    }
    fn set_cursor(&mut self, p: Pos) {
        self.enter_copy_mode();
        let p = self.clamp(p);
        let base = self.to_text(self.to_cell(p, false));
        let mut p = if base < p && self.cursor.line == p.line && p > self.cursor {
            self.to_text(self.to_cell(p, true))
        } else {
            base
        };
        // On the input line the prompt is not text: `0`, `h` and `b` stop where input starts.
        if let Some(inp) = self.input()
            && p.line >= inp.first_line
        {
            p = p.max(self.to_text(inp.start));
        }
        self.cursor = p;
        self.scroll_cursor_into_view();
    }
    fn anchor(&self) -> Option<Pos> {
        self.anchor
    }
    /// The mouse selection when there is one, else copy mode's.
    fn selection(&self) -> Option<(Pos, Pos)> {
        self.mouse_selection().or_else(|| self.anchor.map(|a| ordered(a, self.cursor())))
    }
    fn set_anchor(&mut self, a: Option<Pos>) {
        if a.is_some() {
            self.enter_copy_mode();
        }
        self.anchor = a;
    }
    fn visible_lines(&self) -> Range<usize> {
        let top = self.viewport_top();
        top..top + self.rows as usize
    }
    fn screen_rect(&self, p: Pos) -> Option<Rect> {
        let top = self.viewport_top();
        if p.line < top || p.line >= top + self.rows as usize {
            return None;
        }
        let a = self.to_cell(p, false).col;
        let b = self.to_cell(Pos::new(p.line, p.col + 1), true).col;
        Some(Rect::from_min_size(
            self.origin + egui::vec2(a as f32 * self.cell.x, (p.line - top) as f32 * self.cell.y),
            Vec2::new(self.cell.x * (b - a).max(1) as f32, self.cell.y),
        ))
    }
    fn reveal_cursor(&mut self) {
        self.scroll_cursor_into_view();
    }
    /// The live input line is editable; so is the end of the line above it, so linewise
    /// operators whose range starts at the previous newline still reach the input.
    fn editable_at(&self, p: Pos) -> bool {
        self.input().is_some_and(|i| (i.first_line..=i.last_line).contains(&p.line) || (p.line + 1 == i.first_line && p.col >= self.line_len(p.line)))
    }
    fn text_start(&self, line: usize) -> usize {
        self.input().filter(|i| i.start.line == line).map_or(0, |i| self.to_text(i.start).col)
    }
    fn supports_newlines(&self) -> bool {
        self.term.mode(Mode::BRACKETED_PASTE).unwrap_or(false)
    }
    fn insert(&mut self, at: Pos, text: &str) -> Pos {
        let before = self.input_text();
        let p = self.raw_insert(self.to_cell(at, false), text);
        self.record_edit(before);
        self.to_text(p)
    }
    fn delete(&mut self, from: Pos, to: Pos) -> String {
        let before = self.input_text();
        let (a, b) = ordered(from, to);
        if a == b {
            return String::new();
        }
        let t = self.raw_delete(self.to_cell(a, false), self.to_cell(b, true));
        self.record_edit(before);
        t
    }
    fn undo_boundary(&mut self) {
        self.undo_open = false;
    }
    /// Our own edits are undone by retyping the line as it was; anything else (text typed in
    /// insert state went to the program as keys) with the line editor's undo, C-_ (readline, zle,
    /// Claude Code).
    fn undo(&mut self) -> bool {
        if self.copy_mode && !self.editable_at(self.cursor) {
            return false;
        }
        let Some(cur) = self.input_text() else { return false };
        self.undo_open = false;
        if let Some((before, after)) = self.undo_log.pop() {
            if after == cur && self.retype_input(&after, &before) {
                self.redo_log.push((before, after));
                return true;
            }
            self.undo_log.clear();
        }
        self.write(b"\x1f");
        let seen = self.output_gen;
        if self.wait_until(ECHO_TIMEOUT, |t| t.output_gen != seen) {
            self.wait_until(Duration::from_millis(30), |_| false);
        }
        self.cursor = self.to_text(self.term_cursor());
        true
    }
    fn redo(&mut self) -> bool {
        if self.copy_mode && !self.editable_at(self.cursor) {
            return false;
        }
        let Some(cur) = self.input_text() else { return false };
        self.undo_open = false;
        match self.redo_log.pop() {
            Some((before, after)) if before == cur && self.retype_input(&before, &after) => {
                self.undo_log.push((before, after));
                true
            }
            _ => {
                self.redo_log.clear();
                false
            }
        }
    }
}

impl TerminalBuffer {
    fn raw_insert(&mut self, at: Pos, text: &str) -> Pos {
        let bracketed = self.supports_newlines();
        if text.contains(['\n', '\r']) && !bracketed {
            return at;
        }
        let Some(inp) = self.input() else { return at };
        let at = at.clamp(inp.start, inp.end);
        if !text.is_empty() && self.drive_to(at) {
            let before = self.term_cursor();
            if bracketed {
                self.write(&self.paste_bytes(text));
            } else {
                for c in text.chars() {
                    self.encode(&KeyChord::ch(c), Some(c.to_string()));
                }
                self.flush();
            }
            let cols = self.cols as usize;
            let expect = (text.is_ascii() && !text.contains('\n')).then(|| {
                let i = before.line * cols + before.col + text.len();
                Pos::new(i / cols, i % cols)
            });
            self.wait_until(ECHO_TIMEOUT, |t| expect.map_or(t.term_cursor() != before, |e| t.term_cursor() == e));
        }
        let cursor = self.term_cursor();
        self.cursor = self.to_text(cursor);
        cursor
    }
    fn forward_delete(&mut self, a: Pos, b: Pos) {
        let Some(inp) = self.input() else { return };
        let cells = self.input_cells(&inp);
        let n = cells.iter().filter(|(p, _)| (a..b).contains(p)).count();
        let mut rest: Vec<String> = cells.into_iter().filter(|(p, _)| !(a..b).contains(p)).map(|(_, g)| g).collect();
        while rest.last().is_some_and(|g| g == "\n") {
            rest.pop();
        }
        if self.drive_to(a) {
            self.send_key("delete", n);
            self.wait_until(ECHO_TIMEOUT, |t| t.input_text().as_ref() == Some(&rest));
        }
    }
    fn raw_delete(&mut self, from: Pos, to: Pos) -> String {
        let Some(inp) = self.input() else { return String::new() };
        let (a, b) = ordered(from, to);
        let (a, b) = (a.clamp(inp.start, inp.end), b.clamp(inp.start, inp.end));
        let text = if a < b { surface_text_range(self, self.to_text(a), self.to_text(b)) } else { String::new() };
        if a < b && self.drive_to(b) {
            // Backspace from the end, stopping on the echoed cursor rather than a key count:
            // one backspace may remove a whole grapheme. A line at a time: zsh's vi keymap
            // won't backspace over a newline, which is then deleted forward.
            loop {
                let cur = self.term_cursor();
                if cur <= a || self.input().is_none() {
                    break;
                }
                let line_start = self.line_start(cur).max(a);
                if line_start < cur {
                    let (n, ascii) = self.cell_distance(line_start, cur, false);
                    self.send_key("backspace", if ascii { n } else { 1 });
                    if ascii {
                        self.wait_until(ECHO_TIMEOUT, |t| t.term_cursor() <= line_start);
                    } else {
                        self.wait_echo(cur);
                    }
                } else {
                    let seen = self.output_gen;
                    self.send_key("backspace", 1);
                    if self.wait_until(ECHO_TIMEOUT, |t| t.output_gen != seen) {
                        self.settle();
                    }
                    if self.term_cursor() >= cur {
                        self.forward_delete(a, cur);
                        break;
                    }
                }
                if self.term_cursor() >= cur {
                    break;
                }
            }
        }
        self.cursor = self.to_text(self.term_cursor());
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_include_paths_and_urls() {
        let l = "ls /tmp/x-y.txt (https://a.b/c?d=1) end";
        assert_eq!(word_at(l, 5), (3, 15));
        assert_eq!(word_at(l, 20), (17, 34));
        assert_eq!(word_at(l, 2), (2, 3));
        assert_eq!(word_at(l, 99), (99, 99));
    }
}
