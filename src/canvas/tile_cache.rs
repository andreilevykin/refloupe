#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use glam::Vec2;
use iced::widget::image::Handle;
use rstar::{RTree, RTreeObject, AABB};

use crate::canvas::item::{CanvasItem, CanvasItemId};
use crate::canvas::transform::{apply_nondestructive_transform, sanitize_crop_uv};
use crate::io::formats::LodPyramid;

/// Размер одного обзорного тайла в пикселях (`512×512` RGBA8 ≈ 1 МБ VRAM).
/// Вся доска на экране 1920×1080 занимает всего 8–16 таких тайлов вместо тысяч отдельных текстур.
pub const OVERVIEW_TILE_PX: u32 = 512;
/// Порог видимых карточек, начиная с которого включается тайловая карта обзора вместо индивидуальных текстур.
pub const OVERVIEW_TILE_VISIBLE_THRESHOLD: usize = 180;
/// Максимальное число кэшированных тайлов в памяти (~96 МБ VRAM потолок).
const MAX_CACHED_TILES: usize = 96;
/// Лимит одновременно запекаемых тайлов в фоне.
pub const MAX_TILES_IN_FLIGHT: usize = 4;

/// Ключ тайла в 2D-пирамиде уровней масштаба (`level` — степень двойки масштаба).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileKey {
    pub level: i32,
    pub tx: i32,
    pub ty: i32,
}

impl TileKey {
    /// Возвращает мировой масштаб уровня (`пикселей тайла / мировых единиц`), всегда степень двойки.
    #[inline]
    pub fn scale(level: i32) -> f32 {
        2.0f32.powi(level)
    }

    /// Размер одного тайла `512×512` в мировых единицах холста для уровня `level`.
    #[inline]
    pub fn tile_world_size(level: i32) -> f32 {
        (OVERVIEW_TILE_PX as f32) / Self::scale(level)
    }

    /// Мировые границы `(min, max)` этого тайла.
    #[inline]
    pub fn world_bounds(self) -> (Vec2, Vec2) {
        let size = Self::tile_world_size(self.level);
        let min = Vec2::new(self.tx as f32 * size, self.ty as f32 * size);
        (min, min + Vec2::splat(size))
    }

    /// Мировой центр тайла (для сортировки очереди запекания от центра экрана наружу).
    #[inline]
    pub fn world_center(self) -> Vec2 {
        let size = Self::tile_world_size(self.level);
        Vec2::new((self.tx as f32 + 0.5) * size, (self.ty as f32 + 0.5) * size)
    }

    /// Родительский тайл на более крупном обзорном уровне (`level - 1`) — для Mip-подложки без дыр при зуме.
    #[inline]
    pub fn parent(self) -> Self {
        Self {
            level: self.level - 1,
            tx: self.tx.div_euclid(2),
            ty: self.ty.div_euclid(2),
        }
    }
}

/// Подбирает дискретный уровень пирамиды тайлов под текущий масштаб камеры `zoom`.
/// Каждое увеличение `level` на `+1` ровно вдвое уменьшает размер тайла в мировых единицах.
pub fn zoom_level_for_camera(zoom: f32) -> i32 {
    let clamped = if zoom.is_finite() {
        zoom.clamp(0.0005, 4.0)
    } else {
        0.02
    };
    ((clamped.log2() + 0.35).floor() as i32).clamp(-11, 1)
}

/// Возвращает диапазон координат тайлов `(tx_min..=tx_max, ty_min..=ty_max)`, покрывающих мировую область.
pub fn visible_tile_range(
    level: i32,
    vis_min: Vec2,
    vis_max: Vec2,
) -> (i32, i32, i32, i32) {
    let tile_world = TileKey::tile_world_size(level).max(1.0);
    let tx_min = (vis_min.x / tile_world).floor().clamp(-100_000.0, 100_000.0) as i32;
    let tx_max = (vis_max.x / tile_world).floor().clamp(-100_000.0, 100_000.0) as i32;
    let ty_min = (vis_min.y / tile_world).floor().clamp(-100_000.0, 100_000.0) as i32;
    let ty_max = (vis_max.y / tile_world).floor().clamp(-100_000.0, 100_000.0) as i32;
    (tx_min, tx_max, ty_min, ty_max)
}

/// Узел пространственного R-дерева (`rstar`) для мгновенного поиска карточек в окне или тайле.
#[derive(Debug, Clone, Copy)]
struct SpatialBoardItem {
    item_idx: usize,
    min: [f32; 2],
    max: [f32; 2],
}

impl RTreeObject for SpatialBoardItem {
    type Envelope = AABB<[f32; 2]>;

    fn envelope(&self) -> Self::Envelope {
        AABB::from_corners(self.min, self.max)
    }
}

/// Готовая текстура тайла в кэше с метаданными актуальности.
#[derive(Debug, Clone)]
pub struct CachedOverviewTile {
    pub handle: Handle,
    pub geometry_revision: u64,
    pub built_revision: u64,
    pub had_placeholders: bool,
    pub last_used_tick: u64,
}

/// Элемент списка отрисовки тайлов на экране (либо точный тайл, либо Mip-подложка).
#[derive(Debug, Clone)]
pub struct RenderOverviewTile {
    pub key: TileKey,
    pub world_origin: Vec2,
    pub world_size: f32,
    pub handle: Handle,
}

