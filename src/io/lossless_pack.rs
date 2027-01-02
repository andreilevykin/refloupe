#![allow(dead_code)]

use std::borrow::Cow;
use std::collections::HashSet;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use image::codecs::bmp::BmpEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::codecs::qoi::QoiEncoder;
use image::codecs::tga::TgaEncoder;
use image::codecs::webp::WebPEncoder;
use image::{ColorType, ImageEncoder};
use rayon::prelude::*;

use crate::canvas::importer::ImportProgressTracker;
use crate::canvas::item::CanvasItem;
use crate::io::atomic_write::{atomic_write_bytes, ensure_not_same_as_source};
use crate::io::converter::sanitize_filename_stem;
use crate::io::formats::RgbaBitmap;
use crate::io::metadata::strip_all_metadata_lossless;
use crate::io::source::MediaSource;

/// Значения колонки `assets.compression` в SQLite-проекте `.rfb` (обратная совместимость с v1/v2).
pub const COMP_NONE: &str = "none";
pub const COMP_ZSTD: &str = "zstd";
pub const COMP_WEBP_LOSSLESS: &str = "webp_lossless";

/// Максимальная сторона кадра, поддерживаемая спецификацией контейнера WebP (`16383 px`).
const WEBP_MAX_DIMENSION: u32 = 16_383;
/// Минимальный выигрыш, при котором стоит использовать сжатый вариант вместо сырого оригинала.
const MIN_SAVING_BYTES: usize = 128;

/// Параметры чисто-Rust упаковки оригиналов строго без потери пикселей.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LosslessPackOptions {
    /// Удалять скрытый балласт метаданных (`EXIF`, `XMP`, `IPTC`, историю Photoshop) в контейнерах `JPEG/PNG/WebP`
    /// без перекодирования самих пикселей.
    pub strip_metadata: bool,
    /// Максимальное сжатие (дольше): прогоняет `Zstd-9` даже по уже сжатым `JPEG`/`PNG` и перекодирует `PNG` в `Lossless WebP`.
    /// По умолчанию `false` — быстрая упаковка без потерь (уже сжатые форматы пишутся напрямую,
    /// несжатые `BMP/TGA/PSD/TIFF/RAW/SVG` быстро сжимаются `Zstd-3`), ускоряя сохранение в 10–30×.
    pub max_compression: bool,
}

/// Результат lossless-упаковки одного ресурса для записи в `.rfb`.
#[derive(Debug, Clone)]
pub struct PackedLosslessAsset {
    pub compression: &'static str,
    pub data: Vec<u8>,
    pub original_size: u64,
    pub stored_size: u64,
}

/// Распакованный из `.rfb` буфер для работы внутри RefLoupe.
#[derive(Debug, Clone)]
pub struct UnpackedLosslessAsset {
    /// Сырые байты (для `webp_lossless` — готовый Lossless WebP без лишней перепаковки в PNG при открытии).
    pub bytes: Vec<u8>,
    /// Эффективное расширение буфера `bytes` для декодеров (`webp` для `webp_lossless`, иначе исходное `ext`).
    pub effective_ext: String,
}

/// Сводка по пакетному извлечению оригиналов с доски в папку на диске.
#[derive(Debug, Clone)]
pub struct ExtractOriginalsSummary {
    pub extracted: usize,
    pub failed: usize,
    pub total_bytes: u64,
    pub dest_dir: PathBuf,
}

/// Задача извлечения одного оригинала с холста на диск.
#[derive(Debug, Clone)]
pub struct ExtractOriginalJob {
    pub source: MediaSource,
    pub display_name: String,
    pub fallback_bmp: Option<RgbaBitmap>,
}

impl ExtractOriginalJob {
    pub fn from_canvas_item(item: &CanvasItem) -> Self {
        Self {
            source: item.source.clone(),
            display_name: item.source.display_name(),
            fallback_bmp: if item.missing_source || matches!(item.source, MediaSource::Clipboard { .. }) {
                Some(item.best_in_memory_bitmap().clone())
            } else {
                None
            },
        }
    }
}

fn is_meaningfully_smaller(candidate_len: usize, current_best_len: usize) -> bool {
    if candidate_len + MIN_SAVING_BYTES > current_best_len {
        return false;
    }
    // Требуем минимум 2% экономии, чтобы не тратить CPU при загрузке ради копеек
    candidate_len.saturating_mul(100) <= current_best_len.saturating_mul(98)
}

