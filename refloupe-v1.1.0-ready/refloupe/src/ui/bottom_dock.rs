use iced::widget::{button, container, mouse_area, row, text};
use iced::{Alignment, Element, Padding};

use crate::canvas::layout::ArrangePreset;
use crate::io::dedup::DedupMode;
use crate::io::settings::CanvasInputMode;
use crate::ui::icons::{
    icon_only, icon_with_text, vertical_divider, IconTone, UiIcon,
};
use crate::ui::theme::{dock_button, floating_pill_container, pill_chip_container};
use crate::viewer::viewport::ZoomMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceMode {
    Viewer,
    Canvas,
    Annotations,
}

impl WorkspaceMode {
    pub fn next_tab(self) -> Self {
        match self {
            WorkspaceMode::Viewer => WorkspaceMode::Canvas,
            WorkspaceMode::Canvas => WorkspaceMode::Annotations,
            WorkspaceMode::Annotations => WorkspaceMode::Viewer,
        }
    }
}

#[derive(Debug, Clone)]
pub enum DockAction {
    SwitchMode(WorkspaceMode),
    // Команды режима Просмотрщика
    StageViewerMediaToCanvas,
    FitToWindow,
    ActualPixels,
    ToggleSlideshow,
    // Общая навигация («Рука» + режим тачпада)
    ToggleHandPan,
    CycleInputMode,
    // Быстрое вытаскивание стикера прямо с дока Холста
    BeginStickyDrag,
    // Команды Бесконечного холста
    AddFilesOrArchives,
    CanvasFitAll,
    CanvasArrange(ArrangePreset),
    ToggleMagneticSnap,
    ToggleCropMode,
    RotateCw90,
    FlipHorizontal,
    FlipVertical,
    ResetTransforms,
    CycleDedupMode,
    OpenExportModal,
    OpenBatchExportModal,
}

/// Сводное состояние холста для компактного отображения контекстных кнопок в нижнем доке.
#[derive(Debug, Clone, Copy)]
pub struct CanvasDockStatus {
    pub item_count: usize,
    pub selected_count: usize,
    pub hand_pan_active: bool,
    pub magnetic_snap: bool,
    pub crop_active: bool,
    pub has_transforms: bool,
    pub dedup_mode: DedupMode,
    pub input_mode: CanvasInputMode,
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

    let mode_notes = button(text("Пометки").size(13))
        .padding([6, 11])
        .style(dock_button(active_mode == WorkspaceMode::Annotations))
        .on_press(map_msg(DockAction::SwitchMode(WorkspaceMode::Annotations)));

    let mut content = row![mode_viewer, mode_canvas, mode_notes]
        .spacing(4)
        .align_y(Alignment::Center);

