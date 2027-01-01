#![allow(dead_code)]

use glam::Vec2;
use iced::{Color, Rectangle};

use crate::canvas::item::{CanvasItem, CanvasItemId};

pub type AnnotationId = u64;

/// Стандартный размер нового стикера в мировых единицах холста.
pub const DEFAULT_STICKY_SIZE: Vec2 = Vec2::new(220.0, 148.0);
pub const DEFAULT_STICKY_FONT_SIZE: f32 = 16.0;
/// Стандартный базовый размер текстовой подписи.
pub const DEFAULT_TEXT_BOX_SIZE: Vec2 = Vec2::new(220.0, 44.0);
pub const DEFAULT_TEXT_FONT_SIZE: f32 = 20.0;
pub const MIN_ANNOTATION_FONT_SIZE: f32 = 10.0;
pub const MAX_ANNOTATION_FONT_SIZE: f32 = 480.0;

/// Тип текстового объекта, вытаскиваемого зажатием ЛКМ прямо с панели инструментов на холст (как в Miro).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolbarSpawnKind {
    StickyNote,
    PlainText,
}

/// Цель привязки «умной» стрелки (фотография на холсте или другая карточка-пометка).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachTarget {
    Image(CanvasItemId),
    Annotation(AnnotationId),
}

/// Конец стрелки: свободная точка на холсте или магнитная привязка к объекту.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ArrowEndpoint {
    Free(Vec2),
    Attached {
        target: AttachTarget,
        /// Последняя известная мировая координата на случай удаления целевого объекта.
        fallback: Vec2,
    },
}

/// Палитра спокойных контрастных цветов слоя пометок (одинаково читается на тёмном фоне и при экспорте).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AnnotationColor {
    #[default]
    Amber,
    Emerald,
    Sky,
    Coral,
    Lavender,
    Slate,
}

impl AnnotationColor {
    pub const ALL: [AnnotationColor; 6] = [
        AnnotationColor::Amber,
        AnnotationColor::Emerald,
        AnnotationColor::Sky,
        AnnotationColor::Coral,
        AnnotationColor::Lavender,
        AnnotationColor::Slate,
    ];

    /// Яркий цвет линии/стрелки/маркера/текста `[R, G, B]`.
    pub fn stroke_rgb(self) -> [u8; 3] {
        match self {
            AnnotationColor::Amber => [0xFB, 0xBF, 0x24],
            AnnotationColor::Emerald => [0x34, 0xD3, 0x99],
            AnnotationColor::Sky => [0x60, 0xA5, 0xFA],
            AnnotationColor::Coral => [0xFB, 0x71, 0x85],
            AnnotationColor::Lavender => [0xC0, 0x84, 0xFC],
            AnnotationColor::Slate => [0xE2, 0xE8, 0xF0],
        }
    }

    /// Мягкий цвет фона карточки-стикера `[R, G, B]`.
    pub fn sticky_fill_rgb(self) -> [u8; 3] {
        match self {
            AnnotationColor::Amber => [0xFE, 0xF0, 0x8A],
            AnnotationColor::Emerald => [0xA7, 0xF3, 0xD0],
            AnnotationColor::Sky => [0xBF, 0xDB, 0xFE],
            AnnotationColor::Coral => [0xFE, 0xCD, 0xD3],
            AnnotationColor::Lavender => [0xE9, 0xD5, 0xFF],
            AnnotationColor::Slate => [0x2A, 0x2D, 0x37],
        }
    }

    /// Контрастный цвет текста внутри стикера `[R, G, B]`.
    pub fn sticky_text_rgb(self) -> [u8; 3] {
        match self {
            AnnotationColor::Slate => [0xF1, 0xF5, 0xF9],
            _ => [0x18, 0x18, 0x1B],
        }
    }

    pub fn stroke_color(self, alpha: f32) -> Color {
        let [r, g, b] = self.stroke_rgb();
        Color::from_rgba8(r, g, b, alpha)
    }

    pub fn sticky_fill_color(self, alpha: f32) -> Color {
        let [r, g, b] = self.sticky_fill_rgb();
        Color::from_rgba8(r, g, b, alpha)
    }

    pub fn sticky_text_color(self) -> Color {
        let [r, g, b] = self.sticky_text_rgb();
        Color::from_rgb8(r, g, b)
    }
}

/// Тип геометрической фигуры.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ShapeKind {
    #[default]
    Rectangle,
    Ellipse,
    HighlightFrame,
}

/// Толщина линий стрелок, фигур и маркера.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StrokeThickness {
    Thin,
    #[default]
    Medium,
    Bold,
}

impl StrokeThickness {
    pub fn world_px(self) -> f32 {
        match self {
            StrokeThickness::Thin => 2.2,
            StrokeThickness::Medium => 4.0,
            StrokeThickness::Bold => 7.5,
        }
    }

    pub fn next_cycle(self) -> Self {
        match self {
            StrokeThickness::Thin => StrokeThickness::Medium,
            StrokeThickness::Medium => StrokeThickness::Bold,
            StrokeThickness::Bold => StrokeThickness::Thin,
        }
    }

    pub fn label_ru(self) -> &'static str {
        match self {
            StrokeThickness::Thin => "2 px",
            StrokeThickness::Medium => "4 px",
            StrokeThickness::Bold => "8 px",
        }
    }
}

/// Активный инструмент на холсте и в режиме `Пометки`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AnnotationTool {
    #[default]
    Select,
    /// Режим безопасного перемещения по холсту левой кнопкой мыши или тачпадом, как в FigJam (клавиша `H`).
    Hand,
    StickyNote,
    PlainText,
    SmartArrow,
    Shape(ShapeKind),
    FreehandPen,
    Eraser,
}