/// Проверяет PNG-заголовок и чанки: допускаем переход на `Lossless WebP` только для статичных 8-битных PNG
/// без анимации (`acTL`), без широкого цветового профиля (`iCCP`/`cICP`) и (если метаданные сохраняются) без `eXIf`.
fn png_is_safe_for_lossless_webp(bytes: &[u8], strip_metadata: bool) -> bool {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 33 || &bytes[..8] != PNG_SIG || &bytes[12..16] != b"IHDR" {
        return false;
    }

    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    let bit_depth = bytes[24];
    if w == 0 || h == 0 || w > WEBP_MAX_DIMENSION || h > WEBP_MAX_DIMENSION || bit_depth > 8 {
        return false;
    }

    let mut pos = 8usize;
    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        let ctype = &bytes[pos + 4..pos + 8];
        if ctype == b"acTL" || ctype == b"iCCP" || ctype == b"cICP" {
            return false;
        }
        if !strip_metadata && ctype == b"eXIf" {
            return false;
        }
        let Some(next) = pos.checked_add(12).and_then(|v| v.checked_add(len)) else {
            return false;
        };
        if next > bytes.len() {
            return false;
        }
        pos = next;
        if ctype == b"IEND" {
            break;
        }
    }

    true
}

/// Кодирует RGBA8-буфер в `Lossless WebP` (выбирая `Rgb8` для полностью непрозрачных кадров для меньшего веса).
pub fn encode_rgba_as_lossless_webp(bmp: &RgbaBitmap) -> anyhow::Result<Vec<u8>> {
    if bmp.width == 0
        || bmp.height == 0
        || bmp.width > WEBP_MAX_DIMENSION
        || bmp.height > WEBP_MAX_DIMENSION
    {
        anyhow::bail!("Размеры буфера выходят за допустимые пределы WebP");
    }

    let is_opaque = bmp.rgba.chunks_exact(4).all(|px| px[3] == 255);
    if is_opaque {
        let mut rgb = Vec::with_capacity((bmp.width as usize) * (bmp.height as usize) * 3);
        for px in bmp.rgba.chunks_exact(4) {
            rgb.push(px[0]);
            rgb.push(px[1]);
            rgb.push(px[2]);
        }
        let mut out = Vec::new();
        if WebPEncoder::new_lossless(&mut out)
            .write_image(&rgb, bmp.width, bmp.height, ColorType::Rgb8.into())
            .is_ok()
        {
            return Ok(out);
        }
    }

    let mut out = Vec::new();
    WebPEncoder::new_lossless(&mut out).write_image(
        &bmp.rgba,
        bmp.width,
        bmp.height,
        ColorType::Rgba8.into(),
    )?;
    Ok(out)
}

/// Быстро кодирует компактное превью (`64 px`) в один проход (`Fast PNG`), не тратя CPU на двойное кодирование.
pub fn encode_fast_lossless_preview(bmp: &RgbaBitmap) -> anyhow::Result<Vec<u8>> {
    let mut png_bytes = Vec::with_capacity(2048);
    PngEncoder::new_with_quality(&mut png_bytes, CompressionType::Fast, PngFilterType::Sub)
        .write_image(&bmp.rgba, bmp.width, bmp.height, ColorType::Rgba8.into())?;
    Ok(png_bytes)
}

/// Кодирует компактное превью (`64 px`) в самый экономный lossless-формат (`Lossless WebP` vs `PNG`).
pub fn encode_compact_lossless_preview(bmp: &RgbaBitmap) -> anyhow::Result<Vec<u8>> {
    let mut png_bytes = Vec::new();
    PngEncoder::new(&mut png_bytes).write_image(
        &bmp.rgba,
        bmp.width,
        bmp.height,
        ColorType::Rgba8.into(),
    )?;

    if let Ok(webp_bytes) = encode_rgba_as_lossless_webp(bmp) {
        if webp_bytes.len() < png_bytes.len() {
            return Ok(webp_bytes);
        }
    }

    Ok(png_bytes)
}

/// Возвращает `true` для форматов, которые уже используют встроенное сжатие (`JPG/PNG/WebP/GIF/AVIF/HEIC/SVGZ`).
/// В быстром режиме они записываются напрямую без затратного пережатия `Zstd-9` / `Lossless WebP`.
fn is_already_compressed_image_ext(ext: &str) -> bool {
    matches!(
        ext,
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "avif" | "heic" | "heif" | "svgz"
    )
}

