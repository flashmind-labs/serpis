//! System clipboard access (reads; writes go through egui so they work everywhere).
//!
//! UI tests (SERPIS_TEST_SCRIPT set) get a clipboard of their own instead: they never read what
//! the person running them copied, nor overwrite it.

use std::sync::{Mutex, OnceLock};

fn test_clipboard() -> Option<&'static Mutex<Option<String>>> {
    static C: OnceLock<Option<Mutex<Option<String>>>> = OnceLock::new();
    C.get_or_init(|| std::env::var_os("SERPIS_TEST_SCRIPT").map(|_| Mutex::new(None))).as_ref()
}

pub fn get() -> Option<String> {
    if let Some(c) = test_clipboard() {
        return c.lock().ok()?.clone().filter(|t| !t.is_empty());
    }
    arboard::Clipboard::new().ok()?.get_text().ok().filter(|t| !t.is_empty())
}

/// Files copied in a file manager (Finder), if that is what the clipboard holds.
pub fn files() -> Option<Vec<std::path::PathBuf>> {
    if test_clipboard().is_some() {
        return None;
    }
    arboard::Clipboard::new().ok()?.get().file_list().ok().filter(|f| !f.is_empty())
}

/// An image on the clipboard (a screenshot, an image copied from a browser) as PNG bytes.
pub fn image_png() -> Option<Vec<u8>> {
    if test_clipboard().is_some() {
        return None;
    }
    let img = arboard::Clipboard::new().ok()?.get_image().ok()?;
    crate::images::png_from_rgba(img.width as u32, img.height as u32, &img.bytes)
}

pub fn set(text: &str) {
    if let Some(c) = test_clipboard() {
        if let Ok(mut c) = c.lock() {
            *c = Some(text.to_string());
        }
        return;
    }
    if let Ok(mut c) = arboard::Clipboard::new() {
        let _ = c.set_text(text.to_string());
    }
}
