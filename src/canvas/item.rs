use std::sync::Arc;

use glam::Vec2;
use iced::widget::image::Handle;
use iced::Color;

use crate::canvas::transform::{
    apply_nondestructive_transform, normalize_degrees, sanitize_crop_uv, snap_angle_degrees,
    transformed_bounding_size, DerivedTransformCache, TransformCacheKey,
};
use crate::io::dedup::DedupFingerprint;
use crate::io::formats::{LodPyramid, RgbaBitmap};
use crate::io::source::MediaSource;

pub type CanvasItemId = u64;
/// Идентификатор пользовательской группы карточек на холсте (логика Draw.io).
pub type CanvasGroupId = u64;

/// Уровень детализации текстуры, запрашиваемый асинхронно по бюджету VRAM для видимых карточек.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LodUpgradeTarget {
    /// Сверхбыстрая пачечная подгрузка микро-превью `<= 64 px` + `avg_rgb` для тысяч серых заглушек на обзоре.
    InitialMicro64,
    /// Первичная фоновая подгрузка базовой пирамиды (`64 px` + `avg_rgb` + `256 px`) для ленивой серой заглушки.
    InitialLod,
    /// Догрузка чёткого превью `<= 256 px` при приближении карточки, ранее загруженной быстрым `64 px`-проходом.
    Thumb256,
    /// Чёткое превью `<= 1024 px` для обычной карточки.
    Preview1024,
    /// Чёткое превью `<= 1024 px` с применённым `Crop / Rotate / Flip`.
    TransformedPreview1024,
    /// Полное разрешение оригинала `1:1` при сильном приближении.
    FullRes,
}

/// Элемент изображения на бесконечном холсте.
/// Хранит лёгкую пирамиду текстур (`256px` / `1024px`) постоянно, подгружает полный оригинал при сильном зуме
/// и поддерживает полностью неразрушающие трансформации (`Crop`, `Rotate`, `Flip X/Y`) с мгновенным сбросом.
#[derive(Debug, Clone)]
pub struct CanvasItem {
    pub id: CanvasItemId,
    pub source: MediaSource,
    /// Позиция левого верхнего угла текущего габаритного прямоугольника в мировых координатах.
    pub position: Vec2,
    /// Текущий габаритный размер объекта на холсте (с учётом `crop_uv` и `rotation_deg`).
    pub size: Vec2,
    /// Базовый (необрезанный и неповёрнутый) размер карточки на холсте — позволяет возвращать скрытые края обрезки.
    pub uncropped_size: Vec2,
    /// Исходное разрешение оригинала `(width, height)` в пикселях.
    pub original_dims: (u32, u32),
    pub file_size_bytes: u64,
    /// Порядок наложения слоёв (больше = выше остальных).
    pub z_index: i64,
    /// Необязательный идентификатор пользовательской группы (`Some(gid)` — карточка входит в группу и ведёт себя как 1 объект при клике).
    pub group_id: Option<CanvasGroupId>,
    /// Угол поворота по часовой стрелке в градусах `[0.0, 360.0)`.
    pub rotation_deg: f32,
    pub flip_x: bool,
    pub flip_y: bool,
    /// Нормализованное окно неразрушающей обрезки `[u_min, v_min, u_max, v_max]` в диапазоне `0..=1`.
    pub crop_uv: [f32; 4],
    /// `true`, если внешний файл проекта `.rfb` (`LinkExternal`) временно недоступен на диске:
    /// карточка отображает резервное превью и сохраняет ссылку при следующих сохранениях без потери данных.
    pub missing_source: bool,
    /// Кэшированный отпечаток (`BLAKE3` + `pHash`) для мгновенной работы анти-дублей без чтения диска.
    pub dedup_fp: DedupFingerprint,
    /// Постоянный сверхлёгкий базовый уровень (`avg_rgb` + `64 px` + `thumb_bmp`).
    pub lod: Arc<LodPyramid>,
    /// Динамическая текстура `<= 256 px` — заполняется фоновой подгрузкой для ленивых карточек (например, 9 ГБ `.pur`) и выгружается при отдалении.
    pub thumb_256: Option<Handle>,
    pub thumb_256_loading: bool,
    /// `true`, если базовая пирамида `lod` была быстро декодирована до `<= 64 px` (проход `InitialMicro64`),
    /// поэтому при приближении (`> 68 px`) нужно подгрузить чёткую текстуру `thumb_256`.
    pub micro_only_lod: bool,
    pub initial_lod_failed: bool,
    /// Кэш производных GPU-текстур для трансформированных карточек.
    pub derived_cache: DerivedTransformCache,
    /// Среднее превью `<= 1024 px` — подгружается по требованию только для видимых на экране карточек.
    pub preview_1024: Option<Handle>,
    pub preview_1024_loading: bool,
    /// Полное оригинальное разрешение — подгружается по требованию только при крупном приближении.
    pub full_res: Option<Handle>,
    pub full_res_loading: bool,
}

