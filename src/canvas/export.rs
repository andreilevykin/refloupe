use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as FmtWrite;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use glam::Vec2;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::codecs::webp::WebPEncoder;
use image::imageops::FilterType;
use image::{ColorType, ImageEncoder, RgbaImage};

use crate::canvas::annotations::{
    resolve_arrow_segment, wrap_sticky_text, AnnotationId, AnnotationItem, AnnotationKind,
    ShapeKind,
};
use crate::canvas::importer::ImportProgressTracker;
use crate::canvas::item::{CanvasItem, CanvasItemId};
use crate::canvas::transform::apply_nondestructive_transform;
use crate::io::converter::{BatchExportJobItem, BatchExportScope};
use crate::io::formats::{decode_static_image, RgbaBitmap};
use crate::io::source::MediaSource;

/// Безопасный потолок стороны растрового экспорта (20 000 px по длинной стороне, как в PureRef CLI),
/// защищающий от нехватки RAM при случайно разнесённых далеко друг от друга объектах.
pub const MAX_EXPORT_DIMENSION: u32 = 20_000;

/// Область сцены для склейки и экспорта.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportScope {
    #[default]
    EntireCanvas,
    SelectedOnly,
}

/// Целевой формат экспорта склеенной панели.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportFormat {
    #[default]
    Png,
    WebP,
    Jpeg,
    Svg,
}

impl ExportFormat {
    pub const ALL: [ExportFormat; 4] = [
        ExportFormat::Png,
        ExportFormat::WebP,
        ExportFormat::Jpeg,
        ExportFormat::Svg,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ExportFormat::Png => "PNG",
            ExportFormat::WebP => "WebP",
            ExportFormat::Jpeg => "JPEG",
            ExportFormat::Svg => "SVG",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Png => "png",
            ExportFormat::WebP => "webp",
            ExportFormat::Jpeg => "jpg",
            ExportFormat::Svg => "svg",
        }
    }

    pub fn supports_transparency(self) -> bool {
        !matches!(self, ExportFormat::Jpeg)
    }
}

/// Фон склеенного изображения.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportBackground {
    #[default]
    Transparent,
    DarkWorkspace,
    PureWhite,
    NeutralGray,
}

impl ExportBackground {
    pub const ALL: [ExportBackground; 4] = [
        ExportBackground::Transparent,
        ExportBackground::DarkWorkspace,
        ExportBackground::PureWhite,
        ExportBackground::NeutralGray,
    ];

    pub fn label_ru(self) -> &'static str {
        match self {
            ExportBackground::Transparent => "Прозрачный",
            ExportBackground::DarkWorkspace => "Графит",
            ExportBackground::PureWhite => "Белый",
            ExportBackground::NeutralGray => "Серый",
        }
    }

    /// Возвращает `[R, G, B, A]` с учётом поддержки прозрачности выбранным форматом.
    pub fn effective_rgba(self, format: ExportFormat) -> [u8; 4] {
        match self {
            ExportBackground::Transparent if format.supports_transparency() => [0, 0, 0, 0],
            ExportBackground::Transparent | ExportBackground::DarkWorkspace => {
                [0x16, 0x16, 0x18, 0xFF]
            }
            ExportBackground::PureWhite => [0xFF, 0xFF, 0xFF, 0xFF],
            ExportBackground::NeutralGray => [0x80, 0x80, 0x80, 0xFF],
        }
    }
}

/// Настройки экспорта и склейки сцены.
#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub scope: ExportScope,
    pub format: ExportFormat,
    pub background: ExportBackground,
    pub include_annotations: bool,
    pub jpeg_quality: u8,
    /// `None` — точный расчёт `1:1` по оригинальным пикселям без потерь;
    /// `Some(width)` — пользовательская ширина с сохранением пропорций.
    pub custom_width_px: Option<u32>,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            scope: ExportScope::EntireCanvas,
            format: ExportFormat::Png,
            background: ExportBackground::Transparent,
            include_annotations: true,
            jpeg_quality: 92,
            custom_width_px: None,
        }
    }
}

/// Предварительный математический расчёт склейки (показывается в окне экспорта в реальном времени).
#[derive(Debug, Clone, Copy)]
pub struct ExportPlan {
    pub world_min: Vec2,
    pub world_max: Vec2,
    /// Честное разрешение `1:1` без ресайза оригиналов.
    pub native_dims: (u32, u32),
    /// Итоговое выходное разрешение (с учётом ручного `custom_width_px` или потолка безопасности `20 000 px`).
    pub output_dims: (u32, u32),
    pub effective_scale: f32,
    pub image_count: usize,
    pub annotation_count: usize,
    pub clamped_by_safety_cap: bool,
}

