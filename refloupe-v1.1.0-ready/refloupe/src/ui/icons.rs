#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use iced::widget::image::Handle;
use iced::widget::{container, image as iced_image, row, text, Space};
use iced::{Alignment, Background, Element, Length, Theme};

use crate::ui::theme::is_light_theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiIcon {
    Menu,
    Undo,
    Redo,
    Restore,
    Close,
    Minimize,
    Plus,
    Cursor,
    Hand,
    Sticky,
    Text,
    ArrowUpRight,
    Rect,
    Circle,
    Frame,
    Pen,
    Eraser,
    Magnet,
    Crop,
    RotateCw,
    FlipH,
    FlipV,
    Check,
    CheckboxOn,
    CheckboxOff,
    Play,
    Pause,
    StepPrev,
    StepNext,
    Sliders,
    Folder,
    Trash,
}

impl UiIcon {
    pub const ALL: [UiIcon; 32] = [
        UiIcon::Menu,
        UiIcon::Undo,
        UiIcon::Redo,
        UiIcon::Restore,
        UiIcon::Close,
        UiIcon::Minimize,
        UiIcon::Plus,
        UiIcon::Cursor,
        UiIcon::Hand,
        UiIcon::Sticky,
        UiIcon::Text,
        UiIcon::ArrowUpRight,
        UiIcon::Rect,
        UiIcon::Circle,
        UiIcon::Frame,
        UiIcon::Pen,
        UiIcon::Eraser,
        UiIcon::Magnet,
        UiIcon::Crop,
        UiIcon::RotateCw,
        UiIcon::FlipH,
        UiIcon::FlipV,
        UiIcon::Check,
        UiIcon::CheckboxOn,
        UiIcon::CheckboxOff,
        UiIcon::Play,
        UiIcon::Pause,
        UiIcon::StepPrev,
        UiIcon::StepNext,
        UiIcon::Sliders,
        UiIcon::Folder,
        UiIcon::Trash,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconTone {
    AdaptivePrimary,
    AdaptiveMuted,
    OnAccentWhite,
}

impl IconTone {
    pub fn resolve_hex(self, light_theme: bool) -> &'static str {
        match (self, light_theme) {
            (IconTone::OnAccentWhite, _) => "#FFFFFF",
            (IconTone::AdaptivePrimary, false) => "#ECEEF4",
            (IconTone::AdaptivePrimary, true) => "#1A1D26",
            (IconTone::AdaptiveMuted, false) => "#6E7382",
            (IconTone::AdaptiveMuted, true) => "#8A90A0",
        }
    }
}

type IconCacheKey = (UiIcon, u32, &'static str);
static ICON_CACHE: OnceLock<Mutex<HashMap<IconCacheKey, Handle>>> = OnceLock::new();

fn icon_cache() -> &'static Mutex<HashMap<IconCacheKey, Handle>> {
    ICON_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Возвращает кэшированный `2× HiDPI` `image::Handle` для заданной векторной SVG-иконки.
pub fn cached_icon_handle(icon: UiIcon, logical_px: u16, hex_color: &'static str) -> Handle {
    let raster_px = (logical_px as u32 * 2).clamp(24, 96);
    let key = (icon, raster_px, hex_color);

    if let Ok(guard) = icon_cache().lock() {
        if let Some(existing) = guard.get(&key) {
            return existing.clone();
        }
    }

    let svg = build_icon_svg(icon, hex_color);
    let handle = rasterize_svg_icon(&svg, raster_px);

    if let Ok(mut guard) = icon_cache().lock() {
        guard.insert(key, handle.clone());
    }
    handle
}

pub fn icon_only<'a, Message: 'a>(
    icon: UiIcon,
    size_px: u16,
    tone: IconTone,
    light_theme: bool,
) -> Element<'a, Message> {
    let h = cached_icon_handle(icon, size_px, tone.resolve_hex(light_theme));
    iced_image(h)
        .width(Length::Fixed(size_px as f32))
        .height(Length::Fixed(size_px as f32))
        .into()
}

pub fn icon_with_text<'a, Message: 'a>(
    icon: UiIcon,
    label: &'a str,
    icon_px: u16,
    text_px: u16,
    tone: IconTone,
    light_theme: bool,
) -> Element<'a, Message> {
    row![
        icon_only(icon, icon_px, tone, light_theme),
        text(label).size(text_px as f32),
    ]
    .spacing(6)
    .align_y(Alignment::Center)
    .into()
}