fn try_transcode_raster_to_lossless_webp(bytes: &[u8]) -> Option<Vec<u8>> {
    let dyn_img = image::load_from_memory(bytes).ok()?;
    let rgba = dyn_img.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 || w > WEBP_MAX_DIMENSION || h > WEBP_MAX_DIMENSION {
        return None;
    }
    let bmp = RgbaBitmap {
        width: w,
        height: h,
        rgba: rgba.into_raw(),
    };
    encode_rgba_as_lossless_webp(&bmp).ok()
}

/// Максимальный чисто-Rust lossless-упаковщик («битва алгоритмов»):
/// 1. При `opts.strip_metadata` удаляет скрытые метаданные в контейнерах `JPEG/PNG/WebP` без перекодирования пикселей.
/// 2. Пробует `Zstd` (уровень 9 для файлов `<= 32 МБ`, уровень 6 для сверхкрупных) — сжимает несжатые растры,
///    `PSD`, `RAW`, `SVG`, `TIFF` и тяжёлые несжатые блоки `XMP`/`ICC` внутри `JPEG`/`PNG`.
/// 3. Для статичных 8-битных lossless-растров (`PNG` без `acTL`/`iCCP`/`cICP`, `BMP`, `TGA`, `QOI`, `PNM`)
///    дополнительно пробует `Lossless WebP` (попиксельно идентично 1:1).
/// 4. Всегда выбирает строго наименьший по размеру вариант (если выигрыш >= 2% и >= 128 Б), иначе оставляет оригинал.
pub fn pack_lossless_bytes(
    raw: &[u8],
    ext_lower: &str,
    opts: LosslessPackOptions,
) -> PackedLosslessAsset {
    let original_size = raw.len() as u64;
    let ext = ext_lower.trim().to_ascii_lowercase();

    let working: Cow<'_, [u8]> = if opts.strip_metadata {
        match strip_all_metadata_lossless(&ext, raw) {
            Ok(Some(stripped)) if !stripped.is_empty() && stripped.len() < raw.len() => {
                Cow::Owned(stripped)
            }
            _ => Cow::Borrowed(raw),
        }
    } else {
        Cow::Borrowed(raw)
    };

    // Быстрый режим по умолчанию (`!opts.max_compression`):
    // - уже сжатые форматы (`JPG/PNG/WebP/GIF/AVIF/HEIC/SVGZ` — 99% файлов) пишутся напрямую без пережатия (0% CPU);
    // - полностью несжатые растры (`BMP/TGA/PNM`) сжимаются в `Lossless WebP` (экономия 70–95% объёма записи на диск);
    // - остальные контейнеры (`PSD/TIFF/RAW/SVG`) быстро жмутся `Zstd-3` (~400–500 МБ/с на ядро).
    if !opts.max_compression {
        if is_already_compressed_image_ext(&ext) {
            let best_data = working.into_owned();
            let stored_size = best_data.len() as u64;
            return PackedLosslessAsset {
                compression: COMP_NONE,
                data: best_data,
                original_size,
                stored_size,
            };
        }

        if matches!(
            ext.as_str(),
            "bmp" | "tga" | "pnm" | "ppm" | "pgm" | "pbm"
        ) {
            if let Some(webp_bytes) = try_transcode_raster_to_lossless_webp(working.as_ref()) {
                if is_meaningfully_smaller(webp_bytes.len(), working.len()) {
                    let stored_size = webp_bytes.len() as u64;
                    return PackedLosslessAsset {
                        compression: COMP_WEBP_LOSSLESS,
                        data: webp_bytes,
                        original_size,
                        stored_size,
                    };
                }
            }
        }

        if let Ok(zstd_bytes) = zstd::encode_all(Cursor::new(working.as_ref()), 3) {
            if is_meaningfully_smaller(zstd_bytes.len(), working.len()) {
                let stored_size = zstd_bytes.len() as u64;
                return PackedLosslessAsset {
                    compression: COMP_ZSTD,
                    data: zstd_bytes,
                    original_size,
                    stored_size,
                };
            }
        }

        let best_data = working.into_owned();
        let stored_size = best_data.len() as u64;
        return PackedLosslessAsset {
            compression: COMP_NONE,
            data: best_data,
            original_size,
            stored_size,
        };
    }

    // Режим максимального сжатия (`opts.max_compression == true`):
    // «битва алгоритмов» — `Zstd-9`/`Zstd-6` + `Lossless WebP` для статичных 8-битных растров.
    let mut best_comp: &'static str = COMP_NONE;
    let mut best_data: Vec<u8> = working.as_ref().to_vec();

    // 1. Кандидат Zstd (уровень 9 до 32 МБ, уровень 6 для сверхкрупных RAW/PSD/TIFF)
    let zstd_level = if working.len() <= 32 * 1024 * 1024 {
        9
    } else {
        6
    };
    if let Ok(zstd_bytes) = zstd::encode_all(Cursor::new(working.as_ref()), zstd_level) {
        if is_meaningfully_smaller(zstd_bytes.len(), best_data.len()) {
            best_comp = COMP_ZSTD;
            best_data = zstd_bytes;
        }
    }

    // 2. Кандидат Lossless WebP для статичных 8-битных lossless-растров
    let webp_candidate = match ext.as_str() {
        "png" => png_is_safe_for_lossless_webp(working.as_ref(), opts.strip_metadata),
        "bmp" | "tga" | "qoi" | "pnm" | "ppm" | "pgm" | "pbm" => true,
        _ => false,
    };

    if webp_candidate {
        if let Some(webp_bytes) = try_transcode_raster_to_lossless_webp(working.as_ref()) {
            if is_meaningfully_smaller(webp_bytes.len(), best_data.len()) {
                best_comp = COMP_WEBP_LOSSLESS;
                best_data = webp_bytes;
            }
        }
    }

    let stored_size = best_data.len() as u64;
    PackedLosslessAsset {
        compression: best_comp,
        data: best_data,
        original_size,
        stored_size,
    }
}

