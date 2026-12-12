//! Images in terminals: the Kitty graphics protocol. libghostty-vt parses the protocol, decodes
//! and stores the images, and resolves every placement (fixed, virtual placeholder, and relative)
//! in `RenderState`; this caches the placement queue by generation and uploads textures by image
//! generation so unchanged frames do zero Kitty graphics work.

use std::collections::HashMap;
use std::sync::Once;

use egui::{Color32, Pos2, Rect, Vec2};
use libghostty_vt::Terminal;
use libghostty_vt::kitty::graphics::{self, ImageFormat};
use libghostty_vt::render::{ImageIterator, ImageLayer, ImageProtocol, Snapshot};
use libghostty_vt::sys;

/// Install the PNG decoder once (process-global; must run before any libghostty-vt call).
pub fn init() {
    static ONCE: Once = Once::new();
    static DECODER: sys::RustPngDecoder = sys::RustPngDecoder::new();
    ONCE.call_once(|| {
        let _ = sys::PNG_DECODER.install(&DECODER);
    });
}

/// The Unicode placeholder character (Kitty graphics virtual placements): skipped when drawing text
/// runs because `RenderState`'s image list already provides the resolved image placements.
pub const PLACEHOLDER: char = '\u{10EEEE}';

/// Where one image was drawn last frame (for tests and Lua inspection): image id and rect.
pub type Drawn = (u32, Rect);

struct Placement {
    image_id: u32,
    image_generation: u64,
    layer: ImageLayer,
    z: i32,
    viewport_col: i32,
    viewport_row: i32,
    cell_offset_x: u32,
    cell_offset_y: u32,
    pixel_width: u32,
    pixel_height: u32,
    source_x: u32,
    source_y: u32,
    source_width: u32,
    source_height: u32,
}

pub struct Images {
    iter: Option<ImageIterator<'static>>,
    /// Generation of `placements`, or `None` before the first sync.
    last_gen: Option<u64>,
    /// Active placements for the current frame, sorted by z-index.
    placements: Vec<Placement>,
    /// image id -> (image generation, texture, image pixel dimensions).
    textures: HashMap<u32, (u64, egui::TextureHandle, (f32, f32))>,
    pub drawn: Vec<Drawn>,
}

impl Default for Images {
    fn default() -> Self {
        Images {
            iter: ImageIterator::new().ok(),
            last_gen: None,
            placements: Vec::new(),
            textures: HashMap::new(),
            drawn: Vec::new(),
        }
    }
}

/// How cells map to the screen: top-left of the grid, a cell's size in points and in the
/// pixels the terminal was told about.
pub struct Grid {
    pub origin: Pos2,
    pub cell: Vec2,
    pub cell_px: (u32, u32),
    pub clip: Rect,
}

