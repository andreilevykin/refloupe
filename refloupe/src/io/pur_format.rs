#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use flate2::read::ZlibDecoder;
use glam::Vec2;
use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder};
use rayon::prelude::*;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};

use crate::canvas::annotations::{
    estimate_text_box_size, AnnotationColor, AnnotationItem, AnnotationKind, StrokeThickness,
    DEFAULT_TEXT_FONT_SIZE,
};
use crate::canvas::camera::CanvasCamera;
use crate::canvas::importer::ImportProgressTracker;
use crate::canvas::item::CanvasItem;
use crate::canvas::layout::{
    compute_drop_grid_positions, initial_canvas_display_size, DEFAULT_LAYOUT_GAP,
};
use crate::canvas::transform::sanitize_crop_uv;
use crate::io::dedup::{
    compute_blake3, compute_dct_phash, DedupFingerprint, DedupMode, DedupRegistry,
};
use crate::io::formats::{
    build_lod_pyramid, build_placeholder_lod, decode_for_canvas_lod, decode_static_image,
    inspect_jpeg_stream, LodPyramid, RgbaBitmap,
};
use crate::io::project_rfb::{LoadedProjectScene, ProjectStorageMode};
use crate::io::source::{
    register_embedded_asset, register_pur2_sqlite_asset, MediaSource, Pur2SqliteBacking,
};

/// Сигнатура бинарного контейнера Legacy `.pur`, экспортируемого и читаемого `RefLoupe` с сохранением координат, масштаба, поворота и обрезки.
const REFLOUPE_PUR_V1_MAGIC: &[u8; 8] = b"PUREREF1";
/// Стандартный 16-байтовый заголовок базы данных SQLite 3 (используется контейнером PureRef 2.x).
const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// Размер потокового буфера (1 МБ) для сборки базы PureRef 2.x с диска на диск без загрузки 9 ГБ в RAM.
const PUR2_STREAM_COPY_CHUNK: usize = 1024 * 1024;
/// Порог перехода сцены PureRef 2.x в мгновенный ленивый режим PureRef (серые прямоугольники -> фоновая подгрузка превью).
const PUR2_LAZY_IMAGE_COUNT_THRESHOLD: usize = 64;
const PUR2_LAZY_TOTAL_BYTES_THRESHOLD: u64 = 128 * 1024 * 1024;

static PUR2_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Извлечённый бинарный ресурс из потока `.pur` с его точным диапазоном байтов в исходном файле.
#[derive(Debug, Clone)]
pub struct CarvedPurBlob {
    pub ext: &'static str,
    pub byte_range: (usize, usize),
    pub data: Vec<u8>,
}

/// Многопоточно читает сцену `.pur` на всех ядрах CPU (`rayon`) с отчётом о прогрессе и поддержкой отмены:
/// 1. Структурированные сцены `PUREREF1` восстанавливают точные позиции, масштабы, повороты и обрезку.
/// 2. Сцены PureRef `2.x` (SQLite 3 со смещённым заголовком) восстанавливают базу байт-в-байт без разрывов на страницах 4 КБ,
///    игнорируют заголовочный коллаж `256×256` (`metadata.thumbnail`) и удалённые страницы `freelist`,
///    а также переносят точные мировые координаты, масштаб, обрезку, повороты, отражения, оригинальные имена файлов и заметки.
/// 3. Классические сцены PureRef `1.x` (`Qt QDataStream` / `qCompress` / `zstd`) распаковывают сжатые блоки,
///    отсекают заголовочный квадратный коллаж-превью и параллельно строят `LodPyramid`.
pub fn load_pur_scene_with_progress_blocking(
    path: &Path,
    tracker: Option<&ImportProgressTracker>,
) -> anyhow::Result<LoadedProjectScene> {
    let file_len = std::fs::metadata(path)?.len();
    if file_len < 12 {
        anyhow::bail!("Файл .pur пуст или повреждён");
    }

    let mut head16 = [0u8; 16];
    {
        let mut f = File::open(path)?;
        let n = f.read(&mut head16)?;
        if n < 12 {
            anyhow::bail!("Файл .pur пуст или повреждён");
        }
    }

    if head16.starts_with(REFLOUPE_PUR_V1_MAGIC) {
        let raw = std::fs::read(path)?;
        return load_structured_pur_v1(path, &raw, tracker);
    }

    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("scene.pur");

    if let Some(t) = tracker {
        t.set_phase(format!("Индексация «{}»...", fname), 0);
    }

    // PureRef 2.x: потоковая сборка SQLite 3 с диска на диск (1 МБ буфер — ноль 9-ГБ буферов в RAM!)
    if let Some(db_backing) = reconstruct_pureref2_sqlite_file_streaming(path, tracker)? {
        match load_pur2_sqlite_scene_streaming(fname, db_backing, tracker) {
            Ok(scene) => return Ok(scene),
            Err(err) => {
                if tracker.map_or(false, |t| t.is_cancelled()) {
                    anyhow::bail!("Загрузка сцены .pur отменена пользователем");
                }
                if file_len > 512 * 1024 * 1024 {
                    return Err(err);
                }
            }
        }
    }

    if tracker.map_or(false, |t| t.is_cancelled()) {
        anyhow::bail!("Загрузка сцены .pur отменена пользователем");
    }

    // Классический PureRef 1.x или нестандартный потоковый `.pur`
    let raw = std::fs::read(path)?;
    let is_probable_pur2 = detect_pureref_v2_header(&raw);
    let extracted = extract_pur_scene_payload(&raw, is_probable_pur2);
    drop(raw);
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

    let (camera_offset, camera_zoom) = compute_initial_camera_for_scene(&items, &[]);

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
        camera_offset,
        camera_zoom,
        dedup_mode: DedupMode::ExactOnly,
        dedup_registry,
        magnetic_snap_enabled: true,
        status_summary,
    })
}

fn compute_initial_camera_for_scene(
    items: &[CanvasItem],
    annotations: &[AnnotationItem],
) -> (Vec2, f32) {
    let mut min_pt = Vec2::splat(f32::INFINITY);
    let mut max_pt = Vec2::splat(f32::NEG_INFINITY);
    let mut any = false;

    for item in items {
        let (imin, imax) = item.aabb();
        min_pt = min_pt.min(imin);
        max_pt = max_pt.max(imax);
        any = true;
    }
    for ann in annotations {
        let (amin, amax) = ann.resolved_aabb(items, annotations);
        min_pt = min_pt.min(amin);
        max_pt = max_pt.max(amax);
        any = true;
    }

    if !any {
        return (Vec2::new(64.0, 64.0), 1.0);
    }

    let mut cam = CanvasCamera::new();
    cam.sync_viewport_size(Vec2::new(1280.0, 760.0));
    cam.fit_world_bounds(min_pt, max_pt, 48.0);
    (cam.offset, cam.zoom)
}

// ---------------------------------------------------------------------------
// Нативный движок PureRef 2.x (SQLite 3 со смещённым заголовком + QTransform)
// ---------------------------------------------------------------------------

struct TempSqliteGuard {
    path: PathBuf,
}

impl TempSqliteGuard {
    fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        let seq = PUR2_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "refloupe_pur2_{}_{}.sqlite",
            std::process::id(),
            seq
        ));
        std::fs::write(&path, bytes)?;
        Ok(Self { path })
    }
}

impl Drop for TempSqliteGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

struct PartialFileGuard {
    path: PathBuf,
    armed: bool,
}

impl PartialFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
    fn disarm(mut self) -> PathBuf {
        self.armed = false;
        self.path.clone()
    }
}

impl Drop for PartialFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn validate_sqlite_header_100(hdr: &[u8]) -> Option<(u64, u64)> {
    if hdr.len() < 100 || &hdr[..SQLITE_HEADER_MAGIC.len()] != SQLITE_HEADER_MAGIC {
        return None;
    }
    let page_size_raw = u16::from_be_bytes([hdr[16], hdr[17]]);
    let page_size = if page_size_raw == 1 {
        65_536u64
    } else {
        page_size_raw as u64
    };
    if !(512..=65_536).contains(&page_size) || !page_size.is_power_of_two() {
        return None;
    }
    let page_count = u32::from_be_bytes([hdr[28], hdr[29], hdr[30], hdr[31]]) as u64;
    Some((page_size, page_size.saturating_mul(page_count)))
}

/// Читает только первые 64 байта и хвост (до 256 КБ) файла `.pur` — без загрузки гигабайтов в RAM —
/// и возвращает `(sql_off, tail_len, page_size, expected_db_size)`, если это контейнер PureRef 2.x (SQLite 3).
fn probe_pureref2_sqlite_layout_from_file(
    src: &mut File,
    file_len: u64,
) -> anyhow::Result<Option<(u64, u64, u64, u64)>> {
    if file_len < 100 {
        return Ok(None);
    }

    let mut head = [0u8; 100];
    src.seek(SeekFrom::Start(0))?;
    src.read_exact(&mut head)?;

    if let Some((ps, exp)) = validate_sqlite_header_100(&head) {
        return Ok(Some((0, file_len, ps, exp)));
    }

    let mut sql_off: Option<u64> = None;

    // 1. Мгновенная O(1) проверка поля смещения u64_be в заголовке PureRef 2.x
    let ver_len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
    if (2..=32).contains(&ver_len) && ver_len % 2 == 0 && 4 + ver_len + 12 <= head.len() {
        for off_pos in [4 + ver_len + 4, 4 + ver_len] {
            if off_pos + 8 <= head.len() {
                let cand = u64::from_be_bytes([
                    head[off_pos],
                    head[off_pos + 1],
                    head[off_pos + 2],
                    head[off_pos + 3],
                    head[off_pos + 4],
                    head[off_pos + 5],
                    head[off_pos + 6],
                    head[off_pos + 7],
                ]);
                if cand.saturating_add(100) <= file_len {
                    let mut magic = [0u8; 16];
                    src.seek(SeekFrom::Start(cand))?;
                    if src.read_exact(&mut magic).is_ok() && &magic == SQLITE_HEADER_MAGIC {
                        sql_off = Some(cand);
                        break;
                    }
                }
            }
        }
    }

    // 2. Резервный поиск сигнатуры `SQLite format 3 ` в последних 256 КБ файла
    if sql_off.is_none() {
        let tail_start = file_len.saturating_sub(256 * 1024);
        let tail_read_len = (file_len - tail_start) as usize;
        let mut tail_buf = vec![0u8; tail_read_len];
        src.seek(SeekFrom::Start(tail_start))?;
        src.read_exact(&mut tail_buf)?;
        if let Some(rel) = tail_buf
            .windows(SQLITE_HEADER_MAGIC.len())
            .rposition(|w| w == SQLITE_HEADER_MAGIC)
        {
            sql_off = Some(tail_start + rel as u64);
        }
    }

    let Some(off) = sql_off else {
        return Ok(None);
    };
    if off.saturating_add(100) > file_len {
        return Ok(None);
    }

    let mut sql_hdr = [0u8; 100];
    src.seek(SeekFrom::Start(off))?;
    src.read_exact(&mut sql_hdr)?;
    let Some((page_size, expected_db_size)) = validate_sqlite_header_100(&sql_hdr) else {
        return Ok(None);
    };

    let tail_len = file_len - off;
    Ok(Some((off, tail_len, page_size, expected_db_size)))
}

