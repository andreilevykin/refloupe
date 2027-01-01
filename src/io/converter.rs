#![allow(dead_code)]

use std::collections::HashSet;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use image::codecs::avif::AvifEncoder;
use image::codecs::bmp::BmpEncoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::codecs::tiff::TiffEncoder;
use image::codecs::webp::WebPEncoder;
use image::imageops::FilterType;
use image::{ColorType, ImageEncoder, RgbaImage};
use rayon::prelude::*;

use crate::canvas::importer::ImportProgressTracker;
use crate::canvas::item::CanvasItem;
use crate::canvas::transform::apply_nondestructive_transform;
use crate::io::atomic_write::{
    atomic_write_bytes, ensure_not_same_as_source, paths_refer_to_same_file,
};
use crate::io::formats::{decode_static_image, RgbaBitmap};
use crate::io::metadata::{
    inspect_metadata_bytes, strip_all_metadata_lossless, write_editable_metadata_lossless,
    EditableMetadataFields,
};
use crate::io::source::MediaSource;

/// Целевые форматы одиночного и пакетного конвертера изображений.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConvertTargetFormat {
    #[default]
    WebP,
    Png,
    Jpeg,
    Avif,
    Tiff,
    Bmp,
}

impl ConvertTargetFormat {
    pub const ALL: [ConvertTargetFormat; 6] = [
        ConvertTargetFormat::WebP,
        ConvertTargetFormat::Png,
        ConvertTargetFormat::Jpeg,
        ConvertTargetFormat::Avif,
        ConvertTargetFormat::Tiff,
        ConvertTargetFormat::Bmp,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ConvertTargetFormat::WebP => "WebP",
            ConvertTargetFormat::Png => "PNG",
            ConvertTargetFormat::Jpeg => "JPEG",
            ConvertTargetFormat::Avif => "AVIF",
            ConvertTargetFormat::Tiff => "TIFF",
            ConvertTargetFormat::Bmp => "BMP",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            ConvertTargetFormat::WebP => "webp",
            ConvertTargetFormat::Png => "png",
            ConvertTargetFormat::Jpeg => "jpg",
            ConvertTargetFormat::Avif => "avif",
            ConvertTargetFormat::Tiff => "tiff",
            ConvertTargetFormat::Bmp => "bmp",
        }
    }

    pub fn uses_quality_slider(self) -> bool {
        matches!(self, ConvertTargetFormat::Jpeg | ConvertTargetFormat::Avif)
    }

    pub fn supports_transparency(self) -> bool {
        !matches!(self, ConvertTargetFormat::Jpeg)
    }
}

/// Источник набора фотографий для пакетной обработки и сохранения в папку (Этап 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BatchExportScope {
    #[default]
    EntireCanvas,
    SelectedOnCanvas,
    ActiveViewerList,
}

impl BatchExportScope {
    pub fn label_ru(self) -> &'static str {
        match self {
            BatchExportScope::EntireCanvas => "Весь холст",
            BatchExportScope::SelectedOnCanvas => "Выделенные",
            BatchExportScope::ActiveViewerList => "Список просмотра",
        }
    }
}

/// Режим учёта неразрушающих трансформаций карточек на холсте (`Crop`, `Rotate`, `Flip`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BatchGeometryMode {
    /// Применять обрезку, поворот и отражение, настроенные пользователем на холсте.
    #[default]
    ApplyCanvasTransforms,
    /// Игнорировать обрезку/поворот холста и сохранять полные исходные кадры `1:1`.
    CleanOriginals,
}

impl BatchGeometryMode {
    pub fn toggle(self) -> Self {
        match self {
            BatchGeometryMode::ApplyCanvasTransforms => BatchGeometryMode::CleanOriginals,
            BatchGeometryMode::CleanOriginals => BatchGeometryMode::ApplyCanvasTransforms,
        }
    }
}

/// Опциональное ограничение максимальной стороны выходных файлов (без растягивания маленьких фото).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BatchResizeLimit {
    #[default]
    Original,
    Max4096,
    Max2048,
    Max1080,
    Custom(u32),
}

