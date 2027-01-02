use std::collections::HashSet;
use std::f32::consts::TAU;
use std::time::{Duration, Instant};

use glam::Vec2;
use iced::keyboard::{self, Modifiers};
use iced::mouse;
use iced::widget::canvas::{
    self, Canvas, Event, Frame, Geometry, LineCap, LineJoin, Path, Stroke, Text,
};
use iced::widget::image::FilterMethod;
use iced::alignment::{Horizontal, Vertical};
use iced::widget::stack;
use iced::widget::text::Shaping;
use iced::{Color, Element, Length, Point, Rectangle, Renderer, Size, Theme};

use crate::canvas::annotations::{
    compute_plain_text_render_metrics, compute_sticky_render_metrics, estimate_str_px,
    find_attach_target_at, locate_caret_in_wrapped_lines, lookup_attach_target_aabb,
    resolve_arrow_segment, wrap_text_lines_with_usable_width, AnnotationColor, AnnotationId,
    AnnotationItem, AnnotationKind, AnnotationTool, ArrowEndpoint, AttachTarget, ShapeKind,
    StrokeThickness, ToolbarSpawnKind, DEFAULT_STICKY_FONT_SIZE, DEFAULT_STICKY_SIZE,
    DEFAULT_TEXT_FONT_SIZE,
};
use crate::canvas::camera::CanvasCamera;
use crate::canvas::item::{CanvasGroupId, CanvasItem, CanvasItemId};
use crate::canvas::snap::{EqualGapIndicator, SnapGuideKind, SnapGuideLine};
use crate::canvas::tile_cache::{OverviewTileCache, OVERVIEW_TILE_VISIBLE_THRESHOLD};
use crate::canvas::transform::{sanitize_crop_uv, snap_angle_degrees, MIN_CROP_SPAN_UV};
use crate::canvas::ActiveTextEdit;
use crate::ui::theme::ACCENT_PRIMARY;

const DOUBLE_CLICK_GAP: Duration = Duration::from_millis(320);
const DOUBLE_CLICK_DIST: f32 = 6.5;
pub const RIGHT_CLICK_DRAG_THRESHOLD_PX: f32 = 5.0;

/// Проверяет, превысило ли смещение курсора при зажатой ПКМ порог панорамирования (иначе это клик меню).
pub fn is_right_drag_exceeded(start: Vec2, current: Vec2) -> bool {
    (current - start).length_squared() >= RIGHT_CLICK_DRAG_THRESHOLD_PX * RIGHT_CLICK_DRAG_THRESHOLD_PX
}
const HANDLE_RADIUS_PX: f32 = 5.5;
const ROTATION_STEM_PX: f32 = 26.0;
const ROTATION_KNOB_RADIUS_PX: f32 = 6.5;

const COLOR_SNAP_SEAMLESS: Color = Color::from_rgb(0.20, 0.86, 0.62);
const COLOR_SNAP_ALIGN: Color = Color::from_rgb(0.96, 0.36, 0.62);
const COLOR_SNAP_EQUAL_GAP: Color = Color::from_rgb(0.98, 0.68, 0.22);
const COLOR_CROP_ACCENT: Color = Color::from_rgb(0.98, 0.76, 0.24);
const COLOR_MISSING_WARN: Color = Color::from_rgb(0.96, 0.62, 0.04);
/// Жёсткий потолок числа GPU-текстур, отправляемых в атлас `wgpu` за один кадр (защита от вылета на «Вписать» 9 ГБ+).
const MAX_GPU_TEXTURES_PER_FRAME: usize = 240;
/// Минимальный экранный размер стороны карточки (в px), ниже которого она рисуется лёгкой плашкой среднего тона без текстуры.
const MIN_TEXTURE_SCREEN_SIDE_PX: f32 = 12.0;
/// Максимальное число плоских цветных плашек на сверхмасштабном обзоре (чтобы 20 000+ фото держали 60 FPS).
const MAX_FLAT_TILES_PER_FRAME: usize = 4_000;
/// Порог массового выделения (`Ctrl+A`), после которого вместо тысяч отдельных рамок рисуется одна общая рамка группы.
const MASS_SELECTION_GROUP_BOX_THRESHOLD: usize = 150;

/// Живой предпросмотр рисуемой пометки или рамки выделения для верхнего HUD-слоя поверх фотографий.
#[derive(Debug, Clone)]
pub enum DraftCanvasPreview {
    Arrow {
        start: ArrowEndpoint,
        current_world: Vec2,
        hover_target: Option<AttachTarget>,
    },
    Shape {
        kind: ShapeKind,
        start_world: Vec2,
        current_world: Vec2,
    },
    Freehand {
        points: Vec<Vec2>,
    },
    Marquee {
        start_world: Vec2,
        current_world: Vec2,
    },
}

/// Результат классификации события прокрутки колеса мыши или жеста тачпада.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WheelGesture {
    Ignore,
    Zoom { steps: f32 },
    Pan { delta_screen: Vec2 },
}

const WHEEL_LINE_TO_PX: f32 = 48.0;

/// Возвращает `true`, если событие прокрутки без `Ctrl` характерно для жеста тачпада двумя пальцами:
/// пиксельный поток (`ScrollDelta::Pixels`), горизонтальный/диагональный вектор (`x != 0`)
/// или дробный шаг `Windows Precision Touchpad` (`(y - y.round()).abs() > 1e-3`).
pub fn is_likely_touchpad_scroll(delta: mouse::ScrollDelta, modifiers: Modifiers) -> bool {
    if modifiers.control() {
        return false;
    }
    match delta {
        mouse::ScrollDelta::Pixels { x, y } => {
            (x.is_finite() && x.abs() >= 1e-4) || (y.is_finite() && y.abs() >= 1e-4)
        }
        mouse::ScrollDelta::Lines { x, y } => {
            let has_x = x.is_finite() && x.abs() >= 1e-4;
            let frac_y = y.is_finite() && y.abs() >= 1e-5 && (y - y.round()).abs() > 1e-3;
            has_x || frac_y
        }
    }
}

/// Классифицирует прокрутку колеса мыши и жесты тачпада (удобная обёртка без истории тачпада).
#[allow(dead_code)]
pub fn classify_wheel_gesture(
    delta: mouse::ScrollDelta,
    modifiers: Modifiers,
) -> WheelGesture {
    classify_wheel_gesture_with_touchpad_hint(delta, modifiers, false)
}

/// Классифицирует прокрутку колеса мыши и жесты тачпада с учётом активного жеста тачпада (`recent_touchpad_pan`):
/// - щипок двумя пальцами на тачпаде (`Ctrl + прокрутка`) всегда плавно масштабирует в точку курсора (`Zoom`);
/// - два пальца на тачпаде (`Pixels`, дробные `Lines` или 2D-вектор `x != 0`, а также продолжение активного жеста)
///   двигают сцену во все стороны — вверх, вниз, влево и вправо (`Pan`);
/// - дискретное физическое колесо мыши (целые щелчки `Lines { x: 0, y: ±1.. }` без активного жеста тачпада)
///   плавно масштабирует в точку курсора (`Zoom`);
/// - `Shift + колесо` двигает по горизонтали (`Pan X`), `Alt + колесо` — по вертикали (`Pan Y`).
pub fn classify_wheel_gesture_with_touchpad_hint(
    delta: mouse::ScrollDelta,
    modifiers: Modifiers,
    recent_touchpad_pan: bool,
) -> WheelGesture {
    if modifiers.control() {
        let steps = match delta {
            mouse::ScrollDelta::Lines { x, y } => {
                if y.abs() >= x.abs() {
                    y
                } else {
                    x
                }
            }
            mouse::ScrollDelta::Pixels { x, y } => {
                let dom = if y.abs() >= x.abs() { y } else { x };
                dom / WHEEL_LINE_TO_PX
            }
        };
        return if !steps.is_finite() || steps.abs() < 1e-6 {
            WheelGesture::Ignore
        } else {
            WheelGesture::Zoom {
                steps: steps.clamp(-6.0, 6.0),
            }
        };
    }

    if modifiers.shift() {
        let dx = match delta {
            mouse::ScrollDelta::Lines { x, y } => {
                let horiz = if x.abs() > 1e-4 { x } else { y };
                horiz * WHEEL_LINE_TO_PX
            }
            mouse::ScrollDelta::Pixels { x, y } => {
                if x.abs() > 1e-3 {
                    x
                } else {
                    y
                }
            }
        };
        return if !dx.is_finite() || dx.abs() < 1e-3 {
            WheelGesture::Ignore
        } else {
            WheelGesture::Pan {
                delta_screen: Vec2::new(dx, 0.0),
            }
        };
    }

    if modifiers.alt() {
        let dy = match delta {
            mouse::ScrollDelta::Lines { y, .. } => y * WHEEL_LINE_TO_PX,
            mouse::ScrollDelta::Pixels { y, .. } => y,
        };
        return if !dy.is_finite() || dy.abs() < 1e-3 {
            WheelGesture::Ignore
        } else {
            WheelGesture::Pan {
                delta_screen: Vec2::new(0.0, dy),
            }
        };
    }

    match delta {
        mouse::ScrollDelta::Pixels { x, y } => {
            let dx = if x.is_finite() { x } else { 0.0 };
            let dy = if y.is_finite() { y } else { 0.0 };
            if dx.abs() < 1e-4 && dy.abs() < 1e-4 {
                WheelGesture::Ignore
            } else {
                WheelGesture::Pan {
                    delta_screen: Vec2::new(dx, dy),
                }
            }
        }
        mouse::ScrollDelta::Lines { x, y } => {
            let dx_lines = if x.is_finite() { x } else { 0.0 };
            let dy_lines = if y.is_finite() { y } else { 0.0 };
            if dx_lines.abs() < 1e-5 && dy_lines.abs() < 1e-5 {
                return WheelGesture::Ignore;
            }

            let is_touchpad_pan = dx_lines.abs() >= 1e-4
                || (dy_lines.abs() >= 1e-5 && (dy_lines - dy_lines.round()).abs() > 1e-3)
                || recent_touchpad_pan;

            if is_touchpad_pan {
                WheelGesture::Pan {
                    delta_screen: Vec2::new(
                        dx_lines * WHEEL_LINE_TO_PX,
                        dy_lines * WHEEL_LINE_TO_PX,
                    ),
                }
            } else {
                WheelGesture::Zoom {
                    steps: dy_lines.clamp(-6.0, 6.0),
                }
            }
        }
    }
}

/// Интерактивные события бесконечного холста и слоя пометок Miro.
#[derive(Debug, Clone)]
pub enum CanvasWidgetEvent {
    SyncViewport(Vec2),
    WheelZoom {
        cursor_screen: Vec2,
        steps: f32,
        viewport_size: Vec2,
    },
    Pan {
        delta_screen: Vec2,
        viewport_size: Vec2,
    },
    SelectSingle {
        id: CanvasItemId,
        additive: bool,
    },
    SelectAnnotation {
        id: AnnotationId,
        additive: bool,
    },
    ClearSelection,
    MarqueeSelect {
        world_min: Vec2,
        world_max: Vec2,
        additive: bool,
    },
    UpdateMoveDrag {
        total_world_delta: Vec2,
        alt_bypass_snap: bool,
        record_snapshot: bool,
    },
    ResizeItem {
        id: CanvasItemId,
        new_pos: Vec2,
        new_size: Vec2,
        record_snapshot: bool,
    },
    ResizeGroup {
        group_id: CanvasGroupId,
        old_min: Vec2,
        old_size: Vec2,
        new_min: Vec2,
        new_size: Vec2,
        record_snapshot: bool,
    },
    ResizeAnnotation {
        id: AnnotationId,
        new_size: Vec2,
        scale_font: bool,
        record_snapshot: bool,
    },
    RotateItemInteractive {
        id: CanvasItemId,
        angle_deg: f32,
        snap_45: bool,
        fast_drag: bool,
        record_snapshot: bool,
    },
    UpdateInteractiveCrop {
        id: CanvasItemId,
        new_crop_uv: [f32; 4],
        uncropped_origin: Vec2,
        fast_drag: bool,
        record_snapshot: bool,
    },
    UpdateDraftPreview(Option<DraftCanvasPreview>),
    PlaceStickyAt(Vec2),
    PlaceTextAt(Vec2),
    CancelToolbarSpawnDrag,
    OpenAnnotationTextEditor(AnnotationId),
    PositionInPlaceTextCaret {
        id: AnnotationId,
        world_pt: Vec2,
        extend_selection: bool,
    },
    SelectInPlaceWord {
        id: AnnotationId,
        world_pt: Vec2,
    },
    CreateSmartArrow {
        start: ArrowEndpoint,
        end: ArrowEndpoint,
    },
    CreateShape {
        kind: ShapeKind,
        position: Vec2,
        size: Vec2,
    },
    CreateFreehandStroke {
        points: Vec<Vec2>,
    },
    EraseAnnotationsAt {
        world_pt: Vec2,
        radius_world: f32,
        is_stroke_start: bool,
    },
    EndInteractiveDrag,
    ExitCropMode,
    DoubleClickItem(CanvasItemId),
    DoubleClickEmpty,
    RightClickContext {
        screen_pos: Vec2,
        world_pt: Vec2,
        viewport_size: Vec2,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResizeCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CropHandle {
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClickTarget {
    Empty,
    Image(CanvasItemId),
    Annotation(AnnotationId),
}

#[derive(Debug, Default)]
enum DragState {
    #[default]
    Idle,
    Panning {
        last_screen: Point,
    },
    RightPressOrPan {
        start_screen: Point,
        last_screen: Point,
        dragged: bool,
    },
    MovingItems {
        start_screen: Vec2,
        start_world: Vec2,
        snapshot_recorded: bool,
    },
    Resizing {
        item_id: CanvasItemId,
        start_screen: Vec2,
        corner: ResizeCorner,
        anchor_world: Vec2,
        aspect: f32,
        snapshot_recorded: bool,
    },
    ResizingGroup {
        group_id: CanvasGroupId,
        start_screen: Vec2,
        corner: ResizeCorner,
        anchor_world: Vec2,
        orig_min: Vec2,
        orig_size: Vec2,
        aspect: f32,
        snapshot_recorded: bool,
    },
    ResizingAnnotation {
        ann_id: AnnotationId,
        start_screen: Vec2,
        origin_world: Vec2,
        snapshot_recorded: bool,
    },
    Rotating {
        item_id: CanvasItemId,
        center_world: Vec2,
        start_pointer_angle_deg: f32,
        initial_item_deg: f32,
        last_raw_deg: f32,
        snapshot_recorded: bool,
    },
    Cropping {
        item_id: CanvasItemId,
        start_screen: Vec2,
        handle: CropHandle,
        uncropped_origin: Vec2,
        uncropped_size: Vec2,
        initial_crop_uv: [f32; 4],
        last_crop_uv: [f32; 4],
        snapshot_recorded: bool,
    },
    DrawingArrow {
        start: ArrowEndpoint,
        current_world: Vec2,
        hover_target: Option<AttachTarget>,
    },
    DrawingShape {
        kind: ShapeKind,
        start_world: Vec2,
        current_world: Vec2,
    },
    DrawingFreehand {
        points: Vec<Vec2>,
    },
    Erasing {
        last_world: Vec2,
    },
    SelectingText {
        ann_id: AnnotationId,
    },
    Marquee {
        start_world: Vec2,
        current_world: Vec2,
        additive: bool,
    },
}

/// Внутреннее состояние ввода нижнего слоя GPU-холста.
#[derive(Debug, Default)]
pub struct CanvasInteractionState {
    drag: DragState,
    modifiers: Modifiers,
    last_global_modifiers: Modifiers,
    last_click: Option<(Instant, Point, ClickTarget)>,
    last_reported_size: Vec2,
    toolbar_drag_origin: Option<Point>,
    toolbar_drag_travel_px: f32,
}

/// Адаптивное экранное положение `(anchor_pt, knob_pt)` ручки вращения:
/// если верхняя грань фото подходит ближе чем на `44 px` к верхнему краю рабочей зоны, ручка переносится вниз!
fn compute_rotation_knob_screen(rect: Rectangle) -> (Vec2, Vec2) {
    let mid_x = rect.x + rect.width * 0.5;
    if rect.y < ROTATION_STEM_PX + 18.0 {
        let bot_y = rect.y + rect.height;
        (
            Vec2::new(mid_x, bot_y),
            Vec2::new(mid_x, bot_y + ROTATION_STEM_PX),
        )
    } else {
        (
            Vec2::new(mid_x, rect.y),
            Vec2::new(mid_x, rect.y - ROTATION_STEM_PX),
        )
    }
}

/// Нижний слой двухслойного GPU-холста: обрабатывает все события мыши/тачпада и рисует сетку + фотографии.
pub struct InfiniteCanvasWidget<'a, Message> {
    annotations_open: bool,
    items: &'a [CanvasItem],
    selected: &'a HashSet<CanvasItemId>,
    annotations: &'a [AnnotationItem],
    selected_annotations: &'a HashSet<AnnotationId>,
    active_tool: AnnotationTool,
    hand_pan_active: bool,
    toolbar_drag_spawn: Option<ToolbarSpawnKind>,
    editing_text: Option<&'a ActiveTextEdit>,
    camera: &'a CanvasCamera,
    tile_cache: &'a OverviewTileCache,
    active_crop_id: Option<CanvasItemId>,
    entered_group_id: Option<CanvasGroupId>,
    global_modifiers: Modifiers,
    map_msg: fn(CanvasWidgetEvent) -> Message,
}

/// Верхний прозрачный для мыши аппаратный слой `HUD` (гарантированно рисуется ПОВЕРХ всех текстур `draw_image`):
/// стикеры, текст + живая каретка ввода, стрелки, маркеры, рамка выделения, угловые точки, ручка вращения и магнитные линии.
struct CanvasHudOverlayWidget<'a> {
    annotations_open: bool,
    items: &'a [CanvasItem],
    selected: &'a HashSet<CanvasItemId>,
    annotations: &'a [AnnotationItem],
    selected_annotations: &'a HashSet<AnnotationId>,
    active_tool: AnnotationTool,
    active_color: AnnotationColor,
    active_thickness: StrokeThickness,
    toolbar_drag_spawn: Option<ToolbarSpawnKind>,
    editing_text: Option<&'a ActiveTextEdit>,
    draft_preview: Option<&'a DraftCanvasPreview>,
    camera: &'a CanvasCamera,
    snap_guides: &'a [SnapGuideLine],
    gap_indicators: &'a [EqualGapIndicator],
    active_crop_id: Option<CanvasItemId>,
    entered_group_id: Option<CanvasGroupId>,
}

impl<'a, Message: 'a> InfiniteCanvasWidget<'a, Message> {
    #[allow(clippy::too_many_arguments)]
    pub fn view(
        annotations_open: bool,
        items: &'a [CanvasItem],
        selected: &'a HashSet<CanvasItemId>,
        annotations: &'a [AnnotationItem],
        selected_annotations: &'a HashSet<AnnotationId>,
        active_tool: AnnotationTool,
        active_color: AnnotationColor,
        active_thickness: StrokeThickness,
            hand_pan_active: bool,
        toolbar_drag_spawn: Option<ToolbarSpawnKind>,
        editing_text: Option<&'a ActiveTextEdit>,
        draft_preview: Option<&'a DraftCanvasPreview>,
        camera: &'a CanvasCamera,
        tile_cache: &'a OverviewTileCache,
        snap_guides: &'a [SnapGuideLine],
        gap_indicators: &'a [EqualGapIndicator],
        active_crop_id: Option<CanvasItemId>,
        entered_group_id: Option<CanvasGroupId>,
        global_modifiers: Modifiers,
        map_msg: fn(CanvasWidgetEvent) -> Message,
    ) -> Element<'a, Message> {
        let base_photos = Canvas::new(Self {
            annotations_open,
            items,
            selected,
            annotations,
            selected_annotations,
            active_tool,
            hand_pan_active,
            toolbar_drag_spawn,
            editing_text,
            camera,
            tile_cache,
            active_crop_id,
            entered_group_id,
            global_modifiers,
            map_msg,
        })
        .width(Length::Fill)
        .height(Length::Fill);

