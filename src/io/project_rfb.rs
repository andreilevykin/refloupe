#![allow(dead_code)]

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use glam::Vec2;
use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder};
use rayon::prelude::*;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::canvas::annotations::{
    AnnotationColor, AnnotationId, AnnotationItem, AnnotationKind, ArrowEndpoint, AttachTarget,
    ShapeKind, StrokeThickness,
};
use crate::canvas::importer::ImportProgressTracker;
use crate::canvas::item::{CanvasItem, CanvasItemId};
use crate::io::dedup::{compute_blake3, compute_dct_phash, DedupFingerprint, DedupMode, DedupRegistry};
use crate::io::formats::{
    build_lod_pyramid, build_missing_placeholder_bitmap, decode_for_canvas_lod,
    decode_static_image, LodPyramid, RgbaBitmap,
};
use crate::io::source::{register_embedded_asset, MediaSource};

/// Режим хранения графики внутри проекта `.rfb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ProjectStorageMode {
    /// Автономный проект: все изображения физически упакованы внутрь одного файла `.rfb`.
    #[default]
    EmbedAll,
    /// Лёгкий файл проекта: хранит внешние ссылки на файлы и архивы на диске + лёгкие резервные мини-превью `preview_blob`.
    LinkExternal,
}

/// Полное загруженное состояние сцены (из `.rfb`, авточерновика `recovery.rfb` или `.pur`).
#[derive(Debug, Clone)]
pub struct LoadedProjectScene {
    pub project_path: Option<PathBuf>,
    pub storage_mode: ProjectStorageMode,
    pub items: Vec<CanvasItem>,
    pub annotations: Vec<AnnotationItem>,
    pub camera_offset: Vec2,
    pub camera_zoom: f32,
    pub dedup_mode: DedupMode,
    pub dedup_registry: DedupRegistry,
    pub magnetic_snap_enabled: bool,
    pub status_summary: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct SceneMetaJson {
    format_version: u32,
    storage_mode: ProjectStorageMode,
    camera_offset: [f32; 2],
    camera_zoom: f32,
    dedup_mode: String,
    magnetic_snap_enabled: bool,
    saved_at_unix: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct AnnotationDto {
    id: AnnotationId,
    z_index: i64,
    color: String,
    thickness: String,
    kind: AnnotationKindDto,
}

#[derive(Debug, Serialize, Deserialize)]
enum AttachTargetDto {
    Image(CanvasItemId),
    Annotation(AnnotationId),
}

#[derive(Debug, Serialize, Deserialize)]
enum ArrowEndpointDto {
    Free([f32; 2]),
    Attached {
        target: AttachTargetDto,
        fallback: [f32; 2],
    },
}

#[derive(Debug, Serialize, Deserialize)]
enum AnnotationKindDto {
    StickyNote {
        pos: [f32; 2],
        size: [f32; 2],
        text: String,
        #[serde(default = "default_sticky_dto_font_size")]
        font_size: f32,
        #[serde(default = "default_sticky_dto_min_height")]
        min_height: f32,
    },
    PlainText {
        pos: [f32; 2],
        size: [f32; 2],
        text: String,
        font_size: f32,
    },
    SmartArrow {
        start: ArrowEndpointDto,
        end: ArrowEndpointDto,
    },
    Shape {
        shape: String,
        pos: [f32; 2],
        size: [f32; 2],
    },
    Freehand {
        points: Vec<[f32; 2]>,
    },
}

/// Путь к фоновому авточерновику аварийного восстановления: `%LOCALAPPDATA%\RefLoupe\recovery.rfb`.
fn default_sticky_dto_font_size() -> f32 {
    crate::canvas::annotations::DEFAULT_STICKY_FONT_SIZE
}

fn default_sticky_dto_min_height() -> f32 {
    crate::canvas::annotations::DEFAULT_STICKY_SIZE.y
}

pub fn recovery_draft_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("RefLoupe");
    let _ = std::fs::create_dir_all(&base);
    base.join("recovery.rfb")
}

pub fn has_recovery_draft() -> bool {
    let p = recovery_draft_path();
    std::fs::metadata(&p)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

pub fn clear_recovery_draft() {
    let p = recovery_draft_path();
    if p.exists() {
        let _ = std::fs::remove_file(p);
    }
}

/// Быстро сохраняет фоновый авточерновик восстановления (в режиме ссылок + лёгких резервных превью).
pub fn save_recovery_draft_blocking(
    items: Vec<CanvasItem>,
    annotations: Vec<AnnotationItem>,
    camera_offset: Vec2,
    camera_zoom: f32,
    dedup_mode: DedupMode,
    magnetic_snap_enabled: bool,
) -> anyhow::Result<()> {
    if items.is_empty() && annotations.is_empty() {
        clear_recovery_draft();
        return Ok(());
    }
    let path = recovery_draft_path();
    save_rfb_project_blocking(
        &path,
        ProjectStorageMode::LinkExternal,
        items,
        annotations,
        camera_offset,
        camera_zoom,
        dedup_mode,
        magnetic_snap_enabled,
        false,
    )?;
    Ok(())
}

/// Атомарно сохраняет сцену холста и весь слой пометок в единый SQLite-файл `.rfb`
/// с защитой от потери карточек, чьи внешние исходники временно недоступны.
#[allow(clippy::too_many_arguments)]
pub fn save_rfb_project_blocking(
    dest_path: &Path,
    storage_mode: ProjectStorageMode,
    items: Vec<CanvasItem>,
    annotations: Vec<AnnotationItem>,
    camera_offset: Vec2,
    camera_zoom: f32,
    dedup_mode: DedupMode,
    magnetic_snap_enabled: bool,
    clear_draft_on_success: bool,
) -> anyhow::Result<u64> {
    crate::io::atomic_write::ensure_not_in_sources(items.iter().map(|i| &i.source), dest_path)?;
    let tmp_guard = crate::io::atomic_write::TempSiblingPath::for_target(dest_path)?;

    {
        let mut conn = Connection::open(tmp_guard.path())?;
        conn.execute_batch(
            "PRAGMA journal_mode = OFF;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE project_meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE assets (
                 asset_key TEXT PRIMARY KEY,
                 source_kind TEXT NOT NULL,
                 primary_path TEXT NOT NULL,
                 secondary_entry TEXT NOT NULL,
                 display_label TEXT NOT NULL,
                 ext TEXT NOT NULL,
                 orig_w INTEGER NOT NULL,
                 orig_h INTEGER NOT NULL,
                 raw_size INTEGER NOT NULL,
                 compression TEXT NOT NULL,
                 blob_data BLOB,
                 preview_blob BLOB
             );
             CREATE TABLE canvas_items (
                 id INTEGER PRIMARY KEY,
                 asset_key TEXT NOT NULL,
                 pos_x REAL NOT NULL,
                 pos_y REAL NOT NULL,
                 size_w REAL NOT NULL,
                 size_h REAL NOT NULL,
                 uncropped_w REAL NOT NULL,
                 uncropped_h REAL NOT NULL,
                 z_index INTEGER NOT NULL,
                 rotation_deg REAL NOT NULL,
                 flip_x INTEGER NOT NULL,
                 flip_y INTEGER NOT NULL,
                 crop_u0 REAL NOT NULL,
                 crop_v0 REAL NOT NULL,
                 crop_u1 REAL NOT NULL,
                 crop_v1 REAL NOT NULL
             );
             CREATE TABLE annotations (
                 id INTEGER PRIMARY KEY,
                 z_index INTEGER NOT NULL,
                 payload_json TEXT NOT NULL
             );",
        )?;

        let tx = conn.transaction()?;

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let meta = SceneMetaJson {
            format_version: 2,
            storage_mode,
            camera_offset: [camera_offset.x, camera_offset.y],
            camera_zoom,
            dedup_mode: encode_dedup_mode(dedup_mode).to_string(),
            magnetic_snap_enabled,
            saved_at_unix: now_unix,
        };
        tx.execute(
            "INSERT INTO project_meta (key, value) VALUES ('scene_meta', ?1)",
            params![serde_json::to_string(&meta)?],
        )?;

        let mut registered_assets: HashMap<String, bool> = HashMap::new();

        for item in &items {
            let prepared = serialize_item_asset(item, storage_mode)?;
            let asset_key = prepared.asset_key.clone();

            if !registered_assets.contains_key(&asset_key) {
                tx.execute(
                    "INSERT INTO assets (
                        asset_key, source_kind, primary_path, secondary_entry,
                        display_label, ext, orig_w, orig_h, raw_size, compression, blob_data, preview_blob
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    params![
                        asset_key,
                        prepared.source_kind,
                        prepared.primary_path,
                        prepared.secondary_entry,
                        prepared.display_label,
                        prepared.ext,
                        item.original_dims.0,
                        item.original_dims.1,
                        prepared.raw_size as i64,
                        prepared.compression,
                        prepared.blob_data,
                        prepared.preview_blob,
                    ],
                )?;
                registered_assets.insert(asset_key.clone(), true);
            }

            tx.execute(
                "INSERT INTO canvas_items (
                    id, asset_key, pos_x, pos_y, size_w, size_h, uncropped_w, uncropped_h,
                    z_index, rotation_deg, flip_x, flip_y, crop_u0, crop_v0, crop_u1, crop_v1
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    item.id as i64,
                    asset_key,
                    item.position.x,
                    item.position.y,
                    item.size.x,
                    item.size.y,
                    item.uncropped_size.x,
                    item.uncropped_size.y,
                    item.z_index,
                    item.rotation_deg,
                    i32::from(item.flip_x),
                    i32::from(item.flip_y),
                    item.crop_uv[0],
                    item.crop_uv[1],
                    item.crop_uv[2],
                    item.crop_uv[3],
                ],
            )?;
        }

        for ann in &annotations {
            let dto = annotation_to_dto(ann);
            let json = serde_json::to_string(&dto)?;
            tx.execute(
                "INSERT INTO annotations (id, z_index, payload_json) VALUES (?1, ?2, ?3)",
                params![ann.id as i64, ann.z_index, json],
            )?;
        }

        tx.commit()?;
    }

