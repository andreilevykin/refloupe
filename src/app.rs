use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use glam::Vec2;
use iced::alignment::{Horizontal, Vertical};
use iced::keyboard::key::{Named, Physical};
use iced::keyboard::{self, Key, Modifiers};
use iced::mouse;
use iced::widget::{
    button, column, container, horizontal_space, mouse_area, opaque, row, stack, text, tooltip,
    Space,
};
use iced::window;
use iced::{
    event, Alignment, Element, Event, Length, Padding, Point, Size, Subscription, Task, Theme,
};

use crate::canvas::annotations::{AnnotationTool, ShapeKind};
use crate::canvas::export::{
    collect_batch_jobs_from_canvas, collect_batch_jobs_from_viewer, compute_export_plan,
    copy_stitched_to_clipboard_with_progress_blocking, export_scene_to_file_with_progress_blocking,
    ExportFormat, ExportOptions, ExportScope,
};
use crate::canvas::importer::{
    decode_lod_upgrade_blocking, decode_micro64_batch_blocking,
    import_clipboard_to_canvas_blocking, import_paths_to_canvas_with_options_blocking,
    prepare_single_source_blocking, BatchImportOutcome, ImportProgressTracker,
    ImportResumeDecision, LodUpgradeOutput, PreparedCanvasAsset,
};
use crate::canvas::item::{CanvasItemId, LodUpgradeTarget};
use crate::canvas::layout::ArrangePreset;
use crate::canvas::tile_cache::{bake_overview_tile_blocking, TileBakeResult};
use crate::canvas::transform::TransformCacheKey;
use crate::canvas::widget::{
    classify_wheel_gesture_with_touchpad_hint, is_likely_touchpad_scroll, CanvasWidgetEvent,
    WheelGesture,
};
use crate::canvas::CanvasWorkspace;
use crate::io::archive::list_archive_images;
use crate::io::converter::{
    batch_export_to_folder_blocking, convert_single_source_to_path_blocking,
    save_edited_metadata_copy_blocking, save_stripped_metadata_copy_blocking,
    suggested_copy_filename, BatchExportJobItem, BatchExportOptions, BatchExportScope,
    BatchExportSummary, BatchGeometryMode, BatchResizeLimit,
};
use crate::io::dedup::{DedupMode, DedupRegistry};
use crate::io::formats::{LodPyramid, RgbaBitmap};
use crate::io::lossless_pack::{
    extract_originals_to_dir_blocking, ExtractOriginalJob, ExtractOriginalsSummary,
    LosslessPackOptions,
};
use crate::io::metadata::{inspect_metadata_bytes, ImageMetadataReport};
use crate::io::project_rfb::{
    clear_recovery_draft, has_recovery_draft, load_rfb_project_with_progress_blocking,
    recovery_draft_path, save_recovery_draft_blocking, save_rfb_project_with_progress_blocking,
    LoadedProjectScene, RfbSaveSummary,
};
use crate::io::pur_format::{
    export_legacy_pur_with_progress_blocking, load_pur_scene_with_progress_blocking,
};
use crate::io::settings::{
    load_settings, save_settings, AppSettings, AppThemeMode, DoubleClickBehavior,
    SavedDedupSetting,
};
use crate::io::source::{
    clear_all_embedded_assets, detect_project_kind, is_project_file_path,
    is_supported_archive_path, is_supported_image_path, retain_embedded_assets, MediaSource,
    ProjectFileKind, ALL_IMAGE_EXTENSIONS, ARCHIVE_EXTENSIONS, PROJECT_EXTENSIONS,
};
use crate::io::{format_file_size, read_clipboard_image};
use crate::platform::clipboard_files::{
    copy_canvas_jobs_to_system_clipboard_blocking, read_system_clipboard_content_blocking,
    ClipboardCanvasItemEntry, ClipboardCopyJob, ClipboardCopySummary, SystemClipboardContent,
};
use crate::platform::explorer_order::list_directory_for_target;
use crate::platform::file_assoc::{
    register_windows_file_associations, unregister_windows_file_associations,
};
use crate::platform::hotkeys::normalize_shortcut_key;
use crate::platform::updater::{
    check_github_updates_blocking, install_github_update_blocking, UpdateCheckStatus,
};
use crate::ui::animation_bar::{view_animation_bar, AnimBarAction};
use crate::ui::annotation_toolbar::{view_annotation_toolbar, AnnotationBarAction};
use crate::ui::bottom_dock::{view_bottom_dock, CanvasDockStatus, DockAction, WorkspaceMode};
use crate::ui::confirm_close_modal::{
    view_confirm_close_modal, ConfirmCloseAction, ConfirmUnsavedKind,
};
use crate::ui::context_menu::{
    view_context_menu, ContextMenuAction, ContextMenuState, ContextMenuTarget,
};
use crate::ui::export_modal::{view_export_modal, BatchModalContext, ExportModalAction, ExportModalTab};
use crate::ui::icons::{icon_only, icon_with_text, IconTone, UiIcon};
use crate::ui::import_scope_modal::view_import_scope_modal;
use crate::ui::project_modal::{view_project_modal, ProjectModalAction};
use crate::ui::settings_modal::{
    view_settings_modal, SettingsModalAction, SettingsModalState, SettingsTab,
};
use crate::ui::side_drawer::{
    view_side_drawer, DrawerAction, DrawerPanelState, InspectedMediaInfo,
};
use crate::ui::theme::{
    accent_badge_container, dock_button, floating_pill_container, hotkey_tooltip,
    menu_item_button, progress_fill_container, progress_track_container, refloupe_theme_for,
    top_bar_container, workspace_container,
};
use crate::viewer::animation::AnimationPlayer;
use crate::viewer::gpu_quad::{GpuImageQuad, ViewerQuadEvent};
use crate::viewer::preloader::{decode_source_blocking, DecodedContent, LoadedMedia, Preloader};
use crate::viewer::slideshow::SlideshowController;
use crate::viewer::viewport::Viewport;

/// Результат открытия источника в режиме Просмотрщика (папка Проводника с подпапками или архив).
#[derive(Debug, Clone)]
pub struct ViewerSourceListing {
    pub sources: Vec<MediaSource>,
    pub current_index: usize,
    pub synced_with_explorer: bool,
    pub is_archive: bool,
}

/// Отложенное действие, ожидающее ответа пользователя при несохранённых изменениях на холсте.
#[derive(Debug, Clone)]
enum PendingUnsavedAction {
    ExitApp,
    OpenProject { path: PathBuf, is_recovery: bool },
    ClearCanvas,
}

impl PendingUnsavedAction {
    fn modal_kind(&self) -> ConfirmUnsavedKind {
        match self {
            PendingUnsavedAction::ExitApp => ConfirmUnsavedKind::ExitApp,
            PendingUnsavedAction::OpenProject { .. } => ConfirmUnsavedKind::ReplaceScene,
            PendingUnsavedAction::ClearCanvas => ConfirmUnsavedKind::ClearCanvas,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ViewerClipboardResult {
    Image(LoadedMedia),
    OpenPath(PathBuf),
}

#[derive(Debug, Clone)]
pub enum CanvasClipboardPasteResult {
    RefLoupeItems(Vec<(PreparedCanvasAsset, ClipboardCanvasItemEntry)>),
    Files(Vec<PathBuf>),
    Screenshot(Option<PreparedCanvasAsset>, bool, DedupRegistry),
}

#[derive(Debug, Clone)]
pub enum Message {
    // Диалоги открытия файлов, архивов и папок
    OpenViewerFileOrArchiveDialog,
    OpenArchiveInViewerDialog,
    OpenFolderDialog,
    ViewerTargetPicked(Option<PathBuf>),
    ViewerArchiveOnlyPicked(Option<PathBuf>),
    CanvasAddFilesDialog,
    CanvasAddFolderDialog,
    CanvasTargetsPicked(Vec<PathBuf>),

    // Drag & Drop и буфер обмена
    FileDropped(PathBuf),
    CopySelectedToClipboard,
    ClipboardCopyFinished(Result<ClipboardCopySummary, String>),
    PasteFromClipboard,
    ViewerClipboardLoaded(Result<ViewerClipboardResult, String>),
    CanvasClipboardImported(u64, Result<CanvasClipboardPasteResult, String>),

    // Просмотрщик (папки с подпапками + покадровый режим)
    ViewerListingReady(u64, Option<MediaSource>, Result<ViewerSourceListing, String>),
    MediaDecoded {
        generation: u64,
        is_primary: bool,
        result: Result<Option<LoadedMedia>, String>,
    },
    NextImage,
    PrevImage,
    StageActiveViewerToCanvas,
    ViewerQuad(ViewerQuadEvent),
    AnimBar(AnimBarAction),
    AnnotationBar(AnnotationBarAction),

    // Экспорт: склейка 1:1 и пакетное приведение фото к 1 формату в папку (Этап 7)
    OpenExportModalTab(ExportModalTab),
    ExportModal(ExportModalAction),
    ExportSavePathPicked(Option<PathBuf>),
    ExportFinished(u64, Result<(PathBuf, u32, u32), String>),
    BatchExportFolderPicked(Option<PathBuf>),
    BatchExportFinished(u64, Result<BatchExportSummary, String>),
    BatchExportProgressTick,
    QuickCopyStitchToClipboard,
    ClipboardStitchFinished(u64, Result<(u32, u32), String>),

    // Проекты (.rfb / .pur), авточерновик, прогресс загрузки, конвертер и метаданные
    OpenProjectDialog,
    ProjectOpenPathPicked(Option<PathBuf>),
    AppendProjectDialog,
    AppendProjectPathPicked(Option<PathBuf>),
    ProjectLoaded {
        import_gen: u64,
        is_recovery: bool,
        append_to_canvas: bool,
        result: Result<LoadedProjectScene, String>,
    },
    RestoreRecoveryDraft,
    RequestClearCanvas,
    OpenProjectSaveModal,
    QuickSaveOrOpenProjectModal,
    ProjectModal(ProjectModalAction),
    ProjectSaveRfbPathPicked(Option<PathBuf>),
    ProjectSaved(u64, Result<(PathBuf, RfbSaveSummary, u64), String>),
    ExtractOriginalsDirPicked {
        only_selected: bool,
        dir: Option<PathBuf>,
    },
    ExtractOriginalsFinished(u64, Result<ExtractOriginalsSummary, String>),
    ProjectExportPurPathPicked(Option<PathBuf>),
    PurExportFinished(u64, Result<(PathBuf, u64), String>),
    AutoDraftTick,
    AutoDraftFinished,
    ImportProgressTick,
    ImportScopeDecision(ImportResumeDecision),
    CancelActiveImport,

    Drawer(DrawerAction),
    MetadataInspected(MediaSource, ImageMetadataReport),
    ConvertSinglePathPicked(Option<PathBuf>),
    ConvertBatchDirPicked(Option<PathBuf>),
    StripMetadataPathPicked(Option<PathBuf>),
    SaveEditedMetadataPathPicked(Option<PathBuf>),
    DrawerFileOpFinished(Result<String, String>),

    AnimationTick,
    SlideshowTick,

    // Бесконечный холст
    CanvasWidget(CanvasWidgetEvent),
    CanvasBatchImported(u64, BatchImportOutcome),
    CanvasSingleStaged(u64, Option<PreparedCanvasAsset>, bool, DedupRegistry),
    CanvasLodUpgraded(
        u64,
        CanvasItemId,
        LodUpgradeTarget,
        TransformCacheKey,
        Result<LodUpgradeOutput, String>,
    ),
    CanvasMicro64BatchLoaded(
        u64,
        Vec<(CanvasItemId, Result<(Arc<LodPyramid>, (u32, u32)), String>)>,
    ),
    OverviewTileBaked(u64, TileBakeResult),
    LodDebounceTick,
    CanvasDeleteSelected,
    CanvasUndo,
    CanvasRedo,
    CanvasSelectAll,
    CanvasBringToFront,
    CanvasSendToBack,

    // Общие элементы окна и меню
    Dock(DockAction),
    ContextMenu(ContextMenuAction),
    ToggleMenu,
    CloseMenu,
    ToggleSideDrawer,
    ToggleFullscreen,
    SetSlideshowInterval(u64),
    ToggleSlideshowShuffle,
    OpenSettingsModal(SettingsTab),
    SettingsModal(SettingsModalAction),
    FileAssocFinished(Result<String, String>),
    UpdateCheckFinished(Result<UpdateCheckStatus, String>),
    UpdateInstallFinished(Result<String, String>),
    WindowCloseRequested,
    ConfirmClose(ConfirmCloseAction),

    KeyPressed {
        key: Key,
        physical: Physical,
        modifiers: Modifiers,
        text: Option<String>,
        captured_by_widget: bool,
    },
    KeyReleased {
        key: Key,
        modifiers: Modifiers,
    },
    ModifiersChanged(Modifiers),
    GlobalCursorMoved(Point),
    GlobalWheelScrolled {
        delta: mouse::ScrollDelta,
        captured_by_widget: bool,
    },
    WindowUnfocused,
    WindowResized(Size),
}

/// Текущий приоритетный источник ленты режима «Просмотр».
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewerFeedKind {
    /// Ничего ещё не открыто.
    None,
    /// Открыта папка или файл из Проводника Windows (приоритет Просмотра: очередь и индекс сохраняются).
    Explorer,
    /// Архив открыт напрямую в покадровом Просмотре.
    Archive,
    /// Вставлен одиночный кадр из буфера обмена в Просмотр.
    Clipboard,
    /// Главный источник — Холст (старт через .exe, архив на Холст, .pur или .rfb): живая лента в порядке чтения.
    CanvasLive,
}

pub struct RefLoupeApp {
    mode: WorkspaceMode,

    // Состояние Просмотрщика
    viewer_feed: ViewerFeedKind,
    viewer_sources: Vec<MediaSource>,
    current_index: usize,
    synced_with_explorer: bool,
    viewing_archive: bool,
    viewer_status_banner: Option<String>,
    preloader: Preloader,
    active_media: Option<LoadedMedia>,
    anim_player: Option<AnimationPlayer>,
    loading_error: Option<String>,
    is_loading: bool,
    viewport: Viewport,
    slideshow: SlideshowController,
    viewer_hand_pan: bool,
    viewer_space_held: bool,
    staging_viewer_to_canvas: bool,

    // Состояние Бесконечного холста
    canvas_workspace: CanvasWorkspace,
    active_import_tracker: Option<Arc<ImportProgressTracker>>,
    import_generation: u64,
    canvas_scene_generation: u64,
    lod_in_flight: usize,
    micro64_batch_in_flight: bool,
    lod_debounce_deadline: Option<Instant>,

    // Оконные флаги и модалки
    menu_open: bool,
    context_menu: Option<ContextMenuState>,
    window_size: Size,
    drawer_open: bool,
    export_modal_open: bool,
    export_modal_tab: ExportModalTab,
    export_options: ExportOptions,
    export_custom_width_input: String,
    active_stitch_tracker: Option<Arc<ImportProgressTracker>>,
    stitch_export_generation: u64,
    batch_export_options: BatchExportOptions,
    batch_custom_max_side_input: String,
    active_batch_tracker: Option<Arc<ImportProgressTracker>>,
    batch_export_generation: u64,
    batch_export_status: Option<String>,

    project_modal_open: bool,
    project_strip_metadata: bool,
    project_max_compression: bool,
    active_project_tracker: Option<Arc<ImportProgressTracker>>,
    project_save_generation: u64,
    is_saving_autodraft: bool,
    recovery_available: bool,
    drawer_panel: DrawerPanelState,

    settings: AppSettings,
    settings_modal_open: bool,
    settings_state: SettingsModalState,
    pending_unsaved_action: Option<PendingUnsavedAction>,
    current_modifiers: Modifiers,
    last_cursor_window: Option<Point>,
    last_touchpad_pan_at: Option<Instant>,
    is_fullscreen: bool,
}

impl RefLoupeApp {
    pub fn new(initial_target: Option<PathBuf>) -> (Self, Task<Message>) {
        let loaded_settings = load_settings();
        let mut preloader = Preloader::new();
        preloader.set_retain_radius(loaded_settings.viewer_retain_radius());

        let mut slideshow = SlideshowController::new();
        slideshow.set_interval_secs(loaded_settings.slideshow_interval_secs);

        let mut canvas_workspace = CanvasWorkspace::new();
        canvas_workspace.dedup_mode = loaded_settings.default_dedup_mode();
        canvas_workspace.project_storage_mode = loaded_settings.default_storage_mode;
        canvas_workspace.max_preview_textures = loaded_settings.max_canvas_preview_textures();
        canvas_workspace.max_full_res_textures = loaded_settings.max_canvas_full_res_textures();

        let mut app = Self {
            mode: WorkspaceMode::Viewer,
            viewer_feed: ViewerFeedKind::None,
            viewer_sources: Vec::new(),
            current_index: 0,
            synced_with_explorer: false,
            viewing_archive: false,
            viewer_status_banner: None,
            preloader,
            active_media: None,
            anim_player: None,
            loading_error: None,
            is_loading: false,
            viewport: Viewport::new(),
            slideshow,
            viewer_hand_pan: false,
            viewer_space_held: false,
            staging_viewer_to_canvas: false,
            canvas_workspace,
            active_import_tracker: None,
            import_generation: 0,
            canvas_scene_generation: 0,
            lod_in_flight: 0,
            micro64_batch_in_flight: false,
            lod_debounce_deadline: None,
            menu_open: false,
            context_menu: None,
            window_size: Size::new(1280.0, 800.0),
            drawer_open: false,
            export_modal_open: false,
            export_modal_tab: ExportModalTab::StitchSingleFile,
            export_options: ExportOptions::default(),
            export_custom_width_input: String::new(),
            active_stitch_tracker: None,
            stitch_export_generation: 0,
            batch_export_options: BatchExportOptions::default(),
            batch_custom_max_side_input: String::new(),
            active_batch_tracker: None,
            batch_export_generation: 0,
            batch_export_status: None,
            project_modal_open: false,
            project_strip_metadata: false,
            project_max_compression: false,
            active_project_tracker: None,
            project_save_generation: 0,
            is_saving_autodraft: false,
            recovery_available: has_recovery_draft(),
            drawer_panel: DrawerPanelState::default(),
            settings: loaded_settings,
            settings_modal_open: false,
            settings_state: SettingsModalState::default(),
            pending_unsaved_action: None,
            current_modifiers: Modifiers::empty(),
            last_cursor_window: None,
            last_touchpad_pan_at: None,
            is_fullscreen: false,
        };

        let startup_task = if let Some(target) = initial_target {
            if is_project_file_path(&target) {
                app.begin_open_project_file(target, false, false)
            } else if target.is_file() && is_supported_archive_path(&target) {
                // Архивы из Проводника сразу открываются целиком всеми изображениями в режиме Холста!
                app.mode = WorkspaceMode::Canvas;
                app.spawn_canvas_batch_import(vec![target])
            } else {
                app.begin_open_viewer_target(target)
            }
        } else {
            Task::none()
        };

        (app, startup_task)
    }

    fn is_light_mode(&self) -> bool {
        self.settings.theme_mode == AppThemeMode::Light
    }

    fn is_viewer_hand_active(&self) -> bool {
        self.viewer_hand_pan
    }

    pub fn title(&self) -> String {
        match self.mode {
            WorkspaceMode::Viewer => {
                if let Some(media) = &self.active_media {
                    let name = media.source.display_name();
                    if !self.viewer_sources.is_empty() {
                        format!(
                            "{} ({}/{}) — RefLoupe",
                            name,
                            self.current_index + 1,
                            self.viewer_sources.len()
                        )
                    } else {
                        format!("{} — RefLoupe", name)
                    }
                } else {
                    "RefLoupe".to_string()
                }
            }
            WorkspaceMode::Canvas => {
                let proj_name = self
                    .canvas_workspace
                    .current_project_path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("Новый холст");
                let dirty_mark = if self.canvas_workspace.is_dirty { " *" } else { "" };
                format!(
                    "{}{} ({} фото, {} пометок) — RefLoupe",
                    proj_name,
                    dirty_mark,
                    self.canvas_workspace.items.len(),
                    self.canvas_workspace.annotations.len()
                )
            }
        }
    }

    pub fn theme(&self) -> Theme {
        refloupe_theme_for(self.settings.theme_mode)
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![event::listen_with(handle_global_event)];

        let anim_playing = self
            .anim_player
            .as_ref()
            .map(|p| p.playing)
            .unwrap_or(false);
        if self.mode == WorkspaceMode::Viewer && anim_playing {
            subs.push(
                iced::time::every(Duration::from_millis(16)).map(|_| Message::AnimationTick),
            );
        }

        if self.mode == WorkspaceMode::Viewer
            && self.slideshow.active
            && self.viewer_sources.len() > 1
        {
            subs.push(
                iced::time::every(Duration::from_millis(250)).map(|_| Message::SlideshowTick),
            );
        }

        if self.active_import_tracker.is_some() {
            subs.push(
                iced::time::every(Duration::from_millis(50)).map(|_| Message::ImportProgressTick),
            );
        }

        if self.active_batch_tracker.is_some()
            || self.active_project_tracker.is_some()
            || self.active_stitch_tracker.is_some()
        {
            subs.push(
                iced::time::every(Duration::from_millis(50))
                    .map(|_| Message::BatchExportProgressTick),
            );
        }

        let need_lod_tick = self.mode == WorkspaceMode::Canvas
            && (self.lod_debounce_deadline.is_some()
                || (!self.micro64_batch_in_flight
                    && self.canvas_workspace.has_pending_placeholder_lods())
                || (self.canvas_workspace.tile_cache.in_flight_count() == 0
                    && self.canvas_workspace.has_pending_overview_tiles()));
        if need_lod_tick {
            subs.push(
                iced::time::every(Duration::from_millis(50)).map(|_| Message::LodDebounceTick),
            );
        }

        if self.canvas_workspace.is_dirty
            && self.canvas_workspace.total_object_count() > 0
            && self.should_auto_save_recovery_draft()
        {
            subs.push(
                iced::time::every(Duration::from_secs(45)).map(|_| Message::AutoDraftTick),
            );
        }

        Subscription::batch(subs)
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::OpenViewerFileOrArchiveDialog => {
                self.menu_open = false;
                Task::perform(
                    async {
                        let mut combined: Vec<&str> = Vec::with_capacity(
                            ALL_IMAGE_EXTENSIONS.len()
                                + ARCHIVE_EXTENSIONS.len()
                                + PROJECT_EXTENSIONS.len(),
                        );
                        combined.extend_from_slice(ALL_IMAGE_EXTENSIONS);
                        combined.extend_from_slice(ARCHIVE_EXTENSIONS);
                        combined.extend_from_slice(PROJECT_EXTENSIONS);

                        rfd::AsyncFileDialog::new()
                            .set_title("Открыть фото, архив или сцену (.rfb / .pur)")
                            .add_filter("Все поддерживаемые файлы", &combined)
                            .add_filter("Проекты сцен (.rfb, .pur)", PROJECT_EXTENSIONS)
                            .add_filter("Архивы на Холст (ZIP, 7z, RAR, TAR)", ARCHIVE_EXTENSIONS)
                            .add_filter("Изображения", ALL_IMAGE_EXTENSIONS)
                            .pick_file()
                            .await
                            .map(|f| f.path().to_path_buf())
                    },
                    Message::ViewerTargetPicked,
                )
            }

            Message::OpenArchiveInViewerDialog => {
                self.menu_open = false;
                Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .set_title("Полистать архив покадрово в Просмотрщике")
                            .add_filter("Архивы (ZIP, 7z, RAR, TAR)", ARCHIVE_EXTENSIONS)
                            .pick_file()
                            .await
                            .map(|f| f.path().to_path_buf())
                    },
                    Message::ViewerArchiveOnlyPicked,
                )
            }

            Message::ViewerArchiveOnlyPicked(Some(path)) => {
                self.mode = WorkspaceMode::Viewer;
                self.begin_open_viewer_target(path)
            }
            Message::ViewerArchiveOnlyPicked(None) => Task::none(),

            Message::OpenFolderDialog => {
                self.menu_open = false;
                if self.mode == WorkspaceMode::Viewer {
                    Task::perform(
                        async {
                            rfd::AsyncFileDialog::new()
                                .set_title("Открыть папку (включая вложенные подпапки) в Просмотрщике")
                                .pick_folder()
                                .await
                                .map(|f| f.path().to_path_buf())
                        },
                        Message::ViewerTargetPicked,
                    )
                } else {
                    self.update(Message::CanvasAddFolderDialog)
                }
            }

            Message::ViewerTargetPicked(Some(path)) => {
                if is_project_file_path(&path) {
                    self.request_open_project_file(path, false)
                } else if path.is_file() && is_supported_archive_path(&path) {
                    self.slideshow.stop();
                    self.mode = WorkspaceMode::Canvas;
                    self.spawn_canvas_batch_import(vec![path])
                } else {
                    self.begin_open_viewer_target(path)
                }
            }
            Message::ViewerTargetPicked(None) => Task::none(),

            Message::CanvasAddFilesDialog => {
                self.menu_open = false;
                Task::perform(
                    async {
                        let mut combined: Vec<&str> = Vec::with_capacity(
                            ALL_IMAGE_EXTENSIONS.len()
                                + ARCHIVE_EXTENSIONS.len()
                                + PROJECT_EXTENSIONS.len(),
                        );
                        combined.extend_from_slice(ALL_IMAGE_EXTENSIONS);
                        combined.extend_from_slice(ARCHIVE_EXTENSIONS);
                        combined.extend_from_slice(PROJECT_EXTENSIONS);

                        let picked = rfd::AsyncFileDialog::new()
                            .set_title("Добавить фото, архивы или сцены (.pur / .rfb) на холст")
                            .add_filter(
                                "Все поддерживаемые (фото, архивы, .pur, .rfb)",
                                &combined,
                            )
                            .add_filter("Сцены PureRef и RefLoupe (.pur, .rfb)", PROJECT_EXTENSIONS)
                            .add_filter("Архивы (ZIP, 7z, RAR, TAR)", ARCHIVE_EXTENSIONS)
                            .add_filter("Изображения", ALL_IMAGE_EXTENSIONS)
                            .pick_files()
                            .await
                            .unwrap_or_default();

                        picked
                            .into_iter()
                            .map(|h| h.path().to_path_buf())
                            .collect()
                    },
                    Message::CanvasTargetsPicked,
                )
            }

            Message::CanvasAddFolderDialog => {
                self.menu_open = false;
                Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .set_title("Добавить папку (со всеми подпапками) на холст")
                            .pick_folder()
                            .await
                            .map(|h| vec![h.path().to_path_buf()])
                            .unwrap_or_default()
                    },
                    Message::CanvasTargetsPicked,
                )
            }

