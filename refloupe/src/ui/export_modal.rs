use iced::alignment::{Horizontal, Vertical};
use iced::widget::{
    button, column, container, horizontal_space, mouse_area, opaque, row, slider, stack, text,
    text_input, Space,
};
use iced::{Alignment, Background, Color, Element, Length, Padding, Theme};

use crate::canvas::export::{
    ExportBackground, ExportFormat, ExportOptions, ExportPlan, ExportScope,
};
use crate::canvas::importer::ImportProgressTracker;
use crate::io::converter::{
    BatchExportOptions, BatchExportScope, BatchGeometryMode, BatchMatteBackground, BatchNamingMode,
    BatchResizeLimit, ConvertTargetFormat,
};
use crate::ui::icons::{
    icon_only, icon_with_owned_text, icon_with_text, IconTone, UiIcon,
};
use crate::ui::theme::{
    accent_badge_container, dock_button, floating_pill_container, muted_text, primary_text,
    progress_fill_container, progress_track_container,
};

/// Вкладка окна экспорта (`Ctrl+E` — склейка в 1 файл, `Ctrl+Shift+E` — пакетное приведение всех фото к 1 формату в папку).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportModalTab {
    #[default]
    StitchSingleFile,
    BatchToFolder,
}

/// Счётчики доступных фотографий и состояние прогресса для вкладки пакетной выгрузки.
pub struct BatchModalContext<'a> {
    pub batch_options: &'a BatchExportOptions,
    pub batch_custom_max_side_text: &'a str,
    pub canvas_total_photos: usize,
    pub canvas_selected_photos: usize,
    pub viewer_list_photos: usize,
    pub active_tracker: Option<&'a ImportProgressTracker>,
    pub status_banner: Option<&'a str>,
}

impl<'a> BatchModalContext<'a> {
    pub fn effective_target_count(&self) -> usize {
        match self.batch_options.scope {
            BatchExportScope::EntireCanvas => self.canvas_total_photos,
            BatchExportScope::SelectedOnCanvas => {
                if self.canvas_selected_photos > 0 {
                    self.canvas_selected_photos
                } else {
                    self.canvas_total_photos
                }
            }
            BatchExportScope::ActiveViewerList => self.viewer_list_photos,
        }
    }
}

/// Действия модального окна экспорта (вкладки «Склейка 1:1» и «Пакетно в папку»).
#[derive(Debug, Clone)]
pub enum ExportModalAction {
    SwitchTab(ExportModalTab),

    // --- Вкладка 1: Склейка холста в один файл 1:1 ---
    SetScope(ExportScope),
    SetFormat(ExportFormat),
    SetBackground(ExportBackground),
    ToggleIncludeAnnotations,
    SetJpegQuality(u8),
    CustomWidthInputChanged(String),
    ResetNativeResolution,
    CopyToClipboard,
    SaveToFile,
    CancelStitchExport,

    // --- Вкладка 2: Пакетное приведение фото к 1 формату и сохранение в папку ---
    SetBatchScope(BatchExportScope),
    SetBatchFormat(ConvertTargetFormat),
    SetBatchQuality(u8),
    SetBatchJpegMatte(BatchMatteBackground),
    SetBatchResizePreset(BatchResizeLimit),
    BatchCustomMaxSideChanged(String),
    ToggleBatchApplyCanvasTransforms,
    ToggleBatchStripMetadata,
    SetBatchNamingMode(BatchNamingMode),
    BatchPrefixChanged(String),
    PickBatchFolderAndRun,
    CancelBatchExport,

    Close,
}

fn backdrop_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.56))),
        ..Default::default()
    }
}