/// Полный план отрисовки тайловой подложки для текущего кадра.
#[derive(Debug, Default)]
pub struct OverviewTileRenderPlan {
    /// Более грубые родительские тайлы (рисуются только там, где ещё нет ни одного дочернего `exact_tile`,
    /// чтобы прозрачный фон новых тайлов никогда не смешивался со старой подложкой).
    pub mip_fallbacks: Vec<RenderOverviewTile>,
    /// Точные тайлы текущего уровня масштаба.
    pub exact_tiles: Vec<RenderOverviewTile>,
    /// Мировые границы клеток текущего уровня без покрытия (`exact_tiles` и `mip_fallbacks`),
    /// для которых временно рисуются мгновенные цветные плашки актуальных позиций.
    pub uncovered_cells: Vec<(Vec2, Vec2)>,
    /// Есть ли в видимой области непокрытые клетки (удобный флаг поверх `uncovered_cells`).
    pub has_uncovered_regions: bool,
}

impl OverviewTileRenderPlan {
    /// Возвращает `true`, если точка `world_pt` попадает в ещё не запечённую клетку тайловой сетки.
    #[inline]
    pub fn contains_uncovered_point(&self, world_pt: Vec2) -> bool {
        if !self.has_uncovered_regions {
            return false;
        }
        if self.uncovered_cells.is_empty() {
            return true;
        }
        self.uncovered_cells.iter().any(|(umin, umax)| {
            world_pt.x >= umin.x
                && world_pt.x <= umax.x
                && world_pt.y >= umin.y
                && world_pt.y <= umax.y
        })
    }
}

/// Лёгкий снимок карточки для потокобезопасного запекания одного тайла `512×512` в фоне (`Arc::clone`, 0 копий пикселей).
#[derive(Debug, Clone)]
pub struct TileBakeItem {
    pub id: CanvasItemId,
    pub position: Vec2,
    pub size: Vec2,
    pub z_index: i64,
    pub rotation_deg: f32,
    pub flip_x: bool,
    pub flip_y: bool,
    pub crop_uv: [f32; 4],
    pub lod: Arc<LodPyramid>,
}

/// Фоновая задача запекания одного обзорного тайла `512×512`.
#[derive(Debug, Clone)]
pub struct TileBakeJob {
    pub key: TileKey,
    pub world_origin: Vec2,
    pub world_size: f32,
    pub geometry_revision: u64,
    pub target_revision: u64,
    pub is_light_theme: bool,
    pub items: Vec<TileBakeItem>,
}

/// Результат фонового запекания тайла `512×512`.
#[derive(Debug, Clone)]
pub struct TileBakeResult {
    pub key: TileKey,
    pub geometry_revision: u64,
    pub target_revision: u64,
    pub handle: Handle,
    pub had_placeholders: bool,
}

/// Кэш обзорных тайлов `512×512` + пространственный индекс `rstar` для сцен на тысячи и десятки тысяч фото.
#[derive(Debug, Clone)]
pub struct OverviewTileCache {
    /// Пространственное R-дерево по всем карточкам доски (перестраивается только при изменении раскладки).
    spatial_tree: RTree<SpatialBoardItem>,
    spatial_built_for_revision: u64,
    spatial_item_count: usize,

    /// Ревизия геометрии/состава холста (растёт при загрузке, слиянии `.pur`/`.rfb`, сортировке, перемещении, ресайзе, обрезке, удалении, Undo/Redo).
    /// Любые тайлы от предыдущей `geometry_revision` немедленно сбрасываются и никогда не принимаются из фона.
    geometry_revision: u64,
    /// Ревизия пиксельного содержимого тайлов (растёт и при смене геометрии, и при точечной подгрузке 64px-превью без пересборки R-дерева).
    content_revision: u64,
    /// Индивидуальные ревизии грязных тайлов (при точечной подгрузке 64px-превью старый тайл остаётся на экране, пока печётся новый).
    dirty_tiles: HashMap<TileKey, u64>,
    /// Все запечённые тайлы по ключу `(level, tx, ty)`.
    tiles: HashMap<TileKey, CachedOverviewTile>,
    /// Тайлы, которые прямо сейчас пекутся в фоновом пуле (`TileKey -> target_revision`).
    in_flight: HashMap<TileKey, u64>,
    /// Счётчик обращений для LRU-вытеснения старых тайлов сверх `MAX_CACHED_TILES`.
    lru_clock: u64,
    /// Тема, под которую запечены заглушки тайлов (при смене тёмной/светлой темы перепекаем только тайлы с заглушками).
    last_light_theme: Option<bool>,
}

impl Default for OverviewTileCache {
    fn default() -> Self {
        Self::new()
    }
}

impl OverviewTileCache {
    pub fn new() -> Self {
        Self {
            spatial_tree: RTree::new(),
            spatial_built_for_revision: u64::MAX,
            spatial_item_count: 0,
            geometry_revision: 1,
            content_revision: 1,
            dirty_tiles: HashMap::new(),
            tiles: HashMap::new(),
            in_flight: HashMap::new(),
            lru_clock: 0,
            last_light_theme: None,
        }
    }

    /// Полный сброс кэша и индекса (при очистке холста или открытии новой сцены).
    pub fn clear_all(&mut self) {
        self.spatial_tree = RTree::new();
        self.spatial_built_for_revision = u64::MAX;
        self.spatial_item_count = 0;
        self.geometry_revision = self.geometry_revision.wrapping_add(1).max(1);
        self.content_revision = self.content_revision.wrapping_add(1).max(1);
        self.dirty_tiles.clear();
        self.tiles.clear();
        self.in_flight.clear();
    }

