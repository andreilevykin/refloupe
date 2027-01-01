use iced::widget::{button, container, text, tooltip};
use iced::{Background, Border, Color, Element, Shadow, Theme, Vector};

use crate::io::settings::AppThemeMode;

pub const BG_WORKSPACE: Color = Color::from_rgb(0.086, 0.086, 0.094);
pub const BG_FLOATING_PANEL: Color = Color::from_rgba(0.133, 0.133, 0.149, 0.96);
pub const BG_TOP_BAR: Color = Color::from_rgba(0.092, 0.094, 0.108, 0.985);

pub const ACCENT_PRIMARY: Color = Color::from_rgb(0.298, 0.545, 0.961);
pub const ACCENT_BADGE_BG: Color = Color::from_rgba(0.298, 0.545, 0.961, 0.22);
pub const BORDER_SUBTLE: Color = Color::from_rgba(1.0, 1.0, 1.0, 0.11);

pub const TEXT_PRIMARY: Color = Color::from_rgb(0.94, 0.94, 0.96);
pub const TEXT_MUTED: Color = Color::from_rgb(0.63, 0.65, 0.71);

const LIGHT_BG_WORKSPACE: Color = Color::from_rgb(0.945, 0.950, 0.965);
const LIGHT_BG_FLOATING: Color = Color::from_rgba(0.985, 0.988, 0.995, 0.97);
const LIGHT_BG_TOP_BAR: Color = Color::from_rgba(0.962, 0.968, 0.982, 0.985);
const LIGHT_TEXT_PRIMARY: Color = Color::from_rgb(0.10, 0.11, 0.14);
const LIGHT_TEXT_MUTED: Color = Color::from_rgb(0.38, 0.40, 0.46);
const LIGHT_BORDER_SUBTLE: Color = Color::from_rgba(0.0, 0.0, 0.0, 0.13);

const STUDIO_GRAY_WORKSPACE: Color = Color::from_rgb(0.46, 0.46, 0.48);

pub fn is_light_theme(theme: &Theme) -> bool {
    theme.palette().background.r > 0.72
}

pub fn refloupe_theme_for(mode: AppThemeMode) -> Theme {
    match mode {
        AppThemeMode::Dark => Theme::custom(
            "RefLoupe Dark".to_string(),
            iced::theme::Palette {
                background: BG_WORKSPACE,
                text: TEXT_PRIMARY,
                primary: ACCENT_PRIMARY,
                success: Color::from_rgb8(0x34, 0xD3, 0x99),
                danger: Color::from_rgb8(0xF8, 0x71, 0x71),
            },
        ),
        AppThemeMode::NeutralGray => Theme::custom(
            "RefLoupe Studio 50%".to_string(),
            iced::theme::Palette {
                background: STUDIO_GRAY_WORKSPACE,
                text: TEXT_PRIMARY,
                primary: ACCENT_PRIMARY,
                success: Color::from_rgb8(0x34, 0xD3, 0x99),
                danger: Color::from_rgb8(0xF8, 0x71, 0x71),
            },
        ),
        AppThemeMode::Light => Theme::custom(
            "RefLoupe Light".to_string(),
            iced::theme::Palette {
                background: LIGHT_BG_WORKSPACE,
                text: LIGHT_TEXT_PRIMARY,
                primary: ACCENT_PRIMARY,
                success: Color::from_rgb8(0x10, 0xB9, 0x81),
                danger: Color::from_rgb8(0xEF, 0x44, 0x44),
            },
        ),
    }
}

pub fn primary_text(theme: &Theme) -> text::Style {
    text::Style {
        color: Some(if is_light_theme(theme) {
            LIGHT_TEXT_PRIMARY
        } else {
            TEXT_PRIMARY
        }),
    }
}

pub fn muted_text(theme: &Theme) -> text::Style {
    text::Style {
        color: Some(if is_light_theme(theme) {
            LIGHT_TEXT_MUTED
        } else {
            TEXT_MUTED
        }),
    }
}