/// Геометрия и данные конкретного элемента пометки.
#[derive(Debug, Clone)]
pub enum AnnotationKind {
    StickyNote {
        position: Vec2,
        size: Vec2,
        text: String,
        font_size: f32,
        min_height: f32,
    },
    PlainText {
        position: Vec2,
        size: Vec2,
        text: String,
        font_size: f32,
    },
    SmartArrow {
        start: ArrowEndpoint,
        end: ArrowEndpoint,
    },
    Shape {
        kind: ShapeKind,
        position: Vec2,
        size: Vec2,
    },
    Freehand {
        points: Vec<Vec2>,
        cached_min: Vec2,
        cached_max: Vec2,
    },
}

/// Одна визуальная строка после переноса слов с диапазоном символьных индексов `[start_char, end_char]` в исходной строке.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedTextLine {
    pub text: String,
    pub start_char: usize,
    pub end_char: usize,
}

/// Объект слоя пометок (Miro-слой), живущий в тех же мировых координатах, что и фотографии холста.
#[derive(Debug, Clone)]
pub struct AnnotationItem {
    pub id: AnnotationId,
    pub z_index: i64,
    pub color: AnnotationColor,
    pub thickness: StrokeThickness,
    pub kind: AnnotationKind,
}

impl AnnotationItem {
    pub fn new_sticky(
        id: AnnotationId,
        z_index: i64,
        center: Vec2,
        color: AnnotationColor,
        text: String,
    ) -> Self {
        Self::new_sticky_with_font(id, z_index, center, color, text, DEFAULT_STICKY_FONT_SIZE)
    }

    /// Создаёт стикер читаемого экранного размера с учётом текущего зума камеры
    /// (на отдалённом холсте `6–25%` карточка и шрифт сразу создаются достаточно крупными).
    pub fn new_sticky_for_zoom(
        id: AnnotationId,
        z_index: i64,
        center: Vec2,
        color: AnnotationColor,
        text: String,
        camera_zoom: f32,
    ) -> Self {
        let scale = (1.0 / camera_zoom.max(0.05)).clamp(1.0, 10.0);
        let font_size = (DEFAULT_STICKY_FONT_SIZE * scale)
            .round()
            .clamp(MIN_ANNOTATION_FONT_SIZE, MAX_ANNOTATION_FONT_SIZE);
        let width = (DEFAULT_STICKY_SIZE.x * scale).round();
        let min_height = (DEFAULT_STICKY_SIZE.y * scale).round();
        let auto_h = compute_sticky_auto_height(&text, width, font_size, min_height);
        let size = Vec2::new(width, auto_h);
        Self {
            id,
            z_index,
            color,
            thickness: StrokeThickness::Medium,
            kind: AnnotationKind::StickyNote {
                position: center - size * 0.5,
                size,
                text,
                font_size,
                min_height,
            },
        }
    }

    pub fn new_sticky_with_font(
        id: AnnotationId,
        z_index: i64,
        center: Vec2,
        color: AnnotationColor,
        text: String,
        font_size: f32,
    ) -> Self {
        let clamped_font = font_size.clamp(MIN_ANNOTATION_FONT_SIZE, MAX_ANNOTATION_FONT_SIZE);
        let width = DEFAULT_STICKY_SIZE.x;
        let min_height = DEFAULT_STICKY_SIZE.y;
        let auto_h = compute_sticky_auto_height(&text, width, clamped_font, min_height);
        let size = Vec2::new(width, auto_h);
        Self {
            id,
            z_index,
            color,
            thickness: StrokeThickness::Medium,
            kind: AnnotationKind::StickyNote {
                position: center - size * 0.5,
                size,
                text,
                font_size: clamped_font,
                min_height,
            },
        }
    }

    /// Создаёт текстовую подпись читаемого кегля с учётом текущего зума камеры.
    pub fn new_plain_text_for_zoom(
        id: AnnotationId,
        z_index: i64,
        origin: Vec2,
        color: AnnotationColor,
        text: String,
        camera_zoom: f32,
    ) -> Self {
        let scale = (1.0 / camera_zoom.max(0.05)).clamp(1.0, 10.0);
        let font_size = (DEFAULT_TEXT_FONT_SIZE * scale)
            .round()
            .clamp(MIN_ANNOTATION_FONT_SIZE, MAX_ANNOTATION_FONT_SIZE);
        Self::new_plain_text_with_font(id, z_index, origin, color, text, font_size)
    }

    pub fn new_plain_text_with_font(
        id: AnnotationId,
        z_index: i64,
        origin: Vec2,
        color: AnnotationColor,
        text: String,
        font_size: f32,
    ) -> Self {
        let clamped_font = font_size.clamp(MIN_ANNOTATION_FONT_SIZE, MAX_ANNOTATION_FONT_SIZE);
        let size = estimate_text_box_size(&text, clamped_font);
        Self {
            id,
            z_index,
            color,
            thickness: StrokeThickness::Medium,
            kind: AnnotationKind::PlainText {
                position: origin,
                size,
                text,
                font_size: clamped_font,
            },
        }
    }

    pub fn new_arrow(
        id: AnnotationId,
        z_index: i64,
        start: ArrowEndpoint,
        end: ArrowEndpoint,
        color: AnnotationColor,
        thickness: StrokeThickness,
    ) -> Self {
        Self {
            id,
            z_index,
            color,
            thickness,
            kind: AnnotationKind::SmartArrow { start, end },
        }
    }

    pub fn new_shape(
        id: AnnotationId,
        z_index: i64,
        kind: ShapeKind,
        position: Vec2,
        size: Vec2,
        color: AnnotationColor,
        thickness: StrokeThickness,
    ) -> Self {
        Self {
            id,
            z_index,
            color,
            thickness,
            kind: AnnotationKind::Shape {
                kind,
                position,
                size: size.max(Vec2::splat(12.0)),
            },
        }
    }

