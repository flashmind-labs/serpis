//! Direct libghostty-vt benchmarks (no PTY, shell, or GUI in the loop):
//! VT parsing throughput, RenderState update + cell walking, scrollback reflow, and input encoding.

use std::fmt::Write as _;

use divan::counter::BytesCount;
use divan::{Bencher, black_box};
use libghostty_vt::render::{CellIterator, RenderState, RowIterator};
use libghostty_vt::{Terminal, build_info, key, mouse};

const COLS: u16 = 120;
const ROWS: u16 = 40;
const SCROLLBACK_LINES: usize = 20_000;
const CHUNK_SIZE: usize = 64 * 1024;
const STREAM_BYTES: usize = 1024 * 1024;

fn main() {
    eprintln!("allocator: {}", serpis_bench::allocator());
    let ver = build_info::version_string().to_string_lossy();
    let opt = build_info::optimize_mode().map(|m| format!("{m:?}")).unwrap_or_else(|_| "unknown".into());
    let simd = build_info::supports_simd().unwrap_or(false);
    eprintln!("libghostty-vt: {ver} (optimize={opt}, simd={simd})");
    divan::main();
}

fn new_terminal() -> Terminal<'static> {
    let mut term = Terminal::new(COLS, ROWS).unwrap();
    term.resize(COLS, ROWS, 10, 20).unwrap();
    term.set_scrollback_max_lines(Some(SCROLLBACK_LINES)).unwrap();
    term
}

/// Feed `data` in 64 KiB chunks, matching how Serpis drains its PTY reader.
fn write_chunked(term: &mut Terminal<'_>, data: &[u8]) {
    for chunk in data.chunks(CHUNK_SIZE) {
        term.vt_write(chunk);
    }
}

fn payload_ascii_lines(target_bytes: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(target_bytes + 128);
    let mut line = 0usize;
    while out.len() < target_bytes {
        let mut s = String::new();
        let _ = write!(
            s,
            "[{line:06}] INFO serpis::agent: running cargo test -p serpis --lib buffers::terminal (elapsed=12.4ms ok)\r\n"
        );
        out.extend_from_slice(s.as_bytes());
        line += 1;
    }
    out
}

fn payload_utf8_dense(target_bytes: usize) -> Vec<u8> {
    let sample = "日本語テキスト café naïve — ❯ cargo build ✓ 🚀✨ 漢字かな交じり文 ░▒▓█\r\n".as_bytes();
    let mut out = Vec::with_capacity(target_bytes + sample.len());
    while out.len() < target_bytes {
        out.extend_from_slice(sample);
    }
    out
}

/// True-color FG+BG per character (matches `terminal_speed.lua` / termbench FGBGPerChar).
fn payload_sgr_fg_bg_per_char(target_bytes: usize) -> Vec<u8> {
    let mut row = String::with_capacity(90_000);
    for c in 0..2400usize {
        let _ = write!(
            row,
            "\x1b[38;2;{};{};{}m\x1b[48;2;{};{};{}mx",
            c % 256,
            (c * 3) % 256,
            (c * 7) % 256,
            (c * 5) % 256,
            (c * 11) % 256,
            (c * 13) % 256,
        );
    }
    let row = row.as_bytes();
    let mut out = Vec::with_capacity(target_bytes + row.len());
    while out.len() < target_bytes {
        out.extend_from_slice(row);
    }
    out
}

/// Full-screen TUI redraw frames on the alternate screen (CSI CUP + SGR + styled rows).
fn payload_tui_redraw(target_bytes: usize) -> Vec<u8> {
    let mut frame = String::with_capacity(16_384);
    for r in 1..=ROWS {
        let _ = write!(
            frame,
            "\x1b[{r};1H\x1b[1;38;2;{};{};220m{:>3}\x1b[0m \x1b[38;5;{}m│\x1b[0m fn render_row_{r:02}(ctx: &mut Ctx, row: usize) -> Result<usize> {{ Ok(row * 2) }}\x1b[K",
            (r as usize * 17) % 256,
            (r as usize * 31) % 256,
            r,
            (r as usize * 5) % 216 + 16,
        );
    }
    let frame = frame.as_bytes();
    let mut out = Vec::with_capacity(target_bytes + frame.len());
    while out.len() < target_bytes {
        out.extend_from_slice(frame);
    }
    out
}

