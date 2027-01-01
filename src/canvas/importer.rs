#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use iced::widget::image::Handle;
use rayon::prelude::*;

use crate::io::archive::stream_archive_images;
use crate::io::dedup::{DedupMode, DedupRegistry};
use crate::io::formats::{
    build_lod_pyramid, decode_for_canvas_lod, decode_static_image, LodPyramid, RgbaBitmap,
};
use crate::io::pur_format::carve_embedded_images_from_pur;
use crate::io::source::{
    detect_project_kind, is_supported_archive_path, is_supported_image_path,
    register_embedded_asset, MediaSource, ProjectFileKind,
};
use crate::platform::explorer_order::{is_ignored_directory_name, natural_filename_cmp};

static CANVAS_CLIPBOARD_SEQ: AtomicUsize = AtomicUsize::new(1000);
const PARALLEL_DECODE_CHUNK_SIZE: usize = 64;

/// Потокобезопасный трекер прогресса и отмены фоновой загрузки папок, архивов, `.pur` и проектов `.rfb`.
#[derive(Debug, Default)]
pub struct ImportProgressTracker {
    pub processed: AtomicUsize,
    pub total: AtomicUsize,
    pub cancelled: AtomicBool,
    pub phase_title: Mutex<String>,
}

impl ImportProgressTracker {
    pub fn new(initial_title: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            processed: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
            phase_title: Mutex::new(initial_title.into()),
        })
    }

    pub fn set_phase(&self, title: impl Into<String>, total: usize) {
        if let Ok(mut guard) = self.phase_title.lock() {
            *guard = title.into();
        }
        self.total.store(total, Ordering::Relaxed);
        self.processed.store(0, Ordering::Relaxed);
    }

    pub fn add_total(&self, delta: usize) {
        self.total.fetch_add(delta, Ordering::Relaxed);
    }

    pub fn inc(&self) {
        self.processed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> (String, usize, usize) {
        let title = self
            .phase_title
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "Загрузка...".to_string());
        let done = self.processed.load(Ordering::Relaxed);
        let total = self.total.load(Ordering::Relaxed);
        (title, done, total)
    }
}

/// Подготовленный ассет для добавления на бесконечный холст (тяжёлый исходный буфер уже освобождён, остаётся только `LodPyramid`).
#[derive(Debug, Clone)]
pub struct PreparedCanvasAsset {
    pub source: MediaSource,
    pub original_dims: (u32, u32),
    pub file_size_bytes: u64,
    pub lod: Arc<LodPyramid>,
}

/// Итог пакетного импорта файлов, папок и архивов на холст.
#[derive(Debug, Clone)]
pub struct BatchImportOutcome {
    pub assets: Vec<PreparedCanvasAsset>,
    pub skipped_duplicates: usize,
    pub failed_count: usize,
    pub registry: DedupRegistry,
}

/// Пакетно импортирует любые комбинации файлов, папок и архивов (`ZIP`, `7z`, `RAR`, `TAR`, `TAR.GZ`) без внешнего трекера.
pub fn import_paths_to_canvas_blocking(
    paths: Vec<PathBuf>,
    dedup_mode: DedupMode,
    registry: DedupRegistry,
) -> BatchImportOutcome {
    import_paths_to_canvas_with_progress_blocking(paths, dedup_mode, registry, None)
}