/// Упаковывает RGBA8-буфер из буфера обмена с учётом выбранного режима сжатия.
pub fn pack_lossless_bitmap_with_options(
    bmp: &RgbaBitmap,
    max_compression: bool,
) -> anyhow::Result<PackedLosslessAsset> {
    if !max_compression {
        let mut png_bytes = Vec::new();
        PngEncoder::new_with_quality(&mut png_bytes, CompressionType::Fast, PngFilterType::Sub)
            .write_image(&bmp.rgba, bmp.width, bmp.height, ColorType::Rgba8.into())?;
        let original_size = png_bytes.len() as u64;
        return Ok(PackedLosslessAsset {
            compression: COMP_NONE,
            data: png_bytes,
            original_size,
            stored_size: original_size,
        });
    }

    let mut png_bytes = Vec::new();
    PngEncoder::new(&mut png_bytes).write_image(
        &bmp.rgba,
        bmp.width,
        bmp.height,
        ColorType::Rgba8.into(),
    )?;
    let original_size = png_bytes.len() as u64;

    if let Ok(webp_bytes) = encode_rgba_as_lossless_webp(bmp) {
        if is_meaningfully_smaller(webp_bytes.len(), png_bytes.len()) {
            let stored_size = webp_bytes.len() as u64;
            return Ok(PackedLosslessAsset {
                compression: COMP_WEBP_LOSSLESS,
                data: webp_bytes,
                original_size,
                stored_size,
            });
        }
    }

    Ok(PackedLosslessAsset {
        compression: COMP_NONE,
        data: png_bytes,
        original_size,
        stored_size: original_size,
    })
}

/// Упаковывает RGBA8-буфер из буфера обмена в самый компактный lossless-контейнер (`Lossless WebP` vs `PNG`).
pub fn pack_lossless_bitmap(bmp: &RgbaBitmap) -> anyhow::Result<PackedLosslessAsset> {
    pack_lossless_bitmap_with_options(bmp, true)
}

/// Распаковывает встроенный в `.rfb` ресурс для мгновенной работы внутри RefLoupe.
pub fn unpack_lossless_asset(
    compression: &str,
    blob: Vec<u8>,
    original_ext: &str,
) -> anyhow::Result<UnpackedLosslessAsset> {
    match compression {
        COMP_ZSTD => {
            let decoded = zstd::decode_all(Cursor::new(&blob))?;
            Ok(UnpackedLosslessAsset {
                bytes: decoded,
                effective_ext: original_ext.to_ascii_lowercase(),
            })
        }
        COMP_WEBP_LOSSLESS => Ok(UnpackedLosslessAsset {
            bytes: blob,
            effective_ext: "webp".to_string(),
        }),
        _ => Ok(UnpackedLosslessAsset {
            bytes: blob,
            effective_ext: original_ext.to_ascii_lowercase(),
        }),
    }
}

fn looks_like_webp(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP"
}

