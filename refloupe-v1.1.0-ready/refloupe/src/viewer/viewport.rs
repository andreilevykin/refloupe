use glam::Vec2;

pub const MIN_ZOOM: f32 = 0.02;
pub const MAX_ZOOM: f32 = 64.0;
const ZOOM_STEP_FACTOR: f32 = 1.15;

/// Режим удержания масштаба при изменении размеров окна.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoomMode {
    /// Автоматически вписывать фото в границы области просмотра.
    FitToWindow,
    /// Пользовательский зум/панорамирование или режим 1:1.
    Manual,
}

/// Камера области просмотра одиночного изображения.
#[derive(Debug, Clone)]
pub struct Viewport {
    /// Коэффициент масштабирования (1.0 = 1 пиксель фото на 1 экранный пиксель).
    pub scale: f32,
    /// Смещение левого верхнего угла изображения относительно левого верхнего угла вьюпорта.
    pub offset: Vec2,
    pub mode: ZoomMode,
    pub last_viewport_size: Vec2,
    pub last_image_size: Vec2,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            scale: 1.0,
            offset: Vec2::ZERO,
            mode: ZoomMode::FitToWindow,
            last_viewport_size: Vec2::new(1280.0, 720.0),
            last_image_size: Vec2::ONE,
        }
    }
}

impl Viewport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Обновляет размеры контейнера окна; если активен `FitToWindow`, пересчитывает вписывание.
    pub fn sync_bounds(&mut self, viewport_size: Vec2, image_size: Vec2) {
        if viewport_size.x <= 1.0 || viewport_size.y <= 1.0 {
            return;
        }
        let size_changed = (self.last_viewport_size - viewport_size).length_squared() > 0.25
            || (self.last_image_size - image_size).length_squared() > 0.25;

        self.last_viewport_size = viewport_size;
        self.last_image_size = image_size.max(Vec2::ONE);

        if size_changed && self.mode == ZoomMode::FitToWindow {
            self.fit_to_window();
        }
    }

    /// Вписывает текущее изображение целиком в окно и центрирует его (клавиша `F`).
    pub fn fit_to_window(&mut self) {
        let vp = self.last_viewport_size;
        let img = self.last_image_size.max(Vec2::ONE);

        if vp.x <= 1.0 || vp.y <= 1.0 {
            return;
        }

        let scale_x = vp.x / img.x;
        let scale_y = vp.y / img.y;
        self.scale = scale_x.min(scale_y).clamp(MIN_ZOOM, MAX_ZOOM);
        self.offset = (vp - img * self.scale) * 0.5;
        self.mode = ZoomMode::FitToWindow;
    }

    /// Устанавливает масштаб `1:1` (100% — реальные пиксели) с сохранением точки фокуса (клавиша `Z`).
    pub fn set_actual_pixels(&mut self) {
        let center = self.last_viewport_size * 0.5;
        self.zoom_to_scale_at(1.0, center);
        self.mode = ZoomMode::Manual;
    }

    /// Переключает между `FitToWindow` и `1:1` (удобно по двойному клику).
    pub fn toggle_fit_or_actual(&mut self) {
        if self.mode == ZoomMode::FitToWindow && (self.scale - 1.0).abs() > 0.01 {
            self.set_actual_pixels();
        } else {
            self.fit_to_window();
        }
    }

    /// Зум колесом мыши строго в точку под курсором `cursor_local` (в локальных координатах вьюпорта).
    /// `wheel_steps` > 0 — приближение, < 0 — отдаление.
    pub fn zoom_at_cursor(&mut self, cursor_local: Vec2, wheel_steps: f32) {
        if wheel_steps.abs() < f32::EPSILON {
            return;
        }
        let factor = ZOOM_STEP_FACTOR.powf(wheel_steps);
        let target_scale = (self.scale * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        self.zoom_to_scale_at(target_scale, cursor_local);
        self.mode = ZoomMode::Manual;
    }

    /// Устанавливает точный масштаб `new_scale`, оставляя неподвижным пиксель изображения под точкой `anchor`.
    pub fn zoom_to_scale_at(&mut self, new_scale: f32, anchor: Vec2) {
        let clamped = new_scale.clamp(MIN_ZOOM, MAX_ZOOM);
        let image_point = (anchor - self.offset) / self.scale;
        self.scale = clamped;
        self.offset = anchor - image_point * self.scale;
    }

    /// Сдвиг камеры при перетаскивании мышью.
    pub fn pan(&mut self, delta: Vec2) {
        self.offset += delta;
        self.mode = ZoomMode::Manual;
    }

    /// Возвращает целевой прямоугольник `(x, y, width, height)` изображения внутри вьюпорта.
    pub fn destination_rect(&self, viewport_origin: Vec2) -> (f32, f32, f32, f32) {
        let pos = viewport_origin + self.offset;
        let size = self.last_image_size * self.scale;
        (pos.x, pos.y, size.x, size.y)
    }

    /// При увеличении крупнее 150% включает чёткую пиксельную фильтрацию `Nearest` (без размытия).
    pub fn prefers_nearest_sampling(&self) -> bool {
        self.scale >= 1.5
    }

    /// Текущий масштаб в процентах для статусной строки.
    pub fn zoom_percent(&self) -> u32 {
        (self.scale * 100.0).round().max(1.0) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cursor_anchored_zoom_preserves_pixel_under_cursor() {
        let mut vp = Viewport::new();
        vp.sync_bounds(Vec2::new(1000.0, 800.0), Vec2::new(2000.0, 1000.0));
        assert_eq!(vp.scale, 0.5);

        let cursor = Vec2::new(250.0, 300.0);
        let img_point_before = (cursor - vp.offset) / vp.scale;

        vp.zoom_at_cursor(cursor, 3.0);
        let img_point_after = (cursor - vp.offset) / vp.scale;

        assert!((img_point_before - img_point_after).length() < 1e-3);
        assert_eq!(vp.mode, ZoomMode::Manual);
    }

    #[test]
    fn test_fit_to_window_centers_image() {
        let mut vp = Viewport::new();
        vp.sync_bounds(Vec2::new(1000.0, 1000.0), Vec2::new(1000.0, 500.0));
        assert!((vp.scale - 1.0).abs() < 1e-5);
        assert!((vp.offset.x - 0.0).abs() < 1e-5);
        assert!((vp.offset.y - 250.0).abs() < 1e-5);
    }
}