/// Отбирает экспортируемые карточки и пометки и вычисляет точный план склейки `1:1`.
pub fn compute_export_plan(
    items: &[CanvasItem],
    selected: &HashSet<CanvasItemId>,
    annotations: &[AnnotationItem],
    selected_annotations: &HashSet<AnnotationId>,
    options: &ExportOptions,
) -> Option<ExportPlan> {
    let use_selection = options.scope == ExportScope::SelectedOnly
        && (!selected.is_empty() || !selected_annotations.is_empty());

    let target_items: Vec<&CanvasItem> = items
        .iter()
        .filter(|it| !use_selection || selected.contains(&it.id))
        .collect();

    // Определяем мировые границы экспорта:
    // В режиме `SelectedOnly` рамку определяют строго выделенные объекты (так 4 фото 1000×1000 стык в стык дают ровно 2000×2000 px!),
    // а пометки внутри этой рамки аккуратно включаются поверх при `include_annotations == true`.
    let mut world_min = Vec2::splat(f32::INFINITY);
    let mut world_max = Vec2::splat(f32::NEG_INFINITY);
    let mut has_bounds = false;

    for it in &target_items {
        let (imin, imax) = it.aabb();
        world_min = world_min.min(imin);
        world_max = world_max.max(imax);
        has_bounds = true;
    }

    if options.include_annotations {
        for ann in annotations {
            let include_in_bounds = if use_selection {
                selected_annotations.contains(&ann.id)
            } else {
                true
            };
            if include_in_bounds {
                let (amin, amax) = ann.resolved_aabb(items, annotations);
                world_min = world_min.min(amin);
                world_max = world_max.max(amax);
                has_bounds = true;
            }
        }
    }

    if !has_bounds {
        return None;
    }

    let world_span = (world_max - world_min).max(Vec2::ONE);

    // Коэффициент исходной плотности пикселей:
    // K = max_i ( original_dims / uncropped_size )
    // Для 4 фото 1000×1000, отображаемых на холсте как 560×560 (2×2 = 1120×1120),
    // K = 1000 / 560 => 1120 * (1000 / 560) = ровно 2000 × 2000 px!
    let mut k_density = 0.0f32;
    for it in &target_items {
        let kx = it.original_dims.0.max(1) as f32 / it.uncropped_size.x.max(1.0);
        let ky = it.original_dims.1.max(1) as f32 / it.uncropped_size.y.max(1.0);
        k_density = k_density.max(kx).max(ky);
    }
    if k_density <= 1e-4 {
        k_density = 1.0;
    }

    let raw_native_w = (world_span.x * k_density).round().max(1.0);
    let raw_native_h = (world_span.y * k_density).round().max(1.0);
    let native_w = raw_native_w.min(u32::MAX as f32) as u32;
    let native_h = raw_native_h.min(u32::MAX as f32) as u32;

    let mut desired_scale = if let Some(custom_w) = options.custom_width_px {
        let clamped_w = custom_w.clamp(16, MAX_EXPORT_DIMENSION) as f32;
        clamped_w / world_span.x
    } else {
        k_density
    };

    let mut clamped_by_safety_cap = false;
    let projected_max_side = (world_span.x * desired_scale).max(world_span.y * desired_scale);
    if projected_max_side > MAX_EXPORT_DIMENSION as f32 {
        desired_scale = MAX_EXPORT_DIMENSION as f32 / world_span.x.max(world_span.y);
        clamped_by_safety_cap = true;
    }

    let out_w = (world_span.x * desired_scale)
        .round()
        .clamp(1.0, MAX_EXPORT_DIMENSION as f32) as u32;
    let out_h = (world_span.y * desired_scale)
        .round()
        .clamp(1.0, MAX_EXPORT_DIMENSION as f32) as u32;

    let annotation_count = if options.include_annotations {
        annotations
            .iter()
            .filter(|ann| {
                !use_selection
                    || selected_annotations.contains(&ann.id)
                    || ann.intersects_rect(world_min, world_max, items, annotations)
            })
            .count()
    } else {
        0
    };

    Some(ExportPlan {
        world_min,
        world_max,
        native_dims: (native_w, native_h),
        output_dims: (out_w, out_h),
        effective_scale: desired_scale,
        image_count: target_items.len(),
        annotation_count,
        clamped_by_safety_cap,
    })
}

/// Выполняет экспорт сцены в выбранный файл (`PNG`, `WebP`, `JPEG` или `SVG`) без трекера прогресса.
#[allow(dead_code)]
pub fn export_scene_to_file_blocking(
    path: &Path,
    items: Vec<CanvasItem>,
    selected: HashSet<CanvasItemId>,
    annotations: Vec<AnnotationItem>,
    selected_annotations: HashSet<AnnotationId>,
    options: ExportOptions,
) -> anyhow::Result<(u32, u32)> {
    export_scene_to_file_with_progress_blocking(
        path,
        items,
        selected,
        annotations,
        selected_annotations,
        options,
        None,
    )
}

/// Выполняет экспорт сцены в выбранный файл (`PNG`, `WebP`, `JPEG` или `SVG`) с живым прогресс-баром и безопасной отменой.
#[allow(clippy::too_many_arguments)]
pub fn export_scene_to_file_with_progress_blocking(
    path: &Path,
    items: Vec<CanvasItem>,
    selected: HashSet<CanvasItemId>,
    annotations: Vec<AnnotationItem>,
    selected_annotations: HashSet<AnnotationId>,
    options: ExportOptions,
    tracker: Option<&ImportProgressTracker>,
) -> anyhow::Result<(u32, u32)> {
    if tracker.map_or(false, |t| t.is_cancelled()) {
        anyhow::bail!("Экспорт склейки отменён пользователем");
    }

    let plan = compute_export_plan(
        &items,
        &selected,
        &annotations,
        &selected_annotations,
        &options,
    )
    .ok_or_else(|| anyhow::anyhow!("На холсте нет объектов для экспорта"))?;

    crate::io::atomic_write::ensure_not_in_sources(items.iter().map(|i| &i.source), path)?;

    if options.format == ExportFormat::Svg {
        let svg_doc = build_hybrid_svg_document_with_progress(
            &plan,
            &items,
            &selected,
            &annotations,
            &selected_annotations,
            &options,
            tracker,
        )?;
        if tracker.map_or(false, |t| t.is_cancelled()) {
            anyhow::bail!("Экспорт склейки отменён пользователем");
        }
        if let Some(t) = tracker {
            t.set_phase_title_only("Запись SVG на диск...");
        }
        crate::io::atomic_write::atomic_write_bytes(path, svg_doc.as_bytes())?;
        return Ok(plan.output_dims);
    }

    let stitched = render_stitched_rgba_with_progress_blocking(
        &plan,
        &items,
        &selected,
        &annotations,
        &selected_annotations,
        &options,
        tracker,
    )?;

    if tracker.map_or(false, |t| t.is_cancelled()) {
        anyhow::bail!("Экспорт склейки отменён пользователем");
    }

    if let Some(t) = tracker {
        t.set_phase_title_only(format!("Кодирование {}...", options.format.label()));
    }

    let mut encoded = Vec::new();
    match options.format {
        ExportFormat::Png => {
            let encoder = PngEncoder::new(&mut encoded);
            encoder.write_image(
                &stitched.rgba,
                stitched.width,
                stitched.height,
                ColorType::Rgba8.into(),
            )?;
        }
        ExportFormat::WebP => {
            let encoder = WebPEncoder::new_lossless(&mut encoded);
            encoder.write_image(
                &stitched.rgba,
                stitched.width,
                stitched.height,
                ColorType::Rgba8.into(),
            )?;
        }
        ExportFormat::Jpeg => {
            let mut rgb =
                Vec::with_capacity((stitched.width as usize) * (stitched.height as usize) * 3);
            for px in stitched.rgba.chunks_exact(4) {
                rgb.push(px[0]);
                rgb.push(px[1]);
                rgb.push(px[2]);
            }
            let encoder =
                JpegEncoder::new_with_quality(&mut encoded, options.jpeg_quality.clamp(1, 100));
            encoder.write_image(
                &rgb,
                stitched.width,
                stitched.height,
                ColorType::Rgb8.into(),
            )?;
        }
        ExportFormat::Svg => unreachable!(),
    }

    if tracker.map_or(false, |t| t.is_cancelled()) {
        anyhow::bail!("Экспорт склейки отменён пользователем");
    }

    crate::io::atomic_write::atomic_write_bytes(path, &encoded)?;
    Ok((stitched.width, stitched.height))
}