impl CanvasItem {
    pub fn new(
        id: CanvasItemId,
        source: MediaSource,
        position: Vec2,
        size: Vec2,
        original_dims: (u32, u32),
        file_size_bytes: u64,
        z_index: i64,
        lod: Arc<LodPyramid>,
    ) -> Self {
        let clamped_size = size.max(Vec2::splat(16.0));
        Self {
            id,
            source,
            position,
            size: clamped_size,
            uncropped_size: clamped_size,
            original_dims,
            file_size_bytes,
            z_index,
            group_id: None,
            rotation_deg: 0.0,
            flip_x: false,
            flip_y: false,
            crop_uv: [0.0, 0.0, 1.0, 1.0],
            missing_source: false,
            dedup_fp: DedupFingerprint::default(),
            lod,
            thumb_256: None,
            thumb_256_loading: false,
            micro_only_lod: false,
            initial_lod_failed: false,
            derived_cache: DerivedTransformCache::default(),
            preview_1024: None,
            preview_1024_loading: false,
            full_res: None,
            full_res_loading: false,
        }
    }

    /// Возвращает наиболее детальный растровый буфер, уже находящийся в оперативной памяти
    /// (используется как надёжный резерв, если внешний файл был перемещён во время сессии).
    pub fn best_in_memory_bitmap(&self) -> &RgbaBitmap {
        self.lod
            .in_memory_original
            .as_deref()
            .unwrap_or(&self.lod.thumb_bmp)
    }

    pub fn aabb(&self) -> (Vec2, Vec2) {
        (self.position, self.position + self.size)
    }

    pub fn center(&self) -> Vec2 {
        self.position + self.size * 0.5
    }

    pub fn aspect_ratio(&self) -> f32 {
        let w = self.size.x.max(1.0);
        let h = self.size.y.max(1.0);
        w / h
    }

    pub fn contains_point(&self, world_pt: Vec2) -> bool {
        let (min, max) = self.aabb();
        world_pt.x >= min.x && world_pt.x <= max.x && world_pt.y >= min.y && world_pt.y <= max.y
    }

    pub fn intersects_rect(&self, rect_min: Vec2, rect_max: Vec2) -> bool {
        let (min, max) = self.aabb();
        max.x >= rect_min.x && min.x <= rect_max.x && max.y >= rect_min.y && min.y <= rect_max.y
    }

    pub fn transform_key(&self) -> TransformCacheKey {
        TransformCacheKey::from_params(self.rotation_deg, self.flip_x, self.flip_y, self.crop_uv)
    }

    pub fn has_nondestructive_transform(&self) -> bool {
        !self.transform_key().is_identity()
    }