pub fn icon_with_owned_text<'a, Message: 'a>(
    icon: UiIcon,
    label: String,
    icon_px: u16,
    text_px: u16,
    tone: IconTone,
    light_theme: bool,
) -> Element<'a, Message> {
    row![
        icon_only(icon, icon_px, tone, light_theme),
        text(label).size(text_px as f32),
    ]
    .spacing(6)
    .align_y(Alignment::Center)
    .into()
}

/// Графический вертикальный разделитель `1×18 px` (заменяет текстовый символ `│`, дававший `▯`).
pub fn vertical_divider<'a, Message: 'a>() -> Element<'a, Message> {
    let bar = container(Space::new(Length::Fixed(1.0), Length::Fixed(18.0)))
        .style(|theme: &Theme| {
            let col = if is_light_theme(theme) {
                iced::Color::from_rgba(0.0, 0.0, 0.0, 0.16)
            } else {
                iced::Color::from_rgba(1.0, 1.0, 1.0, 0.16)
            };
            container::Style {
                background: Some(Background::Color(col)),
                ..Default::default()
            }
        })
        .width(Length::Fixed(1.0))
        .height(Length::Fixed(18.0));

    container(bar).padding([0, 3]).into()
}

fn build_icon_svg(icon: UiIcon, stroke: &str) -> String {
    let body = match icon {
        UiIcon::Menu => r#"<path d="M4 6h16M4 12h16M4 18h16"/>"#,
        UiIcon::Undo => {
            r#"<path d="M9 14L4 9l5-5"/><path d="M4 9h10.5a5.5 5.5 0 0 1 0 11H11"/>"#
        }
        UiIcon::Redo => {
            r#"<path d="M15 14l5-5-5-5"/><path d="M20 9H9.5a5.5 5.5 0 0 0 0 11H13"/>"#
        }
        UiIcon::Restore => {
            r#"<path d="M3 12a9 9 0 1 0 3-6.7L3 8"/><path d="M3 3v5h5"/><path d="M12 7v5l3 2"/>"#
        }
        UiIcon::Close => r#"<path d="M6 6l12 12M18 6L6 18"/>"#,
        UiIcon::Minimize => r#"<path d="M5 12h14"/>"#,
        UiIcon::Plus => r#"<path d="M12 5v14M5 12h14"/>"#,
        UiIcon::Cursor => r#"<path d="M5 3l14 8-6.5 1.8L9.5 19z"/>"#,
        UiIcon::Hand => {
            r#"<path d="M18 11V6a1.5 1.5 0 0 0-3 0v4"/><path d="M15 10V4.5a1.5 1.5 0 0 0-3 0V10"/><path d="M12 10V5.5a1.5 1.5 0 0 0-3 0V12"/><path d="M9 11.5l-1.6-1.6a1.5 1.5 0 0 0-2.1 2.1l4.2 5.2A6 6 0 0 0 14.2 20H15a5 5 0 0 0 5-5v-4a1.5 1.5 0 0 0-3 0"/>"#
        }
        UiIcon::Sticky => {
            r#"<path d="M5 4h14a1 1 0 0 1 1 1v10l-5 5H5a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1z"/><path d="M14 20v-5h5"/>"#
        }
        UiIcon::Text => r#"<path d="M5 6V4h14v2"/><path d="M12 4v16"/><path d="M9 20h6"/>"#,
        UiIcon::ArrowUpRight => r#"<path d="M6 18L18 6"/><path d="M9 6h9v9"/>"#,
        UiIcon::Rect => r#"<rect x="4" y="5" width="16" height="14" rx="2"/>"#,
        UiIcon::Circle => r#"<circle cx="12" cy="12" r="8"/>"#,
        UiIcon::Frame => {
            r#"<rect x="4" y="4" width="16" height="16" rx="2" stroke-dasharray="3 2.5"/>"#
        }
        UiIcon::Pen => {
            r#"<path d="M12 19l7-7 2 2-7 7-3 1z"/><path d="M16 5l3 3L7 20H4v-3z"/>"#
        }
        UiIcon::Eraser => {
            r#"<path d="M20 20H9L4 15a2 2 0 0 1 0-2.8L13.2 3a2 2 0 0 1 2.8 0l4.8 4.8a2 2 0 0 1 0 2.8L12 19"/>"#
        }
        UiIcon::Magnet => {
            r#"<path d="M6 4v7a6 6 0 0 0 12 0V4"/><path d="M4 4h4M16 4h4"/>"#
        }
        UiIcon::Crop => {
            r#"<path d="M6 2v14a2 2 0 0 0 2 2h14"/><path d="M18 22V8a2 2 0 0 0-2-2H2"/>"#
        }
        UiIcon::RotateCw => {
            r#"<path d="M21 12a9 9 0 1 1-3-6.7L21 8"/><path d="M21 3v5h-5"/>"#
        }
        UiIcon::FlipH => {
            r#"<path d="M12 3v18"/><path d="M8 7l-5 5 5 5V7z"/><path d="M16 7l5 5-5 5V7z"/>"#
        }
        UiIcon::FlipV => {
            r#"<path d="M3 12h18"/><path d="M7 8l5-5 5 5H7z"/><path d="M7 16l5 5 5-5H7z"/>"#
        }
        UiIcon::Check => r#"<path d="M5 12.5l4.5 4.5L19 7.5"/>"#,
        UiIcon::CheckboxOn => {
            r#"<rect x="3.5" y="3.5" width="17" height="17" rx="3"/><path d="M7.5 12.2l3 3 6-6.5"/>"#
        }
        UiIcon::CheckboxOff => r#"<rect x="3.5" y="3.5" width="17" height="17" rx="3"/>"#,
        UiIcon::Play => r#"<polygon points="7,5 19,12 7,19"/>"#,
        UiIcon::Pause => r#"<path d="M8 5v14M16 5v14"/>"#,
        UiIcon::StepPrev => r#"<path d="M6 6v12"/><polygon points="18,6 9,12 18,18"/>"#,
        UiIcon::StepNext => r#"<path d="M18 6v12"/><polygon points="6,6 15,12 6,18"/>"#,
        UiIcon::Sliders => {
            r#"<path d="M4 7h10M18 7h2M4 17h4M12 17h8"/><circle cx="16" cy="7" r="2"/><circle cx="10" cy="17" r="2"/>"#
        }
        UiIcon::Folder => {
            r#"<path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/>"#
        }
        UiIcon::Trash => {
            r#"<path d="M4 7h16M9 7V4h6v3M6 7l1 13h10l1-13"/>"#
        }
    };

    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="{stroke}" stroke-width="2.15" stroke-linecap="round" stroke-linejoin="round">{body}</svg>"#
    )
}

