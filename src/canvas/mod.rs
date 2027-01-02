#![allow(dead_code)]

pub mod annotations;
pub mod camera;
pub mod export;
pub mod history;
pub mod importer;
pub mod item;
pub mod layout;
pub mod snap;
pub mod tile_cache;
pub mod transform;
pub mod widget;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use glam::Vec2;
use iced::alignment::{Horizontal, Vertical};
use iced::keyboard::key::{Named, Physical};
use iced::keyboard::{Key, Modifiers};
use iced::widget::{button, column, container, opaque, row, stack, text};
use iced::{Alignment, Element, Length, Padding};

use crate::canvas::annotations::{
    bake_orphaned_arrow_endpoints, compute_plain_text_render_metrics, compute_sticky_render_metrics,
    find_word_bounds_at, hit_test_caret_char_index, locate_caret_in_wrapped_lines,
    sync_attached_arrow_fallbacks, wrap_text_lines_with_usable_width, AnnotationColor,
    AnnotationId, AnnotationItem, AnnotationKind, AnnotationTool, ArrowEndpoint, AttachTarget,
    StrokeThickness, ToolbarSpawnKind, MAX_ANNOTATION_FONT_SIZE, MIN_ANNOTATION_FONT_SIZE,
};
use crate::canvas::camera::CanvasCamera;
use crate::canvas::history::HistoryStack;
use crate::canvas::importer::PreparedCanvasAsset;
use crate::canvas::item::{CanvasGroupId, CanvasItem, CanvasItemId, LodUpgradeTarget};
use crate::canvas::transform::TransformCacheKey;
use crate::canvas::layout::{
    apply_arrangement, compute_grouped_drop_grid_local, initial_canvas_display_size,
    source_group_key, ArrangePreset, DEFAULT_LAYOUT_GAP, GROUP_LAYOUT_GAP,
};
use crate::canvas::snap::{EqualGapIndicator, MagneticSnapIndex, SnapGuideLine};
use crate::canvas::tile_cache::{OverviewTileCache, TileBakeJob, TileBakeResult};
use crate::canvas::widget::{CanvasWidgetEvent, DraftCanvasPreview, InfiniteCanvasWidget};
use crate::io::dedup::{compute_blake3, compute_dct_phash, DedupMode, DedupRegistry};
use crate::io::project_rfb::{LoadedProjectScene, ProjectStorageMode};
use crate::io::source::MediaSource;
use crate::platform::clipboard_files::ClipboardCanvasItemEntry;
use crate::platform::hotkeys::normalize_shortcut_key;
use crate::ui::annotation_toolbar::{tool_hint_ru, AnnotationBarAction};
use crate::ui::context_menu::ContextMenuTarget;
use crate::ui::theme::{color_swatch_button, dock_button, floating_pill_container};

/// Лимит одновременно удерживаемых в VRAM полноразмерных 24+ МП текстур на холсте.
const MAX_ACTIVE_FULL_RES_TEXTURES: usize = 12;
/// Лимит одновременно удерживаемых в VRAM средних текстур `1024 px` (только видимые карточки).
const MAX_ACTIVE_PREVIEW_TEXTURES: usize = 96;

/// Запрос асинхронной догрузки уровня детализации текстуры для видимой карточки.
#[derive(Debug, Clone)]
pub struct LodUpgradeRequest {
    pub item_id: CanvasItemId,
    pub source: MediaSource,
    pub target: LodUpgradeTarget,
    pub rotation_deg: f32,
    pub flip_x: bool,
    pub flip_y: bool,
    pub crop_uv: [f32; 4],
    pub transform_key: TransformCacheKey,
}

/// Активный сеанс `In-Place` редактирования текста прямо внутри стикера или подписи на холсте
/// с полноценным диапазоном выделения (`selection_anchor .. cursor_chars`).
#[derive(Debug, Clone)]
pub struct ActiveTextEdit {
    pub annotation_id: AnnotationId,
    pub cursor_chars: usize,
    pub selection_anchor: Option<usize>,
    pub snapshot_recorded: bool,
    pub initial_text: String,
    pub is_sticky: bool,
}

impl ActiveTextEdit {
    /// Возвращает упорядоченный диапазон выделения `[lo, hi)` в символьных индексах, если он непуст.
    pub fn selection_range(&self, max_chars: usize) -> Option<(usize, usize)> {
        let anchor = self.selection_anchor?.min(max_chars);
        let cursor = self.cursor_chars.min(max_chars);
        if anchor == cursor {
            None
        } else {
            Some((anchor.min(cursor), anchor.max(cursor)))
        }
    }

    pub fn set_cursor(&mut self, pos: usize, extend_selection: bool) {
        if extend_selection {
            let anchor = self.selection_anchor.unwrap_or(self.cursor_chars);
            self.cursor_chars = pos;
            self.selection_anchor = if anchor == pos { None } else { Some(anchor) };
        } else {
            self.cursor_chars = pos;
            self.selection_anchor = None;
        }
    }

    pub fn select_range(&mut self, start: usize, end: usize) {
        self.cursor_chars = end;
        self.selection_anchor = if start == end { None } else { Some(start) };
    }
}

/// Полное состояние бесконечного референс-холста и слоя пометок Miro.
#[derive(Debug, Clone)]
pub struct CanvasWorkspace {
    pub items: Vec<CanvasItem>,
    pub selected: HashSet<CanvasItemId>,

    // Слой пометок Miro на том же холсте
    pub annotations: Vec<AnnotationItem>,
    pub selected_annotations: HashSet<AnnotationId>,
    pub annotations_panel_open: bool,
    pub active_tool: AnnotationTool,
    pub active_color: AnnotationColor,
    pub active_thickness: StrokeThickness,
    pub editing_text: Option<ActiveTextEdit>,
    pub toolbar_drag_spawn: Option<ToolbarSpawnKind>,
    pub active_draft_preview: Option<DraftCanvasPreview>,

    // Режим «Рука» и временное панорамирование Пробелом
    pub hand_tool_active: bool,
    pub space_pan_held: bool,
    pub space_pan_dragged: bool,

    pub camera: CanvasCamera,
    pub history: HistoryStack,
    pub dedup_mode: DedupMode,
    pub dedup_registry: Arc<DedupRegistry>,
    pub is_importing: bool,
    pub last_status: Option<String>,
    pub current_project_path: Option<PathBuf>,
    pub project_storage_mode: ProjectStorageMode,
    pub is_dirty: bool,
    pub edit_revision: u64,
    pub saved_revision: u64,
    pub max_preview_textures: usize,
    pub max_full_res_textures: usize,
    /// Кэш обзорных тайлов `512×512` + пространственный индекс `rstar` для сцен на тысячи фото.
    pub tile_cache: OverviewTileCache,

    // Магнитное выравнивание и неразрушающий Crop
    pub magnetic_snap_enabled: bool,
    pub active_snap_guides: Vec<SnapGuideLine>,
    pub active_gap_indicators: Vec<EqualGapIndicator>,
    pub active_crop_id: Option<CanvasItemId>,
    /// Активная пользовательская группа, внутрь которой пользователь зашёл двойным кликом (логика Draw.io).
    pub entered_group_id: Option<CanvasGroupId>,

    drag_snap_index: Option<MagneticSnapIndex>,
    drag_initial_positions: HashMap<CanvasItemId, Vec2>,
    drag_initial_sizes: HashMap<CanvasItemId, Vec2>,
    drag_initial_annotations: Vec<AnnotationItem>,
    drag_initial_group_aabb: Option<(Vec2, Vec2)>,
    eraser_stroke_recorded: bool,

    next_id: CanvasItemId,
    next_group_id: CanvasGroupId,
    next_annotation_id: AnnotationId,
    next_z: i64,
}

impl Default for CanvasWorkspace {
    fn default() -> Self {
        Self::new()
    }
}