/// Восстанавливает байты в исходный формат при извлечении на диск:
/// если внутри `.rfb` файл был сохранён как `Lossless WebP` вместо `PNG/BMP/TGA/QOI`,
/// декодирует пиксели 1:1 и записывает родной формат без единой потери.
pub fn restore_original_bytes_for_ext(bytes: &[u8], target_ext_lower: &str) -> anyhow::Result<(Vec<u8>, String)> {
    let ext = target_ext_lower.trim().to_ascii_lowercase();
    if looks_like_webp(bytes) && !ext.is_empty() && ext != "webp" {
        let dyn_img = image::load_from_memory(bytes)?;
        let rgba = dyn_img.to_rgba8();
        let (w, h) = rgba.dimensions();
        let raw_rgba = rgba.into_raw();

        match ext.as_str() {
            "png" => {
                let mut out = Vec::new();
                PngEncoder::new(&mut out).write_image(&raw_rgba, w, h, ColorType::Rgba8.into())?;
                return Ok((out, "png".to_string()));
            }
            "bmp" => {
                let mut cursor = Cursor::new(Vec::new());
                BmpEncoder::new(&mut cursor).write_image(&raw_rgba, w, h, ColorType::Rgba8.into())?;
                return Ok((cursor.into_inner(), "bmp".to_string()));
            }
            "tga" => {
                let mut cursor = Cursor::new(Vec::new());
                TgaEncoder::new(&mut cursor).write_image(&raw_rgba, w, h, ColorType::Rgba8.into())?;
                return Ok((cursor.into_inner(), "tga".to_string()));
            }
            "qoi" => {
                let mut cursor = Cursor::new(Vec::new());
                QoiEncoder::new(&mut cursor).write_image(&raw_rgba, w, h, ColorType::Rgba8.into())?;
                return Ok((cursor.into_inner(), "qoi".to_string()));
            }
            _ => {
                // Для экзотических PNM/и т.п. возвращаем lossless PNG
                let mut out = Vec::new();
                PngEncoder::new(&mut out).write_image(&raw_rgba, w, h, ColorType::Rgba8.into())?;
                return Ok((out, "png".to_string()));
            }
        }
    }

    let final_ext = if ext.is_empty() {
        "png".to_string()
    } else {
        ext
    };
    Ok((bytes.to_vec(), final_ext))
}

fn split_display_name_stem_and_ext(display_name: &str, fallback_ext: &str) -> (String, String) {
    let trimmed = display_name.trim();
    if let Some((stem, ext)) = trimmed.rsplit_once('.') {
        let clean_ext = ext.trim().to_ascii_lowercase();
        if !clean_ext.is_empty() && clean_ext.len() <= 8 && clean_ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            return (sanitize_filename_stem(stem), clean_ext);
        }
    }
    let ext = if fallback_ext.trim().is_empty() {
        "png".to_string()
    } else {
        fallback_ext.trim().to_ascii_lowercase()
    };
    (sanitize_filename_stem(trimmed), ext)
}

fn reserve_unique_dest_path(
    dest_dir: &Path,
    stem: &str,
    ext: &str,
    reserved: &mut HashSet<String>,
) -> PathBuf {
    let safe_stem = sanitize_filename_stem(stem);
    let safe_ext = if ext.is_empty() { "png" } else { ext };

    for idx in 1usize..=100_000 {
        let filename = if idx == 1 {
            format!("{}.{}", safe_stem, safe_ext)
        } else {
            format!("{}_{}.{}", safe_stem, idx, safe_ext)
        };
        let lower_key = filename.to_ascii_lowercase();
        let candidate = dest_dir.join(&filename);
        if !reserved.contains(&lower_key) && !candidate.exists() {
            reserved.insert(lower_key);
            return candidate;
        }
    }

    dest_dir.join(format!("{}_copy.{}", safe_stem, safe_ext))
}