/// Мгновенно склеивает холст (или текущее выделение) в оригинальных пикселях `1:1`
/// и копирует результат напрямую в системный буфер обмена Windows (`Ctrl+Shift+C`).
#[allow(dead_code)]
pub fn copy_stitched_to_clipboard_blocking(
    items: Vec<CanvasItem>,
    selected: HashSet<CanvasItemId>,
    annotations: Vec<AnnotationItem>,
    selected_annotations: HashSet<AnnotationId>,
    options: ExportOptions,
) -> anyhow::Result<(u32, u32)> {
    copy_stitched_to_clipboard_with_progress_blocking(
        items,
        selected,
        annotations,
        selected_annotations,
        options,
        None,
    )
}

/// Склеивает холст в оригинальных пикселях `1:1` с живым прогресс-баром и копирует в буфер обмена Windows.
pub fn copy_stitched_to_clipboard_with_progress_blocking(
    items: Vec<CanvasItem>,
    selected: HashSet<CanvasItemId>,
    annotations: Vec<AnnotationItem>,
    selected_annotations: HashSet<AnnotationId>,
    options: ExportOptions,
    tracker: Option<&ImportProgressTracker>,
) -> anyhow::Result<(u32, u32)> {
    if tracker.map_or(false, |t| t.is_cancelled()) {
        anyhow::bail!("Копирование склейки отменено пользователем");
    }

    let mut clip_opts = options;
    clip_opts.format = ExportFormat::Png;

    let plan = compute_export_plan(
        &items,
        &selected,
        &annotations,
        &selected_annotations,
        &clip_opts,
    )
    .ok_or_else(|| anyhow::anyhow!("На холсте нет объектов для копирования"))?;

    let stitched = render_stitched_rgba_with_progress_blocking(
        &plan,
        &items,
        &selected,
        &annotations,
        &selected_annotations,
        &clip_opts,
        tracker,
    )?;

    if tracker.map_or(false, |t| t.is_cancelled()) {
        anyhow::bail!("Копирование склейки отменено пользователем");
    }

    if let Some(t) = tracker {
        t.set_phase_title_only("Копирование в буфер обмена...");
    }

    let mut clipboard = arboard::Clipboard::new()?;
    clipboard.set_image(arboard::ImageData {
        width: stitched.width as usize,
        height: stitched.height as usize,
        bytes: Cow::Borrowed(&stitched.rgba),
    })?;

    Ok((stitched.width, stitched.height))
}

/// Главный растровый движок математически точной склейки `1:1` (обёртка без трекера прогресса).
#[allow(dead_code)]
pub fn render_stitched_rgba_blocking(
    plan: &ExportPlan,
    items: &[CanvasItem],
    selected: &HashSet<CanvasItemId>,
    annotations: &[AnnotationItem],
    selected_annotations: &HashSet<AnnotationId>,
    options: &ExportOptions,
) -> anyhow::Result<RgbaBitmap> {
    render_stitched_rgba_with_progress_blocking(
        plan,
        items,
        selected,
        annotations,
        selected_annotations,
        options,
        None,
    )
}

/// Главный растровый движок математически точной склейки `1:1` с прогрессом по каждой карточке и отменой.
#[allow(clippy::too_many_arguments)]
pub fn render_stitched_rgba_with_progress_blocking(
    plan: &ExportPlan,
    items: &[CanvasItem],
    selected: &HashSet<CanvasItemId>,
    annotations: &[AnnotationItem],
    selected_annotations: &HashSet<AnnotationId>,
    options: &ExportOptions,
    tracker: Option<&ImportProgressTracker>,
) -> anyhow::Result<RgbaBitmap> {
    let (out_w, out_h) = plan.output_dims;
    let total_bytes = (out_w as usize)
        .checked_mul(out_h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow::anyhow!("Слишком большой размер выходного холста"))?;

    let bg = options.background.effective_rgba(options.format);
    let mut canvas_rgba = vec![0u8; total_bytes];
    if bg != [0, 0, 0, 0] {
        for px in canvas_rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&bg);
        }
    }

    let use_selection = options.scope == ExportScope::SelectedOnly
        && (!selected.is_empty() || !selected_annotations.is_empty());

    let mut ordered_items: Vec<&CanvasItem> = items
        .iter()
        .filter(|it| !use_selection || selected.contains(&it.id))
        .collect();
    ordered_items.sort_by_key(|it| it.z_index);

    if let Some(t) = tracker {
        t.set_phase("Склейка фото (1:1)", ordered_items.len());
    }

    for item in ordered_items {
        if tracker.map_or(false, |t| t.is_cancelled()) {
            anyhow::bail!("Экспорт склейки отменён пользователем");
        }

        // Вычисляем пиксельные края через единую сетку округления от `plan.world_min`,
        // чтобы две примагниченные грани (`pos1.x + size1.x == pos2.x`) давали строго `x1 == x0` без щели в 1 px!
        let x0 = ((item.position.x - plan.world_min.x) * plan.effective_scale).round() as i64;
        let y0 = ((item.position.y - plan.world_min.y) * plan.effective_scale).round() as i64;
        let x1 = ((item.position.x + item.size.x - plan.world_min.x) * plan.effective_scale)
            .round() as i64;
        let y1 = ((item.position.y + item.size.y - plan.world_min.y) * plan.effective_scale)
            .round() as i64;

        let target_w = (x1 - x0).max(1) as u32;
        let target_h = (y1 - y0).max(1) as u32;

        let orig_bmp = load_full_resolution_source(item)?;
        let transformed = apply_nondestructive_transform(
            &orig_bmp,
            item.crop_uv,
            item.flip_x,
            item.flip_y,
            item.rotation_deg,
        );

        let ready_patch = if transformed.width == target_w && transformed.height == target_h {
            // Идеальное совпадение 1:1 — ни единого ресемплинга, 100% исходные пиксели оригинала!
            transformed
        } else {
            let src_img =
                RgbaImage::from_raw(transformed.width, transformed.height, transformed.rgba)
                    .ok_or_else(|| anyhow::anyhow!("Некорректный буфер трансформированного кадра"))?;
            let resized =
                image::imageops::resize(&src_img, target_w, target_h, FilterType::Lanczos3);
            RgbaBitmap {
                width: target_w,
                height: target_h,
                rgba: resized.into_raw(),
            }
        };

        composite_patch_over(
            &mut canvas_rgba,
            out_w,
            out_h,
            &ready_patch,
            x0 as i32,
            y0 as i32,
        );

        if let Some(t) = tracker {
            t.inc();
        }
    }

    if tracker.map_or(false, |t| t.is_cancelled()) {
        anyhow::bail!("Экспорт склейки отменён пользователем");
    }

    // Отрисовка векторного слоя пометок Miro поверх склейки через `resvg` (с системными шрифтами Windows)
    if options.include_annotations && plan.annotation_count > 0 {
        let mut exported_anns: Vec<&AnnotationItem> = annotations
            .iter()
            .filter(|ann| {
                !use_selection
                    || selected_annotations.contains(&ann.id)
                    || ann.intersects_rect(plan.world_min, plan.world_max, items, annotations)
            })
            .collect();
        exported_anns.sort_by_key(|a| a.z_index);

        if let Ok(overlay_bmp) =
            rasterize_annotations_via_resvg(plan, &exported_anns, items, annotations)
        {
            composite_patch_over(&mut canvas_rgba, out_w, out_h, &overlay_bmp, 0, 0);
        }
    }

    Ok(RgbaBitmap {
        width: out_w,
        height: out_h,
        rgba: canvas_rgba,
    })
}