    /// Пропорционально масштабирует карточку к новому `new_size`, сохраняя `uncropped_size`, `crop_uv` и `rotation_deg`.
    pub fn set_size_proportional(&mut self, new_pos: Vec2, new_size: Vec2) {
        let safe_new = new_size.max(Vec2::splat(16.0));
        let ratio_x = safe_new.x / self.size.x.max(1.0);
        let ratio_y = safe_new.y / self.size.y.max(1.0);
        let uniform_scale = (ratio_x + ratio_y) * 0.5;
        self.uncropped_size = (self.uncropped_size * uniform_scale).max(Vec2::splat(16.0));
        self.size = safe_new;
        self.position = new_pos;
    }

    /// Пересчитывает производный GPU-кэш, если у карточки есть активный `Crop`, `Flip` или `Rotate`.
    /// При `fast_drag == true` (во время плавного вращения мышью) обновляет только лёгкий буфер `256px` (<0.3 мс).
    pub fn refresh_transform_cache(&mut self, fast_drag: bool) {
        let key = self.transform_key();
        if key.is_identity() {
            self.derived_cache.clear();
            return;
        }

        let need_thumb = self
            .derived_cache
            .thumb_entry
            .as_ref()
            .map_or(true, |(k, _)| *k != key);
        if need_thumb {
            let bmp = apply_nondestructive_transform(
                &self.lod.thumb_bmp,
                self.crop_uv,
                self.flip_x,
                self.flip_y,
                self.rotation_deg,
            );
            self.derived_cache.thumb_entry = Some((key, bmp.into_handle()));
        }

        if fast_drag {
            self.derived_cache.preview_entry = None;
            return;
        }

        if let Some(ref orig_arc) = self.lod.in_memory_original {
            let need_prev = self
                .derived_cache
                .preview_entry
                .as_ref()
                .map_or(true, |(k, _)| *k != key);
            if need_prev {
                let bmp = apply_nondestructive_transform(
                    orig_arc,
                    self.crop_uv,
                    self.flip_x,
                    self.flip_y,
                    self.rotation_deg,
                );
                self.derived_cache.preview_entry = Some((key, bmp.into_handle()));
            }
        } else if self
            .derived_cache
            .preview_entry
            .as_ref()
            .map_or(false, |(k, _)| *k != key)
        {
            // Устаревшее трансформированное превью сбрасывается — актуальное 1024px догрузится асинхронно по бюджету VRAM
            self.derived_cache.preview_entry = None;
            self.preview_1024_loading = false;
        }
    }

    /// Поворачивает карточку на `delta_deg` вокруг её текущего центра.
    pub fn rotate_by_deg(&mut self, delta_deg: f32) {
        let target = normalize_degrees(self.rotation_deg + delta_deg);
        self.set_rotation_deg(target, false);
    }

    /// Устанавливает точный угол поворота вокруг центра карточки (при `snap_45` примагничивает к шагу `45°`).
    pub fn set_rotation_deg(&mut self, raw_deg: f32, fast_drag: bool) {
        let center = self.center();
        self.rotation_deg = normalize_degrees(raw_deg);
        self.size =
            transformed_bounding_size(self.uncropped_size, self.crop_uv, self.rotation_deg);
        self.position = center - self.size * 0.5;
        self.refresh_transform_cache(fast_drag);
    }

    pub fn set_rotation_snapped(&mut self, raw_deg: f32, snap_45: bool, fast_drag: bool) {
        let deg = if snap_45 {
            snap_angle_degrees(raw_deg, 45.0)
        } else {
            normalize_degrees(raw_deg)
        };
        self.set_rotation_deg(deg, fast_drag);
    }

    pub fn toggle_flip_x(&mut self) {
        self.flip_x = !self.flip_x;
        self.refresh_transform_cache(false);
    }

    pub fn toggle_flip_y(&mut self) {
        self.flip_y = !self.flip_y;
        self.refresh_transform_cache(false);
    }