    pub fn new_freehand(
        id: AnnotationId,
        z_index: i64,
        raw_points: &[Vec2],
        color: AnnotationColor,
        thickness: StrokeThickness,
    ) -> Option<Self> {
        let (points, cached_min, cached_max) = simplify_freehand_points(raw_points, 1.5)?;
        Some(Self {
            id,
            z_index,
            color,
            thickness,
            kind: AnnotationKind::Freehand {
                points,
                cached_min,
                cached_max,
            },
        })
    }

    /// Возвращает собственные прямоугольные границы для объектов-блоков (стикер, текст, фигура, штрих).
    pub fn intrinsic_box_aabb(&self) -> Option<(Vec2, Vec2)> {
        match &self.kind {
            AnnotationKind::StickyNote { position, size, .. }
            | AnnotationKind::Shape { position, size, .. } => Some((*position, *position + *size)),
            AnnotationKind::PlainText {
                position,
                text,
                font_size,
                ..
            } => {
                let est = estimate_text_box_size(text, *font_size);
                Some((*position, *position + est))
            }
            AnnotationKind::Freehand {
                cached_min,
                cached_max,
                ..
            } => {
                let pad = self.thickness.world_px();
                Some((*cached_min - Vec2::splat(pad), *cached_max + Vec2::splat(pad)))
            }
            AnnotationKind::SmartArrow { .. } => None,
        }
    }

    /// Полный ограничивающий прямоугольник `(min, max)` в мировых координатах (включая привязанные стрелки).
    pub fn resolved_aabb(
        &self,
        images: &[CanvasItem],
        annotations: &[AnnotationItem],
    ) -> (Vec2, Vec2) {
        if let Some(b) = self.intrinsic_box_aabb() {
            return b;
        }
        match &self.kind {
            AnnotationKind::SmartArrow { start, end } => {
                let (p0, p1) = resolve_arrow_segment(start, end, images, annotations);
                let pad = self.thickness.world_px() * 3.0 + 8.0;
                (p0.min(p1) - Vec2::splat(pad), p0.max(p1) + Vec2::splat(pad))
            }
            _ => (Vec2::ZERO, Vec2::ONE),
        }
    }

    pub fn can_accept_arrow_attachment(&self) -> bool {
        matches!(
            self.kind,
            AnnotationKind::StickyNote { .. }
                | AnnotationKind::Shape { .. }
                | AnnotationKind::PlainText { .. }
        )
    }

    pub fn resizable_rect(&self) -> Option<(Vec2, Vec2)> {
        match &self.kind {
            AnnotationKind::StickyNote { position, size, .. }
            | AnnotationKind::Shape { position, size, .. } => Some((*position, *size)),
            AnnotationKind::PlainText {
                position,
                text,
                font_size,
                ..
            } => Some((*position, estimate_text_box_size(text, *font_size))),
            _ => None,
        }
    }

    pub fn editable_text(&self) -> Option<&str> {
        match &self.kind {
            AnnotationKind::StickyNote { text, .. } | AnnotationKind::PlainText { text, .. } => {
                Some(text.as_str())
            }
            _ => None,
        }
    }

    pub fn font_size(&self) -> Option<f32> {
        match &self.kind {
            AnnotationKind::StickyNote { font_size, .. }
            | AnnotationKind::PlainText { font_size, .. } => Some(*font_size),
            _ => None,
        }
    }

    pub fn set_font_size(&mut self, target_px: f32) {
        let clamped = target_px.clamp(MIN_ANNOTATION_FONT_SIZE, MAX_ANNOTATION_FONT_SIZE);
        match &mut self.kind {
            AnnotationKind::StickyNote {
                size,
                text,
                font_size,
                min_height,
                ..
            } => {
                *font_size = clamped;
                size.y = compute_sticky_auto_height(text, size.x, *font_size, *min_height);
            }
            AnnotationKind::PlainText {
                size,
                text,
                font_size,
                ..
            } => {
                *font_size = clamped;
                *size = estimate_text_box_size(text, *font_size);
            }
            _ => {}
        }
    }

    pub fn adjust_font_size(&mut self, delta_px: f32) {
        if let Some(curr) = self.font_size() {
            self.set_font_size(curr + delta_px);
        }
    }

    /// Обновляет текст стикера или подписи и автоматически пересчитывает высоту карточки под весь текст.
    pub fn set_text(&mut self, new_text: String) {
        match &mut self.kind {
            AnnotationKind::StickyNote {
                size,
                text,
                font_size,
                min_height,
                ..
            } => {
                *text = new_text;
                size.y = compute_sticky_auto_height(text, size.x, *font_size, *min_height);
            }
            AnnotationKind::PlainText {
                text,
                size,
                font_size,
                ..
            } => {
                *size = estimate_text_box_size(&new_text, *font_size);
                *text = new_text;
            }
            _ => {}
        }
    }

    pub fn translate(&mut self, delta: Vec2) {
        match &mut self.kind {
            AnnotationKind::StickyNote { position, .. }
            | AnnotationKind::PlainText { position, .. }
            | AnnotationKind::Shape { position, .. } => {
                *position += delta;
            }
            AnnotationKind::Freehand {
                points,
                cached_min,
                cached_max,
            } => {
                for pt in points {
                    *pt += delta;
                }
                *cached_min += delta;
                *cached_max += delta;
            }
            AnnotationKind::SmartArrow { start, end } => {
                match start {
                    ArrowEndpoint::Free(pt) => *pt += delta,
                    ArrowEndpoint::Attached { fallback, .. } => *fallback += delta,
                }
                match end {
                    ArrowEndpoint::Free(pt) => *pt += delta,
                    ArrowEndpoint::Attached { fallback, .. } => *fallback += delta,
                }
            }
        }
    }