/// Загружает полный оригинал изображения для склейки `1:1` (с диска, из архива или из памяти буфера обмена).
fn load_full_resolution_source(item: &CanvasItem) -> anyhow::Result<RgbaBitmap> {
    match &item.source {
        MediaSource::Clipboard { .. } => {
            if let Some(ref orig_arc) = item.lod.in_memory_original {
                Ok((**orig_arc).clone())
            } else {
                Ok(item.lod.thumb_bmp.clone())
            }
        }
        _ => {
            if !item.missing_source {
                if let Ok(bytes) = item.source.read_bytes() {
                    let ext = item.source.extension_lower();
                    if let Ok(bmp) = decode_static_image(&ext, &bytes) {
                        return Ok(bmp);
                    }
                }
            }
            Ok(item.best_in_memory_bitmap().clone())
        }
    }
}

/// Прямое Porter-Duff `Source Over` наложение патча `patch` на холст `dst_rgba` с клиппингом по краям.
fn composite_patch_over(
    dst_rgba: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    patch: &RgbaBitmap,
    offset_x: i32,
    offset_y: i32,
) {
    let dw = dst_w as i32;
    let dh = dst_h as i32;
    let pw = patch.width as i32;
    let ph = patch.height as i32;

    let start_x = offset_x.max(0);
    let start_y = offset_y.max(0);
    let end_x = (offset_x + pw).min(dw);
    let end_y = (offset_y + ph).min(dh);

    if start_x >= end_x || start_y >= end_y {
        return;
    }

    for dy in start_y..end_y {
        let sy = (dy - offset_y) as usize;
        let dst_row = (dy as usize) * (dst_w as usize) * 4;
        let src_row = sy * (patch.width as usize) * 4;

        for dx in start_x..end_x {
            let sx = (dx - offset_x) as usize;
            let s_idx = src_row + sx * 4;
            let sa = patch.rgba[s_idx + 3];
            if sa == 0 {
                continue;
            }

            let d_idx = dst_row + (dx as usize) * 4;
            if sa == 255 {
                dst_rgba[d_idx..d_idx + 4].copy_from_slice(&patch.rgba[s_idx..s_idx + 4]);
                continue;
            }

            let da = dst_rgba[d_idx + 3];
            if da == 0 {
                dst_rgba[d_idx..d_idx + 4].copy_from_slice(&patch.rgba[s_idx..s_idx + 4]);
                continue;
            }

            let sa_f = sa as f32 / 255.0;
            let da_f = da as f32 / 255.0;
            let inv_sa = 1.0 - sa_f;
            let out_a = sa_f + da_f * inv_sa;

            if out_a > 1e-5 {
                for c in 0..3 {
                    let sr = patch.rgba[s_idx + c] as f32;
                    let dr = dst_rgba[d_idx + c] as f32;
                    let blended = (sr * sa_f + dr * da_f * inv_sa) / out_a;
                    dst_rgba[d_idx + c] = blended.round().clamp(0.0, 255.0) as u8;
                }
                dst_rgba[d_idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Строит гибридный `SVG`-документ:
/// фотографии встраиваются в полном разрешении `1:1` как lossless PNG (`data:image/png;base64,...`),
/// а все стикеры, стрелки, подписи, фигуры и штрихи маркера сохраняются чистыми векторными тегами SVG!
#[allow(dead_code)]
fn build_hybrid_svg_document(
    plan: &ExportPlan,
    items: &[CanvasItem],
    selected: &HashSet<CanvasItemId>,
    annotations: &[AnnotationItem],
    selected_annotations: &HashSet<AnnotationId>,
    options: &ExportOptions,
) -> anyhow::Result<String> {
    build_hybrid_svg_document_with_progress(
        plan,
        items,
        selected,
        annotations,
        selected_annotations,
        options,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_hybrid_svg_document_with_progress(
    plan: &ExportPlan,
    items: &[CanvasItem],
    selected: &HashSet<CanvasItemId>,
    annotations: &[AnnotationItem],
    selected_annotations: &HashSet<AnnotationId>,
    options: &ExportOptions,
    tracker: Option<&ImportProgressTracker>,
) -> anyhow::Result<String> {
    let (out_w, out_h) = plan.output_dims;
    let use_selection = options.scope == ExportScope::SelectedOnly
        && (!selected.is_empty() || !selected_annotations.is_empty());

    let mut svg = String::with_capacity(64 * 1024);
    let _ = writeln!(
        svg,
        r#"<?xml version="1.0" encoding="UTF-8"?>"#
    );
    let _ = writeln!(
        svg,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}">"#,
        w = out_w,
        h = out_h
    );

    let bg = options.background.effective_rgba(ExportFormat::Svg);
    if bg[3] > 0 {
        let _ = writeln!(
            svg,
            r#"  <rect x="0" y="0" width="{w}" height="{h}" fill="rgb({r},{g},{b})"/>"#,
            w = out_w,
            h = out_h,
            r = bg[0],
            g = bg[1],
            b = bg[2]
        );
    }

    let mut ordered_items: Vec<&CanvasItem> = items
        .iter()
        .filter(|it| !use_selection || selected.contains(&it.id))
        .collect();
    ordered_items.sort_by_key(|it| it.z_index);

    if let Some(t) = tracker {
        t.set_phase("Экспорт SVG (1:1)", ordered_items.len());
    }

    for item in ordered_items {
        if tracker.map_or(false, |t| t.is_cancelled()) {
            anyhow::bail!("Экспорт склейки отменён пользователем");
        }
        let x0 = ((item.position.x - plan.world_min.x) * plan.effective_scale).round();
        let y0 = ((item.position.y - plan.world_min.y) * plan.effective_scale).round();
        let x1 = ((item.position.x + item.size.x - plan.world_min.x) * plan.effective_scale).round();
        let y1 = ((item.position.y + item.size.y - plan.world_min.y) * plan.effective_scale).round();
        let w = (x1 - x0).max(1.0);
        let h = (y1 - y0).max(1.0);

        let orig_bmp = load_full_resolution_source(item)?;
        let transformed = apply_nondestructive_transform(
            &orig_bmp,
            item.crop_uv,
            item.flip_x,
            item.flip_y,
            item.rotation_deg,
        );

        let mut png_bytes = Vec::new();
        PngEncoder::new(&mut png_bytes).write_image(
            &transformed.rgba,
            transformed.width,
            transformed.height,
            ColorType::Rgba8.into(),
        )?;
        let b64 = encode_base64(&png_bytes);

        let _ = writeln!(
            svg,
            r#"  <image x="{x}" y="{y}" width="{w}" height="{h}" preserveAspectRatio="none" href="data:image/png;base64,{b64}"/>"#,
            x = x0,
            y = y0,
            w = w,
            h = h,
            b64 = b64
        );
        if let Some(t) = tracker {
            t.inc();
        }
    }

    if options.include_annotations {
        let mut exported_anns: Vec<&AnnotationItem> = annotations
            .iter()
            .filter(|ann| {
                !use_selection
                    || selected_annotations.contains(&ann.id)
                    || ann.intersects_rect(plan.world_min, plan.world_max, items, annotations)
            })
            .collect();
        exported_anns.sort_by_key(|a| a.z_index);

        append_annotations_svg_elements(&mut svg, plan, &exported_anns, items, annotations);
    }

    svg.push_str("</svg>\n");
    Ok(svg)
}

/// Рендерит векторный SVG-оверлей пометок Miro через `resvg` с системными шрифтами Windows в буфер прямого RGBA8.
fn rasterize_annotations_via_resvg(
    plan: &ExportPlan,
    exported_anns: &[&AnnotationItem],
    all_items: &[CanvasItem],
    all_annotations: &[AnnotationItem],
) -> anyhow::Result<RgbaBitmap> {
    let (out_w, out_h) = plan.output_dims;
    let mut svg = String::with_capacity(8192);
    let _ = writeln!(
        svg,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}">"#,
        w = out_w,
        h = out_h
    );
    append_annotations_svg_elements(&mut svg, plan, exported_anns, all_items, all_annotations);
    svg.push_str("</svg>");

    let opt = resvg::usvg::Options {
        fontdb: Arc::clone(cached_system_fontdb()),
        font_family: "Segoe UI".to_string(),
        ..resvg::usvg::Options::default()
    };

    let tree = resvg::usvg::Tree::from_str(&svg, &opt)
        .map_err(|e| anyhow::anyhow!("Ошибка разбора SVG-слоя пометок: {}", e))?;

    let mut pixmap = resvg::tiny_skia::Pixmap::new(out_w, out_h)
        .ok_or_else(|| anyhow::anyhow!("Не удалось выделить буфер оверлея пометок"))?;

    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::identity(),
        &mut pixmap.as_mut(),
    );

    // Перевод из premultiplied alpha (`tiny_skia`) в прямой RGBA8 (`Straight Alpha`)
    let mut rgba = pixmap.take();
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u16;
        if a > 0 && a < 255 {
            px[0] = ((px[0] as u16 * 255 + a / 2) / a).min(255) as u8;
            px[1] = ((px[1] as u16 * 255 + a / 2) / a).min(255) as u8;
            px[2] = ((px[2] as u16 * 255 + a / 2) / a).min(255) as u8;
        }
    }

    Ok(RgbaBitmap {
        width: out_w,
        height: out_h,
        rgba,
    })
}

fn cached_system_fontdb() -> &'static Arc<resvg::usvg::fontdb::Database> {
    static FONT_DB: OnceLock<Arc<resvg::usvg::fontdb::Database>> = OnceLock::new();
    FONT_DB.get_or_init(|| {
        let mut db = resvg::usvg::fontdb::Database::new();
        db.load_system_fonts();
        Arc::new(db)
    })
}

/// Записывает все элементы слоя пометок Miro в виде чистых векторных SVG-примитивов.
fn append_annotations_svg_elements(
    svg: &mut String,
    plan: &ExportPlan,
    exported_anns: &[&AnnotationItem],
    all_items: &[CanvasItem],
    all_annotations: &[AnnotationItem],
) {
    let s = plan.effective_scale;
    let map_pt = |w: Vec2| -> Vec2 { (w - plan.world_min) * s };

    for ann in exported_anns {
        let [sr, sg, sb] = ann.color.stroke_rgb();
        let stroke_w = (ann.thickness.world_px() * s).max(1.2);

        match &ann.kind {
            AnnotationKind::StickyNote {
                position,
                size,
                text,
                font_size,
                ..
            } => {
                let p = map_pt(*position);
                let sz = *size * s;
                let [fr, fg, fb] = ann.color.sticky_fill_rgb();
                let [tr, tg, tb] = ann.color.sticky_text_rgb();
                let radius = (8.0 * s).clamp(2.0, 24.0);
                let header_h = (10.0 * s).min(sz.y * 0.25);

                // Тень и карточка стикера
                let _ = writeln!(
                    svg,
                    r#"  <rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="{:.1}" fill="rgb(0,0,0)" fill-opacity="0.28"/>"#,
                    p.x + 3.0 * s,
                    p.y + 5.0 * s,
                    sz.x,
                    sz.y,
                    radius
                );
                let _ = writeln!(
                    svg,
                    r#"  <rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="{:.1}" fill="rgb({},{},{})" fill-opacity="0.97"/>"#,
                    p.x, p.y, sz.x, sz.y, radius, fr, fg, fb
                );
                let _ = writeln!(
                    svg,
                    r#"  <rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" fill="rgb({},{},{})" fill-opacity="0.55"/>"#,
                    p.x, p.y, sz.x, header_h, sr, sg, sb
                );

                let content_str = if text.trim().is_empty() {
                    ""
                } else {
                    text.as_str()
                };
                if !content_str.is_empty() {
                    let wrapped = wrap_sticky_text(content_str, size.x, *font_size);
                    let font_px = (*font_size * s).max(8.0);
                    let pad = 12.0 * s;
                    let line_step = font_px * 1.30;

                    for (idx, line) in wrapped.into_iter().enumerate() {
                        if line.is_empty() {
                            continue;
                        }
                        let baseline_y =
                            p.y + header_h + pad * 0.6 + font_px * 0.88 + idx as f32 * line_step;
                        let _ = writeln!(
                            svg,
                            r#"  <text x="{:.1}" y="{:.1}" fill="rgb({},{},{})" font-family="Segoe UI, Arial, sans-serif" font-size="{:.1}">{}</text>"#,
                            p.x + pad,
                            baseline_y,
                            tr,
                            tg,
                            tb,
                            font_px,
                            escape_xml(&line)
                        );
                    }
                }
            }

            AnnotationKind::PlainText {
                position,
                text,
                font_size,
                ..
            } => {
                if text.trim().is_empty() {
                    continue;
                }
                let p = map_pt(*position);
                let font_px = (*font_size * s).max(8.0);
                let line_step = font_px * 1.30;

                for (idx, line) in text.split('\n').enumerate() {
                    if line.is_empty() {
                        continue;
                    }
                    let baseline_y = p.y + font_px * 0.92 + idx as f32 * line_step;
                    let _ = writeln!(
                        svg,
                        r#"  <text x="{:.1}" y="{:.1}" fill="rgb({},{},{})" font-family="Segoe UI, Arial, sans-serif" font-weight="600" font-size="{:.1}">{}</text>"#,
                        p.x + 4.0 * s,
                        baseline_y,
                        sr,
                        sg,
                        sb,
                        font_px,
                        escape_xml(line)
                    );
                }
            }

            AnnotationKind::SmartArrow { start, end } => {
                let (w0, w1) = resolve_arrow_segment(start, end, all_items, all_annotations);
                let p0 = map_pt(w0);
                let p1 = map_pt(w1);
                let delta = p1 - p0;
                let len = delta.length();
                if len < 2.0 {
                    continue;
                }
                let dir = delta / len;
                let head_len = (stroke_w * 3.6 + 7.0 * s.min(1.5)).min(len * 0.55);
                let head_half_w = head_len * 0.48;
                let shaft_end = p1 - dir * (head_len * 0.72);

                let _ = writeln!(
                    svg,
                    r#"  <line x1="{:.1}" y1="{:.1}" x2="{:.1}" y2="{:.1}" stroke="rgb({},{},{})" stroke-width="{:.2}" stroke-linecap="round"/>"#,
                    p0.x, p0.y, shaft_end.x, shaft_end.y, sr, sg, sb, stroke_w
                );

                let perp = Vec2::new(-dir.y, dir.x);
                let left_wing = p1 - dir * head_len + perp * head_half_w;
                let right_wing = p1 - dir * head_len - perp * head_half_w;
                let _ = writeln!(
                    svg,
                    r#"  <polygon points="{:.1},{:.1} {:.1},{:.1} {:.1},{:.1}" fill="rgb({},{},{})"/>"#,
                    p1.x, p1.y, left_wing.x, left_wing.y, right_wing.x, right_wing.y, sr, sg, sb
                );
            }

            AnnotationKind::Shape {
                kind,
                position,
                size,
            } => {
                let p = map_pt(*position);
                let sz = *size * s;
                match kind {
                    ShapeKind::Rectangle => {
                        let _ = writeln!(
                            svg,
                            r#"  <rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" fill="none" stroke="rgb({},{},{})" stroke-width="{:.2}"/>"#,
                            p.x, p.y, sz.x, sz.y, sr, sg, sb, stroke_w
                        );
                    }
                    ShapeKind::HighlightFrame => {
                        let _ = writeln!(
                            svg,
                            r#"  <rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" fill="rgb({},{},{})" fill-opacity="0.16" stroke="rgb({},{},{})" stroke-width="{:.2}"/>"#,
                            p.x, p.y, sz.x, sz.y, sr, sg, sb, sr, sg, sb, stroke_w
                        );
                    }
                    ShapeKind::Ellipse => {
                        let cx = p.x + sz.x * 0.5;
                        let cy = p.y + sz.y * 0.5;
                        let _ = writeln!(
                            svg,
                            r#"  <ellipse cx="{:.1}" cy="{:.1}" rx="{:.1}" ry="{:.1}" fill="none" stroke="rgb({},{},{})" stroke-width="{:.2}"/>"#,
                            cx,
                            cy,
                            sz.x * 0.5,
                            sz.y * 0.5,
                            sr,
                            sg,
                            sb,
                            stroke_w
                        );
                    }
                }
            }

            AnnotationKind::Freehand { points, .. } => {
                if points.is_empty() {
                    continue;
                }
                if points.len() == 1 {
                    let p = map_pt(points[0]);
                    let _ = writeln!(
                        svg,
                        r#"  <circle cx="{:.1}" cy="{:.1}" r="{:.2}" fill="rgb({},{},{})"/>"#,
                        p.x,
                        p.y,
                        stroke_w * 0.5,
                        sr,
                        sg,
                        sb
                    );
                } else {
                    let mut pts_attr = String::with_capacity(points.len() * 14);
                    for (i, &wpt) in points.iter().enumerate() {
                        let p = map_pt(wpt);
                        if i > 0 {
                            pts_attr.push(' ');
                        }
                        let _ = write!(pts_attr, "{:.1},{:.1}", p.x, p.y);
                    }
                    let _ = writeln!(
                        svg,
                        r#"  <polyline points="{}" fill="none" stroke="rgb({},{},{})" stroke-width="{:.2}" stroke-linecap="round" stroke-linejoin="round"/>"#,
                        pts_attr, sr, sg, sb, stroke_w
                    );
                }
            }
        }
    }
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Стандартный кодировщик RFC 4648 Base64 для встраивания lossless PNG внутрь гибридного SVG.
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(((input.len() + 2) / 3) * 4);

    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLE[((triple >> 18) & 0x3F) as usize]);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize]);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize]);
        } else {
            out.push(b'=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize]);
        } else {
            out.push(b'=');
        }
    }

    // SAFETY: TABLE и '=' состоят исключительно из ASCII-байтов.
    unsafe { String::from_utf8_unchecked(out) }
}

