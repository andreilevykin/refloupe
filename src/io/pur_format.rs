#![allow(dead_code)]

use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::Arc;

use flate2::read::ZlibDecoder;
use glam::Vec2;
use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder};
use rayon::prelude::*;

use crate::canvas::importer::ImportProgressTracker;
use crate::canvas::item::CanvasItem;
use crate::canvas::layout::{
    compute_drop_grid_positions, initial_canvas_display_size, DEFAULT_LAYOUT_GAP,
};
use crate::io::dedup::{DedupMode, DedupRegistry};
use crate::io::formats::{
    build_lod_pyramid, decode_for_canvas_lod, decode_static_image, inspect_jpeg_stream, LodPyramid,
    RgbaBitmap,
};
use crate::io::project_rfb::{LoadedProjectScene, ProjectStorageMode};
use crate::io::source::{register_embedded_asset, MediaSource};

/// Сигнатура бинарного контейнера Legacy `.pur`, экспортируемого и читаемого `RefLoupe` с сохранением координат, масштаба, поворота и обрезки.
const REFLOUPE_PUR_V1_MAGIC: &[u8; 8] = b"PUREREF1";

/// Извлечённый бинарный ресурс из потока `.pur` с его точным диапазоном байтов в исходном файле.
#[derive(Debug, Clone)]
pub struct CarvedPurBlob {
    pub ext: &'static str,
    pub byte_range: (usize, usize),
    pub data: Vec<u8>,
}

/// Читает сцену `.pur` без внешнего трекера прогресса.
pub fn load_pur_scene_blocking(path: &Path) -> anyhow::Result<LoadedProjectScene> {
    load_pur_scene_with_progress_blocking(path, None)
}

/// Многопоточно читает сцену `.pur` на всех ядрах CPU (`rayon`) с отчётом о прогрессе и поддержкой отмены:
/// 1. Структурированные сцены `PUREREF1` восстанавливают точные позиции, масштабы, повороты и обрезку.
/// 2. Классические сцены PureRef `1.x` (`Qt QDataStream`) и контейнеры PureRef `2.x` (включая `zlib`/`zstd`-блоки)
///    извлекают оригиналы по префиксам длины `QByteArray`/чанков без обрезки прогрессивных JPEG,
///    мгновенно ищут матрицы координат `QTransform` вне диапазонов картинок и параллельно строят `LodPyramid`.
pub fn load_pur_scene_with_progress_blocking(
    path: &Path,
    tracker: Option<&ImportProgressTracker>,
) -> anyhow::Result<LoadedProjectScene> {
    let raw = std::fs::read(path)?;
    if raw.len() < 12 {
        anyhow::bail!("Файл .pur пуст или повреждён");
    }

    if raw.starts_with(REFLOUPE_PUR_V1_MAGIC) {
        return load_structured_pur_v1(path, &raw, tracker);
    }

    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("scene.pur");

    if let Some(t) = tracker {
        t.set_phase(format!("Индексация «{}»...", fname), 0);
    }

    let is_probable_pur2 = detect_pureref_v2_header(&raw);
    let carved_blobs = carve_embedded_images_with_ranges(&raw);

    if carved_blobs.is_empty() {
        anyhow::bail!(
            "В файле .pur не обнаружено встроенных изображений (возможно, сцена хранит только внешние ссылки)"
        );
    }

    let total_blobs = carved_blobs.len();
    if let Some(t) = tracker {
        t.set_phase(format!("Декодирование «{}»", fname), total_blobs);
    }

    // Ищем матрицы координат QTransform ТОЛЬКО в метаданных вне тел JPEG/PNG (ускорение в тысячи раз!)
    let hint_positions = if !is_probable_pur2 {
        let excluded: Vec<(usize, usize)> = carved_blobs.iter().map(|b| b.byte_range).collect();
        try_extract_qdatastream_positions_outside_blobs(&raw, &excluded, total_blobs)
    } else {
        None
    };

    // Параллельное декодирование всех референсов на всех ядрах CPU с аппаратным downscale для LOD
    let decoded_parallel: Vec<Option<(String, String, Vec<u8>, (u32, u32), Arc<LodPyramid>)>> =
        carved_blobs
            .into_par_iter()
            .enumerate()
            .map(|(idx, blob)| {
                if tracker.map_or(false, |t| t.is_cancelled()) {
                    return None;
                }
                let out = decode_for_canvas_lod(blob.ext, &blob.data)
                    .ok()
                    .map(|(orig_dims, scaled_bmp)| {
                        let lod = Arc::new(build_lod_pyramid(&scaled_bmp));
                        let label = format!("pur_ref_{:03}.{}", idx + 1, blob.ext);
                        (label, blob.ext.to_string(), blob.data, orig_dims, lod)
                    });
                if let Some(t) = tracker {
                    t.inc();
                }
                out
            })
            .collect();

    if tracker.map_or(false, |t| t.is_cancelled()) {
        anyhow::bail!("Загрузка сцены .pur отменена пользователем");
    }

    let mut decoded_entries = Vec::with_capacity(total_blobs);
    let mut dedup_registry = DedupRegistry::new();

    for entry in decoded_parallel.into_iter().flatten() {
        let (label, ext, img_bytes, orig_dims, lod) = entry;
        let byte_len = img_bytes.len() as u64;
        let _ = dedup_registry.accept_raw_bytes(DedupMode::Off, &img_bytes);
        let ref_bmp = lod.preview_bmp.as_ref().unwrap_or(&lod.thumb_bmp);
        let _ = dedup_registry.accept_decoded_rgba(
            DedupMode::Off,
            &ref_bmp.rgba,
            ref_bmp.width,
            ref_bmp.height,
        );
        let src = register_embedded_asset(label, ext, img_bytes);
        decoded_entries.push((src, orig_dims, byte_len, lod));
    }

    if decoded_entries.is_empty() {
        anyhow::bail!("Не удалось декодировать встроенные изображения из файла .pur");
    }

    let sizes: Vec<Vec2> = decoded_entries
        .iter()
        .map(|(_, (w, h), _, _)| initial_canvas_display_size(*w, *h))
        .collect();

    let positions = match hint_positions {
        Some(pos_vec) if pos_vec.len() == sizes.len() => pos_vec,
        _ => compute_drop_grid_positions(Vec2::new(600.0, 400.0), &sizes, DEFAULT_LAYOUT_GAP),
    };

    let mut items = Vec::with_capacity(decoded_entries.len());
    for (i, (((src, orig_dims, byte_len, lod), pos), sz)) in decoded_entries
        .into_iter()
        .zip(positions.into_iter())
        .zip(sizes.into_iter())
        .enumerate()
    {
        let id = (i + 1) as u64;
        items.push(CanvasItem::new(
            id,
            src,
            pos,
            sz,
            orig_dims,
            byte_len,
            id as i64,
            lod,
        ));
    }

    let ver_note = if is_probable_pur2 {
        "PureRef 2.x"
    } else {
        "PureRef 1.x"
    };
    let status_summary = format!(
        "Импортирован «{}» [{}]: {} фото",
        fname,
        ver_note,
        items.len()
    );

    Ok(LoadedProjectScene {
        project_path: None,
        storage_mode: ProjectStorageMode::EmbedAll,
        items,
        annotations: Vec::new(),
        camera_offset: Vec2::new(64.0, 64.0),
        camera_zoom: 1.0,
        dedup_mode: DedupMode::ExactOnly,
        dedup_registry,
        magnetic_snap_enabled: true,
        status_summary,
    })
}