    /// Жёстко инвалидирует пространственный индекс и сбрасывает ВСЕ обзорные тайлы на ВСЕХ уровнях зума.
    /// Вызывается при любом изменении раскладки/геометрии (слияние `.pur`/`.rfb`, сортировка по цвету,
    /// перемещение, ресайз, поворот, обрезка, удаление, Undo/Redo), чтобы при отдалении никогда не
    /// всплывали старые позиции картинок и «острова-призраки».
    pub fn invalidate_all_layout(&mut self) {
        self.geometry_revision = self.geometry_revision.wrapping_add(1).max(1);
        self.content_revision = self.content_revision.wrapping_add(1).max(1);
        self.spatial_built_for_revision = u64::MAX;
        self.tiles.clear();
        self.dirty_tiles.clear();
        self.in_flight.clear();
    }

    /// Точечно помечает устаревшими только те кэшированные тайлы, которые пересекаются с мировой областью `(min, max)`:
    /// - при `layout_changed == true` выполняет полный сброс геометрии (`invalidate_all_layout`);
    /// - при `layout_changed == false` (фоновая подгрузка 64px превью на неподвижной карточке) не трогает
    ///   R-дерево и плавно заменяет только задетые тайлы без мигания.
    pub fn invalidate_world_rect(&mut self, min: Vec2, max: Vec2, layout_changed: bool) {
        if layout_changed {
            self.invalidate_all_layout();
            return;
        }
        self.content_revision = self.content_revision.wrapping_add(1).max(1);
        let rev = self.content_revision;
        for &key in self.tiles.keys() {
            let (tmin, tmax) = key.world_bounds();
            if tmax.x >= min.x && tmin.x <= max.x && tmax.y >= min.y && tmin.y <= max.y {
                self.dirty_tiles.insert(key, rev);
            }
        }
    }

    /// Гарантирует актуальность пространственного индекса `rstar` для списка карточек `items`.
    pub fn ensure_spatial_index(&mut self, items: &[CanvasItem]) {
        if self.spatial_built_for_revision == self.geometry_revision
            && self.spatial_item_count == items.len()
        {
            return;
        }
        let nodes: Vec<SpatialBoardItem> = items
            .iter()
            .enumerate()
            .map(|(item_idx, it)| {
                let (min, max) = it.aabb();
                SpatialBoardItem {
                    item_idx,
                    min: [min.x, min.y],
                    max: [max.x, max.y],
                }
            })
            .collect();
        self.spatial_tree = RTree::bulk_load(nodes);
        self.spatial_built_for_revision = self.geometry_revision;
        self.spatial_item_count = items.len();
    }

    /// Быстро возвращает индексы карточек, пересекающих мировую область `(min, max)` через R-дерево (`O(log N + K)`).
    pub fn query_indices_in_rect(&self, items: &[CanvasItem], min: Vec2, max: Vec2) -> Vec<usize> {
        if items.is_empty() {
            return Vec::new();
        }
        if self.spatial_built_for_revision != self.geometry_revision
            || self.spatial_item_count != items.len()
        {
            return items
                .iter()
                .enumerate()
                .filter(|(_, it)| it.intersects_rect(min, max))
                .map(|(i, _)| i)
                .collect();
        }

        let env = AABB::from_corners([min.x, min.y], [max.x, max.y]);
        self.spatial_tree
            .locate_in_envelope_intersecting(&env)
            .map(|entry| entry.item_idx)
            .filter(|&idx| idx < items.len())
            .collect()
    }

    /// Возвращает число видимых карточек в прямоугольнике `(vis_min, vis_max)` без лишних аллокаций.
    pub fn count_visible_items(&self, items: &[CanvasItem], vis_min: Vec2, vis_max: Vec2) -> usize {
        if items.is_empty() {
            return 0;
        }
        if self.spatial_built_for_revision != self.geometry_revision
            || self.spatial_item_count != items.len()
        {
            return items
                .iter()
                .filter(|it| it.intersects_rect(vis_min, vis_max))
                .count();
        }

        let env = AABB::from_corners([vis_min.x, vis_min.y], [vis_max.x, vis_max.y]);
        self.spatial_tree
            .locate_in_envelope_intersecting(&env)
            .count()
    }