impl CanvasWorkspace {
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            selected: HashSet::new(),
            annotations: Vec::new(),
            selected_annotations: HashSet::new(),
            annotations_panel_open: false,
            active_tool: AnnotationTool::Select,
            active_color: AnnotationColor::Amber,
            active_thickness: StrokeThickness::Medium,
            editing_text: None,
            toolbar_drag_spawn: None,
            active_draft_preview: None,
            hand_tool_active: false,
            space_pan_held: false,
            space_pan_dragged: false,
            camera: CanvasCamera::new(),
            history: HistoryStack::new(),
            dedup_mode: DedupMode::ExactOnly,
            dedup_registry: Arc::new(DedupRegistry::new()),
            is_importing: false,
            last_status: None,
            current_project_path: None,
            project_storage_mode: ProjectStorageMode::EmbedAll,
            is_dirty: false,
            edit_revision: 0,
            saved_revision: 0,
            max_preview_textures: MAX_ACTIVE_PREVIEW_TEXTURES,
            max_full_res_textures: MAX_ACTIVE_FULL_RES_TEXTURES,
            tile_cache: OverviewTileCache::new(),
            magnetic_snap_enabled: true,
            active_snap_guides: Vec::new(),
            active_gap_indicators: Vec::new(),
            active_crop_id: None,
            entered_group_id: None,
            drag_snap_index: None,
            drag_initial_positions: HashMap::new(),
            drag_initial_sizes: HashMap::new(),
            drag_initial_annotations: Vec::new(),
            drag_initial_group_aabb: None,
            eraser_stroke_recorded: false,
            next_id: 1,
            next_group_id: 1,
            next_annotation_id: 1,
            next_z: 1,
        }
    }

    pub fn mark_edited(&mut self) {
        self.edit_revision = self.edit_revision.wrapping_add(1);
        self.is_dirty = self.edit_revision != self.saved_revision;
        self.tile_cache.invalidate_all_layout();
    }

    /// Точечно помечает устаревшими только те обзорные тайлы, в которые попала карточка `item_id`
    /// после завершения её фонового декодирования `64 px` / `256 px` (без пересборки всей доски и R-дерева).
    pub fn notify_item_lod_updated(&mut self, item_id: CanvasItemId) {
        if let Some(item) = self.items.iter().find(|it| it.id == item_id) {
            let (min, max) = item.aabb();
            self.tile_cache.invalidate_world_rect(min, max, false);
        }
    }

    /// Планирует фоновое запекание до `max_jobs` видимых обзорных тайлов `512×512` от центра экрана наружу.
    pub fn plan_overview_tile_bakes(
        &mut self,
        is_light_theme: bool,
        max_jobs: usize,
    ) -> Vec<TileBakeJob> {
        let (vis_min, vis_max) = self.camera.visible_world_bounds();
        self.tile_cache.plan_bake_jobs(
            &self.items,
            vis_min,
            vis_max,
            self.camera.zoom,
            is_light_theme,
            max_jobs,
        )
    }

    /// Принимает готовый обзорный тайл `512×512` из фонового потока.
    pub fn apply_baked_overview_tile(&mut self, result: TileBakeResult) {
        self.tile_cache.apply_baked_tile(result);
    }

    /// Есть ли в текущей видимой области отсутствующие или устаревшие обзорные тайлы.
    pub fn has_pending_overview_tiles(&self) -> bool {
        let (vis_min, vis_max) = self.camera.visible_world_bounds();
        self.tile_cache
            .has_pending_visible_tiles(&self.items, vis_min, vis_max, self.camera.zoom)
    }

    /// Сбрасывает незавершённые флаги фоновой загрузки текстур у всех карточек
    /// (вызывается при смене `canvas_scene_generation`, чтобы серые заглушки не застревали навсегда).
    pub fn reset_inflight_lod_flags(&mut self) {
        for item in &mut self.items {
            item.thumb_256_loading = false;
            item.preview_1024_loading = false;
            item.full_res_loading = false;
        }
    }

    pub fn mark_revision_saved(&mut self, saved_rev: u64) -> bool {
        self.saved_revision = saved_rev;
        self.is_dirty = self.edit_revision != self.saved_revision;
        !self.is_dirty
    }

    pub fn record_history(&mut self) {
        self.mark_edited();
        self.history.record_before_change(
            &self.items,
            &self.selected,
            &self.annotations,
            &self.selected_annotations,
            &self.dedup_registry,
        );
    }

    pub fn is_hand_panning_mode(&self) -> bool {
        self.space_pan_held || self.hand_tool_active || self.active_tool == AnnotationTool::Hand
    }

    pub fn set_hand_mode(&mut self, enabled: bool) {
        self.commit_text_edit();
        self.active_crop_id = None;
        self.toolbar_drag_spawn = None;
        self.hand_tool_active = enabled;
        if enabled {
            self.active_tool = AnnotationTool::Hand;
            self.last_status = Some(
                "Режим «Рука» (H): перемещайте холст ЛКМ или одним пальцем · V / Esc — курсор"
                    .to_string(),
            );
        } else if self.active_tool == AnnotationTool::Hand {
            self.active_tool = AnnotationTool::Select;
            self.last_status = Some("Режим курсора (V)".to_string());
        }
    }

    pub fn toggle_hand_mode(&mut self) {
        self.set_hand_mode(!self.hand_tool_active);
    }

    pub fn set_annotations_panel_open(&mut self, open: bool) {
        self.annotations_panel_open = open;
        if !open {
            self.toolbar_drag_spawn = None;
            if !self.hand_tool_active {
                self.active_tool = AnnotationTool::Select;
            }
        }
    }

    pub fn toggle_annotations_panel(&mut self) {
        self.set_annotations_panel_open(!self.annotations_panel_open);
    }

    /// Загружает готовую сцену из файла `.rfb`, авточерновика `recovery.rfb` или файла `.pur`.
    pub fn apply_loaded_project(&mut self, scene: LoadedProjectScene, mark_as_dirty: bool) {
        self.commit_text_edit();
        self.active_crop_id = None;
        self.entered_group_id = None;
        self.toolbar_drag_spawn = None;
        self.active_draft_preview = None;
        self.clear_active_drag_guides();
        self.history.clear();
        self.selected.clear();
        self.selected_annotations.clear();

        let max_item_id = scene.items.iter().map(|i| i.id).max().unwrap_or(0);
        let max_group_id = scene
            .items
            .iter()
            .filter_map(|i| i.group_id)
            .max()
            .unwrap_or(0);
        let max_ann_id = scene.annotations.iter().map(|a| a.id).max().unwrap_or(0);
        let max_img_z = scene.items.iter().map(|i| i.z_index).max().unwrap_or(0);
        let max_ann_z = scene.annotations.iter().map(|a| a.z_index).max().unwrap_or(0);

        self.next_id = max_item_id + 1;
        self.next_group_id = max_group_id + 1;
        self.next_annotation_id = max_ann_id + 1;
        self.next_z = max_img_z.max(max_ann_z) + 1;

        self.items = scene.items;
        self.annotations = scene.annotations;
        self.tile_cache.clear_all();
        self.tile_cache.ensure_spatial_index(&self.items);
        self.camera.clear_focus_memory();
        self.camera.offset = scene.camera_offset;
        self.camera.zoom = scene.camera_zoom;
        self.dedup_mode = scene.dedup_mode;
        self.dedup_registry = Arc::new(scene.dedup_registry);
        self.magnetic_snap_enabled = scene.magnetic_snap_enabled;
        self.current_project_path = scene.project_path;
        self.project_storage_mode = scene.storage_mode;
        if mark_as_dirty {
            self.edit_revision = 1;
            self.saved_revision = 0;
            self.is_dirty = true;
        } else {
            self.edit_revision = 0;
            self.saved_revision = 0;
            self.is_dirty = false;
        }
        self.last_status = Some(scene.status_summary);
    }

    /// Аддитивно добавляет содержимое проекта `.rfb` или `.pur` на текущий холст БЕЗ его сброса:
    /// - сохраняет снимок в `Undo` (`Ctrl+Z` откатывает добавление всей сцены целиком);
    /// - сдвигает новую сцену правее текущей доски с зазором `GROUP_LAYOUT_GAP`;
    /// - перенумеровывает ID карточек, групп Draw.io, пометок, z-порядок и привязанные концы стрелок;
    /// - сохраняет путь текущего открытого проекта (`current_project_path`) нетронутым.
    pub fn merge_loaded_project(&mut self, scene: LoadedProjectScene) -> (usize, usize) {
        if scene.items.is_empty() && scene.annotations.is_empty() {
            self.last_status = Some("Добавляемая сцена пуста".to_string());
            return (0, 0);
        }

        self.commit_text_edit();
        self.active_crop_id = None;
        self.entered_group_id = None;
        self.toolbar_drag_spawn = None;
        self.active_draft_preview = None;
        self.clear_active_drag_guides();
        self.record_history();

        let was_empty = self.items.is_empty() && self.annotations.is_empty();

        // Вычисляем границы входящей сцены (карточки + пометки)
        let mut in_min = Vec2::splat(f32::INFINITY);
        let mut in_max = Vec2::splat(f32::NEG_INFINITY);
        for it in &scene.items {
            let (imin, imax) = it.aabb();
            in_min = in_min.min(imin);
            in_max = in_max.max(imax);
        }
        for ann in &scene.annotations {
            let (amin, amax) = ann.resolved_aabb(&scene.items, &scene.annotations);
            in_min = in_min.min(amin);
            in_max = in_max.max(amax);
        }

        let shift = if !in_min.is_finite() || !in_max.is_finite() {
            Vec2::ZERO
        } else if was_empty {
            let in_center = (in_min + in_max) * 0.5;
            self.camera.viewport_center_world() - in_center
        } else {
            let (board_min, board_max) = self.world_bounds().unwrap_or((Vec2::ZERO, Vec2::ZERO));
            let board_center_y = (board_min.y + board_max.y) * 0.5;
            let in_height = (in_max.y - in_min.y).max(0.0);
            Vec2::new(
                board_max.x + GROUP_LAYOUT_GAP - in_min.x,
                (board_center_y - in_height * 0.5) - in_min.y,
            )
        };

        let mut item_id_map: HashMap<CanvasItemId, CanvasItemId> =
            HashMap::with_capacity(scene.items.len());
        let mut group_id_map: HashMap<CanvasGroupId, CanvasGroupId> = HashMap::new();
        let mut ann_id_map: HashMap<AnnotationId, AnnotationId> =
            HashMap::with_capacity(scene.annotations.len());

        for it in &scene.items {
            let new_id = self.next_id;
            self.next_id += 1;
            item_id_map.insert(it.id, new_id);
            if let Some(old_gid) = it.group_id {
                group_id_map.entry(old_gid).or_insert_with(|| {
                    let g = self.next_group_id;
                    self.next_group_id += 1;
                    g
                });
            }
        }
        for ann in &scene.annotations {
            let new_aid = self.next_annotation_id;
            self.next_annotation_id += 1;
            ann_id_map.insert(ann.id, new_aid);
        }

        self.selected.clear();
        self.selected_annotations.clear();

        let mut added_items = 0usize;
        for mut item in scene.items {
            let Some(&new_id) = item_id_map.get(&item.id) else {
                continue;
            };
            item.id = new_id;
            item.position += shift;
            item.z_index = self.next_z;
            self.next_z += 1;
            item.group_id = item.group_id.and_then(|g| group_id_map.get(&g).copied());
            self.selected.insert(new_id);
            self.items.push(item);
            added_items += 1;
        }

        let remap_endpoint = |ep: &mut ArrowEndpoint| match ep {
            ArrowEndpoint::Free(pt) => *pt += shift,
            ArrowEndpoint::Attached { target, fallback } => {
                *fallback += shift;
                match target {
                    AttachTarget::Image(old_id) => {
                        if let Some(&new_id) = item_id_map.get(old_id) {
                            *old_id = new_id;
                        }
                    }
                    AttachTarget::Annotation(old_aid) => {
                        if let Some(&new_aid) = ann_id_map.get(old_aid) {
                            *old_aid = new_aid;
                        }
                    }
                }
            }
        };

        let mut added_anns = 0usize;
        for mut ann in scene.annotations {
            let Some(&new_aid) = ann_id_map.get(&ann.id) else {
                continue;
            };
            ann.id = new_aid;
            ann.z_index = self.next_z;
            self.next_z += 1;
            match &mut ann.kind {
                AnnotationKind::SmartArrow { start, end } => {
                    remap_endpoint(start);
                    remap_endpoint(end);
                }
                _ => ann.translate(shift),
            }
            self.selected_annotations.insert(new_aid);
            self.annotations.push(ann);
            added_anns += 1;
        }

        sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
        self.rebuild_dedup_registry_from_current_items();
        self.camera.clear_focus_memory();
        self.tile_cache.invalidate_all_layout();
        self.tile_cache.ensure_spatial_index(&self.items);

        if was_empty {
            self.fit_all_or_selection(true);
        }

        self.last_status = Some(format!(
            "Добавлено на холст: {} фото, {} пометок (Ctrl+Z — отменить)",
            added_items, added_anns
        ));
        (added_items, added_anns)
    }

    /// Вставляет карточки из межоконного буфера обмена (`RefLoupe.CanvasItems.v1`) с сохранением
    /// их взаимного расположения, размеров, поворотов, отражений, обрезки и пользовательских групп Draw.io.
    pub fn insert_clipboard_canvas_items(
        &mut self,
        entries: Vec<(PreparedCanvasAsset, ClipboardCanvasItemEntry)>,
        anchor_center: Vec2,
    ) -> usize {
        if entries.is_empty() {
            return 0;
        }

        self.commit_text_edit();
        self.active_crop_id = None;
        self.entered_group_id = None;
        self.record_history();

        let was_empty = self.items.is_empty() && self.annotations.is_empty();

        // Определяем габариты вставляемого блока в локальных координатах
        let mut local_min = Vec2::splat(f32::INFINITY);
        let mut local_max = Vec2::splat(f32::NEG_INFINITY);
        for (asset, meta) in &entries {
            let pos = Vec2::new(meta.rel_pos[0], meta.rel_pos[1]);
            let sz = if meta.size[0] >= 16.0 && meta.size[1] >= 16.0 {
                Vec2::new(meta.size[0], meta.size[1])
            } else {
                initial_canvas_display_size(asset.original_dims.0, asset.original_dims.1)
            };
            local_min = local_min.min(pos);
            local_max = local_max.max(pos + sz);
        }
        if !local_min.is_finite() || !local_max.is_finite() {
            local_min = Vec2::ZERO;
            local_max = Vec2::ZERO;
        }
        let block_center = (local_min + local_max) * 0.5;
        let mut origin_shift = anchor_center - block_center;

        // Если вставляем поверх уже выделенных карточек с тем же центром (Ctrl+C -> Ctrl+V на том же холсте),
        // слегка сдвигаем копию на +36 px, чтобы пользователь сразу видел вставленный дубликат.
        if let Some((sel_min, sel_max)) = self.selected_photos_bounds() {
            let sel_center = (sel_min + sel_max) * 0.5;
            if (sel_center - anchor_center).length() < 48.0 {
                origin_shift += Vec2::new(36.0, 36.0);
            }
        }

        let mut group_remap: HashMap<u32, CanvasGroupId> = HashMap::new();
        self.selected.clear();
        self.selected_annotations.clear();

        let mut added = 0usize;
        for (asset, meta) in entries {
            let id = self.next_id;
            self.next_id += 1;
            let z = self.next_z;
            self.next_z += 1;

            let sz = if meta.size[0] >= 16.0 && meta.size[1] >= 16.0 {
                Vec2::new(meta.size[0], meta.size[1])
            } else {
                initial_canvas_display_size(asset.original_dims.0, asset.original_dims.1)
            };
            let pos = Vec2::new(meta.rel_pos[0], meta.rel_pos[1]) + origin_shift;

            let mut item = CanvasItem::new(
                id,
                asset.source,
                pos,
                sz,
                asset.original_dims,
                asset.file_size_bytes,
                z,
                asset.lod,
            );
            if meta.uncropped_size[0] >= 16.0 && meta.uncropped_size[1] >= 16.0 {
                item.uncropped_size = Vec2::new(meta.uncropped_size[0], meta.uncropped_size[1]);
            }
            item.rotation_deg = meta.rotation_deg;
            item.flip_x = meta.flip_x;
            item.flip_y = meta.flip_y;
            item.crop_uv = meta.crop_uv;
            item.dedup_fp = asset.dedup_fp;
            item.group_id = meta.local_group.map(|lg| {
                *group_remap.entry(lg).or_insert_with(|| {
                    let g = self.next_group_id;
                    self.next_group_id += 1;
                    g
                })
            });
            if item.has_nondestructive_transform() {
                item.refresh_transform_cache(false);
            }

            self.items.push(item);
            self.selected.insert(id);
            added += 1;
        }

        self.cleanup_singleton_groups();
        self.rebuild_dedup_registry_from_current_items();
        self.camera.clear_focus_memory();
        self.tile_cache.invalidate_all_layout();
        self.tile_cache.ensure_spatial_index(&self.items);

        if was_empty {
            self.fit_all_or_selection(true);
        }

        added
    }

    pub fn is_editing_text(&self) -> bool {
        self.editing_text.is_some()
    }

    /// Собирает все активные идентификаторы `MediaSource::Embedded` на холсте и в стеке Undo/Redo.
    pub fn collect_live_embedded_ids(&self, out: &mut HashSet<u64>) {
        for item in &self.items {
            if let Some(id) = item.source.embedded_id() {
                out.insert(id);
            }
        }
        self.history.collect_embedded_ids(out);
    }

    /// Возвращает карточки Холста в естественном порядке чтения (сверху вниз, слева направо)
    /// для живой ленты Просмотра и слайд-шоу.
    pub fn ordered_sources_reading_order(&self) -> Vec<(CanvasItemId, MediaSource)> {
        let mut ordered: Vec<(f32, f32, CanvasItemId, MediaSource)> = self
            .items
            .iter()
            .map(|it| (it.position.y, it.position.x, it.id, it.source.clone()))
            .collect();

        ordered.sort_by(|a, b| {
            let row_a = (a.0 / 96.0).round() as i32;
            let row_b = (b.0 / 96.0).round() as i32;
            row_a
                .cmp(&row_b)
                .then_with(|| a.1.total_cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });

        ordered
            .into_iter()
            .map(|(_, _, id, src)| (id, src))
            .collect()
    }

    pub fn total_object_count(&self) -> usize {
        self.items.len() + self.annotations.len()
    }

    pub fn total_selected_count(&self) -> usize {
        self.selected.len() + self.selected_annotations.len()
    }

    pub fn has_source(&self, source: &MediaSource) -> bool {
        self.items.iter().any(|it| &it.source == source)
    }

    pub fn focus_existing_source(&mut self, source: &MediaSource) -> bool {
        if let Some(item) = self.items.iter().find(|it| &it.source == source) {
            let id = item.id;
            let (min, max) = item.aabb();
            self.selected.clear();
            self.selected_annotations.clear();
            self.selected.insert(id);
            self.camera.fit_world_bounds(min, max, 48.0);
            return true;
        }
        false
    }

    pub fn primary_selected_item(&self) -> Option<&CanvasItem> {
        self.items
            .iter()
            .filter(|it| self.selected.contains(&it.id))
            .max_by_key(|it| it.z_index)
    }

    pub fn primary_selected_text_annotation(&self) -> Option<&AnnotationItem> {
        if let Some(ref ed) = self.editing_text {
            if let Some(ann) = self.annotations.iter().find(|a| a.id == ed.annotation_id) {
                return Some(ann);
            }
        }
        self.annotations
            .iter()
            .filter(|a| self.selected_annotations.contains(&a.id) && a.editable_text().is_some())
            .max_by_key(|a| a.z_index)
    }

    pub fn selection_has_transforms(&self) -> bool {
        self.items
            .iter()
            .any(|it| self.selected.contains(&it.id) && it.has_nondestructive_transform())
    }

    pub fn clear_active_drag_guides(&mut self) {
        if !self.drag_initial_positions.is_empty() || !self.drag_initial_sizes.is_empty() {
            self.tile_cache.invalidate_all_layout();
        }
        self.active_snap_guides.clear();
        self.active_gap_indicators.clear();
        self.drag_snap_index = None;
        self.drag_initial_positions.clear();
        self.drag_initial_sizes.clear();
        self.drag_initial_annotations.clear();
        self.drag_initial_group_aabb = None;
        self.active_draft_preview = None;
        self.eraser_stroke_recorded = false;
    }

    /// Обработка действий панели пометок Miro и контекстной плашки форматирования текста.
    pub fn apply_annotation_bar_action(&mut self, action: AnnotationBarAction) {
        match action {
            AnnotationBarAction::SelectTool(tool) => {
                self.commit_text_edit();
                self.active_crop_id = None;
                self.toolbar_drag_spawn = None;
                self.active_tool = tool;
                self.hand_tool_active = tool == AnnotationTool::Hand;
                self.last_status = Some(tool_hint_ru(tool).to_string());
            }
            AnnotationBarAction::BeginToolDragOrSelect(kind) => {
                self.commit_text_edit();
                self.active_crop_id = None;
                self.hand_tool_active = false;
                let tool = match kind {
                    ToolbarSpawnKind::StickyNote => AnnotationTool::StickyNote,
                    ToolbarSpawnKind::PlainText => AnnotationTool::PlainText,
                };
                self.active_tool = tool;
                self.toolbar_drag_spawn = Some(kind);
                self.last_status = Some(tool_hint_ru(tool).to_string());
            }
            AnnotationBarAction::SelectColor(col) => {
                self.active_color = col;
                let mut target_ids = self.selected_annotations.clone();
                if let Some(ref ed) = self.editing_text {
                    target_ids.insert(ed.annotation_id);
                }
                if !target_ids.is_empty() {
                    self.record_history();
                    for ann in &mut self.annotations {
                        if target_ids.contains(&ann.id) {
                            ann.color = col;
                        }
                    }
                }
            }
            AnnotationBarAction::CycleThickness => {
                self.active_thickness = self.active_thickness.next_cycle();
                if !self.selected_annotations.is_empty() {
                    self.record_history();
                    for ann in &mut self.annotations {
                        if self.selected_annotations.contains(&ann.id) {
                            ann.thickness = self.active_thickness;
                        }
                    }
                }
            }
            AnnotationBarAction::SetFontSize(px) => {
                self.set_selected_annotations_font_size(px);
            }
            AnnotationBarAction::AdjustFontSize(delta) => {
                self.adjust_selected_annotations_font_size(delta);
            }
            AnnotationBarAction::DeleteSelectedAnnotations => {
                self.editing_text = None;
                self.delete_selected();
            }
            AnnotationBarAction::CommitTextEdit => {
                self.commit_text_edit();
            }
        }
    }

    pub fn set_selected_annotations_font_size(&mut self, target_px: f32) {
        let mut ids = self.selected_annotations.clone();
        if let Some(ref ed) = self.editing_text {
            ids.insert(ed.annotation_id);
        }
        let any_editable = self
            .annotations
            .iter()
            .any(|a| ids.contains(&a.id) && a.font_size().is_some());
        if !any_editable {
            return;
        }
        self.record_history();
        for ann in &mut self.annotations {
            if ids.contains(&ann.id) {
                ann.set_font_size(target_px);
            }
        }
        sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
    }

    pub fn adjust_selected_annotations_font_size(&mut self, delta_px: f32) {
        let mut ids = self.selected_annotations.clone();
        if let Some(ref ed) = self.editing_text {
            ids.insert(ed.annotation_id);
        }
        let any_editable = self
            .annotations
            .iter()
            .any(|a| ids.contains(&a.id) && a.font_size().is_some());
        if !any_editable {
            return;
        }
        self.record_history();
        for ann in &mut self.annotations {
            if ids.contains(&ann.id) {
                ann.adjust_font_size(delta_px);
            }
        }
        sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
    }

    pub fn open_text_editor_for(&mut self, ann_id: AnnotationId) {
        if self.editing_text.as_ref().map(|e| e.annotation_id) == Some(ann_id) {
            return;
        }
        self.commit_text_edit();

        if let Some(ann) = self.annotations.iter().find(|a| a.id == ann_id) {
            if let Some(txt) = ann.editable_text() {
                let is_sticky = matches!(ann.kind, AnnotationKind::StickyNote { .. });
                let char_len = txt.chars().count();
                let initial_text = txt.to_string();
                self.selected.clear();
                self.selected_annotations.clear();
                self.selected_annotations.insert(ann_id);
                self.editing_text = Some(ActiveTextEdit {
                    annotation_id: ann_id,
                    cursor_chars: char_len,
                    selection_anchor: if char_len > 0 { Some(0) } else { None },
                    snapshot_recorded: false,
                    initial_text,
                    is_sticky,
                });
            }
        }
    }

    pub fn commit_text_edit(&mut self) {
        if let Some(ed) = self.editing_text.take() {
            if let Some(ann) = self
                .annotations
                .iter_mut()
                .find(|a| a.id == ed.annotation_id)
            {
                let curr = ann.editable_text().unwrap_or("").to_string();
                if curr.trim().is_empty() {
                    let placeholder = if ed.is_sticky {
                        "Заметка".to_string()
                    } else {
                        "Подпись".to_string()
                    };
                    ann.set_text(placeholder);
                }
            }
            sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
        }
    }

    fn adaptive_font_step(curr_font: f32) -> f32 {
        if curr_font >= 96.0 {
            16.0
        } else if curr_font >= 40.0 {
            6.0
        } else {
            2.0
        }
    }

    fn delete_selected_range(
        chars: &mut Vec<char>,
        cursor: &mut usize,
        anchor: &mut Option<usize>,
    ) -> bool {
        if let Some(a) = *anchor {
            let a_clamped = a.min(chars.len());
            let c_clamped = (*cursor).min(chars.len());
            if a_clamped != c_clamped {
                let lo = a_clamped.min(c_clamped);
                let hi = a_clamped.max(c_clamped);
                chars.drain(lo..hi);
                *cursor = lo;
                *anchor = None;
                return true;
            }
        }
        *anchor = None;
        false
    }

    fn move_cursor_with_shift(
        cursor: &mut usize,
        anchor: &mut Option<usize>,
        new_pos: usize,
        shift: bool,
    ) {
        if shift {
            let start = anchor.unwrap_or(*cursor);
            *cursor = new_pos;
            *anchor = if start == new_pos { None } else { Some(start) };
        } else {
            *cursor = new_pos;
            *anchor = None;
        }
    }

    fn word_step_left(chars: &[char], from: usize) -> usize {
        let mut p = from.min(chars.len());
        while p > 0 && chars[p - 1].is_whitespace() {
            p -= 1;
        }
        while p > 0 && !chars[p - 1].is_whitespace() {
            p -= 1;
        }
        p
    }

    fn word_step_right(chars: &[char], from: usize) -> usize {
        let mut p = from.min(chars.len());
        while p < chars.len() && !chars[p].is_whitespace() {
            p += 1;
        }
        while p < chars.len() && chars[p].is_whitespace() {
            p += 1;
        }
        p
    }

    fn compute_editing_wrapped_lines(
        &self,
        ann: &AnnotationItem,
    ) -> Option<(Vec<crate::canvas::annotations::WrappedTextLine>, f32)> {
        match &ann.kind {
            AnnotationKind::StickyNote {
                position,
                size,
                text,
                font_size,
                ..
            } => {
                let rect = self.camera.world_rect_to_screen(*position, *size);
                let m = compute_sticky_render_metrics(rect, *font_size, self.camera.zoom);
                let lines = wrap_text_lines_with_usable_width(
                    text,
                    Some(m.usable_width_world),
                    m.effective_font_world,
                );
                Some((lines, m.effective_font_world))
            }
            AnnotationKind::PlainText {
                position,
                text,
                font_size,
                ..
            } => {
                let scr = self.camera.world_to_screen(*position);
                let m = compute_plain_text_render_metrics(scr, *font_size, self.camera.zoom);
                let lines =
                    wrap_text_lines_with_usable_width(text, None, m.effective_font_world);
                Some((lines, m.effective_font_world))
            }
            _ => None,
        }
    }

    fn hit_test_editing_char_index(&self, ann_id: AnnotationId, world_pt: Vec2) -> Option<usize> {
        let ann = self.annotations.iter().find(|a| a.id == ann_id)?;
        let screen_pt = self.camera.world_to_screen(world_pt);
        let safe_zoom = self.camera.zoom.max(1e-4);

        match &ann.kind {
            AnnotationKind::StickyNote {
                position,
                size,
                text,
                font_size,
                ..
            } => {
                let rect = self.camera.world_rect_to_screen(*position, *size);
                let m = compute_sticky_render_metrics(rect, *font_size, self.camera.zoom);
                let lines = wrap_text_lines_with_usable_width(
                    text,
                    Some(m.usable_width_world),
                    m.effective_font_world,
                );
                let local_x_world = (screen_pt.x - m.start_x_screen) / safe_zoom;
                let local_y_world = (screen_pt.y - m.start_y_screen) / safe_zoom;
                Some(hit_test_caret_char_index(
                    &lines,
                    local_x_world,
                    local_y_world,
                    m.effective_font_world,
                ))
            }
            AnnotationKind::PlainText {
                position,
                text,
                font_size,
                ..
            } => {
                let scr_pos = self.camera.world_to_screen(*position);
                let m = compute_plain_text_render_metrics(scr_pos, *font_size, self.camera.zoom);
                let lines =
                    wrap_text_lines_with_usable_width(text, None, m.effective_font_world);
                let local_x_world = (screen_pt.x - m.start_x_screen) / safe_zoom;
                let local_y_world = (screen_pt.y - m.start_y_screen) / safe_zoom;
                Some(hit_test_caret_char_index(
                    &lines,
                    local_x_world,
                    local_y_world,
                    m.effective_font_world,
                ))
            }
            _ => None,
        }
    }

    /// Прямой `In-Place` обработчик ввода с клавиатуры внутри активного стикера или текстовой подписи:
    /// поддерживает выделение диапазона (`Shift + стрелки / Home / End`), переходы и удаление по словам (`Ctrl`),
    /// редактирование с обеих сторон от курсора (`Backspace` / `Delete`) и буфер обмена для выделенного фрагмента.
    pub fn handle_inplace_text_key(
        &mut self,
        key: &Key,
        physical: Physical,
        modifiers: Modifiers,
        typed_text: Option<&str>,
    ) -> bool {
        let Some(ed) = self.editing_text.clone() else {
            return false;
        };

        let Some((current_str, curr_font)) = self
            .annotations
            .iter()
            .find(|a| a.id == ed.annotation_id)
            .and_then(|a| Some((a.editable_text()?.to_string(), a.font_size()?)))
        else {
            self.editing_text = None;
            return false;
        };

        let mut chars: Vec<char> = current_str.chars().collect();
        let mut cursor = ed.cursor_chars.min(chars.len());
        let mut anchor = ed.selection_anchor.map(|a| a.min(chars.len()));
        if anchor == Some(cursor) {
            anchor = None;
        }
        let mut snapshot_recorded = ed.snapshot_recorded;
        let mut text_mutated = false;
        let shift = modifiers.shift();

        if modifiers.control() {
            match key {
                Key::Named(Named::Enter) => {
                    self.commit_text_edit();
                    return true;
                }
                Key::Named(Named::Backspace) => {
                    if !chars.is_empty() {
                        if !snapshot_recorded {
                            self.record_history();
                            snapshot_recorded = true;
                        }
                        if !Self::delete_selected_range(&mut chars, &mut cursor, &mut anchor)
                            && cursor > 0
                        {
                            let target = Self::word_step_left(&chars, cursor);
                            chars.drain(target..cursor);
                            cursor = target;
                        }
                        text_mutated = true;
                    }
                }
                Key::Named(Named::Delete) => {
                    if !chars.is_empty() {
                        if !snapshot_recorded {
                            self.record_history();
                            snapshot_recorded = true;
                        }
                        if !Self::delete_selected_range(&mut chars, &mut cursor, &mut anchor)
                            && cursor < chars.len()
                        {
                            let target = Self::word_step_right(&chars, cursor);
                            chars.drain(cursor..target);
                        }
                        text_mutated = true;
                    }
                }
                Key::Named(Named::ArrowLeft) => {
                    let target = Self::word_step_left(&chars, cursor);
                    Self::move_cursor_with_shift(&mut cursor, &mut anchor, target, shift);
                }
                Key::Named(Named::ArrowRight) => {
                    let target = Self::word_step_right(&chars, cursor);
                    Self::move_cursor_with_shift(&mut cursor, &mut anchor, target, shift);
                }
                Key::Named(Named::Home) => {
                    Self::move_cursor_with_shift(&mut cursor, &mut anchor, 0, shift);
                }
                Key::Named(Named::End) => {
                    let end_pos = chars.len();
                    Self::move_cursor_with_shift(&mut cursor, &mut anchor, end_pos, shift);
                }
                _ => {
                    if let Some(cmd) = normalize_shortcut_key(key, physical) {
                        match cmd {
                            'a' => {
                                if !chars.is_empty() {
                                    anchor = Some(0);
                                    cursor = chars.len();
                                }
                            }
                            'c' => {
                                let to_copy = if let Some(a) = anchor.filter(|&a| a != cursor) {
                                    let lo = a.min(cursor);
                                    let hi = a.max(cursor);
                                    chars[lo..hi].iter().collect::<String>()
                                } else {
                                    current_str.clone()
                                };
                                if let Ok(mut cb) = arboard::Clipboard::new() {
                                    let _ = cb.set_text(to_copy);
                                }
                            }
                            'x' => {
                                let has_sel = anchor.map_or(false, |a| a != cursor);
                                let to_cut = if has_sel {
                                    let a = anchor.unwrap();
                                    let lo = a.min(cursor);
                                    let hi = a.max(cursor);
                                    chars[lo..hi].iter().collect::<String>()
                                } else {
                                    current_str.clone()
                                };
                                if let Ok(mut cb) = arboard::Clipboard::new() {
                                    let _ = cb.set_text(to_cut);
                                }
                                if !chars.is_empty() {
                                    if !snapshot_recorded {
                                        self.record_history();
                                        snapshot_recorded = true;
                                    }
                                    if !Self::delete_selected_range(
                                        &mut chars,
                                        &mut cursor,
                                        &mut anchor,
                                    ) {
                                        chars.clear();
                                        cursor = 0;
                                    }
                                    text_mutated = true;
                                }
                            }
                            'v' => {
                                if let Ok(mut cb) = arboard::Clipboard::new() {
                                    if let Ok(pasted) = cb.get_text() {
                                        let clean =
                                            pasted.replace("\r\n", "\n").replace('\r', "\n");
                                        if !clean.is_empty() {
                                            if !snapshot_recorded {
                                                self.record_history();
                                                snapshot_recorded = true;
                                            }
                                            Self::delete_selected_range(
                                                &mut chars,
                                                &mut cursor,
                                                &mut anchor,
                                            );
                                            for ch in clean.chars() {
                                                chars.insert(cursor, ch);
                                                cursor += 1;
                                            }
                                            text_mutated = true;
                                        }
                                    }
                                }
                            }
                            '=' => {
                                let step = Self::adaptive_font_step(curr_font);
                                self.adjust_selected_annotations_font_size(step);
                                return true;
                            }
                            '-' => {
                                let step = Self::adaptive_font_step(curr_font);
                                self.adjust_selected_annotations_font_size(-step);
                                return true;
                            }
                            'z' => {
                                if modifiers.shift() {
                                    self.redo();
                                } else {
                                    self.undo();
                                }
                                return true;
                            }
                            'y' => {
                                self.redo();
                                return true;
                            }
                            _ => {}
                        }
                    }
                }
            }

            if text_mutated {
                self.finish_inplace_char_mutation(
                    ed.annotation_id,
                    &chars,
                    cursor,
                    anchor,
                    snapshot_recorded,
                    ed.initial_text,
                    ed.is_sticky,
                );
            } else if let Some(ref mut active) = self.editing_text {
                active.cursor_chars = cursor;
                active.selection_anchor = anchor;
                active.snapshot_recorded = snapshot_recorded;
            }
            return true;
        }

        match key {
            Key::Named(Named::Escape) => {
                self.commit_text_edit();
                return true;
            }
            Key::Named(Named::Enter) => {
                if !snapshot_recorded {
                    self.record_history();
                    snapshot_recorded = true;
                }
                Self::delete_selected_range(&mut chars, &mut cursor, &mut anchor);
                chars.insert(cursor, '\n');
                cursor += 1;
                text_mutated = true;
            }
            Key::Named(Named::Backspace) => {
                let has_sel = anchor.map_or(false, |a| a != cursor);
                if has_sel || cursor > 0 {
                    if !snapshot_recorded {
                        self.record_history();
                        snapshot_recorded = true;
                    }
                    if !Self::delete_selected_range(&mut chars, &mut cursor, &mut anchor)
                        && cursor > 0
                    {
                        chars.remove(cursor - 1);
                        cursor -= 1;
                    }
                    text_mutated = true;
                }
            }
            Key::Named(Named::Delete) => {
                let has_sel = anchor.map_or(false, |a| a != cursor);
                if has_sel || cursor < chars.len() {
                    if !snapshot_recorded {
                        self.record_history();
                        snapshot_recorded = true;
                    }
                    if !Self::delete_selected_range(&mut chars, &mut cursor, &mut anchor)
                        && cursor < chars.len()
                    {
                        chars.remove(cursor);
                    }
                    text_mutated = true;
                }
            }
            Key::Named(Named::ArrowLeft) => {
                if !shift {
                    if let Some(a) = anchor.filter(|&a| a != cursor) {
                        cursor = a.min(cursor);
                        anchor = None;
                    } else {
                        cursor = cursor.saturating_sub(1);
                    }
                } else {
                    let target = cursor.saturating_sub(1);
                    Self::move_cursor_with_shift(&mut cursor, &mut anchor, target, true);
                }
            }
            Key::Named(Named::ArrowRight) => {
                if !shift {
                    if let Some(a) = anchor.filter(|&a| a != cursor) {
                        cursor = a.max(cursor);
                        anchor = None;
                    } else if cursor < chars.len() {
                        cursor += 1;
                    }
                } else {
                    let target = (cursor + 1).min(chars.len());
                    Self::move_cursor_with_shift(&mut cursor, &mut anchor, target, true);
                }
            }
            Key::Named(Named::ArrowUp) => {
                let target = self
                    .annotations
                    .iter()
                    .find(|a| a.id == ed.annotation_id)
                    .and_then(|a| self.compute_editing_wrapped_lines(a))
                    .map(|(lines, eff_font)| {
                        let (line_idx, caret_x) =
                            locate_caret_in_wrapped_lines(&lines, cursor, eff_font);
                        if line_idx > 0 {
                            let line_step = eff_font * 1.30;
                            hit_test_caret_char_index(
                                &lines,
                                caret_x,
                                (line_idx - 1) as f32 * line_step + eff_font * 0.2,
                                eff_font,
                            )
                        } else {
                            0
                        }
                    })
                    .unwrap_or(0);
                Self::move_cursor_with_shift(&mut cursor, &mut anchor, target, shift);
            }
            Key::Named(Named::ArrowDown) => {
                let end_len = chars.len();
                let target = self
                    .annotations
                    .iter()
                    .find(|a| a.id == ed.annotation_id)
                    .and_then(|a| self.compute_editing_wrapped_lines(a))
                    .map(|(lines, eff_font)| {
                        let (line_idx, caret_x) =
                            locate_caret_in_wrapped_lines(&lines, cursor, eff_font);
                        if line_idx + 1 < lines.len() {
                            let line_step = eff_font * 1.30;
                            hit_test_caret_char_index(
                                &lines,
                                caret_x,
                                (line_idx + 1) as f32 * line_step + eff_font * 0.2,
                                eff_font,
                            )
                        } else {
                            end_len
                        }
                    })
                    .unwrap_or(end_len);
                Self::move_cursor_with_shift(&mut cursor, &mut anchor, target, shift);
            }
            Key::Named(Named::Home) => {
                let mut target = cursor;
                while target > 0 && chars[target - 1] != '\n' {
                    target -= 1;
                }
                Self::move_cursor_with_shift(&mut cursor, &mut anchor, target, shift);
            }
            Key::Named(Named::End) => {
                let mut target = cursor;
                while target < chars.len() && chars[target] != '\n' {
                    target += 1;
                }
                Self::move_cursor_with_shift(&mut cursor, &mut anchor, target, shift);
            }
            Key::Named(Named::Space) => {
                if !snapshot_recorded {
                    self.record_history();
                    snapshot_recorded = true;
                }
                Self::delete_selected_range(&mut chars, &mut cursor, &mut anchor);
                chars.insert(cursor, ' ');
                cursor += 1;
                text_mutated = true;
            }
            _ => {
                if !modifiers.alt() {
                    if let Some(s) = typed_text.filter(|t| !t.is_empty()) {
                        let printable: Vec<char> =
                            s.chars().filter(|c| !c.is_control()).collect();
                        if !printable.is_empty() {
                            if !snapshot_recorded {
                                self.record_history();
                                snapshot_recorded = true;
                            }
                            Self::delete_selected_range(&mut chars, &mut cursor, &mut anchor);
                            for ch in printable {
                                chars.insert(cursor, ch);
                                cursor += 1;
                            }
                            text_mutated = true;
                        }
                    }
                }
            }
        }

        if text_mutated {
            self.finish_inplace_char_mutation(
                ed.annotation_id,
                &chars,
                cursor,
                anchor,
                snapshot_recorded,
                ed.initial_text,
                ed.is_sticky,
            );
        } else if let Some(ref mut active) = self.editing_text {
            active.cursor_chars = cursor;
            active.selection_anchor = anchor;
            active.snapshot_recorded = snapshot_recorded;
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_inplace_char_mutation(
        &mut self,
        ann_id: AnnotationId,
        chars: &[char],
        cursor: usize,
        selection_anchor: Option<usize>,
        snapshot_recorded: bool,
        initial_text: String,
        is_sticky: bool,
    ) {
        let updated: String = chars.iter().collect();
        if let Some(ann) = self.annotations.iter_mut().find(|a| a.id == ann_id) {
            ann.set_text(updated);
        }
        sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
        self.mark_edited();
        self.editing_text = Some(ActiveTextEdit {
            annotation_id: ann_id,
            cursor_chars: cursor,
            selection_anchor,
            snapshot_recorded,
            initial_text,
            is_sticky,
        });
    }

    pub fn toggle_magnetic_snap(&mut self) {
        self.magnetic_snap_enabled = !self.magnetic_snap_enabled;
        self.clear_active_drag_guides();
        let state_str = if self.magnetic_snap_enabled {
            "Магнитное выравнивание включено (Alt — свободный сдвиг)"
        } else {
            "Магнитное выравнивание выключено (свободный режим PureRef)"
        };
        self.last_status = Some(state_str.to_string());
    }

    pub fn toggle_crop_mode(&mut self) {
        self.commit_text_edit();
        if self.active_crop_id.take().is_some() {
            self.last_status = Some("Обрезка применена (исходные пиксели сохранены)".to_string());
            return;
        }
        if let Some(primary) = self.primary_selected_item() {
            let id = primary.id;
            self.selected.clear();
            self.selected_annotations.clear();
            self.selected.insert(id);
            self.active_crop_id = Some(id);
            self.last_status = Some(
                "Режим обрезки: потяните края рамки · C / Enter — готово · 0 — сброс к оригиналу"
                    .to_string(),
            );
        }
    }

    pub fn rotate_selected_by(&mut self, delta_deg: f32) {
        if self.selected.is_empty() {
            return;
        }
        self.active_crop_id = None;
        self.record_history();
        for item in &mut self.items {
            if self.selected.contains(&item.id) {
                item.rotate_by_deg(delta_deg);
            }
        }
        sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
    }

    pub fn flip_selected_horizontal(&mut self) {
        if self.selected.is_empty() {
            return;
        }
        self.record_history();
        for item in &mut self.items {
            if self.selected.contains(&item.id) {
                item.toggle_flip_x();
            }
        }
    }

    pub fn flip_selected_vertical(&mut self) {
        if self.selected.is_empty() {
            return;
        }
        self.record_history();
        for item in &mut self.items {
            if self.selected.contains(&item.id) {
                item.toggle_flip_y();
            }
        }
    }

    pub fn reset_selected_transforms(&mut self) {
        if self.selected.is_empty() {
            return;
        }
        self.active_crop_id = None;
        self.record_history();
        let mut count = 0usize;
        for item in &mut self.items {
            if self.selected.contains(&item.id) && item.has_nondestructive_transform() {
                item.reset_transforms();
                count += 1;
            }
        }
        sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
        if count > 0 {
            self.last_status = Some("Трансформации и обрезка сброшены к оригиналу".to_string());
        }
    }

    /// Атомарно вставляет подготовленный пакет карточек и обновляет `dedup_registry` ПОСЛЕ записи снимка `Undo`,
    /// чтобы `Ctrl + Z` возвращал реестр дублей в исходное состояние.
    pub fn insert_prepared_batch_with_registry(
        &mut self,
        assets: Vec<PreparedCanvasAsset>,
        updated_registry: DedupRegistry,
        anchor_world: Option<Vec2>,
        focus_after_insert: bool,
    ) -> usize {
        if assets.is_empty() {
            self.dedup_registry = Arc::new(updated_registry);
            return 0;
        }
        let added = self.insert_prepared_batch(assets, anchor_world, focus_after_insert);
        self.dedup_registry = Arc::new(updated_registry);
        added
    }

    pub fn insert_prepared_batch(
        &mut self,
        assets: Vec<PreparedCanvasAsset>,
        anchor_world: Option<Vec2>,
        focus_after_insert: bool,
    ) -> usize {
        if assets.is_empty() {
            return 0;
        }

        self.commit_text_edit();
        self.active_crop_id = None;
        self.record_history();
        let was_empty = self.items.is_empty() && self.annotations.is_empty();

        let sizes: Vec<Vec2> = assets
            .iter()
            .map(|a| initial_canvas_display_size(a.original_dims.0, a.original_dims.1))
            .collect();

        let group_keys: Vec<String> = assets.iter().map(|a| source_group_key(&a.source)).collect();
        let (local_positions, batch_size) = compute_grouped_drop_grid_local(
            &sizes,
            &group_keys,
            DEFAULT_LAYOUT_GAP,
            GROUP_LAYOUT_GAP,
        );

        let batch_offset = if let Some(anchor) = anchor_world {
            anchor - batch_size * 0.5
        } else if was_empty {
            self.camera.viewport_center_world() - batch_size * 0.5
        } else {
            let (_, board_max) = self.world_bounds().unwrap_or((Vec2::ZERO, Vec2::ZERO));
            Vec2::new(
                board_max.x + GROUP_LAYOUT_GAP,
                self.camera.viewport_center_world().y - batch_size.y * 0.5,
            )
        };

        let positions: Vec<Vec2> = local_positions
            .into_iter()
            .map(|p| p + batch_offset)
            .collect();

        self.selected.clear();
        self.selected_annotations.clear();
        let mut added = 0usize;

        for ((asset, pos), size) in assets.into_iter().zip(positions).zip(sizes) {
            let id = self.next_id;
            self.next_id += 1;
            let z = self.next_z;
            self.next_z += 1;

            let mut item = CanvasItem::new(
                id,
                asset.source,
                pos,
                size,
                asset.original_dims,
                asset.file_size_bytes,
                z,
                asset.lod,
            );
            item.dedup_fp = asset.dedup_fp;
            self.items.push(item);
            self.selected.insert(id);
            added += 1;
        }

        self.camera.clear_focus_memory();
        self.tile_cache.invalidate_all_layout();
        self.tile_cache.ensure_spatial_index(&self.items);

        if was_empty || focus_after_insert {
            self.fit_all_or_selection(true);
        }

        added
    }

    /// Удаляет все выделенные фотографии и/или пометки с холста по `Backspace` / `Delete`.
    pub fn delete_selected(&mut self) -> usize {
        if self.selected.is_empty() && self.selected_annotations.is_empty() {
            return 0;
        }
        self.commit_text_edit();
        self.active_crop_id = None;
        self.clear_active_drag_guides();
        sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
        self.record_history();

        let before_imgs = self.items.len();
        let before_anns = self.annotations.len();

        self.items.retain(|it| !self.selected.contains(&it.id));
        self.annotations
            .retain(|ann| !self.selected_annotations.contains(&ann.id));
        self.cleanup_singleton_groups();

        bake_orphaned_arrow_endpoints(&mut self.annotations, &self.items);

        let removed = before_imgs.saturating_sub(self.items.len())
            + before_anns.saturating_sub(self.annotations.len());
        self.selected.clear();
        self.selected_annotations.clear();
        self.camera.clear_focus_memory();

        self.rebuild_dedup_registry_from_current_items();
        self.tile_cache.invalidate_all_layout();
        self.tile_cache.ensure_spatial_index(&self.items);

        self.last_status = Some(format!(
            "Удалено с холста: {} (Ctrl+Z — вернуть · исходные файлы сохранены)",
            removed
        ));
        removed
    }

    /// Мгновенно пересобирает реестр анти-дублей строго в оперативной памяти по кэшированным `dedup_fp`
    /// (ноль чтений диска на UI-потоке даже на холстах с 1 000+ картинок!).
    fn rebuild_dedup_registry_from_current_items(&mut self) {
        let mut fresh = DedupRegistry::new();
        for item in &mut self.items {
            if item.missing_source {
                continue;
            }
            if item.dedup_fp.visual_phash.is_none() && !item.lod.is_placeholder {
                let bmp = &item.lod.thumb_bmp;
                if bmp.width > 1 && bmp.height > 1 {
                    item.dedup_fp.visual_phash =
                        Some(compute_dct_phash(&bmp.rgba, bmp.width, bmp.height));
                }
            }
            fresh.register_fingerprint(item.dedup_fp);
        }
        self.dedup_registry = Arc::new(fresh);
    }

    /// Очищает уже размещённые на холсте карточки от дубликатов (с записью в `Undo` и сохранением оригиналов на диске).
    pub fn deduplicate_existing_items(&mut self) -> usize {
        if self.items.len() < 2 {
            return 0;
        }
        let effective_mode = if self.dedup_mode == DedupMode::Off {
            DedupMode::ExactAndVisual
        } else {
            self.dedup_mode
        };

        let mut fresh_reg = DedupRegistry::new();
        let mut remove_ids = HashSet::new();

        for item in &mut self.items {
            if item.missing_source {
                continue;
            }
            if item.dedup_fp.exact_hash.is_none() {
                if let Ok(raw) = item.source.read_bytes() {
                    item.dedup_fp.exact_hash = Some(compute_blake3(&raw));
                }
            }
            if item.dedup_fp.visual_phash.is_none() && !item.lod.is_placeholder {
                let bmp = &item.lod.thumb_bmp;
                if bmp.width > 1 && bmp.height > 1 {
                    item.dedup_fp.visual_phash =
                        Some(compute_dct_phash(&bmp.rgba, bmp.width, bmp.height));
                }
            }
            if !fresh_reg.accept_fingerprint(effective_mode, item.dedup_fp) {
                remove_ids.insert(item.id);
            }
        }

        if remove_ids.is_empty() {
            self.last_status = Some("Повторяющихся фото на холсте не обнаружено".to_string());
            return 0;
        }

        self.commit_text_edit();
        self.active_crop_id = None;
        sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
        self.record_history();

        let removed = remove_ids.len();
        self.items.retain(|it| !remove_ids.contains(&it.id));
        self.selected.retain(|id| !remove_ids.contains(id));
        self.cleanup_singleton_groups();
        bake_orphaned_arrow_endpoints(&mut self.annotations, &self.items);
        self.dedup_registry = Arc::new(fresh_reg);
        self.camera.clear_focus_memory();
        self.tile_cache.invalidate_all_layout();
        self.tile_cache.ensure_spatial_index(&self.items);

        self.last_status = Some(format!(
            "Убрано дубликатов с холста: {} (Ctrl+Z — вернуть)",
            removed
        ));
        removed
    }

    pub fn select_all(&mut self) {
        self.commit_text_edit();
        self.active_crop_id = None;
        self.selected = self.items.iter().map(|it| it.id).collect();
        self.selected_annotations = self.annotations.iter().map(|a| a.id).collect();
    }

    pub fn bring_selected_to_front(&mut self) {
        if self.selected.is_empty() && self.selected_annotations.is_empty() {
            return;
        }
        self.record_history();
        for item in &mut self.items {
            if self.selected.contains(&item.id) {
                item.z_index = self.next_z;
                self.next_z += 1;
            }
        }
        for ann in &mut self.annotations {
            if self.selected_annotations.contains(&ann.id) {
                ann.z_index = self.next_z;
                self.next_z += 1;
            }
        }
    }

    pub fn send_selected_to_back(&mut self) {
        if self.selected.is_empty() && self.selected_annotations.is_empty() {
            return;
        }
        self.record_history();
        let min_img_z = self.items.iter().map(|it| it.z_index).min().unwrap_or(0);
        let min_ann_z = self
            .annotations
            .iter()
            .map(|a| a.z_index)
            .min()
            .unwrap_or(0);
        let min_z = min_img_z.min(min_ann_z);
        let mut cursor_z = min_z - (self.total_selected_count() as i64);

        for item in &mut self.items {
            if self.selected.contains(&item.id) {
                item.z_index = cursor_z;
                cursor_z += 1;
            }
        }
        for ann in &mut self.annotations {
            if self.selected_annotations.contains(&ann.id) {
                ann.z_index = cursor_z;
                cursor_z += 1;
            }
        }
    }

    /// Возвращает все `id` карточек, входящих в пользовательскую группу `gid`.
    fn group_member_ids(&self, gid: CanvasGroupId) -> Vec<CanvasItemId> {
        self.items
            .iter()
            .filter(|it| it.group_id == Some(gid))
            .map(|it| it.id)
            .collect()
    }

    /// Проверяет, можно ли сгруппировать текущее выделение:
    /// нужно >= 2 карточек, причём они не должны уже все целиком принадлежать одной и той же группе.
    pub fn can_group_selection(&self) -> bool {
        if self.selected.len() < 2 {
            return false;
        }
        let mut first_gid: Option<Option<CanvasGroupId>> = None;
        for item in &self.items {
            if !self.selected.contains(&item.id) {
                continue;
            }
            match first_gid {
                None => first_gid = Some(item.group_id),
                Some(prev) => {
                    if prev != item.group_id || prev.is_none() {
                        return true;
                    }
                }
            }
        }
        matches!(first_gid, Some(None))
    }

    /// Проверяет, есть ли среди выделенных карточек (или в текущей открытой группе) группа для разгруппировки.
    pub fn can_ungroup_selection(&self) -> bool {
        self.entered_group_id.is_some()
            || self
                .items
                .iter()
                .any(|it| self.selected.contains(&it.id) && it.group_id.is_some())
    }

    /// Объединяет выделенные карточки в единую пользовательскую группу (`Ctrl+G` / ПКМ -> «Сгруппировать»).
    pub fn group_selected(&mut self) -> bool {
        if !self.can_group_selection() {
            return false;
        }
        self.commit_text_edit();
        self.active_crop_id = None;
        self.record_history();

        let gid = self.next_group_id;
        self.next_group_id += 1;

        let mut count = 0usize;
        for item in &mut self.items {
            if self.selected.contains(&item.id) {
                item.group_id = Some(gid);
                count += 1;
            }
        }
        self.entered_group_id = None;
        self.cleanup_singleton_groups();

        self.last_status = Some(format!(
            "Сгруппировано фото: {} (1 клик — вся группа, 2 клика — внутрь группы)",
            count
        ));
        true
    }

    /// Разбирает выделенную группу (или открытую двойным кликом группу) обратно на отдельные карточки (`Ctrl+Shift+G` / ПКМ).
    pub fn ungroup_selected(&mut self) -> bool {
        let mut target_groups: HashSet<CanvasGroupId> = self
            .items
            .iter()
            .filter(|it| self.selected.contains(&it.id))
            .filter_map(|it| it.group_id)
            .collect();
        if let Some(entered) = self.entered_group_id {
            target_groups.insert(entered);
        }
        if target_groups.is_empty() {
            return false;
        }

        self.commit_text_edit();
        self.active_crop_id = None;
        self.record_history();

        let mut released = 0usize;
        for item in &mut self.items {
            if let Some(gid) = item.group_id {
                if target_groups.contains(&gid) {
                    item.group_id = None;
                    released += 1;
                }
            }
        }
        self.entered_group_id = None;

        self.last_status = Some(format!(
            "Разгруппировано фото: {} (Ctrl+Z — вернуть группу)",
            released
        ));
        true
    }

    /// Выходит из режима редактирования внутри группы (`Esc` или ПКМ -> «Выйти из группы»),
    /// выделяя всю группу целиком как 1 объект.
    pub fn exit_entered_group(&mut self) -> bool {
        let Some(gid) = self.entered_group_id.take() else {
            return false;
        };
        let members = self.group_member_ids(gid);
        self.selected.clear();
        self.selected_annotations.clear();
        for id in members {
            self.selected.insert(id);
        }
        true
    }

    /// Автоматически расформировывает вырожденные группы, в которых после удаления/перегруппировки осталось < 2 карточек.
    fn cleanup_singleton_groups(&mut self) {
        let mut counts: HashMap<CanvasGroupId, usize> = HashMap::new();
        for item in &self.items {
            if let Some(gid) = item.group_id {
                *counts.entry(gid).or_insert(0) += 1;
            }
        }
        for item in &mut self.items {
            if let Some(gid) = item.group_id {
                if counts.get(&gid).copied().unwrap_or(0) < 2 {
                    item.group_id = None;
                }
            }
        }
        if let Some(entered) = self.entered_group_id {
            if counts.get(&entered).copied().unwrap_or(0) < 2 {
                self.entered_group_id = None;
            }
        }
    }

    pub fn arrange(&mut self, preset: ArrangePreset) {
        if self.items.len() < 2 {
            return;
        }
        self.active_crop_id = None;
        self.record_history();
        let changed = apply_arrangement(&mut self.items, &self.selected, preset, DEFAULT_LAYOUT_GAP);
        sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);

        if changed {
            self.camera.clear_focus_memory();
            self.tile_cache.invalidate_all_layout();
            self.tile_cache.ensure_spatial_index(&self.items);
            let pending_placeholders = self.items.iter().filter(|it| it.lod.is_placeholder).count();
            let pending_note = if pending_placeholders > 0 {
                format!(" · ещё догружаются: {}", pending_placeholders)
            } else {
                String::new()
            };
            match preset {
                ArrangePreset::ColorGradient => {
                    self.last_status = Some(format!(
                        "Сортировка по цвету: плавный градиент{} (Ctrl+Z — вернуть)",
                        pending_note
                    ));
                }
                ArrangePreset::ColorClusters => {
                    self.last_status = Some(format!(
                        "Сортировка по цвету: кучками по оттенкам{} (Ctrl+Z — вернуть)",
                        pending_note
                    ));
                }
                ArrangePreset::GroupedBySource => {
                    self.last_status = Some(
                        "Разложено кучками по папкам и архивам (Ctrl+Z — вернуть)".to_string(),
                    );
                }
                _ => {}
            }
        }
    }

    pub fn undo(&mut self) -> bool {
        self.commit_text_edit();
        if let Some(snap) = self.history.undo(
            &self.items,
            &self.selected,
            &self.annotations,
            &self.selected_annotations,
            &self.dedup_registry,
        ) {
            self.active_crop_id = None;
            self.entered_group_id = None;
            self.toolbar_drag_spawn = None;
            self.clear_active_drag_guides();
            self.items = snap.items;
            for it in &mut self.items {
                it.refresh_transform_cache(false);
            }
            self.selected = snap.selected;
            self.annotations = snap.annotations;
            self.selected_annotations = snap.selected_annotations;
            self.dedup_registry = snap.dedup_registry;
            sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
            self.mark_edited();
            self.last_status = Some("Отмена действия (Ctrl+Z)".to_string());
            true
        } else {
            self.last_status = Some("Нет действий для отмены".to_string());
            false
        }
    }

    pub fn redo(&mut self) -> bool {
        self.commit_text_edit();
        if let Some(snap) = self.history.redo(
            &self.items,
            &self.selected,
            &self.annotations,
            &self.selected_annotations,
            &self.dedup_registry,
        ) {
            self.active_crop_id = None;
            self.entered_group_id = None;
            self.toolbar_drag_spawn = None;
            self.clear_active_drag_guides();
            self.items = snap.items;
            for it in &mut self.items {
                it.refresh_transform_cache(false);
            }
            self.selected = snap.selected;
            self.annotations = snap.annotations;
            self.selected_annotations = snap.selected_annotations;
            self.dedup_registry = snap.dedup_registry;
            sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
            self.mark_edited();
            self.last_status = Some("Повтор действия (Ctrl+Y)".to_string());
            true
        } else {
            self.last_status = Some("Нет отменённых действий для повтора".to_string());
            false
        }
    }

    pub fn fit_all_or_selection(&mut self, force_all: bool) {
        let bounds = if !force_all && self.total_selected_count() > 0 {
            self.selection_bounds()
        } else {
            self.world_bounds()
        };
        if let Some((min, max)) = bounds {
            self.camera.clear_focus_memory();
            self.camera.fit_world_bounds(min, max, 48.0);
        }
    }

    pub fn toggle_focus_primary_selection(&mut self) {
        if let Some(item) = self.primary_selected_item() {
            let id = item.id;
            let (min, max) = item.aabb();
            self.camera.toggle_focus_item(id, min, max);
        } else if let Some(&aid) = self.selected_annotations.iter().next() {
            if let Some(ann) = self.annotations.iter().find(|a| a.id == aid) {
                let (min, max) = ann.resolved_aabb(&self.items, &self.annotations);
                self.camera.toggle_focus_item(1_000_000 + aid, min, max);
            }
        } else {
            self.fit_all_or_selection(true);
        }
    }

    pub fn world_bounds(&self) -> Option<(Vec2, Vec2)> {
        if self.items.is_empty() && self.annotations.is_empty() {
            return None;
        }
        let mut min = Vec2::splat(f32::INFINITY);
        let mut max = Vec2::splat(f32::NEG_INFINITY);
        for item in &self.items {
            let (imin, imax) = item.aabb();
            min = min.min(imin);
            max = max.max(imax);
        }
        for ann in &self.annotations {
            let (amin, amax) = ann.resolved_aabb(&self.items, &self.annotations);
            min = min.min(amin);
            max = max.max(amax);
        }
        Some((min, max))
    }

    pub fn selection_bounds(&self) -> Option<(Vec2, Vec2)> {
        let mut min = Vec2::splat(f32::INFINITY);
        let mut max = Vec2::splat(f32::NEG_INFINITY);
        let mut any = false;
        for item in &self.items {
            if self.selected.contains(&item.id) {
                let (imin, imax) = item.aabb();
                min = min.min(imin);
                max = max.max(imax);
                any = true;
            }
        }
        for ann in &self.annotations {
            if self.selected_annotations.contains(&ann.id) {
                let (amin, amax) = ann.resolved_aabb(&self.items, &self.annotations);
                min = min.min(amin);
                max = max.max(amax);
                any = true;
            }
        }
        any.then_some((min, max))
    }

    fn selected_photos_bounds(&self) -> Option<(Vec2, Vec2)> {
        let mut min = Vec2::splat(f32::INFINITY);
        let mut max = Vec2::splat(f32::NEG_INFINITY);
        let mut any = false;
        for item in &self.items {
            if self.selected.contains(&item.id) {
                let (imin, imax) = item.aabb();
                min = min.min(imin);
                max = max.max(imax);
                any = true;
            }
        }
        any.then_some((min, max))
    }

    /// Возвращает `true`, если на холсте ещё остались ленивые серые заглушки (как при мгновенном открытии 9-ГБ `.pur`),
    /// которым нужна фоновая подгрузка базового превью (`64 px` + `256 px`).
    pub fn has_pending_placeholder_lods(&self) -> bool {
        self.items.iter().any(CanvasItem::needs_initial_lod)
    }

    /// Возвращает `(готовых, всего)` для индикатора фоновой подгрузки превью в шапке, пока на доске есть заглушки.
    pub fn placeholder_lod_progress(&self) -> Option<(usize, usize)> {
        let total = self.items.len();
        if total == 0 {
            return None;
        }
        let pending = self
            .items
            .iter()
            .filter(|it| it.lod.is_placeholder && !it.initial_lod_failed && !it.missing_source)
            .count();
        if pending == 0 {
            None
        } else {
            Some((total.saturating_sub(pending), total))
        }
    }

    /// Мгновенно выгружает из VRAM невидимые и слишком мелкие текстуры `FullRes` и `Preview1024`
    /// (вызывается на каждый шаг зума/панорамирования без запуска тяжёлых дисковых чтений).
    pub fn evict_out_of_view_lod(&mut self) {
        let (vis_min, vis_max) = self.camera.visible_world_bounds();
        let vp_center = (vis_min + vis_max) * 0.5;
        let zoom = self.camera.zoom;
        let max_prev = self.max_preview_textures.max(16);

        for item in &mut self.items {
            let is_crop_target = self.active_crop_id == Some(item.id);
            let visible = is_crop_target || item.intersects_rect(vis_min, vis_max);
            let screen_max = item.size.x.max(item.size.y) * zoom;

            if !visible || screen_max <= 960.0 || item.has_nondestructive_transform() {
                item.full_res = None;
                item.full_res_loading = false;
            }

            if !visible || (!is_crop_target && screen_max <= 220.0) {
                item.preview_1024 = None;
                item.preview_1024_loading = false;
                if !visible && item.lod.in_memory_original.is_none() {
                    item.derived_cache.preview_entry = None;
                }
            }

            if item.micro_only_lod
                && !item.lod.is_placeholder
                && (!visible || (!is_crop_target && screen_max <= 58.0))
            {
                item.thumb_256 = None;
                item.thumb_256_loading = false;
            }
        }

        let mut active_prev_indices: Vec<(usize, f32)> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| {
                it.preview_1024.is_some()
                    || (it.lod.in_memory_original.is_none()
                        && it.derived_cache.preview_entry.is_some())
            })
            .map(|(idx, it)| (idx, (it.center() - vp_center).length_squared()))
            .collect();

        if active_prev_indices.len() > max_prev {
            active_prev_indices.sort_by(|a, b| b.1.total_cmp(&a.1));
            let excess = active_prev_indices.len() - max_prev;
            for &(idx, _) in active_prev_indices.iter().take(excess) {
                if self.active_crop_id == Some(self.items[idx].id) {
                    continue;
                }
                self.items[idx].preview_1024 = None;
                self.items[idx].preview_1024_loading = false;
                if self.items[idx].lod.in_memory_original.is_none() {
                    self.items[idx].derived_cache.preview_entry = None;
                }
            }
        }
    }

    /// Выделяет пачку до `max_batch` ленивых серых заглушек для сверхбыстрого параллельного прохода `<= 64 px`
    /// (сначала видимые на экране от центра наружу, затем ближайшие внеэкранные — так постепенно проявляются ВСЕ карточки доски).
    pub fn claim_micro64_batch(&mut self, max_batch: usize) -> Vec<LodUpgradeRequest> {
        if max_batch == 0 || self.items.is_empty() {
            return Vec::new();
        }
        let (vis_min, vis_max) = self.camera.visible_world_bounds();
        let vp_center = (vis_min + vis_max) * 0.5;

        let mut visible_ph: Vec<(usize, f32)> = Vec::new();
        let mut offscreen_ph: Vec<(usize, f32)> = Vec::new();

        for (idx, item) in self.items.iter().enumerate() {
            if !item.needs_initial_lod() {
                continue;
            }
            let dist_sq = (item.center() - vp_center).length_squared();
            if item.intersects_rect(vis_min, vis_max) {
                visible_ph.push((idx, dist_sq));
            } else {
                offscreen_ph.push((idx, dist_sq));
            }
        }

        visible_ph.sort_by(|a, b| a.1.total_cmp(&b.1));
        if visible_ph.len() < max_batch {
            offscreen_ph.sort_by(|a, b| a.1.total_cmp(&b.1));
        }

        let mut batch = Vec::with_capacity(max_batch);
        for (idx, _) in visible_ph.into_iter().chain(offscreen_ph.into_iter()) {
            if batch.len() >= max_batch {
                break;
            }
            let item = &mut self.items[idx];
            item.thumb_256_loading = true;
            batch.push(LodUpgradeRequest {
                item_id: item.id,
                source: item.source.clone(),
                target: LodUpgradeTarget::InitialMicro64,
                rotation_deg: item.rotation_deg,
                flip_x: item.flip_x,
                flip_y: item.flip_y,
                crop_uv: item.crop_uv,
                transform_key: item.transform_key(),
            });
        }

        batch
    }

    /// Управляет многоступенчатым бюджетом VRAM (`InitialLod`, `Thumb256`, `Preview1024` и `FullRes 1:1`):
    /// выгружает невидимые текстуры и возвращает не более `max_new_requests` приоритетных задач догрузки.
    pub fn reconcile_lod_budget(&mut self) -> Vec<LodUpgradeRequest> {
        self.reconcile_lod_budget_limited(16)
    }

    pub fn reconcile_lod_budget_limited(
        &mut self,
        max_new_requests: usize,
    ) -> Vec<LodUpgradeRequest> {
        self.reconcile_lod_budget_inner(max_new_requests, true)
    }

    /// Версия планировщика для рабочего цикла `app.rs`: обслуживает только чёткие ступени
    /// (`Thumb256` / `Preview1024` / `FullRes 1:1`), не дублируя `InitialLod`, которым занимается
    /// сверхбыстрая параллельная пачка `claim_micro64_batch`.
    pub fn reconcile_closeup_lod_budget_limited(
        &mut self,
        max_new_requests: usize,
    ) -> Vec<LodUpgradeRequest> {
        self.reconcile_lod_budget_inner(max_new_requests, false)
    }

    fn reconcile_lod_budget_inner(
        &mut self,
        max_new_requests: usize,
        include_initial_placeholders: bool,
    ) -> Vec<LodUpgradeRequest> {
        self.evict_out_of_view_lod();
        if max_new_requests == 0 {
            return Vec::new();
        }

        let (vis_min, vis_max) = self.camera.visible_world_bounds();
        let vp_center = (vis_min + vis_max) * 0.5;
        let zoom = self.camera.zoom;
        let max_thumb256 = (self.max_preview_textures.max(32) * 2).min(240);
        let max_prev = self.max_preview_textures.max(16);
        let max_full = self.max_full_res_textures.max(4);

        let mut active_thumb256_count = self
            .items
            .iter()
            .filter(|it| {
                it.micro_only_lod && !it.lod.is_placeholder && (it.thumb_256.is_some() || it.thumb_256_loading)
            })
            .count();
        let mut active_prev_count = self
            .items
            .iter()
            .filter(|it| {
                it.preview_1024.is_some()
                    || it.preview_1024_loading
                    || (it.lod.in_memory_original.is_none()
                        && it.derived_cache.preview_entry.is_some())
            })
            .count();
        let mut active_full_count = self
            .items
            .iter()
            .filter(|it| it.full_res.is_some() || it.full_res_loading)
            .count();

        // 1. Приоритет №1 — видимые на экране ленивые заглушки (`InitialLod`: от центра экрана наружу, как в PureRef),
        //    затем крупные видимые карточки на `Preview1024` / `FullRes`.
        let mut visible_placeholders: Vec<(usize, f32)> = Vec::new();
        let mut upgrade_candidates: Vec<(usize, f32, LodUpgradeTarget)> = Vec::new();

        for (idx, item) in self.items.iter().enumerate() {
            let is_crop_target = self.active_crop_id == Some(item.id);
            if !is_crop_target && !item.intersects_rect(vis_min, vis_max) {
                continue;
            }

            if item.needs_initial_lod() {
                if include_initial_placeholders {
                    let dist_sq = (item.center() - vp_center).length_squared();
                    visible_placeholders.push((idx, dist_sq));
                }
                continue;
            }

            let screen_area = (item.size.x * zoom) * (item.size.y * zoom);

            if is_crop_target
                && !item.lod.is_placeholder
                && item.preview_1024.is_none()
                && !item.preview_1024_loading
                && !item.missing_source
                && item.original_dims.0.max(item.original_dims.1) > 256
                && !matches!(item.source, MediaSource::Clipboard { .. })
            {
                upgrade_candidates.push((idx, f32::MAX, LodUpgradeTarget::Preview1024));
                continue;
            }

            let (_, upgrade_opt) = item.select_best_handle(zoom);
            if let Some(target) = upgrade_opt {
                if !matches!(
                    target,
                    LodUpgradeTarget::InitialLod | LodUpgradeTarget::InitialMicro64
                ) {
                    upgrade_candidates.push((idx, screen_area, target));
                }
            }
        }

        visible_placeholders.sort_by(|a, b| a.1.total_cmp(&b.1));
        upgrade_candidates.sort_by(|a, b| b.1.total_cmp(&a.1));

        let mut requests = Vec::with_capacity(max_new_requests);

        for (idx, _) in visible_placeholders {
            if requests.len() >= max_new_requests {
                break;
            }
            let item = &mut self.items[idx];
            item.thumb_256_loading = true;
            requests.push(LodUpgradeRequest {
                item_id: item.id,
                source: item.source.clone(),
                target: LodUpgradeTarget::InitialLod,
                rotation_deg: item.rotation_deg,
                flip_x: item.flip_x,
                flip_y: item.flip_y,
                crop_uv: item.crop_uv,
                transform_key: item.transform_key(),
            });
        }

        for (idx, _, target) in upgrade_candidates {
            if requests.len() >= max_new_requests {
                break;
            }
            match target {
                LodUpgradeTarget::InitialLod | LodUpgradeTarget::InitialMicro64 => {}
                LodUpgradeTarget::Thumb256 => {
                    if active_thumb256_count >= max_thumb256 {
                        continue;
                    }
                    let item = &mut self.items[idx];
                    item.thumb_256_loading = true;
                    active_thumb256_count += 1;
                    requests.push(LodUpgradeRequest {
                        item_id: item.id,
                        source: item.source.clone(),
                        target,
                        rotation_deg: item.rotation_deg,
                        flip_x: item.flip_x,
                        flip_y: item.flip_y,
                        crop_uv: item.crop_uv,
                        transform_key: item.transform_key(),
                    });
                }
                LodUpgradeTarget::FullRes => {
                    if active_full_count >= max_full {
                        continue;
                    }
                    let item = &mut self.items[idx];
                    item.full_res_loading = true;
                    active_full_count += 1;
                    requests.push(LodUpgradeRequest {
                        item_id: item.id,
                        source: item.source.clone(),
                        target,
                        rotation_deg: item.rotation_deg,
                        flip_x: item.flip_x,
                        flip_y: item.flip_y,
                        crop_uv: item.crop_uv,
                        transform_key: item.transform_key(),
                    });
                }
                LodUpgradeTarget::Preview1024 | LodUpgradeTarget::TransformedPreview1024 => {
                    if active_prev_count >= max_prev {
                        continue;
                    }
                    let item = &mut self.items[idx];
                    item.preview_1024_loading = true;
                    active_prev_count += 1;
                    requests.push(LodUpgradeRequest {
                        item_id: item.id,
                        source: item.source.clone(),
                        target,
                        rotation_deg: item.rotation_deg,
                        flip_x: item.flip_x,
                        flip_y: item.flip_y,
                        crop_uv: item.crop_uv,
                        transform_key: item.transform_key(),
                    });
                }
            }
        }

        // 2. Если всё видимое уже загружено — мягко догреваем до 2 ближайших внеэкранных заглушек,
        //    чтобы к моменту прокрутки они уже имели 64 px + средний тон.
        if include_initial_placeholders && requests.is_empty() {
            let bg_cap = max_new_requests.min(2);
            let mut offscreen_placeholders: Vec<(usize, f32)> = self
                .items
                .iter()
                .enumerate()
                .filter(|(_, it)| it.needs_initial_lod())
                .map(|(idx, it)| (idx, (it.center() - vp_center).length_squared()))
                .collect();
            if !offscreen_placeholders.is_empty() {
                offscreen_placeholders.sort_by(|a, b| a.1.total_cmp(&b.1));
                for (idx, _) in offscreen_placeholders.into_iter().take(bg_cap) {
                    let item = &mut self.items[idx];
                    item.thumb_256_loading = true;
                    requests.push(LodUpgradeRequest {
                        item_id: item.id,
                        source: item.source.clone(),
                        target: LodUpgradeTarget::InitialLod,
                        rotation_deg: item.rotation_deg,
                        flip_x: item.flip_x,
                        flip_y: item.flip_y,
                        crop_uv: item.crop_uv,
                        transform_key: item.transform_key(),
                    });
                }
            }
        }

        requests
    }

    /// Обрабатывает события GPU-холста: навигацию, магниты `rstar`, `Crop`/`Rotate`, `Drag & Drop` стикеров и `In-Place` текст.
    pub fn apply_widget_event(&mut self, event: CanvasWidgetEvent) -> bool {
        match event {
            CanvasWidgetEvent::SyncViewport(size) => {
                self.camera.sync_viewport_size(size);
                false
            }
            CanvasWidgetEvent::WheelZoom {
                cursor_screen,
                steps,
                viewport_size,
            } => {
                self.camera.sync_viewport_size(viewport_size);
                self.camera.zoom_at_cursor(cursor_screen, steps);
                true
            }
            CanvasWidgetEvent::Pan {
                delta_screen,
                viewport_size,
            } => {
                self.camera.sync_viewport_size(viewport_size);
                self.camera.pan(delta_screen);
                if self.space_pan_held {
                    self.space_pan_dragged = true;
                }
                true
            }
            CanvasWidgetEvent::SelectSingle { id, additive } => {
                self.commit_text_edit();
                if self.active_crop_id != Some(id) {
                    self.active_crop_id = None;
                }
                let clicked_group = self
                    .items
                    .iter()
                    .find(|it| it.id == id)
                    .and_then(|it| it.group_id);

                // Если пользователь был внутри группы, но кликнул по карточке вне её — выходим из группы
                if let Some(entered) = self.entered_group_id {
                    if clicked_group != Some(entered) {
                        self.entered_group_id = None;
                    }
                }

                // Логика Draw.io:
                // 1 клик по группе (когда не вошли внутрь неё) выбирает всю группу как 1 файл;
                // внутри группы (после 2× клика) 1 клик выбирает только конкретную карточку.
                let unit_ids: Vec<CanvasItemId> = match clicked_group {
                    Some(gid) if self.entered_group_id != Some(gid) => self.group_member_ids(gid),
                    _ => vec![id],
                };

                if additive {
                    let all_already_selected =
                        unit_ids.iter().all(|uid| self.selected.contains(uid));
                    if all_already_selected {
                        for uid in unit_ids {
                            self.selected.remove(&uid);
                        }
                    } else {
                        for uid in unit_ids {
                            self.selected.insert(uid);
                        }
                    }
                } else {
                    self.selected.clear();
                    self.selected_annotations.clear();
                    for uid in unit_ids {
                        self.selected.insert(uid);
                    }
                }
                false
            }
            CanvasWidgetEvent::SelectAnnotation { id, additive } => {
                if self.editing_text.as_ref().map(|e| e.annotation_id) != Some(id) {
                    self.commit_text_edit();
                }
                self.active_crop_id = None;
                self.entered_group_id = None;
                if additive {
                    if !self.selected_annotations.remove(&id) {
                        self.selected_annotations.insert(id);
                    }
                } else {
                    self.selected.clear();
                    self.selected_annotations.clear();
                    self.selected_annotations.insert(id);
                }
                false
            }
            CanvasWidgetEvent::ClearSelection => {
                self.commit_text_edit();
                self.active_crop_id = None;
                self.entered_group_id = None;
                self.selected.clear();
                self.selected_annotations.clear();
                false
            }
            CanvasWidgetEvent::MarqueeSelect {
                world_min,
                world_max,
                additive,
            } => {
                self.commit_text_edit();
                self.active_crop_id = None;
                self.active_draft_preview = Some(DraftCanvasPreview::Marquee {
                    start_world: world_min,
                    current_world: world_max,
                });
                if !additive {
                    self.selected.clear();
                    self.selected_annotations.clear();
                }
                let mut touched_groups: HashSet<CanvasGroupId> = HashSet::new();
                for item in &self.items {
                    if item.intersects_rect(world_min, world_max) {
                        self.selected.insert(item.id);
                        if let Some(gid) = item.group_id {
                            if self.entered_group_id != Some(gid) {
                                touched_groups.insert(gid);
                            }
                        }
                    }
                }
                if !touched_groups.is_empty() {
                    for item in &self.items {
                        if let Some(gid) = item.group_id {
                            if touched_groups.contains(&gid) {
                                self.selected.insert(item.id);
                            }
                        }
                    }
                }
                for ann in &self.annotations {
                    if ann.intersects_rect(world_min, world_max, &self.items, &self.annotations) {
                        self.selected_annotations.insert(ann.id);
                    }
                }
                false
            }
            CanvasWidgetEvent::UpdateMoveDrag {
                total_world_delta,
                alt_bypass_snap,
                record_snapshot,
            } => {
                if record_snapshot {
                    self.commit_text_edit();
                    self.record_history();
                    self.drag_initial_positions = self
                        .items
                        .iter()
                        .filter(|it| self.selected.contains(&it.id))
                        .map(|it| (it.id, it.position))
                        .collect();
                    self.drag_initial_annotations = self.annotations.clone();
                    self.drag_initial_group_aabb = self.selected_photos_bounds();
                    self.drag_snap_index = if !self.selected.is_empty() {
                        Some(MagneticSnapIndex::build_for_static_items(
                            &self.items,
                            &self.selected,
                        ))
                    } else {
                        None
                    };
                }

                let mut effective_delta = total_world_delta;
                if self.magnetic_snap_enabled && !alt_bypass_snap {
                    if let (Some(ref index), Some((init_min, init_max))) =
                        (&self.drag_snap_index, self.drag_initial_group_aabb)
                    {
                        let group_size = init_max - init_min;
                        let proposed_min = init_min + total_world_delta;
                        let sol = index.solve_snap(proposed_min, group_size, self.camera.zoom);
                        effective_delta += sol.correction;
                        self.active_snap_guides = sol.guides;
                        self.active_gap_indicators = sol.gap_indicators;
                    }
                } else {
                    self.active_snap_guides.clear();
                    self.active_gap_indicators.clear();
                }

                for item in &mut self.items {
                    if let Some(&start_pos) = self.drag_initial_positions.get(&item.id) {
                        item.position = start_pos + effective_delta;
                    }
                }

                if !self.drag_initial_annotations.is_empty() {
                    for (ann, init_ann) in self
                        .annotations
                        .iter_mut()
                        .zip(self.drag_initial_annotations.iter())
                    {
                        *ann = init_ann.clone();
                        if self.selected_annotations.contains(&ann.id) {
                            ann.translate(effective_delta);
                        }
                    }
                }
                sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
                false
            }
            CanvasWidgetEvent::ResizeItem {
                id,
                new_pos,
                new_size,
                record_snapshot,
            } => {
                if record_snapshot {
                    self.commit_text_edit();
                    self.record_history();
                }
                if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
                    item.set_size_proportional(new_pos, new_size);
                }
                sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
                self.tile_cache.invalidate_all_layout();
                true
            }
            CanvasWidgetEvent::ResizeGroup {
                group_id,
                old_min,
                old_size,
                new_min,
                new_size,
                record_snapshot,
            } => {
                if record_snapshot {
                    self.commit_text_edit();
                    self.record_history();
                    self.drag_initial_positions = self
                        .items
                        .iter()
                        .filter(|it| it.group_id == Some(group_id))
                        .map(|it| (it.id, it.position))
                        .collect();
                    self.drag_initial_sizes = self
                        .items
                        .iter()
                        .filter(|it| it.group_id == Some(group_id))
                        .map(|it| (it.id, it.size))
                        .collect();
                }
                let scale = (new_size.x / old_size.x.max(1e-3))
                    .min(new_size.y / old_size.y.max(1e-3))
                    .clamp(0.05, 50.0);
                for item in &mut self.items {
                    if item.group_id == Some(group_id) {
                        if let (Some(&orig_pos), Some(&orig_sz)) = (
                            self.drag_initial_positions.get(&item.id),
                            self.drag_initial_sizes.get(&item.id),
                        ) {
                            let rel = orig_pos - old_min;
                            let target_pos = new_min + rel * scale;
                            let target_sz = (orig_sz * scale).max(Vec2::splat(16.0));
                            item.set_size_proportional(target_pos, target_sz);
                        }
                    }
                }
                sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
                self.tile_cache.invalidate_all_layout();
                true
            }
            CanvasWidgetEvent::ResizeAnnotation {
                id,
                new_size,
                scale_font,
                record_snapshot,
            } => {
                if record_snapshot {
                    self.record_history();
                }
                if let Some(ann) = self.annotations.iter_mut().find(|a| a.id == id) {
                    ann.apply_resize_with_mode(new_size, scale_font);
                }
                sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
                false
            }
            CanvasWidgetEvent::RotateItemInteractive {
                id,
                angle_deg,
                snap_45,
                fast_drag,
                record_snapshot,
            } => {
                if record_snapshot {
                    self.commit_text_edit();
                    self.record_history();
                }
                if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
                    item.set_rotation_snapped(angle_deg, snap_45, fast_drag);
                }
                sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
                if !fast_drag {
                    self.tile_cache.invalidate_all_layout();
                    self.tile_cache.ensure_spatial_index(&self.items);
                }
                !fast_drag
            }
            CanvasWidgetEvent::UpdateInteractiveCrop {
                id,
                new_crop_uv,
                uncropped_origin,
                fast_drag,
                record_snapshot,
            } => {
                if record_snapshot {
                    self.commit_text_edit();
                    self.record_history();
                }
                if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
                    item.apply_interactive_crop(new_crop_uv, uncropped_origin, fast_drag);
                }
                sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
                if !fast_drag {
                    self.tile_cache.invalidate_all_layout();
                    self.tile_cache.ensure_spatial_index(&self.items);
                }
                !fast_drag
            }
            CanvasWidgetEvent::UpdateDraftPreview(preview) => {
                self.active_draft_preview = preview;
                false
            }
            CanvasWidgetEvent::CancelToolbarSpawnDrag => {
                self.toolbar_drag_spawn = None;
                false
            }
            CanvasWidgetEvent::PlaceStickyAt(world_pt) => {
                self.commit_text_edit();
                self.toolbar_drag_spawn = None;
                self.record_history();
                let id = self.next_annotation_id;
                self.next_annotation_id += 1;
                let z = self.next_z;
                self.next_z += 1;

                let sticky = AnnotationItem::new_sticky_for_zoom(
                    id,
                    z,
                    world_pt,
                    self.active_color,
                    String::new(),
                    self.camera.zoom,
                );
                self.annotations.push(sticky);
                self.selected.clear();
                self.selected_annotations.clear();
                self.selected_annotations.insert(id);
                self.active_tool = AnnotationTool::Select;
                self.hand_tool_active = false;
                // Снимок Undo уже записан перед созданием стикера, поэтому весь первичный набор текста пойдёт в этот же шаг Undo!
                self.editing_text = Some(ActiveTextEdit {
                    annotation_id: id,
                    cursor_chars: 0,
                    selection_anchor: None,
                    snapshot_recorded: true,
                    initial_text: String::new(),
                    is_sticky: true,
                });
                self.last_status = Some(
                    "Печатайте текст прямо на стикере · Enter — новая строка · Ctrl+Enter / клик мимо — готово"
                        .to_string(),
                );
                false
            }
            CanvasWidgetEvent::PlaceTextAt(world_pt) => {
                self.commit_text_edit();
                self.toolbar_drag_spawn = None;
                self.record_history();
                let id = self.next_annotation_id;
                self.next_annotation_id += 1;
                let z = self.next_z;
                self.next_z += 1;

                let label = AnnotationItem::new_plain_text_for_zoom(
                    id,
                    z,
                    world_pt,
                    self.active_color,
                    String::new(),
                    self.camera.zoom,
                );
                self.annotations.push(label);
                self.selected.clear();
                self.selected_annotations.clear();
                self.selected_annotations.insert(id);
                self.active_tool = AnnotationTool::Select;
                self.hand_tool_active = false;
                self.editing_text = Some(ActiveTextEdit {
                    annotation_id: id,
                    cursor_chars: 0,
                    selection_anchor: None,
                    snapshot_recorded: true,
                    initial_text: String::new(),
                    is_sticky: false,
                });
                self.last_status = Some(
                    "Печатайте подпись прямо на холсте · Enter — новая строка · Ctrl+Enter / клик мимо — готово"
                        .to_string(),
                );
                false
            }
            CanvasWidgetEvent::OpenAnnotationTextEditor(id) => {
                self.open_text_editor_for(id);
                false
            }
            CanvasWidgetEvent::PositionInPlaceTextCaret {
                id,
                world_pt,
                extend_selection,
            } => {
                if let Some(new_caret) = self.hit_test_editing_char_index(id, world_pt) {
                    if let Some(ref mut ed) = self.editing_text {
                        if ed.annotation_id == id {
                            ed.set_cursor(new_caret, extend_selection);
                        }
                    }
                }
                false
            }
            CanvasWidgetEvent::SelectInPlaceWord { id, world_pt } => {
                if let Some(char_idx) = self.hit_test_editing_char_index(id, world_pt) {
                    if let Some(text) = self
                        .annotations
                        .iter()
                        .find(|a| a.id == id)
                        .and_then(|a| a.editable_text())
                    {
                        let (w_start, w_end) = find_word_bounds_at(text, char_idx);
                        if let Some(ref mut ed) = self.editing_text {
                            if ed.annotation_id == id {
                                ed.select_range(w_start, w_end);
                            }
                        }
                    }
                }
                false
            }
            CanvasWidgetEvent::CreateSmartArrow { start, end } => {
                self.commit_text_edit();
                self.active_draft_preview = None;
                self.record_history();
                let id = self.next_annotation_id;
                self.next_annotation_id += 1;
                let z = self.next_z;
                self.next_z += 1;

                let arrow = AnnotationItem::new_arrow(
                    id,
                    z,
                    start,
                    end,
                    self.active_color,
                    self.active_thickness,
                );
                self.annotations.push(arrow);
                sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
                self.selected.clear();
                self.selected_annotations.clear();
                self.selected_annotations.insert(id);
                false
            }
            CanvasWidgetEvent::CreateShape {
                kind: shape_kind,
                position,
                size,
            } => {
                self.commit_text_edit();
                self.active_draft_preview = None;
                self.record_history();
                let id = self.next_annotation_id;
                self.next_annotation_id += 1;
                let z = self.next_z;
                self.next_z += 1;

                let shape = AnnotationItem::new_shape(
                    id,
                    z,
                    shape_kind,
                    position,
                    size,
                    self.active_color,
                    self.active_thickness,
                );
                self.annotations.push(shape);
                self.selected.clear();
                self.selected_annotations.clear();
                self.selected_annotations.insert(id);
                false
            }
            CanvasWidgetEvent::CreateFreehandStroke { points } => {
                self.commit_text_edit();
                self.active_draft_preview = None;
                if let Some(stroke) = AnnotationItem::new_freehand(
                    self.next_annotation_id,
                    self.next_z,
                    &points,
                    self.active_color,
                    self.active_thickness,
                ) {
                    self.record_history();
                    self.next_annotation_id += 1;
                    self.next_z += 1;
                    self.annotations.push(stroke);
                }
                false
            }
            CanvasWidgetEvent::EraseAnnotationsAt {
                world_pt,
                radius_world,
                is_stroke_start,
            } => {
                if is_stroke_start {
                    self.eraser_stroke_recorded = false;
                }
                let snapshot_anns = self.annotations.clone();
                let hit_ids: Vec<AnnotationId> = self
                    .annotations
                    .iter()
                    .filter(|ann| {
                        ann.hit_test(world_pt, radius_world, &self.items, &snapshot_anns)
                    })
                    .map(|ann| ann.id)
                    .collect();

                // Записываем снимок Undo ТОЛЬКО при реальном удалении хотя бы одной пометки за штрих ластика!
                if !hit_ids.is_empty() {
                    if !self.eraser_stroke_recorded {
                        self.record_history();
                        self.eraser_stroke_recorded = true;
                    }
                    let remove_set: HashSet<AnnotationId> = hit_ids.into_iter().collect();
                    self.annotations.retain(|a| !remove_set.contains(&a.id));
                    self.selected_annotations
                        .retain(|id| !remove_set.contains(id));
                    if self
                        .editing_text
                        .as_ref()
                        .map_or(false, |e| remove_set.contains(&e.annotation_id))
                    {
                        self.editing_text = None;
                    }
                    bake_orphaned_arrow_endpoints(&mut self.annotations, &self.items);
                }
                false
            }
            CanvasWidgetEvent::EndInteractiveDrag => {
                self.clear_active_drag_guides();
                sync_attached_arrow_fallbacks(&mut self.annotations, &self.items);
                self.tile_cache.invalidate_all_layout();
                self.tile_cache.ensure_spatial_index(&self.items);
                true
            }
            CanvasWidgetEvent::ExitCropMode => {
                self.active_crop_id = None;
                false
            }
            CanvasWidgetEvent::DoubleClickItem(id) => {
                self.commit_text_edit();
                self.active_crop_id = None;
                if let Some(item) = self.items.iter().find(|it| it.id == id) {
                    // Логика Draw.io: двойной клик по сгруппированной карточке входит внутрь группы
                    // и выделяет эту карточку отдельно; повторный двойной клик уже внутри группы фокусирует камеру.
                    if let Some(gid) = item.group_id {
                        if self.entered_group_id != Some(gid) {
                            self.entered_group_id = Some(gid);
                            self.selected.clear();
                            self.selected_annotations.clear();
                            self.selected.insert(id);
                            self.last_status = Some(
                                "Внутри группы: фото редактируются по отдельности (Esc или клик мимо — выйти)"
                                    .to_string(),
                            );
                            return false;
                        }
                    }
                    let (min, max) = item.aabb();
                    self.selected.clear();
                    self.selected_annotations.clear();
                    self.selected.insert(id);
                    self.camera.toggle_focus_item(id, min, max);
                }
                true
            }
            CanvasWidgetEvent::DoubleClickEmpty => {
                self.commit_text_edit();
                self.active_crop_id = None;
                self.entered_group_id = None;
                self.fit_all_or_selection(true);
                true
            }
            CanvasWidgetEvent::RightClickContext { .. } => false,
        }
    }

    /// Определяет цель под курсором ПКМ, при необходимости переносит выделение на объект под курсором
    /// и возвращает контекст для отображения меню.
    pub fn prepare_context_menu_target(&mut self, world_pt: Vec2) -> ContextMenuTarget {
        self.commit_text_edit();
        self.toolbar_drag_spawn = None;

        let tol_world = 7.0 / self.camera.zoom.max(0.05);
        if let Some((ann_id, is_text_editable)) = self
            .annotations
            .iter()
            .filter(|ann| ann.hit_test(world_pt, tol_world, &self.items, &self.annotations))
            .max_by_key(|ann| ann.z_index)
            .map(|ann| (ann.id, ann.editable_text().is_some()))
        {
            if !self.selected_annotations.contains(&ann_id) {
                self.selected.clear();
                self.selected_annotations.clear();
                self.selected_annotations.insert(ann_id);
            }
            return ContextMenuTarget::CanvasAnnotation {
                ann_id,
                is_text_editable,
            };
        }

        if let Some((item_id, item_group)) = self
            .items
            .iter()
            .filter(|item| item.contains_point(world_pt))
            .max_by_key(|item| item.z_index)
            .map(|item| (item.id, item.group_id))
        {
            if let Some(entered) = self.entered_group_id {
                if item_group != Some(entered) {
                    self.entered_group_id = None;
                }
            }
            if !self.selected.contains(&item_id) {
                self.selected.clear();
                self.selected_annotations.clear();
                match item_group {
                    Some(gid) if self.entered_group_id != Some(gid) => {
                        for uid in self.group_member_ids(gid) {
                            self.selected.insert(uid);
                        }
                    }
                    _ => {
                        self.selected.insert(item_id);
                    }
                }
            }
            return ContextMenuTarget::CanvasImage {
                item_id,
                selected_photos: self.selected.len(),
                has_transforms: self.selection_has_transforms(),
                crop_active: self.active_crop_id == Some(item_id),
                can_group: self.can_group_selection(),
                can_ungroup: self.can_ungroup_selection(),
                in_entered_group: self.entered_group_id.is_some(),
            };
        }

        ContextMenuTarget::CanvasEmpty {
            world_pt,
            item_count: self.items.len(),
            dedup_mode: self.dedup_mode,
        }
    }

    pub fn view<'a, Message: Clone + 'a>(
        &'a self,
        global_modifiers: Modifiers,
        map_canvas_event: fn(CanvasWidgetEvent) -> Message,
        map_ann_bar: fn(AnnotationBarAction) -> Message,
        on_add_files: Message,
        on_add_folder: Message,
    ) -> Element<'a, Message> {
        let canvas_layer = InfiniteCanvasWidget::view(
            self.annotations_panel_open,
            &self.items,
            &self.selected,
            &self.annotations,
            &self.selected_annotations,
            self.active_tool,
            self.active_color,
            self.active_thickness,
            self.is_hand_panning_mode(),
            self.toolbar_drag_spawn,
            self.editing_text.as_ref(),
            self.active_draft_preview.as_ref(),
            &self.camera,
            &self.tile_cache,
            &self.active_snap_guides,
            &self.active_gap_indicators,
            self.active_crop_id,
            self.entered_group_id,
            global_modifiers,
            map_canvas_event,
        );

        let mut layers: Vec<Element<'a, Message>> = vec![canvas_layer];

        if self.items.is_empty() && self.annotations.is_empty() && !self.annotations_panel_open {
            let hint_title = if self.is_importing {
                "Многопоточная загрузка и построение LOD-пирамиды..."
            } else {
                "Бесконечный холст референсов"
            };

            let empty_overlay = container(
                container(
                    column![
                        text(hint_title)
                            .size(17)
                            .style(crate::ui::theme::primary_text),
                        text("Перетащите сюда фотографии, вложенные папки, сцены .pur / .rfb или целые архивы (ZIP, 7z, RAR, TAR).")
                            .size(12)
                            .style(crate::ui::theme::muted_text),
                        text("Тачпад 2 пальца / Рука (H) / Пробел+ЛКМ — перемещение · Магниты (Alt — откл.) · C — обрезка · R — поворот")
                            .size(11)
                            .style(crate::ui::theme::muted_text),
                        row![
                            button(text("+ Фото, архив или .pur").size(13))
                                .padding([8, 16])
                                .style(dock_button(true))
                                .on_press(on_add_files),
                            button(text("+ Папку с подпапками").size(13))
                                .padding([8, 16])
                                .style(dock_button(false))
                                .on_press(on_add_folder),
                        ]
                        .spacing(10),
                    ]
                    .spacing(12)
                    .align_x(Alignment::Center),
                )
                .max_width(590.0)
                .padding(24)
                .style(floating_pill_container),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Horizontal::Center)
            .align_y(Vertical::Center);

            layers.push(empty_overlay.into());
        }

        // Контекстная плавающая мини-плашка прямо над выделенным / редактируемым стикером или текстом (как в Miro / FigJam):
        // выбор цвета, размер шрифта A- / 14 / 18 / 24 / 36 / A+, кнопка «Готово» и удаление.
        if let Some(target_ann) = self.primary_selected_text_annotation() {
            layers.push(self.view_floating_text_format_pill(target_ann, map_ann_bar));
        }

        stack(layers).width(Length::Fill).height(Length::Fill).into()
    }

    fn view_floating_text_format_pill<'a, Message: Clone + 'a>(
        &'a self,
        ann: &'a AnnotationItem,
        map_msg: fn(AnnotationBarAction) -> Message,
    ) -> Element<'a, Message> {
        let curr_font_f = ann.font_size().unwrap_or(16.0);
        let curr_font = curr_font_f.round() as u32;
        let font_step = Self::adaptive_font_step(curr_font_f);
        let zoom_scale = (1.0 / self.camera.zoom.max(0.08)).clamp(1.0, 10.0);
        let presets: [u32; 4] = if zoom_scale <= 1.35 {
            [14, 18, 24, 36]
        } else {
            [
                (14.0 * zoom_scale)
                    .round()
                    .clamp(MIN_ANNOTATION_FONT_SIZE, MAX_ANNOTATION_FONT_SIZE) as u32,
                (20.0 * zoom_scale)
                    .round()
                    .clamp(MIN_ANNOTATION_FONT_SIZE, MAX_ANNOTATION_FONT_SIZE) as u32,
                (28.0 * zoom_scale)
                    .round()
                    .clamp(MIN_ANNOTATION_FONT_SIZE, MAX_ANNOTATION_FONT_SIZE) as u32,
                (42.0 * zoom_scale)
                    .round()
                    .clamp(MIN_ANNOTATION_FONT_SIZE, MAX_ANNOTATION_FONT_SIZE) as u32,
            ]
        };

        let is_editing = self
            .editing_text
            .as_ref()
            .map_or(false, |e| e.annotation_id == ann.id);

        let mut bar = row![].spacing(4).align_y(Alignment::Center);

        for col_opt in AnnotationColor::ALL {
            let swatch = button(text(" ").size(10))
                .width(Length::Fixed(16.0))
                .height(Length::Fixed(16.0))
                .style(color_swatch_button(
                    col_opt.stroke_color(1.0),
                    ann.color == col_opt,
                ))
                .on_press(map_msg(AnnotationBarAction::SelectColor(col_opt)));
            bar = bar.push(swatch);
        }

        bar = bar
            .push(
                button(text("A-").size(12))
                    .padding([4, 7])
                    .style(dock_button(false))
                    .on_press(map_msg(AnnotationBarAction::AdjustFontSize(-font_step))),
            )
            .push(
                text(format!("{} px", curr_font))
                    .size(11)
                    .style(crate::ui::theme::primary_text),
            )
            .push(
                button(text("A+").size(12))
                    .padding([4, 7])
                    .style(dock_button(false))
                    .on_press(map_msg(AnnotationBarAction::AdjustFontSize(font_step))),
            );

        for preset in presets {
            bar = bar.push(
                button(text(format!("{}", preset)).size(11))
                    .padding([4, 6])
                    .style(dock_button(curr_font == preset))
                    .on_press(map_msg(AnnotationBarAction::SetFontSize(preset as f32))),
            );
        }

        if is_editing {
            bar = bar.push(
                button(text("Готово").size(11))
                    .padding([4, 9])
                    .style(dock_button(true))
                    .on_press(map_msg(AnnotationBarAction::CommitTextEdit)),
            );
        } else {
            bar = bar.push(
                button(text("Удалить").size(11))
                    .padding([4, 8])
                    .style(dock_button(false))
                    .on_press(map_msg(AnnotationBarAction::DeleteSelectedAnnotations)),
            );
        }

        let pill = container(bar)
            .padding([5, 10])
            .style(floating_pill_container);

        let (min_w, max_w) = ann.resolved_aabb(&self.items, &self.annotations);
        let rect = self.camera.world_rect_to_screen(min_w, max_w - min_w);
        let vp_w = self.camera.viewport_size.x.max(480.0);
        let vp_h = self.camera.viewport_size.y.max(360.0);

        let approx_pill_w = 430.0f32;
        let left = (rect.x + rect.width * 0.5 - approx_pill_w * 0.5)
            .clamp(12.0, (vp_w - approx_pill_w - 12.0).max(12.0));
        let top = if rect.y >= 54.0 {
            (rect.y - 44.0).clamp(10.0, (vp_h - 145.0).max(10.0))
        } else {
            (rect.y + rect.height + 10.0).clamp(10.0, (vp_h - 145.0).max(10.0))
        };

        container(opaque(pill))
            .padding(Padding {
                top,
                right: 0.0,
                bottom: 0.0,
                left,
            })
            .into()
    }
}