fn copy_file_range_streaming(
    src: &mut File,
    start: u64,
    mut remaining: u64,
    dst: &mut BufWriter<File>,
    buf: &mut [u8],
    tracker: Option<&ImportProgressTracker>,
    copied_bytes: &mut u64,
    reported_mb: &mut u64,
    report_progress: bool,
) -> anyhow::Result<()> {
    src.seek(SeekFrom::Start(start))?;
    while remaining > 0 {
        if tracker.map_or(false, |t| t.is_cancelled()) {
            anyhow::bail!("Загрузка сцены .pur отменена пользователем");
        }
        let to_read = (remaining as usize).min(buf.len());
        let n = src.read(&mut buf[..to_read])?;
        if n == 0 {
            anyhow::bail!("Неожиданный конец файла .pur при чтении SQLite-контейнера");
        }
        dst.write_all(&buf[..n])?;
        remaining -= n as u64;
        *copied_bytes += n as u64;

        if report_progress {
            if let Some(t) = tracker {
                let now_mb = *copied_bytes / (1024 * 1024);
                while *reported_mb < now_mb {
                    t.inc();
                    *reported_mb += 1;
                }
            }
        }
    }
    Ok(())
}

/// Потоково собирает базу SQLite 3 из файла PureRef 2.x чанками по 1 МБ прямо на диск (во временный кэш),
/// расходуя ~2 МБ оперативной памяти даже на 9+ ГБ файлах `.pur`.
pub fn reconstruct_pureref2_sqlite_file_streaming(
    src_path: &Path,
    tracker: Option<&ImportProgressTracker>,
) -> anyhow::Result<Option<Arc<Pur2SqliteBacking>>> {
    let mut src = File::open(src_path)?;
    let file_len = src.metadata()?.len();
    let Some((off, tail_len, page_size, expected_db_size)) =
        probe_pureref2_sqlite_layout_from_file(&mut src, file_len)?
    else {
        return Ok(None);
    };

    let (ranges, total_copy_bytes): (Vec<(u64, u64)>, u64) = if off == 0 {
        (vec![(0, file_len)], file_len)
    } else if expected_db_size >= page_size && tail_len >= expected_db_size {
        (vec![(off, expected_db_size)], expected_db_size)
    } else if tail_len > 0 && tail_len <= off {
        let mid_len = off - tail_len;
        (vec![(off, tail_len), (tail_len, mid_len)], off)
    } else {
        return Ok(None);
    };

    let seq = PUR2_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_path = std::env::temp_dir().join(format!(
        "refloupe_pur2_{}_{}.sqlite",
        std::process::id(),
        seq
    ));
    let guard = PartialFileGuard::new(temp_path.clone());

    let report_progress = total_copy_bytes > 32 * 1024 * 1024;
    if report_progress {
        if let Some(t) = tracker {
            let fname = src_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("scene.pur");
            let total_mb = (total_copy_bytes / (1024 * 1024)).max(1) as usize;
            t.set_phase(format!("Подготовка базы «{}» (МБ)...", fname), total_mb);
            t.total_bytes.store(total_copy_bytes, Ordering::Relaxed);
        }
    }

    {
        let out_file = File::create(&temp_path)?;
        let mut dst = BufWriter::with_capacity(PUR2_STREAM_COPY_CHUNK, out_file);
        let mut chunk_buf = vec![0u8; PUR2_STREAM_COPY_CHUNK];
        let mut copied_bytes = 0u64;
        let mut reported_mb = 0u64;

        for (start, len) in ranges {
            copy_file_range_streaming(
                &mut src,
                start,
                len,
                &mut dst,
                &mut chunk_buf,
                tracker,
                &mut copied_bytes,
                &mut reported_mb,
                report_progress,
            )?;
        }
        dst.flush()?;
    }

    let final_path = guard.disarm();
    Ok(Some(Pur2SqliteBacking::new(final_path)))
}

/// В PureRef `2.x` основная часть файла — это база SQLite 3 (страницы по 4096 байт), у которой первые `L` байт
/// заменены на заголовок PureRef (`"2.0"` / `"2.1"` в UTF-16BE + смещение `u64_be` + `256×256` JPEG-коллаж для Проводника),
/// а вытесненные `L` байт начала SQLite-файла (`"SQLite format 3\0"...`) перенесены в самый конец `.pur`.
/// Прямой побайтовый скан такого файла резал JPEG прямо по 4-байтовым указателям overflow-страниц SQLite каждые 4096 байт
/// и подхватывал удалённые страницы `freelist` и `256×256` коллаж. Сборка исходного образа SQLite решает все три проблемы разом.
pub fn reconstruct_pureref2_sqlite_bytes(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() < 100 {
        return None;
    }
    if raw.starts_with(SQLITE_HEADER_MAGIC) {
        return Some(raw.to_vec());
    }

    let mut sql_off: Option<usize> = None;

    // 1. Мгновенная O(1) проверка поля смещения u64_be в заголовке PureRef 2.x
    let ver_len = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    if (2..=32).contains(&ver_len) && ver_len % 2 == 0 && 4 + ver_len + 12 <= raw.len() {
        for off_pos in [4 + ver_len + 4, 4 + ver_len] {
            if off_pos + 8 <= raw.len() {
                let cand = u64::from_be_bytes([
                    raw[off_pos],
                    raw[off_pos + 1],
                    raw[off_pos + 2],
                    raw[off_pos + 3],
                    raw[off_pos + 4],
                    raw[off_pos + 5],
                    raw[off_pos + 6],
                    raw[off_pos + 7],
                ]) as usize;
                if cand + 100 <= raw.len()
                    && &raw[cand..cand + SQLITE_HEADER_MAGIC.len()] == SQLITE_HEADER_MAGIC
                {
                    sql_off = Some(cand);
                    break;
                }
            }
        }
    }

    // 2. Резервный поиск сигнатуры `SQLite format 3\0` с конца буфера (хвост обычно <= 64 КБ)
    if sql_off.is_none() {
        let fast_tail_start = raw.len().saturating_sub(256 * 1024);
        if let Some(rel) = raw[fast_tail_start..]
            .windows(SQLITE_HEADER_MAGIC.len())
            .rposition(|w| w == SQLITE_HEADER_MAGIC)
        {
            sql_off = Some(fast_tail_start + rel);
        } else if fast_tail_start > 0 {
            if let Some(pos) = raw
                .windows(SQLITE_HEADER_MAGIC.len())
                .rposition(|w| w == SQLITE_HEADER_MAGIC)
            {
                sql_off = Some(pos);
            }
        }
    }

    let off = sql_off?;
    if off + 100 > raw.len() || &raw[off..off + SQLITE_HEADER_MAGIC.len()] != SQLITE_HEADER_MAGIC {
        return None;
    }

    let page_size_raw = u16::from_be_bytes([raw[off + 16], raw[off + 17]]);
    let page_size = if page_size_raw == 1 {
        65_536usize
    } else {
        page_size_raw as usize
    };
    if !(512..=65_536).contains(&page_size) || !page_size.is_power_of_two() {
        return None;
    }

    let page_count =
        u32::from_be_bytes([raw[off + 28], raw[off + 29], raw[off + 30], raw[off + 31]]) as usize;
    let expected_db_size = page_size.saturating_mul(page_count);
    let tail_len = raw.len() - off;

    if off == 0 {
        Some(raw.to_vec())
    } else if expected_db_size >= page_size && tail_len >= expected_db_size {
        // Сверхмалая база (например, 1 страница 4096 байт <= длины заголовка PureRef) лежит целиком в хвосте
        Some(raw[off..off + expected_db_size].to_vec())
    } else if tail_len > 0 && tail_len <= off {
        let mut db = Vec::with_capacity(off);
        db.extend_from_slice(&raw[off..]);
        db.extend_from_slice(&raw[tail_len..off]);
        Some(db)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy)]
struct Pur2Matrix {
    m11: f64,
    m12: f64,
    m21: f64,
    m22: f64,
    dx: f64,
    dy: f64,
}

impl Pur2Matrix {
    fn identity() -> Self {
        Self {
            m11: 1.0,
            m12: 0.0,
            m21: 0.0,
            m22: 1.0,
            dx: 0.0,
            dy: 0.0,
        }
    }

    /// Композиция матриц в строковой нотации Qt (`[x, y, 1] * self * parent`).
    fn then(&self, parent: &Self) -> Self {
        Self {
            m11: self.m11 * parent.m11 + self.m12 * parent.m21,
            m12: self.m11 * parent.m12 + self.m12 * parent.m22,
            m21: self.m21 * parent.m11 + self.m22 * parent.m21,
            m22: self.m21 * parent.m12 + self.m22 * parent.m22,
            dx: self.dx * parent.m11 + self.dy * parent.m21 + parent.dx,
            dy: self.dx * parent.m12 + self.dy * parent.m22 + parent.dy,
        }
    }

    fn map_point(&self, x: f64, y: f64) -> (f64, f64) {
        (
            x * self.m11 + y * self.m21 + self.dx,
            x * self.m12 + y * self.m22 + self.dy,
        )
    }

