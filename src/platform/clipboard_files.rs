#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use glam::Vec2;
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::{ColorType, ImageEncoder};
use serde::{Deserialize, Serialize};

use crate::canvas::item::{CanvasGroupId, CanvasItem};
use crate::io::converter::sanitize_filename_stem;
use crate::io::formats::{decode_static_image, RgbaBitmap};
use crate::io::lossless_pack::restore_original_bytes_for_ext;
use crate::io::source::MediaSource;

/// Пользовательский формат системного буфера обмена Windows для переноса карточек между окнами RefLoupe
/// с сохранением взаимного расположения, размеров, поворотов, обрезки и групп Draw.io.
pub const REFLOUPE_CLIPBOARD_FORMAT_NAME: &str = "RefLoupe.CanvasItems.v1";
const PREFERRED_DROPEFFECT_FORMAT_NAME: &str = "Preferred DropEffect";

/// Стандартные идентификаторы форматов буфера обмена Windows.
const CF_DIB_ID: u32 = 8;
const CF_HDROP_ID: u32 = 15;
/// `DROPEFFECT_COPY = 1` — явно подсказывает Проводнику Windows копировать файлы, а не перемещать.
const DROPEFFECT_COPY: u32 = 1;
/// Порог возраста временных папок буфера обмена при автоочистке на старте (6 часов),
/// чтобы запуск второго окна RefLoupe не удалил только что скопированные файлы из первого окна.
const STALE_CLIPBOARD_DIR_AGE_SECS: u64 = 6 * 3600;
/// Максимальное число пикселей для попутной записи растра `CF_DIB` (при копировании 1 фото).
const MAX_DIB_PIXELS: u64 = 36_000_000;

static CLIP_BATCH_SEQ: AtomicU64 = AtomicU64::new(1);

/// Данные одной карточки в межоконном буфере обмена RefLoupe.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClipboardCanvasItemEntry {
    pub file_path: String,
    pub display_name: String,
    pub rel_pos: [f32; 2],
    pub size: [f32; 2],
    pub uncropped_size: [f32; 2],
    pub rotation_deg: f32,
    pub flip_x: bool,
    pub flip_y: bool,
    pub crop_uv: [f32; 4],
    pub local_group: Option<u32>,
}

/// JSON-пакет, записываемый в формат буфера обмена `RefLoupe.CanvasItems.v1`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClipboardCanvasPayload {
    pub version: u32,
    pub items: Vec<ClipboardCanvasItemEntry>,
}

/// Подготовленная на UI-потоке задача копирования одной карточки в системный буфер обмена.
#[derive(Debug, Clone)]
pub struct ClipboardCopyJob {
    pub source: MediaSource,
    pub display_name: String,
    pub fallback_bmp: Option<RgbaBitmap>,
    pub missing_source: bool,
    pub position: Vec2,
    pub size: Vec2,
    pub uncropped_size: Vec2,
    pub rotation_deg: f32,
    pub flip_x: bool,
    pub flip_y: bool,
    pub crop_uv: [f32; 4],
    pub group_id: Option<CanvasGroupId>,
}

impl ClipboardCopyJob {
    pub fn from_canvas_item(item: &CanvasItem) -> Self {
        let needs_fallback =
            item.missing_source || matches!(item.source, MediaSource::Clipboard { .. });
        Self {
            source: item.source.clone(),
            display_name: item.source.display_name(),
            fallback_bmp: if needs_fallback {
                Some(item.best_in_memory_bitmap().clone())
            } else {
                None
            },
            missing_source: item.missing_source,
            position: item.position,
            size: item.size,
            uncropped_size: item.uncropped_size,
            rotation_deg: item.rotation_deg,
            flip_x: item.flip_x,
            flip_y: item.flip_y,
            crop_uv: item.crop_uv,
            group_id: item.group_id,
        }
    }

