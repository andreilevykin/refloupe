use std::path::Path;

use iced::alignment::{Horizontal, Vertical};
use iced::widget::{
    button, column, container, horizontal_space, mouse_area, opaque, row, stack, text, Space,
};
use iced::{Alignment, Background, Color, Element, Length, Padding, Theme};

use crate::canvas::importer::ImportProgressTracker;
use crate::io::project_rfb::ProjectStorageMode;
use crate::ui::icons::{icon_only, icon_with_text, IconTone, UiIcon};
use crate::ui::theme::{
    accent_badge_container, dock_button, floating_pill_container, muted_text, primary_text,
    progress_fill_container, progress_track_container,
};

#[derive(Debug, Clone)]
pub enum ProjectModalAction {
    SetStorageMode(ProjectStorageMode),
    ToggleStripMetadata,
    ToggleMaxCompression,
    ExtractAllOriginals,
    QuickSaveRfb,
    SaveRfbAs,
    ExportLegacyPur,
    CancelSave,
    Close,
}

fn backdrop_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.56))),
        ..Default::default()
    }
}

#[allow(clippy::too_many_arguments)]
pub fn view_project_modal<'a, Message: Clone + 'a>(
    storage_mode: ProjectStorageMode,
    strip_metadata: bool,
    max_compression: bool,
    current_project_path: Option<&'a Path>,
    photo_count: usize,
    annotation_count: usize,
    save_tracker: Option<&'a ImportProgressTracker>,
    is_light: bool,
    map_msg: fn(ProjectModalAction) -> Message,
) -> Element<'a, Message> {
    let is_saving = save_tracker.is_some();

    let header = row![
        text("Сохранение проекта сцены")
            .size(16)
            .style(primary_text),
        horizontal_space(),
        button(icon_only(
            UiIcon::Close,
            14,
            IconTone::AdaptivePrimary,
            is_light
        ))
        .padding([5, 8])
        .style(dock_button(false))
        .on_press(map_msg(ProjectModalAction::Close)),
    ]
    .align_y(Alignment::Center);

    let summary_badge = container(
        text(format!(
            "На доске: {} фото · {} пометок",
            photo_count, annotation_count
        ))
        .size(12),
    )
    .padding([3, 9])
    .style(accent_badge_container);

    let current_file_note = if let Some(p) = current_project_path {
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("project.rfb");
        format!("Текущий файл: {}", name)
    } else {
        "Новый проект (ещё не сохранён на диск)".to_string()
    };

    let embed_active = storage_mode == ProjectStorageMode::EmbedAll;
    let embed_sub = text("Автономный SQLite без потери пикселей и дублей: быстрое потоковое сохранение, удобно переносить на другой ПК.")
        .size(11);
    let embed_sub_styled: Element<'a, Message> = if embed_active {
        embed_sub.color(Color::from_rgba(1.0, 1.0, 1.0, 0.88)).into()
    } else {
        embed_sub.style(muted_text).into()
    };

    let mut embed_btn = button(
        column![
            text("Встроить все фото без потерь в один файл (.rfb)").size(13),
            embed_sub_styled,
        ]
        .spacing(2),
    )
    .width(Length::Fill)
    .padding([9, 12])
    .style(dock_button(embed_active));
    if !is_saving {
        embed_btn = embed_btn.on_press(map_msg(ProjectModalAction::SetStorageMode(
            ProjectStorageMode::EmbedAll,
        )));
    }

    let link_active = storage_mode == ProjectStorageMode::LinkExternal;
    let link_sub = text("Лёгкий файл + компактные резервные мини-превью 64 px: сохраняется мгновенно и не теряет ссылки, даже если диск временно отключён.")
        .size(11);
    let link_sub_styled: Element<'a, Message> = if link_active {
        link_sub.color(Color::from_rgba(1.0, 1.0, 1.0, 0.88)).into()
    } else {
        link_sub.style(muted_text).into()
    };

    let mut link_btn = button(
        column![
            text("Лёгкий проект со ссылками на диск (.rfb)").size(13),
            link_sub_styled,
        ]
        .spacing(2),
    )
    .width(Length::Fill)
    .padding([9, 12])
    .style(dock_button(link_active));
    if !is_saving {
        link_btn = link_btn.on_press(map_msg(ProjectModalAction::SetStorageMode(
            ProjectStorageMode::LinkExternal,
        )));
    }

    let strip_state_label = if strip_metadata { "Вкл" } else { "Выкл" };
    let mut strip_btn = button(text(strip_state_label).size(12))
        .padding([6, 12])
        .style(dock_button(strip_metadata));
    if !is_saving {
        strip_btn = strip_btn.on_press(map_msg(ProjectModalAction::ToggleStripMetadata));
    }
    let strip_row = row![
        column![
            text("Убирать скрытый мусор метаданных (EXIF / XMP / Photoshop)")
                .size(12)
                .style(primary_text),
            text("Срезает служебные превью и историю правок в JPG/PNG без перекодирования пикселей.")
                .size(11)
                .style(muted_text),
        ]
        .spacing(2)
        .width(Length::Fill),
        strip_btn,
    ]
    .spacing(10)
    .align_y(Alignment::Center);

    let max_comp_label = if max_compression { "Вкл" } else { "Выкл" };
    let mut max_comp_btn = button(text(max_comp_label).size(12))
        .padding([6, 12])
        .style(dock_button(max_compression));
    if !is_saving {
        max_comp_btn = max_comp_btn.on_press(map_msg(ProjectModalAction::ToggleMaxCompression));
    }
    let max_comp_row = row![
        column![
            text("Максимальное сжатие (дольше)")
                .size(12)
                .style(primary_text),
            text("Перекодирует PNG в Lossless WebP и сжимает Zstd-9 (меньше файл, но заметно дольше сохранение).")
                .size(11)
                .style(muted_text),
        ]
        .spacing(2)
        .width(Length::Fill),
        max_comp_btn,
    ]
    .spacing(10)
    .align_y(Alignment::Center);

    let mut utility_row = row![].spacing(8).align_y(Alignment::Center);
    if !is_saving {
        if photo_count > 0 {
            let extract_btn = button(text("Извлечь все оригиналы в папку...").size(12))
                .padding([7, 11])
                .style(dock_button(false))
                .on_press(map_msg(ProjectModalAction::ExtractAllOriginals));
            utility_row = utility_row.push(extract_btn);
        }
        let pur_btn = button(text("Экспорт в .pur (Legacy)").size(12))
            .padding([7, 11])
            .style(dock_button(false))
            .on_press(map_msg(ProjectModalAction::ExportLegacyPur));
        utility_row = utility_row.push(horizontal_space()).push(pur_btn);
    }

    let mut body = column![
        header,
        row![
            text(current_file_note).size(12).style(muted_text),
            horizontal_space(),
            summary_badge
        ]
        .align_y(Alignment::Center),
        embed_btn,
        link_btn,
    ]
    .spacing(11);

    if embed_active {
        body = body.push(strip_row).push(max_comp_row);
    }

    if let Some(tracker) = save_tracker {
        let (phase, done, total) = tracker.snapshot();
        let (frac, stats_text) = if total > 0 {
            let f = (done as f32 / total as f32).clamp(0.0, 1.0);
            let pct = (f * 100.0).round() as u32;
            (f, format!("{} / {} ({}%)", done.min(total), total, pct))
        } else {
            (0.14, "Подготовка...".to_string())
        };
        let bar_w = 480.0f32;
        let fill_w = (bar_w * frac).max(6.0).min(bar_w);

        let track = container(
            container(Space::new(Length::Fixed(fill_w), Length::Fixed(8.0)))
                .width(Length::Fixed(fill_w))
                .height(Length::Fixed(8.0))
                .style(progress_fill_container),
        )
        .width(Length::Fixed(bar_w))
        .height(Length::Fixed(8.0))
        .style(progress_track_container);

        let cancel_btn = button(icon_with_text(
            UiIcon::Close,
            "Отменить",
            13,
            12,
            IconTone::AdaptivePrimary,
            is_light,
        ))
        .padding([7, 13])
        .style(dock_button(false))
        .on_press(map_msg(ProjectModalAction::CancelSave));

        body = body.push(
            column![
                row![
                    text(phase).size(12).style(primary_text),
                    horizontal_space(),
                    text(stats_text).size(12).style(primary_text),
                ]
                .align_y(Alignment::Center),
                track,
                row![
                    text("При отмене старый файл проекта на диске останется нетронутым.")
                        .size(11)
                        .style(muted_text),
                    horizontal_space(),
                    cancel_btn,
                ]
                .align_y(Alignment::Center),
            ]
            .spacing(8),
        );
    } else {
        body = body.push(utility_row);

        let mut actions = row![].spacing(8).align_y(Alignment::Center);
        let save_as_btn = button(text("Сохранить .rfb как...").size(13))
            .padding([8, 13])
            .style(dock_button(current_project_path.is_none()))
            .on_press(map_msg(ProjectModalAction::SaveRfbAs));
        actions = actions.push(horizontal_space()).push(save_as_btn);

        if current_project_path.is_some() {
            let quick_btn = button(text("Сохранить (Ctrl+S)").size(13))
                .padding([8, 15])
                .style(dock_button(true))
                .on_press(map_msg(ProjectModalAction::QuickSaveRfb));
            actions = actions.push(quick_btn);
        }
        body = body.push(actions);
    }

    let card = container(body)
        .width(Length::Fixed(520.0))
        .padding(Padding::from([18, 20]))
        .style(floating_pill_container);

    let backdrop = mouse_area(
        container(Space::new(Length::Fill, Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .style(backdrop_style),
    )
    .on_press(map_msg(ProjectModalAction::Close));

    let modal_layer = container(opaque(card))
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(Horizontal::Center)
        .align_y(Vertical::Center);

    stack![backdrop, modal_layer].into()
}