/// Формирует очередь задач для пакетного сохранения карточек с Холста в единый формат (Этап 7).
/// Карточки упорядочиваются в естественном визуальном порядке чтения доски (сверху вниз по рядам, слева направо),
/// чтобы нумерация `prefix_001`, `prefix_002` совпадала с раскладкой на экране!
pub fn collect_batch_jobs_from_canvas(
    items: &[CanvasItem],
    selected: &HashSet<CanvasItemId>,
    scope: BatchExportScope,
) -> Vec<BatchExportJobItem> {
    let only_selected = scope == BatchExportScope::SelectedOnCanvas && !selected.is_empty();
    let mut filtered: Vec<&CanvasItem> = items
        .iter()
        .filter(|it| !only_selected || selected.contains(&it.id))
        .collect();

    filtered.sort_by(|a, b| {
        let row_a = (a.position.y / 64.0).round() as i64;
        let row_b = (b.position.y / 64.0).round() as i64;
        row_a
            .cmp(&row_b)
            .then_with(|| {
                a.position
                    .x
                    .partial_cmp(&b.position.x)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.id.cmp(&b.id))
    });

    filtered
        .into_iter()
        .map(BatchExportJobItem::from_canvas_item)
        .collect()
}

/// Формирует очередь задач для пакетного сохранения открытого списка файлов/подпапок/архива из Просмотрщика.
pub fn collect_batch_jobs_from_viewer(
    viewer_sources: &[MediaSource],
    active_single_fallback: Option<(&MediaSource, Option<RgbaBitmap>)>,
) -> Vec<BatchExportJobItem> {
    if !viewer_sources.is_empty() {
        return viewer_sources
            .iter()
            .cloned()
            .map(|src| {
                let fb = active_single_fallback
                    .as_ref()
                    .and_then(|(active_src, bmp)| {
                        if *active_src == &src {
                            bmp.clone()
                        } else {
                            None
                        }
                    });
                BatchExportJobItem::from_viewer_source(src, fb)
            })
            .collect();
    }

    if let Some((src, fb)) = active_single_fallback {
        return vec![BatchExportJobItem::from_viewer_source(src.clone(), fb)];
    }

    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::annotations::{AnnotationColor, ArrowEndpoint, AttachTarget, StrokeThickness};
    use crate::canvas::layout::initial_canvas_display_size;
    use crate::io::formats::build_lod_pyramid;

    fn make_clipboard_photo_1000x1000(id: u64, pos: Vec2, display_size: Vec2, color: [u8; 4]) -> CanvasItem {
        let mut rgba = vec![0u8; 1000 * 1000 * 4];
        for px in rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&color);
        }
        let bmp = RgbaBitmap {
            width: 1000,
            height: 1000,
            rgba,
        };
        let mut lod = build_lod_pyramid(&bmp);
        lod.in_memory_original = Some(Arc::new(bmp));

        CanvasItem::new(
            id,
            MediaSource::Clipboard {
                id: id as usize,
                label: format!("tile_{}.png", id),
            },
            pos,
            display_size,
            (1000, 1000),
            1000 * 1000 * 4,
            id as i64,
            Arc::new(lod),
        )
    }

    #[test]
    fn test_four_1000x1000_tiles_in_2x2_grid_stitch_to_exact_2000x2000_with_zero_seam() {
        // Каждая картинка 1000×1000 на холсте уменьшена до 560×560 (стандартный INITIAL_MAX_DISPLAY_SIDE),
        // и все 4 поставлены грань к грани в квадрат 2×2.
        let disp = initial_canvas_display_size(1000, 1000);
        assert_eq!(disp, Vec2::new(560.0, 560.0));

        let items = vec![
            make_clipboard_photo_1000x1000(1, Vec2::new(0.0, 0.0), disp, [255, 0, 0, 255]),
            make_clipboard_photo_1000x1000(2, Vec2::new(560.0, 0.0), disp, [0, 255, 0, 255]),
            make_clipboard_photo_1000x1000(3, Vec2::new(0.0, 560.0), disp, [0, 0, 255, 255]),
            make_clipboard_photo_1000x1000(4, Vec2::new(560.0, 560.0), disp, [255, 255, 0, 255]),
        ];

        let opts = ExportOptions::default();
        let plan = compute_export_plan(
            &items,
            &HashSet::new(),
            &[],
            &HashSet::new(),
            &opts,
        )
        .unwrap();

        // Итоговый размер обязан быть строго 2000 × 2000 px!
        assert_eq!(plan.native_dims, (2000, 2000));
        assert_eq!(plan.output_dims, (2000, 2000));

        let stitched = render_stitched_rgba_blocking(
            &plan,
            &items,
            &HashSet::new(),
            &[],
            &HashSet::new(),
            &opts,
        )
        .unwrap();

        assert_eq!((stitched.width, stitched.height), (2000, 2000));
        // Проверяем пиксели точно на границе стыка x=999 и x=1000 — ни одной прозрачной щели!
        let left_edge_idx = (500 * 2000 + 999) * 4;
        let right_edge_idx = (500 * 2000 + 1000) * 4;
        assert_eq!(&stitched.rgba[left_edge_idx..left_edge_idx + 4], &[255, 0, 0, 255]);
        assert_eq!(&stitched.rgba[right_edge_idx..right_edge_idx + 4], &[0, 255, 0, 255]);
    }

    #[test]
    fn test_hybrid_svg_embeds_png_and_vector_arrow() {
        let disp = Vec2::new(100.0, 100.0);
        let mut rgba = vec![120u8; 32 * 32 * 4];
        rgba[3] = 255;
        let bmp = RgbaBitmap {
            width: 32,
            height: 32,
            rgba,
        };
        let mut lod = build_lod_pyramid(&bmp);
        lod.in_memory_original = Some(Arc::new(bmp));

        let items = vec![CanvasItem::new(
            1,
            MediaSource::Clipboard {
                id: 1,
                label: "t.png".to_string(),
            },
            Vec2::ZERO,
            disp,
            (32, 32),
            4096,
            1,
            Arc::new(lod),
        )];
        let arrow = AnnotationItem::new_arrow(
            10,
            2,
            ArrowEndpoint::Attached {
                target: AttachTarget::Image(1),
                fallback: Vec2::ZERO,
            },
            ArrowEndpoint::Free(Vec2::new(200.0, 50.0)),
            AnnotationColor::Amber,
            StrokeThickness::Medium,
        );

        let mut opts = ExportOptions::default();
        opts.format = ExportFormat::Svg;
        let plan = compute_export_plan(&items, &HashSet::new(), &[arrow.clone()], &HashSet::new(), &opts).unwrap();
        let svg = build_hybrid_svg_document(&plan, &items, &HashSet::new(), &[arrow], &HashSet::new(), &opts).unwrap();

        assert!(svg.contains("data:image/png;base64,"));
        assert!(svg.contains("<polygon "));
    }

    #[test]
    fn test_base64_rfc4648() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"RefLoupe"), "UmVmTG91cGU=");
    }

    #[test]
    fn test_collect_batch_jobs_sorts_in_visual_reading_order_and_preserves_transforms() {
        let disp = Vec2::new(200.0, 150.0);
        let bmp = RgbaBitmap {
            width: 32,
            height: 24,
            rgba: vec![180u8; 32 * 24 * 4],
        };
        let lod = Arc::new(build_lod_pyramid(&bmp));

        let mut bottom_right = CanvasItem::new(
            1,
            MediaSource::Clipboard {
                id: 1,
                label: "br.png".to_string(),
            },
            Vec2::new(400.0, 300.0),
            disp,
            (32, 24),
            3072,
            1,
            Arc::clone(&lod),
        );
        bottom_right.rotation_deg = 90.0;

        let top_left = CanvasItem::new(
            2,
            MediaSource::Clipboard {
                id: 2,
                label: "tl.png".to_string(),
            },
            Vec2::new(0.0, 0.0),
            disp,
            (32, 24),
            3072,
            2,
            Arc::clone(&lod),
        );

        let top_right = CanvasItem::new(
            3,
            MediaSource::Clipboard {
                id: 3,
                label: "tr.png".to_string(),
            },
            Vec2::new(250.0, 5.0),
            disp,
            (32, 24),
            3072,
            3,
            lod,
        );

        let jobs = collect_batch_jobs_from_canvas(
            &[bottom_right, top_right, top_left],
            &HashSet::new(),
            BatchExportScope::EntireCanvas,
        );
        assert_eq!(jobs.len(), 3);
        assert_eq!(jobs[0].source.display_name(), "tl.png");
        assert_eq!(jobs[1].source.display_name(), "tr.png");
        assert_eq!(jobs[2].source.display_name(), "br.png");
        assert!((jobs[2].rotation_deg - 90.0).abs() < 1e-3);
    }

    #[test]
    fn test_sticky_custom_font_size_is_reflected_in_svg_export() {
        let mut sticky = AnnotationItem::new_sticky(
            5,
            1,
            Vec2::new(150.0, 120.0),
            AnnotationColor::Sky,
            "Крупный заголовок заметки".to_string(),
        );
        sticky.set_font_size(32.0);

        let mut opts = ExportOptions::default();
        opts.format = ExportFormat::Svg;
        let plan =
            compute_export_plan(&[], &HashSet::new(), &[sticky.clone()], &HashSet::new(), &opts)
                .unwrap();
        let svg =
            build_hybrid_svg_document(&plan, &[], &HashSet::new(), &[sticky], &HashSet::new(), &opts)
                .unwrap();

        assert!(svg.contains("font-size=\"32.0\""));
        // При шрифте 32 px и ширине стикера 220 px длинная фраза переносится по словам на отдельные <text>-строки
        assert!(svg.contains("Крупный"));
        assert!(svg.contains("заголовок"));
        assert!(svg.contains("заметки"));
    }

    #[test]
    fn test_stitch_export_progress_and_cancel_preserves_existing_file() {
        let out_path = std::env::temp_dir().join(format!(
            "refloupe_stitch_cancel_test_{}.png",
            std::process::id()
        ));
        let sentinel = b"PREVIOUS_STITCH_FILE";
        std::fs::write(&out_path, sentinel).unwrap();

        let bmp = RgbaBitmap {
            width: 32,
            height: 32,
            rgba: [200u8, 100, 50, 255].repeat(32 * 32),
        };
        let mut lod = crate::io::formats::build_lod_pyramid(&bmp);
        lod.in_memory_original = Some(Arc::new(bmp));
        let item = CanvasItem::new(
            1,
            MediaSource::Clipboard {
                id: 901,
                label: "tile.png".to_string(),
            },
            Vec2::ZERO,
            Vec2::new(32.0, 32.0),
            (32, 32),
            4096,
            1,
            Arc::new(lod),
        );

        let tracker = ImportProgressTracker::new("Склейка");
        tracker.cancel();
        let res = export_scene_to_file_with_progress_blocking(
            &out_path,
            vec![item.clone()],
            HashSet::new(),
            Vec::new(),
            HashSet::new(),
            ExportOptions::default(),
            Some(&tracker),
        );
        assert!(res.is_err());
        assert_eq!(std::fs::read(&out_path).unwrap(), sentinel);

        let ok_tracker = ImportProgressTracker::new("Склейка");
        let dims = export_scene_to_file_with_progress_blocking(
            &out_path,
            vec![item],
            HashSet::new(),
            Vec::new(),
            HashSet::new(),
            ExportOptions::default(),
            Some(&ok_tracker),
        )
        .unwrap();
        assert_eq!(dims, (32, 32));
        let (_, done, total) = ok_tracker.snapshot();
        assert_eq!(done, 1);
        assert_eq!(total, 1);

        let _ = std::fs::remove_file(&out_path);
    }
}