impl BatchResizeLimit {
    pub const PRESETS: [BatchResizeLimit; 4] = [
        BatchResizeLimit::Original,
        BatchResizeLimit::Max4096,
        BatchResizeLimit::Max2048,
        BatchResizeLimit::Max1080,
    ];

    pub fn preset_label_ru(self) -> &'static str {
        match self {
            BatchResizeLimit::Original => "Оригинал",
            BatchResizeLimit::Max4096 => "До 4096 px",
            BatchResizeLimit::Max2048 => "До 2048 px",
            BatchResizeLimit::Max1080 => "До 1080 px",
            BatchResizeLimit::Custom(_) => "Свой",
        }
    }

    pub fn max_side_px(self) -> Option<u32> {
        match self {
            BatchResizeLimit::Original => None,
            BatchResizeLimit::Max4096 => Some(4096),
            BatchResizeLimit::Max2048 => Some(2048),
            BatchResizeLimit::Max1080 => Some(1080),
            BatchResizeLimit::Custom(px) => Some(px.clamp(32, 20_000)),
        }
    }
}

/// Шаблон именования файлов при пакетном сохранении в папку.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BatchNamingMode {
    /// Сохранять исходные имена файлов (при совпадении автоматически добавляется `_1`, `_2`).
    #[default]
    PreserveOriginalNames,
    /// Переименовывать по шаблону `<префикс>_001.<ext>`, `<префикс>_002.<ext>` в визуальном порядке.
    PrefixNumbered,
}

/// Фон подложки для прозрачных пикселей при сохранении в `JPEG` (не поддерживающий альфа-канал).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BatchMatteBackground {
    #[default]
    PureWhite,
    DarkGraphite,
    NeutralGray,
}

impl BatchMatteBackground {
    pub const ALL: [BatchMatteBackground; 3] = [
        BatchMatteBackground::PureWhite,
        BatchMatteBackground::DarkGraphite,
        BatchMatteBackground::NeutralGray,
    ];

    pub fn label_ru(self) -> &'static str {
        match self {
            BatchMatteBackground::PureWhite => "Белый",
            BatchMatteBackground::DarkGraphite => "Графит",
            BatchMatteBackground::NeutralGray => "Серый",
        }
    }

    pub fn rgb(self) -> [u8; 3] {
        match self {
            BatchMatteBackground::PureWhite => [0xFF, 0xFF, 0xFF],
            BatchMatteBackground::DarkGraphite => [0x16, 0x16, 0x18],
            BatchMatteBackground::NeutralGray => [0x80, 0x80, 0x80],
        }
    }
}

/// Полная конфигурация пакетного приведения фотографий к единому формату с сохранением в папку.
#[derive(Debug, Clone)]
pub struct BatchExportOptions {
    pub scope: BatchExportScope,
    pub format: ConvertTargetFormat,
    pub quality: u8,
    pub geometry_mode: BatchGeometryMode,
    pub resize_limit: BatchResizeLimit,
    /// `true` — удалять все `EXIF / GPS / XMP / IPTC` метаданные (чистые файлы);
    /// `false` — переносить редактируемые поля описания/автора/даты в `JPEG / PNG / WebP`.
    pub strip_metadata: bool,
    pub naming_mode: BatchNamingMode,
    pub filename_prefix: String,
    pub jpeg_matte: BatchMatteBackground,
}

impl Default for BatchExportOptions {
    fn default() -> Self {
        Self {
            scope: BatchExportScope::EntireCanvas,
            format: ConvertTargetFormat::WebP,
            quality: 92,
            geometry_mode: BatchGeometryMode::ApplyCanvasTransforms,
            resize_limit: BatchResizeLimit::Original,
            strip_metadata: true,
            naming_mode: BatchNamingMode::PreserveOriginalNames,
            filename_prefix: "ref".to_string(),
            jpeg_matte: BatchMatteBackground::PureWhite,
        }
    }
}

/// Одна входная задача пакетного конвертера (карточка с холста или файл из списка просмотрщика).
#[derive(Debug, Clone)]
pub struct BatchExportJobItem {
    pub source: MediaSource,
    pub fallback_bmp: Option<RgbaBitmap>,
    pub missing_source: bool,
    pub crop_uv: [f32; 4],
    pub rotation_deg: f32,
    pub flip_x: bool,
    pub flip_y: bool,
}