fn rasterize_svg_icon(svg_str: &str, px: u32) -> Handle {
    let opt = resvg::usvg::Options::default();
    let Ok(tree) = resvg::usvg::Tree::from_data(svg_str.as_bytes(), &opt) else {
        return Handle::from_rgba(2, 2, vec![0; 16]);
    };
    let Some(mut pixmap) = resvg::tiny_skia::Pixmap::new(px, px) else {
        return Handle::from_rgba(2, 2, vec![0; 16]);
    };
    let scale = px as f32 / 24.0;
    let ts = resvg::tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, ts, &mut pixmap.as_mut());

    let mut rgba = pixmap.take();
    for p in rgba.chunks_exact_mut(4) {
        let a = p[3] as u16;
        if a > 0 && a < 255 {
            p[0] = ((p[0] as u16 * 255 + a / 2) / a).min(255) as u8;
            p[1] = ((p[1] as u16 * 255 + a / 2) / a).min(255) as u8;
            p[2] = ((p[2] as u16 * 255 + a / 2) / a).min(255) as u8;
        }
    }
    Handle::from_rgba(px, px, rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_all_ui_svg_icons_parse_and_rasterize() {
        let opt = resvg::usvg::Options::default();
        for icon in UiIcon::ALL {
            let svg = build_icon_svg(icon, "#ECEEF4");
            let tree = resvg::usvg::Tree::from_data(svg.as_bytes(), &opt)
                .unwrap_or_else(|e| panic!("Invalid SVG for {:?}: {}", icon, e));
            assert!(tree.size().width() > 0.0);
            let _handle = cached_icon_handle(icon, 16, "#ECEEF4");
        }
    }
}