    if active_mode == WorkspaceMode::Viewer {
        if has_viewer_media {
            let is_fit = zoom_mode == ZoomMode::FitToWindow;
            let is_1to1 = zoom_mode == ZoomMode::Manual && zoom_percent == 100;

            let hand_btn = button(icon_with_text(
                UiIcon::Hand,
                "Рука",
                14,
                12,
                tone_for(viewer_hand_pan),
                is_light,
            ))
            .padding([6, 9])
            .style(dock_button(viewer_hand_pan))
            .on_press(map_msg(DockAction::ToggleHandPan));

            let fit_btn = button(text("Вписать").size(13))
                .padding([6, 10])
                .style(dock_button(is_fit))
                .on_press(map_msg(DockAction::FitToWindow));

            let actual_btn = button(text("1:1").size(13))
                .padding([6, 10])
                .style(dock_button(is_1to1))
                .on_press(map_msg(DockAction::ActualPixels));

            let slide_label = if slideshow_active {
                "Пауза шоу"
            } else {
                "Слайд-шоу"
            };
            let slide_btn = button(text(slide_label).size(13))
                .padding([6, 11])
                .style(dock_button(slideshow_active))
                .on_press(map_msg(DockAction::ToggleSlideshow));

            let send_to_canvas_btn = button(icon_with_text(
                UiIcon::Plus,
                "На холст",
                13,
                12,
                IconTone::OnAccentWhite,
                is_light,
            ))
            .padding([6, 11])
            .style(dock_button(true))
            .on_press(map_msg(DockAction::StageViewerMediaToCanvas));

            let input_btn = button(text(canvas_status.input_mode.dock_label()).size(12))
                .padding([6, 9])
                .style(dock_button(
                    canvas_status.input_mode != CanvasInputMode::Auto,
                ))
                .on_press(map_msg(DockAction::CycleInputMode));

            let batch_viewer_btn = button(icon_with_text(
                UiIcon::Folder,
                "Пакетно",
                13,
                12,
                IconTone::AdaptivePrimary,
                is_light,
            ))
            .padding([6, 10])
            .style(dock_button(false))
            .on_press(map_msg(DockAction::OpenBatchExportModal));

            content = content
                .push(vertical_divider())
                .push(hand_btn)
                .push(fit_btn)
                .push(actual_btn)
                .push(slide_btn)
                .push(vertical_divider())
                .push(input_btn)
                .push(batch_viewer_btn)
                .push(send_to_canvas_btn);
        }
    } else {
        let hand_btn = button(icon_with_text(
            UiIcon::Hand,
            "Рука",
            14,
            12,
            tone_for(canvas_status.hand_pan_active),
            is_light,
        ))
        .padding([6, 9])
        .style(dock_button(canvas_status.hand_pan_active))
        .on_press(map_msg(DockAction::ToggleHandPan));

        let add_btn = button(icon_with_text(
            UiIcon::Plus,
            "Архив / Фото",
            13,
            12,
            IconTone::AdaptivePrimary,
            is_light,
        ))
        .padding([6, 9])
        .style(dock_button(false))
        .on_press(map_msg(DockAction::AddFilesOrArchives));

        let sticky_drag_chip = mouse_area(
            container(icon_with_text(
                UiIcon::Sticky,
                "Стикер",
                13,
                12,
                IconTone::AdaptivePrimary,
                is_light,
            ))
            .padding([6, 9])
            .style(pill_chip_container(false)),
        )
        .on_press(map_msg(DockAction::BeginStickyDrag));

        let snap_label = if canvas_status.magnetic_snap {
            "Магниты"
        } else {
            "Магниты: выкл"
        };
        let snap_btn = button(text(snap_label).size(12))
            .padding([6, 9])
            .style(dock_button(canvas_status.magnetic_snap))
            .on_press(map_msg(DockAction::ToggleMagneticSnap));

        content = content
            .push(vertical_divider())
            .push(hand_btn)
            .push(add_btn)
            .push(sticky_drag_chip)
            .push(snap_btn);

        if canvas_status.item_count > 0 {
            let fit_all_btn = button(text("Вписать").size(12))
                .padding([6, 8])
                .style(dock_button(false))
                .on_press(map_msg(DockAction::CanvasFitAll));

            let grid_btn = button(text("Сетка").size(12))
                .padding([6, 8])
                .style(dock_button(false))
                .on_press(map_msg(DockAction::CanvasArrange(
                    ArrangePreset::CompactGrid,
                )));

            let row_btn = button(text("В ряд").size(12))
                .padding([6, 8])
                .style(dock_button(false))
                .on_press(map_msg(DockAction::CanvasArrange(
                    ArrangePreset::HorizontalRow,
                )));

            let col_btn = button(text("Колонка").size(12))
                .padding([6, 8])
                .style(dock_button(false))
                .on_press(map_msg(DockAction::CanvasArrange(
                    ArrangePreset::VerticalColumn,
                )));

            let height_btn = button(text("Высота =").size(12))
                .padding([6, 8])
                .style(dock_button(false))
                .on_press(map_msg(DockAction::CanvasArrange(
                    ArrangePreset::MatchHeight,
                )));

            let width_btn = button(text("Ширина =").size(12))
                .padding([6, 8])
                .style(dock_button(false))
                .on_press(map_msg(DockAction::CanvasArrange(
                    ArrangePreset::MatchWidth,
                )));

            content = content
                .push(fit_all_btn)
                .push(grid_btn)
                .push(row_btn)
                .push(col_btn)
                .push(height_btn)
                .push(width_btn);
        }

        if canvas_status.selected_count > 0 {
            content = content.push(vertical_divider());

            if canvas_status.selected_count == 1 {
                let crop_btn = button(icon_with_text(
                    UiIcon::Crop,
                    "Обрезка",
                    13,
                    12,
                    tone_for(canvas_status.crop_active),
                    is_light,
                ))
                .padding([6, 9])
                .style(dock_button(canvas_status.crop_active))
                .on_press(map_msg(DockAction::ToggleCropMode));
                content = content.push(crop_btn);
            }

            let rot_btn = button(icon_with_text(
                UiIcon::RotateCw,
                "90°",
                13,
                12,
                IconTone::AdaptivePrimary,
                is_light,
            ))
            .padding([6, 8])
            .style(dock_button(false))
            .on_press(map_msg(DockAction::RotateCw90));

            let flip_h_btn = button(icon_only(
                UiIcon::FlipH,
                14,
                IconTone::AdaptivePrimary,
                is_light,
            ))
            .padding([6, 8])
            .style(dock_button(false))
            .on_press(map_msg(DockAction::FlipHorizontal));

            let flip_v_btn = button(icon_only(
                UiIcon::FlipV,
                14,
                IconTone::AdaptivePrimary,
                is_light,
            ))
            .padding([6, 8])
            .style(dock_button(false))
            .on_press(map_msg(DockAction::FlipVertical));

            content = content.push(rot_btn).push(flip_h_btn).push(flip_v_btn);

            if canvas_status.has_transforms {
                let reset_btn = button(text("Сброс").size(12))
                    .padding([6, 8])
                    .style(dock_button(false))
                    .on_press(map_msg(DockAction::ResetTransforms));
                content = content.push(reset_btn);
            }
        }

        let input_btn = button(text(canvas_status.input_mode.dock_label()).size(12))
            .padding([6, 8])
            .style(dock_button(
                canvas_status.input_mode != CanvasInputMode::Auto,
            ))
            .on_press(map_msg(DockAction::CycleInputMode));

        let dedup_btn = button(text(canvas_status.dedup_mode.dock_label()).size(12))
            .padding([6, 9])
            .style(dock_button(canvas_status.dedup_mode.is_enabled()))
            .on_press(map_msg(DockAction::CycleDedupMode));

        content = content
            .push(vertical_divider())
            .push(input_btn)
            .push(dedup_btn);

        if canvas_status.item_count > 0 {
            let export_btn = button(text("Экспорт").size(12))
                .padding([6, 11])
                .style(dock_button(true))
                .on_press(map_msg(DockAction::OpenExportModal));
            content = content.push(export_btn);
        }
    }

    container(content)
        .padding(Padding::from([6, 8]))
        .style(floating_pill_container)
        .into()
}