impl BatchExportJobItem {
    pub fn from_canvas_item(item: &CanvasItem) -> Self {
        Self {
            source: item.source.clone(),
            fallback_bmp: Some(item.best_in_memory_bitmap().clone()),
            missing_source: item.missing_source,
            crop_uv: item.crop_uv,
            rotation_deg: item.rotation_deg,
            flip_x: item.flip_x,
            flip_y: item.flip_y,
        }
    }

    pub fn from_viewer_source(source: MediaSource, fallback_bmp: Option<RgbaBitmap>) -> Self {
        Self {
            source,
            fallback_bmp,
            missing_source: false,
            crop_uv: [0.0, 0.0, 1.0, 1.0],
            rotation_deg: 0.0,
            flip_x: false,
            flip_y: false,
        }
    }

    pub fn has_canvas_transform(&self) -> bool {
        let crop_changed = (self.crop_uv[0] - 0.0).abs() > 1e-4
            || (self.crop_uv[1] - 0.0).abs() > 1e-4
            || (self.crop_uv[2] - 1.0).abs() > 1e-4
            || (self.crop_uv[3] - 1.0).abs() > 1e-4;
        crop_changed || self.flip_x || self.flip_y || (self.rotation_deg % 360.0).abs() > 0.05
    }
}

/// Итоговая сводка пакетной выгрузки фотографий в отдельную папку.
#[derive(Debug, Clone)]
pub struct BatchExportSummary {
    pub saved_count: usize,
    pub failed_count: usize,
    pub cancelled: bool,
    pub total_bytes_written: u64,
    pub output_dir: PathBuf,
}

/// Кодирует буфер `RgbaBitmap` в выбранный формат в оперативной памяти (со стандартным белым фоном для JPEG).
pub fn encode_bitmap_to_format(
    bmp: &RgbaBitmap,
    format: ConvertTargetFormat,
    quality: u8,
) -> anyhow::Result<Vec<u8>> {
    encode_bitmap_to_format_with_matte(bmp, format, quality, [0xFF, 0xFF, 0xFF])
}

/// Кодирует буфер `RgbaBitmap` в выбранный формат с настраиваемой подложкой `jpeg_matte_rgb` для прозрачных краёв в JPEG.
pub fn encode_bitmap_to_format_with_matte(
    bmp: &RgbaBitmap,
    format: ConvertTargetFormat,
    quality: u8,
    jpeg_matte_rgb: [u8; 3],
) -> anyhow::Result<Vec<u8>> {
    let q = quality.clamp(1, 100);
    let mut out = Vec::new();

    match format {
        ConvertTargetFormat::Png => {
            PngEncoder::new(&mut out).write_image(
                &bmp.rgba,
                bmp.width,
                bmp.height,
                ColorType::Rgba8.into(),
            )?;
        }
        ConvertTargetFormat::WebP => {
            WebPEncoder::new_lossless(&mut out).write_image(
                &bmp.rgba,
                bmp.width,
                bmp.height,
                ColorType::Rgba8.into(),
            )?;
        }
        ConvertTargetFormat::Jpeg => {
            let rgb = flatten_rgba_on_matte(&bmp.rgba, jpeg_matte_rgb);
            JpegEncoder::new_with_quality(&mut out, q).write_image(
                &rgb,
                bmp.width,
                bmp.height,
                ColorType::Rgb8.into(),
            )?;
        }
        ConvertTargetFormat::Avif => {
            AvifEncoder::new_with_speed_quality(&mut out, 7, q).write_image(
                &bmp.rgba,
                bmp.width,
                bmp.height,
                ColorType::Rgba8.into(),
            )?;
        }
        ConvertTargetFormat::Tiff => {
            let mut cursor = Cursor::new(Vec::new());
            TiffEncoder::new(&mut cursor).write_image(
                &bmp.rgba,
                bmp.width,
                bmp.height,
                ColorType::Rgba8.into(),
            )?;
            out = cursor.into_inner();
        }
        ConvertTargetFormat::Bmp => {
            let mut cursor = Cursor::new(Vec::new());
            BmpEncoder::new(&mut cursor).write_image(
                &bmp.rgba,
                bmp.width,
                bmp.height,
                ColorType::Rgba8.into(),
            )?;
            out = cursor.into_inner();
        }
    }

    Ok(out)
}

