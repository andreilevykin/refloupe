#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};

use iced::widget::image::Handle;
use rayon::prelude::*;

use crate::canvas::item::{CanvasItemId, LodUpgradeTarget};
use crate::canvas::transform::apply_nondestructive_transform;
use crate::canvas::LodUpgradeRequest;
use crate::io::archive::{list_archive_images_with_sizes, stream_archive_selected_images};
use crate::io::dedup::{
    compute_blake3, compute_dct_phash, DedupFingerprint, DedupMode, DedupRegistry,
};
use crate::io::formats::{
    build_lod_pyramid, decode_for_canvas_lod, decode_for_canvas_lod_max, decode_static_image,
    LodPyramid, RgbaBitmap,
};
use crate::io::pur_format::carve_embedded_images_from_pur;
use crate::io::source::{
    detect_project_kind, is_supported_archive_path, is_supported_image_path,
    register_embedded_asset, MediaSource, ProjectFileKind,
};
use crate::platform::explorer_order::{is_ignored_directory_name, natural_filename_cmp};

static CANVAS_CLIPBOARD_SEQ: AtomicUsize = AtomicUsize::new(1000);

/// Порог авто-паузы потокового импорта по умолчанию: 8 ГБ суммарного объёма картинок.
pub const DEFAULT_IMPORT_PAUSE_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Размер адаптивной пачки для параллельного декодирования на всех ядрах CPU без простоев потоков.
const STREAM_DECODE_BATCH_SIZE: usize = 24;

/// Сводка по объёму при срабатывании авто-паузы (> порога в ГБ).
#[derive(Debug, Clone)]
pub struct ImportPauseInfo {
    pub total_files: usize,
    pub total_bytes: u64,
    pub threshold_bytes: u64,
    pub already_admitted: usize,
    pub fits_in_threshold_files: usize,
}

/// Решение пользователя в окне авто-паузы большого импорта.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportResumeDecision {
    LoadAll,
    LimitToThresholdBytes,
    LimitToFirstCount(usize),
    Cancel,
}

/// Расширенный снимок состояния потокового импорта для прогресс-бара и окна авто-паузы.
#[derive(Debug, Clone)]
pub struct ImportProgressSnapshot {
    pub phase_title: String,
    pub processed: usize,
    pub total: usize,
    pub total_bytes: u64,
    pub scanning_active: bool,
    pub paused_scope: Option<ImportPauseInfo>,
}

#[derive(Debug, Default)]
struct ImportPauseGate {
    paused_info: Option<ImportPauseInfo>,
    decision: Option<ImportResumeDecision>,
}

/// Потокобезопасный трекер прогресса, живого знаменателя, авто-паузы (> 8 ГБ) и отмены фоновой загрузки.
#[derive(Debug, Default)]
pub struct ImportProgressTracker {
    pub processed: AtomicUsize,
    pub total: AtomicUsize,
    pub total_bytes: AtomicU64,
    pub scanning_active: AtomicBool,
    pub cancelled: AtomicBool,
    pub phase_title: Mutex<String>,
    pause_gate: Mutex<ImportPauseGate>,
    pause_cv: Condvar,
}

impl ImportProgressTracker {
    pub fn new(initial_title: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            processed: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            total_bytes: AtomicU64::new(0),
            scanning_active: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            phase_title: Mutex::new(initial_title.into()),
            pause_gate: Mutex::new(ImportPauseGate::default()),
            pause_cv: Condvar::new(),
        })
    }

    pub fn set_phase(&self, title: impl Into<String>, total: usize) {
        if let Ok(mut guard) = self.phase_title.lock() {
            *guard = title.into();
        }
        self.total.store(total, Ordering::Relaxed);
        self.processed.store(0, Ordering::Relaxed);
    }

    pub fn set_phase_title_only(&self, title: impl Into<String>) {
        if let Ok(mut guard) = self.phase_title.lock() {
            *guard = title.into();
        }
    }

    pub fn set_scanning_active(&self, active: bool) {
        self.scanning_active.store(active, Ordering::Relaxed);
    }

    /// В реальном времени наращивает живой знаменатель (`total`) и суммарный вес в байтах по мере обхода папок и архивов.
    pub fn add_discovered(&self, files_delta: usize, bytes_delta: u64) {
        if files_delta > 0 {
            self.total.fetch_add(files_delta, Ordering::Relaxed);
        }
        if bytes_delta > 0 {
            self.total_bytes.fetch_add(bytes_delta, Ordering::Relaxed);
        }
    }

    pub fn set_total_exact(&self, total_files: usize, total_bytes: u64) {
        self.total.store(total_files, Ordering::Relaxed);
        self.total_bytes.store(total_bytes, Ordering::Relaxed);
    }

    pub fn inc(&self) {
        self.processed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Ok(mut gate) = self.pause_gate.lock() {
            gate.paused_info = None;
            gate.decision = Some(ImportResumeDecision::Cancel);
            self.pause_cv.notify_all();
        }
    }

    /// Приостанавливает сканер после полного подсчёта объёма (> порога) и ждёт выбора пользователя в UI.
    pub fn request_pause_and_wait(&self, info: ImportPauseInfo) -> ImportResumeDecision {
        let Ok(mut gate) = self.pause_gate.lock() else {
            return ImportResumeDecision::Cancel;
        };
        if self.is_cancelled() {
            return ImportResumeDecision::Cancel;
        }
        gate.paused_info = Some(info);
        gate.decision = None;

        while gate.decision.is_none() && !self.is_cancelled() {
            match self.pause_cv.wait(gate) {
                Ok(g) => gate = g,
                Err(poisoned) => gate = poisoned.into_inner(),
            }
        }

        let decision = if self.is_cancelled() {
            ImportResumeDecision::Cancel
        } else {
            gate.decision.take().unwrap_or(ImportResumeDecision::Cancel)
        };
        gate.paused_info = None;
        decision
    }

    /// Передаёт решение пользователя из UI и мгновенно будит приостановленный конвейер импорта.
    pub fn resolve_pause(&self, decision: ImportResumeDecision) {
        if decision == ImportResumeDecision::Cancel {
            self.cancelled.store(true, Ordering::Relaxed);
        }
        if let Ok(mut gate) = self.pause_gate.lock() {
            gate.paused_info = None;
            gate.decision = Some(decision);
            self.pause_cv.notify_all();
        }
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

    pub fn detailed_snapshot(&self) -> ImportProgressSnapshot {
        let (phase_title, processed, total) = self.snapshot();
        let total_bytes = self.total_bytes.load(Ordering::Relaxed);
        let scanning_active = self.scanning_active.load(Ordering::Relaxed);
        let paused_scope = self
            .pause_gate
            .lock()
            .ok()
            .and_then(|g| g.paused_info.clone());

        ImportProgressSnapshot {
            phase_title,
            processed,
            total,
            total_bytes,
            scanning_active,
            paused_scope,
        }
    }
}