    fn invert(&self) -> Option<Self> {
        let det = self.m11 * self.m22 - self.m12 * self.m21;
        if !det.is_finite() || det.abs() < 1e-12 {
            return None;
        }
        let inv_det = 1.0 / det;
        let im11 = self.m22 * inv_det;
        let im12 = -self.m12 * inv_det;
        let im21 = -self.m21 * inv_det;
        let im22 = self.m11 * inv_det;
        let idx = -(self.dx * im11 + self.dy * im21);
        let idy = -(self.dx * im12 + self.dy * im22);
        Some(Self {
            m11: im11,
            m12: im12,
            m21: im21,
            m22: im22,
            dx: idx,
            dy: idy,
        })
    }
}

/// Qt SQLite-драйвер PureRef 2.x сохраняет часть бинарных `QVariant` (`QTransform`, `QPainterPath`)
/// как `SQLITE_TEXT`, где каждый байт `0..=255` закодирован как кодовая точка Latin-1 в UTF-8 (`C2 80..C3 BF`).
fn extract_qt_latin1_or_blob(val: ValueRef<'_>) -> Option<Vec<u8>> {
    match val {
        ValueRef::Blob(b) => Some(b.to_vec()),
        ValueRef::Text(utf8_bytes) => {
            let s = std::str::from_utf8(utf8_bytes).ok()?;
            Some(s.chars().map(|ch| ch as u8).collect())
        }
        _ => None,
    }
}

fn parse_qvariant_qtransform(bytes: &[u8]) -> Option<Pur2Matrix> {
    let raw72 = if bytes.len() >= 77
        && u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) == 0x50
        && bytes[4] == 0
    {
        &bytes[5..77]
    } else if bytes.len() == 72 {
        &bytes[0..72]
    } else {
        return None;
    };

    let rd = |idx: usize| -> f64 {
        let o = idx * 8;
        f64::from_be_bytes([
            raw72[o],
            raw72[o + 1],
            raw72[o + 2],
            raw72[o + 3],
            raw72[o + 4],
            raw72[o + 5],
            raw72[o + 6],
            raw72[o + 7],
        ])
    };

    let m11 = rd(0);
    let m12 = rd(1);
    let m21 = rd(3);
    let m22 = rd(4);
    let dx = rd(6);
    let dy = rd(7);

    if m11.is_finite()
        && m12.is_finite()
        && m21.is_finite()
        && m22.is_finite()
        && dx.is_finite()
        && dy.is_finite()
    {
        Some(Pur2Matrix {
            m11,
            m12,
            m21,
            m22,
            dx,
            dy,
        })
    } else {
        None
    }
}

fn parse_qpainterpath_bbox(bytes: &[u8]) -> Option<(f64, f64, f64, f64)> {
    const MARKER: &[u8] = b"QPainterPath\0";
    let idx = bytes.windows(MARKER.len()).position(|w| w == MARKER)?;
    let mut p = idx + MARKER.len();
    if p + 4 > bytes.len() {
        return None;
    }
    let cnt = u32::from_be_bytes([bytes[p], bytes[p + 1], bytes[p + 2], bytes[p + 3]]) as usize;
    p += 4;
    if cnt == 0 || cnt > 4096 {
        return None;
    }

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut any = false;

    for _ in 0..cnt {
        if p + 20 > bytes.len() {
            break;
        }
        let x = f64::from_be_bytes([
            bytes[p + 4],
            bytes[p + 5],
            bytes[p + 6],
            bytes[p + 7],
            bytes[p + 8],
            bytes[p + 9],
            bytes[p + 10],
            bytes[p + 11],
        ]);
        let y = f64::from_be_bytes([
            bytes[p + 12],
            bytes[p + 13],
            bytes[p + 14],
            bytes[p + 15],
            bytes[p + 16],
            bytes[p + 17],
            bytes[p + 18],
            bytes[p + 19],
        ]);
        if x.is_finite() && y.is_finite() {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
            any = true;
        }
        p += 20;
    }

    if any && max_x > min_x + 0.5 && max_y > min_y + 0.5 {
        Some((min_x, min_y, max_x, max_y))
    } else {
        None
    }
}

pub fn sniff_image_ext(bytes: &[u8], fallback_fmt: Option<&str>) -> &'static str {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return "png";
    }
    if bytes.len() >= 3 && &bytes[..3] == b"\xFF\xD8\xFF" {
        return "jpg";
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "webp";
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF89a" || &bytes[..6] == b"GIF87a") {
        return "gif";
    }
    if bytes.len() >= 2 && &bytes[..2] == b"BM" {
        return "bmp";
    }
    if bytes.len() >= 4 && (&bytes[..4] == b"II*\0" || &bytes[..4] == b"MM\0*") {
        return "tif";
    }
    if bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && (&bytes[8..12] == b"avif" || &bytes[8..12] == b"avis")
    {
        return "avif";
    }
    if bytes.len() >= 4 && &bytes[..4] == b"8BPS" {
        return "psd";
    }
    if bytes.len() >= 4 && &bytes[..4] == b"qoif" {
        return "qoi";
    }

    if let Some(fmt) = fallback_fmt {
        match fmt.trim().to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" | "jfif" => return "jpg",
            "png" => return "png",
            "webp" => return "webp",
            "gif" => return "gif",
            "bmp" => return "bmp",
            "tif" | "tiff" => return "tif",
            "avif" => return "avif",
            "psd" => return "psd",
            "svg" => return "svg",
            "qoi" => return "qoi",
            "tga" => return "tga",
            _ => {}
        }
    }

    "jpg"
}

fn clean_pur2_item_filename(
    source: Option<&str>,
    origin: Option<&str>,
    item_name: Option<&str>,
    fallback_idx: usize,
    ext: &str,
) -> String {
    for candidate in [source, origin] {
        if let Some(s) = candidate {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                let tail = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).trim();
                if !tail.is_empty() {
                    if tail.contains('.') {
                        return tail.to_string();
                    } else {
                        return format!("{}.{}", tail, ext);
                    }
                }
            }
        }
    }

    if let Some(name) = item_name {
        let n = name.trim();
        if !n.is_empty() {
            if n.to_ascii_lowercase().ends_with(&format!(".{}", ext)) {
                return n.to_string();
            }
            return format!("{}.{}", n, ext);
        }
    }

    format!("pur_ref_{:03}.{}", fallback_idx + 1, ext)
}

#[derive(Clone)]
struct Pur2ItemNode {
    parent: i64,
    name: Option<String>,
    local_transform: Pur2Matrix,
    z: f64,
}

fn resolve_pur2_world_transform(
    item_id: i64,
    nodes: &HashMap<i64, Pur2ItemNode>,
) -> Pur2Matrix {
    let mut acc = Pur2Matrix::identity();
    let mut cur_id = item_id;
    let mut depth = 0usize;

    while let Some(node) = nodes.get(&cur_id) {
        acc = acc.then(&node.local_transform);
        if node.parent < 0 || node.parent == cur_id || depth >= 32 {
            break;
        }
        cur_id = node.parent;
        depth += 1;
    }

    acc
}

fn strip_simple_qt_html(s: &str) -> String {
    let trimmed = s.trim();
    if !trimmed.contains('<') || !trimmed.contains('>') {
        return trimmed.to_string();
    }
    let normalized = trimmed
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("</p>", "\n");

    // Если есть блок <body>...</body>, берём только тело документа (без CSS из <style>)
    let body_slice = if let Some(b_start) = normalized.to_ascii_lowercase().find("<body") {
        let after_tag = normalized[b_start..]
            .find('>')
            .map(|k| b_start + k + 1)
            .unwrap_or(b_start);
        let b_end = normalized
            .to_ascii_lowercase()
            .rfind("</body>")
            .unwrap_or(normalized.len());
        &normalized[after_tag.min(b_end)..b_end]
    } else {
        normalized.as_str()
    };

    let mut out = String::with_capacity(body_slice.len());
    let mut in_tag = false;
    for ch in body_slice.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .trim()
        .to_string()
}

fn sql_table_exists(conn: &Connection, table_name: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        [table_name],
        |row| row.get::<_, i64>(0),
    )
    .map(|c| c > 0)
    .unwrap_or(false)
}

fn extract_pur2_sqlite_blobs(sqlite_bytes: &[u8]) -> anyhow::Result<Vec<CarvedPurBlob>> {
    let temp = TempSqliteGuard::from_bytes(sqlite_bytes)?;
    let conn = Connection::open(&temp.path)?;

    if !sql_table_exists(&conn, "images") {
        anyhow::bail!("В SQLite-базе .pur отсутствует таблица images");
    }

    let has_items = sql_table_exists(&conn, "items") && sql_table_exists(&conn, "items_images");
    let mut blobs = Vec::new();

    if has_items {
        let mut stmt = conn.prepare(
            "SELECT im.format, im.data
             FROM images im
             WHERE EXISTS (SELECT 1 FROM items_images ii JOIN items it ON it.id = ii.id WHERE ii.image = im.id)
             ORDER BY (SELECT MIN(it.z) FROM items_images ii JOIN items it ON it.id = ii.id WHERE ii.image = im.id) ASC, im.id ASC",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let fmt: Option<String> = row.get(0).ok();
            if let Some(data) = extract_qt_latin1_or_blob(row.get_ref(1)?) {
                if data.len() >= 16 {
                    let ext = sniff_image_ext(&data, fmt.as_deref());
                    blobs.push(CarvedPurBlob {
                        ext,
                        byte_range: (0, 0),
                        data,
                    });
                }
            }
        }
    }

    if blobs.is_empty() {
        let mut stmt = conn.prepare("SELECT format, data FROM images ORDER BY id ASC")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let fmt: Option<String> = row.get(0).ok();
            if let Some(data) = extract_qt_latin1_or_blob(row.get_ref(1)?) {
                if data.len() >= 16 {
                    let ext = sniff_image_ext(&data, fmt.as_deref());
                    blobs.push(CarvedPurBlob {
                        ext,
                        byte_range: (0, 0),
                        data,
                    });
                }
            }
        }
    }

    Ok(blobs)
}