/// Пропорционально уменьшает изображение через `Lanczos3`, если длинная сторона превышает `max_side_opt`.
/// Маленькие изображения никогда не растягиваются.
pub fn downscale_bitmap_if_needed(bmp: RgbaBitmap, max_side_opt: Option<u32>) -> RgbaBitmap {
    let Some(limit) = max_side_opt else {
        return bmp;
    };
    let w = bmp.width.max(1);
    let h = bmp.height.max(1);
    let max_dim = w.max(h);
    if max_dim <= limit {
        return bmp;
    }

    let scale = (limit as f32 / max_dim as f32).min(1.0);
    let nw = ((w as f32 * scale).round() as u32).max(1);
    let nh = ((h as f32 * scale).round() as u32).max(1);

    let Some(src_img) = RgbaImage::from_raw(w, h, bmp.rgba) else {
        return RgbaBitmap {
            width: w,
            height: h,
            rgba: vec![0; (w as usize) * (h as usize) * 4],
        };
    };

    let resized = image::imageops::resize(&src_img, nw, nh, FilterType::Lanczos3);
    RgbaBitmap {
        width: nw,
        height: nh,
        rgba: resized.into_raw(),
    }
}

/// Многопоточный движок пакетного приведения фотографий к единому формату и сохранения в папку `output_dir` (Этап 7):
/// - заранее резервирует уникальные имена файлов без гонок потоков и без риска затереть исходники (`Read-Only`);
/// - параллельно декодирует, применяет неразрушающий `Crop / Rotate / Flip` холста (по выбору), уменьшает до лимита стороны
///   и кодирует на всех ядрах CPU через `rayon` с обновлением `ImportProgressTracker` и поддержкой мгновенной отмены.
pub fn batch_export_to_folder_blocking(
    jobs: Vec<BatchExportJobItem>,
    options: BatchExportOptions,
    output_dir: &Path,
    tracker: Option<&ImportProgressTracker>,
) -> anyhow::Result<BatchExportSummary> {
    if jobs.is_empty() {
        anyhow::bail!("Нет фотографий для пакетного сохранения");
    }

    std::fs::create_dir_all(output_dir)?;

    let total_jobs = jobs.len();
    if let Some(t) = tracker {
        t.set_phase(
            format!(
                "Пакетное сохранение в {} ({} фото)",
                options.format.label(),
                total_jobs
            ),
            total_jobs,
        );
    }

    // Шаг 1: Детерминированное резервирование уникальных выходных путей до старта пула потоков rayon
    let planned_paths = reserve_batch_output_paths(&jobs, &options, output_dir);
    let paired: Vec<(BatchExportJobItem, PathBuf)> =
        jobs.into_iter().zip(planned_paths.into_iter()).collect();

    // Шаг 2: Параллельная обработка всех карточек на всех ядрах процессора
    let outcomes: Vec<Option<Result<u64, ()>>> = paired
        .into_par_iter()
        .map(|(job, dest_path)| {
            if tracker.map_or(false, |t| t.is_cancelled()) {
                return None;
            }
            let res = process_single_batch_job(&job, &options, &dest_path).map_err(|_| ());
            if let Some(t) = tracker {
                t.inc();
            }
            Some(res)
        })
        .collect();

    let cancelled = tracker.map_or(false, |t| t.is_cancelled());
    let mut saved_count = 0usize;
    let mut failed_count = 0usize;
    let mut total_bytes_written = 0u64;

    for item in outcomes.into_iter().flatten() {
        match item {
            Ok(bytes) => {
                saved_count += 1;
                total_bytes_written = total_bytes_written.saturating_add(bytes);
            }
            Err(()) => {
                failed_count += 1;
            }
        }
    }

    Ok(BatchExportSummary {
        saved_count,
        failed_count,
        cancelled,
        total_bytes_written,
        output_dir: output_dir.to_path_buf(),
    })
}