/// Walk dirty rows and cells the same way `TerminalBuffer::paint` / `build_cached_row` does.
fn walk_snapshot(
    render: &mut RenderState<'static>,
    rows_it: &mut RowIterator<'static>,
    cells_it: &mut CellIterator<'static>,
    term: &Terminal<'static>,
    text_buf: &mut String,
) -> usize {
    let snapshot = render.update(term).unwrap();
    let mut row_iter = rows_it.update(&snapshot).unwrap();
    let mut checksum = 0usize;
    while let Some(row) = row_iter.next() {
        let _id = row.id().unwrap();
        if !row.dirty().unwrap() {
            continue;
        }
        let mut cell_iter = cells_it.update(row).unwrap();
        while let Some(cell) = cell_iter.next() {
            let n = cell.graphemes_len().unwrap_or(0);
            if let Ok(Some(fg)) = cell.fg_color() {
                checksum ^= fg.r as usize;
            }
            if let Ok(Some(bg)) = cell.bg_color() {
                checksum ^= bg.g as usize;
            }
            if cell.has_styling().unwrap_or(false)
                && let Ok(s) = cell.style()
            {
                checksum ^= usize::from(s.bold) | (usize::from(s.italic) << 1);
            }
            if n > 0 {
                let _ = cell.graphemes_utf8(text_buf);
                checksum = checksum.wrapping_add(text_buf.len());
            }
        }
    }
    let _ = snapshot.clean();
    checksum
}

mod vt_write {
    use super::*;

    #[divan::bench(sample_count = 30)]
    fn ascii_lines_1mb(b: Bencher) {
        let data = payload_ascii_lines(STREAM_BYTES);
        b.counter(BytesCount::of_slice(&data))
            .with_inputs(new_terminal)
            .bench_local_refs(|term| {
                write_chunked(term, black_box(&data));
            });
    }

    #[divan::bench(sample_count = 30)]
    fn utf8_dense_1mb(b: Bencher) {
        let data = payload_utf8_dense(STREAM_BYTES);
        b.counter(BytesCount::of_slice(&data))
            .with_inputs(new_terminal)
            .bench_local_refs(|term| {
                write_chunked(term, black_box(&data));
            });
    }

    #[divan::bench(sample_count = 20)]
    fn sgr_fg_bg_per_char_1mb(b: Bencher) {
        let data = payload_sgr_fg_bg_per_char(STREAM_BYTES);
        b.counter(BytesCount::of_slice(&data))
            .with_inputs(new_terminal)
            .bench_local_refs(|term| {
                write_chunked(term, black_box(&data));
            });
    }

    #[divan::bench(sample_count = 30)]
    fn tui_redraw_1mb(b: Bencher) {
        let data = payload_tui_redraw(STREAM_BYTES);
        b.counter(BytesCount::of_slice(&data))
            .with_inputs(|| {
                let mut term = new_terminal();
                term.vt_write(b"\x1b[?1049h");
                term
            })
            .bench_local_refs(|term| {
                write_chunked(term, black_box(&data));
            });
    }
}

mod render {
    use super::*;

    #[divan::bench]
    fn update_clean_frame(b: Bencher) {
        let mut term = new_terminal();
        term.vt_write(&payload_tui_redraw(8 * 1024));
        let mut render = RenderState::new().unwrap();
        render.update(&term).unwrap().clean().unwrap();

        b.bench_local(|| {
            let snap = render.update(black_box(&term)).unwrap();
            let dirty = snap.dirty().unwrap();
            let img_gen = snap.image_placements_generation().unwrap();
            black_box((dirty, img_gen))
        });
    }