    tmp_guard.commit()?;

    if clear_draft_on_success {
        clear_recovery_draft();
    }

    let final_size = std::fs::metadata(dest_path).map(|m| m.len()).unwrap_or(0);
    Ok(final_size)
}

/// Читает проект `.rfb` без внешнего трекера прогресса.
pub fn load_rfb_project_blocking(
    path: &Path,
    is_recovery_draft: bool,
) -> anyhow::Result<LoadedProjectScene> {
    load_rfb_project_with_progress_blocking(path, is_recovery_draft, None)
}

/// Читает проект `.rfb` (или авточерновик `recovery.rfb`) с параллельной сборкой LOD-пирамид
/// и сохранением карточек для временно недоступных внешних файлов (`missing_source = true`).
pub fn load_rfb_project_with_progress_blocking(
    path: &Path,
    is_recovery_draft: bool,
    tracker: Option<&ImportProgressTracker>,
) -> anyhow::Result<LoadedProjectScene> {
    let conn = Connection::open(path)?;

    let meta_str: String = conn.query_row(
        "SELECT value FROM project_meta WHERE key = 'scene_meta'",
        [],
        |row| row.get(0),
    )?;
    let meta: SceneMetaJson = serde_json::from_str(&meta_str)?;
    let dedup_mode = decode_dedup_mode(&meta.dedup_mode);
    let has_preview_col = table_has_column(&conn, "assets", "preview_blob");



    let mut raw_rows: Vec<RawAssetRow> = Vec::new();
    {
        let sql = if has_preview_col {
            "SELECT asset_key, source_kind, primary_path, secondary_entry,
                    display_label, ext, orig_w, orig_h, raw_size, compression, blob_data, preview_blob
             FROM assets"
        } else {
            "SELECT asset_key, source_kind, primary_path, secondary_entry,
                    display_label, ext, orig_w, orig_h, raw_size, compression, blob_data
             FROM assets"
        };

        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |row| {
            let preview_opt = if has_preview_col {
                row.get::<_, Option<Vec<u8>>>(11)?
            } else {
                None
            };
            Ok(RawAssetRow {
                asset_key: row.get(0)?,
                source_kind: row.get(1)?,
                primary_path: row.get(2)?,
                secondary_entry: row.get(3)?,
                display_label: row.get(4)?,
                ext: row.get(5)?,
                orig_w: row.get(6)?,
                orig_h: row.get(7)?,
                raw_size: row.get(8)?,
                compression: row.get(9)?,
                blob_opt: row.get(10)?,
                preview_opt,
            })
        })?;

        for r in rows {
            raw_rows.push(r?);
        }
    }

    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("проект.rfb");
    if let Some(t) = tracker {
        t.set_phase(format!("Загрузка «{}»", fname), raw_rows.len());
    }

    // Параллельная распаковка и декодирование всех ассетов проекта на всех ядрах CPU
    let decoded_rows: Vec<Option<(String, DecodedAssetCacheEntry)>> = raw_rows
        .into_par_iter()
        .map(|row| {
            if tracker.map_or(false, |t| t.is_cancelled()) {
                return None;
            }

            let entry_opt = decode_rfb_asset_row(row);
            if let Some(t) = tracker {
                t.inc();
            }
            entry_opt
        })
        .collect();

    if tracker.map_or(false, |t| t.is_cancelled()) {
        anyhow::bail!("Открытие проекта отменено пользователем");
    }

    let mut loaded_assets: HashMap<String, DecodedAssetCacheEntry> = HashMap::new();
    let mut missing_linked_files = 0usize;
    let mut dedup_registry = DedupRegistry::new();

    for (asset_key, mut entry) in decoded_rows.into_iter().flatten() {
        if entry.is_missing {
            missing_linked_files += 1;
        } else {
            let exact_hash = entry
                .raw_bytes_for_dedup
                .take()
                .map(|raw_bytes| compute_blake3(&raw_bytes));
            let ref_bmp = &entry.lod.thumb_bmp;
            let visual_phash = if ref_bmp.width > 0 && ref_bmp.height > 0 {
                Some(compute_dct_phash(&ref_bmp.rgba, ref_bmp.width, ref_bmp.height))
            } else {
                None
            };
            entry.dedup_fp = DedupFingerprint {
                exact_hash,
                visual_phash,
            };
            dedup_registry.register_fingerprint(entry.dedup_fp);
        }
        loaded_assets.insert(asset_key, entry);
    }

    let mut items = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, asset_key, pos_x, pos_y, size_w, size_h, uncropped_w, uncropped_h,
                    z_index, rotation_deg, flip_x, flip_y, crop_u0, crop_v0, crop_u1, crop_v1
             FROM canvas_items
             ORDER BY z_index ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)? as u64,
                row.get::<_, String>(1)?,
                row.get::<_, f32>(2)?,
                row.get::<_, f32>(3)?,
                row.get::<_, f32>(4)?,
                row.get::<_, f32>(5)?,
                row.get::<_, f32>(6)?,
                row.get::<_, f32>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, f32>(9)?,
                row.get::<_, i32>(10)? != 0,
                row.get::<_, i32>(11)? != 0,
                [
                    row.get::<_, f32>(12)?,
                    row.get::<_, f32>(13)?,
                    row.get::<_, f32>(14)?,
                    row.get::<_, f32>(15)?,
                ],
            ))
        })?;

        for r in rows {
            let (id, asset_key, px, py, sw, sh, uw, uh, z_index, rot, flip_x, flip_y, crop_uv) =
                r?;

            let Some(asset) = loaded_assets.get(&asset_key) else {
                continue;
            };

            let mut item = CanvasItem::new(
                id,
                asset.source.clone(),
                Vec2::new(px, py),
                Vec2::new(sw, sh),
                asset.orig_dims,
                asset.file_size_bytes,
                z_index,
                Arc::clone(&asset.lod),
            );
            item.uncropped_size = Vec2::new(uw.max(16.0), uh.max(16.0));
            item.rotation_deg = rot;
            item.flip_x = flip_x;
            item.flip_y = flip_y;
            item.crop_uv = crop_uv;
            item.missing_source = asset.is_missing;
            item.dedup_fp = asset.dedup_fp;
            item.refresh_transform_cache(false);
            items.push(item);
        }
    }

    let mut annotations = Vec::new();
    {
        let mut stmt =
            conn.prepare("SELECT payload_json FROM annotations ORDER BY z_index ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for json_res in rows {
            if let Ok(dto) = serde_json::from_str::<AnnotationDto>(&json_res?) {
                if let Some(ann) = dto_to_annotation(dto) {
                    annotations.push(ann);
                }
            }
        }
    }

    let mut status_summary = if is_recovery_draft {
        format!(
            "Восстановлен авточерновик ({} фото, {} пометок)",
            items.len(),
            annotations.len()
        )
    } else {
        format!(
            "Открыт проект «{}» ({} фото, {} пометок)",
            fname,
            items.len(),
            annotations.len()
        )
    };
    if missing_linked_files > 0 {
        status_summary.push_str(&format!(
            " · временно недоступно внешних файлов: {} (ссылки сохранены)",
            missing_linked_files
        ));
    }

    Ok(LoadedProjectScene {
        project_path: if is_recovery_draft {
            None
        } else {
            Some(path.to_path_buf())
        },
        storage_mode: meta.storage_mode,
        items,
        annotations,
        camera_offset: Vec2::new(meta.camera_offset[0], meta.camera_offset[1]),
        camera_zoom: meta.camera_zoom.clamp(0.02, 32.0),
        dedup_mode,
        dedup_registry,
        magnetic_snap_enabled: meta.magnetic_snap_enabled,
        status_summary,
    })
}