fn process_single_batch_job(
    job: &BatchExportJobItem,
    options: &BatchExportOptions,
    dest_path: &Path,
) -> anyhow::Result<u64> {
    ensure_not_same_as_source(&job.source, dest_path)?;

    let raw_bytes_opt = if !job.missing_source {
        job.source.read_bytes().ok()
    } else {
        None
    };

    let mut bmp = if let Some(ref raw_arc) = raw_bytes_opt {
        let ext = job.source.extension_lower();
        match decode_static_image(&ext, raw_arc) {
            Ok(decoded) => decoded,
            Err(err) => match job.fallback_bmp.clone() {
                Some(fb) => fb,
                None => return Err(err),
            },
        }
    } else {
        job.fallback_bmp
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Источник недоступен и не содержит буфера в памяти"))?
    };

    if options.geometry_mode == BatchGeometryMode::ApplyCanvasTransforms
        && job.has_canvas_transform()
    {
        bmp = apply_nondestructive_transform(
            &bmp,
            job.crop_uv,
            job.flip_x,
            job.flip_y,
            job.rotation_deg,
        );
    }

    bmp = downscale_bitmap_if_needed(bmp, options.resize_limit.max_side_px());

    let mut encoded = encode_bitmap_to_format_with_matte(
        &bmp,
        options.format,
        options.quality,
        options.jpeg_matte.rgb(),
    )?;

    // Если пользователь отключил очистку метаданных — бережно переносим авторские поля EXIF/XMP без пережатия
    if !options.strip_metadata {
        if let Some(ref raw_arc) = raw_bytes_opt {
            let rep = inspect_metadata_bytes(raw_arc);
            let ed = &rep.editable;
            let has_editable = !ed.description.trim().is_empty()
                || !ed.author.trim().is_empty()
                || !ed.date_original.trim().is_empty();
            if has_editable {
                if let Ok(Some(with_meta)) =
                    write_editable_metadata_lossless(options.format.extension(), &encoded, ed)
                {
                    encoded = with_meta;
                }
            }
        }
    }

    atomic_write_bytes(dest_path, &encoded)?;
    Ok(encoded.len() as u64)
}

fn reserve_batch_output_paths(
    jobs: &[BatchExportJobItem],
    options: &BatchExportOptions,
    output_dir: &Path,
) -> Vec<PathBuf> {
    let ext = options.format.extension();
    let pad_width = jobs.len().max(1).to_string().len().max(3);
    let clean_prefix = {
        let s = sanitize_filename_stem(&options.filename_prefix);
        if s.is_empty() {
            "ref".to_string()
        } else {
            s
        }
    };

    // Собираем все защищённые пути исходников на диске, чтобы даже при сохранении в ту же самую папку
    // конвертер никогда не выбрал путь исходного файла, а аккуратно создал рядом `name_1.ext`!
    let protected_paths: Vec<&Path> = jobs
        .iter()
        .filter_map(|j| match &j.source {
            MediaSource::DiskFile(p) => Some(p.as_path()),
            MediaSource::ArchiveEntry { archive, .. } => Some(archive.as_path()),
            _ => None,
        })
        .collect();

    let mut reserved_lower: HashSet<String> = HashSet::with_capacity(jobs.len());
    let mut result = Vec::with_capacity(jobs.len());

    for (idx, job) in jobs.iter().enumerate() {
        let base_stem = match options.naming_mode {
            BatchNamingMode::PreserveOriginalNames => {
                sanitize_filename_stem(&file_stem_from_source(&job.source))
            }
            BatchNamingMode::PrefixNumbered => {
                format!("{}_{:0width$}", clean_prefix, idx + 1, width = pad_width)
            }
        };

        let chosen = pick_safe_unique_dest(
            output_dir,
            &base_stem,
            ext,
            &protected_paths,
            &mut reserved_lower,
        );
        result.push(chosen);
    }

    result
}