/// Подготовленный ассет для добавления на бесконечный холст (тяжёлый исходный буфер уже освобождён, остаётся только `LodPyramid`).
#[derive(Debug, Clone)]
pub struct PreparedCanvasAsset {
    pub source: MediaSource,
    pub original_dims: (u32, u32),
    pub file_size_bytes: u64,
    pub lod: Arc<LodPyramid>,
    pub dedup_fp: DedupFingerprint,
}

/// Итог пакетного импорта файлов, папок и архивов на холст.
#[derive(Debug, Clone)]
pub struct BatchImportOutcome {
    pub assets: Vec<PreparedCanvasAsset>,
    pub skipped_duplicates: usize,
    pub skipped_by_limit: usize,
    pub failed_count: usize,
    pub registry: DedupRegistry,
}

/// Единица работы, передаваемая от быстрого потока-сканера к пулу параллельного чтения и декодирования.
enum StreamWorkUnit {
    DiskFile {
        seq: usize,
        path: PathBuf,
    },
    PurBlob {
        seq: usize,
        stem: String,
        blob_idx: usize,
        ext: &'static str,
        bytes: Vec<u8>,
    },
    /// Группа разрешённых отдельных записей из одного архива (потоково читается за один проход без потери целого архива).
    ArchiveEntries {
        archive: PathBuf,
        entries: Vec<(usize, String)>,
    },
}

/// Отложенная отдельная картинка (после превышения порога авто-паузы 8 ГБ), хранящаяся до решения пользователя.
enum DeferredImageItem {
    DiskFile {
        seq: usize,
        path: PathBuf,
        size_bytes: u64,
    },
    ArchiveEntry {
        seq: usize,
        archive: PathBuf,
        entry: String,
        size_bytes: u64,
    },
    PurBlob {
        seq: usize,
        stem: String,
        blob_idx: usize,
        ext: &'static str,
        bytes: Vec<u8>,
    },
}

impl DeferredImageItem {
    fn size_bytes(&self) -> u64 {
        match self {
            DeferredImageItem::DiskFile { size_bytes, .. }
            | DeferredImageItem::ArchiveEntry { size_bytes, .. } => *size_bytes,
            DeferredImageItem::PurBlob { bytes, .. } => bytes.len() as u64,
        }
    }
}

/// Совместимая обёртка с порогом авто-паузы по умолчанию (8 ГБ).
pub fn import_paths_to_canvas_with_progress_blocking(
    paths: Vec<PathBuf>,
    dedup_mode: DedupMode,
    registry: DedupRegistry,
    tracker: Option<&ImportProgressTracker>,
) -> BatchImportOutcome {
    import_paths_to_canvas_with_options_blocking(
        paths,
        dedup_mode,
        registry,
        tracker,
        DEFAULT_IMPORT_PAUSE_THRESHOLD_BYTES,
    )
}

