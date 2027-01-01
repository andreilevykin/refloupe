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
use crate::io::dedup::{compute_blake3, compute_dct_phash, DedupFingerprint, DedupMode, DedupRegistry};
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
    let extracted = extract_pur_scene_payload(&raw, is_probable_pur2);
    let carved_blobs = extracted.blobs;

    if carved_blobs.is_empty() {
        anyhow::bail!(
            "В файле .pur не обнаружено встроенных изображений (возможно, сцена хранит только внешние ссылки)"
        );
    }

    let total_blobs = carved_blobs.len();
    if let Some(t) = tracker {
        t.set_phase(format!("Декодирование «{}»", fname), total_blobs);
    }

    let hint_positions = extracted.position_hints;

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
        let exact_hash = Some(compute_blake3(&img_bytes));
        let ref_bmp = &lod.thumb_bmp;
        let visual_phash = if ref_bmp.width > 0 && ref_bmp.height > 0 {
            Some(compute_dct_phash(&ref_bmp.rgba, ref_bmp.width, ref_bmp.height))
        } else {
            None
        };
        let fp = DedupFingerprint {
            exact_hash,
            visual_phash,
        };
        dedup_registry.register_fingerprint(fp);
        let src = register_embedded_asset(label, ext, img_bytes);
        decoded_entries.push((src, orig_dims, byte_len, lod, fp));
    }

    if decoded_entries.is_empty() {
        anyhow::bail!("Не удалось декодировать встроенные изображения из файла .pur");
    }

    let sizes: Vec<Vec2> = decoded_entries
        .iter()
        .map(|(_, (w, h), _, _, _)| initial_canvas_display_size(*w, *h))
        .collect();

    let positions = match hint_positions {
        Some(pos_vec) if pos_vec.len() == sizes.len() => pos_vec,
        _ => compute_drop_grid_positions(Vec2::new(600.0, 400.0), &sizes, DEFAULT_LAYOUT_GAP),
    };

    let mut items = Vec::with_capacity(decoded_entries.len());
    for (i, (((src, orig_dims, byte_len, lod, fp), pos), sz)) in decoded_entries
        .into_iter()
        .zip(positions.into_iter())
        .zip(sizes.into_iter())
        .enumerate()
    {
        let id = (i + 1) as u64;
        let mut item = CanvasItem::new(
            id,
            src,
            pos,
            sz,
            orig_dims,
            byte_len,
            id as i64,
            lod,
        );
        item.dedup_fp = fp;
        items.push(item);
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
        let exact_hash = Some(compute_blake3(&rec.img_bytes));
        let ref_bmp = &lod.thumb_bmp;
        let visual_phash = if ref_bmp.width > 0 && ref_bmp.height > 0 {
            Some(compute_dct_phash(&ref_bmp.rgba, ref_bmp.width, ref_bmp.height))
        } else {
            None
        };
        let fp = DedupFingerprint {
            exact_hash,
            visual_phash,
        };
        dedup_registry.register_fingerprint(fp);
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
        item.dedup_fp = fp;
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

/// Максимальный размер одного распакованного сжатого блока `.pur` (защита от zip-бомб, но достаточно для 1000+ фото).
const MAX_DECOMPRESSED_BLOCK_BYTES: usize = 768 * 1024 * 1024;
/// Суммарный потолок распаковки по всем сжатым блокам одного `.pur`-файла (2 ГБ).
const MAX_TOTAL_DECOMPRESSED_BYTES: usize = 2 * 1024 * 1024 * 1024;

/// Результат разбора контейнера PureRef: чистые встроенные оригиналы и (если найдены) мировые координаты `QTransform`.
struct PurExtractionResult {
    blobs: Vec<CarvedPurBlob>,
    position_hints: Option<Vec<Vec2>>,
}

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

/// Извлекает встроенные оригиналы с их байтовыми диапазонами как из сжатых `zstd`/`zlib` (`qCompress`) блоков
/// PureRef 1.x / 2.x, так и из несжатых участков, отсекая мелкий заголовочный коллаж-превью и не сканируя
/// сырые stored-блоки внутри сжатых потоков (что ранее ломало крупные JPEG в полосы и серые квадраты).
pub fn carve_embedded_images_with_ranges(raw: &[u8]) -> Vec<CarvedPurBlob> {
    let is_pur2 = detect_pureref_v2_header(raw);
    extract_pur_scene_payload(raw, is_pur2).blobs
}

fn extract_pur_scene_payload(raw: &[u8], is_probable_pur2: bool) -> PurExtractionResult {
    let mut compressed_blobs: Vec<CarvedPurBlob> = Vec::new();
    let mut compressed_ranges: Vec<(usize, usize)> = Vec::new();
    let mut compressed_pos_hints: Option<Vec<Vec2>> = None;
    let mut total_decompressed_budget = 0usize;

    // Фаза 1: ВСЕГДА сначала распаковываем сжатые потоки `zstd` и `zlib`/`qCompress`!
    // В `zlib` несжимаемые JPEG > 64 КБ разбиваются на stored-блоки со служебным заголовком `00 FF FF 00 00`
    // каждые 65535 байт. Прямой скан сырого файла проскакивал через `FF FF 00` как через byte-stuffing JPEG,
    // выдавая битые кадры с цветными полосами и серыми полями — распаковка до скана полностью решает проблему.
    let mut i = 0usize;
    while i + 16 <= raw.len() && total_decompressed_budget < MAX_TOTAL_DECOMPRESSED_BYTES {
        // 1. Zstd frame (`28 B5 2F FD`) с точным измерением длины фрейма по RFC 8878
        if raw[i..i + 4] == [0x28, 0xB5, 0x2F, 0xFD] {
            if let Some(frame_len) = measure_zstd_frame(&raw[i..]) {
                let remaining_cap = MAX_TOTAL_DECOMPRESSED_BYTES
                    .saturating_sub(total_decompressed_budget)
                    .min(MAX_DECOMPRESSED_BLOCK_BYTES);
                if let Some(dec) = decode_zstd_exact_frame(&raw[i..i + frame_len], remaining_cap) {
                    total_decompressed_budget = total_decompressed_budget.saturating_add(dec.len());
                    if dec.len() >= 64 {
                        let mut local_blobs = Vec::new();
                        scan_buffer_for_images(&dec, &mut local_blobs, true);
                        if !local_blobs.is_empty() {
                            if !is_probable_pur2
                                && compressed_pos_hints.is_none()
                                && local_blobs.len() >= 2
                            {
                                let excl: Vec<(usize, usize)> =
                                    local_blobs.iter().map(|b| b.byte_range).collect();
                                compressed_pos_hints = try_extract_qdatastream_positions_outside_blobs(
                                    &dec,
                                    &excl,
                                    local_blobs.len(),
                                );
                            }
                            for mut b in local_blobs {
                                b.byte_range = (0, 0);
                                compressed_blobs.push(b);
                            }
                            compressed_ranges.push((i, i + frame_len));
                        }
                    }
                    i += frame_len;
                    continue;
                }
            }
        }

        // 2. Qt `qCompress` / `zlib` stream (`78 01 / 5E / 9C / DA`), исключая IDAT внутри несжатых PNG
        if raw[i] == 0x78
            && matches!(raw[i + 1], 0x01 | 0x5E | 0x9C | 0xDA)
            && !(i >= 4 && &raw[i - 4..i] == b"IDAT")
        {
            let remaining_cap = MAX_TOTAL_DECOMPRESSED_BYTES
                .saturating_sub(total_decompressed_budget)
                .min(MAX_DECOMPRESSED_BLOCK_BYTES);
            if let Some((dec, consumed)) = decode_zlib_stream_bounded(&raw[i..], remaining_cap) {
                if dec.len() >= 64 {
                    let mut local_blobs = Vec::new();
                    scan_buffer_for_images(&dec, &mut local_blobs, true);
                    if !local_blobs.is_empty() {
                        total_decompressed_budget =
                            total_decompressed_budget.saturating_add(dec.len());
                        if !is_probable_pur2
                            && compressed_pos_hints.is_none()
                            && local_blobs.len() >= 2
                        {
                            let excl: Vec<(usize, usize)> =
                                local_blobs.iter().map(|b| b.byte_range).collect();
                            compressed_pos_hints = try_extract_qdatastream_positions_outside_blobs(
                                &dec,
                                &excl,
                                local_blobs.len(),
                            );
                        }
                        for mut b in local_blobs {
                            b.byte_range = (0, 0);
                            compressed_blobs.push(b);
                        }
                        let end_pos = (i + consumed).min(raw.len());
                        compressed_ranges.push((i, end_pos));
                        i = end_pos.max(i + 2);
                        continue;
                    }
                }
                // Если это был валидный сжатый блок метаданных (>= 64 байт сжатых данных без картинок), перепрыгиваем его
                if consumed >= 64 {
                    i = (i + consumed).min(raw.len());
                    continue;
                }
            }
        }

        i += 1;
    }

    // Фаза 2: Сканируем только несжатые промежутки `raw` за пределами уже распакованных контейнеров
    let raw_gaps = invert_ranges(raw.len(), &compressed_ranges);
    let mut raw_blobs: Vec<CarvedPurBlob> = Vec::new();
    for (g_start, g_end) in raw_gaps {
        if g_end.saturating_sub(g_start) < 32 {
            continue;
        }
        let mut gap_blobs = Vec::new();
        scan_buffer_for_images(&raw[g_start..g_end], &mut gap_blobs, true);
        for mut b in gap_blobs {
            b.byte_range = (g_start + b.byte_range.0, g_start + b.byte_range.1);
            raw_blobs.push(b);
        }
    }

    // Фаза 3: Отсекаем мелкую заголовочную иконку-коллаж PureRef, если есть настоящие кадры сцены
    if !compressed_blobs.is_empty() {
        let first_comp_start = compressed_ranges
            .first()
            .map(|(s, _)| *s)
            .unwrap_or(usize::MAX);
        let header_blobs_count = raw_blobs
            .iter()
            .filter(|b| b.byte_range.0 < first_comp_start)
            .count();

        let filtered_raw: Vec<CarvedPurBlob> = raw_blobs
            .into_iter()
            .filter(|b| {
                // Если перед первым сжатым блоком лежит 1–2 картинки в заголовке — это превью-коллаж для Проводника
                !(header_blobs_count <= 2 && b.byte_range.0 < first_comp_start)
            })
            .collect();

        if filtered_raw.is_empty() {
            let hints = compressed_pos_hints.filter(|h| h.len() == compressed_blobs.len());
            return PurExtractionResult {
                blobs: compressed_blobs,
                position_hints: hints,
            };
        }

        let mut combined = filtered_raw;
        combined.extend(compressed_blobs);
        return PurExtractionResult {
            blobs: combined,
            position_hints: None,
        };
    }

    // Несжатый `.pur`: если в заголовке PureRef 2.x (< 4 КБ от начала) лежит мелкий коллаж-превью (< 64 КБ),
    // а далее идут полноценные кадры — отбрасываем заголовочную миниатюру
    if is_probable_pur2
        && raw_blobs.len() >= 2
        && raw_blobs[0].byte_range.0 < 4096
        && raw_blobs[0].data.len() < 64 * 1024
    {
        raw_blobs.remove(0);
    }

    let position_hints = if !is_probable_pur2 && !raw_blobs.is_empty() {
        let excluded: Vec<(usize, usize)> = raw_blobs.iter().map(|b| b.byte_range).collect();
        try_extract_qdatastream_positions_outside_blobs(raw, &excluded, raw_blobs.len())
    } else {
        None
    };

    PurExtractionResult {
        blobs: raw_blobs,
        position_hints,
    }
}

/// Строит дополняющие промежутки в `[0, total_len)` вне списка отсортированных интервалов `excluded`.
fn invert_ranges(total_len: usize, excluded: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut gaps = Vec::with_capacity(excluded.len() + 1);
    let mut cursor = 0usize;
    for &(start, end) in excluded {
        let s = start.min(total_len);
        let e = end.min(total_len);
        if s > cursor {
            gaps.push((cursor, s));
        }
        if e > cursor {
            cursor = e;
        }
    }
    if cursor < total_len {
        gaps.push((cursor, total_len));
    }
    gaps
}

/// Точно измеряет длину одного Zstandard-фрейма по спецификации RFC 8878 (заголовок + блоки + checksum),
/// чтобы передавать в `zstd::Decoder` чистый срез без хвостовых метаданных и мгновенно отсекать ложные совпадения.
fn measure_zstd_frame(slice: &[u8]) -> Option<usize> {
    if slice.len() < 9 || slice[0..4] != [0x28, 0xB5, 0x2F, 0xFD] {
        return None;
    }

    let fhd = slice[4];
    // Бит 3 (Reserved) по RFC 8878 обязан быть 0
    if (fhd & 0x08) != 0 {
        return None;
    }

    let fcs_flag = (fhd >> 6) & 0x03;
    let single_segment = ((fhd >> 5) & 0x01) != 0;
    let content_checksum = ((fhd >> 2) & 0x01) != 0;
    let dict_id_flag = (fhd & 0x03) as usize;

    let mut p = 5usize;
    if !single_segment {
        p = p.checked_add(1)?;
    }

    let dict_id_size = match dict_id_flag {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 4,
        _ => return None,
    };
    p = p.checked_add(dict_id_size)?;

    let fcs_size = if single_segment {
        match fcs_flag {
            0 => 1,
            1 => 2,
            2 => 4,
            3 => 8,
            _ => return None,
        }
    } else {
        match fcs_flag {
            0 => 0,
            1 => 2,
            2 => 4,
            3 => 8,
            _ => return None,
        }
    };
    p = p.checked_add(fcs_size)?;

    if p >= slice.len() {
        return None;
    }

    let mut block_count = 0usize;
    loop {
        if p + 3 > slice.len() || block_count > 65_536 {
            return None;
        }
        block_count += 1;
        let hdr = (slice[p] as u32) | ((slice[p + 1] as u32) << 8) | ((slice[p + 2] as u32) << 16);
        p += 3;

        let last_block = (hdr & 1) != 0;
        let block_type = (hdr >> 1) & 0x03;
        let block_size = (hdr >> 3) as usize;

        if block_size > 128 * 1024 {
            return None;
        }

        let payload_len = match block_type {
            0 => block_size, // Raw_Block
            1 => 1,          // RLE_Block
            2 => block_size, // Compressed_Block
            _ => return None, // Reserved
        };

        p = p.checked_add(payload_len)?;
        if p > slice.len() {
            return None;
        }

        if last_block {
            break;
        }
    }

    if content_checksum {
        p = p.checked_add(4)?;
        if p > slice.len() {
            return None;
        }
    }

    Some(p)
}

fn decode_zstd_exact_frame(frame_slice: &[u8], max_out: usize) -> Option<Vec<u8>> {
    if max_out < 64 {
        return None;
    }
    let mut zdec = zstd::stream::read::Decoder::new(frame_slice).ok()?;
    let mut out = Vec::new();
    let mut chunk = [0u8; 64 * 1024];

    loop {
        match zdec.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let allow = max_out.saturating_sub(out.len());
                if allow == 0 {
                    break;
                }
                out.extend_from_slice(&chunk[..n.min(allow)]);
                if out.len() >= max_out {
                    break;
                }
            }
            Err(_) => {
                // Если поток успел выдать валидные данные до хвостового сбоя — сохраняем их
                if out.len() >= 64 {
                    break;
                }
                return None;
            }
        }
    }

    if out.len() >= 64 {
        Some(out)
    } else {
        None
    }
}