        let hud_overlay = Canvas::new(CanvasHudOverlayWidget {
            annotations_open,
            items,
            selected,
            annotations,
            selected_annotations,
            active_tool,
            active_color,
            active_thickness,
            toolbar_drag_spawn,
            editing_text,
            draft_preview,
            camera,
            snap_guides,
            gap_indicators,
            active_crop_id,
            entered_group_id,
        })
        .width(Length::Fill)
        .height(Length::Fill);

        stack![base_photos, hud_overlay]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn effective_tool(&self) -> AnnotationTool {
        if self.hand_pan_active {
            AnnotationTool::Hand
        } else if self.annotations_open {
            self.active_tool
        } else {
            AnnotationTool::Select
        }
    }

    fn hit_test_item(&self, world_pt: Vec2) -> Option<&CanvasItem> {
        self.items
            .iter()
            .filter(|item| item.contains_point(world_pt))
            .max_by_key(|item| item.z_index)
    }

    fn hit_test_annotation(&self, world_pt: Vec2) -> Option<&AnnotationItem> {
        let tol_world = 7.0 / self.camera.zoom.max(0.05);
        self.annotations
            .iter()
            .filter(|ann| ann.hit_test(world_pt, tol_world, self.items, self.annotations))
            .max_by_key(|ann| ann.z_index)
    }

    fn hit_test_annotation_resize_knob(&self, screen_pt: Vec2) -> Option<(&AnnotationItem, Vec2)> {
        if self.active_crop_id.is_some() || self.selected_annotations.len() != 1 {
            return None;
        }
        let id = *self.selected_annotations.iter().next()?;
        let ann = self.annotations.iter().find(|a| a.id == id)?;
        let (pos, sz) = ann.resizable_rect()?;
        let rect = self.camera.world_rect_to_screen(pos, sz);
        let br = Vec2::new(rect.x + rect.width, rect.y + rect.height);
        if (screen_pt - br).length() <= HANDLE_RADIUS_PX + 5.5 {
            Some((ann, pos))
        } else {
            None
        }
    }

    fn active_crop_item(&self) -> Option<&CanvasItem> {
        let id = self.active_crop_id?;
        self.items.iter().find(|it| it.id == id)
    }

    fn single_selected_rotation_knob(&self) -> Option<(&CanvasItem, Vec2, Vec2)> {
        if self.active_crop_id.is_some()
            || self.selected.len() != 1
            || !self.selected_annotations.is_empty()
        {
            return None;
        }
        let id = *self.selected.iter().next()?;
        let item = self.items.iter().find(|it| it.id == id)?;
        let rect = self.camera.world_rect_to_screen(item.position, item.size);
        let (anchor, knob) = compute_rotation_knob_screen(rect);
        Some((item, anchor, knob))
    }

    fn hit_test_rotation_knob(&self, screen_pt: Vec2) -> Option<&CanvasItem> {
        let (item, _anchor, knob_pos) = self.single_selected_rotation_knob()?;
        if (screen_pt - knob_pos).length() <= ROTATION_KNOB_RADIUS_PX + 6.0 {
            Some(item)
        } else {
            None
        }
    }

    /// Если выделена ровно одна целая пользовательская группа (и мы не зашли внутрь неё двойным кликом),
    /// возвращает `(group_id, world_min, world_max, member_count)` для единой рамки и пропорционального ресайза как 1 файла.
    fn single_selected_group_bounds(&self) -> Option<(CanvasGroupId, Vec2, Vec2, usize)> {
        compute_single_selected_group_bounds(
            self.items,
            self.selected,
            self.selected_annotations,
            self.active_crop_id,
            self.entered_group_id,
        )
    }

    fn hit_test_group_resize_handle(
        &self,
        screen_pt: Vec2,
    ) -> Option<(CanvasGroupId, Vec2, Vec2, ResizeCorner)> {
        let (gid, g_min, g_max, _) = self.single_selected_group_bounds()?;
        let rect = self.camera.world_rect_to_screen(g_min, g_max - g_min);
        if rect.width < 20.0 || rect.height < 20.0 {
            return None;
        }
        let hit_radius = HANDLE_RADIUS_PX + 5.0;
        let corners = [
            (Vec2::new(rect.x, rect.y), ResizeCorner::TopLeft),
            (
                Vec2::new(rect.x + rect.width, rect.y),
                ResizeCorner::TopRight,
            ),
            (
                Vec2::new(rect.x, rect.y + rect.height),
                ResizeCorner::BottomLeft,
            ),
            (
                Vec2::new(rect.x + rect.width, rect.y + rect.height),
                ResizeCorner::BottomRight,
            ),
        ];
        for (cpos, corner) in corners {
            if (screen_pt - cpos).length() <= hit_radius {
                return Some((gid, g_min, g_max, corner));
            }
        }
        None
    }

    fn hit_test_resize_handle(&self, screen_pt: Vec2) -> Option<(&CanvasItem, ResizeCorner)> {
        if self.active_crop_id.is_some()
            || self.selected.is_empty()
            || self.selected.len() > MASS_SELECTION_GROUP_BOX_THRESHOLD
            || self.single_selected_group_bounds().is_some()
        {
            return None;
        }
        let hit_radius = HANDLE_RADIUS_PX + 4.5;
        let mut selected_items: Vec<&CanvasItem> = self
            .items
            .iter()
            .filter(|it| {
                if !self.selected.contains(&it.id) {
                    return false;
                }
                let rect = self.camera.world_rect_to_screen(it.position, it.size);
                rect.width >= 20.0
                    && rect.height >= 20.0
                    && screen_pt.x >= rect.x - hit_radius
                    && screen_pt.x <= rect.x + rect.width + hit_radius
                    && screen_pt.y >= rect.y - hit_radius
                    && screen_pt.y <= rect.y + rect.height + hit_radius
            })
            .collect();
        selected_items.sort_by_key(|it| std::cmp::Reverse(it.z_index));

        for item in selected_items {
            let rect = self.camera.world_rect_to_screen(item.position, item.size);
            let corners = [
                (Vec2::new(rect.x, rect.y), ResizeCorner::TopLeft),
                (
                    Vec2::new(rect.x + rect.width, rect.y),
                    ResizeCorner::TopRight,
                ),
                (
                    Vec2::new(rect.x, rect.y + rect.height),
                    ResizeCorner::BottomLeft,
                ),
                (
                    Vec2::new(rect.x + rect.width, rect.y + rect.height),
                    ResizeCorner::BottomRight,
                ),
            ];
            for (c_pos, corner) in corners {
                if (screen_pt - c_pos).length() <= hit_radius {
                    return Some((item, corner));
                }
            }
        }
        None
    }

    fn hit_test_crop_handle(&self, screen_pt: Vec2) -> Option<(&CanvasItem, CropHandle)> {
        let item = self.active_crop_item()?;
        let c = sanitize_crop_uv(item.crop_uv);
        let uncropped_origin = item.uncropped_world_origin();
        let crop_min_w = uncropped_origin
            + Vec2::new(item.uncropped_size.x * c[0], item.uncropped_size.y * c[1]);
        let crop_size_w = Vec2::new(
            item.uncropped_size.x * (c[2] - c[0]),
            item.uncropped_size.y * (c[3] - c[1]),
        );
        let rect = self.camera.world_rect_to_screen(crop_min_w, crop_size_w);

        let mx = rect.x + rect.width * 0.5;
        let my = rect.y + rect.height * 0.5;
        let rx = rect.x + rect.width;
        let by = rect.y + rect.height;

        let handles = [
            (Vec2::new(rect.x, rect.y), CropHandle::TopLeft),
            (Vec2::new(rx, rect.y), CropHandle::TopRight),
            (Vec2::new(rx, by), CropHandle::BottomRight),
            (Vec2::new(rect.x, by), CropHandle::BottomLeft),
            (Vec2::new(mx, rect.y), CropHandle::Top),
            (Vec2::new(rx, my), CropHandle::Right),
            (Vec2::new(mx, by), CropHandle::Bottom),
            (Vec2::new(rect.x, my), CropHandle::Left),
        ];

        let hit_radius = HANDLE_RADIUS_PX + 5.5;
        for (h_pos, kind) in handles {
            if (screen_pt - h_pos).length() <= hit_radius {
                return Some((item, kind));
            }
        }
        None
    }
}

impl<'a, Message> canvas::Program<Message> for InfiniteCanvasWidget<'a, Message> {
    type State = CanvasInteractionState;

