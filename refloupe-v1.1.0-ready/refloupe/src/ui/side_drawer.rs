use iced::widget::{
    button, column, container, horizontal_space, row, scrollable, slider, text, text_input,
};
use iced::{Alignment, Color, Element, Length, Padding};

use crate::io::converter::ConvertTargetFormat;
use crate::io::format_file_size;
use crate::io::metadata::{EditableMetadataFields, ImageMetadataReport};
use crate::io::source::MediaSource;
use crate::ui::icons::{icon_only, icon_with_text, IconTone, UiIcon};
use crate::ui::theme::{
    accent_badge_container, dock_button, side_drawer_container,
};

/// Универсальная сводка об активном файле (из Просмотрщика или выбранной карточки Холста).
#[derive(Debug, Clone)]
pub struct InspectedMediaInfo {
    pub name: String,
    pub dimensions: (u32, u32),
    pub format_upper: String,
    pub file_size_bytes: u64,
    pub origin_label: String,
    pub full_path: String,
    /// Сколько всего фотографий сейчас выделено на холсте (для пакетной конвертации в папку).
    pub batch_selected_photos: usize,
}

/// Состояние панели конвертации и редактирования метаданных.
#[derive(Debug, Clone)]
pub struct DrawerPanelState {
    pub target_format: ConvertTargetFormat,
    pub quality: u8,
    pub inspected_source: Option<MediaSource>,
    pub metadata_loading: bool,
    pub report: ImageMetadataReport,
    pub draft_fields: EditableMetadataFields,
    pub busy: bool,
    pub status_note: Option<String>,
}

impl Default for DrawerPanelState {
    fn default() -> Self {
        Self {
            target_format: ConvertTargetFormat::WebP,
            quality: 90,
            inspected_source: None,
            metadata_loading: false,
            report: ImageMetadataReport::default(),
            draft_fields: EditableMetadataFields::default(),
            busy: false,
            status_note: None,
        }
    }
}

/// События правой боковой шторки «Конвертация и метаданные».
#[derive(Debug, Clone)]
pub enum DrawerAction {
    Close,
    SetConvertFormat(ConvertTargetFormat),
    SetConvertQuality(u8),
    ConvertSingleCopy,
    ConvertBatchToFolder,
    OpenBatchExportModal,
    DescriptionChanged(String),
    AuthorChanged(String),
    DateChanged(String),
    SaveEditedMetadataCopy,
    StripAllMetadataCopy,
}