fn decode_zlib_stream_bounded(slice: &[u8], max_out: usize) -> Option<(Vec<u8>, usize)> {
    if max_out < 64 {
        return None;
    }
    let mut decoder = ZlibDecoder::new(slice);
    let mut out = Vec::new();
    let mut chunk = [0u8; 64 * 1024];

    loop {
        match decoder.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let allow = max_out.saturating_sub(out.len());
                if allow == 0 {
                    break;
                }
                out.extend_from_slice(&chunk[..n.min(allow)]);
                if out.len() >= max_out {
                    break;
                }
            }
            Err(_) => return None,
        }
    }

    let consumed = decoder.total_in() as usize;
    if consumed >= 8 && out.len() >= 64 {
        Some((out, consumed))
    } else {
        None
    }
}

fn try_prefixed_length_candidates(buf: &[u8], pos: usize) -> [Option<usize>; 3] {
    if pos < 4 {
        return [None, None, None];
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
    let u64_le = if pos >= 8 && p4 == [0, 0, 0, 0] {
        let low = u32::from_le_bytes([buf[pos - 8], buf[pos - 7], buf[pos - 6], buf[pos - 5]])
            as usize;
        valid(low)
    } else {
        None
    };
    [valid(be), if le != be { valid(le) } else { None }, u64_le]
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
                    if png_ihdr_has_valid_size(&buf[pos..pos + cand]) {
                        png_len = Some(cand);
                        break;
                    }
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

        // 3. GIF (`GIF87a` / `GIF89a` — по префиксу длины или структурному разбору блоков до `0x3B`)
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
            if gif_len.is_none() {
                gif_len = measure_gif_stream(&buf[pos..]);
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
            // (а) Мгновенная O(1) проверка префикса длины QByteArray / чанка (u32 BE / u32 LE / u64 LE)
            let mut fast_prefixed_end: Option<(usize, usize)> = None;
            for cand in try_prefixed_length_candidates(buf, pos).into_iter().flatten() {
                let tail_from = (pos + cand).saturating_sub(16).max(pos + 4);
                let tail = &buf[tail_from..pos + cand];
                if let Some(rel_eoi) = tail.windows(2).rposition(|w| w[0] == 0xFF && w[1] == 0xD9)
                {
                    let exact_len = (tail_from - pos) + rel_eoi + 2;
                    if let Some(info) = inspect_jpeg_stream(&buf[pos..pos + exact_len]) {
                        if info.width >= 8 && info.height >= 8 && info.has_sos && info.has_eoi {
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
                    if info.width >= 8 && info.height >= 8 && info.has_sos && info.has_eoi {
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

fn png_ihdr_has_valid_size(slice: &[u8]) -> bool {
    if slice.len() < 24 || &slice[12..16] != b"IHDR" {
        return false;
    }
    let w = u32::from_be_bytes([slice[16], slice[17], slice[18], slice[19]]);
    let h = u32::from_be_bytes([slice[20], slice[21], slice[22], slice[23]]);
    (8..=65_535).contains(&w) && (8..=65_535).contains(&h)
}

fn measure_png_stream(slice: &[u8]) -> Option<usize> {
    if !png_ihdr_has_valid_size(slice) {
        return None;
    }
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

fn measure_gif_stream(slice: &[u8]) -> Option<usize> {
    if slice.len() < 14 {
        return None;
    }
    let w = u16::from_le_bytes([slice[6], slice[7]]);
    let h = u16::from_le_bytes([slice[8], slice[9]]);
    if w < 8 || h < 8 {
        return None;
    }
    let packed = slice[10];
    let mut p = 13usize;
    if (packed & 0x80) != 0 {
        let gct_len = 3usize * (1usize << ((packed & 0x07) + 1));
        p = p.checked_add(gct_len)?;
    }

    let skip_sub_blocks = |buf: &[u8], pos: &mut usize| -> Option<()> {
        loop {
            if *pos >= buf.len() {
                return None;
            }
            let sz = buf[*pos] as usize;
            *pos += 1;
            if sz == 0 {
                return Some(());
            }
            *pos = pos.checked_add(sz)?;
            if *pos > buf.len() {
                return None;
            }
        }
    };

    while p < slice.len() {
        match slice[p] {
            0x3B => return Some(p + 1), // GIF Trailer
            0x21 => {
                // Extension introducer
                if p + 2 >= slice.len() {
                    return None;
                }
                p += 2;
                skip_sub_blocks(slice, &mut p)?;
            }
            0x2C => {
                // Image Descriptor
                if p + 10 > slice.len() {
                    return None;
                }
                let l_packed = slice[p + 9];
                p += 10;
                if (l_packed & 0x80) != 0 {
                    let lct_len = 3usize * (1usize << ((l_packed & 0x07) + 1));
                    p = p.checked_add(lct_len)?;
                }
                if p >= slice.len() {
                    return None;
                }
                p += 1; // LZW minimum code size
                skip_sub_blocks(slice, &mut p)?;
            }
            _ => return None,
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

    let gaps = invert_ranges(raw.len(), excluded_ranges);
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
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use image::codecs::jpeg::JpegEncoder;
    use std::io::Write;

    fn make_noisy_jpeg(w: u32, h: u32, seed: u32) -> Vec<u8> {
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        let mut state = seed.wrapping_add(0x9E37_79B9);
        for _ in 0..(w * h * 3) {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            rgb.push((state >> 24) as u8);
        }
        let mut jpg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpg, 96)
            .write_image(&rgb, w, h, ColorType::Rgb8.into())
            .unwrap();
        jpg
    }

    fn make_small_png(w: u32, h: u32, val: u8) -> Vec<u8> {
        let rgba = vec![val; (w * h * 4) as usize];
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(&rgba, w, h, ColorType::Rgba8.into())
            .unwrap();
        png
    }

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
        let png_a = make_small_png(16, 16, 140);
        fake_pur.extend_from_slice(b"pad_offset_to_skip_header_thumb_heuristic");
        fake_pur.resize(4200, 0);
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
        assert_eq!(carved.len(), 2);
        assert_eq!(carved[0].ext, "png");
        assert_eq!(carved[1].ext, "jpg");
        let info = inspect_jpeg_stream(&carved[1].data).unwrap();
        assert_eq!((info.width, info.height), (48, 64));
    }

    #[test]
    fn test_pur_zlib_stored_blocks_do_not_corrupt_large_jpegs_and_drop_header_collage() {
        // Генерируем 2 несжимаемых JPEG крупнее 65535 байт, чтобы zlib вставил stored-блоки `00 FF FF 00 00`
        let jpg1 = make_noisy_jpeg(320, 320, 11);
        let jpg2 = make_noisy_jpeg(320, 320, 29);
        assert!(jpg1.len() > 70_000);
        assert!(jpg2.len() > 70_000);

        let mut inner_scene = Vec::new();
        inner_scene.extend_from_slice(b"qt_scene_v11");
        inner_scene.extend_from_slice(&(jpg1.len() as u32).to_be_bytes());
        inner_scene.extend_from_slice(&jpg1);
        inner_scene.extend_from_slice(b"meta_mid");
        inner_scene.extend_from_slice(&(jpg2.len() as u32).to_be_bytes());
        inner_scene.extend_from_slice(&jpg2);

        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&inner_scene).unwrap();
        let compressed = enc.finish().unwrap();

        // Собираем .pur: заголовочный коллаж-превью + qCompress (u32 BE size + zlib stream)
        let header_collage = make_small_png(32, 32, 77);
        let mut fake_pur = vec![0x00, 0x0B, 0x00, 0x00];
        fake_pur.extend_from_slice(&(header_collage.len() as u32).to_be_bytes());
        fake_pur.extend_from_slice(&header_collage);
        fake_pur.extend_from_slice(&(inner_scene.len() as u32).to_be_bytes());
        fake_pur.extend_from_slice(&compressed);

        let carved = carve_embedded_images_with_ranges(&fake_pur);
        // Заголовочный коллаж отброшен; оба больших JPEG извлечены побайтово чисто без `00 FF FF 00 00`!
        assert_eq!(carved.len(), 2);
        assert_eq!(carved[0].data, jpg1);
        assert_eq!(carved[1].data, jpg2);
        assert!(decode_for_canvas_lod("jpg", &carved[0].data).is_ok());
        assert!(decode_for_canvas_lod("jpg", &carved[1].data).is_ok());
    }

    #[test]
    fn test_pur_zstd_frames_with_trailing_metadata_and_header_collage() {
        let collage = make_small_png(24, 24, 55);
        let img_a = make_small_png(40, 30, 120);
        let img_b = make_noisy_jpeg(64, 48, 7);

        let mut payload_1 = Vec::new();
        payload_1.extend_from_slice(&(img_a.len() as u32).to_le_bytes());
        payload_1.extend_from_slice(&img_a);
        let z1 = zstd::stream::encode_all(Cursor::new(&payload_1), 3).unwrap();

        let mut payload_2 = Vec::new();
        payload_2.extend_from_slice(&(img_b.len() as u32).to_le_bytes());
        payload_2.extend_from_slice(&img_b);
        let z2 = zstd::stream::encode_all(Cursor::new(&payload_2), 3).unwrap();

        assert_eq!(measure_zstd_frame(&z1), Some(z1.len()));
        assert_eq!(measure_zstd_frame(&z2), Some(z2.len()));

        let mut fake_pur = b"PureRef 2.0\0\0\0\0\0".to_vec();
        fake_pur.extend_from_slice(&(collage.len() as u32).to_le_bytes());
        fake_pur.extend_from_slice(&collage);
        fake_pur.extend_from_slice(b"chunk_meta_before_z1");
        fake_pur.extend_from_slice(&z1);
        fake_pur.extend_from_slice(b"non_zstd_trailing_meta_between_frames");
        fake_pur.extend_from_slice(&z2);
        fake_pur.extend_from_slice(b"eof_footer_bytes_not_zstd");

        let carved = carve_embedded_images_with_ranges(&fake_pur);
        assert_eq!(carved.len(), 2);
        assert_eq!(carved[0].ext, "png");
        assert_eq!(carved[0].data, img_a);
        assert_eq!(carved[1].ext, "jpg");
        assert_eq!(carved[1].data, img_b);
    }
}
