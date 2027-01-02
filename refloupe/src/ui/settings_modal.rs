use iced::alignment::{Horizontal, Vertical};
use iced::widget::{
    button, column, container, horizontal_space, mouse_area, opaque, row, scrollable, slider,
    stack, text, text_input, Space,
};
use iced::{Alignment, Background, Color, Element, Length, Padding, Theme};

use crate::io::dedup::DedupMode;
use crate::io::project_rfb::ProjectStorageMode;
use crate::io::settings::{AppSettings, AppThemeMode};
use crate::platform::updater::CURRENT_APP_VERSION;
use crate::ui::icons::{icon_only, icon_with_text, IconTone, UiIcon};
use crate::ui::theme::{
    accent_badge_container, dock_button, floating_pill_container, muted_text, primary_text,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    Preferences,
    Shortcuts,
}

#[derive(Debug, Clone, Default)]
pub struct SettingsModalState {
    pub tab: SettingsTab,
    pub busy_update: bool,
    pub available_update_version: Option<String>,
    pub status_banner: Option<String>,
}

#[derive(Debug, Clone)]
pub enum SettingsModalAction {
    SwitchTab(SettingsTab),
    SetTheme(AppThemeMode),
    SetRamLimitMb(u32),
    SetImportPauseThresholdGb(u32),
    SetDefaultStorage(ProjectStorageMode),
    CycleDefaultDedup,
    ToggleDoubleClickBehavior,
    SetSlideshowInterval(u64),
    ToggleConfirmUnsavedClose,
    RegisterWindowsAssociations,
    UnregisterWindowsAssociations,
    GithubRepoChanged(String),
    CheckForUpdates,
    InstallAvailableUpdate,
    Close,
}

fn backdrop_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.56))),
        ..Default::default()
    }
}