#[cfg(test)]
mod step3_order_tests {
    use super::*;

    #[test]
    fn test_ordered_sources_reading_order_top_to_bottom_left_to_right() {
        let mut ws = CanvasWorkspace::new();
        let dummy_bmp = crate::io::formats::RgbaBitmap {
            width: 8,
            height: 8,
            rgba: vec![200u8; 8 * 8 * 4],
        };
        let lod = std::sync::Arc::new(crate::io::formats::build_lod_pyramid(&dummy_bmp));

        let make_item = |id: u64, x: f32, y: f32| {
            CanvasItem::new(
                id,
                MediaSource::Clipboard {
                    id: id as usize,
                    label: format!("img_{}.png", id),
                },
                Vec2::new(x, y),
                Vec2::new(100.0, 100.0),
                (8, 8),
                256,
                id as i64,
                std::sync::Arc::clone(&lod),
            )
        };

        ws.items.push(make_item(1, 320.0, 260.0));
        ws.items.push(make_item(2, 40.0, 250.0));
        ws.items.push(make_item(3, 300.0, 20.0));
        ws.items.push(make_item(4, 20.0, 10.0));

        let ids: Vec<u64> = ws
            .ordered_sources_reading_order()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, vec![4, 3, 2, 1]);
    }

    #[test]
    fn test_inplace_text_selection_and_right_side_editing_cyrillic() {
        use iced::keyboard::key::Code;

        let mut ws = CanvasWorkspace::new();
        ws.camera.zoom = 0.10;
        ws.apply_widget_event(CanvasWidgetEvent::PlaceStickyAt(Vec2::new(100.0, 100.0)));
        let ann_id = ws.annotations[0].id;

        let init_font = ws.annotations[0].font_size().unwrap();
        assert!(init_font > 100.0);

        ws.handle_inplace_text_key(
            &Key::Unidentified,
            Physical::Code(Code::KeyA),
            Modifiers::empty(),
            Some("Привет мир"),
        );
        assert_eq!(ws.annotations[0].editable_text(), Some("Привет мир"));

        ws.editing_text.as_mut().unwrap().set_cursor(6, false);
        ws.handle_inplace_text_key(
            &Key::Named(Named::Delete),
            Physical::Code(Code::Delete),
            Modifiers::empty(),
            None,
        );
        assert_eq!(ws.annotations[0].editable_text(), Some("Приветмир"));

        ws.handle_inplace_text_key(
            &Key::Named(Named::End),
            Physical::Code(Code::End),
            Modifiers::SHIFT,
            None,
        );
        assert_eq!(ws.editing_text.as_ref().unwrap().selection_range(9), Some((6, 9)));

        ws.handle_inplace_text_key(
            &Key::Unidentified,
            Physical::Code(Code::KeyA),
            Modifiers::empty(),
            Some(" холст"),
        );
        assert_eq!(ws.annotations[0].editable_text(), Some("Привет холст"));

        ws.set_selected_annotations_font_size(240.0);
        assert!((ws.annotations[0].font_size().unwrap() - 240.0).abs() < 1e-3);
        let _ = ann_id;
    }

    #[test]
    fn test_lod_budget_handles_1000_items_with_eviction_and_priority() {
        let mut ws = CanvasWorkspace::new();
        ws.camera.sync_viewport_size(Vec2::new(1280.0, 720.0));
        ws.camera.offset = Vec2::ZERO;
        ws.camera.zoom = 1.0;
        ws.max_preview_textures = 32;
        ws.max_full_res_textures = 4;

        let dummy_bmp = crate::io::formats::RgbaBitmap {
            width: 16,
            height: 16,
            rgba: vec![160u8; 16 * 16 * 4],
        };
        let lod = Arc::new(crate::io::formats::build_lod_pyramid(&dummy_bmp));

        for i in 0..1000u64 {
            let col = (i % 40) as f32;
            let row = (i / 40) as f32;
            let pos = Vec2::new(col * 360.0, row * 360.0);
            let item = CanvasItem::new(
                i + 1,
                MediaSource::DiskFile(PathBuf::from(format!("ref_{}.jpg", i))),
                pos,
                Vec2::new(340.0, 340.0),
                (2048, 2048),
                120_000,
                (i + 1) as i64,
                Arc::clone(&lod),
            );
            ws.items.push(item);
        }

        // Только видимые крупные карточки попадают в очередь (не более 16 за один тик)
        let reqs = ws.reconcile_lod_budget();
        assert!(!reqs.is_empty());
        assert!(reqs.len() <= 16);
        assert!(reqs.iter().all(|r| r.target == LodUpgradeTarget::Preview1024));

        // Имитируем отдаление камеры далеко (обзор всех 1000 карточек) -> все preview_1024 выгружаются
        ws.items[0].preview_1024 = Some(ws.items[0].lod.thumb_256.clone());
        ws.camera.zoom = 0.08;
        let reqs_far = ws.reconcile_lod_budget();
        assert!(reqs_far.is_empty());
        assert!(ws.items[0].preview_1024.is_none());
    }

    #[test]
    fn test_lazy_placeholder_lod_prioritizes_viewport_center_and_respects_concurrency_cap() {
        let mut ws = CanvasWorkspace::new();
        ws.camera.sync_viewport_size(Vec2::new(1000.0, 800.0));
        ws.camera.offset = Vec2::ZERO;
        ws.camera.zoom = 1.0;

        let ph_lod = Arc::new(crate::io::formats::build_placeholder_lod());
        // Карточка #1 — в углу, #2 — точно в центре экрана (500, 400), #3 — далеко за пределами экрана
        let positions = [
            (1u64, Vec2::new(10.0, 10.0)),
            (2u64, Vec2::new(450.0, 350.0)),
            (3u64, Vec2::new(8000.0, 8000.0)),
        ];
        for (id, pos) in positions {
            ws.items.push(CanvasItem::new(
                id,
                MediaSource::DiskFile(PathBuf::from(format!("lazy_{}.jpg", id))),
                pos,
                Vec2::new(100.0, 100.0),
                (1920, 1080),
                500_000,
                id as i64,
                Arc::clone(&ph_lod),
            ));
        }

        assert_eq!(ws.placeholder_lod_progress(), Some((0, 3)));
        let batch = ws.reconcile_lod_budget_limited(1);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].item_id, 2);
        assert_eq!(batch[0].target, LodUpgradeTarget::InitialLod);
    }

    #[test]
    fn test_micro64_batch_and_closeup_thumb256_upgrade_and_eviction() {
        let mut ws = CanvasWorkspace::new();
        ws.camera.sync_viewport_size(Vec2::new(1000.0, 800.0));
        ws.camera.offset = Vec2::ZERO;
        ws.camera.zoom = 0.05;

        let ph_lod = Arc::new(crate::io::formats::build_placeholder_lod());
        ws.items.push(CanvasItem::new(
            1,
            MediaSource::DiskFile(PathBuf::from("big_ref.jpg")),
            Vec2::new(400.0, 300.0),
            Vec2::new(200.0, 200.0),
            (2048, 2048),
            900_000,
            1,
            ph_lod,
        ));

        // 1. Быстрый проход забирает заглушку как InitialMicro64
        let micro_batch = ws.claim_micro64_batch(24);
        assert_eq!(micro_batch.len(), 1);
        assert_eq!(micro_batch[0].target, LodUpgradeTarget::InitialMicro64);

        // Имитируем завершение Micro64-прохода
        let bmp64 = crate::io::formats::RgbaBitmap {
            width: 64,
            height: 64,
            rgba: [180u8, 140, 120, 255].repeat(64 * 64),
        };
        ws.items[0].lod = Arc::new(crate::io::formats::build_lod_pyramid(&bmp64));
        ws.items[0].micro_only_lod = true;
        ws.items[0].thumb_256_loading = false;

        // 2. На обзоре (screen_max = 200 * 0.05 = 10 px <= 68 px) Thumb256 НЕ запрашивается
        assert!(ws.reconcile_closeup_lod_budget_limited(6).is_empty());

        // 3. Приближаем (screen_max = 200 * 0.8 = 160 px -> ступень 256 px): запрашивается Thumb256!
        ws.camera.zoom = 0.8;
        let up = ws.reconcile_closeup_lod_budget_limited(6);
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].target, LodUpgradeTarget::Thumb256);

        // Имитируем загрузку 256px и обратное отдаление -> динамический thumb_256 выгружается
        ws.items[0].thumb_256 = Some(ws.items[0].lod.thumb_256.clone());
        ws.items[0].thumb_256_loading = false;
        ws.camera.zoom = 0.1;
        ws.evict_out_of_view_lod();
        assert!(ws.items[0].thumb_256.is_none());
    }

    #[test]
    fn test_drawio_group_select_enter_resize_ungroup_and_undo() {
        let mut ws = CanvasWorkspace::new();
        let lod = Arc::new(crate::io::formats::build_placeholder_lod());

        let make_it = |id: u64, x: f32| {
            CanvasItem::new(
                id,
                MediaSource::DiskFile(PathBuf::from(format!("g_{}.png", id))),
                Vec2::new(x, 100.0),
                Vec2::new(100.0, 100.0),
                (100, 100),
                1000,
                id as i64,
                Arc::clone(&lod),
            )
        };
        ws.items.push(make_it(1, 0.0));
        ws.items.push(make_it(2, 120.0));
        ws.items.push(make_it(3, 400.0));

        // 1. Выделяем 1 и 2, группируем -> обе получают общий group_id
        ws.selected.insert(1);
        ws.selected.insert(2);
        assert!(ws.can_group_selection());
        assert!(ws.group_selected());
        let gid = ws.items[0].group_id.unwrap();
        assert_eq!(ws.items[1].group_id, Some(gid));
        assert_eq!(ws.items[2].group_id, None);
        assert!(!ws.can_group_selection());
        assert!(ws.can_ungroup_selection());

        // 2. 1 клик по карточке 1 выбирает ВСЮ группу (1 и 2 как 1 файл)
        ws.apply_widget_event(CanvasWidgetEvent::ClearSelection);
        assert!(ws.selected.is_empty());
        ws.apply_widget_event(CanvasWidgetEvent::SelectSingle {
            id: 1,
            additive: false,
        });
        assert_eq!(ws.selected.len(), 2);
        assert!(ws.selected.contains(&1) && ws.selected.contains(&2));
        assert_eq!(ws.entered_group_id, None);

        // 3. 2 клика по карточке 1 -> заходим ВНУТРЬ группы, выбрана только 1
        ws.apply_widget_event(CanvasWidgetEvent::DoubleClickItem(1));
        assert_eq!(ws.entered_group_id, Some(gid));
        assert_eq!(ws.selected.len(), 1);
        assert!(ws.selected.contains(&1));

        // Внутри группы 1 клик по карточке 2 выбирает ТОЛЬКО карточку 2
        ws.apply_widget_event(CanvasWidgetEvent::SelectSingle {
            id: 2,
            additive: false,
        });
        assert_eq!(ws.entered_group_id, Some(gid));
        assert_eq!(ws.selected.len(), 1);
        assert!(ws.selected.contains(&2));

        // Клик по посторонней карточке 3 автоматически выходит из группы
        ws.apply_widget_event(CanvasWidgetEvent::SelectSingle {
            id: 3,
            additive: false,
        });
        assert_eq!(ws.entered_group_id, None);
        assert_eq!(ws.selected.len(), 1);
        assert!(ws.selected.contains(&3));

        // 4. Пропорциональный ресайз всей группы в 2× увеличивает и смещает оба элемента как 1 файл
        ws.apply_widget_event(CanvasWidgetEvent::ResizeGroup {
            group_id: gid,
            old_min: Vec2::new(0.0, 100.0),
            old_size: Vec2::new(220.0, 100.0),
            new_min: Vec2::new(0.0, 100.0),
            new_size: Vec2::new(440.0, 200.0),
            record_snapshot: true,
        });
        assert!((ws.items[0].size.x - 200.0).abs() < 1e-2);
        assert!((ws.items[1].position.x - 240.0).abs() < 1e-2);
        assert!((ws.items[1].size.x - 200.0).abs() < 1e-2);

        // 5. Разгруппировка снимает group_id, а Ctrl+Z возвращает группу обратно!
        ws.apply_widget_event(CanvasWidgetEvent::SelectSingle {
            id: 1,
            additive: false,
        });
        assert!(ws.ungroup_selected());
        assert_eq!(ws.items[0].group_id, None);
        assert_eq!(ws.items[1].group_id, None);
        assert!(ws.undo());
        assert_eq!(ws.items[0].group_id, Some(gid));
        assert_eq!(ws.items[1].group_id, Some(gid));
    }

    #[test]
    fn test_deleting_member_dissolves_singleton_group() {
        let mut ws = CanvasWorkspace::new();
        let lod = Arc::new(crate::io::formats::build_placeholder_lod());
        for id in 1..=2u64 {
            ws.items.push(CanvasItem::new(
                id,
                MediaSource::DiskFile(PathBuf::from(format!("sg_{}.png", id))),
                Vec2::new(id as f32 * 120.0, 0.0),
                Vec2::new(100.0, 100.0),
                (100, 100),
                500,
                id as i64,
                Arc::clone(&lod),
            ));
        }
        ws.selected.insert(1);
        ws.selected.insert(2);
        assert!(ws.group_selected());

        // Входим в группу, удаляем карточку 1 -> оставшаяся одна карточка 2 автоматически очищает group_id
        ws.apply_widget_event(CanvasWidgetEvent::DoubleClickItem(1));
        assert_eq!(ws.delete_selected(), 1);
        assert_eq!(ws.items.len(), 1);
        assert_eq!(ws.items[0].group_id, None);
        assert_eq!(ws.entered_group_id, None);
    }

    #[test]
    fn test_merge_loaded_project_preserves_existing_remaps_ids_groups_arrows_and_undo() {
        let mut ws = CanvasWorkspace::new();
        let lod = Arc::new(crate::io::formats::build_placeholder_lod());

        // На текущем холсте уже есть 1 фото (id=1) и сохранённый путь проекта
        ws.items.push(CanvasItem::new(
            1,
            MediaSource::DiskFile(PathBuf::from("base.png")),
            Vec2::new(0.0, 0.0),
            Vec2::new(200.0, 200.0),
            (200, 200),
            1000,
            1,
            Arc::clone(&lod),
        ));
        ws.next_id = 2;
        ws.next_z = 2;
        ws.current_project_path = Some(PathBuf::from("C:/Projects/main.rfb"));

        // Входящая сцена `.rfb`/`.pur` имеет конфликтующие ID (1, 2), группу (1) и привязанную стрелку 1 -> 2
        let mut in_a = CanvasItem::new(
            1,
            MediaSource::DiskFile(PathBuf::from("in_a.png")),
            Vec2::new(0.0, 0.0),
            Vec2::new(150.0, 150.0),
            (150, 150),
            900,
            1,
            Arc::clone(&lod),
        );
        in_a.group_id = Some(1);
        let mut in_b = CanvasItem::new(
            2,
            MediaSource::DiskFile(PathBuf::from("in_b.png")),
            Vec2::new(200.0, 0.0),
            Vec2::new(150.0, 150.0),
            (150, 150),
            900,
            2,
            Arc::clone(&lod),
        );
        in_b.group_id = Some(1);

        let arrow = AnnotationItem::new_arrow(
            1,
            3,
            ArrowEndpoint::Attached {
                target: AttachTarget::Image(1),
                fallback: Vec2::new(75.0, 75.0),
            },
            ArrowEndpoint::Attached {
                target: AttachTarget::Image(2),
                fallback: Vec2::new(275.0, 75.0),
            },
            AnnotationColor::Amber,
            StrokeThickness::Medium,
        );

        let incoming = LoadedProjectScene {
            project_path: Some(PathBuf::from("C:/Projects/extra.rfb")),
            storage_mode: ProjectStorageMode::EmbedAll,
            items: vec![in_a, in_b],
            annotations: vec![arrow],
            camera_offset: Vec2::ZERO,
            camera_zoom: 1.0,
            dedup_mode: DedupMode::ExactOnly,
            dedup_registry: DedupRegistry::new(),
            magnetic_snap_enabled: true,
            status_summary: "extra".to_string(),
        };

        let (added_imgs, added_anns) = ws.merge_loaded_project(incoming);
        assert_eq!(added_imgs, 2);
        assert_eq!(added_anns, 1);
        assert_eq!(ws.items.len(), 3);
        // Путь текущего проекта не перезаписан!
        assert_eq!(
            ws.current_project_path,
            Some(PathBuf::from("C:/Projects/main.rfb"))
        );

        // Новые карточки получили уникальные ID (2 и 3), общую новую группу и сдвиг правее базового холста (>= 200 + 180)
        assert_eq!(ws.items[1].id, 2);
        assert_eq!(ws.items[2].id, 3);
        assert!(ws.items[1].position.x >= 200.0 + GROUP_LAYOUT_GAP - 1e-2);
        assert!(ws.items[1].group_id.is_some());
        assert_eq!(ws.items[1].group_id, ws.items[2].group_id);

        // Стрелка перепривязалась к новым ID (2 -> 3), а не к старой карточке 1!
        match &ws.annotations[0].kind {
            AnnotationKind::SmartArrow { start, end } => {
                assert!(matches!(
                    start,
                    ArrowEndpoint::Attached {
                        target: AttachTarget::Image(2),
                        ..
                    }
                ));
                assert!(matches!(
                    end,
                    ArrowEndpoint::Attached {
                        target: AttachTarget::Image(3),
                        ..
                    }
                ));
            }
            _ => panic!("Expected Arrow annotation"),
        }

        // Ctrl+Z целиком откатывает добавленную сцену
        assert!(ws.undo());
        assert_eq!(ws.items.len(), 1);
        assert_eq!(ws.annotations.len(), 0);
    }

    #[test]
    fn test_insert_clipboard_canvas_items_preserves_layout_transforms_and_groups() {
        let mut ws = CanvasWorkspace::new();
        let lod = Arc::new(crate::io::formats::build_placeholder_lod());

        let asset1 = PreparedCanvasAsset {
            source: MediaSource::DiskFile(PathBuf::from("clip_1.png")),
            original_dims: (400, 300),
            file_size_bytes: 2048,
            lod: Arc::clone(&lod),
            dedup_fp: crate::io::dedup::DedupFingerprint::default(),
        };
        let asset2 = PreparedCanvasAsset {
            source: MediaSource::DiskFile(PathBuf::from("clip_2.png")),
            original_dims: (400, 300),
            file_size_bytes: 2048,
            lod,
            dedup_fp: crate::io::dedup::DedupFingerprint::default(),
        };

        let meta1 = ClipboardCanvasItemEntry {
            file_path: "clip_1.png".to_string(),
            display_name: "clip_1.png".to_string(),
            rel_pos: [0.0, 0.0],
            size: [200.0, 150.0],
            uncropped_size: [200.0, 150.0],
            rotation_deg: 90.0,
            flip_x: true,
            flip_y: false,
            crop_uv: [0.1, 0.0, 0.9, 1.0],
            local_group: Some(0),
        };
        let meta2 = ClipboardCanvasItemEntry {
            file_path: "clip_2.png".to_string(),
            display_name: "clip_2.png".to_string(),
            rel_pos: [240.0, 30.0],
            size: [180.0, 120.0],
            uncropped_size: [180.0, 120.0],
            rotation_deg: 0.0,
            flip_x: false,
            flip_y: true,
            crop_uv: [0.0, 0.0, 1.0, 1.0],
            local_group: Some(0),
        };

        let added = ws.insert_clipboard_canvas_items(
            vec![(asset1, meta1), (asset2, meta2)],
            Vec2::new(500.0, 500.0),
        );
        assert_eq!(added, 2);
        assert_eq!(ws.items.len(), 2);
        // Взаимный вектор между карточками точно сохранён (240, 30)
        let delta = ws.items[1].position - ws.items[0].position;
        assert!((delta.x - 240.0).abs() < 1e-2);
        assert!((delta.y - 30.0).abs() < 1e-2);
        // Трансформации и группа Draw.io сохранены
        assert!((ws.items[0].rotation_deg - 90.0).abs() < 1e-3);
        assert!(ws.items[0].flip_x);
        assert!(ws.items[1].flip_y);
        assert!(ws.items[0].group_id.is_some());
        assert_eq!(ws.items[0].group_id, ws.items[1].group_id);
    }

    #[test]
    fn test_placeholder_items_do_not_get_shared_gray_phash_on_merge_or_dedup() {
        let mut ws = CanvasWorkspace::new();
        let ph_lod = Arc::new(crate::io::formats::build_placeholder_lod());

        // Имитируем добавление 2-го крупного `.pur` с ленивыми серыми заглушками `1×1`
        let incoming_items: Vec<CanvasItem> = (1..=3u64)
            .map(|id| {
                CanvasItem::new(
                    id,
                    MediaSource::DiskFile(PathBuf::from(format!("nonexistent_lazy_{}.jpg", id))),
                    Vec2::new(id as f32 * 220.0, 0.0),
                    Vec2::new(200.0, 150.0),
                    (1920, 1080),
                    500_000,
                    id as i64,
                    Arc::clone(&ph_lod),
                )
            })
            .collect();

        let incoming = LoadedProjectScene {
            project_path: None,
            storage_mode: ProjectStorageMode::EmbedAll,
            items: incoming_items,
            annotations: Vec::new(),
            camera_offset: Vec2::ZERO,
            camera_zoom: 1.0,
            dedup_mode: DedupMode::ExactAndVisual,
            dedup_registry: DedupRegistry::new(),
            magnetic_snap_enabled: true,
            status_summary: "lazy pur".to_string(),
        };

        ws.dedup_mode = DedupMode::ExactAndVisual;
        ws.merge_loaded_project(incoming);
        assert_eq!(ws.items.len(), 3);
        // Ни одна серая заглушка 1×1 не должна получить ложный общий `visual_phash`
        for it in &ws.items {
            assert_eq!(it.dedup_fp.visual_phash, None);
        }
        // Команда «Убрать дубликаты» не должна удалять незагруженные серые заглушки как дубли друг друга!
        assert_eq!(ws.deduplicate_existing_items(), 0);
        assert_eq!(ws.items.len(), 3);
    }

    #[test]
    fn test_reset_inflight_lod_flags_unblocks_stuck_placeholders() {
        let mut ws = CanvasWorkspace::new();
        let ph_lod = Arc::new(crate::io::formats::build_placeholder_lod());
        let mut item = CanvasItem::new(
            1,
            MediaSource::DiskFile(PathBuf::from("stuck.jpg")),
            Vec2::ZERO,
            Vec2::new(200.0, 200.0),
            (1000, 1000),
            120_000,
            1,
            ph_lod,
        );
        // Имитируем отменённую фоновую пачку, оставившую флаги `*_loading = true`
        item.thumb_256_loading = true;
        item.preview_1024_loading = true;
        item.full_res_loading = true;
        ws.items.push(item);

        assert!(!ws.has_pending_placeholder_lods());
        ws.reset_inflight_lod_flags();
        assert!(ws.has_pending_placeholder_lods());
        assert!(!ws.items[0].preview_1024_loading);
        assert!(!ws.items[0].full_res_loading);
    }
}