/// Экспортирует текущую сцену холста в файл `.pur` (со встроенными PNG-оригиналами, координатами и трансформациями).
pub fn export_legacy_pur_blocking(
    dest_path: &Path,
    items: Vec<CanvasItem>,
    camera_offset: Vec2,
    camera_zoom: f32,
) -> anyhow::Result<u64> {
    let mut out = Vec::with_capacity(items.len() * 64 * 1024 + 128);

    out.extend_from_slice(REFLOUPE_PUR_V1_MAGIC);
    out.extend_from_slice(&11u16.to_be_bytes());
    out.extend_from_slice(&camera_offset.x.to_be_bytes());
    out.extend_from_slice(&camera_offset.y.to_be_bytes());
    out.extend_from_slice(&camera_zoom.to_be_bytes());
    out.extend_from_slice(&(items.len() as u32).to_be_bytes());

    for item in &items {
        let png_payload = encode_item_as_png_bytes(item)?;
        let label_bytes = item.source.display_name().into_bytes();

        out.extend_from_slice(&item.id.to_be_bytes());
        out.extend_from_slice(&item.z_index.to_be_bytes());
        out.extend_from_slice(&item.position.x.to_be_bytes());
        out.extend_from_slice(&item.position.y.to_be_bytes());
        out.extend_from_slice(&item.size.x.to_be_bytes());
        out.extend_from_slice(&item.size.y.to_be_bytes());
        out.extend_from_slice(&item.uncropped_size.x.to_be_bytes());
        out.extend_from_slice(&item.uncropped_size.y.to_be_bytes());
        out.extend_from_slice(&item.rotation_deg.to_be_bytes());
        out.push(u8::from(item.flip_x));
        out.push(u8::from(item.flip_y));
        for c in item.crop_uv {
            out.extend_from_slice(&c.to_be_bytes());
        }

        out.extend_from_slice(&(label_bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(&label_bytes);

        out.extend_from_slice(&(png_payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&png_payload);
    }

    crate::io::atomic_write::ensure_not_in_sources(items.iter().map(|i| &i.source), dest_path)?;
    crate::io::atomic_write::atomic_write_bytes(dest_path, &out)?;
    Ok(out.len() as u64)
}

fn load_structured_pur_v1(
    path: &Path,
    raw: &[u8],
    tracker: Option<&ImportProgressTracker>,
) -> anyhow::Result<LoadedProjectScene> {
    let mut pos = REFLOUPE_PUR_V1_MAGIC.len();
    let _ver = read_u16_be(raw, &mut pos)?;
    let cam_x = read_f32_be(raw, &mut pos)?;
    let cam_y = read_f32_be(raw, &mut pos)?;
    let cam_zoom = read_f32_be(raw, &mut pos)?;
    let count = read_u32_be(raw, &mut pos)? as usize;

    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("scene.pur");
    if let Some(t) = tracker {
        t.set_phase(format!("Открытие «{}»", fname), count);
    }

    struct RawStructuredRecord {
        id: u64,
        z_index: i64,
        px: f32,
        py: f32,
        sw: f32,
        sh: f32,
        uw: f32,
        uh: f32,
        rot: f32,
        flip_x: bool,
        flip_y: bool,
        crop_uv: [f32; 4],
        label: String,
        img_bytes: Vec<u8>,
    }

    let mut records = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let id = read_u64_be(raw, &mut pos)?;
        let z_index = read_i64_be(raw, &mut pos)?;
        let px = read_f32_be(raw, &mut pos)?;
        let py = read_f32_be(raw, &mut pos)?;
        let sw = read_f32_be(raw, &mut pos)?;
        let sh = read_f32_be(raw, &mut pos)?;
        let uw = read_f32_be(raw, &mut pos)?;
        let uh = read_f32_be(raw, &mut pos)?;
        let rot = read_f32_be(raw, &mut pos)?;
        let flip_x = read_u8(raw, &mut pos)? != 0;
        let flip_y = read_u8(raw, &mut pos)? != 0;
        let crop_uv = [
            read_f32_be(raw, &mut pos)?,
            read_f32_be(raw, &mut pos)?,
            read_f32_be(raw, &mut pos)?,
            read_f32_be(raw, &mut pos)?,
        ];

        let label_len = read_u32_be(raw, &mut pos)? as usize;
        if pos + label_len > raw.len() {
            anyhow::bail!("Повреждённое имя ресурса в .pur");
        }
        let label = String::from_utf8_lossy(&raw[pos..pos + label_len]).into_owned();
        pos += label_len;

        let img_len = read_u32_be(raw, &mut pos)? as usize;
        if pos + img_len > raw.len() {
            anyhow::bail!("Обрезанный блок изображения в .pur");
        }
        let img_bytes = raw[pos..pos + img_len].to_vec();
        pos += img_len;

        records.push(RawStructuredRecord {
            id,
            z_index,
            px,
            py,
            sw,
            sh,
            uw,
            uh,
            rot,
            flip_x,
            flip_y,
            crop_uv,
            label,
            img_bytes,
        });
    }

    let decoded_vec: Vec<Option<(RawStructuredRecord, (u32, u32), Arc<LodPyramid>)>> = records
        .into_par_iter()
        .map(|rec| {
            if tracker.map_or(false, |t| t.is_cancelled()) {
                return None;
            }
            let res = decode_for_canvas_lod("png", &rec.img_bytes)
                .ok()
                .map(|(orig_dims, scaled_bmp)| {
                    let lod = Arc::new(build_lod_pyramid(&scaled_bmp));
                    (rec, orig_dims, lod)
                });
            if let Some(t) = tracker {
                t.inc();
            }
            res
        })
        .collect();

    if tracker.map_or(false, |t| t.is_cancelled()) {
        anyhow::bail!("Загрузка отменена пользователем");
    }

    let mut items = Vec::with_capacity(decoded_vec.len());
    let mut dedup_registry = DedupRegistry::new();

    for (rec, orig_dims, lod) in decoded_vec.into_iter().flatten() {
        let img_len = rec.img_bytes.len() as u64;
        let _ = dedup_registry.accept_raw_bytes(DedupMode::Off, &rec.img_bytes);
        let ref_bmp = lod.preview_bmp.as_ref().unwrap_or(&lod.thumb_bmp);
        let _ = dedup_registry.accept_decoded_rgba(
            DedupMode::Off,
            &ref_bmp.rgba,
            ref_bmp.width,
            ref_bmp.height,
        );
        let src = register_embedded_asset(rec.label, "png".to_string(), rec.img_bytes);
        let mut item = CanvasItem::new(
            rec.id,
            src,
            Vec2::new(rec.px, rec.py),
            Vec2::new(rec.sw, rec.sh),
            orig_dims,
            img_len,
            rec.z_index,
            lod,
        );
        item.uncropped_size = Vec2::new(rec.uw.max(16.0), rec.uh.max(16.0));
        item.rotation_deg = rec.rot;
        item.flip_x = rec.flip_x;
        item.flip_y = rec.flip_y;
        item.crop_uv = rec.crop_uv;
        item.refresh_transform_cache(false);
        items.push(item);
    }

    Ok(LoadedProjectScene {
        project_path: None,
        storage_mode: ProjectStorageMode::EmbedAll,
        status_summary: format!("Открыта сцена «{}» ({} фото)", fname, items.len()),
        items,
        annotations: Vec::new(),
        camera_offset: Vec2::new(cam_x, cam_y),
        camera_zoom: cam_zoom.clamp(0.02, 32.0),
        dedup_mode: DedupMode::ExactOnly,
        dedup_registry,
        magnetic_snap_enabled: true,
    })
}

fn encode_item_as_png_bytes(item: &CanvasItem) -> anyhow::Result<Vec<u8>> {
    if !item.missing_source && item.source.extension_lower() == "png" {
        if let Ok(raw) = item.source.read_bytes() {
            return Ok((*raw).clone());
        }
    }

    let bmp: RgbaBitmap = match &item.source {
        MediaSource::Clipboard { .. } => item.best_in_memory_bitmap().clone(),
        _ if !item.missing_source => {
            if let Ok(raw) = item.source.read_bytes() {
                decode_static_image(&item.source.extension_lower(), &raw)
                    .unwrap_or_else(|_| item.best_in_memory_bitmap().clone())
            } else {
                item.best_in_memory_bitmap().clone()
            }
        }
        _ => item.best_in_memory_bitmap().clone(),
    };

    let mut png = Vec::new();
    PngEncoder::new(&mut png).write_image(
        &bmp.rgba,
        bmp.width,
        bmp.height,
        ColorType::Rgba8.into(),
    )?;
    Ok(png)
}

// ---------------------------------------------------------------------------
// Бинарный сканер встроенных оригиналов из файлов PureRef 1.x и PureRef 2.x
// ---------------------------------------------------------------------------

fn detect_pureref_v2_header(raw: &[u8]) -> bool {
    if raw.len() >= 16 {
        let head = &raw[..16.min(raw.len())];
        if head.windows(7).any(|w| w.eq_ignore_ascii_case(b"pureref")) {
            let v_bytes = &raw[..32.min(raw.len())];
            if v_bytes.windows(2).any(|w| w == b"2.") {
                return true;
            }
        }
        let be_ver = u16::from_be_bytes([raw[0], raw[1]]);
        if be_ver > 20 {
            return true;
        }
    }
    false
}

/// Извлекает встроенные изображения (`PNG`, `JPEG`, `WebP`, `GIF`) без диапазонов (совместимая обёртка).
pub fn carve_embedded_images_from_pur(raw: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    carve_embedded_images_with_ranges(raw)
        .into_iter()
        .map(|b| (b.ext, b.data))
        .collect()
}

/// Извлекает встроенные оригиналы с их байтовыми диапазонами как из прямого потока `.pur`,
/// так и из сжатых `qCompress`/`zlib` и `zstd`-блоков внутри PureRef 1.x и 2.x.
pub fn carve_embedded_images_with_ranges(raw: &[u8]) -> Vec<CarvedPurBlob> {
    let mut found = Vec::new();
    scan_buffer_for_images(raw, &mut found, true);

    // Если в верхнем потоке нашлась максимум 1 превью-иконка заголовка (характерно для сжатых сцен PureRef 2.x),
    // проверяем сжатые блоки `zlib` (`0x78 0x01/0x5E/0x9C/0xDA`) и `zstd` (`0x28 0xB5 0x2F 0xFD`).
    if found.len() <= 1 {
        let mut compressed_carved = Vec::new();
        let mut i = 0usize;
        let mut tried_blocks = 0usize;

        while i + 16 < raw.len() && tried_blocks < 512 {
            // 1. Zstd frame (`28 B5 2F FD`)
            if raw[i..i + 4] == [0x28, 0xB5, 0x2F, 0xFD] {
                tried_blocks += 1;
                let mut dec = Vec::new();
                if let Ok(mut zdec) = zstd::stream::read::Decoder::new(&raw[i..]) {
                    if zdec
                        .by_ref()
                        .take(128 * 1024 * 1024)
                        .read_to_end(&mut dec)
                        .is_ok()
                        && dec.len() >= 64
                    {
                        let before = compressed_carved.len();
                        scan_buffer_for_images(&dec, &mut compressed_carved, false);
                        if compressed_carved.len() > before {
                            i += 64;
                            continue;
                        }
                    }
                }
            }

            // 2. Qt qCompress / zlib stream (`78 01 / 5E / 9C / DA`)
            if raw[i] == 0x78 && matches!(raw[i + 1], 0x01 | 0x5E | 0x9C | 0xDA) {
                tried_blocks += 1;
                let mut decoder = ZlibDecoder::new(&raw[i..]);
                let mut decompressed = Vec::new();
                if decoder
                    .by_ref()
                    .take(128 * 1024 * 1024)
                    .read_to_end(&mut decompressed)
                    .is_ok()
                    && decompressed.len() >= 64
                {
                    let before = compressed_carved.len();
                    scan_buffer_for_images(&decompressed, &mut compressed_carved, false);
                    if compressed_carved.len() > before {
                        i += 64;
                        continue;
                    }
                }
            }
            i += 1;
        }

        if compressed_carved.len() > found.len() {
            found = compressed_carved;
        }
    }

    found
}

fn try_prefixed_length_candidates(buf: &[u8], pos: usize) -> [Option<usize>; 2] {
    if pos < 4 {
        return [None, None];
    }
    let p4 = [buf[pos - 4], buf[pos - 3], buf[pos - 2], buf[pos - 1]];
    let be = u32::from_be_bytes(p4) as usize;
    let le = u32::from_le_bytes(p4) as usize;
    let valid = |len: usize| -> Option<usize> {
        if (64..=256 * 1024 * 1024).contains(&len) && pos.checked_add(len)? <= buf.len() {
            Some(len)
        } else {
            None
        }
    };
    [valid(be), if le != be { valid(le) } else { None }]
}

fn scan_buffer_for_images(buf: &[u8], out: &mut Vec<CarvedPurBlob>, record_outer_ranges: bool) {
    const PNG_HEADER: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    const PNG_IEND_TAIL: &[u8; 8] = b"IEND\xAE\x42\x60\x82";

    let mut pos = 0usize;
    while pos + 16 <= buf.len() {
        // 1. PNG (`89 50 4E 47 0D 0A 1A 0A` ... `IEND` + CRC)
        if pos + 33 <= buf.len() && &buf[pos..pos + 8] == PNG_HEADER {
            let mut png_len = None;
            for cand in try_prefixed_length_candidates(buf, pos).into_iter().flatten() {
                if cand >= 33 && &buf[pos + cand - 8..pos + cand] == PNG_IEND_TAIL {
                    png_len = Some(cand);
                    break;
                }
            }
            if png_len.is_none() {
                png_len = measure_png_stream(&buf[pos..]);
            }
            if let Some(end_pos) = png_len {
                let range = if record_outer_ranges {
                    (pos, pos + end_pos)
                } else {
                    (0, 0)
                };
                out.push(CarvedPurBlob {
                    ext: "png",
                    byte_range: range,
                    data: buf[pos..pos + end_pos].to_vec(),
                });
                pos += end_pos;
                continue;
            }
        }

        // 2. RIFF WEBP (`RIFF` <u32_le> `WEBP`)
        if pos + 16 <= buf.len()
            && &buf[pos..pos + 4] == b"RIFF"
            && &buf[pos + 8..pos + 12] == b"WEBP"
        {
            let riff_len =
                u32::from_le_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]])
                    as usize;
            let total = 8usize.saturating_add(riff_len);
            if riff_len >= 12 && pos + total <= buf.len() {
                let range = if record_outer_ranges {
                    (pos, pos + total)
                } else {
                    (0, 0)
                };
                out.push(CarvedPurBlob {
                    ext: "webp",
                    byte_range: range,
                    data: buf[pos..pos + total].to_vec(),
                });
                pos += total;
                continue;
            }
        }

        // 3. GIF (`GIF87a` / `GIF89a` с префиксом длины QByteArray / чанка)
        if pos + 32 <= buf.len()
            && (&buf[pos..pos + 6] == b"GIF89a" || &buf[pos..pos + 6] == b"GIF87a")
        {
            let mut gif_len = None;
            for cand in try_prefixed_length_candidates(buf, pos).into_iter().flatten() {
                if buf[pos + cand - 1] == 0x3B {
                    gif_len = Some(cand);
                    break;
                }
            }
            if let Some(end_pos) = gif_len {
                let range = if record_outer_ranges {
                    (pos, pos + end_pos)
                } else {
                    (0, 0)
                };
                out.push(CarvedPurBlob {
                    ext: "gif",
                    byte_range: range,
                    data: buf[pos..pos + end_pos].to_vec(),
                });
                pos += end_pos;
                continue;
            }
        }

        // 4. JPEG (`FF D8 FF <marker>` ... `FF D9`)
        if pos + 32 <= buf.len()
            && buf[pos] == 0xFF
            && buf[pos + 1] == 0xD8
            && buf[pos + 2] == 0xFF
            && (0xC0..=0xFE).contains(&buf[pos + 3])
            && !(0xD0..=0xD9).contains(&buf[pos + 3])
        {
            // (а) Мгновенная O(1) проверка 4-байтового префикса длины QByteArray (BE в PureRef 1.x) / чанка (LE в 2.x):
            // исключает любую раннюю обрезку на встроенных EXIF/MPF-превью и не тратит время на побайтовый скан!
            let mut fast_prefixed_end: Option<(usize, usize)> = None;
            for cand in try_prefixed_length_candidates(buf, pos).into_iter().flatten() {
                let tail_from = (pos + cand).saturating_sub(16).max(pos + 4);
                let tail = &buf[tail_from..pos + cand];
                if let Some(rel_eoi) = tail.windows(2).rposition(|w| w[0] == 0xFF && w[1] == 0xD9)
                {
                    let exact_len = (tail_from - pos) + rel_eoi + 2;
                    if let Some(info) = inspect_jpeg_stream(&buf[pos..pos + exact_len]) {
                        if info.width >= 8 && info.height >= 8 && info.has_eoi {
                            fast_prefixed_end = Some((exact_len, cand));
                            break;
                        }
                    }
                }
            }

            if let Some((exact_len, advance_len)) = fast_prefixed_end {
                let range = if record_outer_ranges {
                    (pos, pos + advance_len)
                } else {
                    (0, 0)
                };
                out.push(CarvedPurBlob {
                    ext: "jpg",
                    byte_range: range,
                    data: buf[pos..pos + exact_len].to_vec(),
                });
                pos += advance_len;
                continue;
            }

            // (б) Структурный разбор сегментов и прогрессивных сканов JPEG
            if let Some(end_pos) = measure_jpeg_stream(&buf[pos..]) {
                if let Some(info) = inspect_jpeg_stream(&buf[pos..pos + end_pos]) {
                    if info.width >= 8 && info.height >= 8 && info.has_eoi {
                        let range = if record_outer_ranges {
                            (pos, pos + end_pos)
                        } else {
                            (0, 0)
                        };
                        out.push(CarvedPurBlob {
                            ext: "jpg",
                            byte_range: range,
                            data: buf[pos..pos + end_pos].to_vec(),
                        });
                        pos += end_pos;
                        continue;
                    }
                } else if let Ok(reader) =
                    image::ImageReader::new(Cursor::new(&buf[pos..pos + end_pos]))
                        .with_guessed_format()
                {
                    if let Ok((w, h)) = reader.into_dimensions() {
                        if w >= 8 && h >= 8 {
                            let range = if record_outer_ranges {
                                (pos, pos + end_pos)
                            } else {
                                (0, 0)
                            };
                            out.push(CarvedPurBlob {
                                ext: "jpg",
                                byte_range: range,
                                data: buf[pos..pos + end_pos].to_vec(),
                            });
                            pos += end_pos;
                            continue;
                        }
                    }
                }
            }
        }

        pos += 1;
    }
}