/// Многопоточный пакетный импорт на всех ядрах CPU (`rayon`) с фильтрацией точных (`BLAKE3`) и визуальных (`2D-DCT pHash`) дублей,
/// рекурсивным обходом вложенных подпапок и живым отчётом о прогрессе.
pub fn import_paths_to_canvas_with_progress_blocking(
    paths: Vec<PathBuf>,
    dedup_mode: DedupMode,
    mut registry: DedupRegistry,
    tracker: Option<&ImportProgressTracker>,
) -> BatchImportOutcome {
    if let Some(t) = tracker {
        t.set_phase("Сканирование папок и архивов...", 0);
    }

    let mut expanded_targets = Vec::new();
    for p in paths {
        if tracker.map_or(false, |t| t.is_cancelled()) {
            break;
        }
        collect_importable_paths(&p, &mut expanded_targets);
    }

    let mut assets = Vec::new();
    let mut skipped_duplicates = 0usize;
    let mut failed_count = 0usize;
    let mut pending_candidates: Vec<(MediaSource, Arc<Vec<u8>>)> = Vec::new();

    for target in expanded_targets {
        if tracker.map_or(false, |t| t.is_cancelled()) {
            break;
        }

        if is_supported_archive_path(&target) {
            let res = stream_archive_images(&target, |source, bytes_arc| {
                if tracker.map_or(false, |t| t.is_cancelled()) {
                    return false;
                }
                if registry.accept_raw_bytes(dedup_mode, &bytes_arc) {
                    pending_candidates.push((source, bytes_arc));
                } else {
                    skipped_duplicates += 1;
                }
                true
            });
            if res.is_err() {
                failed_count += 1;
            }
        } else if detect_project_kind(&target) == Some(ProjectFileKind::PureRefPur) {
            match std::fs::read(&target) {
                Ok(raw_pur) => {
                    let carved = carve_embedded_images_from_pur(&raw_pur);
                    if carved.is_empty() {
                        failed_count += 1;
                    } else {
                        let stem = target
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("pur");
                        for (idx, (ext, img_bytes)) in carved.into_iter().enumerate() {
                            if tracker.map_or(false, |t| t.is_cancelled()) {
                                break;
                            }
                            if !registry.accept_raw_bytes(dedup_mode, &img_bytes) {
                                skipped_duplicates += 1;
                                continue;
                            }
                            let label = format!("{}_{:03}.{}", stem, idx + 1, ext);
                            let arc_bytes = Arc::new(img_bytes.clone());
                            let src = register_embedded_asset(label, ext.to_string(), img_bytes);
                            pending_candidates.push((src, arc_bytes));
                        }
                    }
                }
                Err(_) => {
                    failed_count += 1;
                }
            }
        } else if is_supported_image_path(&target) {
            match std::fs::read(&target) {
                Ok(bytes) => {
                    if registry.accept_raw_bytes(dedup_mode, &bytes) {
                        pending_candidates
                            .push((MediaSource::DiskFile(target), Arc::new(bytes)));
                    } else {
                        skipped_duplicates += 1;
                    }
                }
                Err(_) => {
                    failed_count += 1;
                }
            }
        }

        // Чтобы не держать сотни мегабайт сырых файлов в RAM на гигантских папках/архивах,
        // декодируем накопленные чанки по 64 кадра параллельно на всех ядрах CPU!
        if pending_candidates.len() >= PARALLEL_DECODE_CHUNK_SIZE * 2 {
            if let Some(t) = tracker {
                t.add_total(pending_candidates.len());
            }
            decode_candidate_chunk_parallel(
                &mut pending_candidates,
                dedup_mode,
                &mut registry,
                &mut assets,
                &mut skipped_duplicates,
                &mut failed_count,
                tracker,
            );
        }
    }

    if !pending_candidates.is_empty() && !tracker.map_or(false, |t| t.is_cancelled()) {
        if let Some(t) = tracker {
            let (_, done_so_far, total_so_far) = t.snapshot();
            if total_so_far == 0 && done_so_far == 0 {
                t.set_phase(
                    "Декодирование и сборка LOD-пирамиды...",
                    pending_candidates.len(),
                );
            } else {
                t.add_total(pending_candidates.len());
            }
        }
        decode_candidate_chunk_parallel(
            &mut pending_candidates,
            dedup_mode,
            &mut registry,
            &mut assets,
            &mut skipped_duplicates,
            &mut failed_count,
            tracker,
        );
    }

    BatchImportOutcome {
        assets,
        skipped_duplicates,
        failed_count,
        registry,
    }
}