    /// Строит план отрисовки тайлов для текущего вида камеры (`exact_tiles` + неперекрывающиеся `mip_fallbacks`).
    pub fn build_render_plan(
        &self,
        vis_min: Vec2,
        vis_max: Vec2,
        camera_zoom: f32,
    ) -> OverviewTileRenderPlan {
        let level = zoom_level_for_camera(camera_zoom);
        let (tx_min, tx_max, ty_min, ty_max) = visible_tile_range(level, vis_min, vis_max);
        let total_x = (tx_max as i64 - tx_min as i64 + 1).max(0);
        let total_y = (ty_max as i64 - ty_min as i64 + 1).max(0);
        if total_x * total_y > 144 {
            return OverviewTileRenderPlan {
                mip_fallbacks: Vec::new(),
                exact_tiles: Vec::new(),
                uncovered_cells: Vec::new(),
                has_uncovered_regions: true,
            };
        }

        let mut plan = OverviewTileRenderPlan::default();
        let mut missing_keys: Vec<TileKey> = Vec::new();
        // Запоминаем всех предков уже готовых `exact_tiles`, чтобы никогда не подкладывать
        // грубый родительский `mip_fallback` под прозрачные участки готового дочернего тайла.
        let mut blocked_ancestors: HashSet<TileKey> = HashSet::new();

        for ty in ty_min..=ty_max {
            for tx in tx_min..=tx_max {
                let key = TileKey { level, tx, ty };
                if let Some(entry) = self.tiles.get(&key) {
                    if entry.geometry_revision == self.geometry_revision {
                        let (origin, _) = key.world_bounds();
                        plan.exact_tiles.push(RenderOverviewTile {
                            key,
                            world_origin: origin,
                            world_size: TileKey::tile_world_size(level),
                            handle: entry.handle.clone(),
                        });
                        let mut anc = key;
                        for _ in 0..4 {
                            anc = anc.parent();
                            blocked_ancestors.insert(anc);
                        }
                        continue;
                    }
                }
                missing_keys.push(key);
            }
        }

        let mut seen_fallbacks: HashSet<TileKey> = HashSet::new();
        for key in missing_keys {
            // Ищем ближайшего актуального родителя (1..=4 уровня выше), не перекрывающего ни один `exact_tile`
            let mut found_mip = false;
            let mut cur = key;
            for _ in 0..4 {
                cur = cur.parent();
                if blocked_ancestors.contains(&cur) {
                    continue;
                }
                if let Some(parent_entry) = self.tiles.get(&cur) {
                    if parent_entry.geometry_revision == self.geometry_revision {
                        if seen_fallbacks.insert(cur) {
                            let (p_origin, _) = cur.world_bounds();
                            plan.mip_fallbacks.push(RenderOverviewTile {
                                key: cur,
                                world_origin: p_origin,
                                world_size: TileKey::tile_world_size(cur.level),
                                handle: parent_entry.handle.clone(),
                            });
                        }
                        found_mip = true;
                        break;
                    }
                }
            }

            if !found_mip {
                plan.uncovered_cells.push(key.world_bounds());
                plan.has_uncovered_regions = true;
            }
        }

        plan
    }

    fn tile_needs_bake(&self, key: TileKey) -> bool {
        match self.tiles.get(&key) {
            None => !self.in_flight.contains_key(&key),
            Some(entry) => {
                if entry.geometry_revision < self.geometry_revision {
                    return !self.in_flight.contains_key(&key);
                }
                if let Some(&dirty_rev) = self.dirty_tiles.get(&key) {
                    entry.built_revision < dirty_rev
                        && self
                            .in_flight
                            .get(&key)
                            .copied()
                            .map_or(true, |flight_rev| flight_rev < dirty_rev)
                } else {
                    false
                }
            }
        }
    }

