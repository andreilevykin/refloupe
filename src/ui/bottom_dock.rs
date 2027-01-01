use iced::widget::{button, container, row, text, tooltip};
use iced::{Alignment, Element, Padding};

use crate::ui::icons::{icon_with_text, vertical_divider, IconTone, UiIcon};
use crate::ui::theme::{dock_button, floating_pill_container, hotkey_tooltip};
use crate::viewer::viewport::ZoomMode;

/// Два основных режима приложения: Просмотр и Холст (с раскрываемой панелью Пометок внутри Холста).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceMode {
    Viewer,
    Canvas,
}

impl WorkspaceMode {
    pub fn next_tab(self) -> Self {
        match self {
            WorkspaceMode::Viewer => WorkspaceMode::Canvas,
            WorkspaceMode::Canvas => WorkspaceMode::Viewer,
        }
    }
}

#[derive(Debug, Clone)]
pub enum DockAction {
    SwitchMode(WorkspaceMode),
    // Команды Просмотра
    StageViewerMediaToCanvas,
    FitToWindow,
    ActualPixels,
    ToggleSlideshow,
    // Общая навигация
    ToggleHandPan,
    // Команды Холста (раскладки и правки объектов выносятся в ПКМ и хоткеи)
    AddFilesOrArchives,
    ToggleAnnotationsBar,
    ToggleMagneticSnap,
    CanvasFitAll,
    OpenExportModal,
}

/// Компактное состояние Холста для нижнего дока (всегда помещается в одну строку).
#[derive(Debug, Clone, Copy)]
pub struct CanvasDockStatus {
    pub item_count: usize,
    pub hand_pan_active: bool,
    pub annotations_open: bool,
    pub magnetic_snap: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn view_bottom_dock<'a, Message: Clone + 'a>(
    active_mode: WorkspaceMode,
    zoom_mode: ZoomMode,
    zoom_percent: u32,
    slideshow_active: bool,
    has_viewer_media: bool,
    viewer_hand_pan: bool,
    canvas_status: CanvasDockStatus,
    is_light: bool,
    map_msg: fn(DockAction) -> Message,
) -> Element<'a, Message> {
    let tone_for = |active: bool| {
        if active {
            IconTone::OnAccentWhite
        } else {
            IconTone::AdaptivePrimary
        }
    };

    let mode_viewer = hotkey_tooltip(
        button(text("Просмотр").size(13))
            .padding([6, 11])
            .style(dock_button(active_mode == WorkspaceMode::Viewer))
            .on_press(map_msg(DockAction::SwitchMode(WorkspaceMode::Viewer))),
        "Режим просмотра (1 / Tab)",
        tooltip::Position::Top,
    );

    let mode_canvas = hotkey_tooltip(
        button(text("Холст").size(13))
            .padding([6, 11])
            .style(dock_button(active_mode == WorkspaceMode::Canvas))
            .on_press(map_msg(DockAction::SwitchMode(WorkspaceMode::Canvas))),
        "Бесконечный холст (2 / Tab)",
        tooltip::Position::Top,
    );

    let mut content = row![mode_viewer, mode_canvas]
        .spacing(4)
        .align_y(Alignment::Center);