fn pick_safe_unique_dest(
    dir: &Path,
    stem: &str,
    ext: &str,
    protected_sources: &[&Path],
    reserved_lower: &mut HashSet<String>,
) -> PathBuf {
    let is_free = |candidate: &Path, reserved: &HashSet<String>| -> bool {
        if candidate.exists() {
            return false;
        }
        let key = candidate.to_string_lossy().to_lowercase();
        if reserved.contains(&key) {
            return false;
        }
        if protected_sources
            .iter()
            .any(|src| paths_refer_to_same_file(src, candidate))
        {
            return false;
        }
        true
    };

    let first = dir.join(format!("{}.{}", stem, ext));
    if is_free(&first, reserved_lower) {
        reserved_lower.insert(first.to_string_lossy().to_lowercase());
        return first;
    }

    for suffix in 1..100_000 {
        let candidate = dir.join(format!("{}_{}.{}", stem, suffix, ext));
        if is_free(&candidate, reserved_lower) {
            reserved_lower.insert(candidate.to_string_lossy().to_lowercase());
            return candidate;
        }
    }

    let fallback = dir.join(format!("{}_copy.{}", stem, ext));
    reserved_lower.insert(fallback.to_string_lossy().to_lowercase());
    fallback
}

/// Конвертирует один источник `MediaSource` (включая файлы внутри архивов и RAW камер) в целевой путь `dest_path`.
pub fn convert_single_source_to_path_blocking(
    source: &MediaSource,
    fallback_bmp: Option<RgbaBitmap>,
    format: ConvertTargetFormat,
    quality: u8,
    dest_path: &Path,
) -> anyhow::Result<u64> {
    ensure_not_same_as_source(source, dest_path)?;
    let bmp = decode_source_or_fallback(source, fallback_bmp)?;
    let encoded = encode_bitmap_to_format(&bmp, format, quality)?;
    atomic_write_bytes(dest_path, &encoded)?;
    Ok(encoded.len() as u64)
}

/// Совместимая обёртка быстрой пакетной конвертации из боковой шторки (теперь работает параллельно через `rayon`).
pub fn batch_convert_sources_to_dir_blocking(
    sources: Vec<(MediaSource, Option<RgbaBitmap>)>,
    format: ConvertTargetFormat,
    quality: u8,
    output_dir: &Path,
) -> (usize, usize) {
    let jobs: Vec<BatchExportJobItem> = sources
        .into_iter()
        .map(|(src, fb)| BatchExportJobItem::from_viewer_source(src, fb))
        .collect();
    let opts = BatchExportOptions {
        format,
        quality,
        geometry_mode: BatchGeometryMode::CleanOriginals,
        ..BatchExportOptions::default()
    };
    match batch_export_to_folder_blocking(jobs, opts, output_dir, None) {
        Ok(sum) => (sum.saved_count, sum.failed_count),
        Err(_) => (0, 1),
    }
}

/// Создаёт очищенную от всех метаданных копию файла по пути `dest_path` (без потери качества для JPEG/PNG/WebP).
pub fn save_stripped_metadata_copy_blocking(
    source: &MediaSource,
    fallback_bmp: Option<RgbaBitmap>,
    dest_path: &Path,
) -> anyhow::Result<u64> {
    ensure_not_same_as_source(source, dest_path)?;
    let ext = source.extension_lower();
    if let Ok(raw_bytes) = source.read_bytes() {
        if let Some(clean_bytes) = strip_all_metadata_lossless(&ext, &raw_bytes)? {
            atomic_write_bytes(dest_path, &clean_bytes)?;
            return Ok(clean_bytes.len() as u64);
        }
    }

    let bmp = decode_source_or_fallback(source, fallback_bmp)?;
    let clean_png = encode_bitmap_to_format(&bmp, ConvertTargetFormat::Png, 95)?;
    atomic_write_bytes(dest_path, &clean_png)?;
    Ok(clean_png.len() as u64)
}

/// Сохраняет копию файла с обновлёнными полями метаданных (`Описание`, `Автор`, `Дата`) по пути `dest_path`.
pub fn save_edited_metadata_copy_blocking(
    source: &MediaSource,
    fallback_bmp: Option<RgbaBitmap>,
    fields: &EditableMetadataFields,
    dest_path: &Path,
) -> anyhow::Result<u64> {
    ensure_not_same_as_source(source, dest_path)?;
    let ext = source.extension_lower();
    if let Ok(raw_bytes) = source.read_bytes() {
        if let Some(updated) = write_editable_metadata_lossless(&ext, &raw_bytes, fields)? {
            atomic_write_bytes(dest_path, &updated)?;
            return Ok(updated.len() as u64);
        }
    }

    let bmp = decode_source_or_fallback(source, fallback_bmp)?;
    let base_png = encode_bitmap_to_format(&bmp, ConvertTargetFormat::Png, 95)?;
    let updated =
        write_editable_metadata_lossless("png", &base_png, fields)?.unwrap_or(base_png);
    atomic_write_bytes(dest_path, &updated)?;
    Ok(updated.len() as u64)
}