            Message::CanvasTargetsPicked(paths) => {
                if paths.is_empty() {
                    return Task::none();
                }
                if paths.len() == 1 && is_project_file_path(&paths[0]) {
                    let only = paths.into_iter().next().unwrap();
                    if self.canvas_workspace.total_object_count() > 0 {
                        return self.begin_open_project_file(only, false, true);
                    }
                    return self.request_open_project_file(only, false);
                }
                self.spawn_canvas_batch_import(paths)
            }

            Message::FileDropped(path) => {
                if is_project_file_path(&path) {
                    // На непустой холст сцена `.rfb`/`.pur` добавляется аддитивно без сброса текущего холста!
                    if self.canvas_workspace.total_object_count() > 0 {
                        self.begin_open_project_file(path, false, true)
                    } else {
                        self.request_open_project_file(path, false)
                    }
                } else if path.is_file() && is_supported_archive_path(&path) {
                    self.slideshow.stop();
                    self.mode = WorkspaceMode::Canvas;
                    self.spawn_canvas_batch_import(vec![path])
                } else if self.mode == WorkspaceMode::Viewer {
                    self.begin_open_viewer_target(path)
                } else {
                    self.spawn_canvas_batch_import(vec![path])
                }
            }

            Message::ImportProgressTick => Task::none(),

            Message::ImportScopeDecision(decision) => {
                if decision == ImportResumeDecision::Cancel {
                    return self.update(Message::CancelActiveImport);
                }
                if let Some(ref tracker) = self.active_import_tracker {
                    tracker.resolve_pause(decision);
                }
                Task::none()
            }

            Message::CancelActiveImport => {
                if let Some(tracker) = self.active_import_tracker.take() {
                    tracker.cancel();
                }
                self.import_generation = self.import_generation.wrapping_add(1);
                self.canvas_workspace.is_importing = false;
                self.reclaim_unused_embedded_assets();
                self.canvas_workspace.last_status =
                    Some("Загрузка отменена пользователем".to_string());
                Task::none()
            }

            Message::ViewerListingReady(gen_id, instant_source_opt, result) => {
                if gen_id != self.preloader.current_generation() {
                    return Task::none();
                }
                match result {
                    Ok(listing) => {
                        let same_instant_target = instant_source_opt.is_some()
                            && instant_source_opt.as_ref()
                                == listing.sources.get(listing.current_index);

                        self.viewer_feed = if listing.is_archive {
                            ViewerFeedKind::Archive
                        } else {
                            ViewerFeedKind::Explorer
                        };
                        self.viewer_sources = listing.sources;
                        self.current_index = listing.current_index;
                        self.synced_with_explorer = listing.synced_with_explorer;
                        self.viewing_archive = listing.is_archive;
                        self.viewer_status_banner = None;

                        if same_instant_target {
                            // Мгновенно открытый кадр уже на экране (или додекодируется в этом же `gen_id`):
                            // не сбрасываем его масштаб/кэш, а просто тихо догружаем соседей.
                            self.preloader
                                .evict_outside_window(&self.viewer_sources, self.current_index);
                            self.reclaim_unused_embedded_assets();
                            return self.spawn_viewer_neighbor_preloads(gen_id);
                        }

                        self.preloader.clear();
                        self.reclaim_unused_embedded_assets();
                        self.navigate_to_index(self.current_index)
                    }
                    Err(err_msg) => {
                        // Если мгновенный кадр уже успешно открыт — оставляем его на экране без ошибки
                        if instant_source_opt.is_some() && self.active_media.is_some() {
                            return Task::none();
                        }
                        self.is_loading = false;
                        self.loading_error = Some(err_msg);
                        Task::none()
                    }
                }
            }

            Message::MediaDecoded {
                generation,
                is_primary,
                result,
            } => {
                if generation != self.preloader.current_generation() {
                    return Task::none();
                }

                match result {
                    Ok(Some(media)) => {
                        let is_current_target = self
                            .viewer_sources
                            .get(self.current_index)
                            .map(|s| s == &media.source)
                            .unwrap_or(is_primary);

                        self.preloader.insert(media.clone());

                        if is_current_target {
                            self.apply_active_media(media);
                            return self.maybe_refresh_drawer_metadata();
                        }
                    }
                    Ok(None) => {}
                    Err(err_msg) => {
                        if is_primary {
                            self.is_loading = false;
                            self.loading_error =
                                Some(format!("Не удалось декодировать кадр: {}", err_msg));
                        }
                    }
                }
                Task::none()
            }

