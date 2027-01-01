use iced::alignment::{Horizontal, Vertical};
use iced::widget::{button, column, container, horizontal_space, opaque, row, stack, text, Space};
use iced::{Alignment, Background, Color, Element, Length, Padding, Theme};

use crate::canvas::importer::{ImportPauseInfo, ImportResumeDecision};
use crate::io::format_file_size;
use crate::ui::icons::{icon_only, IconTone, UiIcon};
use crate::ui::theme::{
    accent_badge_container, dock_button, floating_pill_container, muted_text, primary_text,
};

fn backdrop_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.58))),
        ..Default::default()
    }
}

/// Модальное окно авто-паузы потокового импорта, когда общий объём найденных картинок превышает порог (по умолчанию 8 ГБ).
pub fn view_import_scope_modal<'a, Message: Clone + 'a>(
    info: &ImportPauseInfo,
    is_light: bool,
    map_msg: fn(ImportResumeDecision) -> Message,
) -> Element<'a, Message> {
    let header = row![
        text("Большой объём загрузки")
            .size(15)
            .style(primary_text),
        horizontal_space(),
        container(text(format_file_size(info.total_bytes)).size(11))
            .padding([3, 8])
            .style(accent_badge_container),
        button(icon_only(
            UiIcon::Close,
            14,
            IconTone::AdaptivePrimary,
            is_light,
        ))
        .padding([4, 8])
        .style(dock_button(false))
        .on_press(map_msg(ImportResumeDecision::Cancel)),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    let limit_label = format_file_size(info.threshold_bytes);
    let summary_text = format!(
        "Найдено {} фото общим весом {} (порог авто-паузы: {}). Уже обработано: {} фото.",
        info.total_files,
        format_file_size(info.total_bytes),
        limit_label,
        info.already_admitted,
    );

    let note_text = "Папки и архивы разбираются по отдельным картинкам — при ограничении импорт остановится ровно на нужном кадре внутри папки или архива, не выбрасывая их целиком.";

    let btn_load_all = button(text(format!("Загрузить всё ({} фото)", info.total_files)).size(12))
        .width(Length::Fill)
        .padding([8, 12])
        .style(dock_button(true))
        .on_press(map_msg(ImportResumeDecision::LoadAll));

    let btn_limit_bytes = button(
        text(format!(
            "В пределах {} ({} фото)",
            limit_label, info.fits_in_threshold_files
        ))
        .size(12),
    )
    .width(Length::Fill)
    .padding([8, 12])
    .style(dock_button(false))
    .on_press(map_msg(ImportResumeDecision::LimitToThresholdBytes));

    let first_n = 200usize.min(info.total_files);
    let btn_first_200 = button(text(format!("Первые {} фото", first_n)).size(12))
        .width(Length::Fill)
        .padding([7, 12])
        .style(dock_button(false))
        .on_press(map_msg(ImportResumeDecision::LimitToFirstCount(first_n)));

    let btn_cancel = button(text("Отмена (Esc)").size(12))
        .width(Length::Fill)
        .padding([7, 12])
        .style(dock_button(false))
        .on_press(map_msg(ImportResumeDecision::Cancel));

    let card = container(
        column![
            header,
            text(summary_text).size(13).style(primary_text),
            text(note_text).size(11).style(muted_text),
            btn_load_all,
            btn_limit_bytes,
            row![btn_first_200, btn_cancel].spacing(8),
        ]
        .spacing(10),
    )
    .width(Length::Fixed(440.0))
    .padding(Padding::from([16, 18]))
    .style(floating_pill_container);

    let backdrop = container(Space::new(Length::Fill, Length::Fill))
        .width(Length::Fill)
        .height(Length::Fill)
        .style(backdrop_style);

    let modal_layer = container(opaque(card))
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(Horizontal::Center)
        .align_y(Vertical::Center);

    stack![backdrop, modal_layer].into()
}