    #[divan::bench]
    fn update_and_walk_full_dirty_screen(b: Bencher) {
        let frame = payload_tui_redraw(1);
        let mut term = new_terminal();
        term.vt_write(b"\x1b[?1049h");
        let mut render = RenderState::new().unwrap();
        let mut rows_it = RowIterator::new().unwrap();
        let mut cells_it = CellIterator::new().unwrap();
        let mut text_buf = String::with_capacity(32);

        b.bench_local(|| {
            term.vt_write(black_box(&frame));
            black_box(walk_snapshot(&mut render, &mut rows_it, &mut cells_it, &term, &mut text_buf))
        });
    }

    #[divan::bench]
    fn update_and_walk_single_line_scroll(b: Bencher) {
        let mut term = new_terminal();
        term.vt_write(&payload_ascii_lines(64 * 1024));
        let mut render = RenderState::new().unwrap();
        let mut rows_it = RowIterator::new().unwrap();
        let mut cells_it = CellIterator::new().unwrap();
        let mut text_buf = String::with_capacity(32);
        render.update(&term).unwrap().clean().unwrap();

        let line = b"\x1b[32mPASS\x1b[0m buffers::terminal::tests::key_encoding_option_shifted_ctrl_and_kitty_protocol (0.01s)\r\n";
        b.bench_local(|| {
            term.vt_write(black_box(line));
            black_box(walk_snapshot(&mut render, &mut rows_it, &mut cells_it, &term, &mut text_buf))
        });
    }
}

mod grid_and_input {
    use super::*;

    #[divan::bench(sample_count = 30)]
    fn resize_reflow_2k_lines(b: Bencher) {
        let seed = payload_ascii_lines(200 * 1024);
        let mut term = new_terminal();
        write_chunked(&mut term, &seed);

        b.bench_local(|| {
            term.resize(80, ROWS, 10, 20).unwrap();
            term.resize(COLS, ROWS, 10, 20).unwrap();
        });
    }

    #[divan::bench]
    fn encode_1000_kitty_keys_and_sgr_mouse(b: Bencher) {
        let mut term = new_terminal();
        term.vt_write(b"\x1b[>3u\x1b[?1003h\x1b[?1006h");
        let mut key_enc = key::Encoder::new().unwrap();
        let mut key_ev = key::Event::new().unwrap();
        let mut mouse_enc = mouse::Encoder::new().unwrap();
        mouse_enc.set_track_last_cell(true);
        let mut mouse_ev = mouse::Event::new().unwrap();
        let size = mouse::EncoderSize {
            screen_width: COLS as u32 * 10,
            screen_height: ROWS as u32 * 20,
            cell_width: 10,
            cell_height: 20,
            padding_top: 0,
            padding_bottom: 0,
            padding_left: 0,
            padding_right: 0,
        };
        let mut out = Vec::with_capacity(64);

        b.bench_local(|| {
            let mut total = 0usize;
            for i in 0..1000u32 {
                out.clear();
                key_ev
                    .set_action(key::Action::Press)
                    .set_key(key::Key::A)
                    .set_mods(key::Mods::CTRL)
                    .set_unshifted_codepoint('a');
                key_enc
                    .set_options_from_terminal(&term)
                    .set_macos_option_as_alt(key::OptionAsAlt::True)
                    .encode_to_vec(&key_ev, &mut out)
                    .unwrap();
                total += out.len();

                out.clear();
                mouse_enc.set_options_from_terminal(&term);
                mouse_enc.set_size(size).unwrap();
                mouse_enc.set_any_button_pressed(true);
                mouse_ev
                    .set_action(mouse::Action::Motion)
                    .set_button(Some(mouse::Button::Left))
                    .set_mods(key::Mods::empty())
                    .set_position(mouse::Position {
                        x: ((i % COLS as u32) * 10 + 5) as f32,
                        y: (((i / COLS as u32) % ROWS as u32) * 20 + 10) as f32,
                    });
                mouse_enc.encode_to_vec(&mouse_ev, &mut out).unwrap();
                total += out.len();
            }
            black_box(total)
        });
    }
}
