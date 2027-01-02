#![allow(dead_code)]

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::io::dedup::DedupMode;
use crate::io::project_rfb::ProjectStorageMode;

/// Тема оформления интерфейса `RefLoupe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AppThemeMode {
    #[default]
    Dark,
    NeutralGray,
    Light,
}

impl AppThemeMode {
    pub const ALL: [AppThemeMode; 3] = [
        AppThemeMode::Dark,
        AppThemeMode::NeutralGray,
        AppThemeMode::Light,
    ];

    pub fn label_ru(self) -> &'static str {
        match self {
            AppThemeMode::Dark => "Тёмная",
            AppThemeMode::NeutralGray => "Студия 50%",
            AppThemeMode::Light => "Светлая",
        }
    }
}

/// Действие по двойному клику левой кнопкой мыши в Просмотрщике.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DoubleClickBehavior {
    #[default]
    ToggleFitOrActual,
    ToggleFullscreen,
}

impl DoubleClickBehavior {
    pub fn label_ru(self) -> &'static str {
        match self {
            DoubleClickBehavior::ToggleFitOrActual => "Масштаб 1:1 / Вписать",
            DoubleClickBehavior::ToggleFullscreen => "Полный экран",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            DoubleClickBehavior::ToggleFitOrActual => DoubleClickBehavior::ToggleFullscreen,
            DoubleClickBehavior::ToggleFullscreen => DoubleClickBehavior::ToggleFitOrActual,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SavedDedupSetting {
    Off,
    ExactOnly,
    ExactAndVisual,
}

impl From<DedupMode> for SavedDedupSetting {
    fn from(value: DedupMode) -> Self {
        match value {
            DedupMode::Off => SavedDedupSetting::Off,
            DedupMode::ExactOnly => SavedDedupSetting::ExactOnly,
            DedupMode::ExactAndVisual => SavedDedupSetting::ExactAndVisual,
        }
    }
}

impl From<SavedDedupSetting> for DedupMode {
    fn from(value: SavedDedupSetting) -> Self {
        match value {
            SavedDedupSetting::Off => DedupMode::Off,
            SavedDedupSetting::ExactOnly => DedupMode::ExactOnly,
            SavedDedupSetting::ExactAndVisual => DedupMode::ExactAndVisual,
        }
    }
}

/// Пользовательские настройки приложения (`%APPDATA%\RefLoupe\settings.json` или портативный `settings.json` рядом с `.exe`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub theme_mode: AppThemeMode,
    pub ram_cache_limit_mb: u32,
    pub import_pause_threshold_gb: u32,
    pub default_storage_mode: ProjectStorageMode,
    pub default_dedup: SavedDedupSetting,
    pub double_click_behavior: DoubleClickBehavior,
    pub slideshow_interval_secs: u64,
    pub confirm_unsaved_close: bool,
    pub github_update_repo: String,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme_mode: AppThemeMode::Dark,
            ram_cache_limit_mb: 2048,
            import_pause_threshold_gb: 8,
            default_storage_mode: ProjectStorageMode::EmbedAll,
            default_dedup: SavedDedupSetting::ExactOnly,
            double_click_behavior: DoubleClickBehavior::ToggleFitOrActual,
            slideshow_interval_secs: 5,
            confirm_unsaved_close: true,
            github_update_repo: String::new(),
        }
    }
}

impl AppSettings {
    pub fn default_dedup_mode(&self) -> DedupMode {
        self.default_dedup.into()
    }

    pub fn max_canvas_full_res_textures(&self) -> usize {
        ((self.ram_cache_limit_mb.clamp(512, 8192)) / 160).clamp(4, 48) as usize
    }

    /// Лимит одновременно удерживаемых в VRAM средних текстур `1024 px` (только для видимых карточек).
    pub fn max_canvas_preview_textures(&self) -> usize {
        ((self.ram_cache_limit_mb.clamp(512, 8192)) / 16).clamp(32, 256) as usize
    }

    pub fn viewer_retain_radius(&self) -> usize {
        ((self.ram_cache_limit_mb.clamp(512, 8192)) / 640).clamp(2, 10) as usize
    }

    /// Порог общего объёма пачки в байтах, свыше которого потоковый импорт ставится на паузу и спрашивает подтверждение (по умолчанию 8 ГБ).
    pub fn import_pause_threshold_bytes(&self) -> u64 {
        (self.import_pause_threshold_gb.clamp(1, 64) as u64) * 1024 * 1024 * 1024
    }
}

pub fn resolve_settings_path() -> PathBuf {
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            let portable_cfg = exe_dir.join("settings.json");
            if portable_cfg.is_file() {
                return portable_cfg;
            }
        }
    }

    let appdata = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir)
        .join("RefLoupe");
    let _ = std::fs::create_dir_all(&appdata);
    appdata.join("settings.json")
}

pub fn load_settings() -> AppSettings {
    let path = resolve_settings_path();
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<AppSettings>(&raw).ok())
        .map(sanitize_loaded_settings)
        .unwrap_or_default()
}

pub fn save_settings(settings: &AppSettings) -> anyhow::Result<()> {
    let path = resolve_settings_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let clean = sanitize_loaded_settings(settings.clone());
    let json = serde_json::to_string_pretty(&clean)?;
    crate::io::atomic_write::atomic_write_bytes(&path, json.as_bytes())?;
    Ok(())
}

fn sanitize_loaded_settings(mut s: AppSettings) -> AppSettings {
    s.ram_cache_limit_mb = s.ram_cache_limit_mb.clamp(512, 8192);
    s.import_pause_threshold_gb = s.import_pause_threshold_gb.clamp(1, 64);
    s.slideshow_interval_secs = s.slideshow_interval_secs.clamp(1, 120);
    if s.github_update_repo.trim() == "refloupe/refloupe" {
        s.github_update_repo.clear();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_settings_json_roundtrip_and_legacy_compat() {
        let mut s = AppSettings::default();
        s.theme_mode = AppThemeMode::Light;
        s.ram_cache_limit_mb = 4096;
        let json = serde_json::to_string(&s).unwrap();
        let parsed: AppSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.theme_mode, AppThemeMode::Light);
        assert!(parsed.github_update_repo.is_empty());
        assert!(parsed.max_canvas_full_res_textures() >= 20);
        assert!(parsed.viewer_retain_radius() >= 5);

        // Старый settings.json с удалённым полем `canvas_input_mode` должен читаться без сброса настроек
        let legacy_json = r#"{"theme_mode":"NeutralGray","canvas_input_mode":"TouchpadFigJam","ram_cache_limit_mb":3072}"#;
        let legacy: AppSettings = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.theme_mode, AppThemeMode::NeutralGray);
        assert_eq!(legacy.ram_cache_limit_mb, 3072);
    }
}
