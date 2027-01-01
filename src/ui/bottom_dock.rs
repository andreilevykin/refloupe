use iced::widget::{button, container, row, text};
use iced::{Alignment, Element, Padding};

use crate::ui::icons::{icon_with_text, vertical_divider, IconTone, UiIcon};
use crate::ui::theme::{dock_button, floating_pill_container};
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

    let mode_viewer = button(text("Просмотр").size(13))
        .padding([6, 11])
        .style(dock_button(active_mode == WorkspaceMode::Viewer))
        .on_press(map_msg(DockAction::SwitchMode(WorkspaceMode::Viewer)));

    let mode_canvas = button(text("Холст").size(13))
        .padding([6, 11])
        .style(dock_button(active_mode == WorkspaceMode::Canvas))
        .on_press(map_msg(DockAction::SwitchMode(WorkspaceMode::Canvas)));

    let mut content = row![mode_viewer, mode_canvas]
        .spacing(4)
        .align_y(Alignment::Center);

    match active_mode {
        WorkspaceMode::Viewer => {
            if has_viewer_media {
                let is_fit = zoom_mode == ZoomMode::FitToWindow;
                let is_1to1 = zoom_mode == ZoomMode::Manual && zoom_percent == 100;

                let hand_btn = button(icon_with_text(
                    UiIcon::Hand,
                    "Рука",
                    13,
                    12,
                    tone_for(viewer_hand_pan),
                    is_light,
                ))
                .padding([6, 9])
                .style(dock_button(viewer_hand_pan))
                .on_press(map_msg(DockAction::ToggleHandPan));

                let fit_btn = button(text("Вписать").size(12))
                    .padding([6, 10])
                    .style(dock_button(is_fit))
                    .on_press(map_msg(DockAction::FitToWindow));

                let actual_btn = button(text(if is_1to1 { "100%".to_string() } else { format!("{}%", zoom_percent) }).size(12))
                    .padding([6, 10])
                    .style(dock_button(is_1to1))
                    .on_press(map_msg(DockAction::ActualPixels));

                let slide_btn = button(icon_with_text(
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
                .on_press(map_msg(DockAction::ToggleSlideshow));

                let to_canvas_btn = button(icon_with_text(
                    UiIcon::Plus,
                    "На холст",
                    13,
                    12,
                    IconTone::OnAccentWhite,
                    is_light,
                ))
                .padding([6, 10])
                .style(dock_button(true))
                .on_press(map_msg(DockAction::StageViewerMediaToCanvas));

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
            let hand_btn = button(icon_with_text(
                UiIcon::Hand,
                "Рука",
                13,
                12,
                tone_for(canvas_status.hand_pan_active),
                is_light,
            ))
            .padding([6, 9])
            .style(dock_button(canvas_status.hand_pan_active))
            .on_press(map_msg(DockAction::ToggleHandPan));

            let add_btn = button(icon_with_text(
                UiIcon::Plus,
                "Добавить",
                13,
                12,
                IconTone::AdaptivePrimary,
                is_light,
            ))
            .padding([6, 9])
            .style(dock_button(false))
            .on_press(map_msg(DockAction::AddFilesOrArchives));

            let notes_btn = button(icon_with_text(
                UiIcon::Pen,
                "Пометки",
                13,
                12,
                tone_for(canvas_status.annotations_open),
                is_light,
            ))
            .padding([6, 9])
            .style(dock_button(canvas_status.annotations_open))
            .on_press(map_msg(DockAction::ToggleAnnotationsBar));

            let snap_btn = button(icon_with_text(
                UiIcon::Magnet,
                "Магниты",
                13,
                12,
                tone_for(canvas_status.magnetic_snap),
                is_light,
            ))
            .padding([6, 9])
            .style(dock_button(canvas_status.magnetic_snap))
            .on_press(map_msg(DockAction::ToggleMagneticSnap));

            content = content
                .push(vertical_divider())
                .push(hand_btn)
                .push(add_btn)
                .push(notes_btn)
                .push(snap_btn);

            if canvas_status.item_count > 0 {
                let fit_all_btn = button(text("Вписать").size(12))
                    .padding([6, 9])
                    .style(dock_button(false))
                    .on_press(map_msg(DockAction::CanvasFitAll));

                let export_btn = button(text("Экспорт").size(12))
                    .padding([6, 11])
                    .style(dock_button(true))
                    .on_press(map_msg(DockAction::OpenExportModal));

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