pub fn workspace_container(theme: &Theme) -> container::Style {
    let pal = theme.palette();
    container::Style {
        background: Some(Background::Color(pal.background)),
        text_color: Some(pal.text),
        ..Default::default()
    }
}

pub fn floating_pill_container(theme: &Theme) -> container::Style {
    let light = is_light_theme(theme);
    container::Style {
        background: Some(Background::Color(if light {
            LIGHT_BG_FLOATING
        } else {
            BG_FLOATING_PANEL
        })),
        text_color: Some(if light {
            LIGHT_TEXT_PRIMARY
        } else {
            TEXT_PRIMARY
        }),
        border: Border {
            color: if light {
                LIGHT_BORDER_SUBTLE
            } else {
                BORDER_SUBTLE
            },
            width: 1.0,
            radius: 12.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, if light { 0.14 } else { 0.44 }),
            offset: Vector::new(0.0, 6.0),
            blur_radius: 18.0,
        },
    }
}

pub fn top_bar_container(theme: &Theme) -> container::Style {
    let light = is_light_theme(theme);
    container::Style {
        background: Some(Background::Color(if light {
            LIGHT_BG_TOP_BAR
        } else {
            BG_TOP_BAR
        })),
        text_color: Some(if light {
            LIGHT_TEXT_PRIMARY
        } else {
            TEXT_PRIMARY
        }),
        border: Border {
            color: if light {
                LIGHT_BORDER_SUBTLE
            } else {
                BORDER_SUBTLE
            },
            width: 1.0,
            radius: 0.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, if light { 0.08 } else { 0.30 }),
            offset: Vector::new(0.0, 2.0),
            blur_radius: 8.0,
        },
    }
}

pub fn side_drawer_container(theme: &Theme) -> container::Style {
    let light = is_light_theme(theme);
    container::Style {
        background: Some(Background::Color(if light {
            Color::from_rgba(0.98, 0.985, 0.995, 0.985)
        } else {
            Color::from_rgba(0.125, 0.125, 0.141, 0.98)
        })),
        text_color: Some(if light {
            LIGHT_TEXT_PRIMARY
        } else {
            TEXT_PRIMARY
        }),
        border: Border {
            color: if light {
                LIGHT_BORDER_SUBTLE
            } else {
                BORDER_SUBTLE
            },
            width: 1.0,
            radius: 12.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, if light { 0.16 } else { 0.48 }),
            offset: Vector::new(-4.0, 4.0),
            blur_radius: 20.0,
        },
    }
}

pub fn accent_badge_container(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(ACCENT_BADGE_BG)),
        text_color: Some(ACCENT_PRIMARY),
        border: Border {
            color: Color::from_rgba(0.298, 0.545, 0.961, 0.40),
            width: 1.0,
            radius: 6.0.into(),
        },
        ..Default::default()
    }
}

pub fn pill_chip_container(active: bool) -> impl Fn(&Theme) -> container::Style {
    move |theme: &Theme| {
        let light = is_light_theme(theme);
        let (bg, fg) = if active {
            (Some(Background::Color(ACCENT_PRIMARY)), Color::WHITE)
        } else {
            let tint = if light { 0.0 } else { 1.0 };
            (
                Some(Background::Color(Color::from_rgba(tint, tint, tint, 0.04))),
                if light { LIGHT_TEXT_MUTED } else { TEXT_MUTED },
            )
        };
        container::Style {
            background: bg,
            text_color: Some(fg),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 8.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn progress_track_container(theme: &Theme) -> container::Style {
    let light = is_light_theme(theme);
    let tint = if light { 0.0 } else { 1.0 };
    container::Style {
        background: Some(Background::Color(Color::from_rgba(tint, tint, tint, 0.12))),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 4.0.into(),
        },
        ..Default::default()
    }
}

pub fn progress_fill_container(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(ACCENT_PRIMARY)),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 4.0.into(),
        },
        ..Default::default()
    }
}