fn decode_candidate_chunk_parallel(
    candidates: &mut Vec<(MediaSource, Arc<Vec<u8>>)>,
    dedup_mode: DedupMode,
    registry: &mut DedupRegistry,
    assets: &mut Vec<PreparedCanvasAsset>,
    skipped_duplicates: &mut usize,
    failed_count: &mut usize,
    tracker: Option<&ImportProgressTracker>,
) {
    let drained: Vec<(MediaSource, Arc<Vec<u8>>)> = std::mem::take(candidates);
    for chunk in drained.chunks(PARALLEL_DECODE_CHUNK_SIZE) {
        if tracker.map_or(false, |t| t.is_cancelled()) {
            break;
        }

        let decoded_batch: Vec<Option<Result<PreparedCanvasAsset, ()>>> = chunk
            .par_iter()
            .map(|(source, bytes_arc)| {
                if tracker.map_or(false, |t| t.is_cancelled()) {
                    return None;
                }
                let ext = source.extension_lower();
                let res = match decode_for_canvas_lod(&ext, bytes_arc) {
                    Ok((orig_dims, scaled_bmp)) => {
                        let lod = Arc::new(build_lod_pyramid(&scaled_bmp));
                        Ok(PreparedCanvasAsset {
                            source: source.clone(),
                            original_dims: orig_dims,
                            file_size_bytes: bytes_arc.len() as u64,
                            lod,
                        })
                    }
                    Err(_) => Err(()),
                };
                if let Some(t) = tracker {
                    t.inc();
                }
                Some(res)
            })
            .collect();

        for item_opt in decoded_batch {
            let Some(item_res) = item_opt else {
                continue;
            };
            match item_res {
                Ok(prepared) => {
                    let ref_bmp = prepared
                        .lod
                        .preview_bmp
                        .as_ref()
                        .unwrap_or(&prepared.lod.thumb_bmp);
                    if !registry.accept_decoded_rgba(
                        dedup_mode,
                        &ref_bmp.rgba,
                        ref_bmp.width,
                        ref_bmp.height,
                    ) {
                        *skipped_duplicates += 1;
                        continue;
                    }
                    assets.push(prepared);
                }
                Err(()) => {
                    *failed_count += 1;
                }
            }
        }
    }
}

/// Импортирует один источник `MediaSource` (например, по явной команде «+ На холст» из Просмотрщика).
pub fn prepare_single_source_blocking(
    source: MediaSource,
    dedup_mode: DedupMode,
    mut registry: DedupRegistry,
) -> (Option<PreparedCanvasAsset>, bool, DedupRegistry) {
    let Ok(bytes) = source.read_bytes() else {
        return (None, false, registry);
    };

    if !registry.accept_raw_bytes(dedup_mode, &bytes) {
        return (None, true, registry);
    }

    let ext = source.extension_lower();
    let Ok((orig_dims, scaled_bmp)) = decode_for_canvas_lod(&ext, &bytes) else {
        return (None, false, registry);
    };

    if !registry.accept_decoded_rgba(
        dedup_mode,
        &scaled_bmp.rgba,
        scaled_bmp.width,
        scaled_bmp.height,
    ) {
        return (None, true, registry);
    }

    let lod = Arc::new(build_lod_pyramid(&scaled_bmp));
    let asset = PreparedCanvasAsset {
        source,
        original_dims: orig_dims,
        file_size_bytes: bytes.len() as u64,
        lod,
    };

    (Some(asset), false, registry)
}

/// Вставляет изображение из системного буфера обмена прямо на бесконечный холст.
pub fn import_clipboard_to_canvas_blocking(
    dedup_mode: DedupMode,
    mut registry: DedupRegistry,
) -> anyhow::Result<(Option<PreparedCanvasAsset>, bool, DedupRegistry)> {
    let mut clipboard = arboard::Clipboard::new()?;
    let img = clipboard.get_image()?;

    let width = img.width as u32;
    let height = img.height as u32;
    let rgba = img.bytes.into_owned();
    let byte_len = rgba.len() as u64;

    if !registry.accept_raw_bytes(dedup_mode, &rgba)
        || !registry.accept_decoded_rgba(dedup_mode, &rgba, width, height)
    {
        return Ok((None, true, registry));
    }

    let bmp = RgbaBitmap {
        width,
        height,
        rgba,
    };
    let mut pyramid = build_lod_pyramid(&bmp);
    pyramid.in_memory_original = Some(Arc::new(bmp));
    let lod = Arc::new(pyramid);
    let id = CANVAS_CLIPBOARD_SEQ.fetch_add(1, Ordering::Relaxed);
    let label = format!("Буфер_обмена_{}.png", id);

    let asset = PreparedCanvasAsset {
        source: MediaSource::Clipboard { id, label },
        original_dims: (width, height),
        file_size_bytes: byte_len,
        lod,
    };

    Ok((Some(asset), false, registry))
}