    fn update(
        &self,
        state: &mut Self::State,
        event: Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> (canvas::event::Status, Option<Message>) {
        let vp_size = Vec2::new(bounds.width, bounds.height);
        let tool = self.effective_tool();

        if self.global_modifiers != state.last_global_modifiers {
            state.modifiers = self.global_modifiers;
            state.last_global_modifiers = self.global_modifiers;
        }

        if self.toolbar_drag_spawn.is_none() {
            state.toolbar_drag_origin = None;
            state.toolbar_drag_travel_px = 0.0;
        }

        match event {
            Event::Keyboard(keyboard::Event::ModifiersChanged(mods)) => {
                state.modifiers = mods;
                (canvas::event::Status::Ignored, None)
            }
            Event::Keyboard(
                keyboard::Event::KeyPressed { modifiers, .. }
                | keyboard::Event::KeyReleased { modifiers, .. },
            ) => {
                state.modifiers = modifiers;
                (canvas::event::Status::Ignored, None)
            }

            Event::Mouse(mouse_event) => match mouse_event {
                // Прокрутка тачпада и колеса маршрутизируется глобально на уровне окна в `app.rs`
                // (`Message::GlobalWheelScrolled`), чтобы вложенные слои `Stack` / `hud_overlay` никогда не теряли курсор.
                mouse::Event::ButtonPressed(mouse::Button::Middle) => {
                    if let Some(pos) = cursor.position_in(bounds) {
                        state.drag = DragState::Panning { last_screen: pos };
                        return (
                            canvas::event::Status::Captured,
                            Some((self.map_msg)(CanvasWidgetEvent::SyncViewport(vp_size))),
                        );
                    }
                    (canvas::event::Status::Ignored, None)
                }

                mouse::Event::ButtonPressed(mouse::Button::Right) => {
                    if let Some(pos) = cursor.position_in(bounds) {
                        state.drag = DragState::RightPressOrPan {
                            start_screen: pos,
                            last_screen: pos,
                            dragged: false,
                        };
                        return (
                            canvas::event::Status::Captured,
                            Some((self.map_msg)(CanvasWidgetEvent::SyncViewport(vp_size))),
                        );
                    }
                    (canvas::event::Status::Ignored, None)
                }

                mouse::Event::ButtonPressed(mouse::Button::Left) => {
                    let Some(pos) = cursor.position_in(bounds) else {
                        return (canvas::event::Status::Ignored, None);
                    };
                    let screen_vec = Vec2::new(pos.x, pos.y);
                    let world_pt = self.camera.screen_to_world(screen_vec);
                    let shift = state.modifiers.shift();

                    // 0. Приоритет №1: режим «Рука» (кнопка ладони H или зажатый Space) — безопасный сдвиг камеры ЛКМ / тачпадом
                    if tool == AnnotationTool::Hand {
                        state.drag = DragState::Panning { last_screen: pos };
                        return (
                            canvas::event::Status::Captured,
                            Some((self.map_msg)(CanvasWidgetEvent::SyncViewport(vp_size))),
                        );
                    }

                    // --- А. Специализированные инструменты слоя Пометок ---
                    match tool {
                        AnnotationTool::StickyNote => {
                            state.drag = DragState::Idle;
                            return (
                                canvas::event::Status::Captured,
                                Some((self.map_msg)(CanvasWidgetEvent::PlaceStickyAt(world_pt))),
                            );
                        }
                        AnnotationTool::PlainText => {
                            state.drag = DragState::Idle;
                            return (
                                canvas::event::Status::Captured,
                                Some((self.map_msg)(CanvasWidgetEvent::PlaceTextAt(world_pt))),
                            );
                        }
                        AnnotationTool::SmartArrow => {
                            let start_endpoint = if let Some((target, center)) =
                                find_attach_target_at(world_pt, self.items, self.annotations, None)
                            {
                                ArrowEndpoint::Attached {
                                    target,
                                    fallback: center,
                                }
                            } else {
                                ArrowEndpoint::Free(world_pt)
                            };
                            state.drag = DragState::DrawingArrow {
                                start: start_endpoint,
                                current_world: world_pt,
                                hover_target: None,
                            };
                            return (canvas::event::Status::Captured, None);
                        }
                        AnnotationTool::Shape(kind) => {
                            state.drag = DragState::DrawingShape {
                                kind,
                                start_world: world_pt,
                                current_world: world_pt,
                            };
                            return (canvas::event::Status::Captured, None);
                        }
                        AnnotationTool::FreehandPen => {
                            state.drag = DragState::DrawingFreehand {
                                points: vec![world_pt],
                            };
                            return (canvas::event::Status::Captured, None);
                        }
                        AnnotationTool::Eraser => {
                            let radius_world = 14.0 / self.camera.zoom.max(0.05);
                            state.drag = DragState::Erasing {
                                last_world: world_pt,
                            };
                            return (
                                canvas::event::Status::Captured,
                                Some((self.map_msg)(CanvasWidgetEvent::EraseAnnotationsAt {
                                    world_pt,
                                    radius_world,
                                    is_stroke_start: true,
                                })),
                            );
                        }
                        AnnotationTool::Select | AnnotationTool::Hand => {}
                    }

                    // --- Б. Режим Курсора ---
                    if let Some((crop_item, handle)) = self.hit_test_crop_handle(screen_vec) {
                        let c = sanitize_crop_uv(crop_item.crop_uv);
                        state.drag = DragState::Cropping {
                            item_id: crop_item.id,
                            start_screen: screen_vec,
                            handle,
                            uncropped_origin: crop_item.uncropped_world_origin(),
                            uncropped_size: crop_item.uncropped_size,
                            initial_crop_uv: c,
                            last_crop_uv: c,
                            snapshot_recorded: false,
                        };
                        return (canvas::event::Status::Captured, None);
                    }

                    if let Some(crop_item) = self.active_crop_item() {
                        let un_min = crop_item.uncropped_world_origin();
                        let un_max = un_min + crop_item.uncropped_size;
                        let inside = world_pt.x >= un_min.x
                            && world_pt.x <= un_max.x
                            && world_pt.y >= un_min.y
                            && world_pt.y <= un_max.y;
                        if !inside {
                            return (
                                canvas::event::Status::Captured,
                                Some((self.map_msg)(CanvasWidgetEvent::ExitCropMode)),
                            );
                        }
                        return (canvas::event::Status::Captured, None);
                    }

                    // 1. Угловой ресайз выделенной пометки
                    if let Some((ann, origin_world)) =
                        self.hit_test_annotation_resize_knob(screen_vec)
                    {
                        state.drag = DragState::ResizingAnnotation {
                            ann_id: ann.id,
                            start_screen: screen_vec,
                            origin_world,
                            snapshot_recorded: false,
                        };
                        return (canvas::event::Status::Captured, None);
                    }

                    // 2. Ручка вращения фото
                    if let Some(rot_item) = self.hit_test_rotation_knob(screen_vec) {
                        let center_world = rot_item.center();
                        let vec = world_pt - center_world;
                        let ptr_deg = vec.y.atan2(vec.x).to_degrees();
                        state.drag = DragState::Rotating {
                            item_id: rot_item.id,
                            center_world,
                            start_pointer_angle_deg: ptr_deg,
                            initial_item_deg: rot_item.rotation_deg,
                            last_raw_deg: rot_item.rotation_deg,
                            snapshot_recorded: false,
                        };
                        return (canvas::event::Status::Captured, None);
                    }

                    // 2Б. Угловые маркеры ресайза выделенной группы (ведёт себя как 1 цельный файл)
                    if let Some((gid, g_min, g_max, corner)) =
                        self.hit_test_group_resize_handle(screen_vec)
                    {
                        let orig_size = (g_max - g_min).max(Vec2::splat(24.0));
                        let anchor_world = match corner {
                            ResizeCorner::TopLeft => g_max,
                            ResizeCorner::TopRight => Vec2::new(g_min.x, g_max.y),
                            ResizeCorner::BottomLeft => Vec2::new(g_max.x, g_min.y),
                            ResizeCorner::BottomRight => g_min,
                        };
                        state.drag = DragState::ResizingGroup {
                            group_id: gid,
                            start_screen: screen_vec,
                            corner,
                            anchor_world,
                            orig_min: g_min,
                            orig_size,
                            aspect: (orig_size.x / orig_size.y.max(1e-3)).clamp(0.05, 20.0),
                            snapshot_recorded: false,
                        };
                        return (canvas::event::Status::Captured, None);
                    }

                    // 3. Угловые маркеры ресайза фото
                    if let Some((item, corner)) = self.hit_test_resize_handle(screen_vec) {
                        let (min, max) = item.aabb();
                        let anchor_world = match corner {
                            ResizeCorner::TopLeft => max,
                            ResizeCorner::TopRight => Vec2::new(min.x, max.y),
                            ResizeCorner::BottomLeft => Vec2::new(max.x, min.y),
                            ResizeCorner::BottomRight => min,
                        };
                        state.drag = DragState::Resizing {
                            item_id: item.id,
                            start_screen: screen_vec,
                            corner,
                            anchor_world,
                            aspect: item.aspect_ratio(),
                            snapshot_recorded: false,
                        };
                        return (canvas::event::Status::Captured, None);
                    }

                    // 4. Если кликнули внутрь УЖЕ редактируемого стикера или текста — ставим каретку и запускаем выделение диапазона мышью!
                    let hit_ann = self.hit_test_annotation(world_pt);
                    if let (Some(ed), Some(ann)) = (self.editing_text, hit_ann) {
                        if ed.annotation_id == ann.id {
                            let now = Instant::now();
                            let target = ClickTarget::Annotation(ann.id);
                            if let Some((prev_time, prev_pos, prev_target)) = state.last_click.take()
                            {
                                let dist =
                                    Vec2::new(pos.x - prev_pos.x, pos.y - prev_pos.y).length();
                                if !shift
                                    && now.saturating_duration_since(prev_time) <= DOUBLE_CLICK_GAP
                                    && dist <= DOUBLE_CLICK_DIST
                                    && prev_target == target
                                {
                                    state.drag = DragState::Idle;
                                    return (
                                        canvas::event::Status::Captured,
                                        Some((self.map_msg)(
                                            CanvasWidgetEvent::SelectInPlaceWord {
                                                id: ann.id,
                                                world_pt,
                                            },
                                        )),
                                    );
                                }
                            }
                            state.last_click = Some((now, pos, target));
                            state.drag = DragState::SelectingText { ann_id: ann.id };
                            return (
                                canvas::event::Status::Captured,
                                Some((self.map_msg)(
                                    CanvasWidgetEvent::PositionInPlaceTextCaret {
                                        id: ann.id,
                                        world_pt,
                                        extend_selection: shift,
                                    },
                                )),
                            );
                        }
                    }

                    let hit_img = self.hit_test_item(world_pt);
                    let click_target = if let Some(ann) = hit_ann {
                        ClickTarget::Annotation(ann.id)
                    } else if let Some(img) = hit_img {
                        ClickTarget::Image(img.id)
                    } else {
                        ClickTarget::Empty
                    };

                    // 5. Двойной клик: по стикеру/тексту — In-Place ввод текста; по фото — фокус; по фону — вписать всё
                    let now = Instant::now();
                    if let Some((prev_time, prev_pos, prev_target)) = state.last_click.take() {
                        let dist = Vec2::new(pos.x - prev_pos.x, pos.y - prev_pos.y).length();
                        if now.saturating_duration_since(prev_time) <= DOUBLE_CLICK_GAP
                            && dist <= DOUBLE_CLICK_DIST
                            && prev_target == click_target
                        {
                            state.drag = DragState::Idle;
                            match click_target {
                                ClickTarget::Annotation(aid) => {
                                    if self
                                        .annotations
                                        .iter()
                                        .any(|a| a.id == aid && a.editable_text().is_some())
                                    {
                                        return (
                                            canvas::event::Status::Captured,
                                            Some((self.map_msg)(
                                                CanvasWidgetEvent::OpenAnnotationTextEditor(aid),
                                            )),
                                        );
                                    }
                                }
                                ClickTarget::Image(iid) => {
                                    return (
                                        canvas::event::Status::Captured,
                                        Some((self.map_msg)(CanvasWidgetEvent::DoubleClickItem(
                                            iid,
                                        ))),
                                    );
                                }
                                ClickTarget::Empty => {
                                    return (
                                        canvas::event::Status::Captured,
                                        Some((self.map_msg)(CanvasWidgetEvent::DoubleClickEmpty)),
                                    );
                                }
                            }
                        }
                    }
                    state.last_click = Some((now, pos, click_target));

                    // 6. Клик по пометке или фото -> выделение + подготовка к перетаскиванию
                    match click_target {
                        ClickTarget::Annotation(aid) => {
                            state.drag = DragState::MovingItems {
                                start_screen: screen_vec,
                                start_world: world_pt,
                                snapshot_recorded: false,
                            };
                            if !self.selected_annotations.contains(&aid) || shift {
                                return (
                                    canvas::event::Status::Captured,
                                    Some((self.map_msg)(CanvasWidgetEvent::SelectAnnotation {
                                        id: aid,
                                        additive: shift,
                                    })),
                                );
                            }
                            (canvas::event::Status::Captured, None)
                        }

                        ClickTarget::Image(iid) => {
                            state.drag = DragState::MovingItems {
                                start_screen: screen_vec,
                                start_world: world_pt,
                                snapshot_recorded: false,
                            };
                            if !self.selected.contains(&iid) || shift {
                                return (
                                    canvas::event::Status::Captured,
                                    Some((self.map_msg)(CanvasWidgetEvent::SelectSingle {
                                        id: iid,
                                        additive: shift,
                                    })),
                                );
                            }
                            (canvas::event::Status::Captured, None)
                        }

                        ClickTarget::Empty => {
                            state.drag = DragState::Marquee {
                                start_world: world_pt,
                                current_world: world_pt,
                                additive: shift,
                            };
                            let clear_msg = if shift {
                                None
                            } else {
                                Some((self.map_msg)(CanvasWidgetEvent::ClearSelection))
                            };
                            (canvas::event::Status::Captured, clear_msg)
                        }
                    }
                }

                mouse::Event::CursorMoved { .. } => {
                    let Some(pos) = cursor.position_in(bounds) else {
                        if (state.last_reported_size - vp_size).length_squared() > 1.0 {
                            state.last_reported_size = vp_size;
                            return (
                                canvas::event::Status::Ignored,
                                Some((self.map_msg)(CanvasWidgetEvent::SyncViewport(vp_size))),
                            );
                        }
                        return (canvas::event::Status::Ignored, None);
                    };

                    if self.toolbar_drag_spawn.is_some() {
                        if let Some(orig) = state.toolbar_drag_origin {
                            let d = Vec2::new(pos.x - orig.x, pos.y - orig.y).length();
                            state.toolbar_drag_travel_px = state.toolbar_drag_travel_px.max(d);
                        } else {
                            state.toolbar_drag_origin = Some(pos);
                        }
                    }

                    let screen_vec = Vec2::new(pos.x, pos.y);

                    match &mut state.drag {
                        DragState::Idle => {
                            if (state.last_reported_size - vp_size).length_squared() > 1.0 {
                                state.last_reported_size = vp_size;
                                return (
                                    canvas::event::Status::Ignored,
                                    Some((self.map_msg)(CanvasWidgetEvent::SyncViewport(vp_size))),
                                );
                            }
                            (canvas::event::Status::Ignored, None)
                        }

                        DragState::Panning { last_screen } => {
                            let delta = Vec2::new(pos.x - last_screen.x, pos.y - last_screen.y);
                            *last_screen = pos;
                            if delta.length_squared() < 0.01 {
                                return (canvas::event::Status::Captured, None);
                            }
                            let msg = (self.map_msg)(CanvasWidgetEvent::Pan {
                                delta_screen: delta,
                                viewport_size: vp_size,
                            });
                            (canvas::event::Status::Captured, Some(msg))
                        }

                        DragState::RightPressOrPan {
                            start_screen,
                            last_screen,
                            dragged,
                        } => {
                            if !*dragged {
                                let start_v = Vec2::new(start_screen.x, start_screen.y);
                                let curr_v = Vec2::new(pos.x, pos.y);
                                if !is_right_drag_exceeded(start_v, curr_v) {
                                    return (canvas::event::Status::Captured, None);
                                }
                                *dragged = true;
                                *last_screen = pos;
                                let msg = (self.map_msg)(CanvasWidgetEvent::Pan {
                                    delta_screen: curr_v - start_v,
                                    viewport_size: vp_size,
                                });
                                return (canvas::event::Status::Captured, Some(msg));
                            }
                            let delta = Vec2::new(pos.x - last_screen.x, pos.y - last_screen.y);
                            *last_screen = pos;
                            if delta.length_squared() < 0.01 {
                                return (canvas::event::Status::Captured, None);
                            }
                            let msg = (self.map_msg)(CanvasWidgetEvent::Pan {
                                delta_screen: delta,
                                viewport_size: vp_size,
                            });
                            (canvas::event::Status::Captured, Some(msg))
                        }

                        DragState::MovingItems {
                            start_screen,
                            start_world,
                            snapshot_recorded,
                        } => {
                            if !*snapshot_recorded
                                && (screen_vec - *start_screen).length_squared() < 3.0
                            {
                                return (canvas::event::Status::Captured, None);
                            }
                            let record_now = !*snapshot_recorded;
                            *snapshot_recorded = true;
                            let curr_world = self.camera.screen_to_world(screen_vec);
                            let total_delta = curr_world - *start_world;
                            let msg = (self.map_msg)(CanvasWidgetEvent::UpdateMoveDrag {
                                total_world_delta: total_delta,
                                alt_bypass_snap: state.modifiers.alt(),
                                record_snapshot: record_now,
                            });
                            (canvas::event::Status::Captured, Some(msg))
                        }

                        DragState::Resizing {
                            item_id,
                            start_screen,
                            corner,
                            anchor_world,
                            aspect,
                            snapshot_recorded,
                        } => {
                            if !*snapshot_recorded
                                && (screen_vec - *start_screen).length_squared() < 2.25
                            {
                                return (canvas::event::Status::Captured, None);
                            }
                            let record_now = !*snapshot_recorded;
                            *snapshot_recorded = true;

                            let curr_world = self.camera.screen_to_world(screen_vec);
                            let raw_span =
                                (curr_world - *anchor_world).abs().max(Vec2::splat(24.0));
                            let new_w = raw_span.x.max(raw_span.y * *aspect).max(24.0);
                            let new_h = (new_w / (*aspect).max(1e-3)).max(24.0);
                            let new_size = Vec2::new(new_w, new_h);

                            let new_pos = match corner {
                                ResizeCorner::TopLeft => *anchor_world - new_size,
                                ResizeCorner::TopRight => {
                                    Vec2::new(anchor_world.x, anchor_world.y - new_size.y)
                                }
                                ResizeCorner::BottomLeft => {
                                    Vec2::new(anchor_world.x - new_size.x, anchor_world.y)
                                }
                                ResizeCorner::BottomRight => *anchor_world,
                            };

                            let msg = (self.map_msg)(CanvasWidgetEvent::ResizeItem {
                                id: *item_id,
                                new_pos,
                                new_size,
                                record_snapshot: record_now,
                            });
                            (canvas::event::Status::Captured, Some(msg))
                        }

                        DragState::ResizingGroup {
                            group_id,
                            start_screen,
                            corner,
                            anchor_world,
                            orig_min,
                            orig_size,
                            aspect,
                            snapshot_recorded,
                        } => {
                            if !*snapshot_recorded
                                && (screen_vec - *start_screen).length_squared() < 2.25
                            {
                                return (canvas::event::Status::Captured, None);
                            }
                            let record_now = !*snapshot_recorded;
                            *snapshot_recorded = true;

                            let curr_world = self.camera.screen_to_world(screen_vec);
                            let raw_span =
                                (curr_world - *anchor_world).abs().max(Vec2::splat(32.0));
                            let new_w = raw_span.x.max(raw_span.y * *aspect).max(32.0);
                            let new_h = (new_w / (*aspect).max(1e-3)).max(32.0);
                            let new_size = Vec2::new(new_w, new_h);

                            let new_min = match corner {
                                ResizeCorner::TopLeft => *anchor_world - new_size,
                                ResizeCorner::TopRight => {
                                    Vec2::new(anchor_world.x, anchor_world.y - new_size.y)
                                }
                                ResizeCorner::BottomLeft => {
                                    Vec2::new(anchor_world.x - new_size.x, anchor_world.y)
                                }
                                ResizeCorner::BottomRight => *anchor_world,
                            };

                            let msg = (self.map_msg)(CanvasWidgetEvent::ResizeGroup {
                                group_id: *group_id,
                                old_min: *orig_min,
                                old_size: *orig_size,
                                new_min,
                                new_size,
                                record_snapshot: record_now,
                            });
                            (canvas::event::Status::Captured, Some(msg))
                        }

                        DragState::ResizingAnnotation {
                            ann_id,
                            start_screen,
                            origin_world,
                            snapshot_recorded,
                        } => {
                            if !*snapshot_recorded
                                && (screen_vec - *start_screen).length_squared() < 2.25
                            {
                                return (canvas::event::Status::Captured, None);
                            }
                            let record_now = !*snapshot_recorded;
                            *snapshot_recorded = true;

                            let curr_world = self.camera.screen_to_world(screen_vec);
                            let span = (curr_world - *origin_world).max(Vec2::splat(20.0));
                            let msg = (self.map_msg)(CanvasWidgetEvent::ResizeAnnotation {
                                id: *ann_id,
                                new_size: span,
                                scale_font: state.modifiers.shift(),
                                record_snapshot: record_now,
                            });
                            (canvas::event::Status::Captured, Some(msg))
                        }

                        DragState::Rotating {
                            item_id,
                            center_world,
                            start_pointer_angle_deg,
                            initial_item_deg,
                            last_raw_deg,
                            snapshot_recorded,
                        } => {
                            let curr_world = self.camera.screen_to_world(screen_vec);
                            let vec = curr_world - *center_world;
                            if vec.length_squared() < 4.0 {
                                return (canvas::event::Status::Captured, None);
                            }
                            let ptr_deg = vec.y.atan2(vec.x).to_degrees();
                            let delta_deg = ptr_deg - *start_pointer_angle_deg;
                            if !*snapshot_recorded && delta_deg.abs() < 0.25 {
                                return (canvas::event::Status::Captured, None);
                            }
                            let record_now = !*snapshot_recorded;
                            *snapshot_recorded = true;

                            let target_deg = *initial_item_deg + delta_deg;
                            *last_raw_deg = target_deg;

                            let msg = (self.map_msg)(CanvasWidgetEvent::RotateItemInteractive {
                                id: *item_id,
                                angle_deg: target_deg,
                                snap_45: state.modifiers.shift(),
                                fast_drag: true,
                                record_snapshot: record_now,
                            });
                            (canvas::event::Status::Captured, Some(msg))
                        }

                        DragState::Cropping {
                            item_id,
                            start_screen,
                            handle,
                            uncropped_origin,
                            uncropped_size,
                            initial_crop_uv,
                            last_crop_uv,
                            snapshot_recorded,
                        } => {
                            if !*snapshot_recorded
                                && (screen_vec - *start_screen).length_squared() < 2.25
                            {
                                return (canvas::event::Status::Captured, None);
                            }
                            let record_now = !*snapshot_recorded;
                            *snapshot_recorded = true;

                            let curr_world = self.camera.screen_to_world(screen_vec);
                            let rel =
                                (curr_world - *uncropped_origin) / uncropped_size.max(Vec2::ONE);

                            let mut c = *initial_crop_uv;
                            match handle {
                                CropHandle::Left => {
                                    c[0] = rel.x.clamp(0.0, c[2] - MIN_CROP_SPAN_UV);
                                }
                                CropHandle::Right => {
                                    c[2] = rel.x.clamp(c[0] + MIN_CROP_SPAN_UV, 1.0);
                                }
                                CropHandle::Top => {
                                    c[1] = rel.y.clamp(0.0, c[3] - MIN_CROP_SPAN_UV);
                                }
                                CropHandle::Bottom => {
                                    c[3] = rel.y.clamp(c[1] + MIN_CROP_SPAN_UV, 1.0);
                                }
                                CropHandle::TopLeft => {
                                    c[0] = rel.x.clamp(0.0, c[2] - MIN_CROP_SPAN_UV);
                                    c[1] = rel.y.clamp(0.0, c[3] - MIN_CROP_SPAN_UV);
                                }
                                CropHandle::TopRight => {
                                    c[2] = rel.x.clamp(c[0] + MIN_CROP_SPAN_UV, 1.0);
                                    c[1] = rel.y.clamp(0.0, c[3] - MIN_CROP_SPAN_UV);
                                }
                                CropHandle::BottomRight => {
                                    c[2] = rel.x.clamp(c[0] + MIN_CROP_SPAN_UV, 1.0);
                                    c[3] = rel.y.clamp(c[1] + MIN_CROP_SPAN_UV, 1.0);
                                }
                                CropHandle::BottomLeft => {
                                    c[0] = rel.x.clamp(0.0, c[2] - MIN_CROP_SPAN_UV);
                                    c[3] = rel.y.clamp(c[1] + MIN_CROP_SPAN_UV, 1.0);
                                }
                            }
                            *last_crop_uv = c;

                            let msg = (self.map_msg)(CanvasWidgetEvent::UpdateInteractiveCrop {
                                id: *item_id,
                                new_crop_uv: c,
                                uncropped_origin: *uncropped_origin,
                                fast_drag: true,
                                record_snapshot: record_now,
                            });
                            (canvas::event::Status::Captured, Some(msg))
                        }

                        DragState::DrawingArrow {
                            start,
                            current_world,
                            hover_target,
                        } => {
                            let mut target_pt = self.camera.screen_to_world(screen_vec);
                            let hovered =
                                find_attach_target_at(target_pt, self.items, self.annotations, None)
                                    .map(|(t, _)| t)
                                    .filter(|t| {
                                        !matches!(*start, ArrowEndpoint::Attached { target, .. } if target == *t)
                                    });

                            if hovered.is_none() && state.modifiers.shift() {
                                let origin_pt = match *start {
                                    ArrowEndpoint::Free(p) => p,
                                    ArrowEndpoint::Attached { fallback, .. } => fallback,
                                };
                                let diff = target_pt - origin_pt;
                                let len = diff.length();
                                if len > 2.0 {
                                    let snapped_deg =
                                        snap_angle_degrees(diff.y.atan2(diff.x).to_degrees(), 45.0);
                                    let rad = snapped_deg.to_radians();
                                    target_pt = origin_pt + Vec2::new(rad.cos(), rad.sin()) * len;
                                }
                            }

                            *current_world = target_pt;
                            *hover_target = hovered;
                            let preview = DraftCanvasPreview::Arrow {
                                start: *start,
                                current_world: target_pt,
                                hover_target: hovered,
                            };
                            (
                                canvas::event::Status::Captured,
                                Some((self.map_msg)(CanvasWidgetEvent::UpdateDraftPreview(Some(
                                    preview,
                                )))),
                            )
                        }

                        DragState::DrawingShape {
                            kind,
                            start_world,
                            current_world,
                        } => {
                            let mut pt = self.camera.screen_to_world(screen_vec);
                            if state.modifiers.shift() {
                                let diff = pt - *start_world;
                                let side = diff.x.abs().max(diff.y.abs());
                                pt = *start_world
                                    + Vec2::new(side * diff.x.signum(), side * diff.y.signum());
                            }
                            *current_world = pt;
                            let preview = DraftCanvasPreview::Shape {
                                kind: *kind,
                                start_world: *start_world,
                                current_world: pt,
                            };
                            (
                                canvas::event::Status::Captured,
                                Some((self.map_msg)(CanvasWidgetEvent::UpdateDraftPreview(Some(
                                    preview,
                                )))),
                            )
                        }

                        DragState::DrawingFreehand { points } => {
                            let pt = self.camera.screen_to_world(screen_vec);
                            let min_step = 1.8 / self.camera.zoom.max(0.05);
                            if points
                                .last()
                                .map_or(true, |last| (*last - pt).length() >= min_step)
                            {
                                points.push(pt);
                            }
                            let preview = DraftCanvasPreview::Freehand {
                                points: points.clone(),
                            };
                            (
                                canvas::event::Status::Captured,
                                Some((self.map_msg)(CanvasWidgetEvent::UpdateDraftPreview(Some(
                                    preview,
                                )))),
                            )
                        }

                        DragState::Erasing { last_world } => {
                            let pt = self.camera.screen_to_world(screen_vec);
                            if (pt - *last_world).length() * self.camera.zoom < 3.0 {
                                return (canvas::event::Status::Captured, None);
                            }
                            *last_world = pt;
                            let radius_world = 14.0 / self.camera.zoom.max(0.05);
                            (
                                canvas::event::Status::Captured,
                                Some((self.map_msg)(CanvasWidgetEvent::EraseAnnotationsAt {
                                    world_pt: pt,
                                    radius_world,
                                    is_stroke_start: false,
                                })),
                            )
                        }

                        DragState::SelectingText { ann_id } => {
                            let world_pt = self.camera.screen_to_world(screen_vec);
                            let msg = (self.map_msg)(CanvasWidgetEvent::PositionInPlaceTextCaret {
                                id: *ann_id,
                                world_pt,
                                extend_selection: true,
                            });
                            (canvas::event::Status::Captured, Some(msg))
                        }

                        DragState::Marquee {
                            start_world,
                            current_world,
                            additive,
                        } => {
                            *current_world = self.camera.screen_to_world(screen_vec);
                            let world_min = start_world.min(*current_world);
                            let world_max = start_world.max(*current_world);
                            let msg = (self.map_msg)(CanvasWidgetEvent::MarqueeSelect {
                                world_min,
                                world_max,
                                additive: *additive,
                            });
                            (canvas::event::Status::Captured, Some(msg))
                        }
                    }
                }

                mouse::Event::ButtonReleased(
                    mouse::Button::Left | mouse::Button::Middle | mouse::Button::Right,
                ) => {
                    // Завершение Miro Drag & Drop нового стикера или текста прямо с панели инструментов на холст!
                    if matches!(state.drag, DragState::Idle) {
                        if let Some(spawn_kind) = self.toolbar_drag_spawn {
                            let travel = state.toolbar_drag_travel_px;
                            state.toolbar_drag_origin = None;
                            state.toolbar_drag_travel_px = 0.0;

                            if let Some(pos) = cursor.position_in(bounds) {
                                let left_toolbar_zone = pos.y < (bounds.height - 108.0).max(40.0);
                                if left_toolbar_zone || travel >= 22.0 {
                                    let world_pt =
                                        self.camera.screen_to_world(Vec2::new(pos.x, pos.y));
                                    let ev = match spawn_kind {
                                        ToolbarSpawnKind::StickyNote => {
                                            CanvasWidgetEvent::PlaceStickyAt(world_pt)
                                        }
                                        ToolbarSpawnKind::PlainText => {
                                            CanvasWidgetEvent::PlaceTextAt(world_pt)
                                        }
                                    };
                                    return (
                                        canvas::event::Status::Captured,
                                        Some((self.map_msg)(ev)),
                                    );
                                }
                            }
                            // Если это был просто одиночный клик по кнопке тулбара без вытаскивания на доску —
                            // сбрасываем флаг драга, оставляя инструмент активным для следующего клика на холсте.
                            return (
                                canvas::event::Status::Ignored,
                                Some((self.map_msg)(CanvasWidgetEvent::CancelToolbarSpawnDrag)),
                            );
                        }
                    }

                    let prev_drag = std::mem::replace(&mut state.drag, DragState::Idle);
                    match prev_drag {
                        DragState::Idle => (canvas::event::Status::Ignored, None),
                        DragState::SelectingText { .. } => {
                            (canvas::event::Status::Captured, None)
                        }

                        DragState::RightPressOrPan {
                            start_screen,
                            dragged,
                            ..
                        } => {
                            if !dragged {
                                let scr = Vec2::new(start_screen.x, start_screen.y);
                                let world_pt = self.camera.screen_to_world(scr);
                                return (
                                    canvas::event::Status::Captured,
                                    Some((self.map_msg)(CanvasWidgetEvent::RightClickContext {
                                        screen_pos: scr,
                                        world_pt,
                                        viewport_size: vp_size,
                                    })),
                                );
                            }
                            (
                                canvas::event::Status::Captured,
                                Some((self.map_msg)(CanvasWidgetEvent::EndInteractiveDrag)),
                            )
                        }

                        DragState::Rotating {
                            item_id,
                            last_raw_deg,
                            snapshot_recorded: true,
                            ..
                        } => {
                            let msg = (self.map_msg)(CanvasWidgetEvent::RotateItemInteractive {
                                id: item_id,
                                angle_deg: last_raw_deg,
                                snap_45: state.modifiers.shift(),
                                fast_drag: false,
                                record_snapshot: false,
                            });
                            (canvas::event::Status::Captured, Some(msg))
                        }

                        DragState::Cropping {
                            item_id,
                            last_crop_uv,
                            uncropped_origin,
                            snapshot_recorded: true,
                            ..
                        } => {
                            let msg = (self.map_msg)(CanvasWidgetEvent::UpdateInteractiveCrop {
                                id: item_id,
                                new_crop_uv: last_crop_uv,
                                uncropped_origin,
                                fast_drag: false,
                                record_snapshot: false,
                            });
                            (canvas::event::Status::Captured, Some(msg))
                        }

                        DragState::DrawingArrow {
                            start,
                            current_world,
                            hover_target,
                        } => {
                            let end = if let Some(target) = hover_target {
                                ArrowEndpoint::Attached {
                                    target,
                                    fallback: current_world,
                                }
                            } else {
                                ArrowEndpoint::Free(current_world)
                            };
                            let (p0, p1) =
                                resolve_arrow_segment(&start, &end, self.items, self.annotations);
                            if (p1 - p0).length() * self.camera.zoom < 8.0 {
                                return (
                                    canvas::event::Status::Captured,
                                    Some((self.map_msg)(CanvasWidgetEvent::UpdateDraftPreview(
                                        None,
                                    ))),
                                );
                            }
                            (
                                canvas::event::Status::Captured,
                                Some((self.map_msg)(CanvasWidgetEvent::CreateSmartArrow {
                                    start,
                                    end,
                                })),
                            )
                        }

                        DragState::DrawingShape {
                            kind,
                            start_world,
                            current_world,
                        } => {
                            let min_w = start_world.min(current_world);
                            let mut size_w = (start_world - current_world).abs();
                            if (size_w.x * self.camera.zoom) < 10.0
                                && (size_w.y * self.camera.zoom) < 10.0
                            {
                                size_w = Vec2::new(160.0, 110.0);
                            }
                            (
                                canvas::event::Status::Captured,
                                Some((self.map_msg)(CanvasWidgetEvent::CreateShape {
                                    kind,
                                    position: min_w,
                                    size: size_w,
                                })),
                            )
                        }

                        DragState::DrawingFreehand { points } => {
                            if points.len() < 2 {
                                return (
                                    canvas::event::Status::Captured,
                                    Some((self.map_msg)(CanvasWidgetEvent::UpdateDraftPreview(
                                        None,
                                    ))),
                                );
                            }
                            (
                                canvas::event::Status::Captured,
                                Some((self.map_msg)(CanvasWidgetEvent::CreateFreehandStroke {
                                    points,
                                })),
                            )
                        }

                        _ => (
                            canvas::event::Status::Captured,
                            Some((self.map_msg)(CanvasWidgetEvent::EndInteractiveDrag)),
                        ),
                    }
                }

                _ => (canvas::event::Status::Ignored, None),
            },

            _ => (canvas::event::Status::Ignored, None),
        }
    }

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let is_light = crate::ui::theme::is_light_theme(theme);

        // 1. Точечная сетка ориентира
        draw_subtle_dot_grid(&mut frame, bounds.size(), self.camera, is_light);

        // 2. Быстрый Frustum Culling через пространственный индекс `rstar` (`OverviewTileCache`)
        let (vis_min, vis_max) = self.camera.visible_world_bounds();
        let visible_count = self
            .tile_cache
            .count_visible_items(self.items, vis_min, vis_max);

        // 2А. ОБЗОРНЫЙ ТАЙЛОВЫЙ РЕЖИМ (`visible_count > 180`, например «Вписать» на 7 789+ фото):
        // вместо тысяч отдельных текстур и лимитного «кружка» рисуем всего 8–16 тайлов `512×512`
        // (Mip-подложка + точные тайлы), благодаря чему вся доска целиком плавно проявляется на 60+ FPS!
        if visible_count > OVERVIEW_TILE_VISIBLE_THRESHOLD {
            let plan = self
                .tile_cache
                .build_render_plan(vis_min, vis_max, self.camera.zoom);

            // Пока свежие обзорные тайлы ещё пекутся (0..100 мс), под незакрытыми клетками
            // показываем мгновенные цветные/серые плашки строго актуальных позиций (0 байт GPU-атласа),
            // не рисуя их под уже готовыми прозрачными тайлами `exact_tiles`.
            if plan.has_uncovered_regions {
                let min_flat_side = if visible_count > MAX_FLAT_TILES_PER_FRAME {
                    2.5
                } else {
                    1.0
                };
                let mut flat_drawn = 0usize;
                for item in self.items {
                    if flat_drawn >= MAX_FLAT_TILES_PER_FRAME {
                        break;
                    }
                    if !item.intersects_rect(vis_min, vis_max)
                        || !plan.contains_uncovered_point(item.center())
                    {
                        continue;
                    }
                    let screen_rect = self.camera.world_rect_to_screen(item.position, item.size);
                    if screen_rect.width < min_flat_side || screen_rect.height < min_flat_side {
                        continue;
                    }
                    let tile = Path::rectangle(
                        Point::new(screen_rect.x, screen_rect.y),
                        Size::new(screen_rect.width, screen_rect.height),
                    );
                    frame.fill(&tile, item.placeholder_color(is_light));
                    flat_drawn += 1;
                }
            }

            // Слой 1: Mip-подложка с родительского уровня масштаба (убирает дыры и мигания при резком зуме)
            for mip in &plan.mip_fallbacks {
                let rect = self
                    .camera
                    .world_rect_to_screen(mip.world_origin, Vec2::splat(mip.world_size));
                if rect.width >= 1.0 && rect.height >= 1.0 {
                    frame.draw_image(
                        rect,
                        canvas::Image::new(mip.handle.clone()).filter_method(FilterMethod::Linear),
                    );
                }
            }

            // Слой 2: точные обзорные тайлы `512×512` текущего уровня масштаба
            for tile in &plan.exact_tiles {
                let rect = self
                    .camera
                    .world_rect_to_screen(tile.world_origin, Vec2::splat(tile.world_size));
                if rect.width >= 1.0 && rect.height >= 1.0 {
                    frame.draw_image(
                        rect,
                        canvas::Image::new(tile.handle.clone()).filter_method(FilterMethod::Linear),
                    );
                }
            }

            // Если поверх обзора активна обрезка конкретной карточки — рисуем её индивидуально
            if let Some(crop_id) = self.active_crop_id {
                if let Some(item) = self.items.iter().find(|it| it.id == crop_id) {
                    let uncropped_origin = item.uncropped_world_origin();
                    let full_rect = self
                        .camera
                        .world_rect_to_screen(uncropped_origin, item.uncropped_size);
                    if full_rect.width >= 2.0 && full_rect.height >= 2.0 {
                        let ref_handle = item.uncropped_reference_handle();
                        frame.draw_image(
                            full_rect,
                            canvas::Image::new(ref_handle.clone())
                                .filter_method(FilterMethod::Linear),
                        );
                    }
                }
            }

            return vec![frame.into_geometry()];
        }

        // 2Б. РАБОЧИЙ РЕЖИМ ВБЛИЗИ (`visible_count <= 180`): индивидуальные чёткие текстуры `64 -> 256 -> 1024 -> 1:1`
        let visible_indices = self
            .tile_cache
            .query_indices_in_rect(self.items, vis_min, vis_max);
        let mut visible_items: Vec<&CanvasItem> = Vec::with_capacity(visible_indices.len() + 1);
        let mut has_active_crop = false;
        for idx in visible_indices {
            let item = &self.items[idx];
            if Some(item.id) == self.active_crop_id {
                has_active_crop = true;
            }
            visible_items.push(item);
        }
        if !has_active_crop {
            if let Some(crop_id) = self.active_crop_id {
                if let Some(item) = self.items.iter().find(|it| it.id == crop_id) {
                    visible_items.push(item);
                }
            }
        }
        if visible_items.windows(2).any(|w| w[0].z_index > w[1].z_index) {
            visible_items.sort_by_key(|item| item.z_index);
        }

        // Запасной предохранитель на число текстур за кадр (на случай сверхплотного стека)
        let textured_ids: Option<HashSet<CanvasItemId>> =
            if visible_items.len() > MAX_GPU_TEXTURES_PER_FRAME {
                Some(
                    visible_items
                        .iter()
                        .take(MAX_GPU_TEXTURES_PER_FRAME)
                        .map(|it| it.id)
                        .collect(),
                )
            } else {
                None
            };

        let draw_card_backdrops = visible_items.len() <= MAX_GPU_TEXTURES_PER_FRAME;
        let min_flat_side = 1.0f32;
        let mut flat_drawn = 0usize;

        // 3. Отрисовка индивидуальных карточек по 5-ступенчатой лестнице PureRef
        for item in &visible_items {
            if Some(item.id) == self.active_crop_id {
                let uncropped_origin = item.uncropped_world_origin();
                let full_rect = self
                    .camera
                    .world_rect_to_screen(uncropped_origin, item.uncropped_size);
                if full_rect.width >= 2.0 && full_rect.height >= 2.0 {
                    let ref_handle = item.uncropped_reference_handle();
                    frame.draw_image(
                        full_rect,
                        canvas::Image::new(ref_handle.clone()).filter_method(FilterMethod::Linear),
                    );
                }
                continue;
            }

            let screen_rect = self.camera.world_rect_to_screen(item.position, item.size);
            let max_side = screen_rect.width.max(screen_rect.height);
            if screen_rect.width < min_flat_side || screen_rect.height < min_flat_side {
                continue;
            }

            let is_placeholder = item.lod.is_placeholder && item.thumb_256.is_none();
            let allow_texture = !is_placeholder
                && max_side >= MIN_TEXTURE_SCREEN_SIDE_PX
                && textured_ids
                    .as_ref()
                    .map_or(true, |set| set.contains(&item.id));

            if !allow_texture {
                if flat_drawn < MAX_FLAT_TILES_PER_FRAME {
                    let tile = Path::rectangle(
                        Point::new(screen_rect.x, screen_rect.y),
                        Size::new(screen_rect.width, screen_rect.height),
                    );
                    frame.fill(&tile, item.placeholder_color(is_light));
                    if is_placeholder && max_side >= 28.0 {
                        let outline = if is_light {
                            Color::from_rgba(0.0, 0.0, 0.0, 0.12)
                        } else {
                            Color::from_rgba(1.0, 1.0, 1.0, 0.10)
                        };
                        frame.stroke(&tile, Stroke::default().with_color(outline).with_width(1.0));
                    }
                    flat_drawn += 1;
                }
                continue;
            }

            let is_oblique_rot = (item.rotation_deg % 90.0).abs() > 0.1;
            if draw_card_backdrops
                && !is_oblique_rot
                && screen_rect.width >= 20.0
                && screen_rect.height >= 20.0
            {
                let card_bg = Path::rectangle(
                    Point::new(screen_rect.x, screen_rect.y),
                    Size::new(screen_rect.width, screen_rect.height),
                );
                frame.fill(&card_bg, Color::from_rgba8(0x20, 0x20, 0x25, 0.72));
            }

            let (handle, _) = item.select_best_handle(self.camera.zoom);
            let filter = if item.prefers_nearest_filter(self.camera.zoom) {
                FilterMethod::Nearest
            } else {
                FilterMethod::Linear
            };

            frame.draw_image(
                screen_rect,
                canvas::Image::new(handle.clone()).filter_method(filter),
            );
        }

        vec![frame.into_geometry()]
    }