    pub fn from_viewer_source(source: MediaSource, fallback_bmp: Option<RgbaBitmap>) -> Self {
        let display_name = source.display_name();
        Self {
            source,
            display_name,
            fallback_bmp,
            missing_source: false,
            position: Vec2::ZERO,
            size: Vec2::ZERO,
            uncropped_size: Vec2::ZERO,
            rotation_deg: 0.0,
            flip_x: false,
            flip_y: false,
            crop_uv: [0.0, 0.0, 1.0, 1.0],
            group_id: None,
        }
    }
}

/// Результат копирования в системный буфер обмена Windows.
#[derive(Debug, Clone)]
pub struct ClipboardCopySummary {
    pub copied_items: usize,
    pub hdrop_files: usize,
    pub extracted_temp_files: usize,
}

/// Содержимое системного буфера обмена при нажатии `Ctrl+V` в RefLoupe.
#[derive(Debug, Clone)]
pub enum SystemClipboardContent {
    /// Карточки, скопированные из другого (или текущего) окна RefLoupe с раскладкой и группами.
    RefLoupeItems(ClipboardCanvasPayload),
    /// Файлы или папки, скопированные в Проводнике Windows (`CF_HDROP`).
    Files(Vec<PathBuf>),
}

/// Результат материализации набора карточек в реальные файлы на диске + JSON-пакет раскладки.
#[derive(Debug, Clone)]
pub struct MaterializedClipboardBatch {
    pub hdrop_paths: Vec<PathBuf>,
    pub payload: ClipboardCanvasPayload,
    pub extracted_temp_files: usize,
    pub staging_dir: Option<PathBuf>,
}

