pub mod archive;
pub mod atomic_write;
pub mod converter;
pub mod dedup;
pub mod formats;
pub mod lossless_pack;
pub mod metadata;
pub mod project_rfb;
pub mod pur_format;
pub mod settings;
pub mod source;

use std::sync::atomic::{AtomicUsize, Ordering};

use iced::widget::image::Handle;
use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder};

use crate::io::source::register_embedded_asset;
use crate::viewer::preloader::{DecodedContent, LoadedMedia};

static CLIPBOARD_COUNTER: AtomicUsize = AtomicUsize::new(1);

/// Читает изображение из системного буфера обмена Windows (`Ctrl+V`) прямо в память без записи на диск.
/// Регистрирует lossless PNG-буфер во внутреннем хранилище памяти, чтобы кадр можно было бесшовно перенести
/// из Просмотрщика на Бесконечный холст (`Tab`), склеить 1:1 или сохранить в проект `.rfb`.
pub fn read_clipboard_image() -> anyhow::Result<LoadedMedia> {
    let mut clipboard = arboard::Clipboard::new()?;
    let img = clipboard.get_image()?;

    let width = img.width as u32;
    let height = img.height as u32;
    let raw_bytes = img.bytes.into_owned();

    let mut png_bytes = Vec::new();
    PngEncoder::new(&mut png_bytes).write_image(
        &raw_bytes,
        width,
        height,
        ColorType::Rgba8.into(),
    )?;
    let byte_len = png_bytes.len() as u64;

    let idx = CLIPBOARD_COUNTER.fetch_add(1, Ordering::Relaxed);
    let label = format!("Буфер_обмена_{}.png", idx);
    let source = register_embedded_asset(label, "png".to_string(), png_bytes);
    let handle = Handle::from_rgba(width, height, raw_bytes);

    Ok(LoadedMedia {
        source,
        file_size_bytes: byte_len,
        content: DecodedContent::Static {
            width,
            height,
            handle,
        },
    })
}

/// Человекочитаемый формат размера файла (`842 КБ`, `14.3 МБ`).
pub fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} ГБ", b / GB)
    } else if b >= MB {
        format!("{:.1} МБ", b / MB)
    } else if b >= KB {
        format!("{:.0} КБ", b / KB)
    } else {
        format!("{} Б", bytes)
    }
}