    /// Проверяет, есть ли в видимой области отсутствующие или устаревшие тайлы (для подписки тикера).
    pub fn has_pending_visible_tiles(
        &self,
        items: &[CanvasItem],
        vis_min: Vec2,
        vis_max: Vec2,
        camera_zoom: f32,
    ) -> bool {
        if self.count_visible_items(items, vis_min, vis_max) <= OVERVIEW_TILE_VISIBLE_THRESHOLD {
            return false;
        }
        let level = zoom_level_for_camera(camera_zoom);
        let (tx_min, tx_max, ty_min, ty_max) = visible_tile_range(level, vis_min, vis_max);
        let total_x = (tx_max as i64 - tx_min as i64 + 1).max(0);
        let total_y = (ty_max as i64 - ty_min as i64 + 1).max(0);
        if total_x * total_y > 144 {
            return false;
        }

        for ty in ty_min..=ty_max {
            for tx in tx_min..=tx_max {
                let key = TileKey { level, tx, ty };
                if self.tile_needs_bake(key) {
                    // Если тайл уже лежит в кэше и помечен грязным — его нужно обработать даже при 0 карточках (чтобы удалить)
                    if self.tiles.contains_key(&key) {
                        return true;
                    }
                    let (tmin, tmax) = key.world_bounds();
                    if self.count_visible_items(items, tmin, tmax) > 0 {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Собирает до `max_jobs` приоритетных фоновых задач запекания видимых тайлов
    /// (отсортированных от центра экрана наружу, так чтобы вся доска равномерно проявилась целиком).
    pub fn plan_bake_jobs(
        &mut self,
        items: &[CanvasItem],
        vis_min: Vec2,
        vis_max: Vec2,
        camera_zoom: f32,
        is_light_theme: bool,
        max_jobs: usize,
    ) -> Vec<TileBakeJob> {
        self.ensure_spatial_index(items);

        if self.last_light_theme != Some(is_light_theme) {
            self.last_light_theme = Some(is_light_theme);
            let rev = self.content_revision.wrapping_add(1).max(1);
            self.content_revision = rev;
            for (&k, entry) in &self.tiles {
                if entry.had_placeholders {
                    self.dirty_tiles.insert(k, rev);
                }
            }
        }

        let visible_total = self.count_visible_items(items, vis_min, vis_max);
        if visible_total <= OVERVIEW_TILE_VISIBLE_THRESHOLD || max_jobs == 0 {
            return Vec::new();
        }

        let avail_slots = MAX_TILES_IN_FLIGHT
            .saturating_sub(self.in_flight.len())
            .min(max_jobs);
        if avail_slots == 0 {
            return Vec::new();
        }

        self.lru_clock = self.lru_clock.wrapping_add(1);
        let tick = self.lru_clock;
        let level = zoom_level_for_camera(camera_zoom);
        let (tx_min, tx_max, ty_min, ty_max) = visible_tile_range(level, vis_min, vis_max);
        let total_x = (tx_max as i64 - tx_min as i64 + 1).max(0);
        let total_y = (ty_max as i64 - ty_min as i64 + 1).max(0);
        if total_x * total_y > 144 {
            return Vec::new();
        }

        let vp_center = (vis_min + vis_max) * 0.5;
        let mut candidates: Vec<(TileKey, bool, f32)> = Vec::new();

        for ty in ty_min..=ty_max {
            for tx in tx_min..=tx_max {
                let key = TileKey { level, tx, ty };
                if let Some(entry) = self.tiles.get_mut(&key) {
                    entry.last_used_tick = tick;
                }
                if self.tile_needs_bake(key) {
                    let is_missing = !self.tiles.contains_key(&key);
                    let dist_sq = (key.world_center() - vp_center).length_squared();
                    candidates.push((key, is_missing, dist_sq));
                }
            }
        }

        // Сначала запекаем совсем отсутствующие тайлы (от центра наружу), затем обновляем устаревшие
        candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.total_cmp(&b.2)));

        let mut jobs = Vec::with_capacity(avail_slots);
        for (key, _, _) in candidates {
            if jobs.len() >= avail_slots {
                break;
            }
            let (tmin, tmax) = key.world_bounds();
            let indices = self.query_indices_in_rect(items, tmin, tmax);
            if indices.is_empty() {
                // Пустой тайл без карточек не занимает слот VRAM — если старый тайл там был, удаляем
                self.tiles.remove(&key);
                self.dirty_tiles.remove(&key);
                continue;
            }

            let mut bake_items: Vec<TileBakeItem> = Vec::with_capacity(indices.len());
            for idx in indices {
                let it = &items[idx];
                bake_items.push(TileBakeItem {
                    id: it.id,
                    position: it.position,
                    size: it.size,
                    z_index: it.z_index,
                    rotation_deg: it.rotation_deg,
                    flip_x: it.flip_x,
                    flip_y: it.flip_y,
                    crop_uv: it.crop_uv,
                    lod: Arc::clone(&it.lod),
                });
            }
            bake_items.sort_by_key(|b| b.z_index);

            let target_rev = self
                .dirty_tiles
                .get(&key)
                .copied()
                .unwrap_or(self.content_revision)
                .max(self.content_revision);
            self.in_flight.insert(key, target_rev);
            jobs.push(TileBakeJob {
                key,
                world_origin: tmin,
                world_size: TileKey::tile_world_size(key.level),
                geometry_revision: self.geometry_revision,
                target_revision: target_rev,
                is_light_theme,
                items: bake_items,
            });
        }

        jobs
    }

    /// Принимает готовый запечённый тайл из фонового потока и при необходимости вытесняет старые по LRU.
    /// Запоздалые тайлы от устаревшей `geometry_revision` (до сортировки / слияния `.pur` / перемещения)
    /// отбрасываются немедленно и никогда не перезаписывают свежую раскладку.
    pub fn apply_baked_tile(&mut self, result: TileBakeResult) {
        if self.in_flight.get(&result.key).copied() == Some(result.target_revision) {
            self.in_flight.remove(&result.key);
        }

        if result.geometry_revision < self.geometry_revision {
            return;
        }
        if let Some(existing) = self.tiles.get(&result.key) {
            if existing.geometry_revision == result.geometry_revision
                && existing.built_revision > result.target_revision
            {
                return;
            }
        }

        self.lru_clock = self.lru_clock.wrapping_add(1);
        let tick = self.lru_clock;

        if let Some(&dirty_rev) = self.dirty_tiles.get(&result.key) {
            if result.target_revision >= dirty_rev {
                self.dirty_tiles.remove(&result.key);
            }
        }

        self.tiles.insert(
            result.key,
            CachedOverviewTile {
                handle: result.handle,
                geometry_revision: result.geometry_revision,
                built_revision: result.target_revision,
                had_placeholders: result.had_placeholders,
                last_used_tick: tick,
            },
        );

        if self.tiles.len() > MAX_CACHED_TILES {
            let excess = self.tiles.len() - MAX_CACHED_TILES;
            let mut order: Vec<(TileKey, u64)> = self
                .tiles
                .iter()
                .map(|(&k, v)| (k, v.last_used_tick))
                .collect();
            order.sort_by_key(|(_, used)| *used);
            for (evict_key, _) in order.into_iter().take(excess) {
                if evict_key != result.key {
                    self.tiles.remove(&evict_key);
                    self.dirty_tiles.remove(&evict_key);
                }
            }
        }
    }

    pub fn cached_tile_count(&self) -> usize {
        self.tiles.len()
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }
}

/// Запекает один обзорный тайл `512×512` на CPU из компактных `64 px` микро-буферов (`thumb_bmp`) и `avg_rgb`.
/// Прозрачные области между фото остаются `alpha = 0`, чтобы просвечивал фон и точечная сетка холста.
pub fn bake_overview_tile_blocking(job: TileBakeJob) -> TileBakeResult {
    let tile_px = OVERVIEW_TILE_PX as usize;
    let mut canvas = vec![0u8; tile_px * tile_px * 4];
    let scale = (OVERVIEW_TILE_PX as f32) / job.world_size.max(1.0);
    let mut had_placeholders = false;

    let placeholder_rgb: [u8; 3] = if job.is_light_theme {
        [0xD2, 0xD6, 0xDF]
    } else {
        [0x28, 0x2A, 0x32]
    };

    for item in &job.items {
        let fx0 = (item.position.x - job.world_origin.x) * scale;
        let fy0 = (item.position.y - job.world_origin.y) * scale;
        let fw = item.size.x * scale;
        let fh = item.size.y * scale;
        let fx1 = fx0 + fw;
        let fy1 = fy0 + fh;

        if fx1 <= 0.0 || fy1 <= 0.0 || fx0 >= OVERVIEW_TILE_PX as f32 || fy0 >= OVERVIEW_TILE_PX as f32 {
            continue;
        }
        if fw < 0.6 && fh < 0.6 {
            continue;
        }

        let x0 = (fx0.floor() as i32).clamp(0, OVERVIEW_TILE_PX as i32) as usize;
        let y0 = (fy0.floor() as i32).clamp(0, OVERVIEW_TILE_PX as i32) as usize;
        let x1 = (fx1.ceil() as i32).clamp(0, OVERVIEW_TILE_PX as i32) as usize;
        let y1 = (fy1.ceil() as i32).clamp(0, OVERVIEW_TILE_PX as i32) as usize;

        if x1 <= x0 || y1 <= y0 {
            continue;
        }

        if item.lod.is_placeholder {
            had_placeholders = true;
            fill_solid_rect(&mut canvas, tile_px, x0, y0, x1, y1, placeholder_rgb);
            continue;
        }

        let dst_w = x1 - x0;
        let dst_h = y1 - y0;
        let src_bmp = &item.lod.thumb_bmp;

        // Для микроскопических карточек (< 3 px на тайле) достаточно 1 прохода заливки среднего тона
        if dst_w < 3 || dst_h < 3 || src_bmp.width <= 1 || src_bmp.height <= 1 {
            fill_solid_rect(&mut canvas, tile_px, x0, y0, x1, y1, item.lod.avg_rgb);
            continue;
        }

        let c = sanitize_crop_uv(item.crop_uv);
        let has_transform = item.flip_x
            || item.flip_y
            || item.rotation_deg.abs() > 0.1
            || c[0] > 0.001
            || c[1] > 0.001
            || c[2] < 0.999
            || c[3] < 0.999;

        if has_transform {
            let transformed = apply_nondestructive_transform(
                src_bmp,
                c,
                item.flip_x,
                item.flip_y,
                item.rotation_deg,
            );
            blit_rgba_scaled(
                &mut canvas,
                tile_px,
                &transformed.rgba,
                transformed.width as usize,
                transformed.height as usize,
                fx0,
                fy0,
                fw.max(1.0),
                fh.max(1.0),
                x0,
                y0,
                x1,
                y1,
            );
        } else {
            blit_rgba_scaled(
                &mut canvas,
                tile_px,
                &src_bmp.rgba,
                src_bmp.width as usize,
                src_bmp.height as usize,
                fx0,
                fy0,
                fw.max(1.0),
                fh.max(1.0),
                x0,
                y0,
                x1,
                y1,
            );
        }
    }

    let handle = Handle::from_rgba(OVERVIEW_TILE_PX, OVERVIEW_TILE_PX, canvas);
    TileBakeResult {
        key: job.key,
        geometry_revision: job.geometry_revision,
        target_revision: job.target_revision,
        handle,
        had_placeholders,
    }
}

#[inline]
fn fill_solid_rect(
    canvas: &mut [u8],
    stride_px: usize,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    rgb: [u8; 3],
) {
    let pixel = [rgb[0], rgb[1], rgb[2], 255];
    for y in y0..y1 {
        let row_off = y * stride_px * 4;
        for x in x0..x1 {
            let off = row_off + x * 4;
            canvas[off..off + 4].copy_from_slice(&pixel);
        }
    }
}

/// Быстрая вклейка `thumb_bmp` (`<= 64 px`) в пиксельную область обзорного тайла с билинейной фильтрацией
/// и корректным альфа-смешиванием (для PNG со скруглениями и наклонённых карточек).
#[allow(clippy::too_many_arguments)]
fn blit_rgba_scaled(
    canvas: &mut [u8],
    stride_px: usize,
    src: &[u8],
    src_w: usize,
    src_h: usize,
    fx0: f32,
    fy0: f32,
    fw: f32,
    fh: f32,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
) {
    if src_w == 0 || src_h == 0 || src.len() < src_w * src_h * 4 {
        return;
    }
    let inv_fw = 1.0 / fw.max(1e-4);
    let inv_fh = 1.0 / fh.max(1e-4);
    let max_sx = (src_w - 1) as f32;
    let max_sy = (src_h - 1) as f32;

    for y in y0..y1 {
        let v = (((y as f32 + 0.5) - fy0) * inv_fh).clamp(0.0, 1.0);
        let sy_f = v * max_sy;
        let sy0 = sy_f as usize;
        let sy1 = (sy0 + 1).min(src_h - 1);
        let ty = sy_f - sy0 as f32;
        let ity = 1.0 - ty;

        let src_row0 = sy0 * src_w * 4;
        let src_row1 = sy1 * src_w * 4;
        let dst_row = y * stride_px * 4;

        for x in x0..x1 {
            let u = (((x as f32 + 0.5) - fx0) * inv_fw).clamp(0.0, 1.0);
            let sx_f = u * max_sx;
            let sx0 = sx_f as usize;
            let sx1 = (sx0 + 1).min(src_w - 1);
            let tx = sx_f - sx0 as f32;
            let itx = 1.0 - tx;

            let w00 = itx * ity;
            let w10 = tx * ity;
            let w01 = itx * ty;
            let w11 = tx * ty;

            let i00 = src_row0 + sx0 * 4;
            let i10 = src_row0 + sx1 * 4;
            let i01 = src_row1 + sx0 * 4;
            let i11 = src_row1 + sx1 * 4;

            let sa = (src[i00 + 3] as f32 * w00
                + src[i10 + 3] as f32 * w10
                + src[i01 + 3] as f32 * w01
                + src[i11 + 3] as f32 * w11)
                .round()
                .clamp(0.0, 255.0) as u8;
            if sa == 0 {
                continue;
            }

            let sr = (src[i00] as f32 * w00
                + src[i10] as f32 * w10
                + src[i01] as f32 * w01
                + src[i11] as f32 * w11)
                .round()
                .clamp(0.0, 255.0) as u8;
            let sg = (src[i00 + 1] as f32 * w00
                + src[i10 + 1] as f32 * w10
                + src[i01 + 1] as f32 * w01
                + src[i11 + 1] as f32 * w11)
                .round()
                .clamp(0.0, 255.0) as u8;
            let sb = (src[i00 + 2] as f32 * w00
                + src[i10 + 2] as f32 * w10
                + src[i01 + 2] as f32 * w01
                + src[i11 + 2] as f32 * w11)
                .round()
                .clamp(0.0, 255.0) as u8;

            let dst_off = dst_row + x * 4;
            if sa == 255 || canvas[dst_off + 3] == 0 {
                canvas[dst_off] = sr;
                canvas[dst_off + 1] = sg;
                canvas[dst_off + 2] = sb;
                canvas[dst_off + 3] = sa;
            } else {
                let a = sa as u32;
                let inv_a = 255 - a;
                let da = canvas[dst_off + 3] as u32;
                let out_a = a + (da * inv_a + 127) / 255;
                if out_a > 0 {
                    canvas[dst_off] =
                        ((sr as u32 * a + canvas[dst_off] as u32 * da * inv_a / 255) / out_a)
                            .min(255) as u8;
                    canvas[dst_off + 1] =
                        ((sg as u32 * a + canvas[dst_off + 1] as u32 * da * inv_a / 255) / out_a)
                            .min(255) as u8;
                    canvas[dst_off + 2] =
                        ((sb as u32 * a + canvas[dst_off + 2] as u32 * da * inv_a / 255) / out_a)
                            .min(255) as u8;
                    canvas[dst_off + 3] = out_a.min(255) as u8;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::formats::{build_lod_pyramid, build_placeholder_lod, RgbaBitmap};
    use crate::io::source::MediaSource;
    use std::path::PathBuf;

    fn make_grid_items(count: usize, placeholder: bool) -> Vec<CanvasItem> {
        let lod = if placeholder {
            Arc::new(build_placeholder_lod())
        } else {
            let bmp = RgbaBitmap {
                width: 32,
                height: 24,
                rgba: [210u8, 120, 80, 255].repeat(32 * 24),
            };
            Arc::new(build_lod_pyramid(&bmp))
        };

        let cols = 50usize;
        (0..count)
            .map(|i| {
                let c = (i % cols) as f32;
                let r = (i / cols) as f32;
                CanvasItem::new(
                    (i + 1) as u64,
                    MediaSource::DiskFile(PathBuf::from(format!("tile_ref_{}.jpg", i))),
                    Vec2::new(c * 420.0, r * 320.0),
                    Vec2::new(380.0, 280.0),
                    (1920, 1440),
                    250_000,
                    (i + 1) as i64,
                    Arc::clone(&lod),
                )
            })
            .collect()
    }

    #[test]
    fn test_tile_pyramid_covers_thousands_of_items_and_uses_mip_fallback() {
        let items = make_grid_items(600, false);
        let mut cache = OverviewTileCache::new();

        // Широкий обзор всей доски (600 видимых карточек > OVERVIEW_TILE_VISIBLE_THRESHOLD)
        let vis_min = Vec2::new(-1000.0, -1000.0);
        let vis_max = Vec2::new(24_000.0, 6_000.0);
        let zoom_far = 0.04;

        let jobs = cache.plan_bake_jobs(&items, vis_min, vis_max, zoom_far, false, 4);
        assert!(!jobs.is_empty());
        assert!(jobs.len() <= MAX_TILES_IN_FLIGHT);

        for job in jobs {
            assert!(!job.items.is_empty());
            let res = bake_overview_tile_blocking(job);
            assert!(!res.had_placeholders);
            cache.apply_baked_tile(res);
        }
        assert!(cache.cached_tile_count() > 0);

        // Приближаем на 1 уровень глубже (zoom_far * 2.0): пока новые тайлы не запеклись,
        // план обязан выдать Mip-подложку с родительского уровня без серых дыр!
        let plan_zoomed = cache.build_render_plan(
            Vec2::new(1000.0, 500.0),
            Vec2::new(8000.0, 3500.0),
            zoom_far * 2.0,
        );
        assert!(!plan_zoomed.mip_fallbacks.is_empty());
    }

    #[test]
    fn test_targeted_dirty_invalidation_rebakes_only_touched_tile() {
        let mut items = make_grid_items(260, true);
        let mut cache = OverviewTileCache::new();
        let vis_min = Vec2::ZERO;
        let vis_max = Vec2::new(22_000.0, 3_000.0);
        let zoom = 0.04;

        // Запекаем все видимые тайлы в состоянии заглушек
        loop {
            let jobs = cache.plan_bake_jobs(&items, vis_min, vis_max, zoom, false, 4);
            if jobs.is_empty() {
                break;
            }
            for job in jobs {
                let res = bake_overview_tile_blocking(job);
                assert!(res.had_placeholders);
                cache.apply_baked_tile(res);
            }
        }
        assert!(cache.cached_tile_count() >= 2);
        assert!(!cache.has_pending_visible_tiles(&items, vis_min, vis_max, zoom));

        // Имитируем приход 64px превью для самой первой карточки в (0, 0)
        let real_bmp = RgbaBitmap {
            width: 32,
            height: 24,
            rgba: [60u8, 190, 240, 255].repeat(32 * 24),
        };
        items[0].lod = Arc::new(build_lod_pyramid(&real_bmp));
        let (imin, imax) = items[0].aabb();
        cache.invalidate_world_rect(imin, imax, false);

        // В очередь должен попасть ровно 1 задетый тайл (а не вся доска!)
        let rebake_jobs = cache.plan_bake_jobs(&items, vis_min, vis_max, zoom, false, 4);
        assert_eq!(rebake_jobs.len(), 1);
        assert_eq!(rebake_jobs[0].key.tx, 0);
        assert_eq!(rebake_jobs[0].key.ty, 0);
    }

    #[test]
    fn test_invalidate_all_layout_clears_all_zoom_levels_immediately() {
        let items = make_grid_items(300, false);
        let mut cache = OverviewTileCache::new();
        let vis_min = Vec2::new(-500.0, -500.0);
        let vis_max = Vec2::new(22_000.0, 4_000.0);

        // Запекаем тайлы сразу на двух разных уровнях масштаба
        for zoom in [0.04f32, 0.08f32] {
            let jobs = cache.plan_bake_jobs(&items, vis_min, vis_max, zoom, false, 4);
            assert!(!jobs.is_empty());
            for job in jobs {
                cache.apply_baked_tile(bake_overview_tile_blocking(job));
            }
        }
        assert!(cache.cached_tile_count() >= 2);

        // Смена раскладки (сортировка по цвету / добавление 2-го .pur) мгновенно очищает ВСЕ уровни зума
        cache.invalidate_all_layout();
        assert_eq!(cache.cached_tile_count(), 0);
        assert_eq!(cache.in_flight_count(), 0);

        let plan_far = cache.build_render_plan(vis_min, vis_max, 0.04);
        assert!(plan_far.exact_tiles.is_empty());
        assert!(plan_far.mip_fallbacks.is_empty());
        assert!(plan_far.has_uncovered_regions);
    }

    #[test]
    fn test_stale_inflight_tile_from_old_geometry_is_discarded() {
        let items = make_grid_items(260, false);
        let mut cache = OverviewTileCache::new();
        let vis_min = Vec2::ZERO;
        let vis_max = Vec2::new(22_000.0, 3_000.0);
        let zoom = 0.04;

        let jobs_before = cache.plan_bake_jobs(&items, vis_min, vis_max, zoom, false, 2);
        assert!(!jobs_before.is_empty());
        let stale_result = bake_overview_tile_blocking(jobs_before[0].clone());

        // Пока фоновый тайл пёкся, пользователь выровнял доску по градиенту
        cache.invalidate_all_layout();
        // Запоздалый тайл от старой раскладки обязан быть отброшен!
        cache.apply_baked_tile(stale_result);
        assert_eq!(cache.cached_tile_count(), 0);
    }

    #[test]
    fn test_dirty_emptied_tile_is_detected_and_removed_and_mip_never_overlaps_exact() {
        let mut items = make_grid_items(260, false);
        let mut cache = OverviewTileCache::new();
        let vis_min = Vec2::ZERO;
        let vis_max = Vec2::new(22_000.0, 3_000.0);
        let zoom_far = 0.04;

        // 1. Запекаем дальний уровень целиком
        loop {
            let jobs = cache.plan_bake_jobs(&items, vis_min, vis_max, zoom_far, false, 4);
            if jobs.is_empty() {
                break;
            }
            for job in jobs {
                cache.apply_baked_tile(bake_overview_tile_blocking(job));
            }
        }
        assert!(cache.cached_tile_count() >= 2);

        // 2. На более близком уровне (zoom_far * 2) запекаем 1 дочерний тайл и проверяем,
        //    что родительский mip_fallback НЕ подкладывается под этот готовый exact_tile!
        let near_jobs = cache.plan_bake_jobs(&items, vis_min, vis_max, zoom_far * 2.0, false, 1);
        assert_eq!(near_jobs.len(), 1);
        let baked_child_key = near_jobs[0].key;
        cache.apply_baked_tile(bake_overview_tile_blocking(near_jobs[0].clone()));

        let plan_near = cache.build_render_plan(vis_min, vis_max, zoom_far * 2.0);
        assert!(plan_near.exact_tiles.iter().any(|t| t.key == baked_child_key));
        let blocked_parent = baked_child_key.parent();
        assert!(
            plan_near.mip_fallbacks.iter().all(|m| m.key != blocked_parent),
            "Parent mip_fallback must never draw underneath a ready transparent exact_tile"
        );

        // 3. Точечная инвалидация тайла, который опустел: `has_pending_visible_tiles` обязан его заметить и удалить!
        let far_key = TileKey {
            level: zoom_level_for_camera(zoom_far),
            tx: 1,
            ty: 0,
        };
        let (kmin, kmax) = far_key.world_bounds();
        // Перемещаем все карточки из тайла (1, 0) в (0, 0) и имитируем грязный тайл
        for it in &mut items {
            if it.intersects_rect(kmin, kmax) {
                it.position.x = 0.0;
            }
        }
        cache.spatial_built_for_revision = u64::MAX;
        cache.invalidate_world_rect(kmin, kmax, false);
        assert!(cache.has_pending_visible_tiles(&items, vis_min, vis_max, zoom_far));
        let _ = cache.plan_bake_jobs(&items, vis_min, vis_max, zoom_far, false, 4);
        assert!(!cache.tiles.contains_key(&far_key));
    }
}