#[allow(clippy::too_many_arguments)]
pub fn view_export_modal<'a, Message: Clone + 'a>(
    active_tab: ExportModalTab,
    options: &'a ExportOptions,
    custom_width_text: &'a str,
    plan: Option<ExportPlan>,
    selected_count: usize,
    total_annotations_on_board: usize,
    stitch_tracker: Option<&'a ImportProgressTracker>,
    batch_ctx: BatchModalContext<'a>,
    is_light: bool,
    map_msg: fn(ExportModalAction) -> Message,
) -> Element<'a, Message> {
    let tab_stitch = button(text("Склейка в 1 файл (1:1)").size(13))
        .padding([6, 12])
        .style(dock_button(active_tab == ExportModalTab::StitchSingleFile))
        .on_press(map_msg(ExportModalAction::SwitchTab(
            ExportModalTab::StitchSingleFile,
        )));

    let tab_batch = button(
        icon_with_text(
            UiIcon::Folder,
            "Пакетно в папку (1 формат)",
            14,
            13,
            if active_tab == ExportModalTab::BatchToFolder {
                IconTone::OnAccentWhite
            } else {
                IconTone::AdaptivePrimary
            },
            is_light,
        ),
    )
    .padding([6, 12])
    .style(dock_button(active_tab == ExportModalTab::BatchToFolder))
    .on_press(map_msg(ExportModalAction::SwitchTab(
        ExportModalTab::BatchToFolder,
    )));

    let header = row![
        tab_stitch,
        tab_batch,
        horizontal_space(),
        button(icon_only(
            UiIcon::Close,
            14,
            IconTone::AdaptivePrimary,
            is_light
        ))
        .padding([5, 8])
        .style(dock_button(false))
        .on_press(map_msg(ExportModalAction::Close)),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    let tab_body: Element<'a, Message> = match active_tab {
        ExportModalTab::StitchSingleFile => view_stitch_tab(
            options,
            custom_width_text,
            plan,
            selected_count,
            total_annotations_on_board,
            stitch_tracker,
            is_light,
            map_msg,
        ),
        ExportModalTab::BatchToFolder => view_batch_folder_tab(batch_ctx, is_light, map_msg),
    };

    let card = container(column![header, tab_body].spacing(13))
        .width(Length::Fixed(520.0))
        .padding(Padding::from([18, 20]))
        .style(floating_pill_container);

    let backdrop = mouse_area(
        container(Space::new(Length::Fill, Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .style(backdrop_style),
    )
    .on_press(map_msg(ExportModalAction::Close));

    let modal_layer = container(opaque(card))
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(Horizontal::Center)
        .align_y(Vertical::Center);

    stack![backdrop, modal_layer].into()
}

#[allow(clippy::too_many_arguments)]
fn view_stitch_tab<'a, Message: Clone + 'a>(
    options: &'a ExportOptions,
    custom_width_text: &'a str,
    plan: Option<ExportPlan>,
    selected_count: usize,
    total_annotations_on_board: usize,
    stitch_tracker: Option<&'a ImportProgressTracker>,
    is_light: bool,
    map_msg: fn(ExportModalAction) -> Message,
) -> Element<'a, Message> {
    let mut scope_row = row![
        text("Область:").size(12).style(muted_text),
        horizontal_space(),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    if selected_count > 0 {
        scope_row = scope_row.push(
            button(text(format!("Выделенное ({})", selected_count)).size(12))
                .padding([5, 10])
                .style(dock_button(options.scope == ExportScope::SelectedOnly))
                .on_press(map_msg(ExportModalAction::SetScope(
                    ExportScope::SelectedOnly,
                ))),
        );
    }

    scope_row = scope_row.push(
        button(text("Весь холст").size(12))
            .padding([5, 10])
            .style(dock_button(
                options.scope == ExportScope::EntireCanvas || selected_count == 0,
            ))
            .on_press(map_msg(ExportModalAction::SetScope(
                ExportScope::EntireCanvas,
            ))),
    );

    let mut format_row = row![
        text("Формат склейки:").size(12).style(muted_text),
        horizontal_space(),
    ]
    .spacing(5)
    .align_y(Alignment::Center);

    for fmt in ExportFormat::ALL {
        format_row = format_row.push(
            button(text(fmt.label()).size(12))
                .padding([5, 11])
                .style(dock_button(options.format == fmt))
                .on_press(map_msg(ExportModalAction::SetFormat(fmt))),
        );
    }

    let mut bg_row = row![
        text("Фон:").size(12).style(muted_text),
        horizontal_space(),
    ]
    .spacing(5)
    .align_y(Alignment::Center);

    for bg in ExportBackground::ALL {
        let disabled =
            bg == ExportBackground::Transparent && !options.format.supports_transparency();
        let active = if !options.format.supports_transparency()
            && options.background == ExportBackground::Transparent
        {
            bg == ExportBackground::DarkWorkspace
        } else {
            options.background == bg
        };

        let mut btn = button(text(bg.label_ru()).size(12))
            .padding([5, 9])
            .style(dock_button(active));
        if !disabled {
            btn = btn.on_press(map_msg(ExportModalAction::SetBackground(bg)));
        }
        bg_row = bg_row.push(btn);
    }

    let resolution_block: Element<'a, Message> = if let Some(p) = plan {
        let mode_tag = if options.custom_width_px.is_none() && !p.clamped_by_safety_cap {
            "1:1 оригинальные пиксели без потерь"
        } else if p.clamped_by_safety_cap {
            "ограничено безопасным лимитом 20 000 px"
        } else {
            "пользовательский масштаб"
        };

        let readout = row![
            text("Итоговый размер:").size(12).style(muted_text),
            horizontal_space(),
            container(
                text(format!(
                    "{} × {} px · {} фото · {}",
                    p.output_dims.0, p.output_dims.1, p.image_count, mode_tag
                ))
                .size(12)
            )
            .padding([3, 8])
            .style(accent_badge_container),
        ]
        .align_y(Alignment::Center);

        let placeholder = format!("Авто 1:1 ({} px)", p.native_dims.0);
        let width_input = text_input(&placeholder, custom_width_text)
            .on_input(move |s| map_msg(ExportModalAction::CustomWidthInputChanged(s)))
            .padding([5, 9])
            .size(12)
            .width(Length::Fixed(165.0));

        let reset_1to1 = button(text("Сбросить 1:1").size(12))
            .padding([5, 10])
            .style(dock_button(options.custom_width_px.is_none()))
            .on_press(map_msg(ExportModalAction::ResetNativeResolution));

        let custom_row = row![
            text("Ширина (опц.):").size(12).style(muted_text),
            horizontal_space(),
            width_input,
            reset_1to1,
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        column![readout, custom_row].spacing(8).into()
    } else {
        text("На холсте пока нет объектов для склейки (или переключитесь на вкладку «Пакетно в папку»).")
            .size(12)
            .style(muted_text)
            .into()
    };

    let mut body = column![scope_row, format_row, bg_row, resolution_block].spacing(11);

    if options.format == ExportFormat::Jpeg {
        let q_val = options.jpeg_quality;
        let q_slider = slider(50.0..=100.0, q_val as f32, move |v| {
            map_msg(ExportModalAction::SetJpegQuality(v.round() as u8))
        })
        .width(Length::Fixed(210.0));

        let q_row = row![
            text(format!("Качество JPEG: {}%", q_val))
                .size(12)
                .style(muted_text),
            horizontal_space(),
            q_slider,
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        body = body.push(q_row);
    }

    let (ann_icon, ann_tone, ann_label) = if options.include_annotations {
        (
            UiIcon::CheckboxOn,
            IconTone::OnAccentWhite,
            format!(
                "Включать стикеры, стрелки и пометки (на доске: {})",
                total_annotations_on_board
            ),
        )
    } else {
        (
            UiIcon::CheckboxOff,
            IconTone::AdaptivePrimary,
            "Без стикеров и пометок (только фотографии)".to_string(),
        )
    };
    let ann_toggle = button(icon_with_owned_text(
        ann_icon, ann_label, 14, 12, ann_tone, is_light,
    ))
    .width(Length::Fill)
    .padding([6, 10])
    .style(dock_button(options.include_annotations))
    .on_press(map_msg(ExportModalAction::ToggleIncludeAnnotations));
    body = body.push(ann_toggle);

    if options.format == ExportFormat::Svg {
        body = body.push(
            text("В SVG фотографии встраиваются в полном разрешении без пережатия (PNG), а стикеры и стрелки сохраняются чистым редактируемым вектором.")
                .size(11)
                .style(muted_text),
        );
    }

    if let Some(tracker) = stitch_tracker {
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
            "Отменить склейку",
            13,
            12,
            IconTone::AdaptivePrimary,
            is_light,
        ))
        .padding([7, 13])
        .style(dock_button(false))
        .on_press(map_msg(ExportModalAction::CancelStitchExport));

        return body
            .push(
                column![
                    row![
                        text(phase).size(12).style(primary_text),
                        horizontal_space(),
                        text(stats_text).size(12).style(primary_text),
                    ]
                    .align_y(Alignment::Center),
                    track,
                    row![horizontal_space(), cancel_btn],
                ]
                .spacing(8),
            )
            .into();
    }

    let can_run = plan.is_some();
    let mut clip_btn = button(text("В буфер (Ctrl+Shift+C)").size(13))
        .padding([8, 13])
        .style(dock_button(false));
    let mut save_btn = button(text("Сохранить склейку...").size(13))
        .padding([8, 16])
        .style(dock_button(true));

    if can_run {
        clip_btn = clip_btn.on_press(map_msg(ExportModalAction::CopyToClipboard));
        save_btn = save_btn.on_press(map_msg(ExportModalAction::SaveToFile));
    }

    let action_row = row![horizontal_space(), clip_btn, save_btn]
        .spacing(8)
        .align_y(Alignment::Center);

    body.push(action_row).into()
}

