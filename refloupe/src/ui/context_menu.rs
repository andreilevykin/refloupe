use glam::Vec2;
use iced::alignment::{Horizontal, Vertical};
use iced::widget::{button, column, container, mouse_area, opaque, row, stack, text, Space};
use iced::{Alignment, Background, Color, Element, Length, Padding, Size, Theme};

use crate::canvas::annotations::AnnotationId;
use crate::canvas::item::CanvasItemId;
use crate::canvas::layout::ArrangePreset;
use crate::io::dedup::DedupMode;
use crate::ui::icons::{icon_with_text, IconTone, UiIcon};
use crate::ui::theme::{
    dock_button, floating_pill_container, is_light_theme, menu_item_button, muted_text,
};

const MENU_WIDTH_PX: f32 = 248.0;
const TOP_BAR_SAFE_Y: f32 = 44.0;
const EDGE_MARGIN_PX: f32 = 8.0;

/// Контекст точки, в которую нажали короткий ПКМ.
#[derive(Debug, Clone)]
pub enum ContextMenuTarget {
    CanvasImage {
        item_id: CanvasItemId,
        selected_photos: usize,
        has_transforms: bool,
        crop_active: bool,
        can_group: bool,
        can_ungroup: bool,
        in_entered_group: bool,
    },
    CanvasAnnotation {
        ann_id: AnnotationId,
        is_text_editable: bool,
    },
    CanvasEmpty {
        world_pt: Vec2,
        item_count: usize,
        dedup_mode: DedupMode,
    },
    ViewerImage {
        has_media: bool,
        is_fit: bool,
        is_actual: bool,
        slideshow_active: bool,
    },
}

/// Открытое состояние контекстного меню в экранных координатах окна.
#[derive(Debug, Clone)]
pub struct ContextMenuState {
    pub screen_pos: Vec2,
    pub target: ContextMenuTarget,
    pub is_fullscreen: bool,
}

/// Команды контекстного меню по ПКМ (для Холста, объектов и Просмотра).
#[derive(Debug, Clone)]
pub enum ContextMenuAction {
    Close,
    // Карточка на Холсте
    OpenImageInViewer(CanvasItemId),
    CopySelected,
    ToggleCrop,
    RotateCw90,
    RotateCcw90,
    FlipHorizontal,
    FlipVertical,
    ResetTransforms,
    GroupSelected,
    UngroupSelected,
    ExitGroup,
    Arrange(ArrangePreset),
    BringToFront,
    SendToBack,
    OpenMetadataDrawer,
    ExtractSelectedOriginals,
    DeleteSelected,
    // Пометка / стикер
    EditAnnotationText(AnnotationId),
    // Пустой Холст
    AddFilesOrArchives,
    AddFolder,
    AppendProjectScene,
    PasteClipboard,
    PlaceStickyAt(Vec2),
    PlaceTextAt(Vec2),
    FitAll,
    DeduplicateExisting,
    CycleDedupMode,
    RequestClearCanvas,
    // Режим Просмотра
    StageViewerToCanvas,
    ViewerFitToWindow,
    ViewerActualPixels,
    ViewerToggleSlideshow,
    // Общее окно
    ToggleFullscreen,
}

/// Вычисляет безопасный левый верхний угол меню так, чтобы оно не уходило за правый/нижний край окна
/// и не наползало на верхнюю панель заголовка (`44 px`).
pub fn clamp_context_menu_origin(
    anchor: Vec2,
    menu_w: f32,
    menu_h: f32,
    window_size: Size,
) -> (f32, f32) {
    clamp_context_menu_origin_with_top(anchor, menu_w, menu_h, window_size, TOP_BAR_SAFE_Y)
}