/// Высокоскоростной параллельный потоковый импорт:
/// 1. Поток-сканер бежит по папкам, оглавлениям архивов (`ZIP`/`7z`/`TAR`/`RAR`) и `.pur`, в реальном времени
///    наращивая живой знаменатель (`total`) и общий вес (`total_bytes`) — без ступенек по 128 и без автопропуска крупных файлов.
/// 2. Одновременно пул `rayon` подхватывает найденные картинки микро-пачками, параллельно читает с диска, считает `BLAKE3`,
///    декодирует `256 px` LOD и `pHash` на всех ядрах CPU.
/// 3. Если суммарный объём превышает `pause_threshold_bytes` (по умолчанию 8 ГБ), конвейер мягко ставится на паузу
///    на границе конкретной картинки (не выбрасывая архивы и папки целиком), добегает лёгкое оглавление до конца и ждёт выбора пользователя.
pub fn import_paths_to_canvas_with_options_blocking(
    paths: Vec<PathBuf>,
    dedup_mode: DedupMode,
    mut registry: DedupRegistry,
    tracker: Option<&ImportProgressTracker>,
    pause_threshold_bytes: u64,
) -> BatchImportOutcome {
    if let Some(t) = tracker {
        t.set_phase("Потоковый импорт...", 0);
        t.total_bytes.store(0, Ordering::Relaxed);
        t.set_scanning_active(true);
    }

    let threshold = pause_threshold_bytes.max(1);
    // Неблокирующий канал лёгких дескрипторов (пути файлов и имена записей архивов):
    // сканер никогда не засыпает в ожидании декодера (нет залипания знаменателя на промежуточных числах вроде `829+`),
    // а чтение тяжёлых байтов изображений выполняется строго внутри рабочих пачек пула `rayon`.
    let (tx, rx) = mpsc::channel::<StreamWorkUnit>();

    let skipped_by_limit = AtomicUsize::new(0);
    let final_cap_limit = Mutex::new(None::<usize>);
    let scanner_failed = AtomicUsize::new(0);
    let was_cancelled_on_pause = AtomicBool::new(false);

    let mut decoded_seq_results: Vec<(usize, PreparedCanvasAsset)> = Vec::new();
    let mut failed_count = 0usize;

    std::thread::scope(|scope| {
        let tx_scan = tx;
        let cap_ref = &final_cap_limit;
        let skip_lim_ref = &skipped_by_limit;
        let scan_fail_ref = &scanner_failed;
        let cancel_pause_ref = &was_cancelled_on_pause;

        // Поток А: сверхбыстрый неблокирующий сканер папок (`DirEntry::metadata` без лишних системных вызовов)
        // и оглавлений архивов — мгновенно доводит знаменатель и объём в МБ/ГБ до реального итога,
        // одновременно с первой миллисекунды отдавая найденные пути пулу декодеров.
        scope.spawn(move || {
            let mut next_seq = 0usize;
            let mut admitted_count = 0usize;
            let mut admitted_bytes = 0u64;
            let mut total_bytes_seen = 0u64;
            let mut pause_triggered = false;
            let mut deferred: Vec<DeferredImageItem> = Vec::new();
            let mut receiver_alive = true;

            for root_path in paths {
                if !receiver_alive || tracker.map_or(false, |t| t.is_cancelled()) {
                    break;
                }

                walk_importable_targets_streaming(&root_path, tracker, &mut |target| {
                    if !receiver_alive || tracker.map_or(false, |t| t.is_cancelled()) {
                        return false;
                    }

                    match target {
                        DiscoveredImportTarget::ImageFile { path, size_bytes } => {
                            let seq = next_seq;
                            next_seq += 1;
                            total_bytes_seen = total_bytes_seen.saturating_add(size_bytes);
                            if let Some(t) = tracker {
                                t.add_discovered(1, size_bytes);
                            }

                            let can_admit = !pause_triggered
                                && (admitted_count == 0
                                    || admitted_bytes.saturating_add(size_bytes) <= threshold);
                            if can_admit {
                                admitted_count += 1;
                                admitted_bytes = admitted_bytes.saturating_add(size_bytes);
                                if tx_scan
                                    .send(StreamWorkUnit::DiskFile { seq, path })
                                    .is_err()
                                {
                                    receiver_alive = false;
                                    return false;
                                }
                            } else {
                                pause_triggered = true;
                                deferred.push(DeferredImageItem::DiskFile {
                                    seq,
                                    path,
                                    size_bytes,
                                });
                            }
                        }

                        DiscoveredImportTarget::ArchiveFile { path: archive_target } => {
                            match list_archive_images_with_sizes(&archive_target) {
                                Ok(metas) => {
                                    let mut admit_for_archive: Vec<(usize, String)> =
                                        Vec::with_capacity(metas.len());
                                    let mut batch_files_delta = 0usize;
                                    let mut batch_bytes_delta = 0u64;

                                    for meta in metas {
                                        if tracker.map_or(false, |t| t.is_cancelled()) {
                                            break;
                                        }
                                        let seq = next_seq;
                                        next_seq += 1;
                                        let sz = meta.size_bytes;
                                        total_bytes_seen = total_bytes_seen.saturating_add(sz);
                                        batch_files_delta += 1;
                                        batch_bytes_delta = batch_bytes_delta.saturating_add(sz);

                                        // Никогда не выбрасываем архив целиком: если превысили порог,
                                        // уже поместившиеся записи архива идут в работу, а хвост ждёт решения в `deferred`.
                                        let can_admit = !pause_triggered
                                            && (admitted_count == 0
                                                || admitted_bytes.saturating_add(sz) <= threshold);
                                        if can_admit {
                                            admitted_count += 1;
                                            admitted_bytes = admitted_bytes.saturating_add(sz);
                                            admit_for_archive.push((seq, meta.entry));
                                        } else {
                                            pause_triggered = true;
                                            deferred.push(DeferredImageItem::ArchiveEntry {
                                                seq,
                                                archive: archive_target.clone(),
                                                entry: meta.entry,
                                                size_bytes: sz,
                                            });
                                        }
                                    }

                                    if batch_files_delta > 0 {
                                        if let Some(t) = tracker {
                                            t.add_discovered(batch_files_delta, batch_bytes_delta);
                                        }
                                    }

                                    if !admit_for_archive.is_empty()
                                        && !tracker.map_or(false, |t| t.is_cancelled())
                                    {
                                        if tx_scan
                                            .send(StreamWorkUnit::ArchiveEntries {
                                                archive: archive_target,
                                                entries: admit_for_archive,
                                            })
                                            .is_err()
                                        {
                                            receiver_alive = false;
                                            return false;
                                        }
                                    }
                                }
                                Err(_) => {
                                    scan_fail_ref.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }

                        DiscoveredImportTarget::PurFile { path: pur_target } => {
                            match std::fs::read(&pur_target) {
                                Ok(raw_pur) => {
                                    let carved = carve_embedded_images_from_pur(&raw_pur);
                                    drop(raw_pur);
                                    if carved.is_empty() {
                                        scan_fail_ref.fetch_add(1, Ordering::Relaxed);
                                    } else {
                                        let stem = pur_target
                                            .file_stem()
                                            .and_then(|s| s.to_str())
                                            .unwrap_or("pur")
                                            .to_string();
                                        for (blob_idx, (ext, img_bytes)) in
                                            carved.into_iter().enumerate()
                                        {
                                            if tracker.map_or(false, |t| t.is_cancelled()) {
                                                break;
                                            }
                                            let seq = next_seq;
                                            next_seq += 1;
                                            let sz = img_bytes.len() as u64;
                                            total_bytes_seen = total_bytes_seen.saturating_add(sz);
                                            if let Some(t) = tracker {
                                                t.add_discovered(1, sz);
                                            }

                                            let can_admit = !pause_triggered
                                                && (admitted_count == 0
                                                    || admitted_bytes.saturating_add(sz)
                                                        <= threshold);
                                            if can_admit {
                                                admitted_count += 1;
                                                admitted_bytes =
                                                    admitted_bytes.saturating_add(sz);
                                                if tx_scan
                                                    .send(StreamWorkUnit::PurBlob {
                                                        seq,
                                                        stem: stem.clone(),
                                                        blob_idx,
                                                        ext,
                                                        bytes: img_bytes,
                                                    })
                                                    .is_err()
                                                {
                                                    receiver_alive = false;
                                                    return false;
                                                }
                                            } else {
                                                pause_triggered = true;
                                                deferred.push(DeferredImageItem::PurBlob {
                                                    seq,
                                                    stem: stem.clone(),
                                                    blob_idx,
                                                    ext,
                                                    bytes: img_bytes,
                                                });
                                            }
                                        }
                                    }
                                }
                                Err(_) => {
                                    scan_fail_ref.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                    }

                    true
                });
            }

            if let Some(t) = tracker {
                t.set_scanning_active(false);
                if next_seq > 0 {
                    t.set_phase_title_only("Декодирование на всех ядрах...");
                }
            }

            // Если общий объём превысил порог (8 ГБ) и есть отложенные картинки — запрашиваем решение у пользователя
            if pause_triggered && !deferred.is_empty() && !tracker.map_or(false, |t| t.is_cancelled())
            {
                let decision = if let Some(t) = tracker {
                    t.set_phase_title_only("Пауза: подтвердите объём загрузки...");
                    t.request_pause_and_wait(ImportPauseInfo {
                        total_files: next_seq,
                        total_bytes: total_bytes_seen,
                        threshold_bytes: threshold,
                        already_admitted: admitted_count,
                        fits_in_threshold_files: admitted_count.max(1),
                    })
                } else {
                    ImportResumeDecision::LoadAll
                };

                match decision {
                    ImportResumeDecision::Cancel => {
                        cancel_pause_ref.store(true, Ordering::Relaxed);
                    }
                    ImportResumeDecision::LoadAll => {
                        if let Some(t) = tracker {
                            t.set_phase_title_only("Декодирование всей подборки...");
                        }
                        flush_deferred_items(deferred, &tx_scan, tracker);
                    }
                    ImportResumeDecision::LimitToThresholdBytes => {
                        let skipped = deferred.len();
                        skip_lim_ref.store(skipped, Ordering::Relaxed);
                        if let Some(t) = tracker {
                            t.set_phase_title_only("Завершение загрузки в пределах лимита...");
                            t.set_total_exact(admitted_count, admitted_bytes);
                        }
                    }
                    ImportResumeDecision::LimitToFirstCount(max_n) => {
                        let target_total = max_n.max(1);
                        if target_total <= admitted_count {
                            let skipped = next_seq.saturating_sub(target_total);
                            skip_lim_ref.store(skipped, Ordering::Relaxed);
                            if let Ok(mut guard) = cap_ref.lock() {
                                *guard = Some(target_total);
                            }
                            if let Some(t) = tracker {
                                t.set_phase_title_only("Завершение загрузки...");
                                t.set_total_exact(admitted_count, admitted_bytes);
                            }
                        } else {
                            let need_more = target_total - admitted_count;
                            let take_count = need_more.min(deferred.len());
                            let skipped = deferred.len().saturating_sub(take_count);
                            skip_lim_ref.store(skipped, Ordering::Relaxed);

                            let extra_bytes: u64 = deferred
                                .iter()
                                .take(take_count)
                                .map(DeferredImageItem::size_bytes)
                                .sum();
                            let to_send: Vec<DeferredImageItem> =
                                deferred.into_iter().take(take_count).collect();
                            if let Some(t) = tracker {
                                t.set_phase_title_only("Декодирование выбранных фото...");
                                t.set_total_exact(
                                    admitted_count + take_count,
                                    admitted_bytes.saturating_add(extra_bytes),
                                );
                            }
                            flush_deferred_items(to_send, &tx_scan, tracker);
                        }
                    }
                }
            }
            // drop(tx_scan) закрывает канал и мягко завершает Поток Б
        });

        // Поток Б (текущий): мгновенно забирает элементы по мере поступления и параллельно декодирует их на всех ядрах CPU
        let mut pending_standalone: Vec<StreamWorkUnit> = Vec::with_capacity(STREAM_DECODE_BATCH_SIZE);

        loop {
            if tracker.map_or(false, |t| t.is_cancelled()) {
                break;
            }
            let first = match rx.recv() {
                Ok(u) => u,
                Err(_) => break,
            };

            let mut archive_units: Vec<(PathBuf, Vec<(usize, String)>)> = Vec::new();
            match first {
                StreamWorkUnit::ArchiveEntries { archive, entries } => {
                    archive_units.push((archive, entries));
                }
                other => pending_standalone.push(other),
            }

            // Неблокирующе добираем до 16 уже готовых элементов без ожидания сканера
            while pending_standalone.len() < STREAM_DECODE_BATCH_SIZE {
                match rx.try_recv() {
                    Ok(StreamWorkUnit::ArchiveEntries { archive, entries }) => {
                        archive_units.push((archive, entries));
                    }
                    Ok(other) => pending_standalone.push(other),
                    Err(_) => break,
                }
            }

            if !pending_standalone.is_empty() {
                let batch = std::mem::take(&mut pending_standalone);
                decode_standalone_batch_parallel(
                    batch,
                    tracker,
                    &mut decoded_seq_results,
                    &mut failed_count,
                );
            }

            for (archive_path, entries) in archive_units {
                if tracker.map_or(false, |t| t.is_cancelled()) {
                    break;
                }
                decode_archive_entries_streaming_parallel(
                    &archive_path,
                    entries,
                    tracker,
                    &mut decoded_seq_results,
                    &mut failed_count,
                );
            }
        }
    });

    if tracker.map_or(false, |t| t.is_cancelled()) || was_cancelled_on_pause.load(Ordering::Relaxed)
    {
        return BatchImportOutcome {
            assets: Vec::new(),
            skipped_duplicates: 0,
            skipped_by_limit: 0,
            failed_count: 0,
            registry,
        };
    }

    // Восстанавливаем естественный порядок Проводника/архивов и выполняем детерминированную фильтрацию дублей
    decoded_seq_results.sort_by_key(|(seq, _)| *seq);

    let cap_opt = final_cap_limit.lock().ok().and_then(|g| *g);
    let mut assets = Vec::with_capacity(decoded_seq_results.len());
    let mut skipped_duplicates = 0usize;

    for (_seq, prepared) in decoded_seq_results {
        if let Some(cap) = cap_opt {
            if assets.len() >= cap {
                break;
            }
        }
        if !registry.accept_fingerprint(dedup_mode, prepared.dedup_fp) {
            skipped_duplicates += 1;
            continue;
        }
        assets.push(prepared);
    }

    BatchImportOutcome {
        assets,
        skipped_duplicates,
        skipped_by_limit: skipped_by_limit.load(Ordering::Relaxed),
        failed_count: failed_count + scanner_failed.load(Ordering::Relaxed),
        registry,
    }
}

/// Отправляет отложенные отдельные картинки в рабочий канал, объединяя подряд идущие записи одного архива
/// в один эффективный потоковый проход `ArchiveEntries`.
fn flush_deferred_items(
    items: Vec<DeferredImageItem>,
    tx: &mpsc::Sender<StreamWorkUnit>,
    tracker: Option<&ImportProgressTracker>,
) {
    let mut active_archive: Option<(PathBuf, Vec<(usize, String)>)> = None;

    let flush_archive = |slot: &mut Option<(PathBuf, Vec<(usize, String)>)>| -> bool {
        if let Some((archive, entries)) = slot.take() {
            if !entries.is_empty() {
                return tx
                    .send(StreamWorkUnit::ArchiveEntries { archive, entries })
                    .is_ok();
            }
        }
        true
    };

    for item in items {
        if tracker.map_or(false, |t| t.is_cancelled()) {
            break;
        }
        match item {
            DeferredImageItem::ArchiveEntry {
                seq,
                archive,
                entry,
                ..
            } => {
                let same_archive = active_archive
                    .as_ref()
                    .map_or(false, |(p, _)| p == &archive);
                if same_archive {
                    if let Some((_, ref mut list)) = active_archive {
                        list.push((seq, entry));
                    }
                } else {
                    if !flush_archive(&mut active_archive) {
                        break;
                    }
                    active_archive = Some((archive, vec![(seq, entry)]));
                }
            }
            DeferredImageItem::DiskFile { seq, path, .. } => {
                if !flush_archive(&mut active_archive) {
                    break;
                }
                if tx.send(StreamWorkUnit::DiskFile { seq, path }).is_err() {
                    break;
                }
            }
            DeferredImageItem::PurBlob {
                seq,
                stem,
                blob_idx,
                ext,
                bytes,
            } => {
                if !flush_archive(&mut active_archive) {
                    break;
                }
                if tx
                    .send(StreamWorkUnit::PurBlob {
                        seq,
                        stem,
                        blob_idx,
                        ext,
                        bytes,
                    })
                    .is_err()
                {
                    break;
                }
            }
        }
    }

    let _ = flush_archive(&mut active_archive);
}

fn decode_raw_bytes_to_prepared(
    source: MediaSource,
    bytes: &[u8],
) -> anyhow::Result<PreparedCanvasAsset> {
    let ext = source.extension_lower();
    let (orig_dims, scaled_bmp) = decode_for_canvas_lod(&ext, bytes)?;
    let lod = Arc::new(build_lod_pyramid(&scaled_bmp));
    let exact_hash = Some(compute_blake3(bytes));
    let visual_phash = if lod.thumb_bmp.width > 0 && lod.thumb_bmp.height > 0 {
        Some(compute_dct_phash(
            &lod.thumb_bmp.rgba,
            lod.thumb_bmp.width,
            lod.thumb_bmp.height,
        ))
    } else {
        None
    };
    Ok(PreparedCanvasAsset {
        source,
        original_dims: orig_dims,
        file_size_bytes: bytes.len() as u64,
        lod,
        dedup_fp: DedupFingerprint {
            exact_hash,
            visual_phash,
        },
    })
}

fn decode_standalone_batch_parallel(
    batch: Vec<StreamWorkUnit>,
    tracker: Option<&ImportProgressTracker>,
    out_results: &mut Vec<(usize, PreparedCanvasAsset)>,
    failed_count: &mut usize,
) {
    let results: Vec<Option<Result<(usize, PreparedCanvasAsset), ()>>> = batch
        .into_par_iter()
        .map(|unit| {
            if tracker.map_or(false, |t| t.is_cancelled()) {
                return None;
            }
            let res = match unit {
                StreamWorkUnit::DiskFile { seq, path } => match std::fs::read(&path) {
                    Ok(bytes) => {
                        let src = MediaSource::DiskFile(path);
                        decode_raw_bytes_to_prepared(src, &bytes)
                            .map(|p| (seq, p))
                            .map_err(|_| ())
                    }
                    Err(_) => Err(()),
                },
                StreamWorkUnit::PurBlob {
                    seq,
                    stem,
                    blob_idx,
                    ext,
                    bytes,
                } => {
                    let label = format!("{}_{:03}.{}", stem, blob_idx + 1, ext);
                    let probe = decode_raw_bytes_to_prepared(
                        MediaSource::Embedded {
                            id: 0,
                            label: label.clone(),
                            ext: ext.to_string(),
                        },
                        &bytes,
                    );
                    match probe {
                        Ok(mut prepared) => {
                            prepared.source =
                                register_embedded_asset(label, ext.to_string(), bytes);
                            Ok((seq, prepared))
                        }
                        Err(_) => Err(()),
                    }
                }
                StreamWorkUnit::ArchiveEntries { .. } => Err(()),
            };
            if let Some(t) = tracker {
                t.inc();
            }
            Some(res)
        })
        .collect();

    for item in results.into_iter().flatten() {
        match item {
            Ok(pair) => out_results.push(pair),
            Err(()) => *failed_count += 1,
        }
    }
}

fn decode_archive_entries_streaming_parallel(
    archive_path: &Path,
    entries: Vec<(usize, String)>,
    tracker: Option<&ImportProgressTracker>,
    out_results: &mut Vec<(usize, PreparedCanvasAsset)>,
    failed_count: &mut usize,
) {
    let mut seq_by_entry: HashMap<String, usize> = HashMap::with_capacity(entries.len());
    let mut allowed: HashSet<String> = HashSet::with_capacity(entries.len());
    for (seq, name) in entries {
        seq_by_entry.insert(name.clone(), seq);
        allowed.insert(name);
    }
    let expected_total = allowed.len();
    let mut streamed_seen = 0usize;

    let mut chunk_buf: Vec<(usize, MediaSource, Arc<Vec<u8>>)> =
        Vec::with_capacity(STREAM_DECODE_BATCH_SIZE);

    let flush_chunk = |buf: &mut Vec<(usize, MediaSource, Arc<Vec<u8>>)>,
                       out: &mut Vec<(usize, PreparedCanvasAsset)>,
                       fails: &mut usize| {
        if buf.is_empty() {
            return;
        }
        let drained = std::mem::take(buf);
        let decoded: Vec<Option<Result<(usize, PreparedCanvasAsset), ()>>> = drained
            .into_par_iter()
            .map(|(seq, src, bytes_arc)| {
                if tracker.map_or(false, |t| t.is_cancelled()) {
                    return None;
                }
                let res = decode_raw_bytes_to_prepared(src, &bytes_arc)
                    .map(|p| (seq, p))
                    .map_err(|_| ());
                if let Some(t) = tracker {
                    t.inc();
                }
                Some(res)
            })
            .collect();

        for r in decoded.into_iter().flatten() {
            match r {
                Ok(pair) => out.push(pair),
                Err(()) => *fails += 1,
            }
        }
    };

    let res = stream_archive_selected_images(archive_path, Some(&allowed), |source, bytes_arc| {
        if tracker.map_or(false, |t| t.is_cancelled()) {
            return false;
        }
        let seq = match &source {
            MediaSource::ArchiveEntry { entry, .. } => {
                seq_by_entry.get(entry).copied().unwrap_or(usize::MAX)
            }
            _ => usize::MAX,
        };
        streamed_seen += 1;
        chunk_buf.push((seq, source, bytes_arc));
        if chunk_buf.len() >= STREAM_DECODE_BATCH_SIZE {
            flush_chunk(&mut chunk_buf, out_results, failed_count);
        }
        true
    });

    flush_chunk(&mut chunk_buf, out_results, failed_count);

    if res.is_err() {
        let missing = expected_total.saturating_sub(streamed_seen);
        *failed_count += missing.max(1);
        if let Some(t) = tracker {
            for _ in 0..missing {
                t.inc();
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

    let exact_hash = compute_blake3(&bytes);
    if !registry.accept_fingerprint(
        dedup_mode,
        DedupFingerprint {
            exact_hash: Some(exact_hash),
            visual_phash: None,
        },
    ) {
        return (None, true, registry);
    }

    let ext = source.extension_lower();
    let Ok((orig_dims, scaled_bmp)) = decode_for_canvas_lod(&ext, &bytes) else {
        return (None, false, registry);
    };

    let lod = Arc::new(build_lod_pyramid(&scaled_bmp));
    let visual_phash = if lod.thumb_bmp.width > 0 && lod.thumb_bmp.height > 0 {
        Some(compute_dct_phash(
            &lod.thumb_bmp.rgba,
            lod.thumb_bmp.width,
            lod.thumb_bmp.height,
        ))
    } else {
        None
    };

    if !registry.accept_fingerprint(
        dedup_mode,
        DedupFingerprint {
            exact_hash: None,
            visual_phash,
        },
    ) {
        return (None, true, registry);
    }

    let asset = PreparedCanvasAsset {
        source,
        original_dims: orig_dims,
        file_size_bytes: bytes.len() as u64,
        lod,
        dedup_fp: DedupFingerprint {
            exact_hash: Some(exact_hash),
            visual_phash,
        },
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

    let exact_hash = compute_blake3(&rgba);
    let visual_phash = if width > 0 && height > 0 {
        Some(compute_dct_phash(&rgba, width, height))
    } else {
        None
    };
    let fp = DedupFingerprint {
        exact_hash: Some(exact_hash),
        visual_phash,
    };
    if !registry.accept_fingerprint(dedup_mode, fp) {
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
        dedup_fp: fp,
    };

    Ok((Some(asset), false, registry))
}

/// Результат фоновой догрузки уровня детализации для карточки холста.
#[derive(Debug, Clone)]
pub enum LodUpgradeOutput {
    /// Готовая компактная микро-пирамида (`64 px` + `avg_rgb`) для сверхбыстрого обзорного прохода.
    InitialMicro64 {
        lod: Arc<LodPyramid>,
        orig_dims: (u32, u32),
    },
    /// Готовая базовая пирамида (`64 px` + `avg_rgb` + `256 px`) для ленивой серой карточки.
    InitialLod {
        lod: Arc<LodPyramid>,
        orig_dims: (u32, u32),
    },
    /// Готовая GPU-текстура для ступеней `256 px`, `1024 px`, трансформированного `1024 px` или оригинала `1:1`.
    Texture(Handle),
}

/// Подгружает по требованию базовую пирамиду `InitialMicro64` / `InitialLod` либо текстуру `Thumb256` / `Preview1024` / `FullRes`
/// строго для видимых (или ближайших в очереди) карточек.
pub fn decode_lod_upgrade_blocking(req: LodUpgradeRequest) -> anyhow::Result<LodUpgradeOutput> {
    let bytes = req.source.read_bytes()?;
    let ext = req.source.extension_lower();
    match req.target {
        LodUpgradeTarget::InitialMicro64 => {
            let (orig_dims, bmp) = decode_for_canvas_lod_max(&ext, &bytes, 64)?;
            let lod = Arc::new(build_lod_pyramid(&bmp));
            Ok(LodUpgradeOutput::InitialMicro64 { lod, orig_dims })
        }
        LodUpgradeTarget::InitialLod => {
            let (orig_dims, bmp) = decode_for_canvas_lod(&ext, &bytes)?;
            let lod = Arc::new(build_lod_pyramid(&bmp));
            Ok(LodUpgradeOutput::InitialLod { lod, orig_dims })
        }
        LodUpgradeTarget::Thumb256 => {
            let (_, bmp) = decode_for_canvas_lod_max(&ext, &bytes, 256)?;
            Ok(LodUpgradeOutput::Texture(bmp.into_handle()))
        }
        LodUpgradeTarget::Preview1024 => {
            let (_, bmp) = decode_for_canvas_lod_max(&ext, &bytes, 1024)?;
            Ok(LodUpgradeOutput::Texture(bmp.into_handle()))
        }
        LodUpgradeTarget::TransformedPreview1024 => {
            let (_, bmp) = decode_for_canvas_lod_max(&ext, &bytes, 1024)?;
            let transformed = apply_nondestructive_transform(
                &bmp,
                req.crop_uv,
                req.flip_x,
                req.flip_y,
                req.rotation_deg,
            );
            Ok(LodUpgradeOutput::Texture(transformed.into_handle()))
        }
        LodUpgradeTarget::FullRes => {
            let bmp = decode_static_image(&ext, &bytes)?;
            Ok(LodUpgradeOutput::Texture(bmp.into_handle()))
        }
    }
}

/// Параллельно декодирует пачку серых заглушек в микро-превью `<= 64 px` + `avg_rgb` на всех ядрах CPU (`rayon`).
/// Позволяет заполнять тысячи карточек на обзоре в 5–10× быстрее и перепекать задетые обзорные тайлы одним проходом.
pub fn decode_micro64_batch_blocking(
    reqs: Vec<LodUpgradeRequest>,
) -> Vec<(CanvasItemId, Result<(Arc<LodPyramid>, (u32, u32)), String>)> {
    reqs.into_par_iter()
        .map(|req| {
            let item_id = req.item_id;
            let res = (|| -> anyhow::Result<(Arc<LodPyramid>, (u32, u32))> {
                let bytes = req.source.read_bytes()?;
                let ext = req.source.extension_lower();
                let (orig_dims, bmp) = decode_for_canvas_lod_max(&ext, &bytes, 64)?;
                let lod = Arc::new(build_lod_pyramid(&bmp));
                Ok((lod, orig_dims))
            })()
            .map_err(|e| e.to_string());
            (item_id, res)
        })
        .collect()
}

/// Найденный при потоковом обходе объект импорта (с уже известным размером файла из `DirEntry::metadata` без повторного открытия).
enum DiscoveredImportTarget {
    ImageFile { path: PathBuf, size_bytes: u64 },
    ArchiveFile { path: PathBuf },
    PurFile { path: PathBuf },
}

fn classify_importable_file(path: PathBuf, known_size: Option<u64>) -> Option<DiscoveredImportTarget> {
    if is_supported_archive_path(&path) {
        Some(DiscoveredImportTarget::ArchiveFile { path })
    } else if detect_project_kind(&path) == Some(ProjectFileKind::PureRefPur) {
        Some(DiscoveredImportTarget::PurFile { path })
    } else if is_supported_image_path(&path) {
        let size_bytes = known_size
            .unwrap_or_else(|| std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0));
        Some(DiscoveredImportTarget::ImageFile { path, size_bytes })
    } else {
        None
    }
}

/// Потоково обходит файлы, папки и подпапки в естественном порядке Проводника Windows:
/// на Windows берёт размер каждого файла прямо из кэша `DirEntry::metadata()` (`FindNextFileW`) без лишних `CreateFileW`
/// и сразу отдаёт каждую папку в `on_target`, чтобы декодер стартовал на 1-й миллисекунде, а знаменатель мгновенно добегал до конца.
fn walk_importable_targets_streaming<F>(
    path: &Path,
    tracker: Option<&ImportProgressTracker>,
    on_target: &mut F,
) -> bool
where
    F: FnMut(DiscoveredImportTarget) -> bool,
{
    if tracker.map_or(false, |t| t.is_cancelled()) {
        return false;
    }

    if path.is_file() {
        if let Some(item) = classify_importable_file(path.to_path_buf(), None) {
            return on_target(item);
        }
        return true;
    }

    if !path.is_dir() {
        return true;
    }

    let Ok(entries) = std::fs::read_dir(path) else {
        return true;
    };

    let mut files: Vec<(PathBuf, Option<u64>)> = Vec::new();
    let mut subdirs: Vec<PathBuf> = Vec::new();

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
                let sz = std::fs::metadata(&child).ok().map(|m| m.len());
                files.push((child, sz));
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
            let sz = entry.metadata().ok().map(|m| m.len());
            files.push((child, sz));
        }
    }

    files.sort_by(|(a, _), (b, _)| {
        let na = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let nb = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
        natural_filename_cmp(na, nb)
    });
    subdirs.sort_by(|a, b| {
        let na = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let nb = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
        natural_filename_cmp(na, nb)
    });

    for (file_path, known_sz) in files {
        if let Some(target) = classify_importable_file(file_path, known_sz) {
            if !on_target(target) {
                return false;
            }
        }
    }

    for sub in subdirs {
        if !walk_importable_targets_streaming(&sub, tracker, on_target) {
            return false;
        }
    }

    true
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
    use std::io::Write;
    use std::time::Duration;

    fn make_test_png(val: u8) -> Vec<u8> {
        let rgba = vec![val; 16 * 16 * 4];
        let mut buf = Vec::new();
        PngEncoder::new(&mut buf)
            .write_image(&rgba, 16, 16, ColorType::Rgba8.into())
            .unwrap();
        buf
    }

    #[test]
    fn test_parallel_recursive_folder_import_with_progress_and_dedup() {
        let base = std::env::temp_dir().join("refloupe_importer_recursive_test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub_a")).unwrap();
        std::fs::create_dir_all(base.join("sub_b").join("nested")).unwrap();

        let png1 = make_test_png(120);
        let png2 = make_test_png(210);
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
        assert_eq!(outcome.skipped_by_limit, 0);
        assert_eq!(outcome.failed_count, 0);
        let snap = tracker.detailed_snapshot();
        assert_eq!(snap.total, 3);
        assert_eq!(snap.processed, 3);
        assert!(!snap.scanning_active);
        assert!(snap.total_bytes >= (png1.len() * 2 + png2.len()) as u64);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_streaming_import_auto_pause_slices_archive_by_image_not_whole_container() {
        let base = std::env::temp_dir().join("refloupe_importer_pause_archive_test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let zip_path = base.join("pack.zip");
        let png_a = make_test_png(40);
        let png_b = make_test_png(80);
        let png_c = make_test_png(120);
        let png_d = make_test_png(160);
        let single_len = png_a.len() as u64;

        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            for (name, data) in [
                ("01.png", &png_a),
                ("02.png", &png_b),
                ("03.png", &png_c),
                ("04.png", &png_d),
            ] {
                writer.start_file(name, opts).unwrap();
                writer.write_all(data).unwrap();
            }
            writer.finish().unwrap();
        }

        // Порог ровно на 2 картинки внутри архива: архив НЕ должен отлететь целиком — первые 2 картинки обязаны загрузиться!
        let threshold_bytes = single_len * 2 + 16;
        let tracker = ImportProgressTracker::new("Тест паузы архива");
        let tracker_ui = Arc::clone(&tracker);

        let ui_handle = std::thread::spawn(move || {
            for _ in 0..200 {
                let snap = tracker_ui.detailed_snapshot();
                if let Some(info) = snap.paused_scope {
                    assert_eq!(info.total_files, 4);
                    assert_eq!(info.fits_in_threshold_files, 2);
                    tracker_ui.resolve_pause(ImportResumeDecision::LimitToThresholdBytes);
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        });

        let outcome = import_paths_to_canvas_with_options_blocking(
            vec![zip_path.clone()],
            DedupMode::Off,
            DedupRegistry::new(),
            Some(&tracker),
            threshold_bytes,
        );

        assert!(ui_handle.join().unwrap());
        assert_eq!(outcome.assets.len(), 2);
        assert_eq!(outcome.skipped_by_limit, 2);
        assert_eq!(outcome.assets[0].source.display_name(), "01.png");
        assert_eq!(outcome.assets[1].source.display_name(), "02.png");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_streaming_import_pause_cancel_wakes_immediately() {
        let base = std::env::temp_dir().join("refloupe_importer_pause_cancel_test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let p1 = make_test_png(30);
        let p2 = make_test_png(90);
        let p3 = make_test_png(150);
        std::fs::write(base.join("1.png"), &p1).unwrap();
        std::fs::write(base.join("2.png"), &p2).unwrap();
        std::fs::write(base.join("3.png"), &p3).unwrap();

        let tracker = ImportProgressTracker::new("Тест отмены на паузе");
        let tracker_ui = Arc::clone(&tracker);
        let ui_handle = std::thread::spawn(move || {
            for _ in 0..200 {
                if tracker_ui.detailed_snapshot().paused_scope.is_some() {
                    tracker_ui.cancel();
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        });

        let outcome = import_paths_to_canvas_with_options_blocking(
            vec![base.clone()],
            DedupMode::Off,
            DedupRegistry::new(),
            Some(&tracker),
            1, // Сработает после 1-го файла
        );

        assert!(ui_handle.join().unwrap());
        assert!(outcome.assets.is_empty());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_unbounded_scanner_discovers_hundreds_of_items_beyond_old_64_cap() {
        let base = std::env::temp_dir().join("refloupe_importer_no_829_stall_test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("batch_dir")).unwrap();

        let png = make_test_png(140);
        // Создаём ZIP на 80 записей + 120 отдельных файлов в подпапке (итого 200 > старого лимита канала 64)
        let zip_path = base.join("00_bundle.zip");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            for idx in 0..80 {
                writer
                    .start_file(format!("img_{:03}.png", idx + 1), opts)
                    .unwrap();
                writer.write_all(&png).unwrap();
            }
            writer.finish().unwrap();
        }
        for idx in 0..120 {
            std::fs::write(
                base.join("batch_dir").join(format!("disk_{:03}.png", idx + 1)),
                &png,
            )
            .unwrap();
        }

        let tracker = ImportProgressTracker::new("Тест крупной очереди");
        let outcome = import_paths_to_canvas_with_progress_blocking(
            vec![base.clone()],
            DedupMode::Off,
            DedupRegistry::new(),
            Some(&tracker),
        );

        assert_eq!(outcome.assets.len(), 200);
        let snap = tracker.detailed_snapshot();
        assert_eq!(snap.total, 200);
        assert_eq!(snap.processed, 200);
        assert!(!snap.scanning_active);

        let _ = std::fs::remove_dir_all(&base);
    }
}