/// Удаляет при старте программы старые временные папки буфера обмена `refloupe_clip_*` (старше 6 часов),
/// не мешая параллельно открытым окнам RefLoupe обмениваться файлами через `Ctrl+C` / `Ctrl+V`.
pub fn cleanup_stale_clipboard_temp_dirs() {
    let my_prefix = format!("refloupe_clip_{}_", std::process::id());
    let now = SystemTime::now();
    let max_age = Duration::from_secs(STALE_CLIPBOARD_DIR_AGE_SECS);

    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("refloupe_clip_") || name_str.starts_with(&my_prefix) {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let is_old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .map(|age| age >= max_age)
            .unwrap_or(false);
        if is_old {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

fn split_name_stem_ext(display_name: &str, fallback_ext: &str) -> (String, String) {
    let trimmed = display_name.trim();
    if let Some((stem, ext)) = trimmed.rsplit_once('.') {
        let clean_ext = ext.trim().to_ascii_lowercase();
        if !clean_ext.is_empty()
            && clean_ext.len() <= 8
            && clean_ext.chars().all(|c| c.is_ascii_alphanumeric())
        {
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

fn reserve_unique_staging_path(
    staging_dir: &Path,
    stem: &str,
    ext: &str,
    reserved: &mut HashSet<String>,
) -> PathBuf {
    let safe_stem = sanitize_filename_stem(stem);
    let safe_ext = if ext.is_empty() { "png" } else { ext };

    for idx in 1usize..=100_000 {
        let fname = if idx == 1 {
            format!("{}.{}", safe_stem, safe_ext)
        } else {
            format!("{}_{}.{}", safe_stem, idx, safe_ext)
        };
        let key = fname.to_ascii_lowercase();
        let candidate = staging_dir.join(&fname);
        if !reserved.contains(&key) && !candidate.exists() {
            reserved.insert(key);
            return candidate;
        }
    }
    staging_dir.join(format!("{}_copy.{}", safe_stem, safe_ext))
}

fn create_staging_dir(base_temp_dir: &Path) -> anyhow::Result<PathBuf> {
    let pid = std::process::id();
    let seq = CLIP_BATCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = base_temp_dir.join(format!("refloupe_clip_{}_{}", pid, seq));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Материализует список карточек для буфера обмена:
/// - файлы с диска передаются напрямую (0 копирований на диск);
/// - карточки из архивов, `.rfb`, `.pur` и буфера обмена извлекаются с родным именем во временную папку;
/// - координаты нормализуются от `(0, 0)`, а группы Draw.io (>= 2 скопированных элементов) перенумеруются компактно.
pub fn materialize_clipboard_copy_jobs(
    jobs: &[ClipboardCopyJob],
    base_temp_dir: &Path,
) -> anyhow::Result<MaterializedClipboardBatch> {
    if jobs.is_empty() {
        anyhow::bail!("Нет выбранных изображений для копирования");
    }

    // 1. Вычисляем левый верхний угол выделения и перенумеруем группы, у которых скопировано >= 2 элементов
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut group_counts: HashMap<CanvasGroupId, usize> = HashMap::new();
    for job in jobs {
        min_x = min_x.min(job.position.x);
        min_y = min_y.min(job.position.y);
        if let Some(gid) = job.group_id {
            *group_counts.entry(gid).or_insert(0) += 1;
        }
    }
    if !min_x.is_finite() {
        min_x = 0.0;
    }
    if !min_y.is_finite() {
        min_y = 0.0;
    }

    let mut group_remap: HashMap<CanvasGroupId, u32> = HashMap::new();
    let mut next_local_group: u32 = 0;

    let mut staging_dir: Option<PathBuf> = None;
    let mut reserved_names: HashSet<String> = HashSet::new();
    let mut seen_hdrop_keys: HashSet<String> = HashSet::new();
    let mut hdrop_paths: Vec<PathBuf> = Vec::with_capacity(jobs.len());
    let mut entries: Vec<ClipboardCanvasItemEntry> = Vec::with_capacity(jobs.len());
    let mut extracted_temp_files = 0usize;

    for job in jobs {
        let resolved_path: Option<PathBuf> = match &job.source {
            MediaSource::DiskFile(p) if !job.missing_source && p.is_file() => Some(p.clone()),
            _ => {
                // Извлекаем оригинал во временную папку буфера, чтобы Проводник и другие окна получили реальный файл
                let (stem, desired_ext) =
                    split_name_stem_ext(&job.display_name, &job.source.extension_lower());

                let file_bytes_and_ext: Option<(Vec<u8>, String)> = if !job.missing_source
                    && !matches!(job.source, MediaSource::Clipboard { .. })
                {
                    if let Ok(raw) = job.source.read_bytes() {
                        restore_original_bytes_for_ext(&raw, &desired_ext)
                            .ok()
                            .or_else(|| Some(((*raw).clone(), desired_ext.clone())))
                    } else {
                        None
                    }
                } else {
                    None
                }
                .or_else(|| {
                    let bmp = job.fallback_bmp.as_ref()?;
                    let mut png = Vec::new();
                    PngEncoder::new_with_quality(
                        &mut png,
                        CompressionType::Fast,
                        PngFilterType::Sub,
                    )
                    .write_image(&bmp.rgba, bmp.width, bmp.height, ColorType::Rgba8.into())
                    .ok()?;
                    Some((png, "png".to_string()))
                });

                if let Some((bytes, final_ext)) = file_bytes_and_ext {
                    let dir = match staging_dir.as_ref() {
                        Some(d) => d.clone(),
                        None => {
                            let created = create_staging_dir(base_temp_dir)?;
                            staging_dir = Some(created.clone());
                            created
                        }
                    };
                    let dest =
                        reserve_unique_staging_path(&dir, &stem, &final_ext, &mut reserved_names);
                    std::fs::write(&dest, &bytes)?;
                    extracted_temp_files += 1;
                    Some(dest)
                } else {
                    None
                }
            }
        };

        let Some(path) = resolved_path else {
            continue;
        };

        let hdrop_key = path.to_string_lossy().to_ascii_lowercase();
        if seen_hdrop_keys.insert(hdrop_key) {
            hdrop_paths.push(path.clone());
        }

        let local_group = job.group_id.and_then(|gid| {
            if group_counts.get(&gid).copied().unwrap_or(0) >= 2 {
                let mapped = *group_remap.entry(gid).or_insert_with(|| {
                    let id = next_local_group;
                    next_local_group += 1;
                    id
                });
                Some(mapped)
            } else {
                None
            }
        });

        entries.push(ClipboardCanvasItemEntry {
            file_path: path.to_string_lossy().into_owned(),
            display_name: job.display_name.clone(),
            rel_pos: [job.position.x - min_x, job.position.y - min_y],
            size: [job.size.x, job.size.y],
            uncropped_size: [job.uncropped_size.x, job.uncropped_size.y],
            rotation_deg: job.rotation_deg,
            flip_x: job.flip_x,
            flip_y: job.flip_y,
            crop_uv: job.crop_uv,
            local_group,
        });
    }

    if hdrop_paths.is_empty() || entries.is_empty() {
        anyhow::bail!("Не удалось подготовить файлы изображений для копирования");
    }

    Ok(MaterializedClipboardBatch {
        hdrop_paths,
        payload: ClipboardCanvasPayload {
            version: 1,
            items: entries,
        },
        extracted_temp_files,
        staging_dir,
    })
}

/// Строит бинарный блок Windows `CF_HDROP` (`DROPFILES` 20 байт + UTF-16LE список путей с двойным нулём).
pub fn build_cf_hdrop_bytes(paths: &[PathBuf]) -> Vec<u8> {
    let mut wide_units: Vec<u16> = Vec::new();
    for p in paths {
        let s = p.to_string_lossy();
        wide_units.extend(s.encode_utf16());
        wide_units.push(0);
    }
    wide_units.push(0);

    let mut out = Vec::with_capacity(20 + wide_units.len() * 2);
    // struct DROPFILES { pFiles: u32, pt.x: i32, pt.y: i32, fNC: i32, fWide: i32 }
    out.extend_from_slice(&20u32.to_le_bytes()); // pFiles
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    out.extend_from_slice(&0i32.to_le_bytes()); // fNC
    out.extend_from_slice(&1i32.to_le_bytes()); // fWide = TRUE (UTF-16LE)
    for unit in wide_units {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// Разбирает бинарный блок Windows `CF_HDROP` (поддерживает как UTF-16LE `fWide != 0`, так и ANSI `fWide == 0`).
pub fn parse_cf_hdrop_bytes(bytes: &[u8]) -> Vec<PathBuf> {
    if bytes.len() < 20 {
        return Vec::new();
    }
    let p_files = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let f_wide = i32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    if p_files < 20 || p_files >= bytes.len() {
        return Vec::new();
    }

    let data = &bytes[p_files..];
    let mut paths = Vec::new();

    if f_wide != 0 {
        let mut units = Vec::with_capacity(data.len() / 2);
        for pair in data.chunks_exact(2) {
            units.push(u16::from_le_bytes([pair[0], pair[1]]));
        }
        let mut start = 0usize;
        while start < units.len() {
            if units[start] == 0 {
                break;
            }
            let mut end = start;
            while end < units.len() && units[end] != 0 {
                end += 1;
            }
            if end > start {
                let s = String::from_utf16_lossy(&units[start..end]);
                if !s.is_empty() {
                    paths.push(PathBuf::from(s));
                }
            }
            start = end + 1;
        }
    } else {
        let mut start = 0usize;
        while start < data.len() {
            if data[start] == 0 {
                break;
            }
            let mut end = start;
            while end < data.len() && data[end] != 0 {
                end += 1;
            }
            if end > start {
                let s = String::from_utf8_lossy(&data[start..end]).into_owned();
                if !s.is_empty() {
                    paths.push(PathBuf::from(s));
                }
            }
            start = end + 1;
        }
    }

    paths
}

/// Строит бинарный блок Windows `CF_DIB` (`BITMAPINFOHEADER` 40 байт + bottom-up BGRA32 пиксели)
/// для бесшовной вставки одиночного изображения в редакторы, мессенджеры и браузер.
pub fn build_cf_dib_bytes(bmp: &RgbaBitmap) -> Option<Vec<u8>> {
    if bmp.width == 0 || bmp.height == 0 {
        return None;
    }
    let px_count = (bmp.width as u64).checked_mul(bmp.height as u64)?;
    if px_count > MAX_DIB_PIXELS {
        return None;
    }
    let expected_len = (px_count as usize).checked_mul(4)?;
    if bmp.rgba.len() < expected_len {
        return None;
    }

    let mut out = Vec::with_capacity(40 + expected_len);
    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(bmp.width as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&(bmp.height as i32).to_le_bytes()); // biHeight (>0 => bottom-up)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&(expected_len as u32).to_le_bytes()); // biSizeImage
    out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    let row_bytes = (bmp.width as usize) * 4;
    for y in (0..bmp.height as usize).rev() {
        let row = &bmp.rgba[y * row_bytes..(y + 1) * row_bytes];
        for px in row.chunks_exact(4) {
            out.push(px[2]); // B
            out.push(px[1]); // G
            out.push(px[0]); // R
            out.push(px[3]); // A
        }
    }

    Some(out)
}

fn try_load_single_dib_for_job(job: &ClipboardCopyJob, file_path: &Path) -> Option<Vec<u8>> {
    if let Some(ref fb) = job.fallback_bmp {
        return build_cf_dib_bytes(fb);
    }
    let ext = file_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let raw = std::fs::read(file_path).ok()?;
    let bmp = decode_static_image(&ext, &raw).ok()?;
    build_cf_dib_bytes(&bmp)
}

/// Копирует выбранные карточки в системный буфер обмена Windows сразу в 3 совместимых форматах:
/// 1. `CF_HDROP` (+ `Preferred DropEffect = COPY`) — для `Ctrl+V` файлами в Проводник, на Рабочий стол, в Telegram/Photoshop;
/// 2. `RefLoupe.CanvasItems.v1` — для `Ctrl+V` в другом или том же окне RefLoupe с сохранением позиций, поворотов, обрезки и групп;
/// 3. `CF_DIB` (если выбрано 1 фото) — для `Ctrl+V` картинкой в мессенджеры, браузер и Paint.
pub fn copy_canvas_jobs_to_system_clipboard_blocking(
    jobs: Vec<ClipboardCopyJob>,
) -> anyhow::Result<ClipboardCopySummary> {
    let batch = materialize_clipboard_copy_jobs(&jobs, &std::env::temp_dir())?;
    let hdrop_bytes = build_cf_hdrop_bytes(&batch.hdrop_paths);
    let payload_json = serde_json::to_vec(&batch.payload)?;
    let dib_bytes = if jobs.len() == 1 && batch.hdrop_paths.len() == 1 {
        try_load_single_dib_for_job(&jobs[0], &batch.hdrop_paths[0])
    } else {
        None
    };

    write_windows_clipboard_multi(
        &hdrop_bytes,
        &payload_json,
        dib_bytes.as_deref(),
        &batch.hdrop_paths,
    )?;

    Ok(ClipboardCopySummary {
        copied_items: batch.payload.items.len(),
        hdrop_files: batch.hdrop_paths.len(),
        extracted_temp_files: batch.extracted_temp_files,
    })
}

/// Читает из системного буфера обмена Windows либо пакет карточек RefLoupe (`RefLoupe.CanvasItems.v1`),
/// либо список файлов/папок из Проводника (`CF_HDROP`). Возвращает `None`, если в буфере нет файлов/карточек.
pub fn read_system_clipboard_content_blocking() -> Option<SystemClipboardContent> {
    read_windows_clipboard_content()
}

// ===========================================================================
// Нативная реализация Win32 Clipboard API (без доп. крейтов и с ретраями OpenClipboard)
// ===========================================================================
#[cfg(target_os = "windows")]
mod win32_clip {
    use super::*;
    use std::ffi::c_void;
    use std::ptr::{copy_nonoverlapping, null_mut};

    const GMEM_MOVEABLE: u32 = 0x0002;
    const GMEM_ZEROINIT: u32 = 0x0040;

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(h_wnd_new_owner: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn RegisterClipboardFormatW(lpsz_format: *const u16) -> u32;
        fn SetClipboardData(u_format: u32, h_mem: *mut c_void) -> *mut c_void;
        fn GetClipboardData(u_format: u32) -> *mut c_void;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut c_void;
        fn GlobalLock(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h_mem: *mut c_void) -> i32;
        fn GlobalFree(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalSize(h_mem: *mut c_void) -> usize;
    }

    struct ClipboardGuard;
    impl ClipboardGuard {
        fn open() -> anyhow::Result<Self> {
            for attempt in 0..8 {
                if unsafe { OpenClipboard(null_mut()) } != 0 {
                    return Ok(Self);
                }
                if attempt < 7 {
                    std::thread::sleep(Duration::from_millis(12));
                }
            }
            anyhow::bail!("Системный буфер обмена Windows занят другой программой")
        }
    }
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    fn register_format(name: &str) -> u32 {
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        wide.push(0);
        unsafe { RegisterClipboardFormatW(wide.as_ptr()) }
    }

    fn set_clipboard_bytes(format_id: u32, bytes: &[u8]) -> anyhow::Result<()> {
        if format_id == 0 || bytes.is_empty() {
            return Ok(());
        }
        unsafe {
            let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len());
            if hmem.is_null() {
                anyhow::bail!("Не удалось выделить память для буфера обмена Windows");
            }
            let ptr = GlobalLock(hmem) as *mut u8;
            if ptr.is_null() {
                let _ = GlobalFree(hmem);
                anyhow::bail!("Не удалось заблокировать память буфера обмена Windows");
            }
            copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            let _ = GlobalUnlock(hmem);

            let res = SetClipboardData(format_id, hmem);
            if res.is_null() {
                let _ = GlobalFree(hmem);
                anyhow::bail!("Не удалось записать формат #{} в буфер обмена Windows", format_id);
            }
        }
        Ok(())
    }

    fn get_clipboard_bytes(format_id: u32) -> Option<Vec<u8>> {
        if format_id == 0 {
            return None;
        }
        unsafe {
            if IsClipboardFormatAvailable(format_id) == 0 {
                return None;
            }
            let hmem = GetClipboardData(format_id);
            if hmem.is_null() {
                return None;
            }
            let size = GlobalSize(hmem);
            if size == 0 {
                return None;
            }
            let ptr = GlobalLock(hmem) as *const u8;
            if ptr.is_null() {
                return None;
            }
            let slice = std::slice::from_raw_parts(ptr, size);
            let out = slice.to_vec();
            let _ = GlobalUnlock(hmem);
            Some(out)
        }
    }

    pub fn write_multi(
        hdrop_bytes: &[u8],
        payload_json: &[u8],
        dib_bytes: Option<&[u8]>,
    ) -> anyhow::Result<()> {
        let _guard = ClipboardGuard::open()?;
        if unsafe { EmptyClipboard() } == 0 {
            anyhow::bail!("Не удалось очистить буфер обмена Windows");
        }

        // 1. Список файлов для Проводника / Рабочего стола
        set_clipboard_bytes(CF_HDROP_ID, hdrop_bytes)?;

        // 2. Явный флаг операции "Копировать" (`DROPEFFECT_COPY`)
        let drop_effect_fmt = register_format(PREFERRED_DROPEFFECT_FORMAT_NAME);
        let _ = set_clipboard_bytes(drop_effect_fmt, &DROPEFFECT_COPY.to_le_bytes());

        // 3. Кастомная раскладка карточек RefLoupe (позиции, размеры, повороты, обрезка, группы)
        let refloupe_fmt = register_format(REFLOUPE_CLIPBOARD_FORMAT_NAME);
        if refloupe_fmt != 0 {
            let mut framed = Vec::with_capacity(4 + payload_json.len());
            framed.extend_from_slice(&(payload_json.len() as u32).to_le_bytes());
            framed.extend_from_slice(payload_json);
            let _ = set_clipboard_bytes(refloupe_fmt, &framed);
        }

        // 4. Растровая копия для вставки одиночного фото в мессенджеры и графические редакторы
        if let Some(dib) = dib_bytes {
            let _ = set_clipboard_bytes(CF_DIB_ID, dib);
        }

        Ok(())
    }

    pub fn read_content() -> Option<SystemClipboardContent> {
        let _guard = ClipboardGuard::open().ok()?;

        // 1. Сначала проверяем фирменный формат RefLoupe (перенос между окнами с раскладкой и группами)
        let refloupe_fmt = register_format(REFLOUPE_CLIPBOARD_FORMAT_NAME);
        if let Some(raw) = get_clipboard_bytes(refloupe_fmt) {
            if raw.len() >= 4 {
                let json_len = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
                let json_slice = if json_len > 0 && 4 + json_len <= raw.len() {
                    &raw[4..4 + json_len]
                } else {
                    raw.as_slice()
                };
                if let Ok(mut payload) = serde_json::from_slice::<ClipboardCanvasPayload>(json_slice)
                {
                    payload.items.retain(|it| Path::new(&it.file_path).exists());
                    if !payload.items.is_empty() {
                        return Some(SystemClipboardContent::RefLoupeItems(payload));
                    }
                }
            }
        }

        // 2. Иначе читаем обычный список файлов из Проводника (`CF_HDROP`)
        if let Some(hdrop_raw) = get_clipboard_bytes(CF_HDROP_ID) {
            let paths: Vec<PathBuf> = parse_cf_hdrop_bytes(&hdrop_raw)
                .into_iter()
                .filter(|p| p.exists())
                .collect();
            if !paths.is_empty() {
                return Some(SystemClipboardContent::Files(paths));
            }
        }

        None
    }
}

#[cfg(target_os = "windows")]
fn write_windows_clipboard_multi(
    hdrop_bytes: &[u8],
    payload_json: &[u8],
    dib_bytes: Option<&[u8]>,
    _paths: &[PathBuf],
) -> anyhow::Result<()> {
    win32_clip::write_multi(hdrop_bytes, payload_json, dib_bytes)
}

#[cfg(not(target_os = "windows"))]
fn write_windows_clipboard_multi(
    _hdrop_bytes: &[u8],
    _payload_json: &[u8],
    _dib_bytes: Option<&[u8]>,
    paths: &[PathBuf],
) -> anyhow::Result<()> {
    let mut clipboard = arboard::Clipboard::new()?;
    let joined = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    clipboard.set_text(joined)?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn read_windows_clipboard_content() -> Option<SystemClipboardContent> {
    win32_clip::read_content()
}

#[cfg(not(target_os = "windows"))]
fn read_windows_clipboard_content() -> Option<SystemClipboardContent> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::source::register_embedded_asset;

    #[test]
    fn test_cf_hdrop_utf16_roundtrip_with_cyrillic_and_spaces() {
        let paths = vec![
            PathBuf::from(r"C:\Users\Artist\Desktop\Мои референсы\поза 01.png"),
            PathBuf::from(r"D:\Art Archive\character_sheet.jpg"),
        ];
        let raw = build_cf_hdrop_bytes(&paths);
        assert!(raw.len() > 20);
        // Проверяем заголовок DROPFILES: pFiles=20, fWide=1
        assert_eq!(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]), 20);
        assert_eq!(i32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]), 1);

        let parsed = parse_cf_hdrop_bytes(&raw);
        assert_eq!(parsed, paths);
    }

    #[test]
    fn test_cf_dib_header_and_bottom_up_bgra_layout() {
        // 2x2: верхняя строка = красный, зелёный; нижняя строка = синий, белый
        let bmp = RgbaBitmap {
            width: 2,
            height: 2,
            rgba: vec![
                255, 0, 0, 255,   0, 255, 0, 255,
                0, 0, 255, 255,   255, 255, 255, 255,
            ],
        };
        let dib = build_cf_dib_bytes(&bmp).unwrap();
        assert_eq!(dib.len(), 40 + 16);
        assert_eq!(u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]), 40);
        assert_eq!(i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]), 2);
        assert_eq!(i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]), 2);
        // Первая строка DIB — это нижняя строка картинки (синий в BGRA: 255,0,0,255)
        assert_eq!(&dib[40..44], &[255, 0, 0, 255]);
        // Последняя строка DIB — верхняя строка (красный в BGRA: 0,0,255,255)
        assert_eq!(&dib[48..52], &[0, 0, 255, 255]);
    }

    #[test]
    fn test_materialize_jobs_preserves_disk_paths_extracts_embedded_and_remaps_groups() {
        let base_dir = std::env::temp_dir().join(format!(
            "refloupe_clip_unit_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base_dir);
        std::fs::create_dir_all(&base_dir).unwrap();

        let disk_file = base_dir.join("existing_ref.png");
        let bmp = RgbaBitmap {
            width: 8,
            height: 8,
            rgba: [120u8, 180, 240, 255].repeat(64),
        };
        let mut png_bytes = Vec::new();
        PngEncoder::new(&mut png_bytes)
            .write_image(&bmp.rgba, 8, 8, ColorType::Rgba8.into())
            .unwrap();
        std::fs::write(&disk_file, &png_bytes).unwrap();

        let emb_src = register_embedded_asset("embedded_pose.png".to_string(), "png".to_string(), png_bytes);

        let jobs = vec![
            ClipboardCopyJob {
                source: MediaSource::DiskFile(disk_file.clone()),
                display_name: "existing_ref.png".to_string(),
                fallback_bmp: None,
                missing_source: false,
                position: Vec2::new(100.0, 200.0),
                size: Vec2::new(200.0, 150.0),
                uncropped_size: Vec2::new(200.0, 150.0),
                rotation_deg: 90.0,
                flip_x: true,
                flip_y: false,
                crop_uv: [0.1, 0.0, 0.9, 1.0],
                group_id: Some(77),
            },
            ClipboardCopyJob {
                source: emb_src,
                display_name: "embedded_pose.png".to_string(),
                fallback_bmp: None,
                missing_source: false,
                position: Vec2::new(350.0, 240.0),
                size: Vec2::new(180.0, 180.0),
                uncropped_size: Vec2::new(180.0, 180.0),
                rotation_deg: 0.0,
                flip_x: false,
                flip_y: false,
                crop_uv: [0.0, 0.0, 1.0, 1.0],
                group_id: Some(77),
            },
            // Одиночный элемент другой группы (55) не должен создавать вырожденную группу из 1 элемента
            ClipboardCopyJob {
                source: MediaSource::Clipboard {
                    id: 9,
                    label: "shot.png".to_string(),
                },
                display_name: "shot.png".to_string(),
                fallback_bmp: Some(bmp),
                missing_source: false,
                position: Vec2::new(100.0, 420.0),
                size: Vec2::new(120.0, 120.0),
                uncropped_size: Vec2::new(120.0, 120.0),
                rotation_deg: 0.0,
                flip_x: false,
                flip_y: false,
                crop_uv: [0.0, 0.0, 1.0, 1.0],
                group_id: Some(55),
            },
        ];

        let batch = materialize_clipboard_copy_jobs(&jobs, &base_dir).unwrap();
        assert_eq!(batch.hdrop_paths.len(), 3);
        assert_eq!(batch.hdrop_paths[0], disk_file);
        assert_eq!(batch.extracted_temp_files, 2);
        assert!(batch.hdrop_paths[1].is_file());
        assert!(batch.hdrop_paths[2].is_file());

        // Проверяем относительные координаты, трансформации и перенумерацию групп
        assert_eq!(batch.payload.items.len(), 3);
        assert_eq!(batch.payload.items[0].rel_pos, [0.0, 0.0]);
        assert_eq!(batch.payload.items[1].rel_pos, [250.0, 40.0]);
        assert_eq!(batch.payload.items[0].local_group, Some(0));
        assert_eq!(batch.payload.items[1].local_group, Some(0));
        assert_eq!(batch.payload.items[2].local_group, None);
        assert_eq!(batch.payload.items[0].rotation_deg, 90.0);
        assert!(batch.payload.items[0].flip_x);

        // JSON-сериализация и обратная десериализация
        let json = serde_json::to_vec(&batch.payload).unwrap();
        let decoded: ClipboardCanvasPayload = serde_json::from_slice(&json).unwrap();
        assert_eq!(decoded, batch.payload);

        let _ = std::fs::remove_dir_all(&base_dir);
    }
}