fn table_has_column(conn: &Connection, table: &str, col_name: &str) -> bool {
    let pragma = format!("PRAGMA table_info({})", table);
    let Ok(mut stmt) = conn.prepare(&pragma) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    for name_res in rows.flatten() {
        if name_res.eq_ignore_ascii_case(col_name) {
            return true;
        }
    }
    false
}

struct RawAssetRow {
    asset_key: String,
    source_kind: String,
    primary_path: String,
    secondary_entry: String,
    display_label: String,
    ext: String,
    orig_w: u32,
    orig_h: u32,
    raw_size: i64,
    compression: String,
    blob_opt: Option<Vec<u8>>,
    preview_opt: Option<Vec<u8>>,
}

struct DecodedAssetCacheEntry {
    source: MediaSource,
    orig_dims: (u32, u32),
    file_size_bytes: u64,
    lod: Arc<LodPyramid>,
    is_missing: bool,
    raw_bytes_for_dedup: Option<Vec<u8>>,
    dedup_fp: DedupFingerprint,
}

fn decode_rfb_asset_row(r: RawAssetRow) -> Option<(String, DecodedAssetCacheEntry)> {

    // 1. Встроенный полный блоб (EmbedAll или Clipboard / Embedded)
    if let Some(blob) = r.blob_opt {
        let raw_bytes = if r.compression == "zstd" {
            zstd::decode_all(Cursor::new(&blob)).ok()?
        } else {
            blob
        };

        let src = if r.source_kind == "disk" && !r.primary_path.is_empty() && Path::new(&r.primary_path).is_file() {
            MediaSource::DiskFile(PathBuf::from(&r.primary_path))
        } else if r.source_kind == "archive" && !r.primary_path.is_empty() && Path::new(&r.primary_path).is_file() {
            let candidate = MediaSource::ArchiveEntry {
                archive: PathBuf::from(&r.primary_path),
                entry: r.secondary_entry.clone(),
            };
            if candidate.read_bytes().is_ok() {
                candidate
            } else {
                register_embedded_asset(r.display_label.clone(), r.ext.clone(), raw_bytes.clone())
            }
        } else {
            register_embedded_asset(r.display_label.clone(), r.ext.clone(), raw_bytes.clone())
        };

        if let Ok((decoded_dims, scaled_bmp)) = decode_for_canvas_lod(&r.ext, &raw_bytes) {
            let lod = Arc::new(build_lod_pyramid(&scaled_bmp));
            let file_size = (r.raw_size.max(0) as u64).max(raw_bytes.len() as u64);
            return Some((
                r.asset_key,
                DecodedAssetCacheEntry {
                    source: src,
                    orig_dims: (decoded_dims.0.max(r.orig_w), decoded_dims.1.max(r.orig_h)),
                    file_size_bytes: file_size,
                    lod,
                    is_missing: false,
                    raw_bytes_for_dedup: Some(raw_bytes),
                dedup_fp: DedupFingerprint::default(),
                },
            ));
        }
    }

    // 2. Внешняя ссылка на файл диска (`LinkExternal`)
    if r.source_kind == "disk" {
        let disk_path = PathBuf::from(&r.primary_path);
        let source = MediaSource::DiskFile(disk_path.clone());
        if let Ok(bytes) = std::fs::read(&disk_path) {
            if let Ok((decoded_dims, scaled_bmp)) = decode_for_canvas_lod(&r.ext, &bytes) {
                let lod = Arc::new(build_lod_pyramid(&scaled_bmp));
                let file_size = (r.raw_size.max(0) as u64).max(bytes.len() as u64);
                return Some((
                    r.asset_key,
                    DecodedAssetCacheEntry {
                        source,
                        orig_dims: (decoded_dims.0.max(r.orig_w), decoded_dims.1.max(r.orig_h)),
                        file_size_bytes: file_size,
                        lod,
                        is_missing: false,
                        raw_bytes_for_dedup: Some(bytes),
                dedup_fp: DedupFingerprint::default(),
                    },
                ));
            }
        }

        // Внешний файл временно недоступен — НЕ ТЕРЯЕМ КАРТОЧКУ: восстанавливаем резервное превью и путь!
        let fallback_bmp = r
            .preview_opt
            .as_deref()
            .and_then(|png| decode_static_image("png", png).ok())
            .unwrap_or_else(|| build_missing_placeholder_bitmap(r.orig_w, r.orig_h));
        let lod = Arc::new(build_lod_pyramid(&fallback_bmp));
        return Some((
            r.asset_key,
            DecodedAssetCacheEntry {
                source,
                orig_dims: (r.orig_w.max(1), r.orig_h.max(1)),
                file_size_bytes: r.raw_size.max(0) as u64,
                lod,
                is_missing: true,
                raw_bytes_for_dedup: None,
                dedup_fp: DedupFingerprint::default(),
            },
        ));
    }

    // 3. Внешняя ссылка на запись внутри архива (`LinkExternal`)
    if r.source_kind == "archive" {
        let source = MediaSource::ArchiveEntry {
            archive: PathBuf::from(&r.primary_path),
            entry: r.secondary_entry.clone(),
        };
        if let Ok(arc_bytes) = source.read_bytes() {
            if let Ok((decoded_dims, scaled_bmp)) = decode_for_canvas_lod(&r.ext, &arc_bytes) {
                let lod = Arc::new(build_lod_pyramid(&scaled_bmp));
                let file_size = (r.raw_size.max(0) as u64).max(arc_bytes.len() as u64);
                return Some((
                    r.asset_key,
                    DecodedAssetCacheEntry {
                        source,
                        orig_dims: (decoded_dims.0.max(r.orig_w), decoded_dims.1.max(r.orig_h)),
                        file_size_bytes: file_size,
                        lod,
                        is_missing: false,
                        raw_bytes_for_dedup: Some((*arc_bytes).clone()),
                dedup_fp: DedupFingerprint::default(),
                    },
                ));
            }
        }

        let fallback_bmp = r
            .preview_opt
            .as_deref()
            .and_then(|png| decode_static_image("png", png).ok())
            .unwrap_or_else(|| build_missing_placeholder_bitmap(r.orig_w, r.orig_h));
        let lod = Arc::new(build_lod_pyramid(&fallback_bmp));
        return Some((
            r.asset_key,
            DecodedAssetCacheEntry {
                source,
                orig_dims: (r.orig_w.max(1), r.orig_h.max(1)),
                file_size_bytes: r.raw_size.max(0) as u64,
                lod,
                is_missing: true,
                raw_bytes_for_dedup: None,
                dedup_fp: DedupFingerprint::default(),
            },
        ));
    }

    None
}