/// Предлагает безопасное имя нового файла для диалога сохранения (`photo_copy.webp`, `photo_clean.jpg`).
pub fn suggested_copy_filename(source: &MediaSource, suffix: &str, new_ext: &str) -> String {
    let stem = sanitize_filename_stem(&file_stem_from_source(source));
    let safe_ext = if new_ext.is_empty() { "png" } else { new_ext };
    format!("{}{}.{}", stem, suffix, safe_ext)
}

pub fn unique_non_overwriting_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let clean = sanitize_filename_stem(stem);
    let mut dummy = HashSet::new();
    pick_safe_unique_dest(dir, &clean, ext, &[], &mut dummy)
}

/// Очищает базовое имя файла от запрещённых в Windows символов (`<>:"/\|?*`, управляющих кодов, точек на конце)
/// и зарезервированных системных имён устройств (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`).
pub fn sanitize_filename_stem(raw: &str) -> String {
    let mut cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '_'
            } else {
                ch
            }
        })
        .collect();

    cleaned = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    if cleaned.is_empty() {
        return "image".to_string();
    }

    let upper = cleaned.to_ascii_uppercase();
    let is_win_device = matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_win_device {
        format!("_{}", cleaned)
    } else {
        cleaned
    }
}

fn file_stem_from_source(source: &MediaSource) -> String {
    let disp = source.display_name();
    let stem = disp
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(disp.as_str())
        .trim();
    if stem.is_empty() {
        "image".to_string()
    } else {
        stem.to_string()
    }
}

fn decode_source_or_fallback(
    source: &MediaSource,
    fallback_bmp: Option<RgbaBitmap>,
) -> anyhow::Result<RgbaBitmap> {
    if let Ok(bytes) = source.read_bytes() {
        let ext = source.extension_lower();
        if let Ok(bmp) = decode_static_image(&ext, &bytes) {
            return Ok(bmp);
        }
    }
    fallback_bmp
        .ok_or_else(|| anyhow::anyhow!("Не удалось получить пиксели источника для конвертации"))
}