    fn mouse_interaction(
        &self,
        state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if self.toolbar_drag_spawn.is_some() {
            return mouse::Interaction::Grabbing;
        }

        match state.drag {
            DragState::Panning { .. }
            | DragState::RightPressOrPan { dragged: true, .. }
            | DragState::MovingItems { .. }
            | DragState::Rotating { .. } => mouse::Interaction::Grabbing,
            DragState::RightPressOrPan { dragged: false, .. } => mouse::Interaction::Idle,
            DragState::SelectingText { .. } => mouse::Interaction::Text,
            DragState::Resizing { .. }
            | DragState::ResizingGroup { .. }
            | DragState::ResizingAnnotation { .. }
            | DragState::Cropping { .. } => mouse::Interaction::ResizingDiagonallyDown,
            DragState::DrawingArrow { .. }
            | DragState::DrawingShape { .. }
            | DragState::DrawingFreehand { .. }
            | DragState::Erasing { .. }
            | DragState::Marquee { .. } => mouse::Interaction::Crosshair,
            DragState::Idle => {
                let tool = self.effective_tool();
                if tool == AnnotationTool::Hand {
                    return mouse::Interaction::Grab;
                }
                if tool != AnnotationTool::Select {
                    return mouse::Interaction::Crosshair;
                }
                if let Some(pos) = cursor.position_in(bounds) {
                    let screen_vec = Vec2::new(pos.x, pos.y);
                    if let Some((_, ch)) = self.hit_test_crop_handle(screen_vec) {
                        return match ch {
                            CropHandle::Left | CropHandle::Right => {
                                mouse::Interaction::ResizingHorizontally
                            }
                            CropHandle::Top | CropHandle::Bottom => {
                                mouse::Interaction::ResizingVertically
                            }
                            _ => mouse::Interaction::ResizingDiagonallyDown,
                        };
                    }
                    if self.hit_test_annotation_resize_knob(screen_vec).is_some() {
                        return mouse::Interaction::ResizingDiagonallyDown;
                    }
                    if self.hit_test_rotation_knob(screen_vec).is_some() {
                        return mouse::Interaction::Grab;
                    }
                    if self.hit_test_group_resize_handle(screen_vec).is_some()
                        || self.hit_test_resize_handle(screen_vec).is_some()
                    {
                        return mouse::Interaction::ResizingDiagonallyDown;
                    }
                    let world_pt = self.camera.screen_to_world(screen_vec);
                    if let Some(ed) = self.editing_text {
                        if self
                            .hit_test_annotation(world_pt)
                            .map_or(false, |a| a.id == ed.annotation_id)
                        {
                            return mouse::Interaction::Text;
                        }
                    }
                    if self.hit_test_annotation(world_pt).is_some()
                        || self.hit_test_item(world_pt).is_some()
                    {
                        return mouse::Interaction::Pointer;
                    }
                }
                mouse::Interaction::Idle
            }
        }
    }
}