fn measure_png_stream(slice: &[u8]) -> Option<usize> {
    let mut p = 8usize;
    while p + 12 <= slice.len() {
        let chunk_len =
            u32::from_be_bytes([slice[p], slice[p + 1], slice[p + 2], slice[p + 3]]) as usize;
        if chunk_len > 256 * 1024 * 1024 {
            return None;
        }
        let ctype = &slice[p + 4..p + 8];
        if !ctype.iter().all(|b| b.is_ascii_alphabetic()) {
            return None;
        }
        let next = p.checked_add(12)?.checked_add(chunk_len)?;
        if next > slice.len() {
            return None;
        }
        p = next;
        if ctype == b"IEND" {
            return Some(p);
        }
    }
    None
}

fn measure_jpeg_stream(slice: &[u8]) -> Option<usize> {
    let mut p = 2usize;
    let mut saw_sof = false;
    let mut saw_sos = false;

    while p + 2 <= slice.len() {
        if slice[p] != 0xFF {
            return None;
        }
        while p < slice.len() && slice[p] == 0xFF {
            p += 1;
        }
        if p >= slice.len() {
            return None;
        }
        let marker = slice[p];
        p += 1;

        if marker == 0xD9 {
            return if saw_sof && saw_sos { Some(p) } else { None };
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 || marker == 0xD8 {
            continue;
        }
        if matches!(
            marker,
            0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
        ) {
            saw_sof = true;
        }
        if p + 2 > slice.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([slice[p], slice[p + 1]]) as usize;
        if seg_len < 2 || p + seg_len > slice.len() {
            return None;
        }
        p += seg_len;

        // После заголовка SOS (0xDA) идут энтропийно-сжатые байты текущего скана
        if marker == 0xDA {
            saw_sos = true;
            while p + 1 < slice.len() {
                if slice[p] == 0xFF {
                    let mut look = p + 1;
                    while look < slice.len() && slice[look] == 0xFF {
                        look += 1;
                    }
                    if look >= slice.len() {
                        return None;
                    }
                    let m2 = slice[look];
                    if m2 == 0x00 || (0xD0..=0xD7).contains(&m2) {
                        p = look + 1;
                        continue;
                    }
                    if m2 == 0xD9 {
                        return if saw_sof { Some(look + 1) } else { None };
                    }
                    // Следующий структурный сегмент (например, DHT / SOS следующего прогрессивного скана)
                    p = look - 1;
                    break;
                }
                p += 1;
            }
        }
    }
    None
}

/// Извлекает мировые координаты `(dx, dy)` из матриц `QTransform` (`6 × f64 BE`) в файлах PureRef `1.10 / 1.11`,
/// сканируя ТОЛЬКО промежутки метаданных вне байтовых диапазонов изображений!
fn try_extract_qdatastream_positions_outside_blobs(
    raw: &[u8],
    excluded_ranges: &[(usize, usize)],
    expected_count: usize,
) -> Option<Vec<Vec2>> {
    if expected_count == 0 || raw.len() < 64 {
        return None;
    }

    let mut gaps: Vec<(usize, usize)> = Vec::with_capacity(excluded_ranges.len() + 1);
    let mut cursor = 0usize;
    for &(start, end) in excluded_ranges {
        if start > cursor && end > start {
            gaps.push((cursor, start));
            cursor = end.min(raw.len());
        }
    }
    if cursor < raw.len() {
        gaps.push((cursor, raw.len()));
    }

    let mut candidates = Vec::new();
    for (g_start, g_end) in gaps {
        if g_end.saturating_sub(g_start) < 48 {
            continue;
        }
        let slice = &raw[g_start..g_end];
        let mut i = 0usize;
        while i + 48 <= slice.len() {
            let m11 = f64::from_be_bytes(slice[i..i + 8].try_into().ok()?);
            let m12 = f64::from_be_bytes(slice[i + 8..i + 16].try_into().ok()?);
            let m21 = f64::from_be_bytes(slice[i + 16..i + 24].try_into().ok()?);
            let m22 = f64::from_be_bytes(slice[i + 24..i + 32].try_into().ok()?);
            let dx = f64::from_be_bytes(slice[i + 32..i + 40].try_into().ok()?);
            let dy = f64::from_be_bytes(slice[i + 40..i + 48].try_into().ok()?);

            let valid_rot_scale = m11.is_finite()
                && m12.is_finite()
                && m21.is_finite()
                && m22.is_finite()
                && dx.is_finite()
                && dy.is_finite()
                && (m11.abs() + m12.abs()) > 0.02
                && (m11.abs() + m12.abs()) < 100.0
                && ((m11 * m22 - m12 * m21).abs() > 0.0004)
                && ((m11 * m12 + m21 * m22).abs() < 0.01)
                && dx.abs() < 250_000.0
                && dy.abs() < 250_000.0;

            if valid_rot_scale {
                candidates.push(Vec2::new(dx as f32, dy as f32));
                i += 48;
                if candidates.len() > expected_count * 4 {
                    break;
                }
                continue;
            }
            i += 1;
        }
        if candidates.len() > expected_count * 4 {
            break;
        }
    }

    if candidates.len() == expected_count {
        Some(candidates)
    } else {
        None
    }
}

fn read_u8(buf: &[u8], pos: &mut usize) -> anyhow::Result<u8> {
    if *pos + 1 > buf.len() {
        anyhow::bail!("Unexpected EOF");
    }
    let v = buf[*pos];
    *pos += 1;
    Ok(v)
}

fn read_u16_be(buf: &[u8], pos: &mut usize) -> anyhow::Result<u16> {
    if *pos + 2 > buf.len() {
        anyhow::bail!("Unexpected EOF");
    }
    let v = u16::from_be_bytes([buf[*pos], buf[*pos + 1]]);
    *pos += 2;
    Ok(v)
}

fn read_u32_be(buf: &[u8], pos: &mut usize) -> anyhow::Result<u32> {
    if *pos + 4 > buf.len() {
        anyhow::bail!("Unexpected EOF");
    }
    let v = u32::from_be_bytes(buf[*pos..*pos + 4].try_into()?);
    *pos += 4;
    Ok(v)
}

fn read_u64_be(buf: &[u8], pos: &mut usize) -> anyhow::Result<u64> {
    if *pos + 8 > buf.len() {
        anyhow::bail!("Unexpected EOF");
    }
    let v = u64::from_be_bytes(buf[*pos..*pos + 8].try_into()?);
    *pos += 8;
    Ok(v)
}

fn read_i64_be(buf: &[u8], pos: &mut usize) -> anyhow::Result<i64> {
    if *pos + 8 > buf.len() {
        anyhow::bail!("Unexpected EOF");
    }
    let v = i64::from_be_bytes(buf[*pos..*pos + 8].try_into()?);
    *pos += 8;
    Ok(v)
}

fn read_f32_be(buf: &[u8], pos: &mut usize) -> anyhow::Result<f32> {
    if *pos + 4 > buf.len() {
        anyhow::bail!("Unexpected EOF");
    }
    let v = f32::from_be_bytes(buf[*pos..*pos + 4].try_into()?);
    *pos += 4;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;

    #[test]
    fn test_structured_pur_export_and_reload_roundtrip() {
        let tmp_pur = std::env::temp_dir().join("refloupe_legacy_test.pur");
        let bmp = RgbaBitmap {
            width: 24,
            height: 20,
            rgba: vec![210u8; 24 * 20 * 4],
        };
        let mut lod = build_lod_pyramid(&bmp);
        lod.in_memory_original = Some(Arc::new(bmp));

        let item = CanvasItem::new(
            1,
            MediaSource::Clipboard {
                id: 1,
                label: "concept.png".to_string(),
            },
            Vec2::new(300.0, 150.0),
            Vec2::new(240.0, 200.0),
            (24, 20),
            1920,
            1,
            Arc::new(lod),
        );

        let sz = export_legacy_pur_blocking(&tmp_pur, vec![item], Vec2::new(10.0, 20.0), 1.0)
            .unwrap();
        assert!(sz > 64);

        let tracker = ImportProgressTracker::new("Тест .pur");
        let loaded = load_pur_scene_with_progress_blocking(&tmp_pur, Some(&tracker)).unwrap();
        assert_eq!(loaded.items.len(), 1);
        assert!((loaded.items[0].position.x - 300.0).abs() < 1e-3);
        assert!((loaded.items[0].position.y - 150.0).abs() < 1e-3);

        let _ = std::fs::remove_file(&tmp_pur);
    }

    #[test]
    fn test_pur_v2_carver_extracts_embedded_png_and_qbytearray_jpeg_skipping_inner_exif_thumb() {
        let mut fake_pur = b"PureRef 2.1\0\x00\x00\x01\x02scene_header".to_vec();

        // 1. Встроенный PNG
        let rgba = vec![140u8; 16 * 16 * 4];
        let mut png_a = Vec::new();
        PngEncoder::new(&mut png_a)
            .write_image(&rgba, 16, 16, ColorType::Rgba8.into())
            .unwrap();
        fake_pur.extend_from_slice(&(png_a.len() as u32).to_be_bytes());
        fake_pur.extend_from_slice(&png_a);

        // 2. Встроенный JPEG с внутренним EXIF-миниатюрным JPEG внутри сегмента APP1 (FF E1)
        let rgb_thumb = vec![90u8; 16 * 16 * 3];
        let mut thumb_jpg = Vec::new();
        JpegEncoder::new_with_quality(&mut thumb_jpg, 75)
            .write_image(&rgb_thumb, 16, 16, ColorType::Rgb8.into())
            .unwrap();

        let rgb_main = vec![200u8; 48 * 64 * 3];
        let mut main_jpg = Vec::new();
        JpegEncoder::new_with_quality(&mut main_jpg, 90)
            .write_image(&rgb_main, 48, 64, ColorType::Rgb8.into())
            .unwrap();

        // Вшиваем APP1 с миниатюрой сразу после SOI главного JPEG
        let mut main_with_exif_thumb = Vec::new();
        main_with_exif_thumb.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
        let app1_len = (2 + 6 + thumb_jpg.len()) as u16;
        main_with_exif_thumb.extend_from_slice(&app1_len.to_be_bytes());
        main_with_exif_thumb.extend_from_slice(b"Exif\0\0");
        main_with_exif_thumb.extend_from_slice(&thumb_jpg);
        main_with_exif_thumb.extend_from_slice(&main_jpg[2..]);

        fake_pur.extend_from_slice(b"\x00\x00meta_sep\x00\x00");
        fake_pur.extend_from_slice(&(main_with_exif_thumb.len() as u32).to_be_bytes());
        fake_pur.extend_from_slice(&main_with_exif_thumb);

        let carved = carve_embedded_images_with_ranges(&fake_pur);
        // Должно извлечься ровно 2 оригинала (PNG + полный JPEG 48x64), без дублирования встроенной миниатюры EXIF!
        assert_eq!(carved.len(), 2);
        assert_eq!(carved[0].ext, "png");
        assert_eq!(carved[1].ext, "jpg");
        let info = inspect_jpeg_stream(&carved[1].data).unwrap();
        assert_eq!((info.width, info.height), (48, 64));
    }
}
