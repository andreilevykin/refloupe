use std::path::Path;

use iced::alignment::{Horizontal, Vertical};
use iced::widget::{
    button, column, container, horizontal_space, mouse_area, opaque, row, stack, text, Space,
};
use iced::{Alignment, Background, Color, Element, Length, Padding, Theme};

use crate::io::project_rfb::ProjectStorageMode;
use crate::ui::icons::{icon_only, IconTone, UiIcon};
use crate::ui::theme::{
    accent_badge_container, dock_button, floating_pill_container, muted_text, primary_text,
};

#[derive(Debug, Clone)]
pub enum ProjectModalAction {
    SetStorageMode(ProjectStorageMode),
    QuickSaveRfb,
    SaveRfbAs,
    ExportLegacyPur,
    Close,
}

fn backdrop_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.56))),
        ..Default::default()
    }
}

pub fn view_project_modal<'a, Message: Clone + 'a>(
    storage_mode: ProjectStorageMode,
    current_project_path: Option<&'a Path>,
    photo_count: usize,
    annotation_count: usize,
    is_saving: bool,
    is_light: bool,
    map_msg: fn(ProjectModalAction) -> Message,
) -> Element<'a, Message> {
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
    let embed_sub = text("Автономный контейнер SQLite: удобно переносить на другой ПК, внешние папки не нужны.")
        .size(11);
    let embed_sub_styled: Element<'a, Message> = if embed_active {
        embed_sub.color(Color::from_rgba(1.0, 1.0, 1.0, 0.88)).into()
    } else {
        embed_sub.style(muted_text).into()
    };

    let embed_btn = button(
        column![
            text("Встроить все фото внутрь одного файла (.rfb)").size(13),
            embed_sub_styled,
        ]
        .spacing(2),
    )
    .width(Length::Fill)
    .padding([9, 12])
    .style(dock_button(embed_active))
    .on_press(map_msg(ProjectModalAction::SetStorageMode(
        ProjectStorageMode::EmbedAll,
    )));

    let link_active = storage_mode == ProjectStorageMode::LinkExternal;
    let link_sub = text("Лёгкий файл + встроенные резервные мини-превью: сохраняется мгновенно и не теряет ссылки, даже если диск временно отключён.")
        .size(11);
    let link_sub_styled: Element<'a, Message> = if link_active {
        link_sub.color(Color::from_rgba(1.0, 1.0, 1.0, 0.88)).into()
    } else {
        link_sub.style(muted_text).into()
    };

    let link_btn = button(
        column![
            text("Лёгкий проект со ссылками на диск (.rfb)").size(13),
            link_sub_styled,
        ]
        .spacing(2),
    )
    .width(Length::Fill)
    .padding([9, 12])
    .style(dock_button(link_active))
    .on_press(map_msg(ProjectModalAction::SetStorageMode(
        ProjectStorageMode::LinkExternal,
    )));

    let mut actions = row![].spacing(8).align_y(Alignment::Center);

    let pur_btn = button(text("Экспорт в .pur (Legacy)").size(12))
        .padding([8, 11])
        .style(dock_button(false));

    let save_as_btn = button(text("Сохранить .rfb как...").size(13))
        .padding([8, 13])
        .style(dock_button(current_project_path.is_none()));

    if !is_saving {
        actions = actions.push(pur_btn.on_press(map_msg(ProjectModalAction::ExportLegacyPur)));
        actions = actions.push(horizontal_space());
        actions = actions.push(save_as_btn.on_press(map_msg(ProjectModalAction::SaveRfbAs)));

        if current_project_path.is_some() {
            let quick_btn = button(text("Сохранить (Ctrl+S)").size(13))
                .padding([8, 15])
                .style(dock_button(true))
                .on_press(map_msg(ProjectModalAction::QuickSaveRfb));
            actions = actions.push(quick_btn);
        }
    } else {
        actions = actions
            .push(horizontal_space())
            .push(text("Запись проекта...").size(13).style(muted_text));
    }

    let body = column![
        header,
        row![
            text(current_file_note).size(12).style(muted_text),
            horizontal_space(),
            summary_badge
        ]
        .align_y(Alignment::Center),
        embed_btn,
        link_btn,
        actions,
    ]
    .spacing(12);

    let card = container(body)
        .width(Length::Fixed(495.0))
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