    match active_mode {
        WorkspaceMode::Viewer => {
            if has_viewer_media {
                let is_fit = zoom_mode == ZoomMode::FitToWindow;
                let is_1to1 = zoom_mode == ZoomMode::Manual && zoom_percent == 100;

                let hand_btn = hotkey_tooltip(
                    button(icon_with_text(
                        UiIcon::Hand,
                        "Рука",
                        13,
                        12,
                        tone_for(viewer_hand_pan),
                        is_light,
                    ))
                    .padding([6, 9])
                    .style(dock_button(viewer_hand_pan))
                    .on_press(map_msg(DockAction::ToggleHandPan)),
                    "Режим «Рука» (H)",
                    tooltip::Position::Top,
                );

                let fit_btn = hotkey_tooltip(
                    button(text("Вписать").size(12))
                        .padding([6, 10])
                        .style(dock_button(is_fit))
                        .on_press(map_msg(DockAction::FitToWindow)),
                    "Вписать фото в окно (F)",
                    tooltip::Position::Top,
                );

                let actual_btn = hotkey_tooltip(
                    button(
                        text(if is_1to1 {
                            "100%".to_string()
                        } else {
                            format!("{}%", zoom_percent)
                        })
                        .size(12),
                    )
                    .padding([6, 10])
                    .style(dock_button(is_1to1))
                    .on_press(map_msg(DockAction::ActualPixels)),
                    "Реальный размер 1:1 — 100% (Z)",
                    tooltip::Position::Top,
                );

                let slide_tip = if slideshow_active {
                    "Остановить слайд-шоу (Пробел / Esc)"
                } else {
                    "Запустить слайд-шоу (Пробел)"
                };
                let slide_btn = hotkey_tooltip(
                    button(icon_with_text(
                        if slideshow_active {
                            UiIcon::Pause
                        } else {
                            UiIcon::Play
                        },
                        if slideshow_active { "Пауза" } else { "Шоу" },
                        13,
                        12,
                        tone_for(slideshow_active),
                        is_light,
                    ))
                    .padding([6, 10])
                    .style(dock_button(slideshow_active))
                    .on_press(map_msg(DockAction::ToggleSlideshow)),
                    slide_tip,
                    tooltip::Position::Top,
                );

                let to_canvas_btn = hotkey_tooltip(
                    button(icon_with_text(
                        UiIcon::Plus,
                        "На холст",
                        13,
                        12,
                        IconTone::OnAccentWhite,
                        is_light,
                    ))
                    .padding([6, 10])
                    .style(dock_button(true))
                    .on_press(map_msg(DockAction::StageViewerMediaToCanvas)),
                    "Отправить фото на Холст (Shift+Enter)",
                    tooltip::Position::Top,
                );

                content = content
                    .push(vertical_divider())
                    .push(hand_btn)
                    .push(fit_btn)
                    .push(actual_btn)
                    .push(slide_btn)
                    .push(vertical_divider())
                    .push(to_canvas_btn);
            }
        }
        WorkspaceMode::Canvas => {
            let hand_btn = hotkey_tooltip(
                button(icon_with_text(
                    UiIcon::Hand,
                    "Рука",
                    13,
                    12,
                    tone_for(canvas_status.hand_pan_active),
                    is_light,
                ))
                .padding([6, 9])
                .style(dock_button(canvas_status.hand_pan_active))
                .on_press(map_msg(DockAction::ToggleHandPan)),
                "Режим «Рука» (Пробел / H — переключить, Пробел+ЛКМ — временно)",
                tooltip::Position::Top,
            );

            let add_btn = hotkey_tooltip(
                button(icon_with_text(
                    UiIcon::Plus,
                    "Добавить",
                    13,
                    12,
                    IconTone::AdaptivePrimary,
                    is_light,
                ))
                .padding([6, 9])
                .style(dock_button(false))
                .on_press(map_msg(DockAction::AddFilesOrArchives)),
                "Добавить файлы или архив (Ctrl+O)",
                tooltip::Position::Top,
            );

            let notes_btn = hotkey_tooltip(
                button(icon_with_text(
                    UiIcon::Pen,
                    "Пометки",
                    13,
                    12,
                    tone_for(canvas_status.annotations_open),
                    is_light,
                ))
                .padding([6, 9])
                .style(dock_button(canvas_status.annotations_open))
                .on_press(map_msg(DockAction::ToggleAnnotationsBar)),
                "Панель пометок (N / T / A / S / P / E)",
                tooltip::Position::Top,
            );

            let snap_btn = hotkey_tooltip(
                button(icon_with_text(
                    UiIcon::Magnet,
                    "Магниты",
                    13,
                    12,
                    tone_for(canvas_status.magnetic_snap),
                    is_light,
                ))
                .padding([6, 9])
                .style(dock_button(canvas_status.magnetic_snap))
                .on_press(map_msg(DockAction::ToggleMagneticSnap)),
                "Магнитное выравнивание (M)",
                tooltip::Position::Top,
            );

            content = content
                .push(vertical_divider())
                .push(hand_btn)
                .push(add_btn)
                .push(notes_btn)
                .push(snap_btn);

            if canvas_status.item_count > 0 {
                let fit_all_btn = hotkey_tooltip(
                    button(text("Вписать").size(12))
                        .padding([6, 9])
                        .style(dock_button(false))
                        .on_press(map_msg(DockAction::CanvasFitAll)),
                    "Вписать сцену или выделенное (F)",
                    tooltip::Position::Top,
                );

                let export_btn = hotkey_tooltip(
                    button(text("Экспорт").size(12))
                        .padding([6, 11])
                        .style(dock_button(true))
                        .on_press(map_msg(DockAction::OpenExportModal)),
                    "Экспорт и конвертация (Ctrl+E)",
                    tooltip::Position::Top,
                );

                content = content
                    .push(vertical_divider())
                    .push(fit_all_btn)
                    .push(export_btn);
            }
        }
    }

    container(content)
        .padding(Padding::from([6, 10]))
        .style(floating_pill_container)
        .into()
}