/// Подгружает полный оригинал текстуры (`LOD Level 2`) по требованию, когда пользователь сильно приблизил участок холста.
pub fn decode_full_res_handle_blocking(source: MediaSource) -> anyhow::Result<Handle> {
    let bytes = source.read_bytes()?;
    let ext = source.extension_lower();
    let bmp = decode_static_image(&ext, &bytes)?;
    Ok(bmp.into_handle())
}

/// Рекурсивно разворачивает папки и все вложенные подпапки в естественном порядке Проводника Windows,
/// пропуская служебные каталоги и симлинки на директории.
pub fn collect_importable_paths(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_file() {
        if is_supported_image_path(path)
            || is_supported_archive_path(path)
            || detect_project_kind(path) == Some(ProjectFileKind::PureRefPur)
        {
            out.push(path.to_path_buf());
        }
        return;
    }

    if !path.is_dir() {
        return;
    }

    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };

    let mut files = Vec::new();
    let mut subdirs = Vec::new();

    for entry in entries.flatten() {
        let child = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            if child.is_file()
                && (is_supported_image_path(&child)
                    || is_supported_archive_path(&child)
                    || detect_project_kind(&child) == Some(ProjectFileKind::PureRefPur))
            {
                files.push(child);
            }
            continue;
        }
        if ft.is_dir() {
            let dir_name = child.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !is_ignored_directory_name(dir_name) {
                subdirs.push(child);
            }
        } else if ft.is_file()
            && (is_supported_image_path(&child)
                || is_supported_archive_path(&child)
                || detect_project_kind(&child) == Some(ProjectFileKind::PureRefPur))
        {
            files.push(child);
        }
    }

    let sort_fn = |a: &PathBuf, b: &PathBuf| {
        let na = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let nb = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
        natural_filename_cmp(na, nb)
    };
    files.sort_by(sort_fn);
    subdirs.sort_by(sort_fn);

    out.extend(files);
    for sub in subdirs {
        collect_importable_paths(&sub, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::png::PngEncoder;
    use image::{ColorType, ImageEncoder};

    #[test]
    fn test_parallel_recursive_folder_import_with_progress_and_dedup() {
        let base = std::env::temp_dir().join("refloupe_importer_recursive_test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub_a")).unwrap();
        std::fs::create_dir_all(base.join("sub_b").join("nested")).unwrap();

        let make_png = |val: u8| -> Vec<u8> {
            let rgba = vec![val; 16 * 16 * 4];
            let mut buf = Vec::new();
            PngEncoder::new(&mut buf)
                .write_image(&rgba, 16, 16, ColorType::Rgba8.into())
                .unwrap();
            buf
        };

        let png1 = make_png(120);
        let png2 = make_png(210);
        std::fs::write(base.join("root.png"), &png1).unwrap();
        // Точная копия во вложенной папке должна быть отсеяна при ExactOnly
        std::fs::write(base.join("sub_a").join("dup.png"), &png1).unwrap();
        std::fs::write(base.join("sub_b").join("nested").join("unique.png"), &png2).unwrap();

        let tracker = ImportProgressTracker::new("Тест импорта");
        let outcome = import_paths_to_canvas_with_progress_blocking(
            vec![base.clone()],
            DedupMode::ExactOnly,
            DedupRegistry::new(),
            Some(&tracker),
        );

        assert_eq!(outcome.assets.len(), 2);
        assert_eq!(outcome.skipped_duplicates, 1);
        assert_eq!(outcome.failed_count, 0);
        let (_, done, total) = tracker.snapshot();
        assert_eq!(done, 2);
        assert_eq!(total, 2);

        let _ = std::fs::remove_dir_all(&base);
    }
}