pub fn view_side_drawer<'a, Message: Clone + 'a>(
    inspected: Option<InspectedMediaInfo>,
    panel: &'a DrawerPanelState,
    is_light: bool,
    map_msg: fn(DrawerAction) -> Message,
) -> Element<'a, Message> {
    let header = row![
        text("Формат и метаданные")
            .size(15)
            .style(crate::ui::theme::primary_text),
        horizontal_space(),
        button(icon_only(
            UiIcon::Close,
            14,
            IconTone::AdaptivePrimary,
            is_light,
        ))
        .padding([5, 8])
        .style(dock_button(false))
        .on_press(map_msg(DrawerAction::Close)),
    ]
    .align_y(Alignment::Center);

    let Some(item) = inspected else {
        let open_batch_btn = button(icon_with_text(
            UiIcon::Folder,
            "Пакетно привести фото к 1 формату в папку...",
            14,
            12,
            IconTone::OnAccentWhite,
            is_light,
        ))
        .width(Length::Fill)
        .padding([8, 10])
        .style(dock_button(true))
        .on_press(map_msg(DrawerAction::OpenBatchExportModal));

        let empty = column![
            header,
            text("Откройте фото в Просмотрщике или выделите карточку на Холсте, чтобы работать с одним файлом и его EXIF / IPTC / XMP, либо запустите пакетную выгрузку в единый формат:")
                .size(12)
                .style(crate::ui::theme::muted_text),
            open_batch_btn,
        ]
        .spacing(14);

        return container(empty)
            .width(Length::Fixed(345.0))
            .padding(16)
            .style(side_drawer_container)
            .into();
    };

    // --- Карточка файла ---
    let mut meta_badges = row![
        container(text(item.format_upper.clone()).size(11))
            .padding([2, 7])
            .style(accent_badge_container),
        text(format!(
            "{}×{} px · {}",
            item.dimensions.0,
            item.dimensions.1,
            format_file_size(item.file_size_bytes)
        ))
        .size(12)
        .style(crate::ui::theme::muted_text),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    if panel.report.has_gps {
        meta_badges = meta_badges.push(
            container(
                text("GPS")
                    .size(11)
                    .color(Color::from_rgb8(0xFB, 0xBF, 0x24)),
            )
            .padding([2, 6])
            .style(accent_badge_container),
        );
    }

    let file_card = column![
        text(item.name).size(13).style(crate::ui::theme::primary_text),
        meta_badges,
        text(format!("{} · {}", item.origin_label, item.full_path))
            .size(11)
            .style(crate::ui::theme::muted_text),
    ]
    .spacing(4);

    // --- Секция 1: Конвертация формата ---
    let mut fmt_row_1 = row![].spacing(4);
    let mut fmt_row_2 = row![].spacing(4);
    for (idx, fmt) in ConvertTargetFormat::ALL.into_iter().enumerate() {
        let btn = button(text(fmt.label()).size(12))
            .width(Length::Fill)
            .padding([5, 6])
            .style(dock_button(panel.target_format == fmt))
            .on_press(map_msg(DrawerAction::SetConvertFormat(fmt)));
        if idx < 3 {
            fmt_row_1 = fmt_row_1.push(btn);
        } else {
            fmt_row_2 = fmt_row_2.push(btn);
        }
    }

    let mut convert_section = column![
        text("КОНВЕРТАЦИЯ ФОРМАТА").size(11).style(crate::ui::theme::muted_text),
        fmt_row_1,
        fmt_row_2,
    ]
    .spacing(6);

    if panel.target_format.uses_quality_slider() {
        let q = panel.quality;
        let q_slider = slider(40.0..=100.0, q as f32, move |v| {
            map_msg(DrawerAction::SetConvertQuality(v.round() as u8))
        })
        .width(Length::Fill);

        convert_section = convert_section.push(
            column![
                row![
                    text("Качество сжатия:").size(11).style(crate::ui::theme::muted_text),
                    horizontal_space(),
                    text(format!("{}%", q)).size(11).style(crate::ui::theme::primary_text),
                ],
                q_slider,
            ]
            .spacing(3),
        );
    }

    let convert_btn_label = if panel.busy {
        "Обработка...".to_string()
    } else {
        format!(
            "Сохранить копию в {}...",
            panel.target_format.label()
        )
    };
    let mut single_conv_btn = button(text(convert_btn_label).size(12))
        .width(Length::Fill)
        .padding([7, 10])
        .style(dock_button(true));
    if !panel.busy {
        single_conv_btn = single_conv_btn.on_press(map_msg(DrawerAction::ConvertSingleCopy));
    }
    convert_section = convert_section.push(single_conv_btn);

    if item.batch_selected_photos >= 2 {
        let batch_label = format!(
            "Быстро: выделенные ({} фото) в {} в папку...",
            item.batch_selected_photos,
            panel.target_format.label()
        );
        let mut batch_btn = button(text(batch_label).size(12))
            .width(Length::Fill)
            .padding([6, 10])
            .style(dock_button(false));
        if !panel.busy {
            batch_btn = batch_btn.on_press(map_msg(DrawerAction::ConvertBatchToFolder));
        }
        convert_section = convert_section.push(batch_btn);
    }

    let full_batch_btn = button(icon_with_text(
        UiIcon::Folder,
        "Пакетно все фото в 1 формат (настройки)...",
        14,
        12,
        IconTone::AdaptivePrimary,
        is_light,
    ))
    .width(Length::Fill)
    .padding([6, 10])
    .style(dock_button(false))
    .on_press(map_msg(DrawerAction::OpenBatchExportModal));
    convert_section = convert_section.push(full_batch_btn);

    // --- Секция 2: Метаданные EXIF / IPTC / XMP ---
    let tags_header_text = if panel.metadata_loading {
        "МЕТАДАННЫЕ (чтение...)".to_string()
    } else {
        format!(
            "МЕТАДАННЫЕ (EXIF: {} · XMP: {} · IPTC: {})",
            panel.report.exif_count, panel.report.xmp_count, panel.report.iptc_count
        )
    };

    let mut strip_btn = button(text("Очистить все метаданные (в новый файл)...").size(12))
        .width(Length::Fill)
        .padding([7, 10])
        .style(dock_button(false));
    if !panel.busy {
        strip_btn = strip_btn.on_press(map_msg(DrawerAction::StripAllMetadataCopy));
    }

    let desc_input = text_input(
        "Описание / заметка (EXIF ImageDescription)...",
        &panel.draft_fields.description,
    )
    .on_input(move |s| map_msg(DrawerAction::DescriptionChanged(s)))
    .padding([6, 8])
    .size(12);

    let author_input = text_input("Автор (Artist / Creator)...", &panel.draft_fields.author)
        .on_input(move |s| map_msg(DrawerAction::AuthorChanged(s)))
        .padding([6, 8])
        .size(12);

    let date_input = text_input(
        "Дата (YYYY:MM:DD HH:MM:SS)...",
        &panel.draft_fields.date_original,
    )
    .on_input(move |s| map_msg(DrawerAction::DateChanged(s)))
    .padding([6, 8])
    .size(12);

    let mut save_meta_btn = button(text("Сохранить копию с этими метаданными...").size(12))
        .width(Length::Fill)
        .padding([7, 10])
        .style(dock_button(true));
    if !panel.busy {
        save_meta_btn = save_meta_btn.on_press(map_msg(DrawerAction::SaveEditedMetadataCopy));
    }

    let mut meta_section = column![
        text(tags_header_text).size(11).style(crate::ui::theme::muted_text),
        strip_btn,
        text("Редактируемые поля (без пережатия JPEG/PNG/WebP):")
            .size(11)
            .style(crate::ui::theme::muted_text),
        desc_input,
        author_input,
        date_input,
        save_meta_btn,
    ]
    .spacing(6);

    if let Some(ref note) = panel.status_note {
        meta_section = meta_section.push(
            container(text(note.as_str()).size(11))
                .width(Length::Fill)
                .padding([5, 8])
                .style(accent_badge_container),
        );
    }

    // Таблица всех найденных тегов EXIF / XMP / IPTC
    if panel.report.rows.is_empty() && !panel.metadata_loading {
        meta_section = meta_section.push(
            text("В файле нет встроенных тегов EXIF / XMP / IPTC (чистый файл).")
                .size(11)
                .style(crate::ui::theme::muted_text),
        );
    } else {
        let mut tags_col = column![].spacing(5);
        for row_item in &panel.report.rows {
            tags_col = tags_col.push(
                column![
                    text(format!("[{}] {}", row_item.family, row_item.key_ru))
                        .size(10)
                        .style(crate::ui::theme::muted_text),
                    text(row_item.value.clone()).size(12).style(crate::ui::theme::primary_text),
                ]
                .spacing(1),
            );
        }
        meta_section = meta_section.push(tags_col);
    }

    let scroll_body = scrollable(
        column![file_card, convert_section, meta_section]
            .spacing(14)
            .padding(Padding {
                top: 0.0,
                right: 6.0,
                bottom: 4.0,
                left: 0.0,
            }),
    )
    .height(Length::Shrink);

    container(column![header, scroll_body].spacing(12))
        .width(Length::Fixed(345.0))
        .max_height(680.0)
        .padding(16)
        .style(side_drawer_container)
        .into()
}