pub fn dock_button(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme: &Theme, status: button::Status| {
        let light = is_light_theme(theme);
        let fg_primary = if light { LIGHT_TEXT_PRIMARY } else { TEXT_PRIMARY };
        let fg_muted = if light { LIGHT_TEXT_MUTED } else { TEXT_MUTED };

        let (bg, fg) = if active {
            let shade = match status {
                button::Status::Hovered => Color::from_rgb(0.35, 0.59, 0.98),
                button::Status::Pressed => Color::from_rgb(0.24, 0.48, 0.89),
                _ => ACCENT_PRIMARY,
            };
            (Some(Background::Color(shade)), Color::WHITE)
        } else {
            let hover_alpha = if light { 0.07 } else { 0.08 };
            let press_alpha = if light { 0.12 } else { 0.13 };
            let tint = if light { 0.0 } else { 1.0 };

            match status {
                button::Status::Hovered => (
                    Some(Background::Color(Color::from_rgba(tint, tint, tint, hover_alpha))),
                    fg_primary,
                ),
                button::Status::Pressed => (
                    Some(Background::Color(Color::from_rgba(tint, tint, tint, press_alpha))),
                    fg_primary,
                ),
                button::Status::Disabled => (None, Color::from_rgba(0.5, 0.5, 0.55, 0.35)),
                button::Status::Active => (None, fg_muted),
            }
        };

        button::Style {
            background: bg,
            text_color: fg,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 8.0.into(),
            },
            shadow: Shadow::default(),
        }
    }
}

pub fn menu_item_button(theme: &Theme, status: button::Status) -> button::Style {
    let light = is_light_theme(theme);
    let tint = if light { 0.0 } else { 1.0 };
    let bg = match status {
        button::Status::Hovered => Some(Background::Color(Color::from_rgba(tint, tint, tint, 0.08))),
        button::Status::Pressed => Some(Background::Color(Color::from_rgba(tint, tint, tint, 0.13))),
        _ => None,
    };

    button::Style {
        background: bg,
        text_color: if light { LIGHT_TEXT_PRIMARY } else { TEXT_PRIMARY },
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 7.0.into(),
        },
        shadow: Shadow::default(),
    }
}

pub fn color_swatch_button(
    swatch_color: Color,
    selected: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme: &Theme, status: button::Status| {
        let light = is_light_theme(theme);
        let active_ring = if light { LIGHT_TEXT_PRIMARY } else { Color::WHITE };
        let border_color = if selected {
            active_ring
        } else if matches!(status, button::Status::Hovered) {
            Color::from_rgba(0.5, 0.5, 0.5, 0.65)
        } else {
            Color::from_rgba(0.0, 0.0, 0.0, 0.35)
        };

        button::Style {
            background: Some(Background::Color(swatch_color)),
            text_color: Color::BLACK,
            border: Border {
                color: border_color,
                width: if selected { 2.2 } else { 1.0 },
                radius: 9.0.into(),
            },
            shadow: Shadow::default(),
        }
    }
}

pub fn tooltip_container(theme: &Theme) -> container::Style {
    let light = is_light_theme(theme);
    container::Style {
        background: Some(Background::Color(if light {
            Color::from_rgba(0.985, 0.988, 0.996, 0.985)
        } else {
            Color::from_rgba(0.105, 0.108, 0.125, 0.985)
        })),
        text_color: Some(if light {
            LIGHT_TEXT_PRIMARY
        } else {
            TEXT_PRIMARY
        }),
        border: Border {
            color: if light {
                Color::from_rgba(0.0, 0.0, 0.0, 0.16)
            } else {
                Color::from_rgba(1.0, 1.0, 1.0, 0.16)
            },
            width: 1.0,
            radius: 7.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, if light { 0.14 } else { 0.44 }),
            offset: Vector::new(0.0, 4.0),
            blur_radius: 12.0,
        },
    }
}

/// Оборачивает кнопку или элемент управления компактной всплывающей подсказкой с горячей клавишей.
pub fn hotkey_tooltip<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    tip: &'a str,
    position: tooltip::Position,
) -> Element<'a, Message> {
    let badge = container(text(tip).size(12))
        .padding([5, 9])
        .style(tooltip_container);

    tooltip(content, badge, position)
        .gap(6.0)
        .padding(0.0)
        .into()
}