    /// Изменяет размер стикера, фигуры или масштаб шрифта подписи:
    /// - для стикера без `Shift` меняет ширину текстовой колонки и минимальную высоту с автопереносом строк;
    /// - для стикера с `Shift` пропорционально масштабирует ещё и размер шрифта;
    /// - для текстовой подписи меняет кегль шрифта.
    pub fn apply_resize_with_mode(&mut self, new_size: Vec2, scale_font_with_shift: bool) {
        match &mut self.kind {
            AnnotationKind::StickyNote {
                size,
                text,
                font_size,
                min_height,
                ..
            } => {
                let target = new_size.max(Vec2::new(120.0, 84.0));
                if scale_font_with_shift {
                    let ratio = (target.x / size.x.max(1.0)).clamp(0.65, 2.2);
                    *font_size = (*font_size * ratio)
                        .clamp(MIN_ANNOTATION_FONT_SIZE, MAX_ANNOTATION_FONT_SIZE);
                }
                size.x = target.x;
                *min_height = target.y;
                size.y = compute_sticky_auto_height(text, size.x, *font_size, *min_height);
            }
            AnnotationKind::Shape { size, .. } => {
                *size = new_size.max(Vec2::splat(16.0));
            }
            AnnotationKind::PlainText {
                text,
                size,
                font_size,
                ..
            } => {
                let old_h = size.y.max(16.0);
                let ratio = (new_size.y.max(16.0) / old_h).clamp(0.5, 3.0);
                *font_size =
                    (*font_size * ratio).clamp(MIN_ANNOTATION_FONT_SIZE, MAX_ANNOTATION_FONT_SIZE);
                *size = estimate_text_box_size(text, *font_size);
            }
            _ => {}
        }
    }

    pub fn hit_test(
        &self,
        world_pt: Vec2,
        tolerance_world: f32,
        images: &[CanvasItem],
        annotations: &[AnnotationItem],
    ) -> bool {
        match &self.kind {
            AnnotationKind::StickyNote { position, size, .. } => {
                let min = *position;
                let max = *position + *size;
                world_pt.x >= min.x
                    && world_pt.x <= max.x
                    && world_pt.y >= min.y
                    && world_pt.y <= max.y
            }

            AnnotationKind::PlainText {
                position,
                text,
                font_size,
                ..
            } => {
                let est = estimate_text_box_size(text, *font_size);
                let min = *position - Vec2::splat(4.0);
                let max = *position + est + Vec2::splat(4.0);
                world_pt.x >= min.x
                    && world_pt.x <= max.x
                    && world_pt.y >= min.y
                    && world_pt.y <= max.y
            }

            AnnotationKind::Shape {
                kind,
                position,
                size,
            } => {
                let min = *position;
                let max = *position + *size;
                let tol = tolerance_world + self.thickness.world_px() * 0.6;
                match kind {
                    ShapeKind::HighlightFrame => {
                        world_pt.x >= min.x - tol
                            && world_pt.x <= max.x + tol
                            && world_pt.y >= min.y - tol
                            && world_pt.y <= max.y + tol
                    }
                    ShapeKind::Rectangle => {
                        let outer = world_pt.x >= min.x - tol
                            && world_pt.x <= max.x + tol
                            && world_pt.y >= min.y - tol
                            && world_pt.y <= max.y + tol;
                        let inner = world_pt.x > min.x + tol
                            && world_pt.x < max.x - tol
                            && world_pt.y > min.y + tol
                            && world_pt.y < max.y - tol;
                        outer && !inner
                    }
                    ShapeKind::Ellipse => {
                        let center = (*position + max) * 0.5;
                        let rx = (size.x * 0.5).max(4.0);
                        let ry = (size.y * 0.5).max(4.0);
                        let norm = Vec2::new(
                            (world_pt.x - center.x) / rx,
                            (world_pt.y - center.y) / ry,
                        );
                        let r = norm.length();
                        let band = (tol / rx.min(ry)).clamp(0.08, 0.45);
                        (r - 1.0).abs() <= band
                    }
                }
            }

            AnnotationKind::SmartArrow { start, end } => {
                let (p0, p1) = resolve_arrow_segment(start, end, images, annotations);
                let hit_r = tolerance_world + self.thickness.world_px() * 0.75 + 3.0;
                distance_point_to_segment(world_pt, p0, p1) <= hit_r
            }

            AnnotationKind::Freehand {
                points,
                cached_min,
                cached_max,
            } => {
                let hit_r = tolerance_world + self.thickness.world_px() * 0.75 + 2.0;
                if world_pt.x < cached_min.x - hit_r
                    || world_pt.x > cached_max.x + hit_r
                    || world_pt.y < cached_min.y - hit_r
                    || world_pt.y > cached_max.y + hit_r
                {
                    return false;
                }
                if points.len() == 1 {
                    return (world_pt - points[0]).length() <= hit_r;
                }
                points
                    .windows(2)
                    .any(|seg| distance_point_to_segment(world_pt, seg[0], seg[1]) <= hit_r)
            }
        }
    }

    pub fn intersects_rect(
        &self,
        rect_min: Vec2,
        rect_max: Vec2,
        images: &[CanvasItem],
        annotations: &[AnnotationItem],
    ) -> bool {
        let (min, max) = self.resolved_aabb(images, annotations);
        max.x >= rect_min.x && min.x <= rect_max.x && max.y >= rect_min.y && min.y <= rect_max.y
    }
}

/// Откалиброванная ширина глифа в долях `em` для пропорционального шрифта Windows (`Segoe UI` / кириллица + латиница).
pub fn estimate_glyph_em(ch: char) -> f32 {
    match ch {
        ' ' => 0.27,
        'i' | 'l' | 'I' | 'j' | '!' | '|' | '.' | ',' | ':' | ';' | '\'' | 'і' | 'ї' => 0.26,
        'f' | 't' | 'r' | '(' | ')' | '[' | ']' | '{' | '}' | '-' | 'г' | 'з' => 0.38,
        'ь' | 'ъ' | 'л' | 'с' | 'т' | 'ч' | 'я' | 'в' | 'к' | 'х' | 'у' | 'е' | 'а' | 'о'
        | 'п' | 'н' | 'р' | 'и' | 'й' | 'б' | 'д' | 'э' | 'ц' => 0.52,
        'м' | 'ж' | 'ш' | 'щ' | 'ы' | 'ю' | 'ф' | 'm' | 'w' | '@' | '%' => 0.78,
        'W' | 'M' | 'Ж' | 'Ш' | 'Щ' | 'Ы' | 'Ю' | 'Ф' | 'Д' => 0.88,
        c if c.is_uppercase() => 0.64,
        c if c.is_ascii_digit() => 0.54,
        _ => 0.53,
    }
}

