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

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, Pos2, Rect, Stroke, Vec2};
use libghostty_vt::focus;
use libghostty_vt::key::{self, Key as GKey};
use libghostty_vt::mouse as gmouse;
use libghostty_vt::render::{CellIterator, CursorVisualStyle, Dirty, RenderState, RowId, RowIterator};
use libghostty_vt::screen::{CellSemanticContent, CellWide, RowSemanticPrompt, Screen};
use libghostty_vt::style::{RgbColor, StyleColor, Underline};
use libghostty_vt::terminal::{
    ClipboardWriteError, ColorScheme, ConformanceLevel, DeviceAttributeFeature, DeviceAttributes, DeviceType, Mode, Point, PointCoordinate, PrimaryDeviceAttributes, ScrollViewport,
    SecondaryDeviceAttributes, Terminal, TertiaryDeviceAttributes,
};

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
/// Safety cap on DEC 2026 synchronized output holds so a misbehaving program never freezes output.
const SYNC_OUTPUT_TIMEOUT: Duration = Duration::from_millis(100);
/// Pause after which leftover fractional scroll delta resets so the next scroll starts fresh.
const SCROLL_ACCUM_RESET: Duration = Duration::from_millis(150);
const MAX_WHEEL_STEPS: usize = 16;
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
    mouse_enc: gmouse::Encoder<'static>,
    mouse_ev: gmouse::Event<'static>,
    io: Io,
    sink: Sink,
    rx: mpsc::Receiver<PtyMsg>,
    grid: Arc<AtomicU32>,
    /// A cell's size in pixels as programs are told (CSI 16 t; image sizes), width << 16 | height.
    cell_px: Arc<AtomicU32>,
    /// Shared with the `on_color_scheme` callback (CSI ? 996 n).
    dark_theme: Arc<AtomicBool>,
    /// Shared with the `on_clipboard_write` callback (OSC 52 / 5522).
    clipboard_write_allowed: Arc<AtomicBool>,
    /// DEC 2026 synchronized output hold state, updated by `on_render_hold`.
    render_held: Rc<Cell<bool>>,
    render_hold_since: Rc<Cell<Option<Instant>>>,
    /// Desktop notifications queued by OSC 9 / OSC 777 and delivered in `poll`.
    pending_notifications: Rc<RefCell<Vec<(String, String)>>>,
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
    /// Whether the pointer press that is down started a local selection here.
    selecting: bool,
    /// Mouse button currently pressed while forwarding mouse reporting to the program.
    mouse_button_down: Option<gmouse::Button>,
    /// Last configured mouse encoder options (avoids resetting `last_cell` dedup state on every event).
    mouse_enc_cfg: Option<(gmouse::TrackingMode, gmouse::Format, gmouse::EncoderSize)>,
    /// Fractional scroll accumulator (lines/events), preserving small trackpad deltas.
    scroll_accum: Vec2,
    last_scroll_at: Option<Instant>,
    /// Last reported focus state for DEC mode 1004 (focus events).
    was_focused: bool,
    /// Row text, filled on demand. Rows that scrolled off stay valid as output arrives.
    row_cache: RefCell<Vec<Option<RowText>>>,
    /// Scrollback length when `row_cache` was last invalidated.
    cached_scrollback: usize,
    /// Per-row shaped render cache keyed by libghostty's `RowId`.
    render_cache_key: Option<RenderCacheKey>,
    render_rows: HashMap<RowId, CachedRow>,
    cached_frame: CachedFrame,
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