struct SerializedAssetRecord {
    asset_key: String,
    source_kind: &'static str,
    primary_path: String,
    secondary_entry: String,
    display_label: String,
    ext: String,
    raw_size: u64,
    compression: &'static str,
    blob_data: Option<Vec<u8>>,
    preview_blob: Option<Vec<u8>>,
}

fn encode_bitmap_as_png(bmp: &RgbaBitmap) -> anyhow::Result<Vec<u8>> {
    let mut png_bytes = Vec::new();
    PngEncoder::new(&mut png_bytes).write_image(
        &bmp.rgba,
        bmp.width,
        bmp.height,
        ColorType::Rgba8.into(),
    )?;
    Ok(png_bytes)
}

fn serialize_item_asset(
    item: &CanvasItem,
    mode: ProjectStorageMode,
) -> anyhow::Result<SerializedAssetRecord> {
    let display_label = item.source.display_name();
    let mut ext = item.source.extension_lower();
    if ext.is_empty() {
        ext = "png".to_string();
    }

    match (&item.source, mode) {
        (MediaSource::DiskFile(p), ProjectStorageMode::LinkExternal) => {
            let key_raw = format!("link_disk:{}", p.to_string_lossy());
            let asset_key = blake3::hash(key_raw.as_bytes()).to_hex().to_string();
            let preview_png = encode_bitmap_as_png(&item.lod.thumb_bmp).ok();
            Ok(SerializedAssetRecord {
                asset_key,
                source_kind: "disk",
                primary_path: p.to_string_lossy().into_owned(),
                secondary_entry: String::new(),
                display_label,
                ext,
                raw_size: item.file_size_bytes,
                compression: "none",
                blob_data: None,
                preview_blob: preview_png,
            })
        }

        (MediaSource::ArchiveEntry { archive, entry }, ProjectStorageMode::LinkExternal) => {
            let key_raw = format!("link_arc:{}::{}", archive.to_string_lossy(), entry);
            let asset_key = blake3::hash(key_raw.as_bytes()).to_hex().to_string();
            let preview_png = encode_bitmap_as_png(&item.lod.thumb_bmp).ok();
            Ok(SerializedAssetRecord {
                asset_key,
                source_kind: "archive",
                primary_path: archive.to_string_lossy().into_owned(),
                secondary_entry: entry.clone(),
                display_label,
                ext,
                raw_size: item.file_size_bytes,
                compression: "none",
                blob_data: None,
                preview_blob: preview_png,
            })
        }

        (MediaSource::Clipboard { id, .. }, _) => {
            let png_bytes = encode_bitmap_as_png(item.best_in_memory_bitmap())?;
            let raw_size = png_bytes.len() as u64;
            Ok(SerializedAssetRecord {
                asset_key: format!("clipboard_asset_{}", id),
                source_kind: "embedded",
                primary_path: String::new(),
                secondary_entry: String::new(),
                display_label,
                ext: "png".to_string(),
                raw_size,
                compression: "none",
                blob_data: Some(png_bytes),
                preview_blob: None,
            })
        }

        _ => {
            let (primary_path, secondary_entry, source_kind) = match &item.source {
                MediaSource::DiskFile(p) => (p.to_string_lossy().into_owned(), String::new(), "disk"),
                MediaSource::ArchiveEntry { archive, entry } => (
                    archive.to_string_lossy().into_owned(),
                    entry.clone(),
                    "archive",
                ),
                _ => (String::new(), String::new(), "embedded"),
            };

            // Если внешний файл доступен — упаковываем его оригинальные байты без потерь.
            // Если файл был перемещён или диск отключён во время сессии — НЕ падаем и НЕ теряем карточку,
            // а сохраняем лучший буфер из памяти (или ссылку + preview_blob, если исходник помечен missing_source)!
            if !item.missing_source {
                if let Ok(raw_arc) = item.source.read_bytes() {
                    let raw_size = raw_arc.len() as u64;
                    let hash = blake3::hash(&raw_arc).to_hex().to_string();
                    let asset_key = match &item.source {
                        MediaSource::Embedded { id, .. } => format!("embedded_asset_{}", id),
                        _ => format!("blob:{}", hash),
                    };

                    let already_compressed = matches!(
                        ext.as_str(),
                        "jpg" | "jpeg" | "png" | "webp" | "avif" | "heic" | "heif" | "gif"
                    );
                    let (compression, blob_vec) = if already_compressed {
                        ("none", (*raw_arc).clone())
                    } else {
                        ("zstd", zstd::encode_all(Cursor::new(raw_arc.as_slice()), 3)?)
                    };

                    return Ok(SerializedAssetRecord {
                        asset_key,
                        source_kind,
                        primary_path,
                        secondary_entry,
                        display_label,
                        ext,
                        raw_size,
                        compression,
                        blob_data: Some(blob_vec),
                        preview_blob: None,
                    });
                }
            }

            // Резервный путь при недоступном внешнем источнике во время EmbedAll:
            // сохраняем карточку с путём и резервным превью (чтобы при возврате файла на место он снова подхватился,
            // а на другом ПК карточка оставалась видимой!).
            let fallback_png = encode_bitmap_as_png(item.best_in_memory_bitmap())?;
            let hash = blake3::hash(&fallback_png).to_hex().to_string();
            if matches!(item.source, MediaSource::DiskFile(_) | MediaSource::ArchiveEntry { .. })
                && item.missing_source
            {
                let key_raw = format!("missing_link:{}:{}::{}", source_kind, primary_path, secondary_entry);
                let asset_key = blake3::hash(key_raw.as_bytes()).to_hex().to_string();
                Ok(SerializedAssetRecord {
                    asset_key,
                    source_kind,
                    primary_path,
                    secondary_entry,
                    display_label,
                    ext,
                    raw_size: item.file_size_bytes,
                    compression: "none",
                    blob_data: None,
                    preview_blob: Some(fallback_png),
                })
            } else {
                let raw_size = fallback_png.len() as u64;
                Ok(SerializedAssetRecord {
                    asset_key: format!("fallback_blob:{}", hash),
                    source_kind,
                    primary_path,
                    secondary_entry,
                    display_label,
                    ext: "png".to_string(),
                    raw_size,
                    compression: "none",
                    blob_data: Some(fallback_png),
                    preview_blob: None,
                })
            }
        }
    }
}