/// Единые экранные и мировые метрики текста стикера, гарантирующие 100% совпадение отрисовки,
/// переносов строк, положения каретки и попадания клика мыши на любом зуме (от 5% до 400%).
#[derive(Debug, Clone, Copy)]
pub struct StickyRenderMetrics {
    pub header_h_screen: f32,
    pub pad_x_screen: f32,
    pub pad_y_screen: f32,
    pub start_x_screen: f32,
    pub start_y_screen: f32,
    pub font_px: f32,
    pub effective_font_world: f32,
    pub usable_width_world: f32,
    pub line_step_screen: f32,
}

pub fn compute_sticky_render_metrics(
    rect: Rectangle,
    font_size: f32,
    camera_zoom: f32,
) -> StickyRenderMetrics {
    let safe_zoom = camera_zoom.max(1e-4);
    let header_h_screen = (10.0 * safe_zoom).clamp(4.0, 16.0).min(rect.height * 0.25);
    let pad_x_screen = (12.0 * safe_zoom)
        .clamp(7.0, 22.0)
        .min((rect.width * 0.16).max(5.0));
    let pad_y_screen = (8.0 * safe_zoom)
        .clamp(5.0, 16.0)
        .min((rect.height * 0.16).max(4.0));
    let font_px = (font_size * safe_zoom).clamp(6.0, 180.0);
    let effective_font_world = font_px / safe_zoom;
    let usable_width_world = ((rect.width - pad_x_screen * 2.0).max(20.0)) / safe_zoom;
    let start_x_screen = rect.x + pad_x_screen;
    let start_y_screen = rect.y + header_h_screen + pad_y_screen;
    let line_step_screen = font_px * 1.30;

    StickyRenderMetrics {
        header_h_screen,
        pad_x_screen,
        pad_y_screen,
        start_x_screen,
        start_y_screen,
        font_px,
        effective_font_world,
        usable_width_world,
        line_step_screen,
    }
}

/// Единые метрики отрисовки и hit-test для свободной текстовой подписи `PlainText`.
#[derive(Debug, Clone, Copy)]
pub struct PlainTextRenderMetrics {
    pub start_x_screen: f32,
    pub start_y_screen: f32,
    pub font_px: f32,
    pub effective_font_world: f32,
    pub line_step_screen: f32,
}

pub fn compute_plain_text_render_metrics(
    scr_pos: Vec2,
    font_size: f32,
    camera_zoom: f32,
) -> PlainTextRenderMetrics {
    let safe_zoom = camera_zoom.max(1e-4);
    let font_px = (font_size * safe_zoom).clamp(6.0, 200.0);
    let effective_font_world = font_px / safe_zoom;
    PlainTextRenderMetrics {
        start_x_screen: scr_pos.x + 6.0,
        start_y_screen: scr_pos.y + 4.0,
        font_px,
        effective_font_world,
        line_step_screen: font_px * 1.30,
    }
}

/// Находит границы слова `[start, end)` в символьных индексах вокруг позиции `char_idx` (для 2× клика в редакторе).
pub fn find_word_bounds_at(text: &str, char_idx: usize) -> (usize, usize) {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return (0, 0);
    }
    let idx = char_idx.min(chars.len().saturating_sub(1));
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let target_kind = is_word(chars[idx]);

    let mut start = idx;
    while start > 0 && is_word(chars[start - 1]) == target_kind && chars[start - 1] != '\n' {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < chars.len() && is_word(chars[end]) == target_kind && chars[end] != '\n' {
        end += 1;
    }
    (start, end)
}

pub fn estimate_str_px(s: &str, font_size: f32) -> f32 {
    s.chars().map(estimate_glyph_em).sum::<f32>() * font_size
}

/// Оценивает габаритный прямоугольник многострочной текстовой подписи (с сохранением пустых строк при нажатии `Enter`).
pub fn estimate_text_box_size(text: &str, font_size: f32) -> Vec2 {
    let sample = if text.is_empty() { "Подпись" } else { text };
    let mut max_line_px = font_size * 2.5;
    let mut line_count = 0usize;
    for line in sample.split('\n') {
        line_count += 1;
        max_line_px = max_line_px.max(estimate_str_px(line, font_size));
    }
    line_count = line_count.max(1);
    let width = (max_line_px + 20.0).max(72.0);
    let height = (line_count as f32 * font_size * 1.30 + 10.0).max(font_size + 12.0);
    Vec2::new(width, height)
}

/// Автоматически рассчитывает высоту карточки стикера под весь перенесённый текст без обрезки строк.
pub fn compute_sticky_auto_height(
    text: &str,
    box_width: f32,
    font_size: f32,
    min_height: f32,
) -> f32 {
    let sample = if text.is_empty() { "Заметка" } else { text };
    let lines = wrap_text_lines_with_ranges(sample, Some(box_width), font_size);
    let header_h = 10.0f32;
    let pad_y = 12.0f32;
    let line_step = font_size * 1.30;
    let needed = header_h + pad_y * 1.65 + (lines.len().max(1) as f32) * line_step;
    needed.max(min_height.max(84.0))
}

/// Совместимая обёртка: возвращает список перенесённых строк для отрисовки и SVG-экспорта.
pub fn wrap_sticky_text(text: &str, box_width: f32, font_size: f32) -> Vec<String> {
    wrap_text_lines_with_ranges(text, Some(box_width), font_size)
        .into_iter()
        .map(|l| l.text)
        .collect()
}