fn ext_from_pur2_meta(
    format_col: Option<&str>,
    source: Option<&str>,
    origin: Option<&str>,
) -> &'static str {
    if let Some(fmt) = format_col {
        match fmt.trim().to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" | "jfif" => return "jpg",
            "png" => return "png",
            "webp" => return "webp",
            "gif" => return "gif",
            "bmp" => return "bmp",
            "tif" | "tiff" => return "tif",
            "avif" => return "avif",
            "psd" => return "psd",
            "svg" => return "svg",
            "qoi" => return "qoi",
            "tga" => return "tga",
            _ => {}
        }
    }
    for cand in [source, origin].into_iter().flatten() {
        if let Some((_, ext)) = cand.rsplit_once('.') {
            match ext.trim().to_ascii_lowercase().as_str() {
                "jpg" | "jpeg" | "jfif" => return "jpg",
                "png" => return "png",
                "webp" => return "webp",
                "gif" => return "gif",
                "bmp" => return "bmp",
                "tif" | "tiff" => return "tif",
                "avif" => return "avif",
                "psd" => return "psd",
                "svg" => return "svg",
                "qoi" => return "qoi",
                "tga" => return "tga",
                _ => {}
            }
        }
    }
    "jpg"
}

fn sql_table_has_column(conn: &Connection, table_name: &str, col_name: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info(\"{}\")", table_name)) else {
        return false;
    };
    let Ok(mut rows) = stmt.query([]) else {
        return false;
    };
    while let Ok(Some(row)) = rows.next() {
        if let Ok(name) = row.get::<_, String>(1) {
            if name.eq_ignore_ascii_case(col_name) {
                return true;
            }
        }
    }
    false
}

