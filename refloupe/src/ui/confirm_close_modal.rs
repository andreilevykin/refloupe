use iced::alignment::{Horizontal, Vertical};
use iced::widget::{
    button, column, container, horizontal_space, mouse_area, opaque, row, stack, text, Space,
};
use iced::{Alignment, Background, Color, Element, Length, Padding, Theme};

use crate::ui::theme::{dock_button, floating_pill_container, muted_text, primary_text};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmUnsavedKind {
    ExitApp,
    ReplaceScene,
    ClearCanvas,
}

#[derive(Debug, Clone, Copy)]
pub enum ConfirmCloseAction {
    SaveAndProceed,
    DiscardAndProceed,
    Cancel,
}

fn backdrop_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.60))),
        ..Default::default()
    }
}

pub fn view_confirm_close_modal<'a, Message: Clone + 'a>(
    kind: ConfirmUnsavedKind,
    photo_count: usize,
    annotation_count: usize,
    map_msg: fn(ConfirmCloseAction) -> Message,
) -> Element<'a, Message> {
    let (heading, discard_label) = match kind {
        ConfirmUnsavedKind::ExitApp => (
            "Сохранить изменения на холсте перед выходом?",
            "Выйти без сохранения",
        ),
        ConfirmUnsavedKind::ReplaceScene => (
            "Сохранить текущий холст перед открытием другой сцены?",
            "Открыть без сохранения",
        ),
        ConfirmUnsavedKind::ClearCanvas => (
            "Сохранить изменения перед очисткой холста?",
            "Очистить без сохранения",
        ),
    };

    let title = text(heading).size(16).style(primary_text);

    let subtitle = text(format!(
        "На доске {} фото и {} пометок с несохранёнными изменениями. Исходные файлы на диске не затронуты.",
        photo_count, annotation_count
    ))
    .size(12)
    .style(muted_text);

    let cancel_btn = button(text("Отмена").size(13))
        .padding([8, 13])
        .style(dock_button(false))
        .on_press(map_msg(ConfirmCloseAction::Cancel));

    let discard_btn = button(text(discard_label).size(13))
        .padding([8, 13])
        .style(dock_button(false))
        .on_press(map_msg(ConfirmCloseAction::DiscardAndProceed));

    let save_btn = button(text("Сохранить проект (.rfb)").size(13))
        .padding([8, 15])
        .style(dock_button(true))
        .on_press(map_msg(ConfirmCloseAction::SaveAndProceed));

    let actions = row![cancel_btn, horizontal_space(), discard_btn, save_btn]
        .spacing(8)
        .align_y(Alignment::Center);

    let card = container(column![title, subtitle, actions].spacing(14))
        .width(Length::Fixed(505.0))
        .padding(Padding::from([18, 20]))
        .style(floating_pill_container);

    let backdrop = mouse_area(
        container(Space::new(Length::Fill, Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .style(backdrop_style),
    )
    .on_press(map_msg(ConfirmCloseAction::Cancel));

    let modal_layer = container(opaque(card))
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(Horizontal::Center)
        .align_y(Vertical::Center);

    stack![backdrop, modal_layer].into()
}