impl Images {
    /// Refresh cached placements and textures from `snapshot` when the render state's image list
    /// changed. On text-only frames this is a single generation check.
    pub fn sync(&mut self, snapshot: &Snapshot<'static, '_>, term: &Terminal<'static>, ctx: &egui::Context) {
        let generation = snapshot.image_placements_generation().unwrap_or(0);
        if self.last_gen == Some(generation) {
            return;
        }
        self.last_gen = Some(generation);
        self.placements.clear();

        if let Some(iter) = self.iter.as_mut()
            && let Ok(mut placements) = iter.update(snapshot)
        {
            while let Some(p) = placements.next() {
                if !matches!(p.protocol(), Ok(ImageProtocol::Kitty)) {
                    continue;
                }
                let (Ok(image_id), Ok(image_generation), Ok(layer), Ok(z)) =
                    (p.image_id(), p.image_generation(), p.layer(), p.z())
                else {
                    continue;
                };
                let (Ok(viewport_col), Ok(viewport_row), Ok(cell_offset_x), Ok(cell_offset_y)) =
                    (p.viewport_col(), p.viewport_row(), p.cell_offset_x(), p.cell_offset_y())
                else {
                    continue;
                };
                let (Ok(pixel_width), Ok(pixel_height), Ok(source_x), Ok(source_y), Ok(source_width), Ok(source_height)) = (
                    p.pixel_width(),
                    p.pixel_height(),
                    p.source_x(),
                    p.source_y(),
                    p.source_width(),
                    p.source_height(),
                ) else {
                    continue;
                };
                if pixel_width == 0 || pixel_height == 0 || source_width == 0 || source_height == 0 {
                    continue;
                }
                self.placements.push(Placement {
                    image_id,
                    image_generation,
                    layer,
                    z,
                    viewport_col,
                    viewport_row,
                    cell_offset_x,
                    cell_offset_y,
                    pixel_width,
                    pixel_height,
                    source_x,
                    source_y,
                    source_width,
                    source_height,
                });
            }
            self.placements.sort_by_key(|p| p.z);
        }

        // Drop textures for images no longer on screen before uploading any new ones.
        if !self.textures.is_empty() {
            self.textures.retain(|id, _| self.placements.iter().any(|p| p.image_id == *id));
        }
        if self.placements.is_empty() {
            return;
        }
        let Ok(gfx) = term.kitty_graphics() else { return };
        for p in &self.placements {
            let fresh = self.textures.get(&p.image_id).is_some_and(|(g, _, _)| *g == p.image_generation);
            if fresh {
                continue;
            }
            if let Some(image) = gfx.image(p.image_id) {
                upload_texture(&mut self.textures, ctx, p.image_id, &image);
            }
        }
    }

    /// Start a frame's paint passes.
    pub fn begin(&mut self) {
        self.drawn.clear();
    }

    /// Draw every cached placement in `layer`, in ascending z-index order.
    pub fn paint(&mut self, layer: ImageLayer, painter: &egui::Painter, grid: &Grid) {
        if self.placements.is_empty() {
            return;
        }
        let painter = painter.with_clip_rect(grid.clip);
        let (sx, sy) = (grid.cell.x / grid.cell_px.0.max(1) as f32, grid.cell.y / grid.cell_px.1.max(1) as f32);
        for p in &self.placements {
            if p.layer != layer {
                continue;
            }
            let Some((_, tex, (w, h))) = self.textures.get(&p.image_id) else { continue };
            let min = grid.origin
                + egui::vec2(
                    p.viewport_col as f32 * grid.cell.x + p.cell_offset_x as f32 * sx,
                    p.viewport_row as f32 * grid.cell.y + p.cell_offset_y as f32 * sy,
                );
            let rect = Rect::from_min_size(min, egui::vec2(p.pixel_width as f32 * sx, p.pixel_height as f32 * sy));
            let uv = Rect::from_min_size(
                egui::pos2(p.source_x as f32 / *w, p.source_y as f32 / *h),
                egui::vec2(p.source_width as f32 / *w, p.source_height as f32 / *h),
            );
            painter.image(tex.id(), rect, uv, Color32::WHITE);
            self.drawn.push((p.image_id, rect));
        }
    }
}