/// Переносит текст по словам (и длинным лексемам без пробелов) с точным сохранением символьных индексов `[start_char, end_char]`
/// для рендеринга и позиционирования каретки `In-Place` редактора.
pub fn wrap_text_lines_with_ranges(
    text: &str,
    box_width: Option<f32>,
    font_size: f32,
) -> Vec<WrappedTextLine> {
    let usable_opt = box_width.map(|w| (w - 26.0).max(48.0));
    wrap_text_lines_with_usable_width(text, usable_opt, font_size)
}

/// Переносит текст по заданной полезной ширине текстовой колонки `usable_width_world` (в мировых единицах).
pub fn wrap_text_lines_with_usable_width(
    text: &str,
    usable_width_world: Option<f32>,
    font_size: f32,
) -> Vec<WrappedTextLine> {
    let Some(usable_w) = usable_width_world else {
        let mut out = Vec::new();
        let mut char_cursor = 0usize;
        for raw_line in text.split('\n') {
            let len = raw_line.chars().count();
            out.push(WrappedTextLine {
                text: raw_line.to_string(),
                start_char: char_cursor,
                end_char: char_cursor + len,
            });
            char_cursor += len + 1;
        }
        if out.is_empty() {
            out.push(WrappedTextLine {
                text: String::new(),
                start_char: 0,
                end_char: 0,
            });
        }
        return out;
    };

    let usable_w = usable_w.max(20.0);
    let mut out = Vec::new();
    let mut para_start_char = 0usize;

    for raw_line in text.split('\n') {
        let para_chars: Vec<char> = raw_line.chars().collect();
        let n = para_chars.len();
        if n == 0 {
            out.push(WrappedTextLine {
                text: String::new(),
                start_char: para_start_char,
                end_char: para_start_char,
            });
            para_start_char += 1;
            continue;
        }

        let mut idx = 0usize;
        while idx < n {
            let line_start = idx;
            let mut line_w = 0.0f32;
            let mut last_break_after: Option<usize> = None;

            while idx < n {
                let ch = para_chars[idx];
                let cw = estimate_glyph_em(ch) * font_size;
                if line_w + cw > usable_w && idx > line_start {
                    break;
                }
                line_w += cw;
                if ch == ' ' {
                    last_break_after = Some(idx);
                }
                idx += 1;
            }

            if idx < n {
                if let Some(space_pos) = last_break_after.filter(|&sp| sp >= line_start) {
                    let slice_str: String = para_chars[line_start..space_pos].iter().collect();
                    out.push(WrappedTextLine {
                        text: slice_str,
                        start_char: para_start_char + line_start,
                        end_char: para_start_char + space_pos,
                    });
                    idx = space_pos + 1;
                    continue;
                }
            }

            let slice_str: String = para_chars[line_start..idx].iter().collect();
            out.push(WrappedTextLine {
                text: slice_str,
                start_char: para_start_char + line_start,
                end_char: para_start_char + idx,
            });
        }

        para_start_char += n + 1;
    }

    if out.is_empty() {
        out.push(WrappedTextLine {
            text: String::new(),
            start_char: 0,
            end_char: 0,
        });
    }
    out
}

/// Находит индекс визуальной строки и горизонтальное смещение каретки (в мировых px) для позиции `cursor_chars`.
pub fn locate_caret_in_wrapped_lines(
    lines: &[WrappedTextLine],
    cursor_chars: usize,
    font_size: f32,
) -> (usize, f32) {
    if lines.is_empty() {
        return (0, 0.0);
    }
    for (i, line) in lines.iter().enumerate() {
        let is_last = i + 1 == lines.len();
        if cursor_chars >= line.start_char && (cursor_chars <= line.end_char || is_last) {
            let local_chars = cursor_chars
                .saturating_sub(line.start_char)
                .min(line.text.chars().count());
            let prefix: String = line.text.chars().take(local_chars).collect();
            return (i, estimate_str_px(&prefix, font_size));
        }
    }
    let last_idx = lines.len() - 1;
    (last_idx, estimate_str_px(&lines[last_idx].text, font_size))
}

/// По клику мышью внутри редактируемой карточки вычисляет ближайший индекс символа `cursor_chars`.
pub fn hit_test_caret_char_index(
    lines: &[WrappedTextLine],
    local_x_world: f32,
    local_y_world: f32,
    font_size: f32,
) -> usize {
    if lines.is_empty() {
        return 0;
    }
    let line_step = (font_size * 1.30).max(1.0);
    let line_idx = (local_y_world.max(0.0) / line_step).floor() as usize;
    let line = &lines[line_idx.min(lines.len() - 1)];

    let mut acc_x = 0.0f32;
    for (offset, ch) in line.text.chars().enumerate() {
        let cw = estimate_glyph_em(ch) * font_size;
        if local_x_world < acc_x + cw * 0.5 {
            return line.start_char + offset;
        }
        acc_x += cw;
    }
    line.end_char
}

/// Находит габариты `(min, max)` объекта привязки (`Image` или `Annotation`).
pub fn lookup_attach_target_aabb(
    target: AttachTarget,
    images: &[CanvasItem],
    annotations: &[AnnotationItem],
) -> Option<(Vec2, Vec2)> {
    match target {
        AttachTarget::Image(img_id) => images.iter().find(|it| it.id == img_id).map(|it| it.aabb()),
        AttachTarget::Annotation(ann_id) => annotations
            .iter()
            .find(|a| a.id == ann_id)
            .and_then(|a| a.intrinsic_box_aabb()),
    }
}