/// Открывает сцену PureRef 2.x напрямую из дисковой базы SQLite 3 (`Pur2SqliteBacking`):
/// - НЕ загружает гигабайты оригиналов в оперативную память (все карточки ссылаются на дисковый кэш `image_id`).
/// - На крупных сценах (> 64 фото или > 128 МБ) мгновенно поднимает доску серыми прямоугольниками в точных
///   координатах PureRef за миллисекунды, а затем фоновая очередь плавно заполняет видимую зону (`64 -> 256 -> 1024 -> 1:1`).
fn load_pur2_sqlite_scene_streaming(
    fname: &str,
    db_backing: Arc<Pur2SqliteBacking>,
    tracker: Option<&ImportProgressTracker>,
) -> anyhow::Result<LoadedProjectScene> {
    struct MetaImageRow {
        img_id: i64,
        origin: Option<String>,
        source: Option<String>,
        ext: &'static str,
        width: u32,
        height: u32,
        byte_len: u64,
    }

    struct PlacementRow {
        item_id: i64,
        image_id: i64,
        image_transform: Option<Pur2Matrix>,
        image_bounds: Option<(f64, f64, f64, f64)>,
    }

    struct PreparedImageAsset {
        media_source: MediaSource,
        orig_dims: (u32, u32),
        byte_len: u64,
        lod: Arc<LodPyramid>,
        fp: DedupFingerprint,
    }

    let (item_nodes, placements, meta_images, raw_notes) = {
        let conn = Connection::open_with_flags(
            db_backing.path(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;

        if !sql_table_exists(&conn, "images") {
            anyhow::bail!("В SQLite-базе .pur отсутствует таблица images");
        }

        let mut nodes: HashMap<i64, Pur2ItemNode> = HashMap::new();
        if sql_table_exists(&conn, "items") {
            let mut stmt = conn.prepare("SELECT id, parent, name, transform, z FROM items")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let parent: i64 = row.get::<_, Option<i64>>(1)?.unwrap_or(-1);
                let name: Option<String> = row.get(2).ok();
                let local_transform = extract_qt_latin1_or_blob(row.get_ref(3)?)
                    .and_then(|b| parse_qvariant_qtransform(&b))
                    .unwrap_or_else(Pur2Matrix::identity);
                let z: f64 = row.get::<_, Option<f64>>(4)?.unwrap_or(0.0);
                nodes.insert(
                    id,
                    Pur2ItemNode {
                        parent,
                        name,
                        local_transform,
                        z,
                    },
                );
            }
        }

        let mut placements: Vec<PlacementRow> = Vec::new();
        if sql_table_exists(&conn, "items_images") {
            let mut stmt =
                conn.prepare("SELECT id, image, image_transform, image_bounds FROM items_images")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let item_id: i64 = row.get(0)?;
                if !nodes.is_empty() && !nodes.contains_key(&item_id) {
                    continue;
                }
                let image_id: i64 = row.get(1)?;
                let image_transform = extract_qt_latin1_or_blob(row.get_ref(2)?)
                    .and_then(|b| parse_qvariant_qtransform(&b));
                let image_bounds = extract_qt_latin1_or_blob(row.get_ref(3)?)
                    .and_then(|b| parse_qpainterpath_bbox(&b));
                placements.push(PlacementRow {
                    item_id,
                    image_id,
                    image_transform,
                    image_bounds,
                });
            }
        }

        placements.sort_by(|a, b| {
            let za = nodes.get(&a.item_id).map(|n| n.z).unwrap_or(0.0);
            let zb = nodes.get(&b.item_id).map(|n| n.z).unwrap_or(0.0);
            za.partial_cmp(&zb)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.item_id.cmp(&b.item_id))
        });

        let referenced_ids: HashSet<i64> = placements.iter().map(|p| p.image_id).collect();
        let has_wh = sql_table_has_column(&conn, "images", "width")
            && sql_table_has_column(&conn, "images", "height");

        let mut images_vec: Vec<MetaImageRow> = Vec::new();
        {
            let sql = if has_wh {
                "SELECT id, origin, source, format, width, height, length(data) FROM images ORDER BY id ASC"
            } else {
                "SELECT id, origin, source, format, 0, 0, length(data) FROM images ORDER BY id ASC"
            };
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let img_id: i64 = row.get(0)?;
                if !referenced_ids.is_empty() && !referenced_ids.contains(&img_id) {
                    continue;
                }
                let origin: Option<String> = row.get(1).ok();
                let source: Option<String> = row.get(2).ok();
                let fmt: Option<String> = row.get(3).ok();
                let width: u32 = row.get::<_, Option<i64>>(4)?.unwrap_or(0).max(0) as u32;
                let height: u32 = row.get::<_, Option<i64>>(5)?.unwrap_or(0).max(0) as u32;
                let byte_len: u64 = row.get::<_, Option<i64>>(6)?.unwrap_or(0).max(0) as u64;
                if byte_len < 16 {
                    continue;
                }
                let ext = ext_from_pur2_meta(fmt.as_deref(), source.as_deref(), origin.as_deref());
                images_vec.push(MetaImageRow {
                    img_id,
                    origin,
                    source,
                    ext,
                    width,
                    height,
                    byte_len,
                });
            }
        }

        let mut notes_vec: Vec<(i64, String)> = Vec::new();
        if sql_table_exists(&conn, "items_notes") {
            if let Ok(mut stmt) = conn.prepare("SELECT id, text FROM items_notes ORDER BY id ASC") {
                if let Ok(mut rows) = stmt.query([]) {
                    while let Ok(Some(row)) = rows.next() {
                        let nid: i64 = row.get(0).unwrap_or(-1);
                        let raw_text: Option<String> = row.get(1).ok();
                        if let Some(txt) = raw_text {
                            let clean = strip_simple_qt_html(&txt);
                            if !clean.is_empty() && (nodes.is_empty() || nodes.contains_key(&nid)) {
                                notes_vec.push((nid, clean));
                            }
                        }
                    }
                }
            }
        }

        (nodes, placements, images_vec, notes_vec)
    };

    if meta_images.is_empty() && raw_notes.is_empty() {
        anyhow::bail!("В сцене PureRef 2.x не найдено встроенных изображений");
    }

    // Сопоставляем каждому `image_id` имя элемента со сцены на случай, если путь `source`/`origin` пуст
    let mut first_item_name_for_img: HashMap<i64, String> = HashMap::new();
    let mut fallback_dims_from_bounds: HashMap<i64, (u32, u32)> = HashMap::new();
    for pl in &placements {
        if !first_item_name_for_img.contains_key(&pl.image_id) {
            if let Some(n) = item_nodes.get(&pl.item_id).and_then(|node| node.name.as_ref()) {
                first_item_name_for_img.insert(pl.image_id, n.clone());
            }
        }
        if !fallback_dims_from_bounds.contains_key(&pl.image_id) {
            if let Some((bx0, by0, bx1, by1)) = pl.image_bounds {
                let bw = (bx1 - bx0).abs().round().max(16.0) as u32;
                let bh = (by1 - by0).abs().round().max(16.0) as u32;
                fallback_dims_from_bounds.insert(pl.image_id, (bw, bh));
            }
        }
    }

    let total_image_bytes: u64 = meta_images
        .iter()
        .fold(0u64, |acc, m| acc.saturating_add(m.byte_len));
    let use_lazy_placeholders = meta_images.len() > PUR2_LAZY_IMAGE_COUNT_THRESHOLD
        || total_image_bytes > PUR2_LAZY_TOTAL_BYTES_THRESHOLD;

    let mut dedup_registry = DedupRegistry::new();
    let mut assets_by_id: HashMap<i64, PreparedImageAsset> = HashMap::with_capacity(meta_images.len());
    let mut ordered_fallback_ids: Vec<i64> = Vec::with_capacity(meta_images.len());

    if use_lazy_placeholders {
        // Мгновенный режим PureRef для крупных досок (9 ГБ+ / сотни и тысячи картинок):
        // все карточки создаются сразу серыми прямоугольниками с нулевым расходом RAM под оригиналы.
        let shared_placeholder = Arc::new(build_placeholder_lod());
        for (idx, row) in meta_images.into_iter().enumerate() {
            let item_name_hint = first_item_name_for_img.get(&row.img_id).map(|s| s.as_str());
            let label = clean_pur2_item_filename(
                row.source.as_deref(),
                row.origin.as_deref(),
                item_name_hint,
                idx,
                row.ext,
            );
            let orig_dims = if row.width > 0 && row.height > 0 {
                (row.width, row.height)
            } else {
                fallback_dims_from_bounds
                    .get(&row.img_id)
                    .copied()
                    .unwrap_or((1024, 1024))
            };
            let media_source = register_pur2_sqlite_asset(
                label,
                row.ext.to_string(),
                Arc::clone(&db_backing),
                row.img_id,
            );
            ordered_fallback_ids.push(row.img_id);
            assets_by_id.insert(
                row.img_id,
                PreparedImageAsset {
                    media_source,
                    orig_dims,
                    byte_len: row.byte_len,
                    lod: Arc::clone(&shared_placeholder),
                    fp: DedupFingerprint::default(),
                },
            );
        }
    } else {
        // Небольшие доски (<= 64 фото и <= 128 МБ): параллельно строим лёгкие `64/256 px` превью сразу,
        // при этом оригиналы всё равно остаются на диске в `Pur2SqliteBacking` (0 МБ оригиналов в RAM!).
        if let Some(t) = tracker {
            t.set_phase(format!("Декодирование «{}»", fname), meta_images.len());
        }

        let decoded_raw: Vec<
            Option<(
                i64,
                String,
                &'static str,
                u64,
                (u32, u32),
                Arc<LodPyramid>,
                DedupFingerprint,
            )>,
        > = meta_images
            .into_par_iter()
            .enumerate()
            .map(|(idx, row)| {
                if tracker.map_or(false, |t| t.is_cancelled()) {
                    return None;
                }
                let item_name_hint = first_item_name_for_img.get(&row.img_id).map(|s| s.as_str());
                let out = db_backing.read_image_blob(row.img_id).ok().and_then(|bytes| {
                    let ext = sniff_image_ext(&bytes, Some(row.ext));
                    let byte_len = bytes.len() as u64;
                    let (orig_dims, scaled_bmp) = decode_for_canvas_lod(ext, &bytes).ok()?;
                    let lod = Arc::new(build_lod_pyramid(&scaled_bmp));
                    let exact_hash = Some(compute_blake3(&bytes));
                    drop(bytes);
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
                    let label = clean_pur2_item_filename(
                        row.source.as_deref(),
                        row.origin.as_deref(),
                        item_name_hint,
                        idx,
                        ext,
                    );
                    Some((row.img_id, label, ext, byte_len, orig_dims, lod, fp))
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

        for entry in decoded_raw.into_iter().flatten() {
            let (img_id, label, ext, byte_len, orig_dims, lod, fp) = entry;
            dedup_registry.register_fingerprint(fp);
            let media_source = register_pur2_sqlite_asset(
                label,
                ext.to_string(),
                Arc::clone(&db_backing),
                img_id,
            );
            ordered_fallback_ids.push(img_id);
            assets_by_id.insert(
                img_id,
                PreparedImageAsset {
                    media_source,
                    orig_dims,
                    byte_len,
                    lod,
                    fp,
                },
            );
        }
    }

    if assets_by_id.is_empty() && raw_notes.is_empty() {
        anyhow::bail!("Не удалось загрузить встроенные изображения из сцены PureRef 2.x");
    }

    let mut items: Vec<CanvasItem> = Vec::new();

    if !placements.is_empty() {
        for (seq_idx, pl) in placements.iter().enumerate() {
            let Some(asset) = assets_by_id.get(&pl.image_id) else {
                continue;
            };
            let (orig_w, orig_h) = asset.orig_dims;
            let w_f = (orig_w.max(1)) as f64;
            let h_f = (orig_h.max(1)) as f64;

            let world_t = resolve_pur2_world_transform(pl.item_id, &item_nodes);
            let img_t = pl.image_transform.unwrap_or(Pur2Matrix {
                m11: 1.0,
                m12: 0.0,
                m21: 0.0,
                m22: 1.0,
                dx: -w_f * 0.5,
                dy: -h_f * 0.5,
            });

            let default_bounds = (-w_f * 0.5, -h_f * 0.5, w_f * 0.5, h_f * 0.5);
            let (bx0, by0, bx1, by1) = pl.image_bounds.unwrap_or(default_bounds);

            // Вычисляем нормализованную рамку обрезки `crop_uv` в координатах исходных пикселей `[0..W] × [0..H]`
            let crop_uv = if let Some(inv_img) = img_t.invert() {
                let corners = [
                    inv_img.map_point(bx0, by0),
                    inv_img.map_point(bx1, by0),
                    inv_img.map_point(bx1, by1),
                    inv_img.map_point(bx0, by1),
                ];
                let px_min = corners.iter().map(|c| c.0).fold(f64::INFINITY, f64::min);
                let py_min = corners.iter().map(|c| c.1).fold(f64::INFINITY, f64::min);
                let px_max = corners.iter().map(|c| c.0).fold(f64::NEG_INFINITY, f64::max);
                let py_max = corners.iter().map(|c| c.1).fold(f64::NEG_INFINITY, f64::max);

                let raw_uv = [
                    (px_min / w_f).clamp(0.0, 1.0) as f32,
                    (py_min / h_f).clamp(0.0, 1.0) as f32,
                    (px_max / w_f).clamp(0.0, 1.0) as f32,
                    (py_max / h_f).clamp(0.0, 1.0) as f32,
                ];
                if (raw_uv[0] - 0.0).abs() < 0.002
                    && (raw_uv[1] - 0.0).abs() < 0.002
                    && (raw_uv[2] - 1.0).abs() < 0.002
                    && (raw_uv[3] - 1.0).abs() < 0.002
                {
                    [0.0, 0.0, 1.0, 1.0]
                } else {
                    sanitize_crop_uv(raw_uv)
                }
            } else {
                [0.0, 0.0, 1.0, 1.0]
            };

            let sx_world = (world_t.m11 * world_t.m11 + world_t.m12 * world_t.m12)
                .sqrt()
                .max(1e-4);
            let sy_world = (world_t.m21 * world_t.m21 + world_t.m22 * world_t.m22)
                .sqrt()
                .max(1e-4);
            let sx_img = (img_t.m11 * img_t.m11 + img_t.m12 * img_t.m12)
                .sqrt()
                .max(1e-4);
            let sy_img = (img_t.m21 * img_t.m21 + img_t.m22 * img_t.m22)
                .sqrt()
                .max(1e-4);

            let bw = (bx1 - bx0).abs().max(1.0);
            let bh = (by1 - by0).abs().max(1.0);
            let disp_w = (bw * sx_world).max(8.0) as f32;
            let disp_h = (bh * sy_world).max(8.0) as f32;
            let uncropped_w = (w_f * sx_img * sx_world).max(8.0) as f32;
            let uncropped_h = (h_f * sy_img * sy_world).max(8.0) as f32;

            let cx_local = (bx0 + bx1) * 0.5;
            let cy_local = (by0 + by1) * 0.5;
            let (cx_world, cy_world) = world_t.map_point(cx_local, cy_local);
            let pos = Vec2::new(
                cx_world as f32 - disp_w * 0.5,
                cy_world as f32 - disp_h * 0.5,
            );

            // Извлекаем отражение (`flip_x` / `flip_y`) и угол поворота из суммарной линейной матрицы
            let combined = img_t.then(&world_t);
            let mut l11 = combined.m11;
            let mut l12 = combined.m12;
            let l21 = combined.m21;
            let l22 = combined.m22;
            let det = l11 * l22 - l12 * l21;

            let mut flip_x = false;
            let mut flip_y = false;
            if det < 0.0 {
                if l22 < 0.0 && l11 > 0.0 && l12.abs() <= l11.abs() * 0.25 {
                    flip_y = true;
                } else {
                    flip_x = true;
                    l11 = -l11;
                    l12 = -l12;
                }
            }

            let mut rot_deg = l12.atan2(l11).to_degrees() as f32;
            if rot_deg.abs() < 0.05 {
                rot_deg = 0.0;
            }

            let id = (seq_idx + 1) as u64;
            let mut item = CanvasItem::new(
                id,
                asset.media_source.clone(),
                pos,
                Vec2::new(disp_w, disp_h),
                asset.orig_dims,
                asset.byte_len,
                id as i64,
                Arc::clone(&asset.lod),
            );
            item.uncropped_size = Vec2::new(uncropped_w, uncropped_h);
            item.crop_uv = crop_uv;
            item.flip_x = flip_x;
            item.flip_y = flip_y;
            item.rotation_deg = rot_deg;
            item.dedup_fp = asset.fp;
            if !item.lod.is_placeholder && item.has_nondestructive_transform() {
                item.refresh_transform_cache(false);
            }
            items.push(item);
        }
    } else {
        let sizes: Vec<Vec2> = ordered_fallback_ids
            .iter()
            .filter_map(|id| assets_by_id.get(id))
            .map(|a| initial_canvas_display_size(a.orig_dims.0, a.orig_dims.1))
            .collect();
        let positions =
            compute_drop_grid_positions(Vec2::new(600.0, 400.0), &sizes, DEFAULT_LAYOUT_GAP);

        for (idx, ((img_id, pos), sz)) in ordered_fallback_ids
            .iter()
            .zip(positions.into_iter())
            .zip(sizes.into_iter())
            .enumerate()
        {
            if let Some(asset) = assets_by_id.get(img_id) {
                let id = (idx + 1) as u64;
                let mut item = CanvasItem::new(
                    id,
                    asset.media_source.clone(),
                    pos,
                    sz,
                    asset.orig_dims,
                    asset.byte_len,
                    id as i64,
                    Arc::clone(&asset.lod),
                );
                item.dedup_fp = asset.fp;
                items.push(item);
            }
        }
    }

    // Переносим текстовые заметки из `items_notes`, если они есть на доске PureRef 2.x
    let mut annotations: Vec<AnnotationItem> = Vec::new();
    let base_z = (items.len() as i64) + 1;
    for (n_idx, (note_item_id, text_body)) in raw_notes.into_iter().enumerate() {
        let world_t = resolve_pur2_world_transform(note_item_id, &item_nodes);
        let scale = (world_t.m11 * world_t.m11 + world_t.m12 * world_t.m12)
            .sqrt()
            .clamp(0.25, 16.0) as f32;
        let font_size = (DEFAULT_TEXT_FONT_SIZE * scale).clamp(12.0, 240.0);
        let box_sz = estimate_text_box_size(&text_body, font_size);
        let pos = Vec2::new(
            world_t.dx as f32 - box_sz.x * 0.5,
            world_t.dy as f32 - box_sz.y * 0.5,
        );
        let ann_id = (n_idx + 1) as u64;
        annotations.push(AnnotationItem {
            id: ann_id,
            z_index: base_z + (n_idx as i64),
            color: AnnotationColor::Slate,
            thickness: StrokeThickness::Medium,
            kind: AnnotationKind::PlainText {
                position: pos,
                size: box_sz,
                text: text_body,
                font_size,
            },
        });
    }

    let (camera_offset, camera_zoom) = compute_initial_camera_for_scene(&items, &annotations);

    let status_summary = if use_lazy_placeholders {
        format!(
            "Открыт «{}» [PureRef 2.x]: {} фото (фоновая подгрузка превью)",
            fname,
            items.len()
        )
    } else if annotations.is_empty() {
        format!(
            "Импортирован «{}» [PureRef 2.x]: {} фото (раскладка сохранена)",
            fname,
            items.len()
        )
    } else {
        format!(
            "Импортирован «{}» [PureRef 2.x]: {} фото, {} заметок",
            fname,
            items.len(),
            annotations.len()
        )
    };

    Ok(LoadedProjectScene {
        project_path: None,
        storage_mode: ProjectStorageMode::EmbedAll,
        items,
        annotations,
        camera_offset,
        camera_zoom,
        dedup_mode: DedupMode::ExactOnly,
        dedup_registry,
        magnetic_snap_enabled: true,
        status_summary,
    })
}

/// Экспортирует текущую сцену холста в файл `.pur` (обёртка без трекера прогресса).
pub fn export_legacy_pur_blocking(
    dest_path: &Path,
    items: Vec<CanvasItem>,
    camera_offset: Vec2,
    camera_zoom: f32,
) -> anyhow::Result<u64> {
    export_legacy_pur_with_progress_blocking(dest_path, items, camera_offset, camera_zoom, None)
}

/// Многопоточно экспортирует текущую сцену холста в файл `.pur` с живым прогресс-баром и безопасной отменой.
pub fn export_legacy_pur_with_progress_blocking(
    dest_path: &Path,
    items: Vec<CanvasItem>,
    camera_offset: Vec2,
    camera_zoom: f32,
    tracker: Option<&ImportProgressTracker>,
) -> anyhow::Result<u64> {
    crate::io::atomic_write::ensure_not_in_sources(items.iter().map(|i| &i.source), dest_path)?;

    if tracker.map_or(false, |t| t.is_cancelled()) {
        anyhow::bail!("Экспорт в .pur отменён пользователем");
    }

    if let Some(t) = tracker {
        t.set_phase("Экспорт в .pur (Legacy)", items.len());
    }

    let encoded_payloads: Vec<anyhow::Result<Option<Vec<u8>>>> = items
        .par_iter()
        .map(|item| {
            if tracker.map_or(false, |t| t.is_cancelled()) {
                return Ok(None);
            }
            let png_payload = encode_item_as_png_bytes(item)?;
            if let Some(t) = tracker {
                t.inc();
            }
            Ok(Some(png_payload))
        })
        .collect();

    if tracker.map_or(false, |t| t.is_cancelled()) {
        anyhow::bail!("Экспорт в .pur отменён пользователем");
    }

    let mut payloads: Vec<Vec<u8>> = Vec::with_capacity(items.len());
    for res in encoded_payloads {
        match res? {
            Some(bytes) => payloads.push(bytes),
            None => anyhow::bail!("Экспорт в .pur отменён пользователем"),
        }
    }

    let total_payload_bytes: usize = payloads.iter().map(|p| p.len() + 96).sum();
    let mut out = Vec::with_capacity(total_payload_bytes + 128);

    out.extend_from_slice(REFLOUPE_PUR_V1_MAGIC);
    out.extend_from_slice(&11u16.to_be_bytes());
    out.extend_from_slice(&camera_offset.x.to_be_bytes());
    out.extend_from_slice(&camera_offset.y.to_be_bytes());
    out.extend_from_slice(&camera_zoom.to_be_bytes());
    out.extend_from_slice(&(items.len() as u32).to_be_bytes());

    for (item, png_payload) in items.iter().zip(payloads.iter()) {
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
        out.extend_from_slice(png_payload);
    }

    if tracker.map_or(false, |t| t.is_cancelled()) {
        anyhow::bail!("Экспорт в .pur отменён пользователем");
    }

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

/// Результат разбора контейнера PureRef 1.x / потокового буфера: чистые встроенные оригиналы и мировые координаты `QTransform`.
struct PurExtractionResult {
    blobs: Vec<CarvedPurBlob>,
    position_hints: Option<Vec<Vec2>>,
}

fn detect_pureref_v2_header(raw: &[u8]) -> bool {
    if raw.len() >= 16 {
        // 1. Нативный UTF-16BE заголовок PureRef 2.x (`00 00 00 06 00 32 00 2E ...` = `"2.0"` / `"2.1"`)
        let ver_len = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
        if (4..=16).contains(&ver_len) && ver_len % 2 == 0 && 4 + ver_len <= raw.len() {
            if raw[4] == 0x00 && raw[5] == b'2' && raw[6] == 0x00 && raw[7] == b'.' {
                return true;
            }
        }
        // 2. ASCII-заголовок `"PureRef 2.x"`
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

/// Проверяет, является ли первый извлечённый кадр служебным квадратным коллажем-миниатюрой PureRef (`<= 512×512` в начале файла).
/// В PureRef 1.x/2.x заголовочная иконка `256×256` (PNG `QImage` или плотный JPEG 4:4:4) может весить до 250–350 КБ.
fn is_probable_header_collage_blob(blob: &CarvedPurBlob) -> bool {
    if blob.byte_range.0 >= 16_384 || blob.data.len() > 512 * 1024 {
        return false;
    }

    let dims: Option<(u32, u32)> = if blob.ext == "jpg" {
        inspect_jpeg_stream(&blob.data).map(|info| (info.width, info.height))
    } else if blob.ext == "png" && blob.data.len() >= 24 && &blob.data[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([blob.data[16], blob.data[17], blob.data[18], blob.data[19]]);
        let h = u32::from_be_bytes([blob.data[20], blob.data[21], blob.data[22], blob.data[23]]);
        Some((w, h))
    } else {
        image::ImageReader::new(Cursor::new(&blob.data))
            .with_guessed_format()
            .ok()
            .and_then(|r| r.into_dimensions().ok())
    };

    match dims {
        Some((w, h)) => w == h && (16..=512).contains(&w),
        None => blob.byte_range.0 < 4096 && blob.data.len() < 48 * 1024,
    }
}

/// Извлекает встроенные изображения (`PNG`, `JPEG`, `WebP`, `GIF`, ...) без диапазонов (совместимая обёртка для потокового импорта).
pub fn carve_embedded_images_from_pur(raw: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    carve_embedded_images_with_ranges(raw)
        .into_iter()
        .map(|b| (b.ext, b.data))
        .collect()
}

/// Извлекает встроенные оригиналы с их байтовыми диапазонами:
/// - для `PUREREF1` — напрямую из структурированных записей;
/// - для PureRef `2.x` (`SQLite 3`) — напрямую из таблицы `images` собранной SQLite-базы (без 4 КБ разрывов, без `freelist` и без коллажа `256×256`);
/// - для PureRef `1.x` — из сжатых `zstd`/`zlib` (`qCompress`) и несжатых потоков с отсечением заголовочного коллажа.
pub fn carve_embedded_images_with_ranges(raw: &[u8]) -> Vec<CarvedPurBlob> {
    if raw.starts_with(REFLOUPE_PUR_V1_MAGIC) {
        if let Ok(scene) = load_structured_pur_v1(Path::new("embedded.pur"), raw, None) {
            let mut out = Vec::with_capacity(scene.items.len());
            for item in scene.items {
                if let Ok(bytes) = item.source.read_bytes() {
                    let ext = sniff_image_ext(&bytes, Some("png"));
                    out.push(CarvedPurBlob {
                        ext,
                        byte_range: (0, 0),
                        data: (*bytes).clone(),
                    });
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }

    if let Some(sqlite_bytes) = reconstruct_pureref2_sqlite_bytes(raw) {
        if let Ok(blobs) = extract_pur2_sqlite_blobs(&sqlite_bytes) {
            if !blobs.is_empty() {
                return blobs;
            }
        }
    }

    let is_pur2 = detect_pureref_v2_header(raw);
    extract_pur_scene_payload(raw, is_pur2).blobs
}

fn is_valid_zlib_header(cmf: u8, flg: u8) -> bool {
    let method = cmf & 0x0F;
    let cinfo = cmf >> 4;
    if method != 8 || cinfo > 7 || (flg & 0x20) != 0 {
        return false;
    }
    let check = ((cmf as u16) << 8) | (flg as u16);
    check % 31 == 0
}

fn extract_pur_scene_payload(raw: &[u8], is_probable_pur2: bool) -> PurExtractionResult {
    let mut compressed_blobs: Vec<CarvedPurBlob> = Vec::new();
    let mut compressed_ranges: Vec<(usize, usize)> = Vec::new();
    let mut compressed_pos_hints: Option<Vec<Vec2>> = None;
    let mut total_decompressed_budget = 0usize;

    // Фаза 1: Распаковываем сжатые потоки `zstd` и `zlib`/`qCompress` до сканирования сырого буфера.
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

        // 2. Qt `qCompress` / `zlib` stream (включая все валидные окна `zlib` 0x08..=0x78), исключая IDAT внутри PNG
        let standard_78 = raw[i] == 0x78 && matches!(raw[i + 1], 0x01 | 0x5E | 0x9C | 0xDA);
        let qcompress_prefixed = i >= 4 && is_valid_zlib_header(raw[i], raw[i + 1]) && {
            let expected_uncomp =
                u32::from_be_bytes([raw[i - 4], raw[i - 3], raw[i - 2], raw[i - 1]]) as usize;
            (64..=MAX_DECOMPRESSED_BLOCK_BYTES).contains(&expected_uncomp)
        };
        if (standard_78 || qcompress_prefixed) && !(i >= 4 && &raw[i - 4..i] == b"IDAT") {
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

    // Фаза 3: Отсекаем мелкую заголовочную иконку-коллаж PureRef (и для 1.x, и для 2.x)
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
                !(header_blobs_count <= 2 && b.byte_range.0 < first_comp_start)
                    && !is_probable_header_collage_blob(b)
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

    // Несжатый `.pur` (1.x или 2.x): отбрасываем заголовочный квадратный коллаж-превью для Проводника
    if raw_blobs.len() >= 2 && is_probable_header_collage_blob(&raw_blobs[0]) {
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

fn invert_ranges(total_len: usize, excluded: &[(usize, usize)]) -> Vec<(usize, usize)> {
    if excluded.is_empty() {
        return vec![(0, total_len)];
    }
    let mut sorted = excluded.to_vec();
    sorted.sort_by_key(|r| r.0);

    let mut gaps = Vec::with_capacity(sorted.len() + 1);
    let mut cursor = 0usize;
    for (s, e) in sorted {
        if s > cursor {
            gaps.push((cursor, s.min(total_len)));
        }
        cursor = cursor.max(e).min(total_len);
    }
    if cursor < total_len {
        gaps.push((cursor, total_len));
    }
    gaps
}

/// Точно измеряет длину одного `zstd`-фрейма по заголовку и 3-байтовым заголовкам блоков RFC 8878.
fn measure_zstd_frame(slice: &[u8]) -> Option<usize> {
    if slice.len() < 9 || slice[0..4] != [0x28, 0xB5, 0x2F, 0xFD] {
        return None;
    }

    let fhd = slice[4];
    if (fhd & 0x08) != 0 {
        return None;
    }

    let single_segment = (fhd & 0x20) != 0;
    let content_checksum = (fhd & 0x04) != 0;
    let dict_id_flag = fhd & 0x03;
    let fcs_flag = fhd >> 6;

    let mut p = 5usize;
    if !single_segment {
        p += 1;
    }

    let dict_id_len = match dict_id_flag {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 4,
    };
    p += dict_id_len;

    let fcs_len = match fcs_flag {
        0 => {
            if single_segment {
                1
            } else {
                0
            }
        }
        1 => 2,
        2 => 4,
        _ => 8,
    };
    p += fcs_len;

    if p + 3 > slice.len() {
        return None;
    }

    loop {
        if p + 3 > slice.len() {
            return None;
        }
        let hdr =
            (slice[p] as u32) | ((slice[p + 1] as u32) << 8) | ((slice[p + 2] as u32) << 16);
        p += 3;

        let last_block = (hdr & 1) != 0;
        let block_type = (hdr >> 1) & 0x03;
        let block_size = (hdr >> 3) as usize;

        if block_size > 128 * 1024 {
            return None;
        }

        let payload_len = match block_type {
            0 => block_size,
            1 => 1,
            2 => block_size,
            _ => return None,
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

        // 3. GIF (`GIF87a` / `GIF89a`)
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
            0x3B => return Some(p + 1),
            0x21 => {
                if p + 2 >= slice.len() {
                    return None;
                }
                p += 2;
                skip_sub_blocks(slice, &mut p)?;
            }
            0x2C => {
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
                p += 1;
                skip_sub_blocks(slice, &mut p)?;
            }
            _ => return None,
        }
    }
    None
}

fn measure_jpeg_stream(slice: &[u8]) -> Option<usize> {
    if slice.len() < 16 || slice[0] != 0xFF || slice[1] != 0xD8 {
        return None;
    }
    let mut p = 2usize;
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
            return if saw_sos { Some(p) } else { None };
        }
        if marker == 0x00 || marker == 0xD8 {
            return None;
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if p + 2 > slice.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([slice[p], slice[p + 1]]) as usize;
        if seg_len < 2 || p + seg_len > slice.len() {
            return None;
        }
        p += seg_len;

        if marker == 0xDA {
            saw_sos = true;
            while p + 1 < slice.len() {
                if slice[p] != 0xFF {
                    p += 1;
                    continue;
                }
                let mut m_pos = p + 1;
                while m_pos < slice.len() && slice[m_pos] == 0xFF {
                    m_pos += 1;
                }
                if m_pos >= slice.len() {
                    return None;
                }
                let next_m = slice[m_pos];
                if next_m == 0x00 || (0xD0..=0xD7).contains(&next_m) {
                    p = m_pos + 1;
                    continue;
                }
                p = m_pos - 1;
                break;
            }
        }
    }
    None
}

fn try_extract_qdatastream_positions_outside_blobs(
    raw: &[u8],
    excluded_blobs: &[(usize, usize)],
    expected_count: usize,
) -> Option<Vec<Vec2>> {
    if expected_count < 2 {
        return None;
    }

    let gaps = invert_ranges(raw.len(), excluded_blobs);
    let mut candidates = Vec::new();

    for (g_start, g_end) in gaps {
        if g_end.saturating_sub(g_start) < 72 {
            continue;
        }
        let seg = &raw[g_start..g_end];
        let mut i = 0usize;
        while i + 72 <= seg.len() {
            let m33_bits = u64::from_be_bytes([
                seg[i + 64],
                seg[i + 65],
                seg[i + 66],
                seg[i + 67],
                seg[i + 68],
                seg[i + 69],
                seg[i + 70],
                seg[i + 71],
            ]);
            if m33_bits != 0x3FF0_0000_0000_0000 {
                i += 1;
                continue;
            }

            let m13_bits = u64::from_be_bytes(seg[i + 16..i + 24].try_into().unwrap_or([1; 8]));
            let m23_bits = u64::from_be_bytes(seg[i + 40..i + 48].try_into().unwrap_or([1; 8]));
            if m13_bits != 0 || m23_bits != 0 {
                i += 1;
                continue;
            }

            let m11 = f64::from_be_bytes(seg[i..i + 8].try_into().unwrap_or([0; 8]));
            let m12 = f64::from_be_bytes(seg[i + 8..i + 16].try_into().unwrap_or([0; 8]));
            let m21 = f64::from_be_bytes(seg[i + 24..i + 32].try_into().unwrap_or([0; 8]));
            let m22 = f64::from_be_bytes(seg[i + 32..i + 40].try_into().unwrap_or([0; 8]));
            let dx = f64::from_be_bytes(seg[i + 48..i + 56].try_into().unwrap_or([0; 8]));
            let dy = f64::from_be_bytes(seg[i + 56..i + 64].try_into().unwrap_or([0; 8]));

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
    use rusqlite::params;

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

    fn encode_qt_latin1_utf8(raw_bytes: &[u8]) -> String {
        raw_bytes.iter().map(|&b| b as char).collect()
    }

    fn make_qvariant_qtransform_latin1(m11: f64, m22: f64, dx: f64, dy: f64) -> String {
        let mut b = Vec::with_capacity(77);
        b.extend_from_slice(&0x50u32.to_be_bytes());
        b.push(0);
        for v in [m11, 0.0, 0.0, 0.0, m22, 0.0, dx, dy, 1.0] {
            b.extend_from_slice(&v.to_be_bytes());
        }
        encode_qt_latin1_utf8(&b)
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
    fn test_pureref2_swapped_sqlite_header_reconstructs_exact_layout_without_thumbnail_or_deleted_ghosts() {
        // Собираем реальную многостраничную базу SQLite 3 PureRef 2.1 с 256x256 коллажем,
        // удалённым кадром в freelist и двумя крупными многостраничными JPEG (> 64 КБ, ~18 overflow-страниц по 4 КБ каждый)
        let db_file = std::env::temp_dir().join("refloupe_pur21_raw_db.sqlite");
        let pur_file = std::env::temp_dir().join("refloupe_pur21_swapped.pur");
        let _ = std::fs::remove_file(&db_file);
        let _ = std::fs::remove_file(&pur_file);

        let thumb_collage_256 = make_noisy_jpeg(256, 256, 99);
        let live_jpg_1 = make_noisy_jpeg(360, 240, 101);
        let live_jpg_2 = make_noisy_jpeg(240, 360, 202);
        let deleted_ghost_jpg = make_noisy_jpeg(320, 320, 303);
        assert!(live_jpg_1.len() > 60_000);
        assert!(live_jpg_2.len() > 60_000);

        {
            let conn = Connection::open(&db_file).unwrap();
            conn.execute_batch(
                "PRAGMA page_size = 4096;
                 CREATE TABLE metadata (id INTEGER PRIMARY KEY, application_version TEXT, thumbnail BLOB);
                 CREATE TABLE images (id INTEGER PRIMARY KEY, source_type INTEGER, origin TEXT, source TEXT, format TEXT, checksum TEXT, data BLOB, width INTEGER, height INTEGER);
                 CREATE TABLE items (parent INTEGER, id INTEGER PRIMARY KEY, name TEXT, transform BLOB, z REAL);
                 CREATE TABLE items_images (image INTEGER, id INTEGER PRIMARY KEY, image_transform BLOB, image_bounds BLOB);",
            )
            .unwrap();

            conn.execute(
                "INSERT INTO metadata (id, application_version, thumbnail) VALUES (0, '2.1.6', ?1)",
                params![thumb_collage_256],
            )
            .unwrap();

            // Вставляем кадр, который затем удалим (его страницы останутся в SQLite freelist!)
            conn.execute(
                "INSERT INTO images (id, source_type, origin, source, format, checksum, data, width, height)
                 VALUES (50, 1, 'C:/refs/deleted_ghost.jpg', 'C:/refs/deleted_ghost.jpg', 'JPG', 'deadbeef', ?1, 320, 320)",
                params![deleted_ghost_jpg],
            )
            .unwrap();

            conn.execute(
                "INSERT INTO images (id, source_type, origin, source, format, checksum, data, width, height)
                 VALUES (0, 1, 'C:/refs/Queen (1).jpg', 'C:/refs/Queen (1).jpg', 'JPG', 'aaa', ?1, 360, 240)",
                params![live_jpg_1],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO images (id, source_type, origin, source, format, checksum, data, width, height)
                 VALUES (1, 1, 'C:/refs/Queen (2).jpg', 'C:/refs/Queen (2).jpg', 'JPG', 'bbb', ?1, 240, 360)",
                params![live_jpg_2],
            )
            .unwrap();

            // Удаляем кадр #50 без VACUUM — как делает PureRef при редактировании сцены
            conn.execute("DELETE FROM images WHERE id = 50", []).unwrap();

            let t0 = make_qvariant_qtransform_latin1(1.25, 1.25, 500.0, 300.0);
            let ti0 = make_qvariant_qtransform_latin1(1.0, 1.0, -180.0, -120.0);
            conn.execute(
                "INSERT INTO items (parent, id, name, transform, z) VALUES (-1, 0, 'Queen (1)', ?1, 1.0)",
                params![t0],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO items_images (image, id, image_transform, image_bounds) VALUES (0, 0, ?1, NULL)",
                params![ti0],
            )
            .unwrap();

            let t1 = make_qvariant_qtransform_latin1(1.25, 1.25, 950.0, 300.0);
            let ti1 = make_qvariant_qtransform_latin1(1.0, 1.0, -120.0, -180.0);
            conn.execute(
                "INSERT INTO items (parent, id, name, transform, z) VALUES (-1, 1, 'Queen (2)', ?1, 2.0)",
                params![t1],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO items_images (image, id, image_transform, image_bounds) VALUES (1, 1, ?1, NULL)",
                params![ti1],
            )
            .unwrap();
        }

        let sqlite_raw = std::fs::read(&db_file).unwrap();
        let sql_len = sqlite_raw.len();

        // Формируем бинарный заголовок PureRef 2.1 с UTF-16BE "2.1", u64_be(sql_len) и 256x256 коллажем
        let mut pur_hdr = Vec::new();
        pur_hdr.extend_from_slice(&6u32.to_be_bytes());
        pur_hdr.extend_from_slice(&[0x00, b'2', 0x00, b'.', 0x00, b'1']);
        pur_hdr.extend_from_slice(&0u32.to_be_bytes());
        pur_hdr.extend_from_slice(&(sql_len as u64).to_be_bytes());
        pur_hdr.extend_from_slice(&10u32.to_be_bytes());
        pur_hdr.extend_from_slice(&[0x00, b'2', 0x00, b'.', 0x00, b'1', 0x00, b'.', 0x00, b'6']);
        pur_hdr.extend_from_slice(&(thumb_collage_256.len() as u32).to_be_bytes());
        pur_hdr.extend_from_slice(&thumb_collage_256);

        let hdr_len = pur_hdr.len();
        assert!(hdr_len < sql_len);

        // Меняем местами `[0..hdr_len]` базы SQLite и заголовок PureRef 2.1 (перенося начало SQLite в хвост `.pur`)
        let mut swapped_pur = Vec::with_capacity(sql_len + hdr_len);
        swapped_pur.extend_from_slice(&pur_hdr);
        swapped_pur.extend_from_slice(&sqlite_raw[hdr_len..sql_len]);
        swapped_pur.extend_from_slice(&sqlite_raw[..hdr_len]);
        std::fs::write(&pur_file, &swapped_pur).unwrap();

        // 1. Потоковый карвер возвращает ровно 2 живых JPEG побайтово без коллажа 256x256 и без призрака #50!
        let carved = carve_embedded_images_from_pur(&swapped_pur);
        assert_eq!(carved.len(), 2);
        assert_eq!(carved[0].1, live_jpg_1);
        assert_eq!(carved[1].1, live_jpg_2);

        // 2. Загрузчик сцены восстанавливает имена файлов, точные размеры (360*1.25 = 450, 240*1.25 = 300) и позиции!
        let scene = load_pur_scene_with_progress_blocking(&pur_file, None).unwrap();
        assert_eq!(scene.items.len(), 2);
        assert_eq!(scene.items[0].source.display_name(), "Queen (1).jpg");
        assert_eq!(scene.items[1].source.display_name(), "Queen (2).jpg");
        assert_eq!(scene.items[0].original_dims, (360, 240));
        assert_eq!(scene.items[1].original_dims, (240, 360));
        assert!((scene.items[0].size.x - 450.0).abs() < 0.5);
        assert!((scene.items[0].size.y - 300.0).abs() < 0.5);
        assert!((scene.items[0].center().x - 500.0).abs() < 0.5);
        assert!((scene.items[0].center().y - 300.0).abs() < 0.5);

        let _ = std::fs::remove_file(&db_file);
        let _ = std::fs::remove_file(&pur_file);
    }

    #[test]
    fn test_pur_v1_and_v2_carver_drops_256x256_header_collage_and_skips_inner_exif_thumb() {
        // Проверяем отсечение квадратного 256x256 коллажа даже для заголовка PureRef 1.x!
        let collage_256 = make_noisy_jpeg(256, 256, 5);
        let mut fake_pur = vec![0x00, 0x0B, 0x00, 0x00];
        fake_pur.extend_from_slice(&(collage_256.len() as u32).to_be_bytes());
        fake_pur.extend_from_slice(&collage_256);

        let png_a = make_small_png(40, 24, 140);
        fake_pur.extend_from_slice(b"\x00\x00scene_item_1\x00\x00");
        fake_pur.extend_from_slice(&(png_a.len() as u32).to_be_bytes());
        fake_pur.extend_from_slice(&png_a);

        // Встроенный JPEG с внутренним EXIF-миниатюрным JPEG внутри сегмента APP1 (FF E1)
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

        let header_collage = make_small_png(32, 32, 77);
        let mut fake_pur = vec![0x00, 0x0B, 0x00, 0x00];
        fake_pur.extend_from_slice(&(header_collage.len() as u32).to_be_bytes());
        fake_pur.extend_from_slice(&header_collage);
        fake_pur.extend_from_slice(&(inner_scene.len() as u32).to_be_bytes());
        fake_pur.extend_from_slice(&compressed);

        let carved = carve_embedded_images_with_ranges(&fake_pur);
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

    #[test]
    fn test_pureref2_streaming_disk_reconstruct_and_lazy_placeholder_mode() {
        let db_file = std::env::temp_dir().join("refloupe_pur21_lazy70_db.sqlite");
        let pur_file = std::env::temp_dir().join("refloupe_pur21_lazy70.pur");
        let _ = std::fs::remove_file(&db_file);
        let _ = std::fs::remove_file(&pur_file);

        let sample_jpg = make_noisy_jpeg(48, 32, 77);
        let thumb_256 = make_small_png(32, 32, 120);
        let count = 70i64; // > PUR2_LAZY_IMAGE_COUNT_THRESHOLD (64) -> мгновенный ленивый режим!

        {
            let conn = Connection::open(&db_file).unwrap();
            conn.execute_batch(
                "PRAGMA page_size = 4096;
                 CREATE TABLE metadata (id INTEGER PRIMARY KEY, application_version TEXT, thumbnail BLOB);
                 CREATE TABLE images (id INTEGER PRIMARY KEY, source_type INTEGER, origin TEXT, source TEXT, format TEXT, checksum TEXT, data BLOB, width INTEGER, height INTEGER);
                 CREATE TABLE items (parent INTEGER, id INTEGER PRIMARY KEY, name TEXT, transform BLOB, z REAL);
                 CREATE TABLE items_images (image INTEGER, id INTEGER PRIMARY KEY, image_transform BLOB, image_bounds BLOB);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO metadata (id, application_version, thumbnail) VALUES (0, '2.1.6', ?1)",
                params![thumb_256],
            )
            .unwrap();

            for i in 0..count {
                let name = format!("Shot ({})", i + 1);
                let src_path = format!("C:/refs/{}.jpg", name);
                conn.execute(
                    "INSERT INTO images (id, source_type, origin, source, format, checksum, data, width, height)
                     VALUES (?1, 1, ?2, ?2, 'JPG', 'chk', ?3, 48, 32)",
                    params![i, src_path, sample_jpg],
                )
                .unwrap();
                let t = make_qvariant_qtransform_latin1(2.0, 2.0, (i as f64) * 120.0, 100.0);
                let ti = make_qvariant_qtransform_latin1(1.0, 1.0, -24.0, -16.0);
                conn.execute(
                    "INSERT INTO items (parent, id, name, transform, z) VALUES (-1, ?1, ?2, ?3, ?4)",
                    params![i, name, t, (i + 1) as f64],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO items_images (image, id, image_transform, image_bounds) VALUES (?1, ?1, ?2, NULL)",
                    params![i, ti],
                )
                .unwrap();
            }
        }

        let sqlite_raw = std::fs::read(&db_file).unwrap();
        let sql_len = sqlite_raw.len();
        let mut pur_hdr = Vec::new();
        pur_hdr.extend_from_slice(&6u32.to_be_bytes());
        pur_hdr.extend_from_slice(&[0x00, b'2', 0x00, b'.', 0x00, b'1']);
        pur_hdr.extend_from_slice(&0u32.to_be_bytes());
        pur_hdr.extend_from_slice(&(sql_len as u64).to_be_bytes());
        pur_hdr.extend_from_slice(&(thumb_256.len() as u32).to_be_bytes());
        pur_hdr.extend_from_slice(&thumb_256);

        let hdr_len = pur_hdr.len();
        assert!(hdr_len < sql_len);
        let mut swapped = Vec::with_capacity(sql_len + hdr_len);
        swapped.extend_from_slice(&pur_hdr);
        swapped.extend_from_slice(&sqlite_raw[hdr_len..sql_len]);
        swapped.extend_from_slice(&sqlite_raw[..hdr_len]);
        std::fs::write(&pur_file, &swapped).unwrap();

        let scene = load_pur_scene_with_progress_blocking(&pur_file, None).unwrap();
        assert_eq!(scene.items.len(), 70);
        // Карточки открылись мгновенно в ленивом режиме (серые заглушки), но с точными размерами (48*2=96, 32*2=64)!
        assert!(scene.items[0].lod.is_placeholder);
        assert_eq!(scene.items[0].original_dims, (48, 32));
        assert!((scene.items[0].size.x - 96.0).abs() < 0.5);
        assert!((scene.items[0].size.y - 64.0).abs() < 0.5);

        // По требованию оригинал читается с диска из реконструированной SQLite-базы байт-в-байт!
        let fetched = scene.items[0].source.read_bytes().unwrap();
        assert_eq!(fetched.as_slice(), sample_jpg.as_slice());

        // Проверяем фоновый апгрейд серой заглушки через decode_lod_upgrade_blocking(InitialLod)
        let req = crate::canvas::LodUpgradeRequest {
            item_id: scene.items[0].id,
            source: scene.items[0].source.clone(),
            target: crate::canvas::item::LodUpgradeTarget::InitialLod,
            rotation_deg: 0.0,
            flip_x: false,
            flip_y: false,
            crop_uv: [0.0, 0.0, 1.0, 1.0],
            transform_key: scene.items[0].transform_key(),
        };
        let out = crate::canvas::importer::decode_lod_upgrade_blocking(req).unwrap();
        match out {
            crate::canvas::importer::LodUpgradeOutput::InitialLod { lod, orig_dims } => {
                assert!(!lod.is_placeholder);
                assert_eq!(orig_dims, (48, 32));
            }
            _ => panic!("Expected InitialLod output"),
        }

        let _ = std::fs::remove_file(&db_file);
        let _ = std::fs::remove_file(&pur_file);
    }
}
