use glam::Vec2;
use iced::Rectangle;

pub const MIN_CANVAS_ZOOM: f32 = 0.001;
pub const MAX_CANVAS_ZOOM: f32 = 32.0;
const CANVAS_ZOOM_STEP: f32 = 1.15;

/// Камера бесконечного 2D-холста (PureRef-навигация: зум в курсор, панорамирование, фокус на объекте).
#[derive(Debug, Clone)]
pub struct CanvasCamera {
    /// Экранное смещение начала мировых координат `(0, 0)`.
    pub offset: Vec2,
    /// Коэффициент масштабирования (`1.0` = 1 единица холста на 1 экранный пиксель).
    pub zoom: f32,
    /// Последний известный размер области холста в пикселях окна.
    pub viewport_size: Vec2,
    /// Сохранённая позиция `(offset, zoom)` до быстрого фокуса по `Space` / двойному клику.
    saved_overview: Option<(Vec2, f32)>,
    focused_target_id: Option<u64>,
}

impl Default for CanvasCamera {
    fn default() -> Self {
        Self {
            offset: Vec2::new(64.0, 64.0),
            zoom: 1.0,
            viewport_size: Vec2::new(1280.0, 760.0),
            saved_overview: None,
            focused_target_id: None,
        }
    }
}

impl CanvasCamera {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sync_viewport_size(&mut self, size: Vec2) {
        if size.x > 1.0 && size.y > 1.0 {
            self.viewport_size = size;
        }
    }

    /// Перевод точки из мировых координат холста в локальные экранные координаты виджета.
    pub fn world_to_screen(&self, world: Vec2) -> Vec2 {
        world * self.zoom + self.offset
    }

    /// Перевод локальной экранной точки курсора в мировые координаты холста.
    pub fn screen_to_world(&self, screen: Vec2) -> Vec2 {
        (screen - self.offset) / self.zoom
    }

    /// Мировые координаты центра текущего экрана (используются как точка сброса новых файлов).
    pub fn viewport_center_world(&self) -> Vec2 {
        self.screen_to_world(self.viewport_size * 0.5)
    }

    /// Прямоугольник объекта в экранных координатах для отрисовки.
    pub fn world_rect_to_screen(&self, world_pos: Vec2, world_size: Vec2) -> Rectangle {
        let top_left = self.world_to_screen(world_pos);
        let size = world_size * self.zoom;
        Rectangle {
            x: top_left.x,
            y: top_left.y,
            width: size.x,
            height: size.y,
        }
    }

    /// Видимая область мира `(min, max)` для отсечения невидимых фото (`Frustum Culling`).
    pub fn visible_world_bounds(&self) -> (Vec2, Vec2) {
        let min = self.screen_to_world(Vec2::ZERO);
        let max = self.screen_to_world(self.viewport_size);
        (min.min(max), min.max(max))
    }

    /// Плавный зум колесом мыши строго в точку под курсором `cursor_screen`.
    pub fn zoom_at_cursor(&mut self, cursor_screen: Vec2, wheel_steps: f32) {
        if wheel_steps.abs() < 1e-4 {
            return;
        }
        self.saved_overview = None;
        self.focused_target_id = None;

        let factor = CANVAS_ZOOM_STEP.powf(wheel_steps);
        let new_zoom = (self.zoom * factor).clamp(MIN_CANVAS_ZOOM, MAX_CANVAS_ZOOM);
        let world_anchor = self.screen_to_world(cursor_screen);
        self.zoom = new_zoom;
        self.offset = cursor_screen - world_anchor * self.zoom;
    }

    /// Сдвиг холста на экранную дельту пикселей.
    pub fn pan(&mut self, screen_delta: Vec2) {
        self.saved_overview = None;
        self.focused_target_id = None;
        self.offset += screen_delta;
    }

    /// Вписывает мировой прямоугольник `(world_min, world_max)` в экран с отступом `padding_px`
    /// (поддерживает гигантские доски 9 ГБ+ на масштабе вплоть до `0.1%` с защитой от вырожденных координат).
    pub fn fit_world_bounds(&mut self, world_min: Vec2, world_max: Vec2, padding_px: f32) {
        if !world_min.is_finite() || !world_max.is_finite() {
            return;
        }
        let vp = self.viewport_size.max(Vec2::new(64.0, 64.0));
        let avail = (vp - Vec2::splat(padding_px * 2.0)).max(Vec2::new(32.0, 32.0));
        let extent = (world_max - world_min).max(Vec2::ONE);

        let scale_x = avail.x / extent.x;
        let scale_y = avail.y / extent.y;
        let raw_zoom = scale_x.min(scale_y);
        if !raw_zoom.is_finite() || raw_zoom <= 0.0 {
            return;
        }
        self.zoom = raw_zoom.clamp(MIN_CANVAS_ZOOM, MAX_CANVAS_ZOOM);

        let world_center = (world_min + world_max) * 0.5;
        let new_offset = vp * 0.5 - world_center * self.zoom;
        if new_offset.is_finite() {
            self.offset = new_offset;
        }
    }

    /// Быстрый фокус на конкретной картинке (как `Space` / двойной клик в PureRef) и возврат назад.
    pub fn toggle_focus_item(&mut self, item_id: u64, item_min: Vec2, item_max: Vec2) {
        if self.focused_target_id == Some(item_id) {
            if let Some((prev_offset, prev_zoom)) = self.saved_overview.take() {
                self.offset = prev_offset;
                self.zoom = prev_zoom;
            }
            self.focused_target_id = None;
            return;
        }

        if self.saved_overview.is_none() {
            self.saved_overview = Some((self.offset, self.zoom));
        }
        self.fit_world_bounds(item_min, item_max, 36.0);
        self.focused_target_id = Some(item_id);
    }

    pub fn clear_focus_memory(&mut self) {
        self.saved_overview = None;
        self.focused_target_id = None;
    }

    pub fn zoom_percent(&self) -> u32 {
        (self.zoom * 100.0).round().max(1.0) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_world_screen_roundtrip_and_cursor_zoom() {
        let mut cam = CanvasCamera::new();
        cam.sync_viewport_size(Vec2::new(1200.0, 800.0));

        let cursor = Vec2::new(420.0, 310.0);
        let world_before = cam.screen_to_world(cursor);

        cam.zoom_at_cursor(cursor, 4.0);
        let world_after = cam.screen_to_world(cursor);
        assert!((world_before - world_after).length() < 1e-3);

        let screen_back = cam.world_to_screen(world_after);
        assert!((screen_back - cursor).length() < 1e-2);
    }

    #[test]
    fn test_fit_world_bounds_handles_giant_board_at_sub_percent_zoom() {
        let mut cam = CanvasCamera::new();
        cam.sync_viewport_size(Vec2::new(1280.0, 760.0));
        cam.fit_world_bounds(Vec2::new(-120_000.0, -90_000.0), Vec2::new(120_000.0, 90_000.0), 48.0);
        assert!(cam.zoom >= MIN_CANVAS_ZOOM && cam.zoom < 0.01);
        assert!(cam.offset.is_finite());
    }
}