fn view_batch_folder_tab<'a, Message: Clone + 'a>(
    ctx: BatchModalContext<'a>,
    is_light: bool,
    map_msg: fn(ExportModalAction) -> Message,
) -> Element<'a, Message> {
    let opts = ctx.batch_options;
    let is_busy = ctx.active_tracker.is_some();
    let target_count = ctx.effective_target_count();

    // 1. Источник набора фотографий (Весь холст / Выделенные / Список просмотра)
    let mut scope_row = row![
        text("Источник фото:").size(12).style(muted_text),
        horizontal_space(),
    ]
    .spacing(5)
    .align_y(Alignment::Center);

    if ctx.canvas_selected_photos > 0 {
        scope_row = scope_row.push(
            button(
                text(format!("Выделенные ({})", ctx.canvas_selected_photos)).size(12),
            )
            .padding([5, 9])
            .style(dock_button(
                opts.scope == BatchExportScope::SelectedOnCanvas,
            ))
            .on_press(map_msg(ExportModalAction::SetBatchScope(
                BatchExportScope::SelectedOnCanvas,
            ))),
        );
    }

    if ctx.canvas_total_photos > 0 {
        let entire_active = opts.scope == BatchExportScope::EntireCanvas
            || (opts.scope == BatchExportScope::SelectedOnCanvas
                && ctx.canvas_selected_photos == 0);
        scope_row = scope_row.push(
            button(text(format!("Весь холст ({})", ctx.canvas_total_photos)).size(12))
                .padding([5, 9])
                .style(dock_button(entire_active))
                .on_press(map_msg(ExportModalAction::SetBatchScope(
                    BatchExportScope::EntireCanvas,
                ))),
        );
    }

    if ctx.viewer_list_photos > 0 {
        scope_row = scope_row.push(
            button(
                text(format!("Просмотрщик ({})", ctx.viewer_list_photos)).size(12),
            )
            .padding([5, 9])
            .style(dock_button(
                opts.scope == BatchExportScope::ActiveViewerList,
            ))
            .on_press(map_msg(ExportModalAction::SetBatchScope(
                BatchExportScope::ActiveViewerList,
            ))),
        );
    }

    if ctx.canvas_total_photos == 0 && ctx.viewer_list_photos == 0 {
        scope_row = scope_row.push(
            text("Откройте папку/архив или добавьте фото на холст")
                .size(12)
                .style(muted_text),
        );
    }

    // 2. Единый целевой формат (WebP / PNG / JPEG / AVIF / TIFF / BMP)
    let mut format_row = row![
        text("Единый формат:").size(12).style(muted_text),
        horizontal_space(),
    ]
    .spacing(4)
    .align_y(Alignment::Center);

    for fmt in ConvertTargetFormat::ALL {
        format_row = format_row.push(
            button(text(fmt.label()).size(12))
                .padding([5, 10])
                .style(dock_button(opts.format == fmt))
                .on_press(map_msg(ExportModalAction::SetBatchFormat(fmt))),
        );
    }

    let mut body = column![scope_row, format_row].spacing(10);

    // 3. Ползунок качества (для JPEG и AVIF) + фон подложки прозрачности (для JPEG)
    if opts.format.uses_quality_slider() {
        let q_val = opts.quality;
        let q_slider = slider(50.0..=100.0, q_val as f32, move |v| {
            map_msg(ExportModalAction::SetBatchQuality(v.round() as u8))
        })
        .width(Length::Fixed(215.0));

        body = body.push(
            row![
                text(format!("Качество {}: {}%", opts.format.label(), q_val))
                    .size(12)
                    .style(muted_text),
                horizontal_space(),
                q_slider,
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        );
    }

    if opts.format == ConvertTargetFormat::Jpeg {
        let mut matte_row = row![
            text("Фон под прозрачностью:").size(12).style(muted_text),
            horizontal_space(),
        ]
        .spacing(5)
        .align_y(Alignment::Center);

        for matte in BatchMatteBackground::ALL {
            matte_row = matte_row.push(
                button(text(matte.label_ru()).size(12))
                    .padding([4, 9])
                    .style(dock_button(opts.jpeg_matte == matte))
                    .on_press(map_msg(ExportModalAction::SetBatchJpegMatte(matte))),
            );
        }
        body = body.push(matte_row);
    }

    // 4. Ограничение размера по длинной стороне (Оригинал / До 4096 / До 2048 / До 1080 / Свой px)
    let mut resize_row = row![
        text("Размер стороны:").size(12).style(muted_text),
        horizontal_space(),
    ]
    .spacing(4)
    .align_y(Alignment::Center);

    for preset in BatchResizeLimit::PRESETS {
        resize_row = resize_row.push(
            button(text(preset.preset_label_ru()).size(11))
                .padding([5, 8])
                .style(dock_button(opts.resize_limit == preset))
                .on_press(map_msg(ExportModalAction::SetBatchResizePreset(preset))),
        );
    }

    let custom_side_input = text_input("Свой px", ctx.batch_custom_max_side_text)
        .on_input(move |s| map_msg(ExportModalAction::BatchCustomMaxSideChanged(s)))
        .padding([5, 7])
        .size(11)
        .width(Length::Fixed(74.0));
    resize_row = resize_row.push(custom_side_input);
    body = body.push(resize_row);

    // 5. Шаблон имён файлов в целевой папке
    let mut naming_row = row![
        text("Имена файлов:").size(12).style(muted_text),
        horizontal_space(),
        button(text("Исходные имена").size(12))
            .padding([5, 9])
            .style(dock_button(
                opts.naming_mode == BatchNamingMode::PreserveOriginalNames,
            ))
            .on_press(map_msg(ExportModalAction::SetBatchNamingMode(
                BatchNamingMode::PreserveOriginalNames,
            ))),
        button(text("Префикс + номер").size(12))
            .padding([5, 9])
            .style(dock_button(
                opts.naming_mode == BatchNamingMode::PrefixNumbered,
            ))
            .on_press(map_msg(ExportModalAction::SetBatchNamingMode(
                BatchNamingMode::PrefixNumbered,
            ))),
    ]
    .spacing(5)
    .align_y(Alignment::Center);

    if opts.naming_mode == BatchNamingMode::PrefixNumbered {
        let pref_input = text_input("ref", &opts.filename_prefix)
            .on_input(move |s| map_msg(ExportModalAction::BatchPrefixChanged(s)))
            .padding([5, 8])
            .size(12)
            .width(Length::Fixed(105.0));
        naming_row = naming_row.push(pref_input);
    }
    body = body.push(naming_row);

    if opts.naming_mode == BatchNamingMode::PrefixNumbered {
        let sample_pref = if opts.filename_prefix.trim().is_empty() {
            "ref"
        } else {
            opts.filename_prefix.trim()
        };
        body = body.push(
            row![
                horizontal_space(),
                container(
                    text(format!(
                        "Пример: {}_001.{} , {}_002.{}",
                        sample_pref,
                        opts.format.extension(),
                        sample_pref,
                        opts.format.extension()
                    ))
                    .size(11)
                )
                .padding([2, 8])
                .style(accent_badge_container),
            ]
            .align_y(Alignment::Center),
        );
    }

    // 6. Переключатели геометрии холста и очистки EXIF/GPS
    if opts.scope != BatchExportScope::ActiveViewerList {
        let apply_tf = opts.geometry_mode == BatchGeometryMode::ApplyCanvasTransforms;
        let (tf_icon, tf_tone, tf_label) = if apply_tf {
            (
                UiIcon::CheckboxOn,
                IconTone::OnAccentWhite,
                "Учитывать обрезку (Crop), поворот и отражение с холста",
            )
        } else {
            (
                UiIcon::CheckboxOff,
                IconTone::AdaptivePrimary,
                "Сохранять чистые оригиналы 1:1 (без обрезки и поворота холста)",
            )
        };
        body = body.push(
            button(icon_with_text(tf_icon, tf_label, 14, 12, tf_tone, is_light))
                .width(Length::Fill)
                .padding([6, 10])
                .style(dock_button(apply_tf))
                .on_press(map_msg(
                    ExportModalAction::ToggleBatchApplyCanvasTransforms,
                )),
        );
    }

    let (meta_icon, meta_tone, meta_label) = if opts.strip_metadata {
        (
            UiIcon::CheckboxOn,
            IconTone::OnAccentWhite,
            "Очищать все метаданные EXIF / GPS / XMP (чистые файлы)",
        )
    } else {
        (
            UiIcon::CheckboxOff,
            IconTone::AdaptivePrimary,
            "Переносить авторские поля метаданных (Описание, Автор, Дата)",
        )
    };
    body = body.push(
        button(icon_with_text(
            meta_icon, meta_label, 14, 12, meta_tone, is_light,
        ))
        .width(Length::Fill)
        .padding([6, 10])
        .style(dock_button(opts.strip_metadata))
        .on_press(map_msg(ExportModalAction::ToggleBatchStripMetadata)),
    );

    // 7. Живой прогресс-бар пакетной конвертации или итоговый статус + кнопка запуска
    if let Some(tracker) = ctx.active_tracker {
        let (phase, done, total) = tracker.snapshot();
        let frac = if total > 0 {
            (done as f32 / total as f32).clamp(0.0, 1.0)
        } else {
            0.15
        };
        let pct = (frac * 100.0).round() as u32;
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
            "Отменить выгрузку",
            13,
            12,
            IconTone::AdaptivePrimary,
            is_light,
        ))
        .padding([7, 13])
        .style(dock_button(false))
        .on_press(map_msg(ExportModalAction::CancelBatchExport));

        body = body.push(
            column![
                row![
                    text(phase).size(12).style(primary_text),
                    horizontal_space(),
                    text(format!("{} / {} ({}%)", done.min(total), total, pct))
                        .size(12)
                        .style(primary_text),
                ]
                .align_y(Alignment::Center),
                track,
                row![horizontal_space(), cancel_btn],
            ]
            .spacing(8),
        );
    } else {
        if let Some(banner) = ctx.status_banner {
            body = body.push(
                container(text(banner).size(12))
                    .width(Length::Fill)
                    .padding([6, 10])
                    .style(accent_badge_container),
            );
        }

        let run_label = if target_count > 0 {
            format!(
                "Выбрать папку и сохранить {} фото в {}...",
                target_count,
                opts.format.label()
            )
        } else {
            "Нет фото для пакетного сохранения".to_string()
        };

        let mut run_btn = button(icon_with_owned_text(
            UiIcon::Folder,
            run_label,
            15,
            13,
            if target_count > 0 {
                IconTone::OnAccentWhite
            } else {
                IconTone::AdaptiveMuted
            },
            is_light,
        ))
        .padding([8, 16])
        .style(dock_button(target_count > 0));

        if target_count > 0 && !is_busy {
            run_btn = run_btn.on_press(map_msg(ExportModalAction::PickBatchFolderAndRun));
        }

        body = body.push(
            row![
                text("Исходные файлы на диске не изменяются.")
                    .size(11)
                    .style(muted_text),
                horizontal_space(),
                run_btn,
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        );
    }

    body.into()
}
