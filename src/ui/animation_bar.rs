use iced::widget::{button, container, row, slider, text, tooltip};
use iced::{Alignment, Element, Length, Padding};

use crate::ui::icons::{icon_only, icon_with_text, IconTone, UiIcon};
use crate::ui::theme::{dock_button, floating_pill_container, hotkey_tooltip};
use crate::viewer::animation::AnimationPlayer;

#[derive(Debug, Clone)]
pub enum AnimBarAction {
    TogglePlay,
    StepPrev,
    StepNext,
    Seek(usize),
}

pub fn view_animation_bar<'a, Message: Clone + 'a>(
    player: &'a AnimationPlayer,
    is_light: bool,
    map_msg: fn(AnimBarAction) -> Message,
) -> Element<'a, Message> {
    let total = player.frame_count().max(1);
    let current = player.current_frame.min(total - 1);

    let (play_icon, play_label, play_tone, play_tip) = if player.playing {
        (
            UiIcon::Pause,
            "Пауза",
            IconTone::OnAccentWhite,
            "Пауза анимации (Пробел)",
        )
    } else {
        (
            UiIcon::Play,
            "Пуск",
            IconTone::AdaptivePrimary,
            "Запустить анимацию (Пробел)",
        )
    };
    let play_btn = hotkey_tooltip(
        button(icon_with_text(
            play_icon, play_label, 13, 12, play_tone, is_light,
        ))
        .padding([4, 10])
        .style(dock_button(player.playing))
        .on_press(map_msg(AnimBarAction::TogglePlay)),
        play_tip,
        tooltip::Position::Top,
    );

    let prev_btn = hotkey_tooltip(
        button(icon_only(
            UiIcon::StepPrev,
            14,
            IconTone::AdaptivePrimary,
            is_light,
        ))
        .padding([5, 8])
        .style(dock_button(false))
        .on_press(map_msg(AnimBarAction::StepPrev)),
        "Предыдущий кадр анимации",
        tooltip::Position::Top,
    );

    let next_btn = hotkey_tooltip(
        button(icon_only(
            UiIcon::StepNext,
            14,
            IconTone::AdaptivePrimary,
            is_light,
        ))
        .padding([5, 8])
        .style(dock_button(false))
        .on_press(map_msg(AnimBarAction::StepNext)),
        "Следующий кадр анимации",
        tooltip::Position::Top,
    );

    let max_idx = (total - 1) as f32;
    let frame_slider = slider(0.0..=max_idx, current as f32, move |val| {
        map_msg(AnimBarAction::Seek(val.round() as usize))
    })
    .width(Length::Fixed(180.0));

    let counter = text(format!("Кадр {} / {}", current + 1, total))
        .size(12)
        .style(crate::ui::theme::muted_text);

    let bar = row![play_btn, prev_btn, frame_slider, next_btn, counter]
        .spacing(8)
        .align_y(Alignment::Center);

    container(bar)
        .padding(Padding::from([5, 10]))
        .style(floating_pill_container)
        .into()
}