    /// Возвращает мировой `origin` полного необрезанного фото для интерактивной рамки `Crop`.
    pub fn uncropped_world_origin(&self) -> Vec2 {
        let c = sanitize_crop_uv(self.crop_uv);
        let cropped_unrotated = Vec2::new(
            self.uncropped_size.x * (c[2] - c[0]),
            self.uncropped_size.y * (c[3] - c[1]),
        );
        let crop_center_offset = Vec2::new(
            self.uncropped_size.x * c[0] + cropped_unrotated.x * 0.5,
            self.uncropped_size.y * c[1] + cropped_unrotated.y * 0.5,
        );
        self.center() - crop_center_offset
    }

    /// Обновляет неразрушающую рамку обрезки `new_crop_uv` при фиксированном `uncropped_origin` на холсте.
    pub fn apply_interactive_crop(
        &mut self,
        new_crop_uv: [f32; 4],
        uncropped_origin: Vec2,
        fast_drag: bool,
    ) {
        let c = sanitize_crop_uv(new_crop_uv);
        self.crop_uv = c;

        let crop_min_unrotated = uncropped_origin
            + Vec2::new(self.uncropped_size.x * c[0], self.uncropped_size.y * c[1]);
        let crop_size_unrotated = Vec2::new(
            (self.uncropped_size.x * (c[2] - c[0])).max(8.0),
            (self.uncropped_size.y * (c[3] - c[1])).max(8.0),
        );
        let new_center = crop_min_unrotated + crop_size_unrotated * 0.5;

        self.size =
            transformed_bounding_size(self.uncropped_size, self.crop_uv, self.rotation_deg);
        self.position = new_center - self.size * 0.5;
        self.refresh_transform_cache(fast_drag);
    }

    /// Полный сброс всех трансформаций (возвращает исходный угол `0°`, убирает отражения и раскрывает скрытые края обрезки).
    pub fn reset_transforms(&mut self) {
        let center = self.center();
        self.rotation_deg = 0.0;
        self.flip_x = false;
        self.flip_y = false;
        self.crop_uv = [0.0, 0.0, 1.0, 1.0];
        self.size = self.uncropped_size;
        self.position = center - self.size * 0.5;
        self.derived_cache.clear();
    }

    /// Возвращает спокойный серый цвет заглушки (пока карточка ещё не декодирована)
    /// либо средний цветовой тон фото для мгновенной заливки на дальнем обзоре без расхода VRAM.
    pub fn placeholder_color(&self, is_light: bool) -> Color {
        if self.lod.is_placeholder {
            if is_light {
                Color::from_rgb8(0xD2, 0xD6, 0xDF)
            } else {
                Color::from_rgb8(0x28, 0x2A, 0x32)
            }
        } else {
            let [r, g, b] = self.lod.avg_rgb;
            Color::from_rgb8(r, g, b)
        }
    }

    /// Возвращает лучшую доступную текстуру уровня `256 px` (динамическую или базовую из `LodPyramid`).
    pub fn active_thumb_256_handle(&self) -> &Handle {
        self.thumb_256.as_ref().unwrap_or(&self.lod.thumb_256)
    }

    /// Выбирает оптимальный уровень текстуры по 5-ступенчатой лестнице PureRef
    /// (`64 px` / `256 px` / `1024 px` / `Оригинал 1:1`, либо производный трансформированный буфер)
    /// и подсказывает, нужно ли догрузить более чёткий уровень для этой видимой карточки.
    pub fn needs_initial_lod(&self) -> bool {
        self.lod.is_placeholder
            && !self.thumb_256_loading
            && !self.initial_lod_failed
            && !self.missing_source
            && !matches!(self.source, MediaSource::Clipboard { .. })
    }