pub fn view_settings_modal<'a, Message: Clone + 'a>(
    settings: &'a AppSettings,
    state: &'a SettingsModalState,
    is_light: bool,
    map_msg: fn(SettingsModalAction) -> Message,
) -> Element<'a, Message> {
    let tab_prefs = button(text("Настройки").size(13))
        .padding([5, 12])
        .style(dock_button(state.tab == SettingsTab::Preferences))
        .on_press(map_msg(SettingsModalAction::SwitchTab(
            SettingsTab::Preferences,
        )));

    let tab_keys = button(text("Клавиши (F1)").size(13))
        .padding([5, 12])
        .style(dock_button(state.tab == SettingsTab::Shortcuts))
        .on_press(map_msg(SettingsModalAction::SwitchTab(
            SettingsTab::Shortcuts,
        )));

    let header = row![
        tab_prefs,
        tab_keys,
        horizontal_space(),
        container(text(format!("v{}", CURRENT_APP_VERSION)).size(11))
            .padding([3, 8])
            .style(accent_badge_container),
        button(icon_only(
            UiIcon::Close,
            14,
            IconTone::AdaptivePrimary,
            is_light
        ))
        .padding([5, 8])
        .style(dock_button(false))
        .on_press(map_msg(SettingsModalAction::Close)),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    let content_body: Element<'a, Message> = match state.tab {
        SettingsTab::Preferences => view_preferences_tab(settings, state, is_light, map_msg),
        SettingsTab::Shortcuts => view_shortcuts_tab(),
    };

    let card = container(column![header, content_body].spacing(14))
        .width(Length::Fixed(545.0))
        .padding(Padding::from([18, 20]))
        .style(floating_pill_container);

    let backdrop = mouse_area(
        container(Space::new(Length::Fill, Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .style(backdrop_style),
    )
    .on_press(map_msg(SettingsModalAction::Close));

    let modal_layer = container(opaque(card))
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(Horizontal::Center)
        .align_y(Vertical::Center);

    stack![backdrop, modal_layer].into()
}

fn view_preferences_tab<'a, Message: Clone + 'a>(
    settings: &'a AppSettings,
    state: &'a SettingsModalState,
    is_light: bool,
    map_msg: fn(SettingsModalAction) -> Message,
) -> Element<'a, Message> {
    let mut theme_row = row![
        text("Тема интерфейса:").size(12).style(muted_text),
        horizontal_space(),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    for mode in AppThemeMode::ALL {
        theme_row = theme_row.push(
            button(text(mode.label_ru()).size(12))
                .padding([5, 11])
                .style(dock_button(settings.theme_mode == mode))
                .on_press(map_msg(SettingsModalAction::SetTheme(mode))),
        );
    }

    let ram_mb = settings.ram_cache_limit_mb;
    let ram_slider = slider(512.0..=8192.0, ram_mb as f32, move |v| {
        let stepped = ((v / 256.0).round() * 256.0) as u32;
        map_msg(SettingsModalAction::SetRamLimitMb(
            stepped.clamp(512, 8192),
        ))
    })
    .width(Length::Fill);

    let ram_block = column![
        row![
            text("Лимит кэша текстур:")
                .size(12)
                .style(muted_text),
            horizontal_space(),
            text(format!(
                "{} МБ (холст: до {} превью / {} full-res · просмотр: +/-{})",
                ram_mb,
                settings.max_canvas_preview_textures(),
                settings.max_canvas_full_res_textures(),
                settings.viewer_retain_radius()
            ))
            .size(11)
            .style(primary_text),
        ],
        ram_slider,
    ]
    .spacing(4);

    let mut pause_row = row![
        text("Пауза импорта при объёме:").size(12).style(muted_text),
        horizontal_space(),
    ]
    .spacing(5)
    .align_y(Alignment::Center);

    for gb in [4u32, 8, 16, 32] {
        pause_row = pause_row.push(
            button(text(format!("{} ГБ", gb)).size(12))
                .padding([4, 9])
                .style(dock_button(settings.import_pause_threshold_gb == gb))
                .on_press(map_msg(SettingsModalAction::SetImportPauseThresholdGb(gb))),
        );
    }

    let storage_row = row![
        text("Сохранение .rfb:").size(12).style(muted_text),
        horizontal_space(),
        button(text("Встраивать фото").size(12))
            .padding([5, 10])
            .style(dock_button(
                settings.default_storage_mode == ProjectStorageMode::EmbedAll
            ))
            .on_press(map_msg(SettingsModalAction::SetDefaultStorage(
                ProjectStorageMode::EmbedAll
            ))),
        button(text("Ссылки на диск").size(12))
            .padding([5, 10])
            .style(dock_button(
                settings.default_storage_mode == ProjectStorageMode::LinkExternal
            ))
            .on_press(map_msg(SettingsModalAction::SetDefaultStorage(
                ProjectStorageMode::LinkExternal
            ))),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    let dedup_mode: DedupMode = settings.default_dedup_mode();
    let dedup_row = row![
        text("Фильтр дубликатов:")
            .size(12)
            .style(muted_text),
        horizontal_space(),
        button(text(dedup_mode.dock_label()).size(12))
            .padding([5, 11])
            .style(dock_button(dedup_mode.is_enabled()))
            .on_press(map_msg(SettingsModalAction::CycleDefaultDedup)),
    ]
    .align_y(Alignment::Center);

    let dbl_row = row![
        text("Двойной клик в Просмотре:")
            .size(12)
            .style(muted_text),
        horizontal_space(),
        button(text(settings.double_click_behavior.label_ru()).size(12))
            .padding([5, 11])
            .style(dock_button(true))
            .on_press(map_msg(SettingsModalAction::ToggleDoubleClickBehavior)),
    ]
    .align_y(Alignment::Center);

    let mut slide_row = row![
        text("Интервал слайд-шоу:").size(12).style(muted_text),
        horizontal_space(),
    ]
    .spacing(5)
    .align_y(Alignment::Center);

    for secs in [3u64, 5, 10, 15] {
        slide_row = slide_row.push(
            button(text(format!("{} сек", secs)).size(12))
                .padding([4, 9])
                .style(dock_button(settings.slideshow_interval_secs == secs))
                .on_press(map_msg(SettingsModalAction::SetSlideshowInterval(secs))),
        );
    }

    let (safe_icon, safe_tone, safe_label) = if settings.confirm_unsaved_close {
        (
            UiIcon::CheckboxOn,
            IconTone::OnAccentWhite,
            "Предупреждать о несохранённом холсте при выходе и смене сцены",
        )
    } else {
        (
            UiIcon::CheckboxOff,
            IconTone::AdaptivePrimary,
            "Закрывать окно без вопроса (авточерновик сохраняется)",
        )
    };
    let safe_close_btn = button(icon_with_text(
        safe_icon, safe_label, 14, 12, safe_tone, is_light,
    ))
    .width(Length::Fill)
    .padding([6, 10])
    .style(dock_button(settings.confirm_unsaved_close))
    .on_press(map_msg(SettingsModalAction::ToggleConfirmUnsavedClose));

    let assoc_row = row![
        button(text("Привязать фото, .rfb и .pur в Windows").size(12))
            .width(Length::Fill)
            .padding([7, 10])
            .style(dock_button(true))
            .on_press(map_msg(SettingsModalAction::RegisterWindowsAssociations)),
        button(text("Сбросить привязку").size(12))
            .padding([7, 10])
            .style(dock_button(false))
            .on_press(map_msg(SettingsModalAction::UnregisterWindowsAssociations)),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    let repo_input = text_input("owner/repo (опционально)", &settings.github_update_repo)
        .on_input(move |s| map_msg(SettingsModalAction::GithubRepoChanged(s)))
        .padding([6, 9])
        .size(12)
        .width(Length::Fixed(195.0));

    let has_repo_slug = settings.github_update_repo.trim().contains('/');
    let check_label = if state.busy_update {
        "Проверка..."
    } else {
        "Проверить обновления"
    };
    let mut check_btn = button(text(check_label).size(12))
        .padding([6, 11])
        .style(dock_button(false));
    if !state.busy_update && has_repo_slug {
        check_btn = check_btn.on_press(map_msg(SettingsModalAction::CheckForUpdates));
    }

    let mut update_row = row![
        text("GitHub Releases:").size(12).style(muted_text),
        horizontal_space(),
        repo_input,
        check_btn,
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    if let Some(ref ver) = state.available_update_version {
        let mut install_btn = button(text(format!("Обновить до v{}", ver)).size(12))
            .padding([6, 11])
            .style(dock_button(true));
        if !state.busy_update {
            install_btn =
                install_btn.on_press(map_msg(SettingsModalAction::InstallAvailableUpdate));
        }
        update_row = update_row.push(install_btn);
    }

    let mut col = column![
        theme_row,
        ram_block,
        pause_row,
        storage_row,
        dedup_row,
        dbl_row,
        slide_row,
        safe_close_btn,
        assoc_row,
        update_row,
    ]
    .spacing(10);

    if let Some(ref banner) = state.status_banner {
        col = col.push(
            container(text(banner.as_str()).size(12))
                .width(Length::Fill)
                .padding([6, 10])
                .style(accent_badge_container),
        );
    }

    col.into()
}

fn view_shortcuts_tab<'a, Message: 'a>() -> Element<'a, Message> {
    let shortcuts: &[(&str, &str)] = &[
        ("Tab или 1 / 2", "Переключение: Просмотр <-> Холст (любая раскладка RU/EN)"),
        ("Стрелки Влево / Вправо", "Листать фото в Просмотре"),
        ("Shift + Enter", "Отправить текущее фото на Холст"),
        ("Пробел (Просмотр)", "Запустить или остановить слайд-шоу"),
        ("Пробел / H (Холст)", "Переключить «Руку» (или зажать Пробел+ЛКМ)"),
        ("Тачпад (2 пальца)", "Перемещение во все стороны · Щипок — плавный зум в курсор"),
        ("Колесо мыши", "Плавный зум в курсор (Shift — сдвиг X, Alt — сдвиг Y)"),
        ("Двойной клик", "Фокус на фото на холсте / 100% в просмотре"),
        ("F / Z / G", "Вписать / Масштаб 1:1 / Собрать сетку"),
        ("Ctrl + G / Ctrl + Shift + G", "Сгруппировать / Разгруппировать (2× клик — внутрь группы)"),
        ("Ctrl + Z / Ctrl + Y", "Отмена и повтор действий на холсте"),
        ("C / R / Shift+H / V / 0", "Обрезка / Поворот 90° / Отражение X и Y / Сброс"),
        ("N / T / A / S / P / E", "Пометки на холсте: Стикер, Текст, Стрелка, Фигура, Маркер, Ластик"),
        ("2x клик по стикеру", "Ввод текста (Ctrl+Enter — готово, Ctrl+ +/- — шрифт)"),
        ("Backspace / Delete", "Удалить выделенное с холста (файлы на диске целы)"),
        ("I", "Боковая панель формата и метаданных EXIF / XMP"),
        ("Ctrl + E / Ctrl + Shift + E", "Экспорт и склейка / Пакетная конвертация в папку"),
        ("Ctrl + C / Ctrl + V", "Копировать/вставить файлы (между окнами и в Проводник)"),
        ("Ctrl + Shift + C", "Скопировать склейку 1:1 в буфер обмена"),
        ("Ctrl + O / Ctrl + S", "Открыть файл / Сохранить сцену (.rfb)"),
        ("F11 / Esc / F1", "Чистый полный экран без рамок и панелей / Выход / Клавиши"),
    ];

    let mut list = column![].spacing(7);
    for (keys, desc) in shortcuts {
        list = list.push(
            row![
                container(text(*keys).size(11))
                    .width(Length::Fixed(180.0))
                    .padding([3, 7])
                    .style(accent_badge_container),
                text(*desc).size(12).style(primary_text),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        );
    }

    container(scrollable(list)).max_height(420.0).into()
}