pub fn clamp_context_menu_origin_with_top(
    anchor: Vec2,
    menu_w: f32,
    menu_h: f32,
    window_size: Size,
    min_top_y: f32,
) -> (f32, f32) {
    let safe_top = min_top_y.max(EDGE_MARGIN_PX);
    let max_x = (window_size.width - menu_w - EDGE_MARGIN_PX).max(EDGE_MARGIN_PX);
    let max_y = (window_size.height - menu_h - EDGE_MARGIN_PX).max(safe_top);

    let mut x = anchor.x;
    if x + menu_w + EDGE_MARGIN_PX > window_size.width {
        x = anchor.x - menu_w;
    }
    let mut y = anchor.y;
    if y + menu_h + EDGE_MARGIN_PX > window_size.height {
        y = anchor.y - menu_h;
    }

    (
        x.clamp(EDGE_MARGIN_PX, max_x),
        y.clamp(safe_top, max_y),
    )
}

fn horizontal_divider<'a, Message: 'a>() -> Element<'a, Message> {
    container(Space::new(Length::Fill, Length::Fixed(1.0)))
        .width(Length::Fill)
        .padding([2, 4])
        .style(|theme: &Theme| {
            let color = if is_light_theme(theme) {
                Color::from_rgba(0.0, 0.0, 0.0, 0.10)
            } else {
                Color::from_rgba(1.0, 1.0, 1.0, 0.10)
            };
            container::Style {
                background: Some(Background::Color(color)),
                ..Default::default()
            }
        })
        .into()
}

fn menu_text_btn<'a, Message: Clone + 'a>(
    label: &'a str,
    action: Message,
) -> Element<'a, Message> {
    button(text(label).size(12))
        .width(Length::Fill)
        .padding([6, 10])
        .style(menu_item_button)
        .on_press(action)
        .into()
}

fn menu_icon_btn<'a, Message: Clone + 'a>(
    icon: UiIcon,
    label: &'a str,
    is_light: bool,
    active: bool,
    action: Message,
) -> Element<'a, Message> {
    let tone = if active {
        IconTone::OnAccentWhite
    } else {
        IconTone::AdaptivePrimary
    };
    let mut btn = button(icon_with_text(icon, label, 13, 12, tone, is_light))
        .width(Length::Fill)
        .padding([6, 10])
        .on_press(action);
    btn = if active {
        btn.style(dock_button(true))
    } else {
        btn.style(menu_item_button)
    };
    btn.into()
}

fn arrange_compact_block<'a, Message: Clone + 'a>(
    title: &'a str,
    map_msg: fn(ContextMenuAction) -> Message,
) -> Element<'a, Message> {
    let row1 = row![
        button(text("Сетка").size(11))
            .width(Length::Fill)
            .padding([5, 6])
            .style(dock_button(false))
            .on_press(map_msg(ContextMenuAction::Arrange(
                ArrangePreset::CompactGrid
            ))),
        button(text("В ряд").size(11))
            .width(Length::Fill)
            .padding([5, 6])
            .style(dock_button(false))
            .on_press(map_msg(ContextMenuAction::Arrange(
                ArrangePreset::HorizontalRow
            ))),
        button(text("Колонка").size(11))
            .width(Length::Fill)
            .padding([5, 6])
            .style(dock_button(false))
            .on_press(map_msg(ContextMenuAction::Arrange(
                ArrangePreset::VerticalColumn
            ))),
    ]
    .spacing(4);

    let row2 = row![
        button(text("Кучками").size(11))
            .width(Length::Fill)
            .padding([5, 6])
            .style(dock_button(false))
            .on_press(map_msg(ContextMenuAction::Arrange(
                ArrangePreset::GroupedBySource
            ))),
        button(text("Высота =").size(11))
            .width(Length::Fill)
            .padding([5, 6])
            .style(dock_button(false))
            .on_press(map_msg(ContextMenuAction::Arrange(
                ArrangePreset::MatchHeight
            ))),
        button(text("Ширина =").size(11))
            .width(Length::Fill)
            .padding([5, 6])
            .style(dock_button(false))
            .on_press(map_msg(ContextMenuAction::Arrange(
                ArrangePreset::MatchWidth
            ))),
    ]
    .spacing(4);

    let row3 = row![
        button(text("Цвет: градиент").size(11))
            .width(Length::Fill)
            .padding([5, 6])
            .style(dock_button(false))
            .on_press(map_msg(ContextMenuAction::Arrange(
                ArrangePreset::ColorGradient
            ))),
        button(text("Цвет: кучками").size(11))
            .width(Length::Fill)
            .padding([5, 6])
            .style(dock_button(false))
            .on_press(map_msg(ContextMenuAction::Arrange(
                ArrangePreset::ColorClusters
            ))),
    ]
    .spacing(4);

    column![
        text(title).size(10).style(muted_text),
        row1,
        row2,
        row3,
    ]
    .spacing(4)
    .padding([2, 4])
    .into()
}