impl<'a, Message> canvas::Program<Message> for CanvasHudOverlayWidget<'a> {
    type State = ();

    fn update(
        &self,
        _state: &mut Self::State,
        _event: Event,
        _bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> (canvas::event::Status, Option<Message>) {
        (canvas::event::Status::Ignored, None)
    }

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let (vis_min, vis_max) = self.camera.visible_world_bounds();

        // 1. Бейджи временно отсутствующих на диске внешних файлов (.rfb LinkExternal)
        for item in self.items {
            if item.missing_source && item.intersects_rect(vis_min, vis_max) {
                let rect = self.camera.world_rect_to_screen(item.position, item.size);
                if rect.width >= 20.0 && rect.height >= 20.0 {
                    let warn_box = Path::rectangle(
                        Point::new(rect.x, rect.y),
                        Size::new(rect.width, rect.height),
                    );
                    frame.stroke(
                        &warn_box,
                        Stroke::default().with_color(COLOR_MISSING_WARN).with_width(2.0),
                    );
                    if rect.width >= 70.0 {
                        let badge_h = 22.0f32.min(rect.height);
                        let strip = Path::rectangle(
                            Point::new(rect.x, rect.y),
                            Size::new(rect.width, badge_h),
                        );
                        frame.fill(&strip, Color::from_rgba(0.12, 0.09, 0.03, 0.86));
                        frame.fill_text(Text {
                            content: format!("Нет файла: {}", item.source.display_name()),
                            position: Point::new(rect.x + 6.0, rect.y + 4.0),
                            color: COLOR_MISSING_WARN,
                            size: 11.0.into(),
                            ..Text::default()
                        });
                    }
                }
            }
        }

        // 2. Интерактивный HUD обрезки Crop (затемнение отсекаемых краёв, сетка третей, 8 ручек)
        if let Some(crop_id) = self.active_crop_id {
            if let Some(crop_item) = self.items.iter().find(|it| it.id == crop_id) {
                draw_interactive_crop_hud(&mut frame, crop_item, self.camera);
            }
        }

        // 3. Слой пометок Miro (стикеры с автовысотой, In-Place каретка ввода, стрелки, фигуры, маркер)
        let mut visible_anns: Vec<&AnnotationItem> = if self.annotations.is_empty() {
            Vec::new()
        } else {
            self.annotations
                .iter()
                .filter(|ann| ann.intersects_rect(vis_min, vis_max, self.items, self.annotations))
                .collect()
        };
        if visible_anns.windows(2).any(|w| w[0].z_index > w[1].z_index) {
            visible_anns.sort_by_key(|ann| ann.z_index);
        }

        for ann in &visible_anns {
            let is_sel = self.selected_annotations.contains(&ann.id);
            let active_ed = self
                .editing_text
                .filter(|ed| ed.annotation_id == ann.id);
            draw_annotation_item(
                &mut frame,
                ann,
                is_sel,
                active_ed,
                self.items,
                self.annotations,
                self.camera,
            );
        }

        // 4. Живой предпросмотр рисуемой стрелки / фигуры / маркера / рамки выделения Marquee
        if let Some(preview) = self.draft_preview {
            match preview {
                DraftCanvasPreview::Arrow {
                    start,
                    current_world,
                    hover_target,
                } => {
                    if let Some(target) = hover_target {
                        if let Some((tmin, tmax)) =
                            lookup_attach_target_aabb(*target, self.items, self.annotations)
                        {
                            let trect = self.camera.world_rect_to_screen(tmin, tmax - tmin);
                            let glow = Path::rectangle(
                                Point::new(trect.x - 3.0, trect.y - 3.0),
                                Size::new(trect.width + 6.0, trect.height + 6.0),
                            );
                            frame.stroke(
                                &glow,
                                Stroke::default()
                                    .with_color(COLOR_SNAP_SEAMLESS)
                                    .with_width(2.4),
                            );
                        }
                    }

                    let temp_end = match hover_target {
                        Some(t) => ArrowEndpoint::Attached {
                            target: *t,
                            fallback: *current_world,
                        },
                        None => ArrowEndpoint::Free(*current_world),
                    };
                    let (p0, p1) =
                        resolve_arrow_segment(start, &temp_end, self.items, self.annotations);
                    draw_arrow_primitive(
                        &mut frame,
                        self.camera.world_to_screen(p0),
                        self.camera.world_to_screen(p1),
                        self.active_color.stroke_color(0.95),
                        (self.active_thickness.world_px() * self.camera.zoom).clamp(1.5, 18.0),
                    );
                }

                DraftCanvasPreview::Shape {
                    kind,
                    start_world,
                    current_world,
                } => {
                    let min_w = start_world.min(*current_world);
                    let size_w = (*start_world - *current_world).abs();
                    draw_shape_primitive(
                        &mut frame,
                        *kind,
                        self.camera.world_rect_to_screen(min_w, size_w),
                        self.active_color,
                        (self.active_thickness.world_px() * self.camera.zoom).clamp(1.5, 18.0),
                    );
                }

                DraftCanvasPreview::Freehand { points } => {
                    draw_freehand_primitive(
                        &mut frame,
                        points,
                        self.camera,
                        self.active_color.stroke_color(0.95),
                        (self.active_thickness.world_px() * self.camera.zoom).clamp(1.5, 22.0),
                    );
                }

                DraftCanvasPreview::Marquee {
                    start_world,
                    current_world,
                } => {
                    let min_w = start_world.min(*current_world);
                    let size_w = (*start_world - *current_world).abs();
                    let rect = self.camera.world_rect_to_screen(min_w, size_w);
                    let box_path = Path::rectangle(
                        Point::new(rect.x, rect.y),
                        Size::new(rect.width, rect.height),
                    );
                    frame.fill(&box_path, Color::from_rgba(0.298, 0.545, 0.961, 0.14));
                    frame.stroke(
                        &box_path,
                        Stroke::default().with_color(ACCENT_PRIMARY).with_width(1.3),
                    );
                }
            }
        }

        // 5. Фантом стикера или подписи под курсором при перетаскивании с панели (Miro Drag & Drop)
        let ghost_kind = self.toolbar_drag_spawn.or_else(|| {
            if self.annotations_open {
                match self.active_tool {
                    AnnotationTool::StickyNote => Some(ToolbarSpawnKind::StickyNote),
                    AnnotationTool::PlainText => Some(ToolbarSpawnKind::PlainText),
                    _ => None,
                }
            } else {
                None
            }
        });
        if let (Some(kind), Some(pos)) = (ghost_kind, cursor.position_in(bounds)) {
            if self.toolbar_drag_spawn.is_some() || pos.y < (bounds.height - 108.0).max(40.0) {
                draw_toolbar_spawn_ghost(&mut frame, kind, pos, self.active_color, self.camera.zoom);
            }
        }

        // 5Б. Внешняя рамка активной группы, внутрь которой пользователь зашёл двойным кликом (логика Draw.io)
        if let Some(entered_gid) = self.entered_group_id {
            if let Some((g_min, g_max, count)) = compute_group_aabb(self.items, entered_gid) {
                let grect = self.camera.world_rect_to_screen(g_min, g_max - g_min);
                let pad = 6.0f32;
                let gx = (grect.x - pad).max(-4.0);
                let gy = (grect.y - pad).max(-4.0);
                let gx2 = (grect.x + grect.width + pad).min(bounds.width + 4.0);
                let gy2 = (grect.y + grect.height + pad).min(bounds.height + 4.0);
                if gx2 > gx + 4.0 && gy2 > gy + 4.0 {
                    let outer_path = Path::rectangle(
                        Point::new(gx, gy),
                        Size::new(gx2 - gx, gy2 - gy),
                    );
                    frame.fill(&outer_path, Color::from_rgba(0.55, 0.36, 0.96, 0.05));
                    frame.stroke(
                        &outer_path,
                        Stroke::default()
                            .with_color(Color::from_rgba(0.55, 0.36, 0.96, 0.85))
                            .with_width(1.8),
                    );
                    let badge_y = (gy - 22.0).max(4.0);
                    let badge_text = format!("Внутри группы ({}) · Esc — выйти", count);
                    let badge_w = (badge_text.chars().count() as f32 * 6.5 + 14.0).min(240.0);
                    let badge_rect = Path::rectangle(
                        Point::new(gx, badge_y),
                        Size::new(badge_w, 19.0),
                    );
                    frame.fill(&badge_rect, Color::from_rgba(0.24, 0.17, 0.42, 0.92));
                    frame.fill_text(Text {
                        content: badge_text,
                        position: Point::new(gx + 7.0, badge_y + 3.0),
                        color: Color::WHITE,
                        size: 11.0.into(),
                        ..Text::default()
                    });
                }
            }
        }

        // 6. Синие рамки выделения и угловые маркеры ресайза фотографий (СТРОГО ПОВЕРХ ВСЕХ ФОТО!)
        // - Если выделена ровно 1 целая группа (1 клик) — рисуем ЕДИНУЮ рамку с 4 угловыми точками и бейджем «Группа · N» (как 1 файл).
        // - При массовом выделении (`Ctrl+A` на > 150 фото) рисуем одну общую рамку как в PureRef.
        if self.active_crop_id.is_none() && !self.selected.is_empty() {
            if let Some((_gid, g_min, g_max, count)) = compute_single_selected_group_bounds(
                self.items,
                self.selected,
                self.selected_annotations,
                self.active_crop_id,
                self.entered_group_id,
            ) {
                let grect = self.camera.world_rect_to_screen(g_min, g_max - g_min);
                if grect.width >= 2.0 && grect.height >= 2.0 {
                    let group_box = Path::rectangle(
                        Point::new(grect.x, grect.y),
                        Size::new(grect.width, grect.height),
                    );
                    frame.fill(&group_box, Color::from_rgba(0.298, 0.545, 0.961, 0.06));
                    frame.stroke(
                        &group_box,
                        Stroke::default().with_color(ACCENT_PRIMARY).with_width(2.2),
                    );
                    if grect.width >= 24.0 && grect.height >= 24.0 {
                        let corners = [
                            Point::new(grect.x, grect.y),
                            Point::new(grect.x + grect.width, grect.y),
                            Point::new(grect.x, grect.y + grect.height),
                            Point::new(grect.x + grect.width, grect.y + grect.height),
                        ];
                        for c in corners {
                            draw_resize_dot(&mut frame, c);
                        }
                    }
                    let badge_y = (grect.y - 22.0).max(4.0);
                    let badge_text = format!("Группа · {} (2× клик — внутрь)", count);
                    let badge_w = (badge_text.chars().count() as f32 * 6.4 + 14.0).min(230.0);
                    let badge_rect = Path::rectangle(
                        Point::new(grect.x.max(4.0), badge_y),
                        Size::new(badge_w, 19.0),
                    );
                    frame.fill(&badge_rect, Color::from_rgba(0.10, 0.24, 0.48, 0.92));
                    frame.fill_text(Text {
                        content: badge_text,
                        position: Point::new(grect.x.max(4.0) + 7.0, badge_y + 3.0),
                        color: Color::WHITE,
                        size: 11.0.into(),
                        ..Text::default()
                    });
                }
            } else if self.selected.len() > MASS_SELECTION_GROUP_BOX_THRESHOLD {
                let mut g_min = Vec2::splat(f32::INFINITY);
                let mut g_max = Vec2::splat(f32::NEG_INFINITY);
                let mut any = false;
                for item in self.items {
                    if self.selected.contains(&item.id) {
                        let (imin, imax) = item.aabb();
                        g_min = g_min.min(imin);
                        g_max = g_max.max(imax);
                        any = true;
                    }
                }
                if any {
                    let group_rect = self.camera.world_rect_to_screen(g_min, g_max - g_min);
                    let gx = group_rect.x.max(-4.0);
                    let gy = group_rect.y.max(-4.0);
                    let gx2 = (group_rect.x + group_rect.width).min(bounds.width + 4.0);
                    let gy2 = (group_rect.y + group_rect.height).min(bounds.height + 4.0);
                    if gx2 > gx + 2.0 && gy2 > gy + 2.0 {
                        let box_path = Path::rectangle(
                            Point::new(gx, gy),
                            Size::new(gx2 - gx, gy2 - gy),
                        );
                        frame.fill(&box_path, Color::from_rgba(0.298, 0.545, 0.961, 0.08));
                        frame.stroke(
                            &box_path,
                            Stroke::default().with_color(ACCENT_PRIMARY).with_width(2.0),
                        );
                    }
                }
            } else {
                let show_corner_handles = self.selected.len() <= 16;
                for item in self.items {
                    if !self.selected.contains(&item.id) || !item.intersects_rect(vis_min, vis_max)
                    {
                        continue;
                    }
                    let screen_rect = self.camera.world_rect_to_screen(item.position, item.size);
                    if screen_rect.width < 1.0 || screen_rect.height < 1.0 {
                        continue;
                    }

                    let sel_border = Path::rectangle(
                        Point::new(screen_rect.x, screen_rect.y),
                        Size::new(screen_rect.width, screen_rect.height),
                    );
                    frame.stroke(
                        &sel_border,
                        Stroke::default().with_color(ACCENT_PRIMARY).with_width(2.0),
                    );

                    if show_corner_handles
                        && screen_rect.width >= 24.0
                        && screen_rect.height >= 24.0
                    {
                        let corners = [
                            Point::new(screen_rect.x, screen_rect.y),
                            Point::new(screen_rect.x + screen_rect.width, screen_rect.y),
                            Point::new(screen_rect.x, screen_rect.y + screen_rect.height),
                            Point::new(
                                screen_rect.x + screen_rect.width,
                                screen_rect.y + screen_rect.height,
                            ),
                        ];
                        for c in corners {
                            draw_resize_dot(&mut frame, c);
                        }
                    }
                }
            }

            // 7. Адаптивная ручка свободного вращения единственного выделенного фото (всегда поверх соседних карточек!)
            if self.selected.len() == 1 && self.selected_annotations.is_empty() {
                if let Some(&only_id) = self.selected.iter().next() {
                    if let Some(rot_item) = self.items.iter().find(|it| it.id == only_id) {
                        let rect = self
                            .camera
                            .world_rect_to_screen(rot_item.position, rot_item.size);
                        let (anchor_vec, knob_vec) = compute_rotation_knob_screen(rect);
                        let anchor_pt = Point::new(anchor_vec.x, anchor_vec.y);
                        let knob_pt = Point::new(knob_vec.x, knob_vec.y);

                        let stem = Path::line(anchor_pt, knob_pt);
                        frame.stroke(
                            &stem,
                            Stroke::default().with_color(ACCENT_PRIMARY).with_width(1.8),
                        );

                        let knob_circle = Path::circle(knob_pt, ROTATION_KNOB_RADIUS_PX);
                        frame.fill(&knob_circle, ACCENT_PRIMARY);
                        frame.stroke(
                            &knob_circle,
                            Stroke::default().with_color(Color::WHITE).with_width(2.0),
                        );

                        if rot_item.rotation_deg.abs() > 0.1 {
                            let badge = Path::rectangle(
                                Point::new(knob_pt.x + 10.0, knob_pt.y - 10.0),
                                Size::new(42.0, 20.0),
                            );
                            frame.fill(&badge, Color::from_rgba(0.08, 0.09, 0.12, 0.88));
                            frame.fill_text(Text {
                                content: format!("{:.0}°", rot_item.rotation_deg),
                                position: Point::new(knob_pt.x + 15.0, knob_pt.y - 7.0),
                                color: Color::WHITE,
                                size: 12.0.into(),
                                ..Text::default()
                            });
                        }
                    }
                }
            }
        }

        // 8. Магнитные направляющие выравнивания и равных зазоров
        draw_magnetic_guides(
            &mut frame,
            self.snap_guides,
            self.gap_indicators,
            self.camera,
        );

        vec![frame.into_geometry()]
    }