fn encode_dedup_mode(m: DedupMode) -> &'static str {
    match m {
        DedupMode::Off => "off",
        DedupMode::ExactOnly => "exact",
        DedupMode::ExactAndVisual => "visual",
    }
}

fn decode_dedup_mode(s: &str) -> DedupMode {
    match s {
        "off" => DedupMode::Off,
        "visual" => DedupMode::ExactAndVisual,
        _ => DedupMode::ExactOnly,
    }
}

fn annotation_to_dto(ann: &AnnotationItem) -> AnnotationDto {
    let color = match ann.color {
        AnnotationColor::Amber => "amber",
        AnnotationColor::Emerald => "emerald",
        AnnotationColor::Sky => "sky",
        AnnotationColor::Coral => "coral",
        AnnotationColor::Lavender => "lavender",
        AnnotationColor::Slate => "slate",
    }
    .to_string();

    let thickness = match ann.thickness {
        StrokeThickness::Thin => "thin",
        StrokeThickness::Medium => "medium",
        StrokeThickness::Bold => "bold",
    }
    .to_string();

    let map_ep = |ep: &ArrowEndpoint| -> ArrowEndpointDto {
        match *ep {
            ArrowEndpoint::Free(p) => ArrowEndpointDto::Free([p.x, p.y]),
            ArrowEndpoint::Attached { target, fallback } => ArrowEndpointDto::Attached {
                target: match target {
                    AttachTarget::Image(id) => AttachTargetDto::Image(id),
                    AttachTarget::Annotation(id) => AttachTargetDto::Annotation(id),
                },
                fallback: [fallback.x, fallback.y],
            },
        }
    };

    let kind = match &ann.kind {
        AnnotationKind::StickyNote {
            position,
            size,
            text,
            font_size,
            min_height,
        } => AnnotationKindDto::StickyNote {
            pos: [position.x, position.y],
            size: [size.x, size.y],
            text: text.clone(),
            font_size: *font_size,
            min_height: *min_height,
        },
        AnnotationKind::PlainText {
            position,
            size,
            text,
            font_size,
        } => AnnotationKindDto::PlainText {
            pos: [position.x, position.y],
            size: [size.x, size.y],
            text: text.clone(),
            font_size: *font_size,
        },
        AnnotationKind::SmartArrow { start, end } => AnnotationKindDto::SmartArrow {
            start: map_ep(start),
            end: map_ep(end),
        },
        AnnotationKind::Shape {
            kind,
            position,
            size,
        } => AnnotationKindDto::Shape {
            shape: match kind {
                ShapeKind::Rectangle => "rect",
                ShapeKind::Ellipse => "ellipse",
                ShapeKind::HighlightFrame => "frame",
            }
            .to_string(),
            pos: [position.x, position.y],
            size: [size.x, size.y],
        },
        AnnotationKind::Freehand { points, .. } => AnnotationKindDto::Freehand {
            points: points.iter().map(|p| [p.x, p.y]).collect(),
        },
    };

    AnnotationDto {
        id: ann.id,
        z_index: ann.z_index,
        color,
        thickness,
        kind,
    }
}