fn flatten_rgba_on_matte(rgba: &[u8], bg: [u8; 3]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((rgba.len() / 4) * 3);
    for px in rgba.chunks_exact(4) {
        let a = px[3] as u16;
        if a == 255 {
            rgb.extend_from_slice(&px[..3]);
        } else if a == 0 {
            rgb.extend_from_slice(&bg);
        } else {
            let inv = 255 - a;
            rgb.push(((px[0] as u16 * a + bg[0] as u16 * inv + 127) / 255) as u8);
            rgb.push(((px[1] as u16 * a + bg[1] as u16 * inv + 127) / 255) as u8);
            rgb.push(((px[2] as u16 * a + bg[2] as u16 * inv + 127) / 255) as u8);
        }
    }
    rgb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_all_target_formats() {
        let bmp = RgbaBitmap {
            width: 16,
            height: 16,
            rgba: vec![160u8; 16 * 16 * 4],
        };
        for fmt in ConvertTargetFormat::ALL {
            let bytes = encode_bitmap_to_format(&bmp, fmt, 85).unwrap();
            assert!(!bytes.is_empty(), "Encoded {:?} was empty", fmt);
        }
    }

    #[test]
    fn test_windows_filename_sanitization() {
        assert_eq!(sanitize_filename_stem("hero:pose*01?.png"), "hero_pose_01_.png");
        assert_eq!(sanitize_filename_stem("CON"), "_CON");
        assert_eq!(sanitize_filename_stem("  ...  "), "image");
    }

    #[test]
    fn test_parallel_batch_export_transforms_resize_naming_and_readonly_protection() {
        let base_dir = std::env::temp_dir().join("refloupe_stage7_batch_engine_test");
        let _ = std::fs::remove_dir_all(&base_dir);
        std::fs::create_dir_all(&base_dir).unwrap();

        // Создаём реальный исходный файл `warrior.png` прямо в целевой папке,
        // чтобы проверить, что при экспорте в PNG исходник НЕ перезаписывается, а создаётся `warrior_1.png`!
        let orig_bmp = RgbaBitmap {
            width: 200,
            height: 100,
            rgba: vec![210u8; 200 * 100 * 4],
        };
        let orig_png = encode_bitmap_to_format(&orig_bmp, ConvertTargetFormat::Png, 95).unwrap();
        let orig_disk_path = base_dir.join("warrior.png");
        std::fs::write(&orig_disk_path, &orig_png).unwrap();

        // Карточка №1: тот самый `warrior.png` с неразрушающей обрезкой пополам (100x100) и поворотом на 90°
        let job1 = BatchExportJobItem {
            source: MediaSource::DiskFile(orig_disk_path.clone()),
            fallback_bmp: Some(orig_bmp.clone()),
            missing_source: false,
            crop_uv: [0.0, 0.0, 0.5, 1.0],
            rotation_deg: 90.0,
            flip_x: false,
            flip_y: false,
        };

        // Карточка №2: крупный кадр из буфера обмена 400x200 с тем же именем `warrior.png` (проверка коллизии имён + ресайза ≤ 120 px)
        let big_bmp = RgbaBitmap {
            width: 400,
            height: 200,
            rgba: vec![120u8; 400 * 200 * 4],
        };
        let job2 = BatchExportJobItem {
            source: MediaSource::Clipboard {
                id: 2,
                label: "warrior.png".to_string(),
            },
            fallback_bmp: Some(big_bmp),
            missing_source: false,
            crop_uv: [0.0, 0.0, 1.0, 1.0],
            rotation_deg: 0.0,
            flip_x: true,
            flip_y: false,
        };

        let opts = BatchExportOptions {
            scope: BatchExportScope::EntireCanvas,
            format: ConvertTargetFormat::Png,
            quality: 92,
            geometry_mode: BatchGeometryMode::ApplyCanvasTransforms,
            resize_limit: BatchResizeLimit::Custom(120),
            strip_metadata: true,
            naming_mode: BatchNamingMode::PreserveOriginalNames,
            filename_prefix: "ref".to_string(),
            jpeg_matte: BatchMatteBackground::PureWhite,
        };

        let tracker = ImportProgressTracker::new("Тест пакета");
        let summary =
            batch_export_to_folder_blocking(vec![job1, job2], opts, &base_dir, Some(&tracker))
                .unwrap();

        assert_eq!(summary.saved_count, 2);
        assert_eq!(summary.failed_count, 0);
        assert!(!summary.cancelled);
        assert!(summary.total_bytes_written > 100);

        // Оригинал `warrior.png` остался нетронутым байт-в-байт!
        assert_eq!(std::fs::read(&orig_disk_path).unwrap(), orig_png);

        // Выгруженные копии получили имена `warrior_1.png` (100x100 после кропа) и `warrior_2.png` (120x60 после лимита 120 px)
        let out1 = image::open(base_dir.join("warrior_1.png")).unwrap();
        assert_eq!((out1.width(), out1.height()), (100, 100));

        let out2 = image::open(base_dir.join("warrior_2.png")).unwrap();
        assert_eq!((out2.width(), out2.height()), (120, 60));

        // Проверяем режим сквозной нумерации `PrefixNumbered` в WebP
        let numbered_dir = base_dir.join("numbered_webp");
        let opts_num = BatchExportOptions {
            format: ConvertTargetFormat::WebP,
            naming_mode: BatchNamingMode::PrefixNumbered,
            filename_prefix: "char_sheet".to_string(),
            ..BatchExportOptions::default()
        };
        let job_num = BatchExportJobItem::from_viewer_source(
            MediaSource::DiskFile(orig_disk_path.clone()),
            None,
        );
        let sum2 =
            batch_export_to_folder_blocking(vec![job_num], opts_num, &numbered_dir, None).unwrap();
        assert_eq!(sum2.saved_count, 1);
        assert!(numbered_dir.join("char_sheet_001.webp").is_file());

        let _ = std::fs::remove_dir_all(&base_dir);
    }
}