    fn mouse_interaction(
        &self,
        _state: &Self::State,
        _bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        mouse::Interaction::Idle
    }
}

fn draw_toolbar_spawn_ghost(
    frame: &mut Frame,
    kind: ToolbarSpawnKind,
    cursor_pos: Point,
    color: AnnotationColor,
    zoom: f32,
) {
    match kind {
        ToolbarSpawnKind::StickyNote => {
            let w = (DEFAULT_STICKY_SIZE.x * zoom).clamp(90.0, 320.0);
            let h = (DEFAULT_STICKY_SIZE.y * zoom).clamp(64.0, 220.0);
            let tl = Point::new(cursor_pos.x - w * 0.5, cursor_pos.y - h * 0.5);

            let shadow = Path::rectangle(Point::new(tl.x + 4.0, tl.y + 6.0), Size::new(w, h));
            frame.fill(&shadow, Color::from_rgba(0.0, 0.0, 0.0, 0.25));

            let card = Path::rectangle(tl, Size::new(w, h));
            frame.fill(&card, color.sticky_fill_color(0.76));
            frame.stroke(
                &card,
                Stroke::default().with_color(ACCENT_PRIMARY).with_width(1.8),
            );

            let font_px = (DEFAULT_STICKY_FONT_SIZE * zoom).clamp(11.0, 22.0);
            frame.fill_text(Text {
                content: "Отпустите, чтобы создать заметку".to_string(),
                position: Point::new(tl.x + 10.0, tl.y + h * 0.42),
                color: color.sticky_text_color(),
                size: (font_px * 0.8).max(10.0).into(),
                shaping: Shaping::Advanced,
                ..Text::default()
            });
        }
        ToolbarSpawnKind::PlainText => {
            let font_px = (DEFAULT_TEXT_FONT_SIZE * zoom).clamp(13.0, 36.0);
            frame.fill_text(Text {
                content: "Подпись...".to_string(),
                position: Point::new(cursor_pos.x + 6.0, cursor_pos.y - font_px * 0.5),
                color: color.stroke_color(0.80),
                size: font_px.into(),
                shaping: Shaping::Advanced,
                ..Text::default()
            });
        }
    }
}