/// Ищет объект на холсте под точкой `world_pt`, к которому можно прикрепить конец «умной» стрелки.
pub fn find_attach_target_at(
    world_pt: Vec2,
    images: &[CanvasItem],
    annotations: &[AnnotationItem],
    exclude_annotation: Option<AnnotationId>,
) -> Option<(AttachTarget, Vec2)> {
    let top_ann = annotations
        .iter()
        .filter(|a| Some(a.id) != exclude_annotation && a.can_accept_arrow_attachment())
        .filter(|a| {
            a.intrinsic_box_aabb().map_or(false, |(min, max)| {
                world_pt.x >= min.x
                    && world_pt.x <= max.x
                    && world_pt.y >= min.y
                    && world_pt.y <= max.y
            })
        })
        .max_by_key(|a| a.z_index);

    if let Some(ann) = top_ann {
        let (min, max) = ann.intrinsic_box_aabb().unwrap();
        return Some((AttachTarget::Annotation(ann.id), (min + max) * 0.5));
    }

    let top_img = images
        .iter()
        .filter(|img| img.contains_point(world_pt))
        .max_by_key(|img| img.z_index);

    top_img.map(|img| (AttachTarget::Image(img.id), img.center()))
}

/// Вычисляет точные мировые точки начала и конца стрелки `(p_start, p_end)`.
pub fn resolve_arrow_segment(
    start: &ArrowEndpoint,
    end: &ArrowEndpoint,
    images: &[CanvasItem],
    annotations: &[AnnotationItem],
) -> (Vec2, Vec2) {
    let box_a = match start {
        ArrowEndpoint::Free(_) => None,
        ArrowEndpoint::Attached { target, .. } => {
            lookup_attach_target_aabb(*target, images, annotations)
        }
    };
    let box_b = match end {
        ArrowEndpoint::Free(_) => None,
        ArrowEndpoint::Attached { target, .. } => {
            lookup_attach_target_aabb(*target, images, annotations)
        }
    };

    let center_a = match (start, box_a) {
        (_, Some((min, max))) => (min + max) * 0.5,
        (ArrowEndpoint::Free(pt), None) => *pt,
        (ArrowEndpoint::Attached { fallback, .. }, None) => *fallback,
    };

    let center_b = match (end, box_b) {
        (_, Some((min, max))) => (min + max) * 0.5,
        (ArrowEndpoint::Free(pt), None) => *pt,
        (ArrowEndpoint::Attached { fallback, .. }, None) => *fallback,
    };

    let p0 = match box_a {
        Some((min, max)) => clip_ray_from_box_center(min, max, center_b, 4.0),
        None => center_a,
    };
    let p1 = match box_b {
        Some((min, max)) => clip_ray_from_box_center(min, max, center_a, 4.0),
        None => center_b,
    };

    (p0, p1)
}

/// Запекает привязанные концы стрелок в мировые координаты при удалении объекта привязки.
pub fn bake_orphaned_arrow_endpoints(
    annotations: &mut [AnnotationItem],
    remaining_images: &[CanvasItem],
) {
    let live_img_ids: std::collections::HashSet<CanvasItemId> =
        remaining_images.iter().map(|i| i.id).collect();
    let live_ann_ids: std::collections::HashSet<AnnotationId> =
        annotations.iter().map(|a| a.id).collect();

    let is_alive = |t: AttachTarget| -> bool {
        match t {
            AttachTarget::Image(id) => live_img_ids.contains(&id),
            AttachTarget::Annotation(id) => live_ann_ids.contains(&id),
        }
    };

    for ann in annotations.iter_mut() {
        if let AnnotationKind::SmartArrow { start, end } = &mut ann.kind {
            if let ArrowEndpoint::Attached { target, fallback } = *start {
                if !is_alive(target) {
                    *start = ArrowEndpoint::Free(fallback);
                }
            }
            if let ArrowEndpoint::Attached { target, fallback } = *end {
                if !is_alive(target) {
                    *end = ArrowEndpoint::Free(fallback);
                }
            }
        }
    }
}

/// Обновляет `fallback`-координаты всех привязанных стрелок после перемещения или авторазмера карточек.
pub fn sync_attached_arrow_fallbacks(
    annotations: &mut [AnnotationItem],
    images: &[CanvasItem],
) {
    // Быстрый выход без аллокаций: если на доске нет ни одной привязанной стрелки, пересчитывать нечего
    if !annotations
        .iter()
        .any(|a| matches!(a.kind, AnnotationKind::SmartArrow { .. }))
    {
        return;
    }

    let snapshot_boxes: Vec<(AnnotationId, Option<(Vec2, Vec2)>)> = annotations
        .iter()
        .map(|a| (a.id, a.intrinsic_box_aabb()))
        .collect();

    let find_box = |target: AttachTarget| -> Option<(Vec2, Vec2)> {
        match target {
            AttachTarget::Image(id) => images.iter().find(|i| i.id == id).map(|i| i.aabb()),
            AttachTarget::Annotation(id) => snapshot_boxes
                .iter()
                .find(|(aid, _)| *aid == id)
                .and_then(|(_, b)| *b),
        }
    };

    for ann in annotations.iter_mut() {
        if let AnnotationKind::SmartArrow { start, end } = &mut ann.kind {
            let b_start = match *start {
                ArrowEndpoint::Attached { target, .. } => find_box(target),
                ArrowEndpoint::Free(_) => None,
            };
            let b_end = match *end {
                ArrowEndpoint::Attached { target, .. } => find_box(target),
                ArrowEndpoint::Free(_) => None,
            };

            let c_start = match (*start, b_start) {
                (_, Some((min, max))) => (min + max) * 0.5,
                (ArrowEndpoint::Free(p), None) => p,
                (ArrowEndpoint::Attached { fallback, .. }, None) => fallback,
            };
            let c_end = match (*end, b_end) {
                (_, Some((min, max))) => (min + max) * 0.5,
                (ArrowEndpoint::Free(p), None) => p,
                (ArrowEndpoint::Attached { fallback, .. }, None) => fallback,
            };

            if let (ArrowEndpoint::Attached { fallback, .. }, Some((min, max))) = (start, b_start) {
                *fallback = clip_ray_from_box_center(min, max, c_end, 4.0);
            }
            if let (ArrowEndpoint::Attached { fallback, .. }, Some((min, max))) = (end, b_end) {
                *fallback = clip_ray_from_box_center(min, max, c_start, 4.0);
            }
        }
    }
}