fn dto_to_annotation(dto: AnnotationDto) -> Option<AnnotationItem> {
    let color = match dto.color.as_str() {
        "emerald" => AnnotationColor::Emerald,
        "sky" => AnnotationColor::Sky,
        "coral" => AnnotationColor::Coral,
        "lavender" => AnnotationColor::Lavender,
        "slate" => AnnotationColor::Slate,
        _ => AnnotationColor::Amber,
    };

    let thickness = match dto.thickness.as_str() {
        "thin" => StrokeThickness::Thin,
        "bold" => StrokeThickness::Bold,
        _ => StrokeThickness::Medium,
    };

    let map_ep = |ep: ArrowEndpointDto| -> ArrowEndpoint {
        match ep {
            ArrowEndpointDto::Free(p) => ArrowEndpoint::Free(Vec2::new(p[0], p[1])),
            ArrowEndpointDto::Attached { target, fallback } => ArrowEndpoint::Attached {
                target: match target {
                    AttachTargetDto::Image(id) => AttachTarget::Image(id),
                    AttachTargetDto::Annotation(id) => AttachTarget::Annotation(id),
                },
                fallback: Vec2::new(fallback[0], fallback[1]),
            },
        }
    };

    match dto.kind {
        AnnotationKindDto::StickyNote {
            pos,
            size,
            text,
            font_size,
            min_height,
        } => {
            let clean_font = font_size.clamp(
                crate::canvas::annotations::MIN_ANNOTATION_FONT_SIZE,
                crate::canvas::annotations::MAX_ANNOTATION_FONT_SIZE,
            );
            let clean_min_h = min_height.max(84.0);
            let auto_h = crate::canvas::annotations::compute_sticky_auto_height(
                &text,
                size[0].max(120.0),
                clean_font,
                clean_min_h.max(size[1]),
            );
            Some(AnnotationItem {
                id: dto.id,
                z_index: dto.z_index,
                color,
                thickness,
                kind: AnnotationKind::StickyNote {
                    position: Vec2::new(pos[0], pos[1]),
                    size: Vec2::new(size[0].max(120.0), auto_h),
                    text,
                    font_size: clean_font,
                    min_height: clean_min_h,
                },
            })
        }
        AnnotationKindDto::PlainText {
            pos,
            size,
            text,
            font_size,
        } => Some(AnnotationItem {
            id: dto.id,
            z_index: dto.z_index,
            color,
            thickness,
            kind: AnnotationKind::PlainText {
                position: Vec2::new(pos[0], pos[1]),
                size: Vec2::new(size[0], size[1]),
                text,
                font_size,
            },
        }),
        AnnotationKindDto::SmartArrow { start, end } => Some(AnnotationItem {
            id: dto.id,
            z_index: dto.z_index,
            color,
            thickness,
            kind: AnnotationKind::SmartArrow {
                start: map_ep(start),
                end: map_ep(end),
            },
        }),
        AnnotationKindDto::Shape { shape, pos, size } => {
            let sk = match shape.as_str() {
                "ellipse" => ShapeKind::Ellipse,
                "frame" => ShapeKind::HighlightFrame,
                _ => ShapeKind::Rectangle,
            };
            Some(AnnotationItem {
                id: dto.id,
                z_index: dto.z_index,
                color,
                thickness,
                kind: AnnotationKind::Shape {
                    kind: sk,
                    position: Vec2::new(pos[0], pos[1]),
                    size: Vec2::new(size[0], size[1]),
                },
            })
        }
        AnnotationKindDto::Freehand { points } => {
            let vec_pts: Vec<Vec2> = points.into_iter().map(|p| Vec2::new(p[0], p[1])).collect();
            let mut ann =
                AnnotationItem::new_freehand(dto.id, dto.z_index, &vec_pts, color, thickness)?;
            ann.id = dto.id;
            ann.z_index = dto.z_index;
            Some(ann)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rfb_sqlite_embed_save_and_load_roundtrip() {
        let tmp_path = std::env::temp_dir().join("refloupe_test_board.rfb");
        let bmp = RgbaBitmap {
            width: 32,
            height: 24,
            rgba: vec![190u8; 32 * 24 * 4],
        };
        let mut lod = build_lod_pyramid(&bmp);
        lod.in_memory_original = Some(Arc::new(bmp));

        let mut item = CanvasItem::new(
            7,
            MediaSource::Clipboard {
                id: 7,
                label: "clip_7.png".to_string(),
            },
            Vec2::new(120.0, 240.0),
            Vec2::new(320.0, 240.0),
            (32, 24),
            3072,
            5,
            Arc::new(lod),
        );
        item.crop_uv = [0.1, 0.0, 0.9, 1.0];
        item.flip_x = true;

        let sticky = AnnotationItem::new_sticky(
            3,
            10,
            Vec2::new(500.0, 300.0),
            AnnotationColor::Emerald,
            "Проверить композицию".to_string(),
        );

        let bytes_written = save_rfb_project_blocking(
            &tmp_path,
            ProjectStorageMode::EmbedAll,
            vec![item],
            vec![sticky],
            Vec2::new(40.0, 50.0),
            1.25,
            DedupMode::ExactAndVisual,
            true,
            false,
        )
        .unwrap();
        assert!(bytes_written > 512);

        let loaded = load_rfb_project_blocking(&tmp_path, false).unwrap();
        assert_eq!(loaded.items.len(), 1);
        assert_eq!(loaded.annotations.len(), 1);
        assert_eq!(loaded.items[0].id, 7);
        assert!(!loaded.items[0].missing_source);
        assert!(loaded.items[0].flip_x);
        assert!((loaded.items[0].crop_uv[0] - 0.1).abs() < 1e-4);
        assert_eq!(loaded.dedup_mode, DedupMode::ExactAndVisual);
        assert!((loaded.camera_zoom - 1.25).abs() < 1e-4);

        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn test_missing_linked_external_file_survives_load_and_resave_without_data_loss() {
        let tmp_dir = std::env::temp_dir();
        let ext_photo_path = tmp_dir.join("refloupe_linked_warrior_ref.png");
        let rfb_path = tmp_dir.join("refloupe_missing_link_guard.rfb");

        let bmp = RgbaBitmap {
            width: 48,
            height: 36,
            rgba: vec![175u8; 48 * 36 * 4],
        };
        let png_bytes = encode_bitmap_as_png(&bmp).unwrap();
        std::fs::write(&ext_photo_path, &png_bytes).unwrap();

        let lod = Arc::new(build_lod_pyramid(&bmp));
        let mut item = CanvasItem::new(
            42,
            MediaSource::DiskFile(ext_photo_path.clone()),
            Vec2::new(250.0, 180.0),
            Vec2::new(480.0, 360.0),
            (48, 36),
            png_bytes.len() as u64,
            3,
            lod,
        );
        item.crop_uv = [0.15, 0.1, 0.85, 0.9];
        item.flip_y = true;

        // 1. Сохраняем проект со ссылкой на внешний файл
        save_rfb_project_blocking(
            &rfb_path,
            ProjectStorageMode::LinkExternal,
            vec![item],
            Vec::new(),
            Vec2::ZERO,
            1.0,
            DedupMode::ExactOnly,
            true,
            false,
        )
        .unwrap();

        // 2. Временно удаляем внешний файл с диска (имитация отключённого диска / перемещённой папки)
        std::fs::remove_file(&ext_photo_path).unwrap();

        // 3. Открываем проект — карточка НЕ должна пропасть!
        let loaded_missing = load_rfb_project_blocking(&rfb_path, false).unwrap();
        assert_eq!(loaded_missing.items.len(), 1);
        assert!(loaded_missing.items[0].missing_source);
        assert_eq!(
            loaded_missing.items[0].source,
            MediaSource::DiskFile(ext_photo_path.clone())
        );
        assert!((loaded_missing.items[0].crop_uv[0] - 0.15).abs() < 1e-4);
        assert!(loaded_missing.items[0].flip_y);

        // 4. Пересохраняем проект, пока файл всё ещё отсутствует!
        save_rfb_project_blocking(
            &rfb_path,
            ProjectStorageMode::LinkExternal,
            loaded_missing.items,
            Vec::new(),
            Vec2::ZERO,
            1.0,
            DedupMode::ExactOnly,
            true,
            false,
        )
        .unwrap();

        // 5. Возвращаем внешний файл на прежний путь и снова открываем проект — связь восстановлена!
        std::fs::write(&ext_photo_path, &png_bytes).unwrap();
        let loaded_restored = load_rfb_project_blocking(&rfb_path, false).unwrap();
        assert_eq!(loaded_restored.items.len(), 1);
        assert!(!loaded_restored.items[0].missing_source);
        assert!((loaded_restored.items[0].crop_uv[0] - 0.15).abs() < 1e-4);

        let _ = std::fs::remove_file(&ext_photo_path);
        let _ = std::fs::remove_file(&rfb_path);
    }
}