fn draw_annotation_item(
    frame: &mut Frame,
    ann: &AnnotationItem,
    is_selected: bool,
    editing: Option<&ActiveTextEdit>,
    images: &[CanvasItem],
    annotations: &[AnnotationItem],
    camera: &CanvasCamera,
) {
    let stroke_px = (ann.thickness.world_px() * camera.zoom).clamp(1.4, 24.0);

    match &ann.kind {
        AnnotationKind::StickyNote {
            position,
            size,
            text,
            font_size,
            ..
        } => {
            let rect = camera.world_rect_to_screen(*position, *size);
            if rect.width < 4.0 || rect.height < 4.0 {
                return;
            }

            let shadow_path = Path::rectangle(
                Point::new(rect.x + 3.0, rect.y + 5.0),
                Size::new(rect.width, rect.height),
            );
            frame.fill(&shadow_path, Color::from_rgba(0.0, 0.0, 0.0, 0.34));

            let card_path =
                Path::rectangle(Point::new(rect.x, rect.y), Size::new(rect.width, rect.height));
            frame.fill(&card_path, ann.color.sticky_fill_color(0.97));

            let m = compute_sticky_render_metrics(rect, *font_size, camera.zoom);
            let header_strip = Path::rectangle(
                Point::new(rect.x, rect.y),
                Size::new(rect.width, m.header_h_screen.min(rect.height)),
            );
            frame.fill(&header_strip, ann.color.stroke_color(0.55));

            let raw_font_px = *font_size * camera.zoom;
            let show_text = (editing.is_some() || raw_font_px >= 4.5) && rect.width >= 24.0;
            if show_text {
                let start_x = m.start_x_screen;
                let start_y = m.start_y_screen;
                let font_px = m.font_px;
                let line_step = m.line_step_screen;

                if let Some(ed) = editing {
                    let lines = wrap_text_lines_with_usable_width(
                        text,
                        Some(m.usable_width_world),
                        m.effective_font_world,
                    );
                    let total_chars = text.chars().count();
                    let sel_range = ed.selection_range(total_chars);

                    if text.is_empty() {
                        frame.fill_text(Text {
                            content: "Введите заметку...".to_string(),
                            position: Point::new(start_x, start_y),
                            color: Color::from_rgba(0.35, 0.36, 0.42, 0.65),
                            size: font_px.into(),
                            horizontal_alignment: Horizontal::Left,
                            vertical_alignment: Vertical::Top,
                            shaping: Shaping::Advanced,
                            ..Text::default()
                        });
                    } else {
                        for (idx, line) in lines.iter().enumerate() {
                            let ly = start_y + idx as f32 * line_step;
                            if let Some((sel_lo, sel_hi)) = sel_range {
                                if sel_hi > line.start_char && sel_lo <= line.end_char {
                                    let local_lo = sel_lo
                                        .saturating_sub(line.start_char)
                                        .min(line.text.chars().count());
                                    let local_hi = sel_hi
                                        .saturating_sub(line.start_char)
                                        .min(line.text.chars().count());
                                    if local_hi > local_lo || (line.text.is_empty() && sel_lo <= line.start_char && sel_hi > line.start_char) {
                                        let prefix: String = line.text.chars().take(local_lo).collect();
                                        let selected_slice: String = line
                                            .text
                                            .chars()
                                            .skip(local_lo)
                                            .take(local_hi.saturating_sub(local_lo))
                                            .collect();
                                        let x0 = start_x
                                            + estimate_str_px(&prefix, m.effective_font_world)
                                                * camera.zoom;
                                        let w_sel = if selected_slice.is_empty() {
                                            (font_px * 0.35).max(5.0)
                                        } else {
                                            estimate_str_px(&selected_slice, m.effective_font_world)
                                                * camera.zoom
                                        };
                                        let hi_rect = Path::rectangle(
                                            Point::new(x0, ly),
                                            Size::new(w_sel.max(4.0), font_px * 1.18),
                                        );
                                        frame.fill(
                                            &hi_rect,
                                            Color::from_rgba(0.298, 0.545, 0.961, 0.35),
                                        );
                                    }
                                }
                            }
                            frame.fill_text(Text {
                                content: line.text.clone(),
                                position: Point::new(start_x, ly),
                                color: ann.color.sticky_text_color(),
                                size: font_px.into(),
                                horizontal_alignment: Horizontal::Left,
                                vertical_alignment: Vertical::Top,
                                shaping: Shaping::Advanced,
                                ..Text::default()
                            });
                        }
                    }

                    let (caret_line, caret_world_x) = locate_caret_in_wrapped_lines(
                        &lines,
                        ed.cursor_chars,
                        m.effective_font_world,
                    );
                    let cx = (start_x + caret_world_x * camera.zoom)
                        .clamp(start_x, (rect.x + rect.width - 4.0).max(start_x));
                    let cy = start_y + caret_line as f32 * line_step;
                    let caret = Path::line(
                        Point::new(cx, cy + 1.0),
                        Point::new(cx, cy + font_px * 1.15),
                    );
                    frame.stroke(
                        &caret,
                        Stroke::default().with_color(ACCENT_PRIMARY).with_width(2.2),
                    );
                } else {
                    let display = if text.trim().is_empty() {
                        "Заметка (2× клик)"
                    } else {
                        text.as_str()
                    };
                    let lines = wrap_text_lines_with_usable_width(
                        display,
                        Some(m.usable_width_world),
                        m.effective_font_world,
                    );
                    let max_y = rect.y + rect.height - 4.0;
                    for (idx, line) in lines.into_iter().enumerate() {
                        let ly = start_y + idx as f32 * line_step;
                        if ly + font_px * 0.4 > max_y && idx > 0 {
                            break;
                        }
                        frame.fill_text(Text {
                            content: line.text,
                            position: Point::new(start_x, ly),
                            color: ann.color.sticky_text_color(),
                            size: font_px.into(),
                            horizontal_alignment: Horizontal::Left,
                            vertical_alignment: Vertical::Top,
                            shaping: Shaping::Advanced,
                            ..Text::default()
                        });
                    }
                }
            }

            if is_selected || editing.is_some() {
                let border_w = if editing.is_some() { 2.6 } else { 2.2 };
                frame.stroke(
                    &card_path,
                    Stroke::default()
                        .with_color(ACCENT_PRIMARY)
                        .with_width(border_w),
                );
                draw_resize_dot(frame, Point::new(rect.x + rect.width, rect.y + rect.height));
            }
        }

        AnnotationKind::PlainText {
            position,
            size,
            text,
            font_size,
        } => {
            let scr_pos = camera.world_to_screen(*position);
            let m = compute_plain_text_render_metrics(scr_pos, *font_size, camera.zoom);
            let font_px = m.font_px;
            let line_step = m.line_step_screen;
            let start_x = m.start_x_screen;
            let start_y = m.start_y_screen;

            if let Some(ed) = editing {
                let lines = wrap_text_lines_with_usable_width(text, None, m.effective_font_world);
                let total_chars = text.chars().count();
                let sel_range = ed.selection_range(total_chars);

                if text.is_empty() {
                    frame.fill_text(Text {
                        content: "Введите подпись...".to_string(),
                        position: Point::new(start_x, start_y),
                        color: Color::from_rgba(0.60, 0.63, 0.70, 0.65),
                        size: font_px.into(),
                        horizontal_alignment: Horizontal::Left,
                        vertical_alignment: Vertical::Top,
                        shaping: Shaping::Advanced,
                        ..Text::default()
                    });
                } else {
                    for (idx, line) in lines.iter().enumerate() {
                        let ly = start_y + idx as f32 * line_step;
                        if let Some((sel_lo, sel_hi)) = sel_range {
                            if sel_hi > line.start_char && sel_lo <= line.end_char {
                                let local_lo = sel_lo
                                    .saturating_sub(line.start_char)
                                    .min(line.text.chars().count());
                                let local_hi = sel_hi
                                    .saturating_sub(line.start_char)
                                    .min(line.text.chars().count());
                                if local_hi > local_lo
                                    || (line.text.is_empty()
                                        && sel_lo <= line.start_char
                                        && sel_hi > line.start_char)
                                {
                                    let prefix: String =
                                        line.text.chars().take(local_lo).collect();
                                    let selected_slice: String = line
                                        .text
                                        .chars()
                                        .skip(local_lo)
                                        .take(local_hi.saturating_sub(local_lo))
                                        .collect();
                                    let x0 = start_x
                                        + estimate_str_px(&prefix, m.effective_font_world)
                                            * camera.zoom;
                                    let w_sel = if selected_slice.is_empty() {
                                        (font_px * 0.35).max(5.0)
                                    } else {
                                        estimate_str_px(&selected_slice, m.effective_font_world)
                                            * camera.zoom
                                    };
                                    let hi_rect = Path::rectangle(
                                        Point::new(x0, ly),
                                        Size::new(w_sel.max(4.0), font_px * 1.18),
                                    );
                                    frame.fill(
                                        &hi_rect,
                                        Color::from_rgba(0.298, 0.545, 0.961, 0.35),
                                    );
                                }
                            }
                        }
                        frame.fill_text(Text {
                            content: line.text.clone(),
                            position: Point::new(start_x, ly),
                            color: ann.color.stroke_color(0.98),
                            size: font_px.into(),
                            horizontal_alignment: Horizontal::Left,
                            vertical_alignment: Vertical::Top,
                            shaping: Shaping::Advanced,
                            ..Text::default()
                        });
                    }
                }

                let (caret_line, caret_world_x) = locate_caret_in_wrapped_lines(
                    &lines,
                    ed.cursor_chars,
                    m.effective_font_world,
                );
                let cx = start_x + caret_world_x * camera.zoom;
                let cy = start_y + caret_line as f32 * line_step;
                let caret = Path::line(
                    Point::new(cx, cy + 1.0),
                    Point::new(cx, cy + font_px * 1.15),
                );
                frame.stroke(
                    &caret,
                    Stroke::default().with_color(Color::WHITE).with_width(2.2),
                );
            } else {
                let display = if text.trim().is_empty() {
                    "Подпись (2× клик)"
                } else {
                    text.as_str()
                };
                for (idx, line) in display.split('\n').enumerate() {
                    frame.fill_text(Text {
                        content: line.to_string(),
                        position: Point::new(start_x, start_y + idx as f32 * line_step),
                        color: ann.color.stroke_color(0.98),
                        size: font_px.into(),
                        horizontal_alignment: Horizontal::Left,
                        vertical_alignment: Vertical::Top,
                        shaping: Shaping::Advanced,
                        ..Text::default()
                    });
                }
            }

            if is_selected || editing.is_some() {
                let rect = camera.world_rect_to_screen(*position, *size);
                let box_p = Path::rectangle(
                    Point::new(rect.x, rect.y),
                    Size::new(rect.width, rect.height),
                );
                frame.stroke(
                    &box_p,
                    Stroke::default().with_color(ACCENT_PRIMARY).with_width(1.6),
                );
                draw_resize_dot(frame, Point::new(rect.x + rect.width, rect.y + rect.height));
            }
        }

        AnnotationKind::SmartArrow { start, end } => {
            let (w0, w1) = resolve_arrow_segment(start, end, images, annotations);
            let s0 = camera.world_to_screen(w0);
            let s1 = camera.world_to_screen(w1);
            let col = if is_selected {
                ACCENT_PRIMARY
            } else {
                ann.color.stroke_color(0.96)
            };
            draw_arrow_primitive(frame, s0, s1, col, stroke_px);

            if is_selected {
                for pt in [s0, s1] {
                    let dot = Path::circle(Point::new(pt.x, pt.y), 4.5);
                    frame.fill(&dot, Color::WHITE);
                    frame.stroke(
                        &dot,
                        Stroke::default().with_color(ACCENT_PRIMARY).with_width(1.8),
                    );
                }
            }
        }

        AnnotationKind::Shape {
            kind,
            position,
            size,
        } => {
            let rect = camera.world_rect_to_screen(*position, *size);
            draw_shape_primitive(frame, *kind, rect, ann.color, stroke_px);

            if is_selected {
                let sel_box = Path::rectangle(
                    Point::new(rect.x - 2.0, rect.y - 2.0),
                    Size::new(rect.width + 4.0, rect.height + 4.0),
                );
                frame.stroke(
                    &sel_box,
                    Stroke::default().with_color(ACCENT_PRIMARY).with_width(1.5),
                );
                draw_resize_dot(frame, Point::new(rect.x + rect.width, rect.y + rect.height));
            }
        }

        AnnotationKind::Freehand { points, .. } => {
            let col = if is_selected {
                ACCENT_PRIMARY
            } else {
                ann.color.stroke_color(0.95)
            };
            draw_freehand_primitive(frame, points, camera, col, stroke_px);
        }
    }
}

fn draw_resize_dot(frame: &mut Frame, pt: Point) {
    let dot = Path::circle(pt, HANDLE_RADIUS_PX);
    frame.fill(&dot, Color::WHITE);
    frame.stroke(
        &dot,
        Stroke::default().with_color(ACCENT_PRIMARY).with_width(2.0),
    );
}

fn draw_arrow_primitive(frame: &mut Frame, s0: Vec2, s1: Vec2, color: Color, width_px: f32) {
    let delta = s1 - s0;
    let len = delta.length();
    if len < 2.0 {
        return;
    }

    let dir = delta / len;
    let head_len = (width_px * 3.6 + 7.0).min(len * 0.55);
    let head_half_w = head_len * 0.48;
    let shaft_end = s1 - dir * (head_len * 0.72);

    let shaft = Path::line(Point::new(s0.x, s0.y), Point::new(shaft_end.x, shaft_end.y));
    frame.stroke(
        &shaft,
        Stroke::default()
            .with_color(color)
            .with_width(width_px)
            .with_line_cap(LineCap::Round),
    );

    let perp = Vec2::new(-dir.y, dir.x);
    let left_wing = s1 - dir * head_len + perp * head_half_w;
    let right_wing = s1 - dir * head_len - perp * head_half_w;

    let head = Path::new(|b| {
        b.move_to(Point::new(s1.x, s1.y));
        b.line_to(Point::new(left_wing.x, left_wing.y));
        b.line_to(Point::new(right_wing.x, right_wing.y));
        b.close();
    });
    frame.fill(&head, color);
}

fn draw_shape_primitive(
    frame: &mut Frame,
    kind: ShapeKind,
    rect: Rectangle,
    color: AnnotationColor,
    stroke_px: f32,
) {
    if rect.width < 2.0 || rect.height < 2.0 {
        return;
    }

    match kind {
        ShapeKind::Rectangle => {
            let p =
                Path::rectangle(Point::new(rect.x, rect.y), Size::new(rect.width, rect.height));
            frame.stroke(
                &p,
                Stroke::default()
                    .with_color(color.stroke_color(0.95))
                    .with_width(stroke_px),
            );
        }
        ShapeKind::HighlightFrame => {
            let p =
                Path::rectangle(Point::new(rect.x, rect.y), Size::new(rect.width, rect.height));
            frame.fill(&p, color.stroke_color(0.16));
            frame.stroke(
                &p,
                Stroke::default()
                    .with_color(color.stroke_color(0.92))
                    .with_width(stroke_px),
            );
        }
        ShapeKind::Ellipse => {
            let cx = rect.x + rect.width * 0.5;
            let cy = rect.y + rect.height * 0.5;
            let rx = rect.width * 0.5;
            let ry = rect.height * 0.5;
            let steps = 48usize;
            let ellipse = Path::new(|b| {
                for i in 0..=steps {
                    let angle = (i as f32 / steps as f32) * TAU;
                    let pt = Point::new(cx + rx * angle.cos(), cy + ry * angle.sin());
                    if i == 0 {
                        b.move_to(pt);
                    } else {
                        b.line_to(pt);
                    }
                }
                b.close();
            });
            frame.stroke(
                &ellipse,
                Stroke::default()
                    .with_color(color.stroke_color(0.95))
                    .with_width(stroke_px),
            );
        }
    }
}

fn draw_freehand_primitive(
    frame: &mut Frame,
    points: &[Vec2],
    camera: &CanvasCamera,
    color: Color,
    width_px: f32,
) {
    if points.is_empty() {
        return;
    }
    if points.len() == 1 {
        let s = camera.world_to_screen(points[0]);
        frame.fill(&Path::circle(Point::new(s.x, s.y), width_px * 0.5), color);
        return;
    }

    let poly = Path::new(|b| {
        let first = camera.world_to_screen(points[0]);
        b.move_to(Point::new(first.x, first.y));
        for &pt in &points[1..] {
            let s = camera.world_to_screen(pt);
            b.line_to(Point::new(s.x, s.y));
        }
    });

    frame.stroke(
        &poly,
        Stroke::default()
            .with_color(color)
            .with_width(width_px)
            .with_line_cap(LineCap::Round)
            .with_line_join(LineJoin::Round),
    );
}