fn clip_ray_from_box_center(min: Vec2, max: Vec2, toward: Vec2, margin: f32) -> Vec2 {
    let center = (min + max) * 0.5;
    let dir = toward - center;
    if dir.length_squared() < 1e-4 {
        return Vec2::new(max.x + margin, center.y);
    }

    let half = (max - min) * 0.5 + Vec2::splat(margin);
    let tx = if dir.x.abs() > 1e-5 {
        half.x / dir.x.abs()
    } else {
        f32::INFINITY
    };
    let ty = if dir.y.abs() > 1e-5 {
        half.y / dir.y.abs()
    } else {
        f32::INFINITY
    };
    let t = tx.min(ty);
    if t >= 1.0 {
        return toward;
    }
    center + dir * t
}

pub fn distance_point_to_segment(pt: Vec2, a: Vec2, b: Vec2) -> f32 {
    let ab = b - a;
    let len_sq = ab.length_squared();
    if len_sq < 1e-5 {
        return (pt - a).length();
    }
    let t = ((pt - a).dot(ab) / len_sq).clamp(0.0, 1.0);
    let proj = a + ab * t;
    (pt - proj).length()
}

pub fn simplify_freehand_points(raw: &[Vec2], min_step: f32) -> Option<(Vec<Vec2>, Vec2, Vec2)> {
    if raw.is_empty() {
        return None;
    }
    let min_sq = min_step * min_step;
    let mut filtered = Vec::with_capacity(raw.len());
    filtered.push(raw[0]);

    for &pt in &raw[1..] {
        if let Some(&last) = filtered.last() {
            if (pt - last).length_squared() >= min_sq {
                filtered.push(pt);
            }
        }
    }
    if filtered.len() == 1 && raw.len() > 1 {
        filtered.push(*raw.last().unwrap());
    }

    let mut min_v = Vec2::splat(f32::INFINITY);
    let mut max_v = Vec2::splat(f32::NEG_INFINITY);
    for &p in &filtered {
        min_v = min_v.min(p);
        max_v = max_v.max(p);
    }

    Some((filtered, min_v, max_v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::formats::{build_lod_pyramid, RgbaBitmap};
    use crate::io::source::MediaSource;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn sample_photo(id: u64, pos: Vec2, size: Vec2) -> CanvasItem {
        let bmp = RgbaBitmap {
            width: 8,
            height: 8,
            rgba: vec![255; 8 * 8 * 4],
        };
        let lod = Arc::new(build_lod_pyramid(&bmp));
        CanvasItem::new(
            id,
            MediaSource::DiskFile(PathBuf::from("photo.png")),
            pos,
            size,
            (800, 600),
            1024,
            1,
            lod,
        )
    }

    #[test]
    fn test_smart_arrow_follows_moved_image_and_sticky() {
        let mut photos = vec![sample_photo(1, Vec2::new(0.0, 0.0), Vec2::new(100.0, 100.0))];
        let sticky = AnnotationItem::new_sticky(
            10,
            2,
            Vec2::new(400.0, 50.0),
            AnnotationColor::Amber,
            "Свет".to_string(),
        );
        let arrow = AnnotationItem::new_arrow(
            11,
            3,
            ArrowEndpoint::Attached {
                target: AttachTarget::Image(1),
                fallback: Vec2::ZERO,
            },
            ArrowEndpoint::Attached {
                target: AttachTarget::Annotation(10),
                fallback: Vec2::ZERO,
            },
            AnnotationColor::Amber,
            StrokeThickness::Medium,
        );
        let anns = vec![sticky, arrow];

        if let AnnotationKind::SmartArrow { ref start, ref end } = anns[1].kind {
            let (p0, p1) = resolve_arrow_segment(start, end, &photos, &anns);
            assert!((p0.x - 104.0).abs() < 1e-3);
            assert!((p1.x - 286.0).abs() < 1e-3);

            photos[0].position = Vec2::new(80.0, 0.0);
            let (moved_p0, _) = resolve_arrow_segment(start, end, &photos, &anns);
            assert!((moved_p0.x - 184.0).abs() < 1e-3);
        } else {
            panic!("Expected SmartArrow");
        }
    }

    #[test]
    fn test_sticky_auto_height_grows_with_long_text_and_font_size() {
        let mut sticky = AnnotationItem::new_sticky(
            1,
            1,
            Vec2::new(200.0, 200.0),
            AnnotationColor::Emerald,
            "Короткая заметка".to_string(),
        );
        let base_h = sticky.resizable_rect().unwrap().1.y;
        assert!((base_h - DEFAULT_STICKY_SIZE.y).abs() < 1e-3);

        let long_text = "Длинное описание анатомии, контрового света, силуэта плаща и деталей доспеха в несколько абзацев\nВторая строка\nТретья строка\nЧетвёртая строка\nПятая строка".to_string();
        sticky.set_text(long_text);
        let grown_h = sticky.resizable_rect().unwrap().1.y;
        assert!(grown_h > base_h + 40.0);

        sticky.set_font_size(28.0);
        let large_font_h = sticky.resizable_rect().unwrap().1.y;
        assert!(large_font_h > grown_h + 60.0);
    }

    #[test]
    fn test_freehand_simplify_and_eraser_hit_test() {
        let stroke = AnnotationItem::new_freehand(
            1,
            1,
            &[
                Vec2::new(10.0, 10.0),
                Vec2::new(10.2, 10.1),
                Vec2::new(60.0, 10.0),
            ],
            AnnotationColor::Coral,
            StrokeThickness::Medium,
        )
        .unwrap();

        assert!(stroke.hit_test(Vec2::new(35.0, 12.0), 4.0, &[], &[]));
        assert!(!stroke.hit_test(Vec2::new(35.0, 45.0), 4.0, &[], &[]));
    }
}