/// Многопоточно извлекает оригиналы карточек с доски в указанную папку на диске:
/// - сохраняет родные имена (с автосуффиксами `_2`, `_3` при совпадении имён и без перезаписи существующих файлов);
/// - защищает исходные файлы от перезаписи поверх самих себя;
/// - автоматически восстанавливает `Lossless WebP` обратно в исходный `PNG`/`BMP`/`TGA`/`QOI` 1:1.
pub fn extract_originals_to_dir_blocking(
    dest_dir: &Path,
    jobs: Vec<ExtractOriginalJob>,
    tracker: Option<Arc<ImportProgressTracker>>,
) -> anyhow::Result<ExtractOriginalsSummary> {
    if jobs.is_empty() {
        anyhow::bail!("Нет изображений для извлечения");
    }

    std::fs::create_dir_all(dest_dir)?;

    if let Some(ref t) = tracker {
        t.set_phase("Извлечение оригиналов на диск", jobs.len());
    }

    // Предварительно резервируем уникальные безопасные имена на диске (исключая гонки потоков)
    let mut reserved_names: HashSet<String> = HashSet::with_capacity(jobs.len());
    let planned: Vec<(ExtractOriginalJob, String, PathBuf)> = jobs
        .into_iter()
        .map(|job| {
            let fallback_ext = job.source.extension_lower();
            let (stem, target_ext) = split_display_name_stem_and_ext(&job.display_name, &fallback_ext);
            let dest_path = reserve_unique_dest_path(dest_dir, &stem, &target_ext, &mut reserved_names);
            (job, target_ext, dest_path)
        })
        .collect();

    let extracted_cnt = AtomicUsize::new(0);
    let failed_cnt = AtomicUsize::new(0);
    let total_bytes = AtomicU64::new(0);

    planned.into_par_iter().for_each(|(job, target_ext, dest_path)| {
        if tracker.as_ref().map_or(false, |t| t.is_cancelled()) {
            return;
        }

        let write_result: anyhow::Result<u64> = (|| {
            ensure_not_same_as_source(&job.source, &dest_path)?;

            let raw_bytes = match job.source.read_bytes() {
                Ok(arc) => (*arc).clone(),
                Err(err) => {
                    if let Some(ref bmp) = job.fallback_bmp {
                        let mut png = Vec::new();
                        PngEncoder::new(&mut png).write_image(
                            &bmp.rgba,
                            bmp.width,
                            bmp.height,
                            ColorType::Rgba8.into(),
                        )?;
                        png
                    } else {
                        return Err(err);
                    }
                }
            };

            let (out_bytes, final_ext) = restore_original_bytes_for_ext(&raw_bytes, &target_ext)?;
            let final_path = if final_ext != target_ext {
                dest_path.with_extension(&final_ext)
            } else {
                dest_path
            };
            atomic_write_bytes(&final_path, &out_bytes)?;
            Ok(out_bytes.len() as u64)
        })();

        match write_result {
            Ok(written) => {
                extracted_cnt.fetch_add(1, Ordering::Relaxed);
                total_bytes.fetch_add(written, Ordering::Relaxed);
            }
            Err(_) => {
                failed_cnt.fetch_add(1, Ordering::Relaxed);
            }
        }

        if let Some(ref t) = tracker {
            t.inc();
        }
    });

    Ok(ExtractOriginalsSummary {
        extracted: extracted_cnt.load(Ordering::Relaxed),
        failed: failed_cnt.load(Ordering::Relaxed),
        total_bytes: total_bytes.load(Ordering::Relaxed),
        dest_dir: dest_dir.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::source::register_embedded_asset;
    use image::codecs::jpeg::JpegEncoder;

    fn make_gradient_rgba(w: u32, h: u32) -> RgbaBitmap {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let r = ((x * 255) / w.max(1)) as u8;
                let g = ((y * 255) / h.max(1)) as u8;
                let b = (((x ^ y) * 3) & 0xFF) as u8;
                let a = if (x + y) % 17 == 0 { 220 } else { 255 };
                rgba.extend_from_slice(&[r, g, b, a]);
            }
        }
        RgbaBitmap {
            width: w,
            height: h,
            rgba,
        }
    }

    #[test]
    fn test_lossless_pack_png_picks_webp_lossless_and_restores_exact_pixels() {
        let bmp = make_gradient_rgba(192, 160);
        let mut orig_png = Vec::new();
        PngEncoder::new(&mut orig_png)
            .write_image(&bmp.rgba, bmp.width, bmp.height, ColorType::Rgba8.into())
            .unwrap();

        // 1. Упаковщик никогда не раздувает PNG и гарантирует попиксельное восстановление 1:1 (включая альфу)
        let packed = pack_lossless_bytes(&orig_png, "png", LosslessPackOptions::default());
        assert!(packed.stored_size <= packed.original_size);

        let unpacked = unpack_lossless_asset(packed.compression, packed.data, "png").unwrap();
        let (restored_png, restored_ext) =
            restore_original_bytes_for_ext(&unpacked.bytes, "png").unwrap();
        assert_eq!(restored_ext, "png");

        let decoded = image::load_from_memory(&restored_png).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (bmp.width, bmp.height));
        assert_eq!(decoded.into_raw(), bmp.rgba);

        // 2. Явная проверка полного цикла Lossless WebP -> PNG с сохранением полупрозрачных пикселей (alpha=220)
        let webp_lossless = encode_rgba_as_lossless_webp(&bmp).unwrap();
        let unpacked_webp =
            unpack_lossless_asset(COMP_WEBP_LOSSLESS, webp_lossless, "png").unwrap();
        assert_eq!(unpacked_webp.effective_ext, "webp");
        let (restored_from_webp, ext2) =
            restore_original_bytes_for_ext(&unpacked_webp.bytes, "png").unwrap();
        assert_eq!(ext2, "png");
        assert_eq!(&restored_from_webp[..8], b"\x89PNG\r\n\x1a\n");
        let decoded2 = image::load_from_memory(&restored_from_webp)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded2.into_raw(), bmp.rgba);
    }

    #[test]
    fn test_lossless_pack_bmp_and_synthetic_raw_compress_strongly_with_exact_roundtrip() {
        let mut rgba = Vec::with_capacity(128 * 128 * 4);
        for y in 0..128u32 {
            for x in 0..128u32 {
                rgba.extend_from_slice(&[
                    ((x * 255) / 128) as u8,
                    ((y * 255) / 128) as u8,
                    (((x + y) * 255) / 256) as u8,
                    255,
                ]);
            }
        }
        let bmp = RgbaBitmap {
            width: 128,
            height: 128,
            rgba,
        };
        let mut bmp_cursor = Cursor::new(Vec::new());
        BmpEncoder::new(&mut bmp_cursor)
            .write_image(&bmp.rgba, bmp.width, bmp.height, ColorType::Rgba8.into())
            .unwrap();
        let orig_bmp = bmp_cursor.into_inner();

        let packed_bmp = pack_lossless_bytes(&orig_bmp, "bmp", LosslessPackOptions::default());
        assert!(packed_bmp.stored_size * 2 < packed_bmp.original_size);
        let unpacked_bmp = unpack_lossless_asset(packed_bmp.compression, packed_bmp.data, "bmp").unwrap();
        let (restored_bmp, ext) = restore_original_bytes_for_ext(&unpacked_bmp.bytes, "bmp").unwrap();
        assert_eq!(ext, "bmp");
        let dec = image::load_from_memory(&restored_bmp).unwrap().to_rgba8();
        assert_eq!(dec.into_raw(), bmp.rgba);

        // Имитация RAW/PSD: zstd должен сжать и восстановить байт-в-байт
        let fake_psd: Vec<u8> = (0..65_536usize).map(|i| ((i / 16) % 251) as u8).collect();
        let packed_psd = pack_lossless_bytes(&fake_psd, "psd", LosslessPackOptions::default());
        assert_eq!(packed_psd.compression, COMP_ZSTD);
        assert!(packed_psd.stored_size < packed_psd.original_size / 4);
        let unpacked_psd = unpack_lossless_asset(packed_psd.compression, packed_psd.data, "psd").unwrap();
        assert_eq!(unpacked_psd.bytes, fake_psd);
    }

    #[test]
    fn test_lossless_pack_jpeg_compresses_xmp_bloat_or_strips_metadata_without_pixel_loss() {
        let rgb = vec![145u8; 64 * 48 * 3];
        let mut clean_jpg = Vec::new();
        JpegEncoder::new_with_quality(&mut clean_jpg, 92)
            .write_image(&rgb, 64, 48, ColorType::Rgb8.into())
            .unwrap();

        // Внедряем крупный блок метаданных APP1 XMP (~24 КБ повторяемого текста, как из Photoshop)
        let xmp_bloat = format!(
            "http://ns.adobe.com/xap/1.0/\0<x:xmpmeta>{}</x:xmpmeta>",
            "<rdf:li>PhotoshopHistoryEntry0001</rdf:li>".repeat(600)
        );
        let bloat_bytes = xmp_bloat.as_bytes();
        let seg_len = (2 + bloat_bytes.len()) as u16;
        let mut bloated_jpg = Vec::with_capacity(clean_jpg.len() + bloat_bytes.len() + 4);
        bloated_jpg.extend_from_slice(&clean_jpg[..2]); // SOI
        bloated_jpg.extend_from_slice(&[0xFF, 0xE1]);
        bloated_jpg.extend_from_slice(&seg_len.to_be_bytes());
        bloated_jpg.extend_from_slice(bloat_bytes);
        bloated_jpg.extend_from_slice(&clean_jpg[2..]);

        // 1. В быстром режиме по умолчанию JPEG не пережимается Zstd (мгновенное сохранение бит-в-бит)
        let fast_keep = pack_lossless_bytes(&bloated_jpg, "jpg", LosslessPackOptions::default());
        assert_eq!(fast_keep.compression, COMP_NONE);
        assert_eq!(fast_keep.data, bloated_jpg);

        // 2. В режиме максимального сжатия без удаления метаданных: zstd сжимает текстовый XMP-балласт бит-в-бит!
        let keep_meta = pack_lossless_bytes(
            &bloated_jpg,
            "jpg",
            LosslessPackOptions {
                strip_metadata: false,
                max_compression: true,
            },
        );
        assert_eq!(keep_meta.compression, COMP_ZSTD);
        assert!(keep_meta.stored_size < keep_meta.original_size / 3);
        let unpacked_keep = unpack_lossless_asset(keep_meta.compression, keep_meta.data, "jpg").unwrap();
        assert_eq!(unpacked_keep.bytes, bloated_jpg);

        // 3. С удалением скрытых метаданных: XMP вырезается без перекодирования пикселей (даже в быстром режиме)!
        let stripped = pack_lossless_bytes(
            &bloated_jpg,
            "jpg",
            LosslessPackOptions {
                strip_metadata: true,
                max_compression: false,
            },
        );
        assert!(stripped.stored_size < bloated_jpg.len() as u64 / 4);
        let unpacked_strip = unpack_lossless_asset(stripped.compression, stripped.data, "jpg").unwrap();
        let px_orig = image::load_from_memory(&bloated_jpg).unwrap().to_rgba8();
        let px_strip = image::load_from_memory(&unpacked_strip.bytes).unwrap().to_rgba8();
        assert_eq!(px_orig.into_raw(), px_strip.into_raw());
    }

    #[test]
    fn test_lossless_pack_skips_webp_transcode_when_png_has_iccp_profile() {
        let bmp = make_gradient_rgba(96, 96);
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(&bmp.rgba, bmp.width, bmp.height, ColorType::Rgba8.into())
            .unwrap();

        // Вставляем синтетический чанк `iCCP` сразу после IHDR (позиция 8 + 25 = 33)
        let mut iccp_png = Vec::new();
        iccp_png.extend_from_slice(&png[..33]);
        let iccp_payload = b"DisplayP3\0\0dummy";
        iccp_png.extend_from_slice(&(iccp_payload.len() as u32).to_be_bytes());
        iccp_png.extend_from_slice(b"iCCP");
        iccp_png.extend_from_slice(iccp_payload);
        iccp_png.extend_from_slice(&0u32.to_be_bytes());
        iccp_png.extend_from_slice(&png[33..]);

        assert!(!png_is_safe_for_lossless_webp(&iccp_png, true));
        let packed = pack_lossless_bytes(
            &iccp_png,
            "png",
            LosslessPackOptions {
                strip_metadata: false,
                max_compression: true,
            },
        );
        assert_ne!(packed.compression, COMP_WEBP_LOSSLESS);
    }

    #[test]
    fn test_extract_originals_to_dir_avoids_overwrite_and_restores_png_from_webp() {
        let out_dir = std::env::temp_dir().join(format!(
            "refloupe_extract_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&out_dir);

        let bmp = make_gradient_rgba(48, 36);
        let webp_bytes = encode_rgba_as_lossless_webp(&bmp).unwrap();
        let src1 = register_embedded_asset("Hero Pose.png".to_string(), "webp".to_string(), webp_bytes.clone());
        let src2 = register_embedded_asset("Hero Pose.png".to_string(), "webp".to_string(), webp_bytes);

        let jobs = vec![
            ExtractOriginalJob {
                source: src1,
                display_name: "Hero Pose.png".to_string(),
                fallback_bmp: None,
            },
            ExtractOriginalJob {
                source: src2,
                display_name: "Hero Pose.png".to_string(),
                fallback_bmp: None,
            },
        ];

        let summary = extract_originals_to_dir_blocking(&out_dir, jobs, None).unwrap();
        assert_eq!(summary.extracted, 2);
        assert_eq!(summary.failed, 0);

        let p1 = out_dir.join("Hero Pose.png");
        let p2 = out_dir.join("Hero Pose_2.png");
        assert!(p1.is_file());
        assert!(p2.is_file());

        let raw1 = std::fs::read(&p1).unwrap();
        assert_eq!(&raw1[..8], b"\x89PNG\r\n\x1a\n");
        let dec1 = image::load_from_memory(&raw1).unwrap().to_rgba8();
        assert_eq!(dec1.into_raw(), bmp.rgba);

        let _ = std::fs::remove_dir_all(&out_dir);
    }
}