fn draw_interactive_crop_hud(frame: &mut Frame, item: &CanvasItem, camera: &CanvasCamera) {
    let uncropped_origin = item.uncropped_world_origin();
    let full_rect = camera.world_rect_to_screen(uncropped_origin, item.uncropped_size);
    if full_rect.width < 2.0 || full_rect.height < 2.0 {
        return;
    }

    let c = sanitize_crop_uv(item.crop_uv);
    let crop_min_w =
        uncropped_origin + Vec2::new(item.uncropped_size.x * c[0], item.uncropped_size.y * c[1]);
    let crop_size_w = Vec2::new(
        item.uncropped_size.x * (c[2] - c[0]),
        item.uncropped_size.y * (c[3] - c[1]),
    );
    let crop_rect = camera.world_rect_to_screen(crop_min_w, crop_size_w);

    let dim_color = Color::from_rgba(0.04, 0.04, 0.05, 0.68);
    let top_h = (crop_rect.y - full_rect.y).max(0.0);
    if top_h > 0.5 {
        frame.fill(
            &Path::rectangle(
                Point::new(full_rect.x, full_rect.y),
                Size::new(full_rect.width, top_h),
            ),
            dim_color,
        );
    }
    let bot_y = crop_rect.y + crop_rect.height;
    let bot_h = (full_rect.y + full_rect.height - bot_y).max(0.0);
    if bot_h > 0.5 {
        frame.fill(
            &Path::rectangle(
                Point::new(full_rect.x, bot_y),
                Size::new(full_rect.width, bot_h),
            ),
            dim_color,
        );
    }
    let left_w = (crop_rect.x - full_rect.x).max(0.0);
    if left_w > 0.5 {
        frame.fill(
            &Path::rectangle(
                Point::new(full_rect.x, crop_rect.y),
                Size::new(left_w, crop_rect.height),
            ),
            dim_color,
        );
    }
    let right_x = crop_rect.x + crop_rect.width;
    let right_w = (full_rect.x + full_rect.width - right_x).max(0.0);
    if right_w > 0.5 {
        frame.fill(
            &Path::rectangle(
                Point::new(right_x, crop_rect.y),
                Size::new(right_w, crop_rect.height),
            ),
            dim_color,
        );
    }

    let thirds_stroke = Stroke::default()
        .with_color(Color::from_rgba(1.0, 1.0, 1.0, 0.28))
        .with_width(1.0);
    for step in 1..=2 {
        let t = step as f32 / 3.0;
        let vx = crop_rect.x + crop_rect.width * t;
        let hy = crop_rect.y + crop_rect.height * t;
        frame.stroke(
            &Path::line(
                Point::new(vx, crop_rect.y),
                Point::new(vx, crop_rect.y + crop_rect.height),
            ),
            thirds_stroke,
        );
        frame.stroke(
            &Path::line(
                Point::new(crop_rect.x, hy),
                Point::new(crop_rect.x + crop_rect.width, hy),
            ),
            thirds_stroke,
        );
    }

    let crop_box = Path::rectangle(
        Point::new(crop_rect.x, crop_rect.y),
        Size::new(crop_rect.width, crop_rect.height),
    );
    frame.stroke(
        &crop_box,
        Stroke::default().with_color(COLOR_CROP_ACCENT).with_width(2.2),
    );

    let mx = crop_rect.x + crop_rect.width * 0.5;
    let my = crop_rect.y + crop_rect.height * 0.5;
    let rx = crop_rect.x + crop_rect.width;
    let by = crop_rect.y + crop_rect.height;

    let handle_pts = [
        Point::new(crop_rect.x, crop_rect.y),
        Point::new(mx, crop_rect.y),
        Point::new(rx, crop_rect.y),
        Point::new(rx, my),
        Point::new(rx, by),
        Point::new(mx, by),
        Point::new(crop_rect.x, by),
        Point::new(crop_rect.x, my),
    ];
    for pt in handle_pts {
        let dot = Path::circle(pt, HANDLE_RADIUS_PX + 0.5);
        frame.fill(&dot, COLOR_CROP_ACCENT);
        frame.stroke(
            &dot,
            Stroke::default().with_color(Color::BLACK).with_width(1.5),
        );
    }

    let px_w = ((item.original_dims.0 as f32) * (c[2] - c[0])).round().max(1.0) as u32;
    let px_h = ((item.original_dims.1 as f32) * (c[3] - c[1])).round().max(1.0) as u32;
    frame.fill_text(Text {
        content: format!("Обрезка: {}×{} px (C / Enter — готово)", px_w, px_h),
        position: Point::new(crop_rect.x, (crop_rect.y - 20.0).max(6.0)),
        color: COLOR_CROP_ACCENT,
        size: 12.0.into(),
        ..Text::default()
    });
}

fn draw_magnetic_guides(
    frame: &mut Frame,
    guides: &[SnapGuideLine],
    gaps: &[EqualGapIndicator],
    camera: &CanvasCamera,
) {
    for g in guides {
        let p0 = camera.world_to_screen(g.start);
        let p1 = camera.world_to_screen(g.end);
        let (color, width) = match g.kind {
            SnapGuideKind::SeamlessAbutment => (COLOR_SNAP_SEAMLESS, 2.0),
            SnapGuideKind::Alignment => (COLOR_SNAP_ALIGN, 1.4),
        };

        let line = Path::line(Point::new(p0.x, p0.y), Point::new(p1.x, p1.y));
        frame.stroke(&line, Stroke::default().with_color(color).with_width(width));

        for end_pt in [p0, p1] {
            let dot = Path::circle(Point::new(end_pt.x, end_pt.y), 3.0);
            frame.fill(&dot, color);
        }
    }

    for gap in gaps {
        let p0 = camera.world_to_screen(gap.start);
        let p1 = camera.world_to_screen(gap.end);
        let span = p1 - p0;
        if span.length_squared() < 9.0 {
            continue;
        }

        let stroke = Stroke::default()
            .with_color(COLOR_SNAP_EQUAL_GAP)
            .with_width(1.6);
        frame.stroke(
            &Path::line(Point::new(p0.x, p0.y), Point::new(p1.x, p1.y)),
            stroke,
        );

        let dir = span.normalize_or_zero();
        let perp = Vec2::new(-dir.y, dir.x) * 5.5;
        for anchor in [p0, p1] {
            let a = anchor - perp;
            let b = anchor + perp;
            frame.stroke(
                &Path::line(Point::new(a.x, a.y), Point::new(b.x, b.y)),
                stroke,
            );
        }
    }
}

fn draw_subtle_dot_grid(frame: &mut Frame, size: Size, camera: &CanvasCamera, is_light: bool) {
    if !camera.zoom.is_finite() || camera.zoom <= 1e-6 || size.width < 4.0 || size.height < 4.0 {
        return;
    }

    let mut step_world = 120.0f32;
    for _ in 0..32 {
        if step_world * camera.zoom >= 36.0 {
            break;
        }
        step_world *= 2.0;
    }
    for _ in 0..32 {
        if step_world * camera.zoom <= 180.0 {
            break;
        }
        step_world *= 0.5;
    }
    if !step_world.is_finite() || step_world <= 1e-3 {
        return;
    }

    let (vis_min, vis_max) = camera.visible_world_bounds();
    if !vis_min.is_finite() || !vis_max.is_finite() {
        return;
    }
    let start_x = (vis_min.x / step_world).floor() as i64;
    let end_x = (vis_max.x / step_world).ceil() as i64;
    let start_y = (vis_min.y / step_world).floor() as i64;
    let end_y = (vis_max.y / step_world).ceil() as i64;

    let count_x = end_x.saturating_sub(start_x).saturating_add(1).max(0);
    let count_y = end_y.saturating_sub(start_y).saturating_add(1).max(0);
    if count_x.saturating_mul(count_y) > 2500 {
        return;
    }

    let dot_color = if is_light {
        Color::from_rgba(0.0, 0.0, 0.0, 0.09)
    } else {
        Color::from_rgba(1.0, 1.0, 1.0, 0.055)
    };
    for gx in start_x..=end_x {
        for gy in start_y..=end_y {
            let world_pt = Vec2::new(gx as f32 * step_world, gy as f32 * step_world);
            let scr = camera.world_to_screen(world_pt);
            if scr.x >= 0.0 && scr.x <= size.width && scr.y >= 0.0 && scr.y <= size.height {
                let dot = Path::rectangle(Point::new(scr.x, scr.y), Size::new(1.8, 1.8));
                frame.fill(&dot, dot_color);
            }
        }
    }
}


fn compute_group_aabb(items: &[CanvasItem], gid: CanvasGroupId) -> Option<(Vec2, Vec2, usize)> {
    let mut min = Vec2::splat(f32::INFINITY);
    let mut max = Vec2::splat(f32::NEG_INFINITY);
    let mut count = 0usize;
    for item in items {
        if item.group_id == Some(gid) {
            let (imin, imax) = item.aabb();
            min = min.min(imin);
            max = max.max(imax);
            count += 1;
        }
    }
    (count >= 2).then_some((min, max, count))
}

fn compute_single_selected_group_bounds(
    items: &[CanvasItem],
    selected: &HashSet<CanvasItemId>,
    selected_annotations: &HashSet<AnnotationId>,
    active_crop_id: Option<CanvasItemId>,
    entered_group_id: Option<CanvasGroupId>,
) -> Option<(CanvasGroupId, Vec2, Vec2, usize)> {
    if active_crop_id.is_some() || selected.len() < 2 || !selected_annotations.is_empty() {
        return None;
    }

    let mut candidate_gid: Option<CanvasGroupId> = None;
    let mut min = Vec2::splat(f32::INFINITY);
    let mut max = Vec2::splat(f32::NEG_INFINITY);
    let mut selected_in_group = 0usize;

    for item in items {
        if !selected.contains(&item.id) {
            continue;
        }
        let gid = item.group_id?;
        if let Some(prev) = candidate_gid {
            if prev != gid {
                return None;
            }
        } else {
            candidate_gid = Some(gid);
        }
        let (imin, imax) = item.aabb();
        min = min.min(imin);
        max = max.max(imax);
        selected_in_group += 1;
    }

    let gid = candidate_gid?;
    if entered_group_id == Some(gid) || selected_in_group < 2 {
        return None;
    }

    let total_in_group = items.iter().filter(|it| it.group_id == Some(gid)).count();
    if total_in_group != selected_in_group {
        return None;
    }

    Some((gid, min, max, selected_in_group))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_touchpad_and_mouse_wheel_gesture_classification() {
        // 1. Пиксельная прокрутка тачпада (Pixels) -> 2D-перемещение (вверх/вниз и влево/вправо)
        let pixel_scroll = mouse::ScrollDelta::Pixels { x: -4.0, y: 24.0 };
        assert!(is_likely_touchpad_scroll(pixel_scroll, Modifiers::empty()));
        assert_eq!(
            classify_wheel_gesture(pixel_scroll, Modifiers::empty()),
            WheelGesture::Pan {
                delta_screen: Vec2::new(-4.0, 24.0)
            }
        );

        // 2. Дробные шаги Windows Precision Touchpad вверх/вниз -> перемещение (не зум!)
        let win_tp_vertical = mouse::ScrollDelta::Lines { x: 0.0, y: 0.35 };
        assert!(is_likely_touchpad_scroll(win_tp_vertical, Modifiers::empty()));
        assert_eq!(
            classify_wheel_gesture(win_tp_vertical, Modifiers::empty()),
            WheelGesture::Pan {
                delta_screen: Vec2::new(0.0, 0.35 * WHEEL_LINE_TO_PX)
            }
        );

        // 3. Целое значение `1.0` посреди активного быстрого свайпа тачпадом остаётся перемещением (без рывка зума)
        let fast_tp_tick = mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 };
        assert_eq!(
            classify_wheel_gesture_with_touchpad_hint(fast_tp_tick, Modifiers::empty(), true),
            WheelGesture::Pan {
                delta_screen: Vec2::new(0.0, WHEEL_LINE_TO_PX)
            }
        );

        // 4. Щипок на тачпаде (Ctrl + Wheel) -> плавный зум (даже если только что двигали двумя пальцами)
        assert!(!is_likely_touchpad_scroll(win_tp_vertical, Modifiers::CTRL));
        assert_eq!(
            classify_wheel_gesture_with_touchpad_hint(win_tp_vertical, Modifiers::CTRL, true),
            WheelGesture::Zoom { steps: 0.35 }
        );
        assert_eq!(
            classify_wheel_gesture(
                mouse::ScrollDelta::Pixels { x: 0.0, y: -48.0 },
                Modifiers::CTRL
            ),
            WheelGesture::Zoom { steps: -1.0 }
        );

        // 5. Дискретное колесо мыши (без активного жеста тачпада) -> зум в курсор
        let mouse_wheel = mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 };
        assert!(!is_likely_touchpad_scroll(mouse_wheel, Modifiers::empty()));
        assert_eq!(
            classify_wheel_gesture(mouse_wheel, Modifiers::empty()),
            WheelGesture::Zoom { steps: 1.0 }
        );

        // 6. Shift + прокрутка -> горизонтальный сдвиг, Alt + прокрутка -> вертикальный сдвиг
        assert_eq!(
            classify_wheel_gesture(mouse_wheel, Modifiers::SHIFT),
            WheelGesture::Pan {
                delta_screen: Vec2::new(WHEEL_LINE_TO_PX, 0.0)
            }
        );
        assert_eq!(
            classify_wheel_gesture(mouse_wheel, Modifiers::ALT),
            WheelGesture::Pan {
                delta_screen: Vec2::new(0.0, WHEEL_LINE_TO_PX)
            }
        );

        // 7. Чисто горизонтальное отклонение колеса (y == 0, x != 0) -> горизонтальный сдвиг
        assert_eq!(
            classify_wheel_gesture(mouse::ScrollDelta::Lines { x: -1.0, y: 0.0 }, Modifiers::empty()),
            WheelGesture::Pan {
                delta_screen: Vec2::new(-WHEEL_LINE_TO_PX, 0.0)
            }
        );

        // 8. Сверхмалые дробные микро-шаги тачпада не отбрасываются
        assert!(matches!(
            classify_wheel_gesture(mouse::ScrollDelta::Pixels { x: 0.0, y: 0.002 }, Modifiers::empty()),
            WheelGesture::Pan { delta_screen } if delta_screen.y > 0.0
        ));
        assert!(matches!(
            classify_wheel_gesture(mouse::ScrollDelta::Lines { x: 0.0, y: -0.001 }, Modifiers::CTRL),
            WheelGesture::Zoom { steps } if steps < 0.0
        ));
    }

    #[test]
    fn test_adaptive_rotation_knob_flips_below_when_near_top_bar() {
        let normal_rect = Rectangle {
            x: 200.0,
            y: 120.0,
            width: 300.0,
            height: 200.0,
        };
        let (_a1, knob1) = compute_rotation_knob_screen(normal_rect);
        assert!(knob1.y < normal_rect.y);

        let near_top_rect = Rectangle {
            x: 200.0,
            y: 12.0,
            width: 300.0,
            height: 200.0,
        };
        let (_a2, knob2) = compute_rotation_knob_screen(near_top_rect);
        assert!(knob2.y > near_top_rect.y + near_top_rect.height);
    }

    #[test]
    fn test_right_click_short_vs_drag_threshold() {
        let origin = Vec2::new(200.0, 200.0);
        // Микродрожь руки (< 5 px) считается коротким кликом ПКМ для контекстного меню
        assert!(!is_right_drag_exceeded(origin, Vec2::new(203.0, 202.0)));
        // Уверенное протягивание (>= 5 px) включает панорамирование холста
        assert!(is_right_drag_exceeded(origin, Vec2::new(206.0, 200.0)));
    }
}