    pub fn select_best_handle(&self, camera_zoom: f32) -> (&Handle, Option<LodUpgradeTarget>) {
        if self.lod.is_placeholder {
            let upgrade = self.needs_initial_lod().then_some(LodUpgradeTarget::InitialLod);
            return (&self.lod.micro_64, upgrade);
        }

        let screen_max_side = self.size.x.max(self.size.y) * camera_zoom;
        let orig_max = self.original_dims.0.max(self.original_dims.1);
        let is_clipboard = matches!(self.source, MediaSource::Clipboard { .. });
        let thumb256 = self.active_thumb_256_handle();

        if self.has_nondestructive_transform() {
            let key = self.transform_key();
            if screen_max_side <= 280.0 {
                if let Some((_, ref h)) = self.derived_cache.thumb_entry {
                    return (h, None);
                }
            }
            if let Some((k, ref h)) = self.derived_cache.preview_entry {
                if k == key {
                    return (h, None);
                }
            }
            let can_upgrade_tr = screen_max_side > 280.0
                && orig_max > 256
                && !self.missing_source
                && !self.preview_1024_loading
                && !is_clipboard;
            let upgrade = can_upgrade_tr.then_some(LodUpgradeTarget::TransformedPreview1024);
            if let Some((_, ref h)) = self.derived_cache.thumb_entry {
                return (h, upgrade);
            }
            if screen_max_side <= 68.0 {
                return (&self.lod.micro_64, upgrade);
            }
            return (thumb256, upgrade);
        }

        // Ступень 2 (12..=68 px на экране): микро-превью 64 px (~16 КБ VRAM — в 16× легче 256 px!)
        if screen_max_side <= 68.0 {
            return (&self.lod.micro_64, None);
        }

        // Ступень 3 (68..=270 px на экране): базовое превью 256 px (или апгрейд с быстрого 64px-прохода)
        if screen_max_side <= 270.0 {
            if self.micro_only_lod && self.thumb_256.is_none() {
                let can_upgrade_256 = orig_max > 64
                    && !self.missing_source
                    && !self.thumb_256_loading
                    && !is_clipboard;
                return (
                    &self.lod.micro_64,
                    can_upgrade_256.then_some(LodUpgradeTarget::Thumb256),
                );
            }
            return (thumb256, None);
        }

        // Ступень 4 (270..=1150 px на экране): чёткое превью 1024 px по бюджету VRAM
        if screen_max_side <= 1150.0 {
            if let Some(ref prev) = self.preview_1024 {
                return (prev, None);
            }
            let can_upgrade_prev = orig_max > 256
                && !self.missing_source
                && !self.preview_1024_loading
                && !is_clipboard;
            return (
                thumb256,
                can_upgrade_prev.then_some(LodUpgradeTarget::Preview1024),
            );
        }

        // Ступень 5 (> 1150 px на экране): оригинал 1:1
        if let Some(ref full) = self.full_res {
            return (full, None);
        }

        let fallback = self.preview_1024.as_ref().unwrap_or(thumb256);
        if orig_max > 1024 && !self.missing_source && !self.full_res_loading && !is_clipboard {
            return (fallback, Some(LodUpgradeTarget::FullRes));
        }
        if self.preview_1024.is_none()
            && orig_max > 256
            && !self.missing_source
            && !self.preview_1024_loading
            && !is_clipboard
        {
            return (fallback, Some(LodUpgradeTarget::Preview1024));
        }

        (fallback, None)
    }

    /// Полная необрезанная текстура (используется для полупрозрачной подложки в интерактивном режиме `Crop`).
    pub fn uncropped_reference_handle(&self) -> &Handle {
        self.full_res
            .as_ref()
            .or(self.preview_1024.as_ref())
            .unwrap_or_else(|| self.active_thumb_256_handle())
    }

    pub fn prefers_nearest_filter(&self, camera_zoom: f32) -> bool {
        let c = sanitize_crop_uv(self.crop_uv);
        let eff_orig_w = (self.original_dims.0.max(1) as f32 * (c[2] - c[0])).max(1.0);
        let screen_w = self.size.x * camera_zoom;
        (screen_w / eff_orig_w) >= 1.75
    }
}