fn estimate_menu_height(target: &ContextMenuTarget, is_fullscreen: bool) -> f32 {
    let extra_fs = if is_fullscreen { 36.0 } else { 0.0 };
    let base = match target {
        ContextMenuTarget::CanvasImage {
            selected_photos,
            has_transforms,
            can_group,
            can_ungroup,
            in_entered_group,
            ..
        } => {
            let mut h = 320.0;
            if *can_group {
                h += 30.0;
            }
            if *can_ungroup {
                h += 30.0;
            }
            if *in_entered_group {
                h += 30.0;
            }
            if *selected_photos >= 2 {
                h += 118.0;
            }
            if *has_transforms {
                h += 30.0;
            }
            h
        }
        ContextMenuTarget::CanvasAnnotation { is_text_editable, .. } => {
            if *is_text_editable {
                156.0
            } else {
                122.0
            }
        }
        ContextMenuTarget::CanvasEmpty { item_count, .. } => {
            if *item_count >= 2 {
                432.0
            } else if *item_count == 1 {
                316.0
            } else {
                240.0
            }
        }
        ContextMenuTarget::ViewerImage { has_media, .. } => {
            if *has_media {
                240.0
            } else {
                110.0
            }
        }
    };
    base + extra_fs
}

pub fn view_context_menu<'a, Message: Clone + 'a>(
    state: &'a ContextMenuState,
    window_size: Size,
    is_light: bool,
    map_msg: fn(ContextMenuAction) -> Message,
) -> Element<'a, Message> {
    let mut items_col = column![].spacing(2);

    match &state.target {
        ContextMenuTarget::CanvasImage {
            item_id,
            selected_photos,
            has_transforms,
            crop_active,
            can_group,
            can_ungroup,
            in_entered_group,
        } => {
            items_col = items_col
                .push(menu_icon_btn(
                    UiIcon::Play,
                    "Открыть в Просмотре",
                    is_light,
                    false,
                    map_msg(ContextMenuAction::OpenImageInViewer(*item_id)),
                ))
                .push(menu_text_btn(
                    if *selected_photos > 1 {
                        "Копировать файлы (Ctrl+C)"
                    } else {
                        "Копировать файл (Ctrl+C)"
                    },
                    map_msg(ContextMenuAction::CopySelected),
                ))
                .push(horizontal_divider());

            if *can_group || *can_ungroup || *in_entered_group {
                if *can_group {
                    items_col = items_col.push(menu_text_btn(
                        "Сгруппировать (Ctrl+G)",
                        map_msg(ContextMenuAction::GroupSelected),
                    ));
                }
                if *can_ungroup {
                    items_col = items_col.push(menu_text_btn(
                        "Разгруппировать (Ctrl+Shift+G)",
                        map_msg(ContextMenuAction::UngroupSelected),
                    ));
                }
                if *in_entered_group {
                    items_col = items_col.push(menu_text_btn(
                        "Выйти из группы (Esc)",
                        map_msg(ContextMenuAction::ExitGroup),
                    ));
                }
                items_col = items_col.push(horizontal_divider());
            }

            if *selected_photos == 1 {
                items_col = items_col.push(menu_icon_btn(
                    UiIcon::Crop,
                    if *crop_active {
                        "Завершить обрезку (C)"
                    } else {
                        "Обрезать (C)"
                    },
                    is_light,
                    *crop_active,
                    map_msg(ContextMenuAction::ToggleCrop),
                ));
            }

            let transform_row = row![
                button(icon_with_text(
                    UiIcon::RotateCw,
                    "90°",
                    13,
                    11,
                    IconTone::AdaptivePrimary,
                    is_light,
                ))
                .width(Length::Fill)
                .padding([5, 6])
                .style(dock_button(false))
                .on_press(map_msg(ContextMenuAction::RotateCw90)),
                button(text("-90°").size(11))
                    .width(Length::Fill)
                    .padding([5, 6])
                    .style(dock_button(false))
                    .on_press(map_msg(ContextMenuAction::RotateCcw90)),
                button(icon_with_text(
                    UiIcon::FlipH,
                    "H",
                    12,
                    11,
                    IconTone::AdaptivePrimary,
                    is_light,
                ))
                .width(Length::Fill)
                .padding([5, 6])
                .style(dock_button(false))
                .on_press(map_msg(ContextMenuAction::FlipHorizontal)),
                button(icon_with_text(
                    UiIcon::FlipV,
                    "V",
                    12,
                    11,
                    IconTone::AdaptivePrimary,
                    is_light,
                ))
                .width(Length::Fill)
                .padding([5, 6])
                .style(dock_button(false))
                .on_press(map_msg(ContextMenuAction::FlipVertical)),
            ]
            .spacing(4)
            .align_y(Alignment::Center);

            items_col = items_col.push(container(transform_row).padding([2, 4]));

            if *has_transforms {
                items_col = items_col.push(menu_text_btn(
                    "Сбросить обрезку и поворот (0)",
                    map_msg(ContextMenuAction::ResetTransforms),
                ));
            }

            if *selected_photos >= 2 {
                items_col = items_col
                    .push(horizontal_divider())
                    .push(arrange_compact_block("УПОРЯДОЧИТЬ ВЫДЕЛЕННЫЕ", map_msg));
            }

            let layer_row = row![
                button(text("На передний").size(11))
                    .width(Length::Fill)
                    .padding([5, 6])
                    .style(dock_button(false))
                    .on_press(map_msg(ContextMenuAction::BringToFront)),
                button(text("На задний").size(11))
                    .width(Length::Fill)
                    .padding([5, 6])
                    .style(dock_button(false))
                    .on_press(map_msg(ContextMenuAction::SendToBack)),
            ]
            .spacing(4);

            items_col = items_col
                .push(horizontal_divider())
                .push(container(layer_row).padding([2, 4]))
                .push(menu_icon_btn(
                    UiIcon::Sliders,
                    "Файл и метаданные (I)",
                    is_light,
                    false,
                    map_msg(ContextMenuAction::OpenMetadataDrawer),
                ))
                .push(menu_icon_btn(
                    UiIcon::Folder,
                    if *selected_photos > 1 {
                        "Извлечь оригиналы в папку..."
                    } else {
                        "Извлечь оригинал в папку..."
                    },
                    is_light,
                    false,
                    map_msg(ContextMenuAction::ExtractSelectedOriginals),
                ))
                .push(horizontal_divider())
                .push(menu_icon_btn(
                    UiIcon::Trash,
                    "Удалить с холста (Del)",
                    is_light,
                    false,
                    map_msg(ContextMenuAction::DeleteSelected),
                ));
        }

        ContextMenuTarget::CanvasAnnotation {
            ann_id,
            is_text_editable,
        } => {
            if *is_text_editable {
                items_col = items_col
                    .push(menu_icon_btn(
                        UiIcon::Pen,
                        "Редактировать текст",
                        is_light,
                        false,
                        map_msg(ContextMenuAction::EditAnnotationText(*ann_id)),
                    ))
                    .push(horizontal_divider());
            }

            let layer_row = row![
                button(text("На передний").size(11))
                    .width(Length::Fill)
                    .padding([5, 6])
                    .style(dock_button(false))
                    .on_press(map_msg(ContextMenuAction::BringToFront)),
                button(text("На задний").size(11))
                    .width(Length::Fill)
                    .padding([5, 6])
                    .style(dock_button(false))
                    .on_press(map_msg(ContextMenuAction::SendToBack)),
            ]
            .spacing(4);

            items_col = items_col
                .push(container(layer_row).padding([2, 4]))
                .push(horizontal_divider())
                .push(menu_icon_btn(
                    UiIcon::Trash,
                    "Удалить пометку (Del)",
                    is_light,
                    false,
                    map_msg(ContextMenuAction::DeleteSelected),
                ));
        }

        ContextMenuTarget::CanvasEmpty {
            world_pt,
            item_count,
            dedup_mode,
        } => {
            items_col = items_col
                .push(menu_icon_btn(
                    UiIcon::Plus,
                    "Добавить файлы / архив...",
                    is_light,
                    false,
                    map_msg(ContextMenuAction::AddFilesOrArchives),
                ))
                .push(menu_icon_btn(
                    UiIcon::Folder,
                    "Добавить папку...",
                    is_light,
                    false,
                    map_msg(ContextMenuAction::AddFolder),
                ))
                .push(menu_text_btn(
                    "Добавить сцену (.rfb / .pur)...",
                    map_msg(ContextMenuAction::AppendProjectScene),
                ))
                .push(menu_text_btn(
                    "Вставить из буфера (Ctrl+V)",
                    map_msg(ContextMenuAction::PasteClipboard),
                ))
                .push(horizontal_divider())
                .push(menu_icon_btn(
                    UiIcon::Sticky,
                    "Новый стикер здесь",
                    is_light,
                    false,
                    map_msg(ContextMenuAction::PlaceStickyAt(*world_pt)),
                ))
                .push(menu_icon_btn(
                    UiIcon::Text,
                    "Новая подпись здесь",
                    is_light,
                    false,
                    map_msg(ContextMenuAction::PlaceTextAt(*world_pt)),
                ));

            if *item_count >= 2 {
                items_col = items_col
                    .push(horizontal_divider())
                    .push(arrange_compact_block("УПОРЯДОЧИТЬ ВСЕ ФОТО", map_msg));
            }

            if *item_count > 0 {
                let dedup_label = match dedup_mode {
                    DedupMode::Off => "Фильтр дублей: выкл",
                    DedupMode::ExactOnly => "Фильтр дублей: точные",
                    DedupMode::ExactAndVisual => "Фильтр дублей: все",
                };
                items_col = items_col
                    .push(horizontal_divider())
                    .push(menu_text_btn(
                        "Вписать всё (F)",
                        map_msg(ContextMenuAction::FitAll),
                    ))
                    .push(menu_text_btn(
                        "Убрать дубликаты сейчас",
                        map_msg(ContextMenuAction::DeduplicateExisting),
                    ))
                    .push(menu_text_btn(
                        dedup_label,
                        map_msg(ContextMenuAction::CycleDedupMode),
                    ))
                    .push(horizontal_divider())
                    .push(menu_icon_btn(
                        UiIcon::Trash,
                        "Очистить холст",
                        is_light,
                        false,
                        map_msg(ContextMenuAction::RequestClearCanvas),
                    ));
            }
        }

        ContextMenuTarget::ViewerImage {
            has_media,
            is_fit,
            is_actual,
            slideshow_active,
        } => {
            if *has_media {
                items_col = items_col
                    .push(menu_text_btn(
                        "Копировать файл (Ctrl+C)",
                        map_msg(ContextMenuAction::CopySelected),
                    ))
                    .push(menu_icon_btn(
                        UiIcon::Plus,
                        "Отправить на Холст (Shift+Enter)",
                        is_light,
                        false,
                        map_msg(ContextMenuAction::StageViewerToCanvas),
                    ))
                    .push(horizontal_divider())
                    .push(menu_text_btn(
                        if *is_fit {
                            "Вписать в окно (активно)"
                        } else {
                            "Вписать в окно (F)"
                        },
                        map_msg(ContextMenuAction::ViewerFitToWindow),
                    ))
                    .push(menu_text_btn(
                        if *is_actual {
                            "Масштаб 100% (активно)"
                        } else {
                            "Масштаб 100% (Z)"
                        },
                        map_msg(ContextMenuAction::ViewerActualPixels),
                    ))
                    .push(menu_icon_btn(
                        if *slideshow_active {
                            UiIcon::Pause
                        } else {
                            UiIcon::Play
                        },
                        if *slideshow_active {
                            "Остановить слайд-шоу (Пробел)"
                        } else {
                            "Запустить слайд-шоу (Пробел)"
                        },
                        is_light,
                        *slideshow_active,
                        map_msg(ContextMenuAction::ViewerToggleSlideshow),
                    ))
                    .push(horizontal_divider())
                    .push(menu_icon_btn(
                        UiIcon::Sliders,
                        "Файл и метаданные (I)",
                        is_light,
                        false,
                        map_msg(ContextMenuAction::OpenMetadataDrawer),
                    ));
            } else {
                items_col = items_col
                    .push(menu_icon_btn(
                        UiIcon::Plus,
                        "Открыть файл...",
                        is_light,
                        false,
                        map_msg(ContextMenuAction::AddFilesOrArchives),
                    ))
                    .push(menu_icon_btn(
                        UiIcon::Folder,
                        "Открыть папку...",
                        is_light,
                        false,
                        map_msg(ContextMenuAction::AddFolder),
                    ))
                    .push(menu_text_btn(
                        "Вставить из буфера (Ctrl+V)",
                        map_msg(ContextMenuAction::PasteClipboard),
                    ));
            }
        }
    }

    if state.is_fullscreen {
        items_col = items_col
            .push(horizontal_divider())
            .push(menu_icon_btn(
                UiIcon::Frame,
                "Выйти из полного экрана (F11)",
                is_light,
                false,
                map_msg(ContextMenuAction::ToggleFullscreen),
            ));
    }

    let est_h = estimate_menu_height(&state.target, state.is_fullscreen);
    let (x, y) = if state.is_fullscreen {
        clamp_context_menu_origin_with_top(
            state.screen_pos,
            MENU_WIDTH_PX,
            est_h,
            window_size,
            EDGE_MARGIN_PX,
        )
    } else {
        clamp_context_menu_origin(state.screen_pos, MENU_WIDTH_PX, est_h, window_size)
    };

    let card = container(items_col)
        .width(Length::Fixed(MENU_WIDTH_PX))
        .padding(6)
        .style(floating_pill_container);

    let backdrop = mouse_area(
        Space::new(Length::Fill, Length::Fill),
    )
    .on_press(map_msg(ContextMenuAction::Close))
    .on_right_press(map_msg(ContextMenuAction::Close));

    let positioned = container(opaque(card))
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(Horizontal::Left)
        .align_y(Vertical::Top)
        .padding(Padding {
            top: y,
            right: 0.0,
            bottom: 0.0,
            left: x,
        });

    stack![backdrop, positioned].into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_context_menu_clamping_near_window_edges() {
        let win = Size::new(1280.0, 720.0);

        // Обычный клик в центре окна — открывается прямо под курсором
        let (x1, y1) = clamp_context_menu_origin(Vec2::new(400.0, 260.0), 248.0, 220.0, win);
        assert!((x1 - 400.0).abs() < 1e-3);
        assert!((y1 - 260.0).abs() < 1e-3);

        // Клик у правого нижнего угла — разворачивается влево и вверх, оставаясь внутри экрана
        let (x2, y2) = clamp_context_menu_origin(Vec2::new(1250.0, 700.0), 248.0, 220.0, win);
        assert!(x2 + 248.0 <= win.width - EDGE_MARGIN_PX + 1e-3);
        assert!(y2 + 220.0 <= win.height - EDGE_MARGIN_PX + 1e-3);
        assert!(x2 >= EDGE_MARGIN_PX);
        assert!(y2 >= TOP_BAR_SAFE_Y);

        // Клик слишком высоко в оконном режиме — не наползает на шапку 40 px
        let (_x3, y3) = clamp_context_menu_origin(Vec2::new(100.0, 12.0), 248.0, 180.0, win);
        assert!(y3 >= TOP_BAR_SAFE_Y);

        // В чистом полном экране (F11) шапка скрыта — меню может открываться у самого верха (от 8 px)
        let (_x4, y4) =
            clamp_context_menu_origin_with_top(Vec2::new(100.0, 12.0), 248.0, 180.0, win, EDGE_MARGIN_PX);
        assert!((y4 - 12.0).abs() < 1e-3);
    }
}