            Message::StageActiveViewerToCanvas => {
                self.menu_open = false;
                self.slideshow.stop();
                self.mode = WorkspaceMode::Canvas;

                let Some(media) = &self.active_media else {
                    return Task::none();
                };

                if self.canvas_workspace.focus_existing_source(&media.source) {
                    self.canvas_workspace.last_status =
                        Some("Этот кадр уже размещён на холсте — сфокусирован".to_string());
                    return self.schedule_canvas_lod_upgrades();
                }

                if self.staging_viewer_to_canvas {
                    return Task::none();
                }
                self.staging_viewer_to_canvas = true;

                let scene_gen = self.canvas_scene_generation;
                let src = media.source.clone();
                let dedup_mode = self.canvas_workspace.dedup_mode;
                let reg = (*self.canvas_workspace.dedup_registry).clone();
                if matches!(src, MediaSource::Clipboard { .. }) {
                    return Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                import_clipboard_to_canvas_blocking(dedup_mode, reg)
                                    .unwrap_or((None, false, DedupRegistry::new()))
                            })
                            .await
                            .unwrap_or((None, false, DedupRegistry::new()))
                        },
                        move |(asset, dup, reg)| {
                            Message::CanvasSingleStaged(scene_gen, asset, dup, reg)
                        },
                    );
                }
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            prepare_single_source_blocking(src, dedup_mode, reg)
                        })
                        .await
                        .unwrap_or((None, false, DedupRegistry::new()))
                    },
                    move |(asset, dup, reg)| {
                        Message::CanvasSingleStaged(scene_gen, asset, dup, reg)
                    },
                )
            }

            Message::CopySelectedToClipboard => {
                self.menu_open = false;
                let jobs: Vec<ClipboardCopyJob> = if self.mode == WorkspaceMode::Viewer {
                    if let Some(media) = &self.active_media {
                        let fallback_bmp = self
                            .canvas_workspace
                            .items
                            .iter()
                            .find(|it| it.source == media.source)
                            .map(|it| it.best_in_memory_bitmap().clone());
                        vec![ClipboardCopyJob::from_viewer_source(
                            media.source.clone(),
                            fallback_bmp,
                        )]
                    } else {
                        Vec::new()
                    }
                } else {
                    let mut selected_items: Vec<&crate::canvas::item::CanvasItem> = self
                        .canvas_workspace
                        .items
                        .iter()
                        .filter(|it| self.canvas_workspace.selected.contains(&it.id))
                        .collect();
                    selected_items.sort_by_key(|it| it.z_index);
                    selected_items
                        .into_iter()
                        .map(ClipboardCopyJob::from_canvas_item)
                        .collect()
                };

                if jobs.is_empty() {
                    if self.mode != WorkspaceMode::Viewer {
                        self.canvas_workspace.last_status =
                            Some("Выделите фото для копирования (Ctrl+C)".to_string());
                    }
                    return Task::none();
                }

                if self.mode != WorkspaceMode::Viewer {
                    self.canvas_workspace.last_status = Some(format!(
                        "Копирование в буфер обмена ({} фото)...",
                        jobs.len()
                    ));
                }

                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            copy_canvas_jobs_to_system_clipboard_blocking(jobs)
                                .map_err(|e| e.to_string())
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    Message::ClipboardCopyFinished,
                )
            }

            Message::ClipboardCopyFinished(result) => {
                match result {
                    Ok(summary) => {
                        let msg = if summary.copied_items == 1 {
                            "Скопирован файл в буфер (Ctrl+V в другом окне или Проводнике)"
                                .to_string()
                        } else {
                            format!(
                                "Скопировано файлов: {} (Ctrl+V в другом окне или Проводнике)",
                                summary.copied_items
                            )
                        };
                        if self.mode == WorkspaceMode::Viewer {
                            self.viewer_status_banner = Some(msg);
                        } else {
                            self.canvas_workspace.last_status = Some(msg);
                        }
                    }
                    Err(err) => {
                        let msg = format!("Ошибка копирования (Ctrl+C): {}", err);
                        if self.mode == WorkspaceMode::Viewer {
                            self.viewer_status_banner = Some(msg);
                        } else {
                            self.canvas_workspace.last_status = Some(msg);
                        }
                    }
                }
                Task::none()
            }

            Message::PasteFromClipboard => {
                self.menu_open = false;
                if self.mode == WorkspaceMode::Viewer {
                    Task::perform(
                        async {
                            tokio::task::spawn_blocking(|| {
                                match read_system_clipboard_content_blocking() {
                                    Some(SystemClipboardContent::RefLoupeItems(payload)) => {
                                        if let Some(first) = payload.items.into_iter().next() {
                                            return Ok(ViewerClipboardResult::OpenPath(
                                                PathBuf::from(first.file_path),
                                            ));
                                        }
                                    }
                                    Some(SystemClipboardContent::Files(paths)) => {
                                        if let Some(first) = paths.into_iter().next() {
                                            return Ok(ViewerClipboardResult::OpenPath(first));
                                        }
                                    }
                                    None => {}
                                }
                                read_clipboard_image()
                                    .map(ViewerClipboardResult::Image)
                                    .map_err(|e| e.to_string())
                            })
                            .await
                            .unwrap_or_else(|e| Err(e.to_string()))
                        },
                        Message::ViewerClipboardLoaded,
                    )
                } else {
                    let scene_gen = self.canvas_scene_generation;
                    let dedup_mode = self.canvas_workspace.dedup_mode;
                    let registry = (*self.canvas_workspace.dedup_registry).clone();
                    Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                use rayon::prelude::*;

                                match read_system_clipboard_content_blocking() {
                                    Some(SystemClipboardContent::RefLoupeItems(payload)) => {
                                        let decoded: Vec<(
                                            PreparedCanvasAsset,
                                            ClipboardCanvasItemEntry,
                                        )> = payload
                                            .items
                                            .into_par_iter()
                                            .filter_map(|entry| {
                                                let src = MediaSource::DiskFile(PathBuf::from(
                                                    &entry.file_path,
                                                ));
                                                let (asset_opt, _, _) =
                                                    prepare_single_source_blocking(
                                                        src,
                                                        DedupMode::Off,
                                                        DedupRegistry::new(),
                                                    );
                                                asset_opt.map(|a| (a, entry))
                                            })
                                            .collect();
                                        if !decoded.is_empty() {
                                            return Ok(CanvasClipboardPasteResult::RefLoupeItems(
                                                decoded,
                                            ));
                                        }
                                    }
                                    Some(SystemClipboardContent::Files(paths)) => {
                                        return Ok(CanvasClipboardPasteResult::Files(paths));
                                    }
                                    None => {}
                                }

                                let (asset_opt, was_dup, updated_reg) =
                                    import_clipboard_to_canvas_blocking(dedup_mode, registry)
                                        .map_err(|e| e.to_string())?;
                                Ok(CanvasClipboardPasteResult::Screenshot(
                                    asset_opt,
                                    was_dup,
                                    updated_reg,
                                ))
                            })
                            .await
                            .unwrap_or_else(|e| Err(e.to_string()))
                        },
                        move |res| Message::CanvasClipboardImported(scene_gen, res),
                    )
                }
            }

            Message::ViewerClipboardLoaded(Ok(ViewerClipboardResult::OpenPath(path))) => {
                if is_project_file_path(&path) {
                    if self.canvas_workspace.total_object_count() > 0 {
                        self.begin_open_project_file(path, false, true)
                    } else {
                        self.request_open_project_file(path, false)
                    }
                } else {
                    self.begin_open_viewer_target(path)
                }
            }

            Message::ViewerClipboardLoaded(Ok(ViewerClipboardResult::Image(media))) => {
                self.preloader.next_generation();
                self.slideshow.stop();
                self.viewer_feed = ViewerFeedKind::Clipboard;
                self.viewer_sources.clear();
                self.current_index = 0;
                self.synced_with_explorer = false;
                self.viewing_archive = false;
                self.viewer_status_banner = None;
                self.apply_active_media(media);
                Task::none()
            }

            Message::ViewerClipboardLoaded(Err(err)) => {
                tracing::debug!("Буфер обмена не содержит изображения: {}", err);
                Task::none()
            }

            Message::CanvasClipboardImported(scene_gen, Ok(paste_res)) => {
                if scene_gen != self.canvas_scene_generation {
                    return Task::none();
                }
                match paste_res {
                    CanvasClipboardPasteResult::RefLoupeItems(entries) => {
                        let center = self.canvas_workspace.camera.viewport_center_world();
                        let added = self
                            .canvas_workspace
                            .insert_clipboard_canvas_items(entries, center);
                        if added > 0 {
                            self.invalidate_canvas_live_viewer_cache();
                            if self.viewer_feed == ViewerFeedKind::None {
                                self.viewer_feed = ViewerFeedKind::CanvasLive;
                            }
                            self.canvas_workspace.last_status = Some(format!(
                                "Вставлено фото из буфера: {} (Ctrl+Z — отменить)",
                                added
                            ));
                            return self.schedule_canvas_lod_upgrades();
                        }
                        Task::none()
                    }
                    CanvasClipboardPasteResult::Files(paths) => {
                        if paths.len() == 1 && is_project_file_path(&paths[0]) {
                            let only = paths.into_iter().next().unwrap();
                            if self.canvas_workspace.total_object_count() > 0 {
                                return self.begin_open_project_file(only, false, true);
                            }
                            return self.request_open_project_file(only, false);
                        }
                        self.spawn_canvas_batch_import(paths)
                    }
                    CanvasClipboardPasteResult::Screenshot(asset_opt, was_dup, updated_reg) => {
                        if let Some(asset) = asset_opt {
                            let center = self.canvas_workspace.camera.viewport_center_world();
                            self.canvas_workspace.insert_prepared_batch_with_registry(
                                vec![asset],
                                updated_reg,
                                Some(center),
                                false,
                            );
                            self.invalidate_canvas_live_viewer_cache();
                            if self.viewer_feed == ViewerFeedKind::None {
                                self.viewer_feed = ViewerFeedKind::CanvasLive;
                            }
                            self.canvas_workspace.last_status =
                                Some("Вставлено изображение из буфера обмена".to_string());
                            return self.schedule_canvas_lod_upgrades();
                        } else if was_dup {
                            self.canvas_workspace.last_status =
                                Some("Дубликат из буфера обмена пропущен".to_string());
                        }
                        Task::none()
                    }
                }
            }

            Message::CanvasClipboardImported(_, Err(_)) => Task::none(),

            Message::NextImage => {
                if self.viewer_sources.len() > 1 {
                    let next = (self.current_index + 1) % self.viewer_sources.len();
                    return self.navigate_to_index(next);
                }
                Task::none()
            }

            Message::PrevImage => {
                if self.viewer_sources.len() > 1 {
                    let prev = if self.current_index == 0 {
                        self.viewer_sources.len() - 1
                    } else {
                        self.current_index - 1
                    };
                    return self.navigate_to_index(prev);
                }
                Task::none()
            }

            Message::ViewerQuad(quad_event) => {
                if let ViewerQuadEvent::RightClickContext {
                    cursor_local,
                    viewport_size,
                } = quad_event
                {
                    self.menu_open = false;
                    let top_off = self.top_bar_offset_px();
                    self.window_size = Size::new(
                        viewport_size.x.max(320.0),
                        (viewport_size.y + top_off).max(240.0),
                    );
                    let is_fit = self.viewport.mode == crate::viewer::viewport::ZoomMode::FitToWindow;
                    let is_actual = self.viewport.mode == crate::viewer::viewport::ZoomMode::Manual
                        && self.viewport.zoom_percent() == 100;
                    self.context_menu = Some(ContextMenuState {
                        screen_pos: Vec2::new(cursor_local.x, cursor_local.y + top_off),
                        target: ContextMenuTarget::ViewerImage {
                            has_media: self.active_media.is_some(),
                            is_fit,
                            is_actual,
                            slideshow_active: self.slideshow.active,
                        },
                        is_fullscreen: self.is_fullscreen,
                    });
                    return Task::none();
                }

                self.context_menu = None;
                if let Some(media) = &self.active_media {
                    let (w, h) = media.content.dimensions();
                    let img_size = Vec2::new(w as f32, h as f32);

                    match quad_event {
                        ViewerQuadEvent::Pan {
                            delta,
                            viewport_size,
                        } => {
                            self.viewport.sync_bounds(viewport_size, img_size);
                            self.viewport.pan(delta);
                        }
                        ViewerQuadEvent::DoubleClick { viewport_size } => {
                            match self.settings.double_click_behavior {
                                DoubleClickBehavior::ToggleFitOrActual => {
                                    self.viewport.sync_bounds(viewport_size, img_size);
                                    self.viewport.toggle_fit_or_actual();
                                }
                                DoubleClickBehavior::ToggleFullscreen => {
                                    return self.update(Message::ToggleFullscreen);
                                }
                            }
                        }
                        ViewerQuadEvent::RightClickContext { .. } => {}
                    }
                }
                Task::none()
            }

            Message::CanvasWidget(ev) => {
                if let CanvasWidgetEvent::RightClickContext {
                    screen_pos,
                    world_pt,
                    viewport_size,
                } = ev
                {
                    self.menu_open = false;
                    let top_off = self.top_bar_offset_px();
                    self.window_size = Size::new(
                        viewport_size.x.max(320.0),
                        (viewport_size.y + top_off).max(240.0),
                    );
                    let target = self.canvas_workspace.prepare_context_menu_target(world_pt);
                    self.context_menu = Some(ContextMenuState {
                        screen_pos: Vec2::new(screen_pos.x, screen_pos.y + top_off),
                        target,
                        is_fullscreen: self.is_fullscreen,
                    });
                    return self.maybe_refresh_drawer_metadata();
                }

                if let CanvasWidgetEvent::SyncViewport(vp) = ev {
                    let top_off = self.top_bar_offset_px();
                    self.window_size = Size::new(vp.x.max(320.0), (vp.y + top_off).max(240.0));
                }
                let is_continuous_nav = matches!(
                    ev,
                    CanvasWidgetEvent::WheelZoom { .. }
                        | CanvasWidgetEvent::Pan { .. }
                        | CanvasWidgetEvent::UpdateMoveDrag { .. }
                );
                self.context_menu = None;
                let needs_lod_check = self.canvas_workspace.apply_widget_event(ev);
                let meta_task = self.maybe_refresh_drawer_metadata();
                if needs_lod_check {
                    let lod_task = if is_continuous_nav {
                        self.schedule_canvas_lod_debounced()
                    } else {
                        self.schedule_canvas_lod_upgrades()
                    };
                    return Task::batch([lod_task, meta_task]);
                }
                meta_task
            }

            Message::CanvasBatchImported(gen_id, outcome) => {
                if gen_id != self.import_generation {
                    return Task::none();
                }
                self.active_import_tracker = None;
                self.canvas_workspace.is_importing = false;

                let added = self.canvas_workspace.insert_prepared_batch_with_registry(
                    outcome.assets,
                    outcome.registry,
                    None,
                    false,
                );
                if added > 0 {
                    self.invalidate_canvas_live_viewer_cache();
                    if self.viewer_feed == ViewerFeedKind::None {
                        self.viewer_feed = ViewerFeedKind::CanvasLive;
                    }
                }

                let mut note = format!("Добавлено: {}", added);
                if outcome.skipped_duplicates > 0 {
                    note.push_str(&format!(" · дублей отсеяно: {}", outcome.skipped_duplicates));
                }
                if outcome.skipped_by_limit > 0 {
                    note.push_str(&format!(" · отсечено лимитом: {}", outcome.skipped_by_limit));
                }
                if outcome.failed_count > 0 {
                    note.push_str(&format!(" · ошибок чтения: {}", outcome.failed_count));
                }
                self.canvas_workspace.last_status = Some(note);
                self.schedule_canvas_lod_upgrades()
            }

            Message::CanvasSingleStaged(scene_gen, asset_opt, was_dup, updated_reg) => {
                self.staging_viewer_to_canvas = false;
                if scene_gen != self.canvas_scene_generation {
                    return Task::none();
                }
                if let Some(asset) = asset_opt {
                    self.canvas_workspace.insert_prepared_batch_with_registry(
                        vec![asset],
                        updated_reg,
                        None,
                        true,
                    );
                    self.canvas_workspace.last_status =
                        Some("Фото отправлено на Холст (Ctrl+Z — отменить)".to_string());
                    return self.schedule_canvas_lod_upgrades();
                } else if was_dup {
                    self.canvas_workspace.last_status =
                        Some("Такое фото уже есть на холсте (пропущен дубликат)".to_string());
                }
                Task::none()
            }

            Message::CanvasLodUpgraded(scene_gen, item_id, target, key, result) => {
                if scene_gen != self.canvas_scene_generation {
                    return Task::none();
                }
                self.lod_in_flight = self.lod_in_flight.saturating_sub(1);
                let mut lod_visual_changed = false;
                if let Some(item) = self
                    .canvas_workspace
                    .items
                    .iter_mut()
                    .find(|it| it.id == item_id)
                {
                    match target {
                        LodUpgradeTarget::InitialMicro64 => {
                            item.thumb_256_loading = false;
                            match result {
                                Ok(LodUpgradeOutput::InitialMicro64 { lod, orig_dims }) => {
                                    item.lod = lod;
                                    item.micro_only_lod = true;
                                    if orig_dims.0 > 0 && orig_dims.1 > 0 {
                                        item.original_dims = orig_dims;
                                    }
                                    if item.has_nondestructive_transform() {
                                        item.refresh_transform_cache(false);
                                    }
                                    lod_visual_changed = true;
                                }
                                _ => {
                                    item.initial_lod_failed = true;
                                }
                            }
                        }
                        LodUpgradeTarget::InitialLod => {
                            item.thumb_256_loading = false;
                            match result {
                                Ok(LodUpgradeOutput::InitialLod { lod, orig_dims }) => {
                                    item.lod = lod;
                                    item.micro_only_lod = false;
                                    if orig_dims.0 > 0 && orig_dims.1 > 0 {
                                        item.original_dims = orig_dims;
                                    }
                                    if item.has_nondestructive_transform() {
                                        item.refresh_transform_cache(false);
                                    }
                                    lod_visual_changed = true;
                                }
                                _ => {
                                    item.initial_lod_failed = true;
                                }
                            }
                        }
                        LodUpgradeTarget::Thumb256 => {
                            item.thumb_256_loading = false;
                            if let Ok(LodUpgradeOutput::Texture(handle)) = result {
                                item.thumb_256 = Some(handle);
                            }
                        }
                        LodUpgradeTarget::FullRes => {
                            item.full_res_loading = false;
                            if let Ok(LodUpgradeOutput::Texture(handle)) = result {
                                if !item.has_nondestructive_transform() {
                                    item.full_res = Some(handle);
                                }
                            }
                        }
                        LodUpgradeTarget::Preview1024 => {
                            item.preview_1024_loading = false;
                            if let Ok(LodUpgradeOutput::Texture(handle)) = result {
                                item.preview_1024 = Some(handle);
                            }
                        }
                        LodUpgradeTarget::TransformedPreview1024 => {
                            item.preview_1024_loading = false;
                            if let Ok(LodUpgradeOutput::Texture(handle)) = result {
                                if item.transform_key() == key {
                                    item.derived_cache.preview_entry = Some((key, handle));
                                }
                            }
                        }
                    }
                }
                if lod_visual_changed {
                    self.canvas_workspace.notify_item_lod_updated(item_id);
                }
                // Если камера сейчас неподвижна — сразу подхватываем следующую пачку видимых карточек / превью
                if self.mode == WorkspaceMode::Canvas && self.lod_debounce_deadline.is_none() {
                    return self.schedule_canvas_lod_upgrades();
                }
                Task::none()
            }

            Message::CanvasMicro64BatchLoaded(scene_gen, batch_results) => {
                if scene_gen != self.canvas_scene_generation {
                    return Task::none();
                }
                self.micro64_batch_in_flight = false;

                let mut updated_ids: Vec<CanvasItemId> = Vec::with_capacity(batch_results.len());
                let mut id_to_idx: std::collections::HashMap<CanvasItemId, usize> =
                    std::collections::HashMap::with_capacity(self.canvas_workspace.items.len());
                for (idx, it) in self.canvas_workspace.items.iter().enumerate() {
                    id_to_idx.insert(it.id, idx);
                }

                for (item_id, res) in batch_results {
                    if let Some(&idx) = id_to_idx.get(&item_id) {
                        let item = &mut self.canvas_workspace.items[idx];
                        item.thumb_256_loading = false;
                        match res {
                            Ok((lod, orig_dims)) => {
                                item.lod = lod;
                                item.micro_only_lod = true;
                                if orig_dims.0 > 0 && orig_dims.1 > 0 {
                                    item.original_dims = orig_dims;
                                }
                                if item.has_nondestructive_transform() {
                                    item.refresh_transform_cache(false);
                                }
                                updated_ids.push(item_id);
                            }
                            Err(_) => {
                                item.initial_lod_failed = true;
                            }
                        }
                    }
                }

                for item_id in updated_ids {
                    self.canvas_workspace.notify_item_lod_updated(item_id);
                }

                if self.mode == WorkspaceMode::Canvas && self.lod_debounce_deadline.is_none() {
                    return self.schedule_canvas_lod_upgrades();
                }
                Task::none()
            }

            Message::OverviewTileBaked(scene_gen, baked) => {
                if scene_gen != self.canvas_scene_generation {
                    return Task::none();
                }
                self.canvas_workspace.apply_baked_overview_tile(baked);
                if self.mode == WorkspaceMode::Canvas && self.lod_debounce_deadline.is_none() {
                    return self.schedule_canvas_lod_upgrades();
                }
                Task::none()
            }

            Message::LodDebounceTick => {
                if self.mode != WorkspaceMode::Canvas {
                    self.lod_debounce_deadline = None;
                    return Task::none();
                }
                if let Some(deadline) = self.lod_debounce_deadline {
                    if Instant::now() < deadline {
                        return Task::none();
                    }
                    self.lod_debounce_deadline = None;
                }
                self.schedule_canvas_lod_upgrades()
            }

            Message::CanvasDeleteSelected => {
                if self.canvas_workspace.delete_selected() > 0 {
                    self.invalidate_canvas_live_viewer_cache();
                    self.reclaim_unused_embedded_assets();
                    let lod_task = self.schedule_canvas_lod_upgrades();
                    let meta_task = self.maybe_refresh_drawer_metadata();
                    return Task::batch([lod_task, meta_task]);
                }
                Task::none()
            }

            Message::CanvasUndo => {
                if self.canvas_workspace.undo() {
                    self.bump_canvas_scene_generation();
                    self.invalidate_canvas_live_viewer_cache();
                    self.reclaim_unused_embedded_assets();
                    let lod_task = self.schedule_canvas_lod_upgrades();
                    let meta_task = self.maybe_refresh_drawer_metadata();
                    return Task::batch([lod_task, meta_task]);
                }
                Task::none()
            }

            Message::CanvasRedo => {
                if self.canvas_workspace.redo() {
                    self.bump_canvas_scene_generation();
                    self.invalidate_canvas_live_viewer_cache();
                    self.reclaim_unused_embedded_assets();
                    let lod_task = self.schedule_canvas_lod_upgrades();
                    let meta_task = self.maybe_refresh_drawer_metadata();
                    return Task::batch([lod_task, meta_task]);
                }
                Task::none()
            }

            Message::CanvasSelectAll => {
                self.canvas_workspace.select_all();
                Task::none()
            }

            Message::CanvasBringToFront => {
                self.canvas_workspace.bring_selected_to_front();
                self.schedule_canvas_lod_upgrades()
            }

            Message::CanvasSendToBack => {
                self.canvas_workspace.send_selected_to_back();
                self.schedule_canvas_lod_upgrades()
            }

            Message::Dock(action) => match action {
                DockAction::SwitchMode(target_mode) => self.switch_workspace_mode(target_mode),
                DockAction::StageViewerMediaToCanvas => {
                    self.update(Message::StageActiveViewerToCanvas)
                }
                DockAction::FitToWindow => {
                    self.viewport.fit_to_window();
                    Task::none()
                }
                DockAction::ActualPixels => {
                    self.viewport.set_actual_pixels();
                    Task::none()
                }
                DockAction::ToggleSlideshow => self.toggle_slideshow_with_feedback(),
                DockAction::ToggleHandPan => {
                    if self.mode == WorkspaceMode::Viewer {
                        self.viewer_hand_pan = !self.viewer_hand_pan;
                    } else {
                        self.canvas_workspace.toggle_hand_mode();
                    }
                    Task::none()
                }
                DockAction::AddFilesOrArchives => self.update(Message::CanvasAddFilesDialog),
                DockAction::ToggleAnnotationsBar => {
                    self.canvas_workspace.toggle_annotations_panel();
                    Task::none()
                }
                DockAction::ToggleMagneticSnap => {
                    self.canvas_workspace.toggle_magnetic_snap();
                    Task::none()
                }
                DockAction::CanvasFitAll => {
                    self.canvas_workspace.fit_all_or_selection(true);
                    self.schedule_canvas_lod_upgrades()
                }
                DockAction::OpenExportModal => {
                    self.update(Message::OpenExportModalTab(ExportModalTab::StitchSingleFile))
                }
            },

            Message::ContextMenu(action) => {
                self.context_menu = None;
                match action {
                    ContextMenuAction::Close => Task::none(),
                    ContextMenuAction::OpenImageInViewer(item_id) => {
                        self.open_canvas_item_in_viewer(item_id)
                    }
                    ContextMenuAction::CopySelected => self.update(Message::CopySelectedToClipboard),
                    ContextMenuAction::ToggleCrop => {
                        self.canvas_workspace.toggle_crop_mode();
                        self.schedule_canvas_lod_upgrades()
                    }
                    ContextMenuAction::RotateCw90 => {
                        self.canvas_workspace.rotate_selected_by(90.0);
                        self.schedule_canvas_lod_upgrades()
                    }
                    ContextMenuAction::RotateCcw90 => {
                        self.canvas_workspace.rotate_selected_by(-90.0);
                        self.schedule_canvas_lod_upgrades()
                    }
                    ContextMenuAction::FlipHorizontal => {
                        self.canvas_workspace.flip_selected_horizontal();
                        self.schedule_canvas_lod_upgrades()
                    }
                    ContextMenuAction::FlipVertical => {
                        self.canvas_workspace.flip_selected_vertical();
                        self.schedule_canvas_lod_upgrades()
                    }
                    ContextMenuAction::ResetTransforms => {
                        self.canvas_workspace.reset_selected_transforms();
                        self.schedule_canvas_lod_upgrades()
                    }
                    ContextMenuAction::GroupSelected => {
                        self.canvas_workspace.group_selected();
                        Task::none()
                    }
                    ContextMenuAction::UngroupSelected => {
                        self.canvas_workspace.ungroup_selected();
                        Task::none()
                    }
                    ContextMenuAction::ExitGroup => {
                        self.canvas_workspace.exit_entered_group();
                        Task::none()
                    }
                    ContextMenuAction::Arrange(preset) => {
                        self.canvas_workspace.arrange(preset);
                        self.schedule_canvas_lod_upgrades()
                    }
                    ContextMenuAction::BringToFront => {
                        self.canvas_workspace.bring_selected_to_front();
                        self.schedule_canvas_lod_upgrades()
                    }
                    ContextMenuAction::SendToBack => {
                        self.canvas_workspace.send_selected_to_back();
                        self.schedule_canvas_lod_upgrades()
                    }
                    ContextMenuAction::OpenMetadataDrawer => {
                        self.drawer_open = true;
                        self.maybe_refresh_drawer_metadata()
                    }
                    ContextMenuAction::ExtractSelectedOriginals => {
                        self.pick_extract_originals_dir(true)
                    }
                    ContextMenuAction::DeleteSelected => {
                        if self.canvas_workspace.delete_selected() > 0 {
                            self.invalidate_canvas_live_viewer_cache();
                            self.reclaim_unused_embedded_assets();
                            let lod_task = self.schedule_canvas_lod_upgrades();
                            let meta_task = self.maybe_refresh_drawer_metadata();
                            return Task::batch([lod_task, meta_task]);
                        }
                        Task::none()
                    }
                    ContextMenuAction::EditAnnotationText(ann_id) => {
                        self.canvas_workspace.open_text_editor_for(ann_id);
                        Task::none()
                    }
                    ContextMenuAction::AddFilesOrArchives => {
                        if self.mode == WorkspaceMode::Viewer {
                            self.update(Message::OpenViewerFileOrArchiveDialog)
                        } else {
                            self.update(Message::CanvasAddFilesDialog)
                        }
                    }
                    ContextMenuAction::AddFolder => self.update(Message::OpenFolderDialog),
                    ContextMenuAction::AppendProjectScene => {
                        self.update(Message::AppendProjectDialog)
                    }
                    ContextMenuAction::PasteClipboard => self.update(Message::PasteFromClipboard),
                    ContextMenuAction::PlaceStickyAt(world_pt) => {
                        self.canvas_workspace.annotations_panel_open = true;
                        self.canvas_workspace
                            .apply_widget_event(CanvasWidgetEvent::PlaceStickyAt(world_pt));
                        Task::none()
                    }
                    ContextMenuAction::PlaceTextAt(world_pt) => {
                        self.canvas_workspace.annotations_panel_open = true;
                        self.canvas_workspace
                            .apply_widget_event(CanvasWidgetEvent::PlaceTextAt(world_pt));
                        Task::none()
                    }
                    ContextMenuAction::FitAll => {
                        self.canvas_workspace.fit_all_or_selection(true);
                        self.schedule_canvas_lod_upgrades()
                    }
                    ContextMenuAction::DeduplicateExisting => {
                        if self.canvas_workspace.deduplicate_existing_items() > 0 {
                            self.invalidate_canvas_live_viewer_cache();
                            self.reclaim_unused_embedded_assets();
                            let lod_task = self.schedule_canvas_lod_upgrades();
                            let meta_task = self.maybe_refresh_drawer_metadata();
                            return Task::batch([lod_task, meta_task]);
                        }
                        Task::none()
                    }
                    ContextMenuAction::CycleDedupMode => {
                        self.canvas_workspace.dedup_mode =
                            self.canvas_workspace.dedup_mode.next_cycle();
                        self.canvas_workspace.last_status = Some(format!(
                            "Фильтр дублей: {}",
                            self.canvas_workspace.dedup_mode.dock_label()
                        ));
                        Task::none()
                    }
                    ContextMenuAction::RequestClearCanvas => {
                        self.update(Message::RequestClearCanvas)
                    }
                    ContextMenuAction::StageViewerToCanvas => {
                        self.update(Message::StageActiveViewerToCanvas)
                    }
                    ContextMenuAction::ViewerFitToWindow => {
                        self.viewport.fit_to_window();
                        Task::none()
                    }
                    ContextMenuAction::ViewerActualPixels => {
                        self.viewport.set_actual_pixels();
                        Task::none()
                    }
                    ContextMenuAction::ViewerToggleSlideshow => {
                        self.toggle_slideshow_with_feedback()
                    }
                    ContextMenuAction::ToggleFullscreen => self.update(Message::ToggleFullscreen),
                }
            },

            Message::OpenExportModalTab(tab) => self.open_export_modal_on_tab(tab),

            Message::BatchExportProgressTick => Task::none(),

            Message::ExportModal(action) => match action {
                ExportModalAction::SwitchTab(tab) => {
                    self.export_modal_tab = tab;
                    if tab == ExportModalTab::BatchToFolder {
                        self.sync_batch_scope_to_available_sources();
                    }
                    Task::none()
                }
                ExportModalAction::SetScope(scope) => {
                    self.export_options.scope = scope;
                    Task::none()
                }
                ExportModalAction::SetFormat(fmt) => {
                    self.export_options.format = fmt;
                    Task::none()
                }
                ExportModalAction::SetBackground(bg) => {
                    self.export_options.background = bg;
                    Task::none()
                }
                ExportModalAction::ToggleIncludeAnnotations => {
                    self.export_options.include_annotations =
                        !self.export_options.include_annotations;
                    Task::none()
                }
                ExportModalAction::SetJpegQuality(q) => {
                    self.export_options.jpeg_quality = q.clamp(50, 100);
                    Task::none()
                }
                ExportModalAction::CustomWidthInputChanged(raw) => {
                    let digits_only: String =
                        raw.chars().filter(|c| c.is_ascii_digit()).take(5).collect();
                    self.export_options.custom_width_px = digits_only
                        .parse::<u32>()
                        .ok()
                        .filter(|&w| w >= 16);
                    self.export_custom_width_input = digits_only;
                    Task::none()
                }
                ExportModalAction::ResetNativeResolution => {
                    self.export_options.custom_width_px = None;
                    self.export_custom_width_input.clear();
                    Task::none()
                }
                ExportModalAction::CopyToClipboard => {
                    self.spawn_clipboard_stitch(self.export_options.clone())
                }
                ExportModalAction::SaveToFile => {
                    let fmt = self.export_options.format;
                    let ext = fmt.extension();
                    let label = fmt.label();
                    let default_name = format!("refloupe_panel.{}", ext);
                    Task::perform(
                        async move {
                            rfd::AsyncFileDialog::new()
                                .set_title("Экспортировать склеенную панель")
                                .set_file_name(default_name)
                                .add_filter(label, &[ext])
                                .save_file()
                                .await
                                .map(|f| f.path().to_path_buf())
                        },
                        Message::ExportSavePathPicked,
                    )
                }

                // --- Действия вкладки «Пакетно в папку (1 формат)» ---
                ExportModalAction::SetBatchScope(scope) => {
                    self.batch_export_options.scope = scope;
                    self.batch_export_status = None;
                    Task::none()
                }
                ExportModalAction::SetBatchFormat(fmt) => {
                    self.batch_export_options.format = fmt;
                    self.batch_export_status = None;
                    Task::none()
                }
                ExportModalAction::SetBatchQuality(q) => {
                    self.batch_export_options.quality = q.clamp(50, 100);
                    Task::none()
                }
                ExportModalAction::SetBatchJpegMatte(matte) => {
                    self.batch_export_options.jpeg_matte = matte;
                    Task::none()
                }
                ExportModalAction::SetBatchResizePreset(preset) => {
                    self.batch_export_options.resize_limit = preset;
                    self.batch_custom_max_side_input.clear();
                    Task::none()
                }
                ExportModalAction::BatchCustomMaxSideChanged(raw) => {
                    let digits_only: String =
                        raw.chars().filter(|c| c.is_ascii_digit()).take(5).collect();
                    self.batch_export_options.resize_limit = digits_only
                        .parse::<u32>()
                        .ok()
                        .filter(|&px| px >= 32)
                        .map(BatchResizeLimit::Custom)
                        .unwrap_or(BatchResizeLimit::Original);
                    self.batch_custom_max_side_input = digits_only;
                    Task::none()
                }
                ExportModalAction::ToggleBatchApplyCanvasTransforms => {
                    self.batch_export_options.geometry_mode =
                        self.batch_export_options.geometry_mode.toggle();
                    Task::none()
                }
                ExportModalAction::ToggleBatchStripMetadata => {
                    self.batch_export_options.strip_metadata =
                        !self.batch_export_options.strip_metadata;
                    Task::none()
                }
                ExportModalAction::SetBatchNamingMode(mode) => {
                    self.batch_export_options.naming_mode = mode;
                    Task::none()
                }
                ExportModalAction::BatchPrefixChanged(s) => {
                    self.batch_export_options.filename_prefix = s.chars().take(48).collect();
                    Task::none()
                }
                ExportModalAction::PickBatchFolderAndRun => {
                    if self.active_batch_tracker.is_some() {
                        return Task::none();
                    }
                    let fmt_label = self.batch_export_options.format.label();
                    Task::perform(
                        async move {
                            rfd::AsyncFileDialog::new()
                                .set_title(format!(
                                    "Выберите папку для пакетного сохранения фото в {}",
                                    fmt_label
                                ))
                                .pick_folder()
                                .await
                                .map(|f| f.path().to_path_buf())
                        },
                        Message::BatchExportFolderPicked,
                    )
                }
                ExportModalAction::CancelStitchExport => {
                    if let Some(tracker) = self.active_stitch_tracker.take() {
                        tracker.cancel();
                    }
                    self.stitch_export_generation = self.stitch_export_generation.wrapping_add(1);
                    self.canvas_workspace.last_status =
                        Some("Склейка отменена пользователем".to_string());
                    Task::none()
                }
                ExportModalAction::CancelBatchExport => {
                    if let Some(tracker) = self.active_batch_tracker.take() {
                        tracker.cancel();
                    }
                    self.batch_export_generation = self.batch_export_generation.wrapping_add(1);
                    let note = "Пакетное сохранение отменено пользователем".to_string();
                    self.batch_export_status = Some(note.clone());
                    self.canvas_workspace.last_status = Some(note);
                    Task::none()
                }
                ExportModalAction::Close => {
                    self.export_modal_open = false;
                    Task::none()
                }
            },

            Message::BatchExportFolderPicked(None) => Task::none(),

            Message::BatchExportFolderPicked(Some(output_dir)) => {
                let jobs = self.collect_requested_batch_jobs();
                if jobs.is_empty() {
                    self.batch_export_status =
                        Some("В выбранном источнике нет фотографий для выгрузки".to_string());
                    return Task::none();
                }

                if let Some(prev) = self.active_batch_tracker.take() {
                    prev.cancel();
                }
                self.batch_export_generation = self.batch_export_generation.wrapping_add(1);
                let gen_id = self.batch_export_generation;

                let opts = self.batch_export_options.clone();
                let fmt_label = opts.format.label();
                let tracker = ImportProgressTracker::new(format!(
                    "Пакетное сохранение {} фото в {}...",
                    jobs.len(),
                    fmt_label
                ));
                self.active_batch_tracker = Some(Arc::clone(&tracker));
                self.batch_export_status = None;
                self.canvas_workspace.last_status = Some(format!(
                    "Пакетная конвертация {} фото в {}...",
                    jobs.len(),
                    fmt_label
                ));

                Task::perform(
                    async move {
                        let res = tokio::task::spawn_blocking(move || {
                            batch_export_to_folder_blocking(
                                jobs,
                                opts,
                                &output_dir,
                                Some(&tracker),
                            )
                            .map_err(|e| e.to_string())
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        (gen_id, res)
                    },
                    |(g, res)| Message::BatchExportFinished(g, res),
                )
            }

            Message::BatchExportFinished(gen_id, result) => {
                if gen_id != self.batch_export_generation {
                    return Task::none();
                }
                self.active_batch_tracker = None;
                match result {
                    Ok(summary) => {
                        let folder_name = summary
                            .output_dir
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("папка");
                        let fmt_label = self.batch_export_options.format.label();
                        let mut msg = format!(
                            "Готово: сохранено {} фото в {} ({}) — папка «{}»",
                            summary.saved_count,
                            fmt_label,
                            format_file_size(summary.total_bytes_written),
                            folder_name
                        );
                        if summary.failed_count > 0 {
                            msg.push_str(&format!(" · ошибок: {}", summary.failed_count));
                        }
                        if summary.cancelled {
                            msg.push_str(" · остановлено");
                        }
                        self.batch_export_status = Some(msg.clone());
                        self.canvas_workspace.last_status = Some(msg);
                    }
                    Err(err) => {
                        let msg = format!("Ошибка пакетного сохранения: {}", err);
                        self.batch_export_status = Some(msg.clone());
                        self.canvas_workspace.last_status = Some(msg);
                    }
                }
                Task::none()
            }

            Message::ExportSavePathPicked(None) => Task::none(),

            Message::ExportSavePathPicked(Some(mut path)) => {
                let expected_ext = self.export_options.format.extension();
                let needs_ext = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|e| !e.eq_ignore_ascii_case(expected_ext))
                    .unwrap_or(true);
                if needs_ext {
                    path.set_extension(expected_ext);
                }

                if let Some(prev) = self.active_stitch_tracker.take() {
                    prev.cancel();
                }
                self.stitch_export_generation = self.stitch_export_generation.wrapping_add(1);
                let gen_id = self.stitch_export_generation;
                let tracker = ImportProgressTracker::new("Склейка фото (1:1)...");
                self.active_stitch_tracker = Some(Arc::clone(&tracker));
                self.canvas_workspace.last_status =
                    Some("Склейка оригиналов 1:1 и сохранение файла...".to_string());

                let items = self.canvas_workspace.items.clone();
                let selected = self.canvas_workspace.selected.clone();
                let annotations = self.canvas_workspace.annotations.clone();
                let selected_anns = self.canvas_workspace.selected_annotations.clone();
                let opts = self.export_options.clone();

                Task::perform(
                    async move {
                        let res = tokio::task::spawn_blocking(move || {
                            let (w, h) = export_scene_to_file_with_progress_blocking(
                                &path,
                                items,
                                selected,
                                annotations,
                                selected_anns,
                                opts,
                                Some(&tracker),
                            )
                            .map_err(|e| e.to_string())?;
                            Ok((path, w, h))
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        (gen_id, res)
                    },
                    |(g, res)| Message::ExportFinished(g, res),
                )
            }

            Message::ExportFinished(gen_id, result) => {
                if gen_id != self.stitch_export_generation {
                    return Task::none();
                }
                self.active_stitch_tracker = None;
                match result {
                    Ok((path, w, h)) => {
                        self.export_modal_open = false;
                        let fname = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("файл");
                        self.canvas_workspace.last_status = Some(format!(
                            "Сохранено без потерь: {} ({}×{} px)",
                            fname, w, h
                        ));
                    }
                    Err(err) => {
                        self.canvas_workspace.last_status =
                            Some(format!("Ошибка экспорта: {}", err));
                    }
                }
                Task::none()
            }

            Message::QuickCopyStitchToClipboard => {
                self.menu_open = false;
                if self.canvas_workspace.total_object_count() == 0 {
                    return Task::none();
                }
                let mut quick_opts = self.export_options.clone();
                quick_opts.format = ExportFormat::Png;
                quick_opts.custom_width_px = None;
                quick_opts.scope = if self.canvas_workspace.total_selected_count() >= 2 {
                    ExportScope::SelectedOnly
                } else {
                    ExportScope::EntireCanvas
                };
                self.spawn_clipboard_stitch(quick_opts)
            }

            Message::ClipboardStitchFinished(gen_id, result) => {
                if gen_id != self.stitch_export_generation {
                    return Task::none();
                }
                self.active_stitch_tracker = None;
                match result {
                    Ok((w, h)) => {
                        self.export_modal_open = false;
                        self.canvas_workspace.last_status = Some(format!(
                            "Склейка {}×{} px скопирована в буфер обмена (Ctrl+V)",
                            w, h
                        ));
                    }
                    Err(err) => {
                        self.canvas_workspace.last_status =
                            Some(format!("Ошибка копирования в буфер: {}", err));
                    }
                }
                Task::none()
            }

            Message::OpenProjectDialog => {
                self.menu_open = false;
                Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .set_title("Открыть сцену RefLoupe (.rfb) или PureRef (.pur)")
                            .add_filter("Сцены (.rfb, .pur)", PROJECT_EXTENSIONS)
                            .pick_file()
                            .await
                            .map(|f| f.path().to_path_buf())
                    },
                    Message::ProjectOpenPathPicked,
                )
            }

            Message::ProjectOpenPathPicked(Some(path)) => {
                self.request_open_project_file(path, false)
            }
            Message::ProjectOpenPathPicked(None) => Task::none(),

            Message::AppendProjectDialog => {
                self.menu_open = false;
                Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .set_title("Добавить сцену RefLoupe (.rfb) или PureRef (.pur) на холст")
                            .add_filter("Сцены (.rfb, .pur)", PROJECT_EXTENSIONS)
                            .pick_file()
                            .await
                            .map(|f| f.path().to_path_buf())
                    },
                    Message::AppendProjectPathPicked,
                )
            }

            Message::AppendProjectPathPicked(Some(path)) => {
                self.begin_open_project_file(path, false, true)
            }
            Message::AppendProjectPathPicked(None) => Task::none(),

            Message::RestoreRecoveryDraft => {
                self.menu_open = false;
                let draft = recovery_draft_path();
                if draft.is_file() {
                    self.request_open_project_file(draft, true)
                } else {
                    self.recovery_available = false;
                    Task::none()
                }
            }

            Message::RequestClearCanvas => {
                self.menu_open = false;
                self.canvas_workspace.commit_text_edit();
                if self.settings.confirm_unsaved_close
                    && self.canvas_workspace.is_dirty
                    && self.canvas_workspace.total_object_count() > 0
                {
                    self.pending_unsaved_action = Some(PendingUnsavedAction::ClearCanvas);
                    Task::none()
                } else {
                    self.execute_clear_canvas()
                }
            }

            Message::ProjectLoaded {
                import_gen,
                is_recovery,
                append_to_canvas,
                result,
            } => {
                if import_gen != self.import_generation {
                    return Task::none();
                }
                self.active_import_tracker = None;
                self.canvas_workspace.is_importing = false;
                match result {
                    Ok(scene) => {
                        self.slideshow.stop();
                        self.mode = WorkspaceMode::Canvas;
                        if append_to_canvas {
                            self.bump_canvas_scene_generation();
                            self.staging_viewer_to_canvas = false;
                            self.canvas_workspace.merge_loaded_project(scene);
                            self.invalidate_canvas_live_viewer_cache();
                            if self.viewer_feed == ViewerFeedKind::None {
                                self.viewer_feed = ViewerFeedKind::CanvasLive;
                            }
                            self.reclaim_unused_embedded_assets();
                            let meta_task = self.maybe_refresh_drawer_metadata();
                            let lod_task = self.schedule_canvas_lod_upgrades();
                            return Task::batch([lod_task, meta_task]);
                        }

                        let is_pur_without_saved_cam = scene.project_path.is_none() && !is_recovery;
                        self.canvas_scene_generation =
                            self.canvas_scene_generation.wrapping_add(1);
                        self.lod_in_flight = 0;
                        self.micro64_batch_in_flight = false;
                        self.lod_debounce_deadline = None;
                        self.staging_viewer_to_canvas = false;
                        self.canvas_workspace
                            .apply_loaded_project(scene, is_recovery);
                        if is_pur_without_saved_cam {
                            self.canvas_workspace.fit_all_or_selection(true);
                        }
                        if !matches!(
                            self.viewer_feed,
                            ViewerFeedKind::Explorer | ViewerFeedKind::Archive
                        ) {
                            self.viewer_feed = ViewerFeedKind::CanvasLive;
                            self.viewer_sources.clear();
                            self.current_index = 0;
                            self.active_media = None;
                            self.anim_player = None;
                            self.preloader.clear();
                        }
                        self.reclaim_unused_embedded_assets();
                        let meta_task = self.maybe_refresh_drawer_metadata();
                        let lod_task = self.schedule_canvas_lod_upgrades();
                        Task::batch([lod_task, meta_task])
                    }
                    Err(err) => {
                        self.mode = WorkspaceMode::Canvas;
                        self.reclaim_unused_embedded_assets();
                        self.canvas_workspace.last_status =
                            Some(format!("Ошибка открытия сцены: {}", err));
                        Task::none()
                    }
                }
            }

            Message::OpenProjectSaveModal => {
                self.menu_open = false;
                self.pending_unsaved_action = None;
                if self.mode == WorkspaceMode::Viewer
                    && self.canvas_workspace.total_object_count() == 0
                {
                    let stage_task = self.update(Message::StageActiveViewerToCanvas);
                    self.project_modal_open = true;
                    return stage_task;
                }
                self.canvas_workspace.commit_text_edit();
                self.project_modal_open = true;
                Task::none()
            }

            Message::QuickSaveOrOpenProjectModal => {
                self.menu_open = false;
                if let Some(existing_path) = self.canvas_workspace.current_project_path.clone() {
                    self.spawn_save_rfb_to_path(existing_path)
                } else {
                    self.canvas_workspace.commit_text_edit();
                    self.project_modal_open = true;
                    Task::none()
                }
            }

            Message::ProjectModal(action) => match action {
                ProjectModalAction::SetStorageMode(m) => {
                    self.canvas_workspace.project_storage_mode = m;
                    Task::none()
                }
                ProjectModalAction::ToggleStripMetadata => {
                    self.project_strip_metadata = !self.project_strip_metadata;
                    Task::none()
                }
                ProjectModalAction::ToggleMaxCompression => {
                    self.project_max_compression = !self.project_max_compression;
                    Task::none()
                }
                ProjectModalAction::ExtractAllOriginals => {
                    self.project_modal_open = false;
                    self.pick_extract_originals_dir(false)
                }
                ProjectModalAction::QuickSaveRfb => {
                    if let Some(existing_path) = self.canvas_workspace.current_project_path.clone()
                    {
                        self.spawn_save_rfb_to_path(existing_path)
                    } else {
                        self.update(Message::ProjectModal(ProjectModalAction::SaveRfbAs))
                    }
                }
                ProjectModalAction::SaveRfbAs => Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .set_title("Сохранить проект RefLoupe (.rfb)")
                            .set_file_name("референсы.rfb")
                            .add_filter("Проект RefLoupe (.rfb)", &["rfb"])
                            .save_file()
                            .await
                            .map(|f| f.path().to_path_buf())
                    },
                    Message::ProjectSaveRfbPathPicked,
                ),
                ProjectModalAction::ExportLegacyPur => Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .set_title("Экспортировать сцену PureRef (.pur Legacy)")
                            .set_file_name("scene.pur")
                            .add_filter("Сцена PureRef (.pur)", &["pur"])
                            .save_file()
                            .await
                            .map(|f| f.path().to_path_buf())
                    },
                    Message::ProjectExportPurPathPicked,
                ),
                ProjectModalAction::CancelSave => {
                    if let Some(tracker) = self.active_project_tracker.take() {
                        tracker.cancel();
                    }
                    self.project_save_generation = self.project_save_generation.wrapping_add(1);
                    self.pending_unsaved_action = None;
                    self.canvas_workspace.last_status =
                        Some("Сохранение проекта отменено пользователем".to_string());
                    Task::none()
                }
                ProjectModalAction::Close => {
                    self.project_modal_open = false;
                    if self.active_project_tracker.is_none() {
                        self.pending_unsaved_action = None;
                    }
                    Task::none()
                }
            },

            Message::ProjectSaveRfbPathPicked(None) => {
                self.pending_unsaved_action = None;
                Task::none()
            }
            Message::ProjectSaveRfbPathPicked(Some(mut path)) => {
                let needs_ext = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|e| !e.eq_ignore_ascii_case("rfb"))
                    .unwrap_or(true);
                if needs_ext {
                    path.set_extension("rfb");
                }
                self.spawn_save_rfb_to_path(path)
            }

            Message::ProjectSaved(gen_id, result) => {
                if gen_id != self.project_save_generation {
                    return Task::none();
                }
                self.active_project_tracker = None;
                match result {
                    Ok((path, summary, saved_rev)) => {
                        self.project_modal_open = false;
                        self.canvas_workspace.current_project_path = Some(path.clone());
                        let all_changes_saved =
                            self.canvas_workspace.mark_revision_saved(saved_rev);

                        let fname = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("проект.rfb");

                        let saved_pct = summary.saved_percent();
                        let size_note = if saved_pct > 0 {
                            format!(
                                "{}, сжато на {}% без потерь",
                                format_file_size(summary.file_size_bytes),
                                saved_pct
                            )
                        } else {
                            format_file_size(summary.file_size_bytes)
                        };

                        if all_changes_saved {
                            clear_recovery_draft();
                            self.recovery_available = false;
                            self.canvas_workspace.last_status =
                                Some(format!("Проект сохранён: {} ({})", fname, size_note));
                            if let Some(pending) = self.pending_unsaved_action.take() {
                                return self.execute_pending_unsaved_action(pending);
                            }
                        } else {
                            self.pending_unsaved_action = None;
                            self.canvas_workspace.last_status = Some(format!(
                                "Сохранено {} ({}), но на холсте появились новые правки",
                                fname, size_note
                            ));
                        }
                    }
                    Err(err) => {
                        self.pending_unsaved_action = None;
                        self.canvas_workspace.last_status =
                            Some(format!("Ошибка сохранения проекта: {}", err));
                    }
                }
                Task::none()
            }

            Message::ExtractOriginalsDirPicked { dir: None, .. } => Task::none(),
            Message::ExtractOriginalsDirPicked {
                only_selected,
                dir: Some(dest_dir),
            } => {
                let jobs: Vec<ExtractOriginalJob> = self
                    .canvas_workspace
                    .items
                    .iter()
                    .filter(|it| !only_selected || self.canvas_workspace.selected.contains(&it.id))
                    .map(ExtractOriginalJob::from_canvas_item)
                    .collect();

                if jobs.is_empty() {
                    self.canvas_workspace.last_status =
                        Some("Нет фотографий для извлечения".to_string());
                    return Task::none();
                }

                let tracker = ImportProgressTracker::new("Извлечение оригиналов");
                self.batch_export_generation = self.batch_export_generation.wrapping_add(1);
                let gen_id = self.batch_export_generation;
                self.active_batch_tracker = Some(Arc::clone(&tracker));
                self.canvas_workspace.last_status = Some(format!(
                    "Извлечение {} оригиналов в папку...",
                    jobs.len()
                ));

                Task::perform(
                    async move {
                        let res = tokio::task::spawn_blocking(move || {
                            extract_originals_to_dir_blocking(&dest_dir, jobs, Some(tracker))
                                .map_err(|e| e.to_string())
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        (gen_id, res)
                    },
                    |(g, res)| Message::ExtractOriginalsFinished(g, res),
                )
            }

            Message::ExtractOriginalsFinished(gen_id, result) => {
                if gen_id != self.batch_export_generation {
                    return Task::none();
                }
                self.active_batch_tracker = None;
                match result {
                    Ok(summary) => {
                        let dir_name = summary
                            .dest_dir
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("папку");
                        let mut msg = format!(
                            "Извлечено в «{}»: {} фото ({})",
                            dir_name,
                            summary.extracted,
                            format_file_size(summary.total_bytes)
                        );
                        if summary.failed > 0 {
                            msg.push_str(&format!(" · ошибок: {}", summary.failed));
                        }
                        self.canvas_workspace.last_status = Some(msg);
                    }
                    Err(err) => {
                        self.canvas_workspace.last_status =
                            Some(format!("Ошибка извлечения оригиналов: {}", err));
                    }
                }
                Task::none()
            }

            Message::ProjectExportPurPathPicked(None) => {
                self.pending_unsaved_action = None;
                Task::none()
            }
            Message::ProjectExportPurPathPicked(Some(mut path)) => {
                let needs_ext = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|e| !e.eq_ignore_ascii_case("pur"))
                    .unwrap_or(true);
                if needs_ext {
                    path.set_extension("pur");
                }
                if let Some(prev) = self.active_project_tracker.take() {
                    prev.cancel();
                }
                self.project_save_generation = self.project_save_generation.wrapping_add(1);
                let gen_id = self.project_save_generation;
                let tracker = ImportProgressTracker::new("Экспорт в .pur (Legacy)...");
                self.active_project_tracker = Some(Arc::clone(&tracker));
                let items = self.canvas_workspace.items.clone();
                let cam_off = self.canvas_workspace.camera.offset;
                let cam_zoom = self.canvas_workspace.camera.zoom;

                Task::perform(
                    async move {
                        let res = tokio::task::spawn_blocking(move || {
                            let sz = export_legacy_pur_with_progress_blocking(
                                &path,
                                items,
                                cam_off,
                                cam_zoom,
                                Some(&tracker),
                            )
                            .map_err(|e| e.to_string())?;
                            Ok((path, sz))
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        (gen_id, res)
                    },
                    |(g, res)| Message::PurExportFinished(g, res),
                )
            }

            Message::PurExportFinished(gen_id, result) => {
                if gen_id != self.project_save_generation {
                    return Task::none();
                }
                self.active_project_tracker = None;
                self.pending_unsaved_action = None;
                match result {
                    Ok((path, sz)) => {
                        self.project_modal_open = false;
                        let fname = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("scene.pur");
                        self.canvas_workspace.last_status = Some(format!(
                            "Экспортировано в PureRef: {} ({})",
                            fname,
                            format_file_size(sz)
                        ));
                    }
                    Err(err) => {
                        self.canvas_workspace.last_status =
                            Some(format!("Ошибка экспорта .pur: {}", err));
                    }
                }
                Task::none()
            }

            Message::AutoDraftTick => {
                if !self.canvas_workspace.is_dirty
                    || self.canvas_workspace.total_object_count() == 0
                    || self.active_project_tracker.is_some()
                    || self.is_saving_autodraft
                    || !self.should_auto_save_recovery_draft()
                {
                    return Task::none();
                }
                self.is_saving_autodraft = true;
                let items = self.canvas_workspace.items.clone();
                let anns = self.canvas_workspace.annotations.clone();
                let cam_off = self.canvas_workspace.camera.offset;
                let cam_zoom = self.canvas_workspace.camera.zoom;
                let dedup = self.canvas_workspace.dedup_mode;
                let snap = self.canvas_workspace.magnetic_snap_enabled;

                Task::perform(
                    async move {
                        let _ = tokio::task::spawn_blocking(move || {
                            save_recovery_draft_blocking(items, anns, cam_off, cam_zoom, dedup, snap)
                        })
                        .await;
                    },
                    |_| Message::AutoDraftFinished,
                )
            }

            Message::AutoDraftFinished => {
                self.is_saving_autodraft = false;
                self.recovery_available = has_recovery_draft();
                Task::none()
            }

            Message::MetadataInspected(source, report) => {
                if self.active_inspected_source().as_ref() == Some(&source) {
                    self.drawer_panel.metadata_loading = false;
                    self.drawer_panel.draft_fields = report.editable.clone();
                    self.drawer_panel.report = report;
                }
                Task::none()
            }

            Message::Drawer(action) => match action {
                DrawerAction::Close => {
                    self.drawer_open = false;
                    Task::none()
                }
                DrawerAction::SetConvertFormat(fmt) => {
                    self.drawer_panel.target_format = fmt;
                    Task::none()
                }
                DrawerAction::SetConvertQuality(q) => {
                    self.drawer_panel.quality = q.clamp(40, 100);
                    Task::none()
                }
                DrawerAction::DescriptionChanged(s) => {
                    self.drawer_panel.draft_fields.description = s;
                    Task::none()
                }
                DrawerAction::AuthorChanged(s) => {
                    self.drawer_panel.draft_fields.author = s;
                    Task::none()
                }
                DrawerAction::DateChanged(s) => {
                    self.drawer_panel.draft_fields.date_original = s;
                    Task::none()
                }
                DrawerAction::ConvertSingleCopy => {
                    let Some(src) = self.active_inspected_source() else {
                        return Task::none();
                    };
                    let fmt = self.drawer_panel.target_format;
                    let ext = fmt.extension();
                    let label = fmt.label();
                    let default_name = suggested_copy_filename(&src, "_converted", ext);
                    Task::perform(
                        async move {
                            rfd::AsyncFileDialog::new()
                                .set_title("Сохранить конвертированную копию (исходник не меняется)")
                                .set_file_name(default_name)
                                .add_filter(label, &[ext])
                                .save_file()
                                .await
                                .map(|f| f.path().to_path_buf())
                        },
                        Message::ConvertSinglePathPicked,
                    )
                }
                DrawerAction::ConvertBatchToFolder => Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .set_title("Выберите папку для сохранения конвертированных копий")
                            .pick_folder()
                            .await
                            .map(|f| f.path().to_path_buf())
                    },
                    Message::ConvertBatchDirPicked,
                ),
                DrawerAction::StripAllMetadataCopy => {
                    let Some(src) = self.active_inspected_source() else {
                        return Task::none();
                    };
                    let orig_ext = src.extension_lower();
                    let out_ext: &'static str = match orig_ext.as_str() {
                        "jpg" | "jpeg" => "jpg",
                        "webp" => "webp",
                        _ => "png",
                    };
                    let default_name = suggested_copy_filename(&src, "_clean", out_ext);
                    Task::perform(
                        async move {
                            rfd::AsyncFileDialog::new()
                                .set_title("Сохранить чистую копию без метаданных")
                                .set_file_name(default_name)
                                .add_filter("Изображение", &[out_ext])
                                .save_file()
                                .await
                                .map(|f| f.path().to_path_buf())
                        },
                        Message::StripMetadataPathPicked,
                    )
                }
                DrawerAction::SaveEditedMetadataCopy => {
                    let Some(src) = self.active_inspected_source() else {
                        return Task::none();
                    };
                    let orig_ext = src.extension_lower();
                    let out_ext: &'static str = match orig_ext.as_str() {
                        "jpg" | "jpeg" => "jpg",
                        "webp" => "webp",
                        _ => "png",
                    };
                    let default_name = suggested_copy_filename(&src, "_meta", out_ext);
                    Task::perform(
                        async move {
                            rfd::AsyncFileDialog::new()
                                .set_title("Сохранить копию с обновлёнными метаданными")
                                .set_file_name(default_name)
                                .add_filter("Изображение", &[out_ext])
                                .save_file()
                                .await
                                .map(|f| f.path().to_path_buf())
                        },
                        Message::SaveEditedMetadataPathPicked,
                    )
                }
            },

            Message::ConvertSinglePathPicked(None)
            | Message::ConvertBatchDirPicked(None)
            | Message::StripMetadataPathPicked(None)
            | Message::SaveEditedMetadataPathPicked(None) => Task::none(),

            Message::ConvertSinglePathPicked(Some(mut dest)) => {
                let Some((src, fallback_bmp)) = self.active_source_with_fallback_bmp() else {
                    return Task::none();
                };
                let fmt = self.drawer_panel.target_format;
                let quality = self.drawer_panel.quality;
                if dest.extension().is_none() {
                    dest.set_extension(fmt.extension());
                }
                self.drawer_panel.busy = true;
                self.drawer_panel.status_note = Some("Конвертация файла...".to_string());

                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let sz = convert_single_source_to_path_blocking(
                                &src,
                                fallback_bmp,
                                fmt,
                                quality,
                                &dest,
                            )
                            .map_err(|e| e.to_string())?;
                            let fname = dest
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("файл");
                            Ok(format!("Сохранено: {} ({})", fname, format_file_size(sz)))
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    Message::DrawerFileOpFinished,
                )
            }

            Message::ConvertBatchDirPicked(Some(dir)) => {
                let fmt = self.drawer_panel.target_format;
                let quality = self.drawer_panel.quality;
                let jobs = collect_batch_jobs_from_canvas(
                    &self.canvas_workspace.items,
                    &self.canvas_workspace.selected,
                    BatchExportScope::SelectedOnCanvas,
                );
                if jobs.is_empty() {
                    return Task::none();
                }
                self.drawer_panel.busy = true;
                self.drawer_panel.status_note =
                    Some(format!("Пакетная конвертация {} фото...", jobs.len()));

                let opts = BatchExportOptions {
                    scope: BatchExportScope::SelectedOnCanvas,
                    format: fmt,
                    quality,
                    geometry_mode: BatchGeometryMode::ApplyCanvasTransforms,
                    ..BatchExportOptions::default()
                };

                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let sum = batch_export_to_folder_blocking(jobs, opts, &dir, None)
                                .map_err(|e| e.to_string())?;
                            if sum.failed_count == 0 {
                                Ok(format!(
                                    "Готово: сохранено {} фото в {} ({})",
                                    sum.saved_count,
                                    fmt.label(),
                                    format_file_size(sum.total_bytes_written)
                                ))
                            } else {
                                Ok(format!(
                                    "Сохранено: {} · ошибок: {}",
                                    sum.saved_count, sum.failed_count
                                ))
                            }
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    Message::DrawerFileOpFinished,
                )
            }

            Message::StripMetadataPathPicked(Some(dest)) => {
                let Some((src, fallback_bmp)) = self.active_source_with_fallback_bmp() else {
                    return Task::none();
                };
                self.drawer_panel.busy = true;
                self.drawer_panel.status_note =
                    Some("Очистка EXIF / XMP / IPTC / GPS...".to_string());

                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let sz =
                                save_stripped_metadata_copy_blocking(&src, fallback_bmp, &dest)
                                    .map_err(|e| e.to_string())?;
                            let fname = dest
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("clean");
                            Ok(format!(
                                "Метаданные очищены: {} ({})",
                                fname,
                                format_file_size(sz)
                            ))
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    Message::DrawerFileOpFinished,
                )
            }

            Message::SaveEditedMetadataPathPicked(Some(dest)) => {
                let Some((src, fallback_bmp)) = self.active_source_with_fallback_bmp() else {
                    return Task::none();
                };
                let fields = self.drawer_panel.draft_fields.clone();
                self.drawer_panel.busy = true;
                self.drawer_panel.status_note =
                    Some("Запись EXIF + XMP без пережатия...".to_string());

                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let sz = save_edited_metadata_copy_blocking(
                                &src,
                                fallback_bmp,
                                &fields,
                                &dest,
                            )
                            .map_err(|e| e.to_string())?;
                            let fname = dest
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("meta");
                            Ok(format!(
                                "Метаданные записаны: {} ({})",
                                fname,
                                format_file_size(sz)
                            ))
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    Message::DrawerFileOpFinished,
                )
            }

            Message::DrawerFileOpFinished(res) => {
                self.drawer_panel.busy = false;
                match res {
                    Ok(msg) => self.drawer_panel.status_note = Some(msg),
                    Err(err) => {
                        self.drawer_panel.status_note = Some(format!("Ошибка: {}", err));
                    }
                }
                Task::none()
            }

            Message::AnnotationBar(action) => {
                if matches!(action, AnnotationBarAction::BeginToolDragOrSelect(_)) {
                    if self.mode == WorkspaceMode::Viewer {
                        self.mode = WorkspaceMode::Canvas;
                    }
                    self.canvas_workspace.annotations_panel_open = true;
                }
                self.canvas_workspace.apply_annotation_bar_action(action);
                Task::none()
            }

            Message::AnimBar(action) => {
                if let Some(player) = &mut self.anim_player {
                    match action {
                        AnimBarAction::TogglePlay => player.toggle_play(),
                        AnimBarAction::StepPrev => player.step_backward(),
                        AnimBarAction::StepNext => player.step_forward(),
                        AnimBarAction::Seek(frame) => player.seek(frame),
                    }
                }
                Task::none()
            }

            Message::AnimationTick => {
                if let Some(player) = &mut self.anim_player {
                    player.tick(Instant::now());
                }
                Task::none()
            }

            Message::SlideshowTick => {
                if let Some(next_idx) = self.slideshow.poll_next_index(
                    Instant::now(),
                    self.current_index,
                    self.viewer_sources.len(),
                ) {
                    return self.navigate_to_index(next_idx);
                }
                Task::none()
            }

            Message::ToggleMenu => {
                self.context_menu = None;
                self.menu_open = !self.menu_open;
                Task::none()
            }

            Message::CloseMenu => {
                self.menu_open = false;
                Task::none()
            }

            Message::ToggleSideDrawer => {
                self.drawer_open = !self.drawer_open;
                if self.drawer_open {
                    return self.maybe_refresh_drawer_metadata();
                }
                Task::none()
            }

            Message::ToggleFullscreen => {
                self.menu_open = false;
                self.context_menu = None;
                self.is_fullscreen = !self.is_fullscreen;
                if self.is_fullscreen {
                    self.drawer_open = false;
                }
                let vp_h = (self.window_size.height - self.top_bar_offset_px()).max(1.0);
                let vp = Vec2::new(self.window_size.width, vp_h);
                self.canvas_workspace.camera.sync_viewport_size(vp);
                if let Some(media) = &self.active_media {
                    let (w, h) = media.content.dimensions();
                    self.viewport.sync_bounds(vp, Vec2::new(w as f32, h as f32));
                }
                let target_mode = if self.is_fullscreen {
                    window::Mode::Fullscreen
                } else {
                    window::Mode::Windowed
                };
                window::get_latest().and_then(move |id| window::change_mode(id, target_mode))
            }

            Message::SetSlideshowInterval(secs) => {
                self.slideshow.set_interval_secs(secs);
                self.settings.slideshow_interval_secs = secs;
                let _ = save_settings(&self.settings);
                Task::none()
            }

            Message::ToggleSlideshowShuffle => {
                self.slideshow.toggle_shuffle();
                Task::none()
            }

            Message::WindowResized(size) => {
                self.window_size = size;
                self.context_menu = None;
                let vp_h = (size.height - self.top_bar_offset_px()).max(1.0);
                self.canvas_workspace
                    .camera
                    .sync_viewport_size(Vec2::new(size.width, vp_h));
                if let Some(media) = &self.active_media {
                    let (w, h) = media.content.dimensions();
                    self.viewport
                        .sync_bounds(Vec2::new(size.width, vp_h), Vec2::new(w as f32, h as f32));
                }
                if self.mode == WorkspaceMode::Canvas && !self.canvas_workspace.items.is_empty() {
                    return self.schedule_canvas_lod_upgrades();
                }
                Task::none()
            }

            Message::OpenSettingsModal(tab) => {
                self.menu_open = false;
                self.settings_state.tab = tab;
                self.settings_modal_open = true;
                Task::none()
            }

            Message::SettingsModal(action) => match action {
                SettingsModalAction::SwitchTab(tab) => {
                    self.settings_state.tab = tab;
                    Task::none()
                }
                SettingsModalAction::SetTheme(mode) => {
                    self.settings.theme_mode = mode;
                    let _ = save_settings(&self.settings);
                    Task::none()
                }
                SettingsModalAction::SetRamLimitMb(mb) => {
                    self.settings.ram_cache_limit_mb = mb.clamp(512, 8192);
                    self.preloader
                        .set_retain_radius(self.settings.viewer_retain_radius());
                    self.canvas_workspace.max_preview_textures =
                        self.settings.max_canvas_preview_textures();
                    self.canvas_workspace.max_full_res_textures =
                        self.settings.max_canvas_full_res_textures();
                    let _ = save_settings(&self.settings);
                    self.schedule_canvas_lod_upgrades()
                }
                SettingsModalAction::SetImportPauseThresholdGb(gb) => {
                    self.settings.import_pause_threshold_gb = gb.clamp(1, 64);
                    let _ = save_settings(&self.settings);
                    Task::none()
                }
                SettingsModalAction::SetDefaultStorage(mode) => {
                    self.settings.default_storage_mode = mode;
                    self.canvas_workspace.project_storage_mode = mode;
                    let _ = save_settings(&self.settings);
                    Task::none()
                }
                SettingsModalAction::CycleDefaultDedup => {
                    let next = self.settings.default_dedup_mode().next_cycle();
                    self.settings.default_dedup = SavedDedupSetting::from(next);
                    self.canvas_workspace.dedup_mode = next;
                    let _ = save_settings(&self.settings);
                    Task::none()
                }
                SettingsModalAction::ToggleDoubleClickBehavior => {
                    self.settings.double_click_behavior =
                        self.settings.double_click_behavior.toggle();
                    let _ = save_settings(&self.settings);
                    Task::none()
                }
                SettingsModalAction::SetSlideshowInterval(secs) => {
                    self.settings.slideshow_interval_secs = secs;
                    self.slideshow.set_interval_secs(secs);
                    let _ = save_settings(&self.settings);
                    Task::none()
                }
                SettingsModalAction::ToggleConfirmUnsavedClose => {
                    self.settings.confirm_unsaved_close = !self.settings.confirm_unsaved_close;
                    let _ = save_settings(&self.settings);
                    Task::none()
                }
                SettingsModalAction::GithubRepoChanged(repo) => {
                    self.settings.github_update_repo = repo;
                    let _ = save_settings(&self.settings);
                    Task::none()
                }
                SettingsModalAction::RegisterWindowsAssociations => {
                    self.settings_state.status_banner =
                        Some("Регистрация расширений в HKCU\\Software\\Classes...".to_string());
                    Task::perform(
                        async {
                            tokio::task::spawn_blocking(|| {
                                register_windows_file_associations().map_err(|e| e.to_string())
                            })
                            .await
                            .unwrap_or_else(|e| Err(e.to_string()))
                        },
                        Message::FileAssocFinished,
                    )
                }
                SettingsModalAction::UnregisterWindowsAssociations => Task::perform(
                    async {
                        tokio::task::spawn_blocking(|| {
                            unregister_windows_file_associations().map_err(|e| e.to_string())
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    Message::FileAssocFinished,
                ),
                SettingsModalAction::CheckForUpdates => {
                    let repo = self.settings.github_update_repo.trim().to_string();
                    if !repo.contains('/') {
                        self.settings_state.status_banner =
                            Some("Укажите репозиторий в формате owner/repo".to_string());
                        return Task::none();
                    }
                    self.settings_state.busy_update = true;
                    self.settings_state.available_update_version = None;
                    self.settings_state.status_banner =
                        Some("Запрос к GitHub Releases...".to_string());

                    Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                check_github_updates_blocking(&repo).map_err(|e| e.to_string())
                            })
                            .await
                            .unwrap_or_else(|e| Err(e.to_string()))
                        },
                        Message::UpdateCheckFinished,
                    )
                }
                SettingsModalAction::InstallAvailableUpdate => {
                    let repo = self.settings.github_update_repo.trim().to_string();
                    self.settings_state.busy_update = true;
                    self.settings_state.status_banner =
                        Some("Скачивание и установка свежего релиза...".to_string());

                    Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                install_github_update_blocking(&repo).map_err(|e| e.to_string())
                            })
                            .await
                            .unwrap_or_else(|e| Err(e.to_string()))
                        },
                        Message::UpdateInstallFinished,
                    )
                }
                SettingsModalAction::Close => {
                    self.settings_modal_open = false;
                    Task::none()
                }
            },

            Message::FileAssocFinished(res) => {
                self.settings_state.status_banner = Some(match res {
                    Ok(ok_msg) => ok_msg,
                    Err(err) => err,
                });
                Task::none()
            }

            Message::UpdateCheckFinished(res) => {
                self.settings_state.busy_update = false;
                match res {
                    Ok(UpdateCheckStatus::UpToDate { current_version }) => {
                        self.settings_state.available_update_version = None;
                        self.settings_state.status_banner = Some(format!(
                            "Установлена актуальная версия RefLoupe v{}",
                            current_version
                        ));
                    }
                    Ok(UpdateCheckStatus::UpdateAvailable {
                        current_version,
                        latest_version,
                        release_title,
                    }) => {
                        self.settings_state.available_update_version =
                            Some(latest_version.clone());
                        self.settings_state.status_banner = Some(format!(
                            "Доступна новая версия v{} (текущая v{}): {}",
                            latest_version, current_version, release_title
                        ));
                    }
                    Err(err) => {
                        self.settings_state.status_banner =
                            Some(format!("Не удалось проверить релизы: {}", err));
                    }
                }
                Task::none()
            }

            Message::UpdateInstallFinished(res) => {
                self.settings_state.busy_update = false;
                match res {
                    Ok(done_msg) => {
                        self.settings_state.available_update_version = None;
                        self.settings_state.status_banner = Some(done_msg);
                    }
                    Err(err) => {
                        self.settings_state.status_banner =
                            Some(format!("Ошибка установки обновления: {}", err));
                    }
                }
                Task::none()
            }

            Message::WindowCloseRequested => {
                self.canvas_workspace.commit_text_edit();
                let has_unsaved = self.canvas_workspace.is_dirty
                    && self.canvas_workspace.total_object_count() > 0;

                if has_unsaved {
                    let allow_draft = self.should_auto_save_recovery_draft();
                    if self.settings.confirm_unsaved_close {
                        self.pending_unsaved_action = Some(PendingUnsavedAction::ExitApp);
                        if allow_draft && !self.is_saving_autodraft {
                            self.is_saving_autodraft = true;
                            let items = self.canvas_workspace.items.clone();
                            let anns = self.canvas_workspace.annotations.clone();
                            let cam_off = self.canvas_workspace.camera.offset;
                            let cam_zoom = self.canvas_workspace.camera.zoom;
                            let dedup = self.canvas_workspace.dedup_mode;
                            let snap = self.canvas_workspace.magnetic_snap_enabled;
                            return Task::perform(
                                async move {
                                    let _ = tokio::task::spawn_blocking(move || {
                                        save_recovery_draft_blocking(
                                            items, anns, cam_off, cam_zoom, dedup, snap,
                                        )
                                    })
                                    .await;
                                },
                                |_| Message::AutoDraftFinished,
                            );
                        }
                        return Task::none();
                    } else if allow_draft {
                        let items = self.canvas_workspace.items.clone();
                        let anns = self.canvas_workspace.annotations.clone();
                        let cam_off = self.canvas_workspace.camera.offset;
                        let cam_zoom = self.canvas_workspace.camera.zoom;
                        let dedup = self.canvas_workspace.dedup_mode;
                        let snap = self.canvas_workspace.magnetic_snap_enabled;
                        let _ = save_recovery_draft_blocking(
                            items, anns, cam_off, cam_zoom, dedup, snap,
                        );
                    }
                }

                clear_all_embedded_assets();
                window::get_latest().and_then(window::close)
            }

            Message::ConfirmClose(action) => match action {
                ConfirmCloseAction::Cancel => {
                    self.pending_unsaved_action = None;
                    Task::none()
                }
                ConfirmCloseAction::DiscardAndProceed => {
                    let Some(pending) = self.pending_unsaved_action.take() else {
                        return Task::none();
                    };
                    if matches!(pending, PendingUnsavedAction::ExitApp) {
                        clear_recovery_draft();
                    }
                    self.execute_pending_unsaved_action(pending)
                }
                ConfirmCloseAction::SaveAndProceed => {
                    // Сохраняем текущий холст, оставляя `pending_unsaved_action` активным для авто-продолжения после записи!
                    self.update(Message::QuickSaveOrOpenProjectModal)
                }
            },

            Message::KeyPressed {
                key,
                physical,
                modifiers,
                text,
                captured_by_widget,
            } => {
                self.current_modifiers = modifiers;
                self.handle_hotkey(key, physical, modifiers, text, captured_by_widget)
            }

            Message::ModifiersChanged(mods) => {
                self.current_modifiers = mods;
                Task::none()
            }

            Message::GlobalCursorMoved(pos) => {
                self.last_cursor_window = Some(pos);
                Task::none()
            }

            Message::GlobalWheelScrolled {
                delta,
                captured_by_widget,
            } => self.handle_global_wheel_scroll(delta, captured_by_widget),

            Message::WindowUnfocused => {
                self.current_modifiers = Modifiers::empty();
                self.last_touchpad_pan_at = None;
                self.viewer_space_held = false;
                self.canvas_workspace.space_pan_held = false;
                self.canvas_workspace.space_pan_dragged = false;
                Task::none()
            }

            Message::KeyReleased { key, modifiers } => {
                self.current_modifiers = modifiers;
                if matches!(key, Key::Named(Named::Space)) {
                    self.viewer_space_held = false;
                    if self.canvas_workspace.space_pan_held {
                        let dragged = self.canvas_workspace.space_pan_dragged;
                        self.canvas_workspace.space_pan_held = false;
                        self.canvas_workspace.space_pan_dragged = false;
                        if !dragged
                            && self.mode != WorkspaceMode::Viewer
                            && !self.canvas_workspace.is_editing_text()
                        {
                            self.canvas_workspace.toggle_hand_mode();
                        }
                    }
                }
                Task::none()
            }
        }
    }

    fn top_bar_offset_px(&self) -> f32 {
        if self.is_fullscreen {
            0.0
        } else {
            40.0
        }
    }

    /// Единый глобальный маршрутизатор прокрутки тачпада и колеса мыши на уровне окна:
    /// работает в обход вложенных слоёв `Stack` / `hud_overlay`, не мешая прокрутке модалок, меню и шторки метаданных.
    fn handle_global_wheel_scroll(
        &mut self,
        delta: mouse::ScrollDelta,
        captured_by_widget: bool,
    ) -> Task<Message> {
        if captured_by_widget
            || self.menu_open
            || self.context_menu.is_some()
            || self.settings_modal_open
            || self.export_modal_open
            || self.project_modal_open
            || self.pending_unsaved_action.is_some()
        {
            return Task::none();
        }

        if self
            .active_import_tracker
            .as_ref()
            .and_then(|t| t.detailed_snapshot().paused_scope)
            .is_some()
        {
            return Task::none();
        }

        let top_off = self.top_bar_offset_px();
        let vp_w = self.window_size.width.max(64.0);
        let vp_h = (self.window_size.height - top_off).max(64.0);
        let vp_size = Vec2::new(vp_w, vp_h);

        let cursor_win = self
            .last_cursor_window
            .unwrap_or_else(|| Point::new(vp_w * 0.5, top_off + vp_h * 0.5));

        if !is_cursor_in_wheel_workspace(
            cursor_win,
            self.window_size,
            top_off,
            self.drawer_open,
        ) {
            return Task::none();
        }

        if self.mode == WorkspaceMode::Canvas
            && self.canvas_workspace.items.is_empty()
            && self.canvas_workspace.annotations.is_empty()
            && !self.canvas_workspace.annotations_panel_open
        {
            return Task::none();
        }

        let local_pos = Vec2::new(
            cursor_win.x.clamp(0.0, vp_w),
            (cursor_win.y - top_off).clamp(0.0, vp_h),
        );

        let now = Instant::now();
        let recent_touchpad_pan = self
            .last_touchpad_pan_at
            .map_or(false, |t| now.duration_since(t) <= Duration::from_millis(220));
        if is_likely_touchpad_scroll(delta, self.current_modifiers) {
            self.last_touchpad_pan_at = Some(now);
        } else if self.current_modifiers.control() {
            self.last_touchpad_pan_at = None;
        }

        match classify_wheel_gesture_with_touchpad_hint(
            delta,
            self.current_modifiers,
            recent_touchpad_pan,
        ) {
            WheelGesture::Ignore => Task::none(),
            WheelGesture::Zoom { steps } => match self.mode {
                WorkspaceMode::Viewer => {
                    if let Some(media) = &self.active_media {
                        let (w, h) = media.content.dimensions();
                        let img_size = Vec2::new(w as f32, h as f32);
                        self.viewport.sync_bounds(vp_size, img_size);
                        self.viewport.zoom_at_cursor(local_pos, steps);
                    }
                    Task::none()
                }
                WorkspaceMode::Canvas => {
                    let needs_lod = self.canvas_workspace.apply_widget_event(
                        CanvasWidgetEvent::WheelZoom {
                            cursor_screen: local_pos,
                            steps,
                            viewport_size: vp_size,
                        },
                    );
                    if needs_lod {
                        self.schedule_canvas_lod_debounced()
                    } else {
                        Task::none()
                    }
                }
            },
            WheelGesture::Pan { delta_screen } => match self.mode {
                WorkspaceMode::Viewer => {
                    if let Some(media) = &self.active_media {
                        let (w, h) = media.content.dimensions();
                        let img_size = Vec2::new(w as f32, h as f32);
                        self.viewport.sync_bounds(vp_size, img_size);
                        self.viewport.pan(delta_screen);
                    }
                    Task::none()
                }
                WorkspaceMode::Canvas => {
                    let needs_lod = self.canvas_workspace.apply_widget_event(
                        CanvasWidgetEvent::Pan {
                            delta_screen,
                            viewport_size: vp_size,
                        },
                    );
                    if needs_lod {
                        self.schedule_canvas_lod_debounced()
                    } else {
                        Task::none()
                    }
                }
            },
        }
    }

    pub fn view(&self) -> Element<'_, Message> {
        let is_light = self.is_light_mode();

        let main_area: Element<'_, Message> = match self.mode {
            WorkspaceMode::Viewer => self.view_viewer_body(),
            WorkspaceMode::Canvas => self.canvas_workspace.view(
                self.current_modifiers,
                Message::CanvasWidget,
                Message::AnnotationBar,
                Message::CanvasAddFilesDialog,
                Message::CanvasAddFolderDialog,
            ),
        };

        // В обычном окне рабочая зона начинается ниже шапки (40 px), а в чистом полном экране (F11)
        // занимает весь монитор (0 px) со скрытием всех панелей управления.
        let base_layout = container(main_area)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(Padding {
                top: self.top_bar_offset_px(),
                right: 0.0,
                bottom: 0.0,
                left: 0.0,
            });

        let mut layers: Vec<Element<'_, Message>> = vec![base_layout.into()];

        if !self.is_fullscreen {
            let top_bar = self.view_top_bar(is_light);
            let top_bar_overlay = container(opaque(top_bar))
                .width(Length::Fill)
                .height(Length::Fill)
                .align_y(Vertical::Top);

            let mut bottom_cluster = column![].spacing(8).align_x(Alignment::Center);

            if self.mode == WorkspaceMode::Viewer {
                if let Some(player) = &self.anim_player {
                    bottom_cluster = bottom_cluster.push(opaque(view_animation_bar(
                        player,
                        is_light,
                        Message::AnimBar,
                    )));
                }
            } else if self.canvas_workspace.annotations_panel_open {
                bottom_cluster = bottom_cluster.push(opaque(view_annotation_toolbar(
                    self.canvas_workspace.active_tool,
                    self.canvas_workspace.active_color,
                    self.canvas_workspace.active_thickness,
                    self.canvas_workspace.is_hand_panning_mode(),
                    is_light,
                    Message::AnnotationBar,
                )));
            }

            let canvas_dock_status = CanvasDockStatus {
                item_count: self.canvas_workspace.total_object_count(),
                hand_pan_active: self.canvas_workspace.is_hand_panning_mode(),
                annotations_open: self.canvas_workspace.annotations_panel_open,
                magnetic_snap: self.canvas_workspace.magnetic_snap_enabled,
            };

            bottom_cluster = bottom_cluster.push(opaque(view_bottom_dock(
                self.mode,
                self.viewport.mode,
                self.viewport.zoom_percent(),
                self.slideshow.active,
                self.active_media.is_some(),
                self.is_viewer_hand_active(),
                canvas_dock_status,
                is_light,
                Message::Dock,
            )));

            let bottom_overlay = container(bottom_cluster)
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Horizontal::Center)
                .align_y(Vertical::Bottom)
                .padding(Padding {
                    top: 0.0,
                    right: 16.0,
                    bottom: 18.0,
                    left: 16.0,
                });

            layers.push(bottom_overlay.into());
            layers.push(top_bar_overlay.into());
        }

        let mut active_pause_info = None;
        if let Some(ref tracker) = self.active_import_tracker {
            let snap = tracker.detailed_snapshot();
            if let Some(info) = snap.paused_scope {
                active_pause_info = Some(info);
            } else {
                layers.push(self.view_import_progress_overlay(
                    tracker,
                    is_light,
                    Message::CancelActiveImport,
                ));
            }
        } else if !self.project_modal_open && self.active_project_tracker.is_some() {
            if let Some(ref proj_tracker) = self.active_project_tracker {
                layers.push(self.view_import_progress_overlay(
                    proj_tracker,
                    is_light,
                    Message::ProjectModal(ProjectModalAction::CancelSave),
                ));
            }
        } else if !self.export_modal_open && self.active_stitch_tracker.is_some() {
            if let Some(ref stitch_tracker) = self.active_stitch_tracker {
                layers.push(self.view_import_progress_overlay(
                    stitch_tracker,
                    is_light,
                    Message::ExportModal(ExportModalAction::CancelStitchExport),
                ));
            }
        } else if !self.export_modal_open {
            if let Some(ref batch_tracker) = self.active_batch_tracker {
                layers.push(self.view_import_progress_overlay(
                    batch_tracker,
                    is_light,
                    Message::ExportModal(ExportModalAction::CancelBatchExport),
                ));
            }
        }

        if self.drawer_open {
            let drawer = container(opaque(view_side_drawer(
                self.build_inspected_info(),
                &self.drawer_panel,
                is_light,
                Message::Drawer,
            )))
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Horizontal::Right)
            .align_y(Vertical::Top)
            .padding(Padding {
                top: if self.is_fullscreen { 12.0 } else { 48.0 },
                right: 12.0,
                bottom: if self.is_fullscreen { 12.0 } else { 84.0 },
                left: 0.0,
            });
            layers.push(drawer.into());
        }

        if self.settings_modal_open {
            layers.push(view_settings_modal(
                &self.settings,
                &self.settings_state,
                is_light,
                Message::SettingsModal,
            ));
        }

        if self.project_modal_open {
            layers.push(view_project_modal(
                self.canvas_workspace.project_storage_mode,
                self.project_strip_metadata,
                self.project_max_compression,
                self.canvas_workspace.current_project_path.as_deref(),
                self.canvas_workspace.items.len(),
                self.canvas_workspace.annotations.len(),
                self.active_project_tracker.as_deref(),
                is_light,
                Message::ProjectModal,
            ));
        } else if let Some(ref pending) = self.pending_unsaved_action {
            layers.push(view_confirm_close_modal(
                pending.modal_kind(),
                self.canvas_workspace.items.len(),
                self.canvas_workspace.annotations.len(),
                Message::ConfirmClose,
            ));
        }

        if self.export_modal_open {
            let plan = compute_export_plan(
                &self.canvas_workspace.items,
                &self.canvas_workspace.selected,
                &self.canvas_workspace.annotations,
                &self.canvas_workspace.selected_annotations,
                &self.export_options,
            );
            let batch_ctx = BatchModalContext {
                batch_options: &self.batch_export_options,
                batch_custom_max_side_text: &self.batch_custom_max_side_input,
                canvas_total_photos: self.canvas_workspace.items.len(),
                canvas_selected_photos: self.canvas_workspace.selected.len(),
                viewer_list_photos: self.viewer_available_photo_count(),
                active_tracker: self.active_batch_tracker.as_deref(),
                status_banner: self.batch_export_status.as_deref(),
            };
            layers.push(view_export_modal(
                self.export_modal_tab,
                &self.export_options,
                &self.export_custom_width_input,
                plan,
                self.canvas_workspace.total_selected_count(),
                self.canvas_workspace.annotations.len(),
                self.active_stitch_tracker.as_deref(),
                batch_ctx,
                is_light,
                Message::ExportModal,
            ));
        }

        if self.menu_open {
            layers.push(self.view_dropdown_menu(is_light));
        }

        if let Some(ref cm) = self.context_menu {
            layers.push(view_context_menu(
                cm,
                self.window_size,
                is_light,
                Message::ContextMenu,
            ));
        }

        if let Some(ref pause_info) = active_pause_info {
            layers.push(view_import_scope_modal(
                pause_info,
                is_light,
                Message::ImportScopeDecision,
            ));
        }

        container(stack(layers))
            .width(Length::Fill)
            .height(Length::Fill)
            .style(workspace_container)
            .into()
    }

    fn view_import_progress_overlay<'a>(
        &'a self,
        tracker: &'a ImportProgressTracker,
        is_light: bool,
        cancel_msg: Message,
    ) -> Element<'a, Message> {
        let snap = tracker.detailed_snapshot();
        let phase_title = snap.phase_title;
        let done = snap.processed;
        let total = snap.total;
        let size_suffix = if snap.total_bytes > 0 {
            format!(" · {}", format_file_size(snap.total_bytes))
        } else {
            String::new()
        };
        let (fraction, stats_str) = if total > 0 {
            let raw_frac = (done as f32 / total as f32).clamp(0.0, 1.0);
            if snap.scanning_active {
                // Пока сканер ещё наращивает живой знаменатель, не показываем ложные 100%
                let frac = raw_frac.min(0.92).max(0.06);
                (
                    frac,
                    format!("{} / {}+{}", done.min(total), total, size_suffix),
                )
            } else {
                let pct = (raw_frac * 100.0).round() as u32;
                (
                    raw_frac,
                    format!("{} / {} ({}%){}", done.min(total), total, pct, size_suffix),
                )
            }
        } else {
            (0.14, format!("Сканирование...{}", size_suffix))
        };

        let bar_full_w = 310.0f32;
        let fill_w = (bar_full_w * fraction).max(6.0).min(bar_full_w);

        let track = container(
            container(Space::new(Length::Fixed(fill_w), Length::Fixed(7.0)))
                .width(Length::Fixed(fill_w))
                .height(Length::Fixed(7.0))
                .style(progress_fill_container),
        )
        .width(Length::Fixed(bar_full_w))
        .height(Length::Fixed(7.0))
        .style(progress_track_container);

        let cancel_btn = button(icon_with_text(
            UiIcon::Close,
            "Отменить",
            12,
            12,
            IconTone::AdaptivePrimary,
            is_light,
        ))
        .padding([5, 10])
        .style(dock_button(false))
        .on_press(cancel_msg);

        let card = container(
            column![
                row![
                    text(phase_title)
                        .size(13)
                        .style(crate::ui::theme::primary_text),
                    horizontal_space(),
                    cancel_btn,
                ]
                .spacing(12)
                .align_y(Alignment::Center),
                track,
                text(stats_str).size(11).style(crate::ui::theme::muted_text),
            ]
            .spacing(8),
        )
        .width(Length::Fixed(340.0))
        .padding([12, 14])
        .style(floating_pill_container);

        container(opaque(card))
            .width(Length::Fill)
            .align_x(Horizontal::Center)
            .padding(Padding {
                top: 52.0,
                right: 16.0,
                bottom: 0.0,
                left: 16.0,
            })
            .into()
    }

    fn viewer_available_photo_count(&self) -> usize {
        if !self.viewer_sources.is_empty() {
            self.viewer_sources.len()
        } else if self.active_media.is_some() {
            1
        } else {
            0
        }
    }

    fn sync_batch_scope_to_available_sources(&mut self) {
        let canvas_total = self.canvas_workspace.items.len();
        let canvas_sel = self.canvas_workspace.selected.len();
        let viewer_total = self.viewer_available_photo_count();

        match self.batch_export_options.scope {
            BatchExportScope::SelectedOnCanvas if canvas_sel > 0 => {}
            BatchExportScope::EntireCanvas if canvas_total > 0 => {}
            BatchExportScope::ActiveViewerList if viewer_total > 0 => {}
            _ => {
                if self.mode == WorkspaceMode::Viewer && viewer_total > 0 && canvas_total == 0 {
                    self.batch_export_options.scope = BatchExportScope::ActiveViewerList;
                } else if canvas_sel >= 2 {
                    self.batch_export_options.scope = BatchExportScope::SelectedOnCanvas;
                } else if canvas_total > 0 {
                    self.batch_export_options.scope = BatchExportScope::EntireCanvas;
                } else if viewer_total > 0 {
                    self.batch_export_options.scope = BatchExportScope::ActiveViewerList;
                }
            }
        }
    }

    fn open_export_modal_on_tab(&mut self, requested_tab: ExportModalTab) -> Task<Message> {
        self.menu_open = false;
        self.canvas_workspace.commit_text_edit();

        let canvas_total = self.canvas_workspace.items.len();
        let canvas_sel = self.canvas_workspace.selected.len();
        let canvas_objects = self.canvas_workspace.total_object_count();
        let viewer_total = self.viewer_available_photo_count();

        if requested_tab == ExportModalTab::BatchToFolder {
            if canvas_total == 0 && viewer_total == 0 {
                return Task::none();
            }
            if self.mode == WorkspaceMode::Viewer && viewer_total > 0 {
                self.batch_export_options.scope = BatchExportScope::ActiveViewerList;
            } else if canvas_sel >= 2 {
                self.batch_export_options.scope = BatchExportScope::SelectedOnCanvas;
            } else if canvas_total > 0 {
                self.batch_export_options.scope = BatchExportScope::EntireCanvas;
            } else {
                self.batch_export_options.scope = BatchExportScope::ActiveViewerList;
            }
            self.batch_export_status = None;
            self.export_modal_tab = ExportModalTab::BatchToFolder;
            self.export_modal_open = true;
            return Task::none();
        }

        // Запрошена вкладка «Склейка в 1 файл (1:1)»
        if self.mode == WorkspaceMode::Viewer && canvas_objects == 0 {
            if self.active_media.is_some() {
                let task = self.update(Message::StageActiveViewerToCanvas);
                self.export_options.scope = ExportScope::EntireCanvas;
                self.sync_batch_scope_to_available_sources();
                self.export_modal_tab = ExportModalTab::StitchSingleFile;
                self.export_modal_open = true;
                return task;
            }
            return Task::none();
        }

        if canvas_objects > 0 {
            self.export_options.scope = if self.canvas_workspace.total_selected_count() >= 2 {
                ExportScope::SelectedOnly
            } else {
                ExportScope::EntireCanvas
            };
            self.sync_batch_scope_to_available_sources();
            self.export_modal_tab = ExportModalTab::StitchSingleFile;
            self.export_modal_open = true;
        } else if viewer_total > 0 {
            self.batch_export_options.scope = BatchExportScope::ActiveViewerList;
            self.batch_export_status = None;
            self.export_modal_tab = ExportModalTab::BatchToFolder;
            self.export_modal_open = true;
        }

        Task::none()
    }

    fn collect_requested_batch_jobs(&self) -> Vec<BatchExportJobItem> {
        match self.batch_export_options.scope {
            BatchExportScope::EntireCanvas | BatchExportScope::SelectedOnCanvas => {
                collect_batch_jobs_from_canvas(
                    &self.canvas_workspace.items,
                    &self.canvas_workspace.selected,
                    self.batch_export_options.scope,
                )
            }
            BatchExportScope::ActiveViewerList => {
                let fallback_bmp = self.active_media.as_ref().and_then(|m| {
                    self.canvas_workspace
                        .items
                        .iter()
                        .find(|it| it.source == m.source)
                        .map(|it| it.best_in_memory_bitmap().clone())
                });
                let single_pair = self
                    .active_media
                    .as_ref()
                    .map(|m| (&m.source, fallback_bmp));
                collect_batch_jobs_from_viewer(&self.viewer_sources, single_pair)
            }
        }
    }

    fn execute_pending_unsaved_action(&mut self, action: PendingUnsavedAction) -> Task<Message> {
        match action {
            PendingUnsavedAction::ExitApp => {
                clear_all_embedded_assets();
                window::get_latest().and_then(window::close)
            }
            PendingUnsavedAction::OpenProject { path, is_recovery } => {
                self.begin_open_project_file(path, is_recovery, false)
            }
            PendingUnsavedAction::ClearCanvas => self.execute_clear_canvas(),
        }
    }

    fn execute_clear_canvas(&mut self) -> Task<Message> {
        if let Some(prev) = self.active_import_tracker.take() {
            prev.cancel();
        }
        self.import_generation = self.import_generation.wrapping_add(1);
        self.canvas_scene_generation = self.canvas_scene_generation.wrapping_add(1);
        self.lod_in_flight = 0;
        self.micro64_batch_in_flight = false;
        self.lod_debounce_deadline = None;
        self.staging_viewer_to_canvas = false;
        self.context_menu = None;

        let mut fresh = CanvasWorkspace::new();
        fresh.dedup_mode = self.canvas_workspace.dedup_mode;
        fresh.project_storage_mode = self.settings.default_storage_mode;
        fresh.max_preview_textures = self.settings.max_canvas_preview_textures();
        fresh.max_full_res_textures = self.settings.max_canvas_full_res_textures();
        fresh.camera.viewport_size = self.canvas_workspace.camera.viewport_size;
        fresh.last_status = Some("Создан чистый холст".to_string());
        self.canvas_workspace = fresh;

        if self.viewer_feed == ViewerFeedKind::CanvasLive {
            self.slideshow.stop();
            self.preloader.next_generation();
            self.preloader.clear();
            self.viewer_sources.clear();
            self.current_index = 0;
            self.active_media = None;
            self.anim_player = None;
            self.viewer_status_banner = None;
            self.viewer_feed = ViewerFeedKind::None;
        }

        clear_recovery_draft();
        self.recovery_available = false;
        self.reclaim_unused_embedded_assets();
        self.mode = WorkspaceMode::Canvas;
        self.maybe_refresh_drawer_metadata()
    }

    fn request_open_project_file(&mut self, path: PathBuf, is_recovery: bool) -> Task<Message> {
        self.menu_open = false;
        self.canvas_workspace.commit_text_edit();
        if self.settings.confirm_unsaved_close
            && self.canvas_workspace.is_dirty
            && self.canvas_workspace.total_object_count() > 0
        {
            self.pending_unsaved_action =
                Some(PendingUnsavedAction::OpenProject { path, is_recovery });
            Task::none()
        } else {
            self.begin_open_project_file(path, is_recovery, false)
        }
    }

    fn begin_open_viewer_target(&mut self, target: PathBuf) -> Task<Message> {
        let gen_id = self.preloader.next_generation();
        let gen_token = self.preloader.generation_token();
        self.slideshow.stop();
        self.menu_open = false;
        self.is_loading = true;
        self.loading_error = None;

        let mut tasks: Vec<Task<Message>> = Vec::with_capacity(2);
        let instant_source_opt = if target.is_file()
            && !is_supported_archive_path(&target)
            && is_supported_image_path(&target)
        {
            let src = MediaSource::DiskFile(target.clone());
            self.viewer_feed = ViewerFeedKind::Explorer;
            self.viewer_sources = vec![src.clone()];
            self.current_index = 0;
            self.synced_with_explorer = false;
            self.viewing_archive = false;
            self.viewer_status_banner = None;
            self.preloader.clear();

            // Этап 1: мгновенное декодирование открытого файла, не дожидаясь чтения всей большой папки
            let src_decode = src.clone();
            tasks.push(Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || {
                        decode_source_blocking(&src_decode, gen_id, &gen_token)
                            .map_err(|e| e.to_string())
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()))
                },
                move |result| Message::MediaDecoded {
                    generation: gen_id,
                    is_primary: true,
                    result,
                },
            ));
            Some(src)
        } else {
            None
        };

        // Этап 2: фоновый сбор списка соседних изображений из папки или архива
        tasks.push(Task::perform(
            async move {
                let res =
                    tokio::task::spawn_blocking(move || -> Result<ViewerSourceListing, String> {
                        if target.is_file() && is_supported_archive_path(&target) {
                            let sources = list_archive_images(&target).map_err(|e| e.to_string())?;
                            if sources.is_empty() {
                                return Err(
                                    "В выбранном архиве нет поддерживаемых изображений.".to_string()
                                );
                            }
                            Ok(ViewerSourceListing {
                                sources,
                                current_index: 0,
                                synced_with_explorer: false,
                                is_archive: true,
                            })
                        } else {
                            let listing = list_directory_for_target(&target).ok_or_else(|| {
                                "В выбранной папке и подпапках не найдено поддерживаемых изображений."
                                    .to_string()
                            })?;
                            let sources = listing
                                .files
                                .into_iter()
                                .map(MediaSource::DiskFile)
                                .collect();
                            Ok(ViewerSourceListing {
                                sources,
                                current_index: listing.current_index,
                                synced_with_explorer: listing.synced_with_explorer,
                                is_archive: false,
                            })
                        }
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));

                (gen_id, instant_source_opt, res)
            },
            |(g, inst, res)| Message::ViewerListingReady(g, inst, res),
        ));

        Task::batch(tasks)
    }

    fn spawn_canvas_batch_import(&mut self, paths: Vec<PathBuf>) -> Task<Message> {
        if let Some(prev) = self.active_import_tracker.take() {
            prev.cancel();
        }
        self.import_generation = self.import_generation.wrapping_add(1);
        let gen_id = self.import_generation;

        let tracker = ImportProgressTracker::new("Чтение файлов, подпапок и архивов...");
        self.active_import_tracker = Some(Arc::clone(&tracker));
        self.canvas_workspace.is_importing = true;
        self.canvas_workspace.last_status =
            Some("Многопоточная загрузка и фильтрация дублей...".to_string());

        let dedup_mode = self.canvas_workspace.dedup_mode;
        let registry = (*self.canvas_workspace.dedup_registry).clone();
        let pause_threshold_bytes = self.settings.import_pause_threshold_bytes();

        Task::perform(
            async move {
                let out = tokio::task::spawn_blocking(move || {
                    import_paths_to_canvas_with_options_blocking(
                        paths,
                        dedup_mode,
                        registry,
                        Some(&tracker),
                        pause_threshold_bytes,
                    )
                })
                .await
                .unwrap_or_else(|_| BatchImportOutcome {
                    assets: Vec::new(),
                    skipped_duplicates: 0,
                    skipped_by_limit: 0,
                    failed_count: 1,
                    registry: DedupRegistry::new(),
                });
                (gen_id, out)
            },
            |(g, out)| Message::CanvasBatchImported(g, out),
        )
    }

    fn spawn_clipboard_stitch(&mut self, opts: ExportOptions) -> Task<Message> {
        if let Some(prev) = self.active_stitch_tracker.take() {
            prev.cancel();
        }
        self.stitch_export_generation = self.stitch_export_generation.wrapping_add(1);
        let gen_id = self.stitch_export_generation;
        let tracker = ImportProgressTracker::new("Склейка 1:1 в буфер обмена...");
        self.active_stitch_tracker = Some(Arc::clone(&tracker));
        self.canvas_workspace.last_status =
            Some("Склейка оригиналов 1:1 в буфер обмена...".to_string());

        let items = self.canvas_workspace.items.clone();
        let selected = self.canvas_workspace.selected.clone();
        let annotations = self.canvas_workspace.annotations.clone();
        let selected_anns = self.canvas_workspace.selected_annotations.clone();

        Task::perform(
            async move {
                let res = tokio::task::spawn_blocking(move || {
                    copy_stitched_to_clipboard_with_progress_blocking(
                        items,
                        selected,
                        annotations,
                        selected_anns,
                        opts,
                        Some(&tracker),
                    )
                    .map_err(|e| e.to_string())
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                (gen_id, res)
            },
            |(g, res)| Message::ClipboardStitchFinished(g, res),
        )
    }

    /// Определяет, безопасно ли фоново писать авточерновик `.rfb`:
    /// для гигантских сцен (> 1 000 фото) или встроенных `.pur` весом > 256 МБ авточерновик отключается,
    /// чтобы не копировать гигабайты на диск каждые 45 секунд и не тормозить закрытие окна.
    fn should_auto_save_recovery_draft(&self) -> bool {
        if self.canvas_workspace.items.len() > 1_000 {
            return false;
        }
        let embedded_bytes: u64 = self
            .canvas_workspace
            .items
            .iter()
            .filter(|it| matches!(it.source, MediaSource::Embedded { .. }))
            .map(|it| it.file_size_bytes)
            .sum();
        embedded_bytes <= 256 * 1024 * 1024
    }

    /// Мгновенно выгружает невидимые текстуры и откладывает запуск новых фоновых чтений на 85 мс,
    /// чтобы активный зум тачпадом или панорамирование не создавали шторм обращений к диску.
    fn schedule_canvas_lod_debounced(&mut self) -> Task<Message> {
        self.canvas_workspace.evict_out_of_view_lod();
        self.lod_debounce_deadline = Some(Instant::now() + Duration::from_millis(85));
        Task::none()
    }

    fn schedule_canvas_lod_upgrades(&mut self) -> Task<Message> {
        const MAX_LOD_IN_FLIGHT: usize = 6;
        const MICRO64_BATCH_SIZE: usize = 24;

        let scene_gen = self.canvas_scene_generation;
        let mut tasks: Vec<Task<Message>> = Vec::new();

        // 1. Сверхбыстрый параллельный проход `64 px` для ленивых серых заглушек (по 24 фото за раз на всех ядрах)
        if !self.micro64_batch_in_flight && self.canvas_workspace.has_pending_placeholder_lods() {
            let micro_batch = self.canvas_workspace.claim_micro64_batch(MICRO64_BATCH_SIZE);
            if !micro_batch.is_empty() {
                self.micro64_batch_in_flight = true;
                tasks.push(Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            decode_micro64_batch_blocking(micro_batch)
                        })
                        .await
                        .unwrap_or_default()
                    },
                    move |results| Message::CanvasMicro64BatchLoaded(scene_gen, results),
                ));
            }
        }

        // 2. Запекание обзорных тайлов `512×512` (до 4 одновременно, от центра экрана наружу — без «кружка»!)
        let is_light = self.is_light_mode();
        let tile_jobs = self.canvas_workspace.plan_overview_tile_bakes(is_light, 4);
        for job in tile_jobs {
            tasks.push(Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || bake_overview_tile_blocking(job))
                        .await
                        .ok()
                },
                move |res_opt| match res_opt {
                    Some(baked) => Message::OverviewTileBaked(scene_gen, baked),
                    None => Message::LodDebounceTick,
                },
            ));
        }

        // 3. Индивидуальные чёткие ступени (`Thumb256`, `Preview1024`, `FullRes 1:1`) для приближённых карточек
        let budget = MAX_LOD_IN_FLIGHT.saturating_sub(self.lod_in_flight);
        let requests = self.canvas_workspace.reconcile_closeup_lod_budget_limited(budget);
        if !requests.is_empty() {
            self.lod_in_flight += requests.len();
            for req in requests {
                let item_id = req.item_id;
                let target = req.target;
                let key = req.transform_key;
                tasks.push(Task::perform(
                    async move {
                        let res = tokio::task::spawn_blocking(move || {
                            decode_lod_upgrade_blocking(req).map_err(|e| e.to_string())
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        (item_id, target, key, res)
                    },
                    move |(id, t, k, res)| Message::CanvasLodUpgraded(scene_gen, id, t, k, res),
                ));
            }
        }

        if tasks.is_empty() {
            Task::none()
        } else {
            Task::batch(tasks)
        }
    }

    fn build_viewer_media_from_canvas_clipboard(&self, source: &MediaSource) -> Option<LoadedMedia> {
        if !matches!(source, MediaSource::Clipboard { .. }) {
            return None;
        }
        let item = self
            .canvas_workspace
            .items
            .iter()
            .find(|it| &it.source == source)?;
        let bmp = item.best_in_memory_bitmap();
        Some(LoadedMedia {
            source: source.clone(),
            file_size_bytes: item.file_size_bytes,
            content: DecodedContent::Static {
                width: bmp.width,
                height: bmp.height,
                handle: bmp.to_handle_cloned(),
            },
        })
    }

    fn navigate_to_index(&mut self, index: usize) -> Task<Message> {
        if self.viewer_sources.is_empty() {
            return Task::none();
        }
        let clamped = index.min(self.viewer_sources.len() - 1);
        self.current_index = clamped;
        self.loading_error = None;
        self.viewer_status_banner = None;
        self.preloader
            .evict_outside_window(&self.viewer_sources, clamped);

        let gen_id = self.preloader.next_generation();
        let gen_token = self.preloader.generation_token();
        let target_source = self.viewer_sources[clamped].clone();

        let mut tasks = Vec::new();

        if let Some(cached) = self.preloader.get(&target_source).cloned() {
            self.apply_active_media(cached);
            tasks.push(self.maybe_refresh_drawer_metadata());
        } else if let Some(clip_media) = self.build_viewer_media_from_canvas_clipboard(&target_source) {
            self.apply_active_media(clip_media);
            tasks.push(self.maybe_refresh_drawer_metadata());
        } else {
            self.is_loading = true;
            let token_primary = gen_token.clone();
            tasks.push(Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || {
                        decode_source_blocking(&target_source, gen_id, &token_primary)
                            .map_err(|e| e.to_string())
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()))
                },
                move |result| Message::MediaDecoded {
                    generation: gen_id,
                    is_primary: true,
                    result,
                },
            ));
        }

        for neighbor_src in self
            .preloader
            .missing_neighbors(&self.viewer_sources, clamped)
        {
            if matches!(neighbor_src, MediaSource::Clipboard { .. }) {
                continue;
            }
            let token_bg = gen_token.clone();
            tasks.push(Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || {
                        decode_source_blocking(&neighbor_src, gen_id, &token_bg)
                            .map_err(|e| e.to_string())
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()))
                },
                move |result| Message::MediaDecoded {
                    generation: gen_id,
                    is_primary: false,
                    result,
                },
            ));
        }

        Task::batch(tasks)
    }

    fn spawn_viewer_neighbor_preloads(&self, gen_id: u64) -> Task<Message> {
        if self.viewer_sources.len() <= 1 {
            return Task::none();
        }
        let gen_token = self.preloader.generation_token();
        let mut tasks = Vec::new();
        for neighbor_src in self
            .preloader
            .missing_neighbors(&self.viewer_sources, self.current_index)
        {
            if matches!(neighbor_src, MediaSource::Clipboard { .. }) {
                continue;
            }
            let token_bg = gen_token.clone();
            tasks.push(Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || {
                        decode_source_blocking(&neighbor_src, gen_id, &token_bg)
                            .map_err(|e| e.to_string())
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()))
                },
                move |result| Message::MediaDecoded {
                    generation: gen_id,
                    is_primary: false,
                    result,
                },
            ));
        }
        Task::batch(tasks)
    }

    fn apply_active_media(&mut self, media: LoadedMedia) {
        let (w, h) = media.content.dimensions();
        self.anim_player = match &media.content {
            DecodedContent::Animated(seq) => Some(AnimationPlayer::new(seq.clone())),
            DecodedContent::Static { .. } => None,
        };
        self.viewport.last_image_size = Vec2::new(w.max(1) as f32, h.max(1) as f32);
        self.viewport.fit_to_window();
        self.active_media = Some(media);
        self.is_loading = false;
        self.loading_error = None;
    }

    /// Поднимает поколение сцены Холста: безопасно отсекает все запоздалые фоновые задачи
    /// тайлов / `micro64` / `LOD` и снимает зависшие флаги загрузки с карточек.
    fn bump_canvas_scene_generation(&mut self) {
        self.canvas_scene_generation = self.canvas_scene_generation.wrapping_add(1);
        self.lod_in_flight = 0;
        self.micro64_batch_in_flight = false;
        self.lod_debounce_deadline = None;
        self.canvas_workspace.reset_inflight_lod_flags();
    }

    /// Сбрасывает кэш живой ленты Просмотрщика, когда состав карточек на Холсте изменился,
    /// чтобы в RAM не удерживались ссылки на старые удалённые/перемещённые фото.
    fn invalidate_canvas_live_viewer_cache(&mut self) {
        if self.viewer_feed == ViewerFeedKind::CanvasLive {
            self.viewer_sources.clear();
            self.current_index = 0;
            self.active_media = None;
            self.anim_player = None;
            self.preloader.clear();
        }
    }

    /// Чистое переключение режимов экрана без автоматического размножения фото на холсте!
    /// Освобождает из оперативной памяти все встроенные буферы `.rfb`/`.pur`, на которые больше нет живых ссылок.
    fn reclaim_unused_embedded_assets(&self) {
        let mut live_ids = HashSet::new();
        self.canvas_workspace.collect_live_embedded_ids(&mut live_ids);
        for src in &self.viewer_sources {
            if let Some(id) = src.embedded_id() {
                live_ids.insert(id);
            }
        }
        if let Some(media) = &self.active_media {
            if let Some(id) = media.source.embedded_id() {
                live_ids.insert(id);
            }
        }
        self.preloader.collect_embedded_ids(&mut live_ids);
        let reclaimed = retain_embedded_assets(&live_ids);
        if reclaimed > 0 {
            tracing::debug!("Освобождено неиспользуемых встроенных ресурсов: {}", reclaimed);
        }
    }

    /// Синхронизирует живую ленту Просмотра с текущим расположением карточек на Холсте
    /// (в порядке чтения сверху вниз, слева направо).
    fn sync_viewer_to_canvas_live(&mut self, preferred_item_id: Option<CanvasItemId>) -> Task<Message> {
        let ordered = self.canvas_workspace.ordered_sources_reading_order();
        if ordered.is_empty() {
            self.viewer_feed = ViewerFeedKind::None;
            self.viewer_sources.clear();
            self.current_index = 0;
            self.active_media = None;
            self.anim_player = None;
            self.preloader.clear();
            self.slideshow.stop();
            return Task::none();
        }

        let target_idx = preferred_item_id
            .and_then(|pid| ordered.iter().position(|(id, _)| *id == pid))
            .or_else(|| {
                self.canvas_workspace
                    .primary_selected_item()
                    .and_then(|sel| ordered.iter().position(|(id, _)| *id == sel.id))
            })
            .or_else(|| {
                self.active_media
                    .as_ref()
                    .and_then(|m| ordered.iter().position(|(_, src)| src == &m.source))
            })
            .unwrap_or(0);

        let new_sources: Vec<MediaSource> = ordered.into_iter().map(|(_, src)| src).collect();
        let same_list = self.viewer_feed == ViewerFeedKind::CanvasLive
            && self.viewer_sources == new_sources;

        self.viewer_feed = ViewerFeedKind::CanvasLive;
        self.synced_with_explorer = false;
        self.viewing_archive = false;
        self.viewer_status_banner = None;

        if same_list && self.current_index == target_idx && self.active_media.is_some() {
            return self.maybe_refresh_drawer_metadata();
        }

        self.viewer_sources = new_sources;
        if !same_list {
            self.preloader.clear();
        }
        self.navigate_to_index(target_idx)
    }

    fn toggle_slideshow_with_feedback(&mut self) -> Task<Message> {
        if self.slideshow.active {
            self.slideshow.stop();
            self.viewer_status_banner = None;
            return Task::none();
        }

        // Если в Просмотре открыт 1 кадр, но на Холсте собрано >= 2 карточек и приоритет не у Проводника — переключаемся на ленту Холста
        if self.viewer_sources.len() <= 1
            && !matches!(
                self.viewer_feed,
                ViewerFeedKind::Explorer | ViewerFeedKind::Archive
            )
            && self.canvas_workspace.items.len() >= 2
        {
            let nav_task = self.sync_viewer_to_canvas_live(None);
            self.slideshow.toggle();
            return nav_task;
        }

        if self.viewer_sources.len() <= 1 {
            self.slideshow.stop();
            self.viewer_status_banner = Some(
                "В списке только 1 кадр — для слайд-шоу откройте папку или добавьте фото"
                    .to_string(),
            );
            return Task::none();
        }

        self.viewer_status_banner = None;
        self.slideshow.toggle();
        Task::none()
    }

    fn open_canvas_item_in_viewer(&mut self, item_id: CanvasItemId) -> Task<Message> {
        let Some(target_src) = self
            .canvas_workspace
            .items
            .iter()
            .find(|it| it.id == item_id)
            .map(|it| it.source.clone())
        else {
            return Task::none();
        };

        self.canvas_workspace.commit_text_edit();
        self.context_menu = None;
        self.mode = WorkspaceMode::Viewer;
        self.viewer_status_banner = None;

        if matches!(
            self.viewer_feed,
            ViewerFeedKind::Explorer | ViewerFeedKind::Archive
        ) {
            if let Some(idx) = self.viewer_sources.iter().position(|s| s == &target_src) {
                return self.navigate_to_index(idx);
            }
        }

        self.sync_viewer_to_canvas_live(Some(item_id))
    }

    /// Универсальное переключение «Просмотр <-> Холст» без потери данных и навязчивых диалогов:
    /// - Просмотр -> пустой Холст: автоматически переносит текущий кадр на Холст для правок и пометок.
    /// - Холст -> Просмотр: если стартовали из Проводника/архива, сохраняет точную очередь и текущий кадр;
    ///   если стартовали с Холста (.exe / архив на холст / .pur / .rfb) — открывает живую ленту карточек с Холста.
    fn switch_workspace_mode(&mut self, target_mode: WorkspaceMode) -> Task<Message> {
        self.context_menu = None;
        self.viewer_status_banner = None;
        self.canvas_workspace.commit_text_edit();
        self.canvas_workspace.toolbar_drag_spawn = None;

        if self.mode == target_mode {
            return Task::none();
        }

        if self.mode == WorkspaceMode::Viewer && target_mode == WorkspaceMode::Canvas {
            self.slideshow.stop();
            self.mode = WorkspaceMode::Canvas;

            // Первый переход из Просмотра на пустой Холст автоматически переносит текущий кадр на доску
            if self.canvas_workspace.total_object_count() == 0
                && !self.canvas_workspace.is_importing
                && !self.staging_viewer_to_canvas
                && self.active_media.is_some()
            {
                return self.update(Message::StageActiveViewerToCanvas);
            }

            return self.schedule_canvas_lod_upgrades();
        }

        self.mode = WorkspaceMode::Viewer;

        // Сценарий А (Проводник / покадровый архив): сохраняем точную очередь и позицию кадра,
        // даже если его копию удалили на Холсте
        if matches!(
            self.viewer_feed,
            ViewerFeedKind::Explorer | ViewerFeedKind::Archive
        ) && !self.viewer_sources.is_empty()
        {
            if self.active_media.is_none() {
                return self.navigate_to_index(self.current_index);
            }
            return self.maybe_refresh_drawer_metadata();
        }

        // Сценарий Б (Холст в приоритете: .exe, архив на Холст, .pur, .rfb): открываем живую ленту с Холста
        if !self.canvas_workspace.items.is_empty() {
            return self.sync_viewer_to_canvas_live(None);
        }

        self.maybe_refresh_drawer_metadata()
    }

    fn begin_open_project_file(
        &mut self,
        path: PathBuf,
        is_recovery: bool,
        append_to_canvas: bool,
    ) -> Task<Message> {
        if let Some(prev) = self.active_import_tracker.take() {
            prev.cancel();
        }
        self.import_generation = self.import_generation.wrapping_add(1);
        let import_gen = self.import_generation;

        let fname = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("сцена");
        let phase_prefix = if append_to_canvas {
            "Добавление"
        } else {
            "Открытие"
        };
        let tracker = ImportProgressTracker::new(format!("{} «{}»...", phase_prefix, fname));
        self.active_import_tracker = Some(Arc::clone(&tracker));

        self.menu_open = false;
        self.project_modal_open = false;
        self.slideshow.stop();
        self.mode = WorkspaceMode::Canvas;
        self.canvas_workspace.is_importing = true;
        self.canvas_workspace.last_status = Some(format!("{} «{}»...", phase_prefix, fname));

        Task::perform(
            async move {
                let result =
                    tokio::task::spawn_blocking(move || -> Result<LoadedProjectScene, String> {
                        match detect_project_kind(&path) {
                            Some(ProjectFileKind::PureRefPur) => {
                                load_pur_scene_with_progress_blocking(&path, Some(&tracker))
                                    .map_err(|e| e.to_string())
                            }
                            Some(ProjectFileKind::RefLoupeRfb) | None => {
                                load_rfb_project_with_progress_blocking(
                                    &path,
                                    is_recovery,
                                    Some(&tracker),
                                )
                                .map_err(|e| e.to_string())
                            }
                        }
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                (import_gen, is_recovery, append_to_canvas, result)
            },
            |(import_gen, is_recovery, append_to_canvas, result)| Message::ProjectLoaded {
                import_gen,
                is_recovery,
                append_to_canvas,
                result,
            },
        )
    }

    fn pick_extract_originals_dir(&mut self, only_selected: bool) -> Task<Message> {
        let title = if only_selected {
            "Извлечь выделенные оригиналы в папку"
        } else {
            "Извлечь все оригиналы доски в папку"
        };
        Task::perform(
            async move {
                let dir = rfd::AsyncFileDialog::new()
                    .set_title(title)
                    .pick_folder()
                    .await
                    .map(|f| f.path().to_path_buf());
                (only_selected, dir)
            },
            |(only_selected, dir)| Message::ExtractOriginalsDirPicked { only_selected, dir },
        )
    }

    fn spawn_save_rfb_to_path(&mut self, dest_path: PathBuf) -> Task<Message> {
        self.canvas_workspace.commit_text_edit();
        if let Some(prev) = self.active_project_tracker.take() {
            prev.cancel();
        }
        self.project_save_generation = self.project_save_generation.wrapping_add(1);
        let gen_id = self.project_save_generation;
        let tracker = ImportProgressTracker::new("Подготовка сохранения .rfb...");
        self.active_project_tracker = Some(Arc::clone(&tracker));
        self.canvas_workspace.last_status =
            Some("Lossless-упаковка и сохранение проекта .rfb...".to_string());

        let saved_rev = self.canvas_workspace.edit_revision;
        let storage_mode = self.canvas_workspace.project_storage_mode;
        let pack_opts = LosslessPackOptions {
            strip_metadata: self.project_strip_metadata,
            max_compression: self.project_max_compression,
        };
        let items = self.canvas_workspace.items.clone();
        let anns = self.canvas_workspace.annotations.clone();
        let cam_off = self.canvas_workspace.camera.offset;
        let cam_zoom = self.canvas_workspace.camera.zoom;
        let dedup = self.canvas_workspace.dedup_mode;
        let snap = self.canvas_workspace.magnetic_snap_enabled;

        Task::perform(
            async move {
                let res = tokio::task::spawn_blocking(move || {
                    let summary = save_rfb_project_with_progress_blocking(
                        &dest_path,
                        storage_mode,
                        items,
                        anns,
                        cam_off,
                        cam_zoom,
                        dedup,
                        snap,
                        false,
                        pack_opts,
                        Some(&tracker),
                    )
                    .map_err(|e| e.to_string())?;
                    Ok((dest_path, summary, saved_rev))
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                (gen_id, res)
            },
            |(g, res)| Message::ProjectSaved(g, res),
        )
    }

    fn active_inspected_source(&self) -> Option<MediaSource> {
        if self.mode == WorkspaceMode::Viewer {
            self.active_media.as_ref().map(|m| m.source.clone())
        } else {
            self.canvas_workspace
                .primary_selected_item()
                .map(|it| it.source.clone())
        }
    }

    fn active_source_with_fallback_bmp(&self) -> Option<(MediaSource, Option<RgbaBitmap>)> {
        if self.mode == WorkspaceMode::Viewer {
            let media = self.active_media.as_ref()?;
            Some((media.source.clone(), None))
        } else {
            let item = self.canvas_workspace.primary_selected_item()?;
            let fb = Some(item.best_in_memory_bitmap().clone());
            Some((item.source.clone(), fb))
        }
    }

    fn maybe_refresh_drawer_metadata(&mut self) -> Task<Message> {
        if !self.drawer_open {
            return Task::none();
        }
        let Some(src) = self.active_inspected_source() else {
            self.drawer_panel.inspected_source = None;
            self.drawer_panel.report = ImageMetadataReport::default();
            self.drawer_panel.draft_fields = Default::default();
            self.drawer_panel.metadata_loading = false;
            return Task::none();
        };

        if self.drawer_panel.inspected_source.as_ref() == Some(&src) {
            return Task::none();
        }

        self.drawer_panel.inspected_source = Some(src.clone());
        self.drawer_panel.status_note = None;

        if matches!(src, MediaSource::Clipboard { .. }) {
            self.drawer_panel.metadata_loading = false;
            self.drawer_panel.report = ImageMetadataReport::default();
            self.drawer_panel.draft_fields = Default::default();
            return Task::none();
        }

        self.drawer_panel.metadata_loading = true;
        Task::perform(
            async move {
                let rep = tokio::task::spawn_blocking({
                    let s = src.clone();
                    move || {
                        s.read_bytes()
                            .map(|b| inspect_metadata_bytes(&b))
                            .unwrap_or_default()
                    }
                })
                .await
                .unwrap_or_default();
                (src, rep)
            },
            |(s, r)| Message::MetadataInspected(s, r),
        )
    }

    fn build_inspected_info(&self) -> Option<InspectedMediaInfo> {
        if self.mode == WorkspaceMode::Viewer {
            let media = self.active_media.as_ref()?;
            let ext = media.source.extension_lower();
            let origin_label = if self.viewing_archive {
                "Потоковый архив в памяти (Read-Only)".to_string()
            } else if self.synced_with_explorer {
                "Активное окно Проводника Windows".to_string()
            } else {
                "Системная сортировка Windows + подпапки".to_string()
            };
            Some(InspectedMediaInfo {
                name: media.source.display_name(),
                dimensions: media.content.dimensions(),
                format_upper: if ext.is_empty() {
                    "RGBA".to_string()
                } else {
                    ext.to_ascii_uppercase()
                },
                file_size_bytes: media.file_size_bytes,
                origin_label,
                full_path: media.source.full_display_path(),
                batch_selected_photos: 1,
            })
        } else {
            let item = self.canvas_workspace.primary_selected_item()?;
            let ext = item.source.extension_lower();
            let origin_label = if item.missing_source {
                "Внешний файл временно недоступен (ссылка сохранена)".to_string()
            } else {
                match &item.source {
                    MediaSource::DiskFile(_) => "Локальный файл (Read-Only)".to_string(),
                    MediaSource::ArchiveEntry { .. } => "Запись из архива в памяти".to_string(),
                    MediaSource::Embedded { .. } => "Встроено в файл проекта".to_string(),
                    MediaSource::Clipboard { .. } => "Системный буфер обмена".to_string(),
                }
            };
            Some(InspectedMediaInfo {
                name: item.source.display_name(),
                dimensions: item.original_dims,
                format_upper: if ext.is_empty() {
                    "RGBA".to_string()
                } else {
                    ext.to_ascii_uppercase()
                },
                file_size_bytes: item.file_size_bytes,
                origin_label,
                full_path: item.source.full_display_path(),
                batch_selected_photos: self.canvas_workspace.selected.len(),
            })
        }
    }

    fn handle_hotkey(
        &mut self,
        key: Key,
        physical: Physical,
        modifiers: Modifiers,
        typed_text: Option<String>,
        captured_by_widget: bool,
    ) -> Task<Message> {
        let norm_key = normalize_shortcut_key(&key, physical);

        // 1. Модальные окна имеют приоритет; если внутри модалки сфокусирован text_input — не перехватываем ввод!
        if self
            .active_import_tracker
            .as_ref()
            .and_then(|t| t.detailed_snapshot().paused_scope)
            .is_some()
        {
            if matches!(key, Key::Named(Named::Escape)) {
                return self.update(Message::CancelActiveImport);
            }
            return Task::none();
        }
        if self.pending_unsaved_action.is_some() && !self.project_modal_open {
            if matches!(key, Key::Named(Named::Escape)) {
                self.pending_unsaved_action = None;
            }
            return Task::none();
        }
        if self.settings_modal_open {
            if matches!(key, Key::Named(Named::Escape)) {
                self.settings_modal_open = false;
            }
            return Task::none();
        }
        if self.project_modal_open {
            if matches!(key, Key::Named(Named::Escape)) {
                if self.active_project_tracker.is_some() {
                    return self.update(Message::ProjectModal(ProjectModalAction::CancelSave));
                }
                self.project_modal_open = false;
                self.pending_unsaved_action = None;
            }
            return Task::none();
        }
        if self.export_modal_open {
            if matches!(key, Key::Named(Named::Escape)) {
                if self.active_stitch_tracker.is_some() {
                    return self.update(Message::ExportModal(
                        ExportModalAction::CancelStitchExport,
                    ));
                }
                if self.active_batch_tracker.is_some() {
                    return self.update(Message::ExportModal(
                        ExportModalAction::CancelBatchExport,
                    ));
                }
                self.export_modal_open = false;
                return Task::none();
            }
            if !captured_by_widget && modifiers.control() {
                if modifiers.shift() && norm_key == Some('c') {
                    return self.update(Message::QuickCopyStitchToClipboard);
                }
                if norm_key == Some('e') {
                    let next_tab = if modifiers.shift() {
                        ExportModalTab::BatchToFolder
                    } else {
                        ExportModalTab::StitchSingleFile
                    };
                    return self.update(Message::ExportModal(ExportModalAction::SwitchTab(
                        next_tab,
                    )));
                }
            }
            return Task::none();
        }

        // 2. Если открыта боковая шторка и пользователь печатает в text_input метаданных — пропускаем всё в text_input
        if self.drawer_open && captured_by_widget {
            if matches!(key, Key::Named(Named::Escape)) {
                self.drawer_open = false;
            }
            return Task::none();
        }

        // 3. In-Place ввод текста прямо внутри стикера или текстовой подписи на холсте
        if self.mode != WorkspaceMode::Viewer && self.canvas_workspace.is_editing_text() {
            self.canvas_workspace.handle_inplace_text_key(
                &key,
                physical,
                modifiers,
                typed_text.as_deref(),
            );
            return Task::none();
        }

        // 4. Глобальные сочетания с Ctrl (работают одинаково на русской и английской раскладке!)
        if modifiers.control() {
            if let Some(ch) = norm_key {
                match ch {
                    'o' => {
                        return if self.mode == WorkspaceMode::Viewer {
                            self.update(Message::OpenViewerFileOrArchiveDialog)
                        } else {
                            self.update(Message::CanvasAddFilesDialog)
                        };
                    }
                    'v' => return self.update(Message::PasteFromClipboard),
                    ',' => {
                        return self
                            .update(Message::OpenSettingsModal(SettingsTab::Preferences));
                    }
                    'z' if self.mode != WorkspaceMode::Viewer => {
                        return if modifiers.shift() {
                            self.update(Message::CanvasRedo)
                        } else {
                            self.update(Message::CanvasUndo)
                        };
                    }
                    'y' if self.mode != WorkspaceMode::Viewer => {
                        return self.update(Message::CanvasRedo);
                    }
                    'a' if self.mode != WorkspaceMode::Viewer => {
                        return self.update(Message::CanvasSelectAll);
                    }
                    'g' if self.mode != WorkspaceMode::Viewer => {
                        if modifiers.shift() {
                            self.canvas_workspace.ungroup_selected();
                        } else {
                            self.canvas_workspace.group_selected();
                        }
                        return Task::none();
                    }
                    's' => {
                        return if modifiers.shift() {
                            self.update(Message::OpenProjectSaveModal)
                        } else {
                            self.update(Message::QuickSaveOrOpenProjectModal)
                        };
                    }
                    'e' => {
                        return if modifiers.shift() {
                            self.update(Message::OpenExportModalTab(
                                ExportModalTab::BatchToFolder,
                            ))
                        } else {
                            self.update(Message::OpenExportModalTab(
                                ExportModalTab::StitchSingleFile,
                            ))
                        };
                    }
                    'c' => {
                        return if modifiers.shift() {
                            self.update(Message::QuickCopyStitchToClipboard)
                        } else {
                            self.update(Message::CopySelectedToClipboard)
                        };
                    }
                    '=' if self.mode != WorkspaceMode::Viewer => {
                        self.canvas_workspace
                            .adjust_selected_annotations_font_size(2.0);
                        return Task::none();
                    }
                    '-' if self.mode != WorkspaceMode::Viewer => {
                        self.canvas_workspace
                            .adjust_selected_annotations_font_size(-2.0);
                        return Task::none();
                    }
                    _ => {}
                }
            }
        }

        // 5. Именованные клавиши (стрелки, F1/F11, Tab, Space, Enter, Escape, Delete)
        match key {
            Key::Named(Named::ArrowRight) if self.mode == WorkspaceMode::Viewer => {
                return self.update(Message::NextImage);
            }
            Key::Named(Named::ArrowLeft) if self.mode == WorkspaceMode::Viewer => {
                return self.update(Message::PrevImage);
            }
            Key::Named(Named::Backspace | Named::Delete)
                if self.mode != WorkspaceMode::Viewer =>
            {
                return self.update(Message::CanvasDeleteSelected);
            }
            Key::Named(Named::F1) => {
                return self.update(Message::OpenSettingsModal(SettingsTab::Shortcuts));
            }
            Key::Named(Named::F11) => return self.update(Message::ToggleFullscreen),
            Key::Named(Named::Tab) => return self.switch_workspace_mode(self.mode.next_tab()),
            Key::Named(Named::Space) => {
                if self.mode == WorkspaceMode::Viewer {
                    if !self.viewer_space_held {
                        self.viewer_space_held = true;
                        // В режиме «Просмотр» Пробел управляет слайд-шоу (старт/пауза);
                        // если открыт одиночный анимированный GIF/WebP без ленты — ставит/снимает паузу анимации.
                        if !self.slideshow.active
                            && self.viewer_sources.len() <= 1
                            && self.canvas_workspace.items.len() < 2
                        {
                            if let Some(player) = &mut self.anim_player {
                                player.toggle_play();
                                return Task::none();
                            }
                        }
                        return self.toggle_slideshow_with_feedback();
                    }
                } else if !self.canvas_workspace.space_pan_held {
                    // На Холсте Пробел управляет «Рукой»: зажатие+ЛКМ — временная ладонь, короткое нажатие — переключение режима.
                    self.canvas_workspace.space_pan_held = true;
                    self.canvas_workspace.space_pan_dragged = false;
                }
                return Task::none();
            }
            Key::Named(Named::Enter) => {
                if self.mode == WorkspaceMode::Viewer && modifiers.shift() {
                    return self.update(Message::StageActiveViewerToCanvas);
                }
                if self.mode != WorkspaceMode::Viewer
                    && self.canvas_workspace.active_crop_id.is_some()
                {
                    self.canvas_workspace.toggle_crop_mode();
                    return Task::none();
                }
            }
            Key::Named(Named::Escape) => {
                if self.active_import_tracker.is_some() {
                    return self.update(Message::CancelActiveImport);
                } else if self.active_project_tracker.is_some() {
                    return self.update(Message::ProjectModal(ProjectModalAction::CancelSave));
                } else if self.active_stitch_tracker.is_some() {
                    return self.update(Message::ExportModal(
                        ExportModalAction::CancelStitchExport,
                    ));
                } else if self.active_batch_tracker.is_some() {
                    return self.update(Message::ExportModal(
                        ExportModalAction::CancelBatchExport,
                    ));
                } else if self.context_menu.is_some() {
                    self.context_menu = None;
                } else if self.menu_open {
                    self.menu_open = false;
                } else if self.mode != WorkspaceMode::Viewer
                    && self.canvas_workspace.toolbar_drag_spawn.is_some()
                {
                    self.canvas_workspace.toolbar_drag_spawn = None;
                } else if self.mode != WorkspaceMode::Viewer
                    && self.canvas_workspace.active_crop_id.is_some()
                {
                    self.canvas_workspace.active_crop_id = None;
                } else if self.mode != WorkspaceMode::Viewer
                    && self.canvas_workspace.hand_tool_active
                {
                    self.canvas_workspace.set_hand_mode(false);
                } else if self.mode == WorkspaceMode::Viewer && self.viewer_hand_pan {
                    self.viewer_hand_pan = false;
                } else if self.slideshow.active {
                    self.slideshow.stop();
                } else if self.is_fullscreen && self.drawer_open {
                    self.drawer_open = false;
                } else if self.is_fullscreen {
                    return self.update(Message::ToggleFullscreen);
                } else if self.mode != WorkspaceMode::Viewer {
                    if self.canvas_workspace.active_tool != AnnotationTool::Select {
                        self.canvas_workspace.active_tool = AnnotationTool::Select;
                    } else if self.canvas_workspace.entered_group_id.is_some() {
                        self.canvas_workspace.exit_entered_group();
                    } else if !self.canvas_workspace.selected.is_empty()
                        || !self.canvas_workspace.selected_annotations.is_empty()
                    {
                        self.canvas_workspace.selected.clear();
                        self.canvas_workspace.selected_annotations.clear();
                    } else if self.canvas_workspace.annotations_panel_open {
                        self.canvas_workspace.set_annotations_panel_open(false);
                    }
                }
                return Task::none();
            }
            _ => {}
        }

        // 6. Одиночные инструментальные клавиши без Ctrl/Alt (на любой раскладке RU / EN!)
        if !modifiers.control() && !modifiers.alt() {
            if let Some(ch) = norm_key {
                return match ch {
                    'f' => {
                        if self.mode == WorkspaceMode::Viewer {
                            self.viewport.fit_to_window();
                            Task::none()
                        } else {
                            self.canvas_workspace.fit_all_or_selection(false);
                            self.schedule_canvas_lod_upgrades()
                        }
                    }
                    'z' if self.mode == WorkspaceMode::Viewer => {
                        self.viewport.set_actual_pixels();
                        Task::none()
                    }
                    'g' if self.mode != WorkspaceMode::Viewer => {
                        self.canvas_workspace.arrange(ArrangePreset::CompactGrid);
                        self.schedule_canvas_lod_upgrades()
                    }
                    'c' if self.mode != WorkspaceMode::Viewer => {
                        self.canvas_workspace.toggle_crop_mode();
                        self.schedule_canvas_lod_upgrades()
                    }
                    'r' if self.mode != WorkspaceMode::Viewer => {
                        let step = if modifiers.shift() { -90.0 } else { 90.0 };
                        self.canvas_workspace.rotate_selected_by(step);
                        self.schedule_canvas_lod_upgrades()
                    }
                    'h' => {
                        if modifiers.shift() && self.mode != WorkspaceMode::Viewer {
                            self.canvas_workspace.flip_selected_horizontal();
                            return self.schedule_canvas_lod_upgrades();
                        } else if self.mode == WorkspaceMode::Viewer {
                            self.viewer_hand_pan = !self.viewer_hand_pan;
                        } else {
                            self.canvas_workspace.toggle_hand_mode();
                        }
                        Task::none()
                    }
                    'v' if self.mode == WorkspaceMode::Viewer => {
                        self.viewer_hand_pan = false;
                        Task::none()
                    }
                    'v' if self.mode == WorkspaceMode::Canvas => {
                        if self.canvas_workspace.hand_tool_active {
                            self.canvas_workspace.set_hand_mode(false);
                        } else if self.canvas_workspace.active_tool != AnnotationTool::Select {
                            self.canvas_workspace.apply_annotation_bar_action(
                                AnnotationBarAction::SelectTool(AnnotationTool::Select),
                            );
                        } else {
                            self.canvas_workspace.flip_selected_vertical();
                            return self.schedule_canvas_lod_upgrades();
                        }
                        Task::none()
                    }
                    'n' if self.mode == WorkspaceMode::Canvas => {
                        self.canvas_workspace.annotations_panel_open = true;
                        self.canvas_workspace.apply_annotation_bar_action(
                            AnnotationBarAction::SelectTool(AnnotationTool::StickyNote),
                        );
                        Task::none()
                    }
                    't' if self.mode == WorkspaceMode::Canvas => {
                        self.canvas_workspace.annotations_panel_open = true;
                        self.canvas_workspace.apply_annotation_bar_action(
                            AnnotationBarAction::SelectTool(AnnotationTool::PlainText),
                        );
                        Task::none()
                    }
                    'a' if self.mode == WorkspaceMode::Canvas => {
                        self.canvas_workspace.annotations_panel_open = true;
                        self.canvas_workspace.apply_annotation_bar_action(
                            AnnotationBarAction::SelectTool(AnnotationTool::SmartArrow),
                        );
                        Task::none()
                    }
                    's' if self.mode == WorkspaceMode::Canvas => {
                        self.canvas_workspace.annotations_panel_open = true;
                        self.canvas_workspace.apply_annotation_bar_action(
                            AnnotationBarAction::SelectTool(AnnotationTool::Shape(
                                ShapeKind::Rectangle,
                            )),
                        );
                        Task::none()
                    }
                    'p' if self.mode == WorkspaceMode::Canvas => {
                        self.canvas_workspace.annotations_panel_open = true;
                        self.canvas_workspace.apply_annotation_bar_action(
                            AnnotationBarAction::SelectTool(AnnotationTool::FreehandPen),
                        );
                        Task::none()
                    }
                    'e' if self.mode == WorkspaceMode::Canvas => {
                        self.canvas_workspace.annotations_panel_open = true;
                        self.canvas_workspace.apply_annotation_bar_action(
                            AnnotationBarAction::SelectTool(AnnotationTool::Eraser),
                        );
                        Task::none()
                    }
                    'm' if self.mode != WorkspaceMode::Viewer => {
                        self.canvas_workspace.toggle_magnetic_snap();
                        Task::none()
                    }
                    '0' if self.mode != WorkspaceMode::Viewer => {
                        self.canvas_workspace.reset_selected_transforms();
                        self.schedule_canvas_lod_upgrades()
                    }
                    ']' if self.mode != WorkspaceMode::Viewer => {
                        self.update(Message::CanvasBringToFront)
                    }
                    '[' if self.mode != WorkspaceMode::Viewer => {
                        self.update(Message::CanvasSendToBack)
                    }
                    'i' => self.update(Message::ToggleSideDrawer),
                    '1' => self.switch_workspace_mode(WorkspaceMode::Viewer),
                    '2' => self.switch_workspace_mode(WorkspaceMode::Canvas),
                    _ => Task::none(),
                };
            }
        }

        Task::none()
    }

    fn view_top_bar(&self, is_light: bool) -> Element<'_, Message> {
        let menu_tone = if self.menu_open {
            IconTone::OnAccentWhite
        } else {
            IconTone::AdaptivePrimary
        };
        let menu_tip = if self.menu_open {
            "Закрыть меню (Esc)"
        } else {
            "Главное меню (F1 — справка по клавишам)"
        };
        let menu_btn = hotkey_tooltip(
            button(icon_only(UiIcon::Menu, 16, menu_tone, is_light))
                .padding([6, 9])
                .style(dock_button(self.menu_open))
                .on_press(Message::ToggleMenu),
            menu_tip,
            tooltip::Position::Bottom,
        );

        let center_info: Element<'_, Message> = if self.mode == WorkspaceMode::Viewer {
            if let Some(media) = &self.active_media {
                let name = media.source.display_name();
                let (w, h) = media.content.dimensions();
                let counter_str = if !self.viewer_sources.is_empty() {
                    format!("{} / {}", self.current_index + 1, self.viewer_sources.len())
                } else {
                    "1 / 1".to_string()
                };

                let mut info_row = row![
                    text(name).size(13).style(crate::ui::theme::primary_text),
                    text(format!("{}×{}", w, h))
                        .size(12)
                        .style(crate::ui::theme::muted_text),
                    text(format!("{}%", self.viewport.zoom_percent()))
                        .size(12)
                        .style(crate::ui::theme::muted_text),
                    text(counter_str)
                        .size(12)
                        .style(crate::ui::theme::primary_text),
                ]
                .spacing(12)
                .align_y(Alignment::Center);

                if self.viewer_feed == ViewerFeedKind::CanvasLive {
                    info_row = info_row.push(
                        container(text("Холст").size(11))
                            .padding([2, 7])
                            .style(accent_badge_container),
                    );
                } else if let Some(src_badge) = media.source.source_badge() {
                    info_row = info_row.push(
                        container(text(src_badge).size(11))
                            .padding([2, 7])
                            .style(accent_badge_container),
                    );
                } else if self.synced_with_explorer {
                    info_row = info_row.push(
                        container(text("Проводник").size(11))
                            .padding([2, 7])
                            .style(accent_badge_container),
                    );
                }

                if let Some(ref banner) = self.viewer_status_banner {
                    info_row = info_row.push(
                        container(text(banner.as_str()).size(11))
                            .padding([2, 8])
                            .style(accent_badge_container),
                    );
                }

                info_row.into()
            } else if self.is_loading {
                text("Загрузка источника...")
                    .size(13)
                    .style(crate::ui::theme::muted_text)
                    .into()
            } else {
                text("RefLoupe — перетащите фото, папку с подпапками, сцену .pur или архив")
                    .size(13)
                    .style(crate::ui::theme::muted_text)
                    .into()
            }
        } else {
            let total = self.canvas_workspace.total_object_count();
            let sel = self.canvas_workspace.total_selected_count();
            let zoom_pct = self.canvas_workspace.camera.zoom_percent();

            let mut info_row = row![
                text(format!("Объектов: {}", total))
                    .size(13)
                    .style(crate::ui::theme::primary_text),
                text(format!("Выделено: {}", sel))
                    .size(12)
                    .style(crate::ui::theme::muted_text),
                text(format!("Масштаб: {}%", zoom_pct))
                    .size(12)
                    .style(crate::ui::theme::muted_text),
            ]
            .spacing(12)
            .align_y(Alignment::Center);

            if let Some((loaded_prev, total_prev)) = self.canvas_workspace.placeholder_lod_progress()
            {
                info_row = info_row.push(
                    container(text(format!("Превью: {} / {}", loaded_prev, total_prev)).size(11))
                        .padding([2, 8])
                        .style(accent_badge_container),
                );
            } else if let Some(ref note) = self.canvas_workspace.last_status {
                info_row = info_row.push(
                    container(text(note.as_str()).size(11))
                        .padding([2, 8])
                        .style(accent_badge_container),
                );
            }

            info_row.into()
        };

        let drag_zone = container(center_info)
            .width(Length::Fill)
            .align_x(Horizontal::Center);

        let mut right_controls = row![].spacing(4).align_y(Alignment::Center);

        if self.mode != WorkspaceMode::Viewer {
            let can_undo = self.canvas_workspace.history.can_undo();
            let undo_tone = if can_undo {
                IconTone::AdaptivePrimary
            } else {
                IconTone::AdaptiveMuted
            };
            let mut undo_btn = button(icon_only(UiIcon::Undo, 15, undo_tone, is_light))
                .padding([5, 8])
                .style(dock_button(false));
            if can_undo {
                undo_btn = undo_btn.on_press(Message::CanvasUndo);
            }
            right_controls = right_controls.push(hotkey_tooltip(
                undo_btn,
                "Отменить действие (Ctrl+Z)",
                tooltip::Position::Bottom,
            ));

            let can_redo = self.canvas_workspace.history.can_redo();
            let redo_tone = if can_redo {
                IconTone::AdaptivePrimary
            } else {
                IconTone::AdaptiveMuted
            };
            let mut redo_btn = button(icon_only(UiIcon::Redo, 15, redo_tone, is_light))
                .padding([5, 8])
                .style(dock_button(false));
            if can_redo {
                redo_btn = redo_btn.on_press(Message::CanvasRedo);
            }
            right_controls = right_controls.push(hotkey_tooltip(
                redo_btn,
                "Повторить действие (Ctrl+Y)",
                tooltip::Position::Bottom,
            ));
        }

        let drawer_tone = if self.drawer_open {
            IconTone::OnAccentWhite
        } else {
            IconTone::AdaptivePrimary
        };
        let drawer_btn = hotkey_tooltip(
            button(icon_with_text(
                UiIcon::Sliders,
                "Метаданные",
                13,
                12,
                drawer_tone,
                is_light,
            ))
            .padding([5, 10])
            .style(dock_button(self.drawer_open))
            .on_press(Message::ToggleSideDrawer),
            "Файл и метаданные EXIF / XMP (I)",
            tooltip::Position::Bottom,
        );

        right_controls = right_controls.push(drawer_btn);

        let bar_row = row![menu_btn, drag_zone, right_controls]
            .spacing(10)
            .align_y(Alignment::Center);

        container(bar_row)
            .width(Length::Fill)
            .height(Length::Fixed(40.0))
            .padding([4, 10])
            .style(top_bar_container)
            .into()
    }

    fn view_viewer_body(&self) -> Element<'_, Message> {
        if let Some(media) = &self.active_media {
            let (w, h) = media.content.dimensions();
            let active_handle = match (&media.content, &self.anim_player) {
                (_, Some(player)) => player.current_handle(),
                (DecodedContent::Static { handle, .. }, _) => handle,
                (DecodedContent::Animated(seq), None) => &seq.frames[0].handle,
            };

            return GpuImageQuad::view(
                active_handle,
                Vec2::new(w as f32, h as f32),
                &self.viewport,
                self.is_viewer_hand_active(),
                Message::ViewerQuad,
            );
        }

        let prompt_text = if let Some(err) = &self.loading_error {
            err.as_str()
        } else if self.is_loading {
            "Декодирование кадра..."
        } else {
            "Перетащите фото, RAW, папку с подпапками или архив (ZIP, 7z, RAR, TAR)"
        };

        let empty_card = container(
            column![
                text(prompt_text)
                    .size(16)
                    .style(crate::ui::theme::primary_text),
                text("Ctrl+O — открыть фото/архив/сцену · Стрелки Влево/Вправо — листать · Shift+Enter — на Холст · Tab — сменить режим")
                    .size(12)
                    .style(crate::ui::theme::muted_text),
                row![
                    hotkey_tooltip(
                        button(text("Открыть фото / архив / .pur").size(13))
                            .padding([8, 16])
                            .style(dock_button(true))
                            .on_press(Message::OpenViewerFileOrArchiveDialog),
                        "Открыть файл, архив или сцену (Ctrl+O)",
                        tooltip::Position::Bottom,
                    ),
                    hotkey_tooltip(
                        button(text("Открыть папку").size(13))
                            .padding([8, 16])
                            .style(dock_button(false))
                            .on_press(Message::OpenFolderDialog),
                        "Загрузить папку с подпапками",
                        tooltip::Position::Bottom,
                    ),
                ]
                .spacing(10),
            ]
            .spacing(14)
            .align_x(Alignment::Center),
        )
        .padding(28)
        .style(floating_pill_container);

        container(empty_card)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Horizontal::Center)
            .align_y(Vertical::Center)
            .into()
    }

    fn view_dropdown_menu(&self, is_light: bool) -> Element<'_, Message> {
        let menu_check_row = |checked: bool, label: &'static str| -> Element<'_, Message> {
            if checked {
                icon_with_text(
                    UiIcon::Check,
                    label,
                    14,
                    13,
                    IconTone::AdaptivePrimary,
                    is_light,
                )
            } else {
                text(label).size(13).into()
            }
        };

        let interval_row = row![
            text("Интервал шоу:")
                .size(12)
                .style(crate::ui::theme::muted_text),
            horizontal_space(),
            button(text("3с").size(12))
                .padding([3, 8])
                .style(dock_button(self.slideshow.interval_secs == 3))
                .on_press(Message::SetSlideshowInterval(3)),
            button(text("5с").size(12))
                .padding([3, 8])
                .style(dock_button(self.slideshow.interval_secs == 5))
                .on_press(Message::SetSlideshowInterval(5)),
            button(text("10с").size(12))
                .padding([3, 8])
                .style(dock_button(self.slideshow.interval_secs == 10))
                .on_press(Message::SetSlideshowInterval(10)),
        ]
        .spacing(4)
        .align_y(Alignment::Center);

        let mut menu_col = column![
            button(text("Открыть... (Ctrl+O)").size(13))
                .width(Length::Fill)
                .padding([7, 10])
                .style(menu_item_button)
                .on_press(Message::OpenViewerFileOrArchiveDialog),
            button(text("Открыть папку...").size(13))
                .width(Length::Fill)
                .padding([7, 10])
                .style(menu_item_button)
                .on_press(Message::OpenFolderDialog),
            button(text("Архив в Просмотре...").size(13))
                .width(Length::Fill)
                .padding([7, 10])
                .style(menu_item_button)
                .on_press(Message::OpenArchiveInViewerDialog),
            button(text("Открыть сцену .rfb / .pur...").size(13))
                .width(Length::Fill)
                .padding([7, 10])
                .style(menu_item_button)
                .on_press(Message::OpenProjectDialog),
            button(text("Добавить сцену на холст...").size(13))
                .width(Length::Fill)
                .padding([7, 10])
                .style(menu_item_button)
                .on_press(Message::AppendProjectDialog),
            button(text("Сохранить сцену (Ctrl+S)").size(13))
                .width(Length::Fill)
                .padding([7, 10])
                .style(menu_item_button)
                .on_press(Message::OpenProjectSaveModal),
        ]
        .spacing(3);

        if self.recovery_available {
            menu_col = menu_col.push(
                button(icon_with_text(
                    UiIcon::Restore,
                    "Восстановить черновик",
                    15,
                    13,
                    IconTone::OnAccentWhite,
                    is_light,
                ))
                .width(Length::Fill)
                .padding([7, 10])
                .style(dock_button(true))
                .on_press(Message::RestoreRecoveryDraft),
            );
        }

        menu_col = menu_col
            .push(
                button(text("Копировать (Ctrl+C)").size(13))
                    .width(Length::Fill)
                    .padding([7, 10])
                    .style(menu_item_button)
                    .on_press(Message::CopySelectedToClipboard),
            )
            .push(
                button(text("Вставить (Ctrl+V)").size(13))
                    .width(Length::Fill)
                    .padding([7, 10])
                    .style(menu_item_button)
                    .on_press(Message::PasteFromClipboard),
            )
            .push(
                button(text("Экспорт и конвертация (Ctrl+E)").size(13))
                    .width(Length::Fill)
                    .padding([7, 10])
                    .style(menu_item_button)
                    .on_press(Message::OpenExportModalTab(
                        ExportModalTab::StitchSingleFile,
                    )),
            )
            .push(
                button(text("Склейка в буфер (Ctrl+Shift+C)").size(13))
                    .width(Length::Fill)
                    .padding([7, 10])
                    .style(menu_item_button)
                    .on_press(Message::QuickCopyStitchToClipboard),
            )
            .push(
                button(menu_check_row(self.is_fullscreen, "Полный экран (F11)"))
                    .width(Length::Fill)
                    .padding([7, 10])
                    .style(menu_item_button)
                    .on_press(Message::ToggleFullscreen),
            )
            .push(
                button(menu_check_row(
                    self.slideshow.shuffle,
                    if self.slideshow.shuffle {
                        "Слайд-шоу: случайно"
                    } else {
                        "Слайд-шоу: по порядку"
                    },
                ))
                .width(Length::Fill)
                .padding([7, 10])
                .style(menu_item_button)
                .on_press(Message::ToggleSlideshowShuffle),
            )
            .push(container(interval_row).padding([4, 10]))
            .push(
                button(text("Настройки (Ctrl+,)").size(13))
                    .width(Length::Fill)
                    .padding([7, 10])
                    .style(menu_item_button)
                    .on_press(Message::OpenSettingsModal(SettingsTab::Preferences)),
            )
            .push(
                button(text("Клавиши (F1)").size(13))
                    .width(Length::Fill)
                    .padding([7, 10])
                    .style(menu_item_button)
                    .on_press(Message::OpenSettingsModal(SettingsTab::Shortcuts)),
            );

        let menu_card = container(menu_col)
            .width(Length::Fixed(272.0))
            .padding(8)
            .style(floating_pill_container);

        mouse_area(
            container(menu_card)
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Horizontal::Left)
                .align_y(Vertical::Top)
                .padding(Padding {
                    top: 44.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: 10.0,
                }),
        )
        .on_press(Message::CloseMenu)
        .into()
    }
}