/// Upload the texture for image `id` into `cache`, storing its generation and pixel size.
fn upload_texture(
    cache: &mut HashMap<u32, (u64, egui::TextureHandle, (f32, f32))>,
    ctx: &egui::Context,
    id: u32,
    image: &graphics::Image<'_>,
) {
    let Ok(generation) = image.generation() else { return };
    if cache.get(&id).is_some_and(|(g, _, _)| *g == generation) {
        return;
    }
    let (Ok(w), Ok(h)) = (image.width(), image.height()) else { return };
    let (wu, hu) = (w as usize, h as usize);
    if wu == 0 || hu == 0 {
        return;
    }
    let Ok(Some(data)) = image.data() else { return };
    let Ok(fmt) = image.format() else { return };
    let rgba: Vec<u8> = match fmt {
        ImageFormat::Rgba => data.to_vec(),
        ImageFormat::Rgb => data.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        ImageFormat::Gray => data.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        ImageFormat::GrayAlpha => data.as_chunks::<2>().0.iter().flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        _ => return,
    };
    if rgba.len() != wu * hu * 4 {
        return;
    }
    let img = egui::ColorImage::from_rgba_unmultiplied([wu, hu], &rgba);
    let t = ctx.load_texture(format!("kitty-{id}-{generation}"), img, egui::TextureOptions::LINEAR);
    cache.insert(id, (generation, t, (w as f32, h as f32)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use libghostty_vt::RenderState;

    #[test]
    fn render_state_resolves_fixed_and_virtual_placements() {
        init();
        let mut term = Terminal::new(20, 10).unwrap();
        term.resize(20, 10, 10, 20).unwrap();
        term.set_kitty_image_storage_limit(Some(4 * 1024 * 1024)).unwrap();

        // 2x2 RGB white image (12 bytes of 0xFF -> "////////////////"), fixed placement at cursor.
        term.vt_write(b"\x1b_Ga=T,f=24,s=2,v=2,i=1,q=2;////////////////\x1b\\");

        // Virtual placement (U=1) for image 2 in a 2x1 cell box, shown with two U+10EEEE placeholders.
        term.vt_write(b"\x1b_Ga=T,U=1,f=24,s=2,v=2,i=2,c=2,r=1,q=2;////////////////\x1b\\");
        term.vt_write("\r\n\x1b[38;5;2m\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\x1b[0m".as_bytes());

        let mut render = RenderState::new().unwrap();
        let snapshot = render.update(&term).unwrap();
        let mut images = Images::default();
        let ctx = egui::Context::default();
        images.sync(&snapshot, &term, &ctx);

        assert_eq!(images.placements.len(), 2);
        let p1 = images.placements.iter().find(|p| p.image_id == 1).expect("fixed image 1");
        assert_eq!((p1.pixel_width, p1.pixel_height, p1.layer), (2, 2, ImageLayer::AboveText));
        let p2 = images.placements.iter().find(|p| p.image_id == 2).expect("virtual image 2");
        assert_eq!(p2.layer, ImageLayer::BelowText);
        assert!(images.textures.contains_key(&1));
        assert!(images.textures.contains_key(&2));
    }

    #[test]
    fn png_decoder_handles_kitty_png_and_virtual_rows() {
        init();
        // Minimal 1x1 red RGBA PNG (f=100).
        let png = base64_1x1_png();
        let mut term = Terminal::new(20, 10).unwrap();
        term.resize(20, 10, 10, 20).unwrap();
        term.set_kitty_image_storage_limit(Some(4 * 1024 * 1024)).unwrap();

        let seq = format!(
            "\x1b_Ga=T,U=1,i=42,c=4,r=2,f=100,q=2;{png}\x1b\\\
             \x1b[38;5;42m\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\u{10EEEE}\u{10EEEE}\r\n\
             \u{10EEEE}\u{030D}\u{0305}\u{10EEEE}\u{10EEEE}\u{10EEEE}\x1b[0m"
        );
        term.vt_write(seq.as_bytes());

        let mut render = RenderState::new().unwrap();
        let snapshot = render.update(&term).unwrap();
        let mut images = Images::default();
        let ctx = egui::Context::default();
        images.sync(&snapshot, &term, &ctx);

        assert_eq!(images.placements.len(), 2);
        for p in &images.placements {
            assert_eq!(p.image_id, 42);
            // 1x1 square fitted into 4x2 cells of 10x20 px (40x40 px) fills all 4 columns per row.
            assert_eq!((p.pixel_width, p.pixel_height), (40, 20));
        }
        assert!(images.textures.contains_key(&42));
    }

    fn base64_1x1_png() -> &'static str {
        // 1x1 solid red RGB PNG encoded as base64.
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC"
    }
}