#[derive(Clone, Copy, PartialEq, Eq)]
struct RenderCacheKey {
    cols: u16,
    rows: u16,
    font_size_bits: u32,
    bold_weight_bits: u32,
    font_epoch: u64,
    cell_x_bits: u32,
    cell_y_bits: u32,
    ppp_bits: u32,
    default_bg: Color32,
    default_fg: Color32,
    palette_hash: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DecoKind {
    UnderlineSingle,
    UnderlineDouble,
    UnderlineCurly,
    UnderlineDotted,
    UnderlineDashed,
    Overline,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RunStyle {
    fg: Color32,
    bold: bool,
    italic: bool,
    strikethrough: bool,
}

#[derive(Default)]
struct CachedRow {
    /// Merged horizontal cell background runs: (start_col, col_count, color).
    bgs: Vec<(u16, u16, Color32)>,
    /// Shaped text runs: (x_offset_from_origin, galley, fallback_color).
    galleys: Vec<(f32, Arc<egui::Galley>, Color32)>,
    /// Powerline / box-drawing / block chars: (col, ch, color).
    geom: Vec<(u16, char, Color32)>,
    /// Nerd Font icons: (col, ch, cell_span, color).
    icons: Vec<(u16, char, u8, Color32)>,
    /// Extra decorations (colored/styled underlines, overlines): (start_col, col_count, kind, color).
    decorations: Vec<(u16, u16, DecoKind, Color32)>,
    /// Kitty virtual image placeholder cells (col-based; viewport y filled when painting).
    placeholders: Vec<super::term_images::PlaceholderCell>,
}

#[derive(Default)]
struct CachedFrame {
    rows: Vec<RowId>,
    bg: Color32,
    fg: Color32,
    cursor_color: Option<Color32>,
    /// Visible terminal cursor inside the viewport: (col, row, visual_style).
    cursor: Option<(u16, u16, CursorShape)>,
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
        .filter(|(k, _)| !matches!(k.as_str(), "TERM" | "COLORTERM" | "TERM_PROGRAM" | "TERM_PROGRAM_VERSION"))
        .filter_map(|(k, v)| std::ffi::CString::new(format!("{k}={v}")).ok())
        .collect();
    env.push(std::ffi::CString::new(format!("TERM={TERM}"))?);
    env.push(std::ffi::CString::new("COLORTERM=truecolor")?);
    env.push(std::ffi::CString::new("TERM_PROGRAM=serpis")?);
    env.push(std::ffi::CString::new(concat!("TERM_PROGRAM_VERSION=", env!("CARGO_PKG_VERSION")))?);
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
        let dark_theme = Arc::new(AtomicBool::new(ed.theme.dark));
        let clipboard_write_allowed = Arc::new(AtomicBool::new(ed.var("terminal-clipboard-write").and_then(serde_json::Value::as_bool).unwrap_or(true)));
        let render_held = Rc::new(Cell::new(false));
        let render_hold_since = Rc::new(Cell::new(None));
        let pending_notifications = Rc::new(RefCell::new(Vec::new()));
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
            let dark = dark_theme.clone();
            let cb_ok = clipboard_write_allowed.clone();
            let held = render_held.clone();
            let held_since = render_hold_since.clone();
            let notifs = pending_notifications.clone();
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
                .on_xtversion(|_t| Some(concat!("serpis ", env!("CARGO_PKG_VERSION"))))
                .map_err(|e| anyhow::anyhow!("{e:?}"))?
                .on_device_attributes(|_t| Some(device_attributes()))
                .map_err(|e| anyhow::anyhow!("{e:?}"))?
                .on_color_scheme(move |_t| Some(if dark.load(Ordering::Relaxed) { ColorScheme::Dark } else { ColorScheme::Light }))
                .map_err(|e| anyhow::anyhow!("{e:?}"))?
                .on_clipboard_write(move |_t, req| {
                    if !cb_ok.load(Ordering::Relaxed) {
                        req.reply(Err(ClipboardWriteError::Denied), false);
                        return;
                    }
                    let mut wrote = false;
                    let mut any = false;
                    for c in req.contents() {
                        any = true;
                        if c.mime.starts_with("text/plain") {
                            if let Ok(s) = std::str::from_utf8(c.data) {
                                crate::clipboard::set(s);
                                wrote = true;
                                break;
                            }
                        }
                    }
                    if !any {
                        // Empty OSC 52 payload clears the clipboard.
                        crate::clipboard::set("");
                        wrote = true;
                    }
                    let res = if wrote { Ok(()) } else { Err(ClipboardWriteError::Unsupported) };
                    req.reply(res, true);
                })
                .map_err(|e| anyhow::anyhow!("{e:?}"))?
                .on_desktop_notification(move |_t, notif| {
                    let title = String::from_utf8_lossy(notif.title()).into_owned();
                    let body = String::from_utf8_lossy(notif.body()).into_owned();
                    if title.is_empty() && body.is_empty() {
                        return;
                    }
                    let mut q = notifs.borrow_mut();
                    if q.len() < 16 {
                        q.push((title, body));
                    }
                })
                .map_err(|e| anyhow::anyhow!("{e:?}"))?
                .on_render_hold(move |_t, is_held| {
                    held.set(is_held);
                    held_since.set(is_held.then(Instant::now));
                })
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        }
        Ok(TerminalBuffer {
            term,
            render: RenderState::new().map_err(|e| anyhow::anyhow!("{e:?}"))?,
            rows_it: RowIterator::new().map_err(|e| anyhow::anyhow!("{e:?}"))?,
            cells_it: CellIterator::new().map_err(|e| anyhow::anyhow!("{e:?}"))?,
            key_enc: key::Encoder::new().map_err(|e| anyhow::anyhow!("{e:?}"))?,
            key_ev: key::Event::new().map_err(|e| anyhow::anyhow!("{e:?}"))?,
            mouse_enc: gmouse::Encoder::new().map_err(|e| anyhow::anyhow!("{e:?}"))?,
            mouse_ev: gmouse::Event::new().map_err(|e| anyhow::anyhow!("{e:?}"))?,
            io,
            sink,
            rx,
            grid,
            cell_px,
            dark_theme,
            clipboard_write_allowed,
            render_held,
            render_hold_since,
            pending_notifications,
            images: Default::default(),
            cell: Vec2::new(8.0, 16.0),
            cols,
            rows,
            exited: false,
            copy_mode: false,
            mouse_sel: Cell::new(None),
            last_press: None,
            selecting: false,
            mouse_button_down: None,
            mouse_enc_cfg: None,
            scroll_accum: Vec2::ZERO,
            last_scroll_at: None,
            was_focused: false,
            cursor: Pos::ZERO,
            anchor: None,
            row_cache: RefCell::new(Vec::new()),
            cached_scrollback: 0,
            render_cache_key: None,
            render_rows: HashMap::new(),
            cached_frame: CachedFrame::default(),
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
        if !self.copy_mode && !self.term.viewport_active().unwrap_or(true) {
            self.term.scroll_viewport(ScrollViewport::Bottom);
        }
    }

    pub fn paste(&mut self, text: &str) {
        let data = self.paste_bytes(text);
        self.send_input(&data);
        if !self.copy_mode && !self.term.viewport_active().unwrap_or(true) {
            self.term.scroll_viewport(ScrollViewport::Bottom);
        }
    }

    fn paste_bytes(&self, text: &str) -> Vec<u8> {
        let bracketed = self.supports_newlines();
        let clean = text.replace("\r\n", "\r").replace('\n', "\r");
        let mut data = Vec::with_capacity(clean.len() + if bracketed { 12 } else { 0 });
        if bracketed {
            data.extend_from_slice(b"\x1b[200~");
            // Never let pasted text break out of bracketed paste mode.
            data.extend_from_slice(clean.replace("\x1b[201~", "").as_bytes());
            data.extend_from_slice(b"\x1b[201~");
        } else {
            data.extend_from_slice(clean.as_bytes());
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
        self.encode_action(chord, text, key::Action::Press)
    }

    fn encode_action(&mut self, chord: &KeyChord, text: Option<String>, action: key::Action) -> bool {
        let (k, ucp, shifted) = map_key(chord);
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
        let text = text.or_else(|| chord.printable().map(|c| c.to_string())).or_else(|| {
            // Pass the logical character for modified Char chords too so libghostty's
            // legacy ctrlSeq (C-_, C-^, C-?), fixterms (C-S-a), modifyOtherKeys and
            // alt-esc-prefix (M->, M-P) all see the character.
            if let Key::Char(c) = chord.key {
                return Some(c.to_string());
            }
            None
        });
        if shifted || text.as_ref().is_some_and(|t| t.chars().any(char::is_uppercase)) {
            mods |= key::Mods::SHIFT;
            if !chord.mods.ctrl && !chord.mods.meta {
                consumed |= key::Mods::SHIFT;
            }
        }
        let utf8 = text.as_deref();
        self.key_ev
            .set_action(action)
            .set_key(k)
            .set_mods(mods)
            .set_consumed_mods(consumed)
            .set_unshifted_codepoint(ucp)
            .set_utf8(utf8);
        let before = self.out.len();
        // libghostty's retry on a full buffer under-reserves and drops the key; leave room.
        self.out.reserve(64);
        let _ = self
            .key_enc
            .set_options_from_terminal(&self.term)
            .set_macos_option_as_alt(key::OptionAsAlt::True)
            .encode_to_vec(&self.key_ev, &mut self.out);
        if self.out.len() == before && !chord.mods.ctrl && !chord.mods.meta {
            if let Some(t) = utf8 {
                self.out.extend_from_slice(t.as_bytes());
            }
        }
        true
    }

    /// Forward a key release when the program asked for Kitty keyboard event reporting.
    pub fn handle_key_release(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
        if self.exited || self.copy_mode {
            return;
        }
        let flags = self.term.kitty_keyboard_flags().unwrap_or(key::KittyKeyFlags::DISABLED);
        if !flags.contains(key::KittyKeyFlags::REPORT_EVENTS) {
            return;
        }
        let Some((k, ucp)) = map_egui_key(key) else { return };
        let mut mods = key::Mods::empty();
        if modifiers.ctrl {
            mods |= key::Mods::CTRL;
        }
        if modifiers.alt {
            mods |= key::Mods::ALT;
        }
        if modifiers.shift {
            mods |= key::Mods::SHIFT;
        }
        if cfg!(target_os = "macos") && modifiers.mac_cmd {
            mods |= key::Mods::SUPER;
        }
        self.key_ev
            .set_action(key::Action::Release)
            .set_key(k)
            .set_mods(mods)
            .set_consumed_mods(key::Mods::empty())
            .set_unshifted_codepoint(ucp)
            .set_utf8(None::<&str>);
        let before = self.out.len();
        self.out.reserve(64);
        let _ = self
            .key_enc
            .set_options_from_terminal(&self.term)
            .set_macos_option_as_alt(key::OptionAsAlt::True)
            .encode_to_vec(&self.key_ev, &mut self.out);
        if self.out.len() > before {
            let out = std::mem::take(&mut self.out);
            self.sink.write(&out);
        }
    }

    /// Note the foreground program and re-read the activity settings.
    fn sample_foreground(&mut self, ed: &Editor) {
        self.fg_checked = Some(Instant::now());
        let (mut fg, mut agent) = match self.process_status() {
            ProcessStatus::Running(p) => {
                let is_agent = crate::sidebar::is_agent_program(ed, &p);
                (Some(p), is_agent)
            }
            _ => (None, false),
        };
        // Local PTYs: inspect the foreground group's argv when its binary name isn't in
        // `agent-programs` (handles `node .../claude-code/cli.js` and versioned symlinks).
        if !agent
            && let Some(ref name) = fg
            && let Io::Pty { master, child, .. } = &self.io
            && let Ok(pg) = nix::unistd::tcgetpgrp(master.as_ref())
            && pg != *child
            && let Some(matched) = match_agent_process(ed, pg.as_raw(), name)
        {
            fg = Some(matched);
            agent = true;
        }
        self.fg = fg;
        self.fg_agent = agent;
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

    /// Whether the foreground program owns ESC in `terminal-escape = "auto"` mode: full-screen
    /// programs on the alternate screen, coding agents (Claude Code, agy, ... even on the main
    /// screen), and interactive TUIs using mouse tracking or the Kitty keyboard protocol.
    pub fn program_owns_escape(&self) -> bool {
        self.alt_screen()
            || self.fg_agent
            || self.term.is_mouse_tracking().unwrap_or(false)
            || (self.fg.is_some() && self.term.kitty_keyboard_flags().is_ok_and(|f| !f.is_empty()))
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

    fn mouse_cell_px(&self) -> (u32, u32) {
        let px = self.cell_px.load(Ordering::Relaxed);
        ((px >> 16).max(1), (px & 0xffff).max(1))
    }

    fn mouse_encoder_size(&self) -> gmouse::EncoderSize {
        let (cw, ch) = self.mouse_cell_px();
        gmouse::EncoderSize {
            screen_width: (self.cols as u32).saturating_mul(cw),
            screen_height: (self.rows as u32).saturating_mul(ch),
            cell_width: cw,
            cell_height: ch,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        }
    }

    /// Convert a screen point to surface-space pixel coordinates aligned to the grid cells so
    /// fractional cell metrics never drift across wide terminals, while clamping padding clicks
    /// inside `rect` to the grid and keeping out-of-viewport signs during drags.
    fn mouse_pos(&self, p: Pos2, rect: Rect) -> gmouse::Position {
        let (cw, ch) = self.mouse_cell_px();
        let max_x = (self.cols as f32 * cw as f32 - 0.01).max(0.0);
        let max_y = (self.rows as f32 * ch as f32 - 0.01).max(0.0);
        let mut x = ((p.x - self.origin.x) / self.cell.x) * cw as f32;
        let mut y = ((p.y - self.origin.y) / self.cell.y) * ch as f32;
        if rect.contains(p) {
            x = x.clamp(0.0, max_x);
            y = y.clamp(0.0, max_y);
        }
        gmouse::Position { x, y }
    }

    fn mouse_config(&self) -> (gmouse::TrackingMode, gmouse::Format) {
        let mode = if self.term.mode(Mode::ANY_MOUSE).unwrap_or(false) {
            gmouse::TrackingMode::Any
        } else if self.term.mode(Mode::BUTTON_MOUSE).unwrap_or(false) {
            gmouse::TrackingMode::Button
        } else if self.term.mode(Mode::NORMAL_MOUSE).unwrap_or(false) {
            gmouse::TrackingMode::Normal
        } else if self.term.mode(Mode::X10_MOUSE).unwrap_or(false) {
            gmouse::TrackingMode::X10
        } else {
            gmouse::TrackingMode::None
        };
        let fmt = if self.term.mode(Mode::SGR_PIXELS_MOUSE).unwrap_or(false) {
            gmouse::Format::SgrPixels
        } else if self.term.mode(Mode::SGR_MOUSE).unwrap_or(false) {
            gmouse::Format::Sgr
        } else if self.term.mode(Mode::URXVT_MOUSE).unwrap_or(false) {
            gmouse::Format::Urxvt
        } else if self.term.mode(Mode::UTF8_MOUSE).unwrap_or(false) {
            gmouse::Format::Utf8
        } else {
            gmouse::Format::X10
        };
        (mode, fmt)
    }

    fn encode_mouse_event(
        &mut self,
        action: gmouse::Action,
        button: Option<gmouse::Button>,
        mods: key::Mods,
        pos: gmouse::Position,
        any_button_pressed: bool,
        out: &mut Vec<u8>,
    ) {
        let (mode, fmt) = self.mouse_config();
        let size = self.mouse_encoder_size();
        let cfg = (mode, fmt, size);
        // Only reconfigure the encoder when mode/format/size changed; libghostty resets
        // `last_cell` dedup state on `set_options_from_terminal` and `set_size`.
        if self.mouse_enc_cfg != Some(cfg) {
            self.mouse_enc_cfg = Some(cfg);
            self.mouse_enc
                .set_tracking_mode(mode)
                .set_format(fmt)
                .set_size(size)
                .set_track_last_cell(true);
        }
        self.mouse_enc.set_any_button_pressed(any_button_pressed);
        self.mouse_ev
            .set_action(action)
            .set_button(button)
            .set_mods(mods)
            .set_position(pos);
        out.reserve(32);
        let _ = self.mouse_enc.encode_to_vec(&self.mouse_ev, out);
    }

    /// Accumulate a wheel event into integer (x, y) steps (negative = up/left, positive = down/right).
    fn wheel_steps(&mut self, unit: egui::MouseWheelUnit, delta: Vec2, mouse_tracking: bool, mult: f32) -> (isize, isize) {
        if self.last_scroll_at.is_some_and(|t| t.elapsed() > SCROLL_ACCUM_RESET) {
            self.scroll_accum = Vec2::ZERO;
        }
        self.last_scroll_at = Some(Instant::now());
        let step = match unit {
            egui::MouseWheelUnit::Point => {
                // Mouse-tracking TUIs (nvim, Claude Code, agy) typically scroll ~3 lines per wheel
                // event, so ~1.5 cell heights per event keeps trackpad scrolling crisp without overshooting.
                let scale_y = if mouse_tracking { self.cell.y * 1.5 } else { self.cell.y };
                let scale_x = if mouse_tracking { self.cell.x * 3.0 } else { self.cell.x };
                Vec2::new((-delta.x / scale_x.max(1.0)) * mult, (-delta.y / scale_y.max(1.0)) * mult)
            }
            egui::MouseWheelUnit::Line => {
                // Discrete wheel notches: 1 event per notch to mouse-tracking apps (they apply their
                // own scroll step), 3 rows per notch for scrollback and alternate-scroll.
                let per_tick = if mouse_tracking { 1.0 } else { 3.0 };
                Vec2::new(-delta.x * per_tick * mult, -delta.y * per_tick * mult)
            }
            egui::MouseWheelUnit::Page => {
                let rows = self.rows.max(1) as f32;
                let cols = self.cols.max(1) as f32;
                Vec2::new(-delta.x * cols * mult, -delta.y * rows * mult)
            }
        };
        if step.x != 0.0 && self.scroll_accum.x != 0.0 && step.x.signum() != self.scroll_accum.x.signum() {
            self.scroll_accum.x = 0.0;
        }
        if step.y != 0.0 && self.scroll_accum.y != 0.0 && step.y.signum() != self.scroll_accum.y.signum() {
            self.scroll_accum.y = 0.0;
        }
        self.scroll_accum += step;
        let sx = self.scroll_accum.x.trunc() as isize;
        let sy = self.scroll_accum.y.trunc() as isize;
        self.scroll_accum.x -= sx as f32;
        self.scroll_accum.y -= sy as f32;
        (sx, sy)
    }

    /// Report focus gained/lost to programs that enabled DEC mode 1004.
    fn update_focus_reporting(&mut self, focused: bool, ui: &egui::Ui) {
        let now = focused && ui.input(|i| i.viewport().focused.unwrap_or(true));
        if now == self.was_focused {
            return;
        }
        self.was_focused = now;
        if self.exited || !self.term.mode(Mode::FOCUS_EVENT).unwrap_or(false) {
            return;
        }
        let ev = if now { focus::Event::Gained } else { focus::Event::Lost };
        let mut buf = [0u8; 8];
        if let Ok(n) = ev.encode(&mut buf) {
            self.sink.write(&buf[..n]);
        }
    }

    /// Handle pointer buttons, motion, local selection, mouse wheel and cursor icon.
    fn handle_mouse(&mut self, ui: &egui::Ui, resp: &egui::Response, rect: Rect, ed: &Editor) {
        let popup_open = egui::Popup::is_any_open(ui.ctx());
        let interactive = ed.minibuffer.is_none() && ed.drag.is_none() && !popup_open;
        let hovered = resp.hovered() && interactive;
        let tracking = !self.exited && !self.copy_mode && self.term.is_mouse_tracking().unwrap_or(false);
        let shift = ui.input(|i| i.modifiers.shift);
        let mult = ed.var("terminal-scroll-multiplier").and_then(serde_json::Value::as_f64).unwrap_or(1.0).clamp(0.1, 10.0) as f32;

        // Cursor icon: I-beam for normal terminal / Shift-bypass / copy mode, app's shape when tracking.
        if hovered {
            let icon = if tracking && !shift {
                self.term.mouse_shape().map(map_mouse_shape).unwrap_or(egui::CursorIcon::Default)
            } else {
                egui::CursorIcon::Text
            };
            ui.ctx().set_cursor_icon(icon);
        }

        // Pull only pointer/wheel events in chronological order so press+release in one frame stay ordered.
        let mut pointer_events: Vec<egui::Event> = Vec::new();
        let (pointer_pos, pointer_mods) = ui.input(|i| {
            for ev in &i.raw.events {
                if matches!(ev, egui::Event::PointerButton { .. } | egui::Event::PointerMoved(_) | egui::Event::MouseWheel { .. }) {
                    pointer_events.push(ev.clone());
                }
            }
            (i.pointer.latest_pos(), i.modifiers)
        });

        // 1. Button presses, drags, motion and local selection.
        if self.selecting {
            self.mouse_select(ui, resp, rect);
        } else if tracking {
            let mut active_bytes = Vec::new();
            let mut hover_bytes = Vec::new();
            let mut local_shift_select = false;
            for ev in &pointer_events {
                match *ev {
                    egui::Event::PointerButton { pos, button, pressed, modifiers } => {
                        if pressed {
                            if hovered && rect.contains(pos) {
                                if modifiers.shift && button == egui::PointerButton::Primary {
                                    local_shift_select = true;
                                } else if let Some(btn) = map_mouse_button(button) {
                                    self.mouse_button_down = Some(btn);
                                    let mp = self.mouse_pos(pos, rect);
                                    self.encode_mouse_event(gmouse::Action::Press, Some(btn), map_egui_mods(modifiers), mp, true, &mut active_bytes);
                                }
                            }
                        } else if let Some(btn) = map_mouse_button(button)
                            && self.mouse_button_down.is_some()
                        {
                            if self.mouse_button_down == Some(btn) {
                                self.mouse_button_down = None;
                            }
                            let any_down = self.mouse_button_down.is_some();
                            let mp = self.mouse_pos(pos, rect);
                            self.encode_mouse_event(gmouse::Action::Release, Some(btn), map_egui_mods(modifiers), mp, any_down, &mut active_bytes);
                        }
                    }
                    egui::Event::PointerMoved(pos) => {
                        let any_down = self.mouse_button_down.is_some();
                        if any_down || (hovered && rect.contains(pos)) {
                            let mp = self.mouse_pos(pos, rect);
                            let dst = if any_down { &mut active_bytes } else { &mut hover_bytes };
                            self.encode_mouse_event(gmouse::Action::Motion, self.mouse_button_down, map_egui_mods(pointer_mods), mp, any_down, dst);
                        }
                    }
                    _ => {}
                }
            }
            if !active_bytes.is_empty() {
                self.write(&active_bytes);
            }
            if !hover_bytes.is_empty() {
                // Pure hover motion does not count as typing and should not clear a Shift-selection.
                self.sink.write(&hover_bytes);
            }
            if local_shift_select {
                self.mouse_select(ui, resp, rect);
            }
        } else {
            if self.mouse_button_down.is_some() {
                self.mouse_button_down = None;
                self.mouse_enc.reset();
            }
            if interactive {
                self.mouse_select(ui, resp, rect);
            }
        }

        // 2. Mouse wheel: mouse-tracking SGR/X10 wheel events, alt-screen cursor keys, or local scrollback.
        if hovered {
            let mut wheel_bytes = Vec::new();
            let mut viewport_delta: isize = 0;
            for ev in &pointer_events {
                if let egui::Event::MouseWheel { unit, delta, modifiers, .. } = *ev {
                    let bypass = modifiers.shift || self.copy_mode;
                    let report_mouse = tracking && !bypass;
                    let (sx, sy) = self.wheel_steps(unit, delta, report_mouse, mult);
                    if report_mouse {
                        let pos = pointer_pos.unwrap_or_else(|| rect.center());
                        let mp = self.mouse_pos(pos, rect);
                        let mods = map_egui_mods(modifiers);
                        let any_down = self.mouse_button_down.is_some();
                        if sy != 0 {
                            let btn = if sy < 0 { gmouse::Button::Four } else { gmouse::Button::Five };
                            for _ in 0..sy.unsigned_abs().min(MAX_WHEEL_STEPS) {
                                self.encode_mouse_event(gmouse::Action::Press, Some(btn), mods, mp, any_down, &mut wheel_bytes);
                            }
                        }
                        if sx != 0 {
                            let btn = if sx < 0 { gmouse::Button::Six } else { gmouse::Button::Seven };
                            for _ in 0..sx.unsigned_abs().min(MAX_WHEEL_STEPS) {
                                self.encode_mouse_event(gmouse::Action::Press, Some(btn), mods, mp, any_down, &mut wheel_bytes);
                            }
                        }
                    } else if self.alt_screen() && !bypass {
                        if sy != 0 && self.term.mode(Mode::ALT_SCROLL).unwrap_or(false) {
                            let app = self.term.mode(Mode::DECCKM).unwrap_or(false);
                            let seq: &[u8] = match (sy < 0, app) {
                                (true, true) => b"\x1bOA",
                                (true, false) => b"\x1b[A",
                                (false, true) => b"\x1bOB",
                                (false, false) => b"\x1b[B",
                            };
                            for _ in 0..sy.unsigned_abs().min(MAX_WHEEL_STEPS) {
                                wheel_bytes.extend_from_slice(seq);
                            }
                        }
                    } else if sy != 0 {
                        viewport_delta += sy;
                    } else if modifiers.shift && sx != 0 {
                        // macOS converts Shift+scroll-wheel into horizontal deltas.
                        viewport_delta += sx;
                    }
                }
            }
            if !wheel_bytes.is_empty() {
                self.write(&wheel_bytes);
            }
            if viewport_delta != 0 {
                self.term.scroll_viewport(ScrollViewport::Delta(viewport_delta));
            }
        }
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
            if !self.term.viewport_active().unwrap_or(true) {
                self.term.scroll_viewport(ScrollViewport::Bottom);
            }
        }
    }

    pub fn enter_copy_mode(&mut self) {
        if !self.copy_mode {
            let p = self.insert_move.take().map_or_else(|| self.term_cursor(), |m| m.target);
            self.copy_mode = true;
            self.mouse_button_down = None;
            self.mouse_enc.reset();
            self.cursor = self.to_text(p);
        }
    }

    /// Drain all queued PTY output in one pass, invalidating the text row cache once at the end.
    fn drain_rx(&mut self) -> bool {
        let mut got = false;
        while let Ok(msg) = self.rx.try_recv() {
            got |= self.take_batched(msg);
        }
        if got {
            self.invalidate_rows(false);
            if let Ok(t) = self.term.title() {
                self.title = t.to_string();
            }
        }
        got
    }

    fn take_batched(&mut self, msg: PtyMsg) -> bool {
        match msg {
            PtyMsg::Data(d) => {
                self.feed_raw(&d);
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

    fn feed_raw(&mut self, data: &[u8]) {
        // Output right after a key is mostly its echo, not the program working.
        let echo = self.last_input.get().is_some_and(|t| t.elapsed() < Duration::from_millis(300));
        if !echo {
            self.last_output = Some(Instant::now());
        }
        self.term.vt_write(data);
        self.seen_prompt |= self.term.is_cursor_at_prompt().unwrap_or(false);
        self.last_feed = Instant::now();
        self.output_gen += 1;
    }

    fn feed(&mut self, data: &[u8]) {
        self.feed_raw(data);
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

/// Device attributes reported for DA1 (`CSI c`), DA2 (`CSI > c`) and DA3 (`CSI = c`).
fn device_attributes() -> DeviceAttributes {
    DeviceAttributes {
        primary: PrimaryDeviceAttributes::new(
            ConformanceLevel::VT220,
            &[
                DeviceAttributeFeature::ANSI_COLOR,
                DeviceAttributeFeature::CLIPBOARD,
                DeviceAttributeFeature::SELECTIVE_ERASE,
            ],
        ),
        secondary: SecondaryDeviceAttributes {
            device_type: DeviceType::VT100,
            firmware_version: 10,
            rom_cartridge: 0,
        },
        tertiary: TertiaryDeviceAttributes { unit_id: 0 },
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

/// The executable path and initial argv entries of process `pid`.
fn process_args(pid: i32) -> Option<Vec<String>> {
    #[cfg(target_os = "macos")]
    {
        let mut mib = [nix::libc::CTL_KERN, nix::libc::KERN_PROCARGS2, pid];
        let mut size: nix::libc::size_t = 0;
        if unsafe { nix::libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0) } != 0 || size < 4 {
            return None;
        }
        let mut buf = vec![0u8; size.min(65536)];
        let mut len = buf.len();
        if unsafe { nix::libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) } != 0 || len < 4 {
            return None;
        }
        let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?).clamp(0, 16) as usize;
        let data = &buf[4..len];
        let exec_end = data.iter().position(|&b| b == 0)?;
        let mut out = Vec::with_capacity(argc + 1);
        out.push(String::from_utf8_lossy(&data[..exec_end]).into_owned());
        let mut i = exec_end;
        while i < data.len() && data[i] == 0 {
            i += 1;
        }
        while out.len() <= argc && i < data.len() {
            let end = data[i..].iter().position(|&b| b == 0).map_or(data.len(), |p| i + p);
            out.push(String::from_utf8_lossy(&data[i..end]).into_owned());
            i = end + 1;
        }
        Some(out)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let out: Vec<String> = raw
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .take(16)
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        (!out.is_empty()).then_some(out)
    }
}

/// Match a coding agent whose binary name is a script runtime (`node`, `bun`, `python3`, ...) or a
/// versioned executable (e.g. Claude Code's `2.1.x` binary) via its exec path and argv.
fn match_agent_process(ed: &Editor, pid: i32, name: &str) -> Option<String> {
    let args = process_args(pid)?;
    let check_token = |token: &str| -> Option<String> {
        let base = token.rsplit('/').next().unwrap_or(token).trim_start_matches('-');
        if crate::sidebar::is_agent_program(ed, base) {
            return Some(base.to_lowercase());
        }
        for comp in token.split('/') {
            if comp.eq_ignore_ascii_case("claude-code") && crate::sidebar::is_agent_program(ed, "claude") {
                return Some("claude".into());
            }
            if crate::sidebar::is_agent_program(ed, comp) {
                return Some(comp.to_lowercase());
            }
        }
        None
    };
    // Always inspect exec_path and argv[0] (handles symlinked / versioned binaries like `claude -> 2.1.x`).
    for arg in args.iter().take(2) {
        if let Some(m) = check_token(arg) {
            return Some(m);
        }
    }
    let lower = name.to_ascii_lowercase();
    let is_runtime = matches!(
        lower.as_str(),
        "node" | "nodejs" | "bun" | "deno" | "python" | "python3" | "ruby" | "sh" | "bash" | "zsh"
    ) || (!lower.is_empty() && lower.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
    if is_runtime {
        for arg in args.iter().skip(2).filter(|a| !a.starts_with('-')).take(3) {
            if let Some(m) = check_token(arg) {
                return Some(m);
            }
        }
    }
    None
}

fn map_mouse_button(b: egui::PointerButton) -> Option<gmouse::Button> {
    match b {
        egui::PointerButton::Primary => Some(gmouse::Button::Left),
        egui::PointerButton::Secondary => Some(gmouse::Button::Right),
        egui::PointerButton::Middle => Some(gmouse::Button::Middle),
        egui::PointerButton::Extra1 => Some(gmouse::Button::Eight),
        egui::PointerButton::Extra2 => Some(gmouse::Button::Nine),
    }
}

fn map_egui_mods(m: egui::Modifiers) -> key::Mods {
    let mut mods = key::Mods::empty();
    if m.shift {
        mods |= key::Mods::SHIFT;
    }
    if m.alt {
        mods |= key::Mods::ALT;
    }
    if m.ctrl {
        mods |= key::Mods::CTRL;
    }
    mods
}

fn map_mouse_shape(s: gmouse::Shape) -> egui::CursorIcon {
    match s {
        gmouse::Shape::Default => egui::CursorIcon::Default,
        gmouse::Shape::ContextMenu => egui::CursorIcon::ContextMenu,
        gmouse::Shape::Help => egui::CursorIcon::Help,
        gmouse::Shape::Pointer => egui::CursorIcon::PointingHand,
        gmouse::Shape::Progress => egui::CursorIcon::Progress,
        gmouse::Shape::Wait => egui::CursorIcon::Wait,
        gmouse::Shape::Cell => egui::CursorIcon::Cell,
        gmouse::Shape::Crosshair => egui::CursorIcon::Crosshair,
        gmouse::Shape::Text => egui::CursorIcon::Text,
        gmouse::Shape::VerticalText => egui::CursorIcon::VerticalText,
        gmouse::Shape::Alias => egui::CursorIcon::Alias,
        gmouse::Shape::Copy => egui::CursorIcon::Copy,
        gmouse::Shape::Move => egui::CursorIcon::Move,
        gmouse::Shape::NoDrop => egui::CursorIcon::NoDrop,
        gmouse::Shape::NotAllowed => egui::CursorIcon::NotAllowed,
        gmouse::Shape::Grab => egui::CursorIcon::Grab,
        gmouse::Shape::Grabbing => egui::CursorIcon::Grabbing,
        gmouse::Shape::AllScroll => egui::CursorIcon::AllScroll,
        gmouse::Shape::ColResize => egui::CursorIcon::ResizeColumn,
        gmouse::Shape::RowResize => egui::CursorIcon::ResizeRow,
        gmouse::Shape::NResize => egui::CursorIcon::ResizeNorth,
        gmouse::Shape::EResize => egui::CursorIcon::ResizeEast,
        gmouse::Shape::SResize => egui::CursorIcon::ResizeSouth,
        gmouse::Shape::WResize => egui::CursorIcon::ResizeWest,
        gmouse::Shape::NeResize => egui::CursorIcon::ResizeNorthEast,
        gmouse::Shape::NwResize => egui::CursorIcon::ResizeNorthWest,
        gmouse::Shape::SeResize => egui::CursorIcon::ResizeSouthEast,
        gmouse::Shape::SwResize => egui::CursorIcon::ResizeSouthWest,
        gmouse::Shape::EwResize => egui::CursorIcon::ResizeHorizontal,
        gmouse::Shape::NsResize => egui::CursorIcon::ResizeVertical,
        gmouse::Shape::NeswResize => egui::CursorIcon::ResizeNeSw,
        gmouse::Shape::NwseResize => egui::CursorIcon::ResizeNwSe,
        gmouse::Shape::ZoomIn => egui::CursorIcon::ZoomIn,
        gmouse::Shape::ZoomOut => egui::CursorIcon::ZoomOut,
        _ => egui::CursorIcon::Default,
    }
}

fn map_egui_key(key: egui::Key) -> Option<(GKey, char)> {
    let chord = crate::keys::chord_from_egui(key, egui::Modifiers::CTRL)?;
    let (k, ucp, _) = map_key(&chord);
    (k != GKey::Unidentified).then_some((k, ucp))
}

fn palette_hash(pal: &[RgbColor; 256]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    pal.hash(&mut h);
    h.finish()
}

fn resolve_style_color(c: StyleColor, pal: Option<&[RgbColor; 256]>, fallback: Color32) -> Color32 {
    match c {
        StyleColor::None => fallback,
        StyleColor::Rgb(r) => rgb(r),
        StyleColor::Palette(i) => pal.map_or(fallback, |p| rgb(p[i.0 as usize])),
    }
}

fn is_geom_glyph(ch: char) -> bool {
    matches!(ch as u32, 0xE0B0..=0xE0BF | 0xE0D2 | 0xE0D4 | 0x2500..=0x259F)
}

fn paint_decoration(painter: &egui::Painter, r: Rect, kind: DecoKind, color: Color32) {
    let stroke = Stroke::new(1.0, color);
    match kind {
        DecoKind::UnderlineSingle => {
            let y = r.bottom() - 1.5;
            painter.line_segment([egui::pos2(r.left(), y), egui::pos2(r.right(), y)], stroke);
        }
        DecoKind::UnderlineDouble => {
            let y1 = r.bottom() - 1.0;
            let y2 = r.bottom() - 3.0;
            painter.line_segment([egui::pos2(r.left(), y1), egui::pos2(r.right(), y1)], stroke);
            painter.line_segment([egui::pos2(r.left(), y2), egui::pos2(r.right(), y2)], stroke);
        }
        DecoKind::UnderlineCurly => {
            let cy = r.bottom() - 2.0;
            let amp = 1.5;
            let step = 3.0;
            let mut pts = Vec::new();
            let mut x = r.left();
            let mut i = 0usize;
            while x < r.right() {
                let y = cy + if i % 2 == 0 { -amp } else { amp };
                pts.push(egui::pos2(x, y));
                x += step;
                i += 1;
            }
            pts.push(egui::pos2(r.right(), cy + if i % 2 == 0 { -amp } else { amp }));
            painter.add(egui::Shape::line(pts, Stroke::new(1.2, color)));
        }
        DecoKind::UnderlineDotted => {
            let y = r.bottom() - 1.5;
            let mut x = r.left();
            while x < r.right() {
                let x2 = (x + 1.5).min(r.right());
                painter.line_segment([egui::pos2(x, y), egui::pos2(x2, y)], stroke);
                x += 3.5;
            }
        }
        DecoKind::UnderlineDashed => {
            let y = r.bottom() - 1.5;
            let mut x = r.left();
            while x < r.right() {
                let x2 = (x + 4.0).min(r.right());
                painter.line_segment([egui::pos2(x, y), egui::pos2(x2, y)], stroke);
                x += 7.0;
            }
        }
        DecoKind::Overline => {
            let y = r.top() + 0.5;
            painter.line_segment([egui::pos2(r.left(), y), egui::pos2(r.right(), y)], stroke);
        }
    }
}

fn paint_scrollbar(painter: &egui::Painter, rect: Rect, sb: libghostty_vt::terminal::Scrollbar, color: Color32) {
    if sb.total <= sb.len || sb.offset + sb.len >= sb.total {
        return;
    }
    let track_top = rect.top() + PAD;
    let track_h = (rect.height() - 2.0 * PAD).max(1.0);
    let frac = (sb.len as f32 / sb.total as f32).clamp(0.04, 1.0);
    let thumb_h = (track_h * frac).max(20.0).min(track_h);
    let max_off = (sb.total - sb.len).max(1) as f32;
    let thumb_y = track_top + (track_h - thumb_h) * (sb.offset as f32 / max_off).clamp(0.0, 1.0);
    let thumb = Rect::from_min_max(
        egui::pos2(rect.right() - 6.0, thumb_y),
        egui::pos2(rect.right() - 2.0, thumb_y + thumb_h),
    );
    painter.rect_filled(thumb, 2.0, color);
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

/// Map a chord to `(physical_key, unshifted_codepoint, shifted)`.
fn map_key(chord: &KeyChord) -> (GKey, char, bool) {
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
            false,
        ),
        Key::Char(c) => {
            let shifted_punct = match *c {
                '!' => Some((GKey::Digit1, '1')),
                '@' => Some((GKey::Digit2, '2')),
                '#' => Some((GKey::Digit3, '3')),
                '$' => Some((GKey::Digit4, '4')),
                '%' => Some((GKey::Digit5, '5')),
                '^' => Some((GKey::Digit6, '6')),
                '&' => Some((GKey::Digit7, '7')),
                '*' => Some((GKey::Digit8, '8')),
                '(' => Some((GKey::Digit9, '9')),
                ')' => Some((GKey::Digit0, '0')),
                '_' => Some((GKey::Minus, '-')),
                '+' => Some((GKey::Equal, '=')),
                '{' => Some((GKey::BracketLeft, '[')),
                '}' => Some((GKey::BracketRight, ']')),
                '|' => Some((GKey::Backslash, '\\')),
                ':' => Some((GKey::Semicolon, ';')),
                '"' => Some((GKey::Quote, '\'')),
                '<' => Some((GKey::Comma, ',')),
                '>' => Some((GKey::Period, '.')),
                '?' => Some((GKey::Slash, '/')),
                '~' => Some((GKey::Backquote, '`')),
                _ => None,
            };
            if let Some((k, ucp)) = shifted_punct {
                return (k, ucp, true);
            }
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
            (k, if k == GKey::Unidentified { '\0' } else { l }, c.is_ascii_uppercase())
        }
    }
}

fn text_format(font: &FontId, bold_weight: f32, style: RunStyle) -> TextFormat {
    let mut coords = egui::epaint::text::VariationCoords::default();
    if style.bold {
        coords.push(b"wght", bold_weight);
    }
    TextFormat {
        font_id: font.clone(),
        color: style.fg,
        coords,
        italics: style.italic,
        strikethrough: if style.strikethrough { Stroke::new(1.0, style.fg) } else { Stroke::NONE },
        ..Default::default()
    }
}

/// Build one shaped, run-merged row from libghostty's render snapshot.
#[allow(clippy::too_many_arguments)]
fn build_cached_row(
    cells_it: &mut CellIterator<'static>,
    row: &libghostty_vt::render::RowIteration<'static, '_>,
    painter: &egui::Painter,
    font: &FontId,
    cell: Vec2,
    bold_weight: f32,
    default_fg: Color32,
    default_bg: Color32,
    palette: Option<&[RgbColor; 256]>,
) -> CachedRow {
    let mut out = CachedRow::default();
    let Ok(mut cell_iter) = cells_it.update(row) else { return out };
    let mut text = String::new();
    let mut run_buf = String::new();
    let mut run_style: Option<RunStyle> = None;
    let mut run_start_x = 0.0f32;
    let mut job = LayoutJob::default();
    let mut raw_icons: Vec<(u16, char, Color32)> = Vec::new();
    let mut blank: Vec<bool> = Vec::new();
    let mut col: u16 = 0;

    let flush_span = |job: &mut LayoutJob, buf: &mut String, cur: &mut Option<RunStyle>| {
        if !buf.is_empty()
            && let Some(st) = cur.take()
        {
            job.append(buf, 0.0, text_format(font, bold_weight, st));
            buf.clear();
        }
    };
    let flush_job = |job: &mut LayoutJob, start_x: f32, buf: &mut String, cur: &mut Option<RunStyle>, galleys: &mut Vec<(f32, Arc<egui::Galley>, Color32)>| {
        flush_span(job, buf, cur);
        if !job.text.is_empty() {
            let g = painter.layout_job(std::mem::take(job));
            galleys.push((start_x, g, default_fg));
        }
    };
    let push_deco = |decos: &mut Vec<(u16, u16, DecoKind, Color32)>, col: u16, kind: DecoKind, color: Color32| {
        if let Some(last) = decos.last_mut()
            && last.0 + last.1 == col
            && last.2 == kind
            && last.3 == color
        {
            last.1 += 1;
        } else {
            decos.push((col, 1, kind, color));
        }
    };

    while let Some(gc) = cell_iter.next() {
        let x_off = col as f32 * cell.x;
        let n = gc.graphemes_len().unwrap_or(0);
        let mut fg = gc.fg_color().ok().flatten().map(rgb).unwrap_or(default_fg);
        let mut cbg = gc.bg_color().ok().flatten().map(rgb);
        let mut bold = false;
        let mut italic = false;
        let mut strikethrough = false;
        let mut invisible = false;
        if gc.has_styling().unwrap_or(false)
            && let Ok(s) = gc.style()
        {
            if s.inverse {
                let b = cbg.unwrap_or(default_bg);
                cbg = Some(fg);
                fg = b;
            }
            if s.faint {
                fg = fg.gamma_multiply(0.6);
            }
            bold = s.bold;
            italic = s.italic;
            strikethrough = s.strikethrough;
            invisible = s.invisible;
            if s.underline != Underline::None {
                let kind = match s.underline {
                    Underline::Double => DecoKind::UnderlineDouble,
                    Underline::Curly => DecoKind::UnderlineCurly,
                    Underline::Dotted => DecoKind::UnderlineDotted,
                    Underline::Dashed => DecoKind::UnderlineDashed,
                    _ => DecoKind::UnderlineSingle,
                };
                let ucolor = resolve_style_color(s.underline_color, palette, fg);
                push_deco(&mut out.decorations, col, kind, ucolor);
            }
            if s.overline {
                push_deco(&mut out.decorations, col, DecoKind::Overline, fg);
            }
        }
        if let Some(b) = cbg {
            if let Some(last) = out.bgs.last_mut()
                && last.0 + last.1 == col
                && last.2 == b
            {
                last.1 += 1;
            } else {
                out.bgs.push((col, 1, b));
            }
        }
        if n > 0 {
            let _ = gc.graphemes_utf8(&mut text);
        }
        blank.push(n == 0 || invisible || text.trim().is_empty());
        if n > 0 && !invisible {
            // Kitty image placeholders show part of an image instead of a glyph.
            if text.starts_with(super::term_images::PLACEHOLDER) {
                if let Ok(s) = gc.style()
                    && let Some(c) = super::term_images::PlaceholderCell::parse(col as u32, 0, &text, &s.fg_color, &s.underline_color)
                {
                    out.placeholders.push(c);
                }
                flush_job(&mut job, run_start_x, &mut run_buf, &mut run_style, &mut out.galleys);
                col += 1;
                continue;
            }
            // Powerline separators, blocks and box lines are shapes filling the cell; icons
            // are fitted at row end once we know whether the next cell is blank.
            let mut chars = text.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                if is_geom_glyph(ch) {
                    flush_job(&mut job, run_start_x, &mut run_buf, &mut run_style, &mut out.galleys);
                    out.geom.push((col, ch, fg));
                    col += 1;
                    continue;
                }
                if super::term_glyphs::is_icon(ch) {
                    flush_job(&mut job, run_start_x, &mut run_buf, &mut run_style, &mut out.galleys);
                    raw_icons.push((col, ch, fg));
                    col += 1;
                    continue;
                }
            }
            let st = RunStyle { fg, bold, italic, strikethrough };
            if text.is_ascii() && text.len() == 1 {
                if job.text.is_empty() && run_buf.is_empty() {
                    run_start_x = x_off;
                }
                if run_style != Some(st) {
                    flush_span(&mut job, &mut run_buf, &mut run_style);
                    run_style = Some(st);
                }
                run_buf.push_str(&text);
            } else {
                // Wide or complex graphemes are placed at their exact cell.
                flush_job(&mut job, run_start_x, &mut run_buf, &mut run_style, &mut out.galleys);
                let mut single = LayoutJob::default();
                single.append(&text, 0.0, text_format(font, bold_weight, st));
                out.galleys.push((x_off, painter.layout_job(single), fg));
            }
        } else {
            flush_job(&mut job, run_start_x, &mut run_buf, &mut run_style, &mut out.galleys);
        }
        col += 1;
    }
    flush_job(&mut job, run_start_x, &mut run_buf, &mut run_style, &mut out.galleys);
    for (c, ch, color) in raw_icons {
        let span = if blank.get(c as usize + 1).copied().unwrap_or(false) { 2 } else { 1 };
        out.icons.push((c, ch, span, color));
    }
    out
}

impl TerminalBuffer {
    /// Paint the screen into `rect`, its first cell at `origin`, `cell` big in `font` (a
    /// preview's smaller than the window's).
    #[allow(clippy::too_many_arguments)]
    fn paint(&mut self, ui: &mut egui::Ui, rect: Rect, origin: Pos2, cell: Vec2, font: FontId, focused: bool, allow_hold: bool, ed: &mut Editor) {
        let theme = ed.theme.clone();
        // Theme colors become the terminal's defaults (apps can still override via OSC).
        if self.theme_gen != Some(ed.theme_generation) {
            let was_set = self.theme_gen.is_some();
            self.theme_gen = Some(ed.theme_generation);
            let prev_dark = self.dark_theme.swap(theme.dark, Ordering::Relaxed);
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
            if was_set && prev_dark != theme.dark && !self.exited && self.term.mode(Mode::COLOR_SCHEME_REPORT).unwrap_or(false) {
                let scheme = if theme.dark { ColorScheme::Dark } else { ColorScheme::Light };
                let mut buf = [0u8; 32];
                if let Ok(n) = scheme.encode_report(&mut buf) {
                    self.sink.write(&buf[..n]);
                }
            }
        }
        let painter = ui.painter_at(rect);
        let ppp = ui.ctx().pixels_per_point();
        // Vim's state picks the shape in shells; interactive TUIs (alt screen, coding agents,
        // mouse-tracking or Kitty-keyboard programs) keep the DECSCUSR cursor shape they ask for.
        let vim_shape = if focused { ed.cursor_shape(ed.current_buffer()) } else { None };
        let alt = self.alt_screen();
        let program_cursor = self.program_owns_escape();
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

        // DEC 2026 synchronized output: keep painting the previous complete frame until the
        // program exits sync mode (capped at SYNC_OUTPUT_TIMEOUT so a stuck program can't freeze).
        let mut use_held = false;
        if allow_hold && self.render_held.get() {
            let elapsed = self.render_hold_since.get().map_or(Duration::ZERO, |t| t.elapsed());
            if elapsed >= SYNC_OUTPUT_TIMEOUT {
                let _ = self.term.set_mode(Mode::SYNC_OUTPUT, false);
                self.render_held.set(false);
                self.render_hold_since.set(None);
            } else if !self.selecting
                && !self.copy_mode
                && !self.cached_frame.rows.is_empty()
                && self.render_cache_key.is_some_and(|k| {
                    k.cols == self.cols
                        && k.rows == self.rows
                        && k.font_size_bits == font.size.to_bits()
                        && k.bold_weight_bits == theme.bold_weight.to_bits()
                        && k.font_epoch == theme.font_epoch
                        && k.cell_x_bits == cell.x.to_bits()
                        && k.cell_y_bits == cell.y.to_bits()
                        && k.ppp_bits == ppp.to_bits()
                })
            {
                use_held = true;
                ui.ctx().request_repaint_after(SYNC_OUTPUT_TIMEOUT.saturating_sub(elapsed));
            }
        }

        if !use_held {
            let Ok(snapshot) = self.render.update(&self.term) else { return };
            let colors = snapshot.colors().ok();
            let default_bg = colors.as_ref().map(|c| rgb(c.background)).unwrap_or(theme.bg);
            let default_fg = colors.as_ref().map(|c| rgb(c.foreground)).unwrap_or(theme.fg);
            let pal = colors.as_ref().map(|c| &c.palette);
            let key = RenderCacheKey {
                cols: self.cols,
                rows: self.rows,
                font_size_bits: font.size.to_bits(),
                bold_weight_bits: theme.bold_weight.to_bits(),
                font_epoch: theme.font_epoch,
                cell_x_bits: cell.x.to_bits(),
                cell_y_bits: cell.y.to_bits(),
                ppp_bits: ppp.to_bits(),
                default_bg,
                default_fg,
                palette_hash: pal.map_or(0, palette_hash),
            };
            let key_changed = self.render_cache_key != Some(key);
            if key_changed {
                self.render_rows.clear();
                self.render_cache_key = Some(key);
            }
            let dirty = snapshot.dirty().unwrap_or(Dirty::Full);
            if key_changed || dirty != Dirty::Clean || self.cached_frame.rows.is_empty() {
                if let Ok(mut row_iter) = self.rows_it.update(&snapshot) {
                    self.cached_frame.rows.clear();
                    while let Some(row) = row_iter.next() {
                        let Ok(id) = row.id() else { continue };
                        let row_dirty = key_changed || dirty == Dirty::Full || row.dirty().unwrap_or(true) || !self.render_rows.contains_key(&id);
                        if row_dirty {
                            let built = build_cached_row(
                                &mut self.cells_it,
                                row,
                                &painter,
                                &font,
                                cell,
                                theme.bold_weight,
                                default_fg,
                                default_bg,
                                pal,
                            );
                            self.render_rows.insert(id, built);
                        }
                        self.cached_frame.rows.push(id);
                    }
                    if self.render_rows.len() > self.cached_frame.rows.len() + 64 {
                        let keep = &self.cached_frame.rows;
                        self.render_rows.retain(|id, _| keep.contains(id));
                    }
                }
            }
            self.cached_frame.bg = default_bg;
            self.cached_frame.fg = default_fg;
            self.cached_frame.cursor_color = colors.as_ref().and_then(|c| c.cursor).map(rgb);
            self.cached_frame.cursor = snapshot.cursor().ok().and_then(|c| {
                if !c.visible {
                    return None;
                }
                let vp = c.viewport?;
                let style = match c.visual_style {
                    CursorVisualStyle::Bar => CursorShape::Bar,
                    CursorVisualStyle::Underline => CursorShape::Underline,
                    CursorVisualStyle::BlockHollow => CursorShape::Hollow,
                    _ => CursorShape::Block,
                };
                Some((vp.x, vp.y, style))
            });
            let _ = snapshot.clean();
        }

        let default_bg = self.cached_frame.bg;
        painter.rect_filled(rect, 0.0, default_bg);
        let px = self.cell_px.load(Ordering::Relaxed);
        let image_grid = super::term_images::Grid { origin, cell, cell_px: (px >> 16, px & 0xffff), clip: rect };
        self.images.begin(&self.term);
        for layer in [libghostty_vt::kitty::graphics::Layer::BelowBg, libghostty_vt::kitty::graphics::Layer::BelowText] {
            self.images.paint(&self.term, layer, &painter, &image_grid);
        }

        // Pass 1: merged cell backgrounds and selection highlights (under text so overhanging glyphs stay intact).
        let cols = self.cols as usize;
        for (vp_y, id) in self.cached_frame.rows.iter().enumerate() {
            let y = origin.y + vp_y as f32 * cell.y;
            if let Some(row) = self.render_rows.get(id) {
                for &(c, count, b) in &row.bgs {
                    let r = Rect::from_min_size(
                        egui::pos2(origin.x + c as f32 * cell.x, y),
                        egui::vec2(count as f32 * cell.x, cell.y),
                    );
                    painter.rect_filled(r, 0.0, b);
                }
            }
            if let Some((a, b)) = sel {
                let line = top + vp_y;
                if line >= a.line && line <= b.line {
                    let c0 = if line == a.line { a.col } else { 0 };
                    let c1 = if line == b.line { b.col.min(cols.saturating_sub(1)) } else { cols.saturating_sub(1) };
                    if c0 <= c1 && c0 < cols {
                        let r = Rect::from_min_size(
                            egui::pos2(origin.x + c0 as f32 * cell.x, y),
                            egui::vec2((c1 - c0 + 1) as f32 * cell.x, cell.y),
                        );
                        painter.rect_filled(r, 0.0, theme.selection);
                    }
                }
            }
        }

        // Pass 2: shaped text runs, geometric glyphs, icons, decorations and Kitty placeholders.
        let mut glyphs: Vec<egui::Shape> = Vec::new();
        let mut placeholders = Vec::new();
        let mut row_cells = Vec::new();
        for (vp_y, id) in self.cached_frame.rows.iter().enumerate() {
            let Some(row) = self.render_rows.get(id) else { continue };
            let y = origin.y + vp_y as f32 * cell.y;
            for (x_off, galley, color) in &row.galleys {
                glyphs.push(egui::Shape::galley(egui::pos2(origin.x + x_off, y), galley.clone(), *color));
            }
            for &(c, ch, color) in &row.geom {
                let cell_rect = Rect::from_min_size(egui::pos2(origin.x + c as f32 * cell.x, y), cell);
                if !super::term_glyphs::powerline(ch, cell_rect, color, &mut glyphs)
                    && !super::term_glyphs::block_or_box(ch, cell_rect, ppp, color, &mut glyphs)
                {
                    let g = painter.layout_no_wrap(ch.to_string(), font.clone(), color);
                    glyphs.push(egui::Shape::galley(cell_rect.min, g, color));
                }
            }
            for &(c, ch, span, color) in &row.icons {
                let pos = egui::pos2(origin.x + c as f32 * cell.x, y);
                if !super::term_glyphs::icon(ui.ctx(), ch, pos, cell, span as usize, color, &mut glyphs) {
                    let g = painter.layout_no_wrap(ch.to_string(), font.clone(), color);
                    glyphs.push(egui::Shape::galley(pos, g, color));
                }
            }
            if !row.placeholders.is_empty() {
                row_cells.clear();
                for &pc in &row.placeholders {
                    let mut c = pc;
                    c.y = vp_y as i32;
                    row_cells.push(c);
                }
                placeholders.extend(super::term_images::runs(&row_cells));
            }
        }
        painter.extend(glyphs);
        for (vp_y, id) in self.cached_frame.rows.iter().enumerate() {
            let Some(row) = self.render_rows.get(id) else { continue };
            if row.decorations.is_empty() {
                continue;
            }
            let y = origin.y + vp_y as f32 * cell.y;
            for &(c, count, kind, color) in &row.decorations {
                let r = Rect::from_min_size(
                    egui::pos2(origin.x + c as f32 * cell.x, y),
                    egui::vec2(count as f32 * cell.x, cell.y),
                );
                paint_decoration(&painter, r, kind, color);
            }
        }
        self.images.paint_virtual(&self.term, &placeholders, &painter, &image_grid);
        self.images.paint(&self.term, libghostty_vt::kitty::graphics::Layer::AboveText, &painter, &image_grid);

        let cursor_char = |p: Pos| self.char_at(p).filter(|c| !c.is_whitespace() && *c != '\n');
        let drawn_cursor_rect = |r: Rect, shape: CursorShape| match shape {
            CursorShape::Bar => Rect::from_min_size(r.min, egui::vec2(2.0, r.height())),
            CursorShape::Underline => Rect::from_min_max(egui::pos2(r.min.x, r.max.y - 2.0), r.max),
            CursorShape::Block | CursorShape::Hollow => r,
        };
        // Terminal cursor (hidden in copy mode).
        if !self.copy_mode
            && let Some((cx, cy, program)) = self.cached_frame.cursor
        {
            let r = Rect::from_min_size(origin + egui::vec2(cx as f32 * cell.x, cy as f32 * cell.y), cell);
            let color = self.cached_frame.cursor_color.unwrap_or(theme.cursor);
            let shape = match vim_shape {
                _ if !focused => CursorShape::Hollow,
                Some(s) if !program_cursor => s,
                _ => program,
            };
            let p = Pos::new(top + cy as usize, cx as usize);
            paint_cursor(&painter, r, shape, color, cursor_char(self.to_text(p)), &font, default_bg);
            if focused {
                let clipped = drawn_cursor_rect(r, shape).intersect(painter.clip_rect());
                if clipped.is_positive() {
                    crate::cursor_trail::report(clipped, cell, color, ui.scope_id());
                }
            }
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
                if focused {
                    let clipped = drawn_cursor_rect(r, shape).intersect(painter.clip_rect());
                    if clipped.is_positive() {
                        crate::cursor_trail::report(clipped, cell, theme.cursor, ui.scope_id());
                    }
                }
            }
            painter.text(rect.right_top() + egui::vec2(-10.0, 6.0), egui::Align2::RIGHT_TOP, "COPY", FontId::monospace(10.0), theme.yellow);
        }
        if !alt
            && let Ok(sb) = self.term.scrollbar()
        {
            paint_scrollbar(&painter, rect, sb, theme.fg_dim.gamma_multiply(0.55));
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
        self.paint(ui, rect, origin, cell, font, false, false, ed);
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
        self.drain_rx();
        if !self.pending_notifications.borrow().is_empty() {
            let notes: Vec<_> = self.pending_notifications.borrow_mut().drain(..).collect();
            if ed.var_bool("notify") && ed.var_bool("notify-terminals") {
                let id = ed.this_buffer();
                let fallback = id.map(|id| ed.buffer_display_name(id)).unwrap_or_else(|| self.title.clone());
                let focused = ed.ctx.input(|i| {
                    let v = i.viewport();
                    v.focused.unwrap_or(true) && v.occluded != Some(true) && v.minimized != Some(true)
                });
                let visible = id.is_some_and(|id| ed.layout.visible_leaves().into_iter().any(|w| ed.windows[w].buffer == id));
                let looking = match ed.var("notify-when").and_then(|v| v.as_str().map(str::to_string)).as_deref() {
                    Some("always") => false,
                    Some("away") => focused,
                    _ => focused && visible,
                };
                if !looking {
                    for (title, body) in notes {
                        let title = if title.is_empty() { fallback.clone() } else { title };
                        crate::notify::send(ed, title, body, "terminal", id);
                    }
                }
            }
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
        let fg_interval = Duration::from_millis(400);
        if self.fg_checked.is_none_or(|t| t.elapsed() >= fg_interval) {
            self.sample_foreground(ed);
        }
        // Keep sampling while a foreground program is running (to notice silent exit) or right
        // after input (to notice silent commands like `sleep` starting); stay silent when idle.
        if !self.exited && (self.fg.is_some() || self.last_input.get().is_some_and(|t| t.elapsed() < Duration::from_secs(2))) {
            let left = self.fg_checked.map_or(fg_interval, |t| fg_interval.saturating_sub(t.elapsed())).max(Duration::from_millis(50));
            ed.ctx.request_repaint_after(left);
        }
        self.poll_insert_move(ed);
    }

    fn preview(&mut self, ui: &mut egui::Ui, rect: Rect, args: PreviewArgs, ed: &mut Editor) {
        self.paint_preview(ui, rect, args, ed);
    }

    fn ui(&mut self, ui: &mut egui::Ui, rect: Rect, focused: bool, ed: &mut Editor) {
        // Catch PTY echoes that arrived between `logic()` and `ui()` so they render on this frame.
        self.drain_rx();
        let cb_ok = ed.var("terminal-clipboard-write").and_then(serde_json::Value::as_bool).unwrap_or(true);
        self.clipboard_write_allowed.store(cb_ok, Ordering::Relaxed);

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
            // Store new dimensions before `term.resize` so `on_size` / DEC 2048 reports fresh sizes.
            self.cell_px.store(px, Ordering::Relaxed);
            self.grid.store(((cols as u32) << 16) | rows as u32, Ordering::Relaxed);
            let _ = self.term.resize(cols, rows, px >> 16, px & 0xffff);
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
            self.render_rows.clear();
            self.cached_frame.rows.clear();
        }

        let resp = ui.interact(rect, ui.scope_id().with(("term", rect.min.x as i32, rect.min.y as i32)), egui::Sense::click_and_drag());
        let origin = rect.min + Vec2::splat(PAD);
        self.origin = origin;
        self.update_focus_reporting(focused, ui);
        self.handle_mouse(ui, &resp, rect, ed);
        self.paint(ui, rect, origin, self.cell, font, focused, true, ed);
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
        let action = if ed.key_repeat { key::Action::Repeat } else { key::Action::Press };
        let ok = self.encode_action(chord, None, action);
        self.flush_input();
        if ok && !self.term.viewport_active().unwrap_or(true) {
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
        } else if self.alt_screen() || self.term.is_mouse_tracking().unwrap_or(false) {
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

    fn test_terminal() -> (TerminalBuffer, OwnedFd) {
        let (rd, wr) = nix::unistd::pipe().expect("pipe");
        // Non-blocking read end so `drain_written` never blocks when empty.
        let flags = nix::fcntl::fcntl(rd.as_raw_fd(), nix::fcntl::FcntlArg::F_GETFL).unwrap();
        let mut oflags = nix::fcntl::OFlag::from_bits_truncate(flags);
        oflags.insert(nix::fcntl::OFlag::O_NONBLOCK);
        nix::fcntl::fcntl(rd.as_raw_fd(), nix::fcntl::FcntlArg::F_SETFL(oflags)).unwrap();

        let wr = Arc::new(wr);
        let sink = Sink::Fd(wr.clone());
        let (_tx, rx) = mpsc::channel();
        let grid = Arc::new(AtomicU32::new((80 << 16) | 24));
        let cell_px = Arc::new(AtomicU32::new((10 << 16) | 20));
        let dark_theme = Arc::new(AtomicBool::new(true));
        let clipboard_write_allowed = Arc::new(AtomicBool::new(true));
        let render_held = Rc::new(Cell::new(false));
        let render_hold_since = Rc::new(Cell::new(None));
        let pending_notifications = Rc::new(RefCell::new(Vec::new()));

        let mut term = Terminal::new(80, 24).unwrap();
        {
            let w = sink.clone();
            let dark = dark_theme.clone();
            let held = render_held.clone();
            let held_since = render_hold_since.clone();
            let notifs = pending_notifications.clone();
            term.on_pty_write(move |_t, data| w.write(data))
                .unwrap()
                .on_device_attributes(|_t| Some(device_attributes()))
                .unwrap()
                .on_color_scheme(move |_t| Some(if dark.load(Ordering::Relaxed) { ColorScheme::Dark } else { ColorScheme::Light }))
                .unwrap()
                .on_desktop_notification(move |_t, notif| {
                    let title = String::from_utf8_lossy(notif.title()).into_owned();
                    let body = String::from_utf8_lossy(notif.body()).into_owned();
                    notifs.borrow_mut().push((title, body));
                })
                .unwrap()
                .on_render_hold(move |_t, is_held| {
                    held.set(is_held);
                    held_since.set(is_held.then(Instant::now));
                })
                .unwrap();
        }
        let tb = TerminalBuffer {
            term,
            render: RenderState::new().unwrap(),
            rows_it: RowIterator::new().unwrap(),
            cells_it: CellIterator::new().unwrap(),
            key_enc: key::Encoder::new().unwrap(),
            key_ev: key::Event::new().unwrap(),
            mouse_enc: gmouse::Encoder::new().unwrap(),
            mouse_ev: gmouse::Event::new().unwrap(),
            io: Io::Pty { master: wr, child: nix::unistd::Pid::from_raw(1), shell: None },
            sink,
            rx,
            grid,
            cell_px,
            dark_theme,
            clipboard_write_allowed,
            render_held,
            render_hold_since,
            pending_notifications,
            images: Default::default(),
            cell: Vec2::new(10.0, 20.0),
            cols: 80,
            rows: 24,
            exited: false,
            copy_mode: false,
            cursor: Pos::ZERO,
            anchor: None,
            mouse_sel: Cell::new(None),
            last_press: None,
            selecting: false,
            mouse_button_down: None,
            mouse_enc_cfg: None,
            scroll_accum: Vec2::ZERO,
            last_scroll_at: None,
            was_focused: false,
            row_cache: RefCell::new(Vec::new()),
            cached_scrollback: 0,
            render_cache_key: None,
            render_rows: HashMap::new(),
            cached_frame: CachedFrame::default(),
            output_gen: 0,
            origin: Pos2::ZERO,
            out: Vec::new(),
            title: String::new(),
            cwd: std::path::PathBuf::new(),
            theme_gen: None,
            exit_seen: false,
            prompt_re: None,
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
            preview_scroll: 0,
            undo_log: Vec::new(),
            redo_log: Vec::new(),
            undo_open: false,
        };
        (tb, rd)
    }

    fn drain_written(rd: &OwnedFd) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match nix::unistd::read(rd.as_raw_fd(), &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
        out
    }

    #[test]
    fn words_include_paths_and_urls() {
        let l = "ls /tmp/x-y.txt (https://a.b/c?d=1) end";
        assert_eq!(word_at(l, 5), (3, 15));
        assert_eq!(word_at(l, 20), (17, 34));
        assert_eq!(word_at(l, 2), (2, 3));
        assert_eq!(word_at(l, 99), (99, 99));
    }

    #[test]
    fn da1_da2_da3_and_color_scheme_queries() {
        let (mut t, rd) = test_terminal();
        t.term.vt_write(b"\x1b[c");
        let da1 = String::from_utf8(drain_written(&rd)).unwrap();
        assert!(da1.starts_with("\x1b[?62;") && da1.ends_with('c'), "da1={da1:?}");
        assert!(da1.contains("22") && da1.contains("52"), "da1={da1:?}");

        t.term.vt_write(b"\x1b[>c");
        assert_eq!(drain_written(&rd), b"\x1b[>0;10;0c");

        t.term.vt_write(b"\x1b[=c");
        assert_eq!(drain_written(&rd), b"\x1bP!|00000000\x1b\\");

        t.term.vt_write(b"\x1b[?996n");
        assert_eq!(drain_written(&rd), b"\x1b[?997;1n");

        t.dark_theme.store(false, Ordering::Relaxed);
        t.term.vt_write(b"\x1b[?996n");
        assert_eq!(drain_written(&rd), b"\x1b[?997;2n");
    }

    #[test]
    fn sync_output_render_hold_and_osc_notifications() {
        let (mut t, _rd) = test_terminal();
        assert!(!t.render_held.get());
        t.term.vt_write(b"\x1b[?2026hhello");
        assert!(t.render_held.get());
        assert!(t.term.mode(Mode::SYNC_OUTPUT).unwrap());
        t.term.vt_write(b"\x1b[?2026l");
        assert!(!t.render_held.get());
        assert!(!t.term.mode(Mode::SYNC_OUTPUT).unwrap());

        t.term.vt_write(b"\x1b]777;notify;Claude;Done\x07\x1b]9;Ready\x07");
        let notes = t.pending_notifications.borrow().clone();
        assert_eq!(notes, vec![("Claude".into(), "Done".into()), ("".into(), "Ready".into())]);
    }

    #[test]
    fn mouse_sgr_press_drag_release_hover_wheel_and_modifiers() {
        let (mut t, _rd) = test_terminal();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 480.0));
        // Enable button-event tracking (?1002h) + SGR format (?1006h), matching nvim.
        t.term.vt_write(b"\x1b[?1002h\x1b[?1006h");

        let mut out = Vec::new();
        let p53 = t.mouse_pos(egui::pos2(55.0, 70.0), rect); // col 5, row 3 (0-based) -> 6;4 (1-based)
        t.encode_mouse_event(gmouse::Action::Press, Some(gmouse::Button::Left), key::Mods::empty(), p53, true, &mut out);
        assert_eq!(out, b"\x1b[<0;6;4M");

        // Moving inside the same cell deduplicates to zero bytes.
        out.clear();
        let p53b = t.mouse_pos(egui::pos2(58.0, 75.0), rect);
        t.encode_mouse_event(gmouse::Action::Motion, Some(gmouse::Button::Left), key::Mods::empty(), p53b, true, &mut out);
        assert!(out.is_empty(), "same-cell drag should dedup: {:?}", String::from_utf8_lossy(&out));

        // Moving to col 8, row 3 emits drag motion (button 0 + 32 = 32).
        let p83 = t.mouse_pos(egui::pos2(85.0, 70.0), rect);
        t.encode_mouse_event(gmouse::Action::Motion, Some(gmouse::Button::Left), key::Mods::empty(), p83, true, &mut out);
        assert_eq!(out, b"\x1b[<32;9;4M");

        // Release outside viewport still reports release (`m`).
        out.clear();
        let pout = t.mouse_pos(egui::pos2(900.0, 500.0), rect);
        t.encode_mouse_event(gmouse::Action::Release, Some(gmouse::Button::Left), key::Mods::empty(), pout, false, &mut out);
        assert!(out.starts_with(b"\x1b[<0;") && out.ends_with(b"m"), "out={:?}", String::from_utf8_lossy(&out));

        // Hover motion in ?1002h emits nothing; in ?1003h emits motion (35).
        out.clear();
        let p11 = t.mouse_pos(egui::pos2(15.0, 25.0), rect);
        t.encode_mouse_event(gmouse::Action::Motion, None, key::Mods::empty(), p11, false, &mut out);
        assert!(out.is_empty());
        t.term.vt_write(b"\x1b[?1003h");
        t.encode_mouse_event(gmouse::Action::Motion, None, key::Mods::empty(), p11, false, &mut out);
        assert_eq!(out, b"\x1b[<35;2;2M");

        // Wheel buttons 4/5/6/7 -> SGR codes 64/65/66/67.
        for (btn, code) in [
            (gmouse::Button::Four, 64),
            (gmouse::Button::Five, 65),
            (gmouse::Button::Six, 66),
            (gmouse::Button::Seven, 67),
        ] {
            out.clear();
            t.encode_mouse_event(gmouse::Action::Press, Some(btn), key::Mods::empty(), p53, false, &mut out);
            assert_eq!(out, format!("\x1b[<{code};6;4M").as_bytes());
        }

        // Ctrl+Alt+Right -> 2 + 8 (alt) + 16 (ctrl) = 26.
        out.clear();
        t.encode_mouse_event(gmouse::Action::Press, Some(gmouse::Button::Right), key::Mods::CTRL | key::Mods::ALT, p53, true, &mut out);
        assert_eq!(out, b"\x1b[<26;6;4M");
    }

    #[test]
    fn wheel_accumulator_handles_fine_trackpad_and_direction_flip() {
        let (mut t, _rd) = test_terminal();
        // cell.y = 20.0; small 6pt trackpad ticks accumulate instead of rounding to 0.
        assert_eq!(t.wheel_steps(egui::MouseWheelUnit::Point, Vec2::new(0.0, -6.0), false, 1.0), (0, 0));
        assert_eq!(t.wheel_steps(egui::MouseWheelUnit::Point, Vec2::new(0.0, -6.0), false, 1.0), (0, 0));
        assert_eq!(t.wheel_steps(egui::MouseWheelUnit::Point, Vec2::new(0.0, -6.0), false, 1.0), (0, 0));
        assert_eq!(t.wheel_steps(egui::MouseWheelUnit::Point, Vec2::new(0.0, -6.0), false, 1.0), (0, 1));
        // Flipping direction clears the remaining +0.2 fraction immediately.
        assert_eq!(t.wheel_steps(egui::MouseWheelUnit::Point, Vec2::new(0.0, 20.0), false, 1.0), (0, -1));
        // Discrete line wheel: 1 event per notch when mouse-tracking, 3 rows for scrollback.
        assert_eq!(t.wheel_steps(egui::MouseWheelUnit::Line, Vec2::new(0.0, -1.0), true, 1.0), (0, 1));
        assert_eq!(t.wheel_steps(egui::MouseWheelUnit::Line, Vec2::new(0.0, -1.0), false, 1.0), (0, 3));
    }

    #[test]
    fn key_encoding_option_shifted_ctrl_and_kitty_protocol() {
        let (mut t, rd) = test_terminal();
        let enc = |t: &mut TerminalBuffer, s: &str| -> Vec<u8> {
            t.out.clear();
            let chord: KeyChord = s.parse().unwrap();
            assert!(t.encode(&chord, None), "failed to encode {s}");
            std::mem::take(&mut t.out)
        };
        // macOS Option-as-Alt must emit ESC prefixes, including shifted uppercase and symbols.
        assert_eq!(enc(&mut t, "M-p"), b"\x1bp");
        assert_eq!(enc(&mut t, "M-P"), b"\x1bP");
        assert_eq!(enc(&mut t, "M->"), b"\x1b>");
        assert_eq!(enc(&mut t, "M-DEL"), b"\x1b\x7f");
        assert_eq!(enc(&mut t, "M-RET"), b"\x1b\r");
        // Shifted Ctrl punctuation (readline undo, nvim alternate buffer, fixterms C-@ / C-S-a).
        assert_eq!(enc(&mut t, "C-_"), b"\x1f");
        assert_eq!(enc(&mut t, "C-^"), b"\x1e");
        assert_eq!(enc(&mut t, "C-@"), b"\x1b[64;5u");
        assert_eq!(enc(&mut t, "C-SPC"), b"\x00");
        assert_eq!(enc(&mut t, "C-A"), b"\x1b[97;6u");
        assert_eq!(enc(&mut t, "C-c"), b"\x03");

        // Kitty keyboard protocol: disambiguate (1) + report events (2) = 3.
        t.term.vt_write(b"\x1b[>3u");
        assert_eq!(enc(&mut t, "S-RET"), b"\x1b[13;2u");
        assert_eq!(enc(&mut t, "ESC"), b"\x1b[27u");
        assert_eq!(enc(&mut t, "C-["), b"\x1b[91;5u");

        // Repeat action emits `:2` event type.
        t.out.clear();
        t.encode_action(&"ESC".parse().unwrap(), None, key::Action::Repeat);
        assert_eq!(t.out, b"\x1b[27;1:2u");

        // Key release emits `:3` event type directly to sink.
        t.out.clear();
        t.handle_key_release(egui::Key::Escape, egui::Modifiers::NONE);
        assert_eq!(drain_written(&rd), b"\x1b[27;1:3u");
    }

    #[test]
    fn paste_sanitizes_line_endings_and_bracketed_terminator() {
        let (mut t, _rd) = test_terminal();
        assert_eq!(t.paste_bytes("a\r\nb\nc"), b"a\rb\rc");
        t.term.vt_write(b"\x1b[?2004h");
        assert_eq!(t.paste_bytes("hi\x1b[201~evil\r\n"), b"\x1b[200~hievil\r\x1b[201~");
    }

    #[test]
    fn program_owns_escape_matches_interactive_tuis_without_false_positives() {
        let (mut t, _rd) = test_terminal();
        // Plain shell prompt: vim normal state owns ESC.
        assert!(!t.program_owns_escape());
        // Plain foreground command without alt screen/mouse/kitty (e.g. raw python3 probe): still false.
        t.fg = Some("python3".into());
        assert!(!t.program_owns_escape());
        // Main-screen coding agent (e.g. inline Claude Code / agy): program owns ESC.
        t.fg_agent = true;
        assert!(t.program_owns_escape());
        t.fg_agent = false;
        // Main-screen Kitty keyboard TUI with foreground process: program owns ESC.
        t.term.vt_write(b"\x1b[>1u");
        assert!(t.program_owns_escape());
        // If Kitty flags leak back to the shell prompt (`fg == None`), don't hijack ESC.
        t.fg = None;
        assert!(!t.program_owns_escape());
        t.term.vt_write(b"\x1b[<u");
        // Mouse tracking or alternate screen: program owns ESC.
        t.term.vt_write(b"\x1b[?1000h");
        assert!(t.program_owns_escape());
        t.term.vt_write(b"\x1b[?1000l\x1b[?1049h");
        assert!(t.program_owns_escape());
    }
}