fn handle_global_event(
    event: Event,
    status: event::Status,
    _window_id: window::Id,
) -> Option<Message> {
    match event {
        Event::Window(window::Event::CloseRequested) => Some(Message::WindowCloseRequested),
        Event::Window(window::Event::FileDropped(path)) => Some(Message::FileDropped(path)),
        Event::Window(window::Event::Resized(size)) => Some(Message::WindowResized(size)),
        Event::Window(window::Event::Unfocused) => Some(Message::WindowUnfocused),
        Event::Mouse(mouse::Event::CursorMoved { position }) => {
            Some(Message::GlobalCursorMoved(position))
        }
        Event::Mouse(mouse::Event::WheelScrolled { delta }) => Some(Message::GlobalWheelScrolled {
            delta,
            captured_by_widget: status == event::Status::Captured,
        }),
        Event::Keyboard(keyboard::Event::ModifiersChanged(mods)) => {
            Some(Message::ModifiersChanged(mods))
        }
        Event::Keyboard(keyboard::Event::KeyPressed {
            key,
            modified_key,
            physical_key,
            modifiers,
            text,
            ..
        }) => {
            let resolved_text = text.map(|s| s.to_string()).or_else(|| {
                if !modifiers.control() && !modifiers.alt() {
                    if let Key::Character(ref ch) = modified_key {
                        return Some(ch.to_string());
                    }
                }
                None
            });
            Some(Message::KeyPressed {
                key,
                physical: physical_key,
                modifiers,
                text: resolved_text,
                captured_by_widget: status == event::Status::Captured,
            })
        }
        Event::Keyboard(keyboard::Event::KeyReleased { key, modifiers, .. }) => {
            Some(Message::KeyReleased { key, modifiers })
        }
        _ => None,
    }
}

/// Проверяет, находится ли курсор в рабочей зоне холста/просмотра (а не над шапкой или открытой шторкой метаданных).
fn is_cursor_in_wheel_workspace(
    cursor_win: Point,
    window_size: Size,
    top_bar_px: f32,
    drawer_open: bool,
) -> bool {
    if cursor_win.x < 0.0
        || cursor_win.y < top_bar_px
        || cursor_win.x > window_size.width
        || cursor_win.y > window_size.height
    {
        return false;
    }
    if drawer_open && cursor_win.x >= (window_size.width - 360.0).max(0.0) {
        return false;
    }
    true
}

#[cfg(test)]
mod global_wheel_tests {
    use super::*;

    #[test]
    fn test_global_wheel_workspace_zone_guards_top_bar_and_drawer() {
        let win = Size::new(1280.0, 800.0);

        // В обычном режиме шапка (y < 40) блокирует зум холста
        assert!(!is_cursor_in_wheel_workspace(Point::new(500.0, 20.0), win, 40.0, false));
        // В полном экране (F11, top_bar_px = 0) верхний край окна доступен для зума
        assert!(is_cursor_in_wheel_workspace(Point::new(500.0, 20.0), win, 0.0, false));
        // В центре холста — всегда разрешено
        assert!(is_cursor_in_wheel_workspace(Point::new(640.0, 400.0), win, 40.0, false));
        // При открытой правой шторке метаданных её зона (~360 px справа) пропускает прокрутку в список EXIF
        assert!(!is_cursor_in_wheel_workspace(Point::new(1100.0, 400.0), win, 40.0, true));
        assert!(is_cursor_in_wheel_workspace(Point::new(700.0, 400.0), win, 40.0, true));
    }
}
