#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod canvas;
mod io;
mod platform;
mod ui;
mod viewer;

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use app::RefLoupeApp;
use iced::{window, Size};

fn resolve_crash_log_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("refloupe_crash.log"));
        }
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let app_dir = PathBuf::from(local_app_data).join("RefLoupe");
        let _ = std::fs::create_dir_all(&app_dir);
        out.push(app_dir.join("refloupe_crash.log"));
    }
    out.push(std::env::temp_dir().join("refloupe_crash.log"));
    out
}

fn install_crash_logger() {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let thread_name = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };

        let report = format!(
            "=== RefLoupe v{} CRASH (unix={}) ===\nthread: {}\nlocation: {}\nmessage: {}\n\n",
            env!("CARGO_PKG_VERSION"),
            unix_secs,
            thread_name,
            location,
            payload
        );

        for candidate in resolve_crash_log_candidates() {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&candidate) {
                if f.write_all(report.as_bytes()).is_ok() {
                    let _ = f.flush();
                    break;
                }
            }
        }

        prev_hook(info);
    }));
}

fn main() -> iced::Result {
    install_crash_logger();
    io::source::cleanup_stale_pur2_temp_files();
    platform::clipboard_files::cleanup_stale_clipboard_temp_dirs();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("refloupe=info,warn")),
        )
        .init();

    let initial_target: Option<PathBuf> = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .filter(|p| p.exists());

    let app_icon = image::load_from_memory(include_bytes!("../assets/refloupe_64.png"))
        .ok()
        .map(|img| img.to_rgba8())
        .and_then(|rgba| {
            let (w, h) = rgba.dimensions();
            window::icon::from_rgba(rgba.into_raw(), w, h).ok()
        });

    iced::application(RefLoupeApp::title, RefLoupeApp::update, RefLoupeApp::view)
        .subscription(RefLoupeApp::subscription)
        .theme(RefLoupeApp::theme)
        .exit_on_close_request(false)
        .window(window::Settings {
            size: Size::new(1280.0, 800.0),
            min_size: Some(Size::new(720.0, 480.0)),
            icon: app_icon,
            ..Default::default()
        })
        .run_with(move || RefLoupeApp::new(initial_target.clone()))
}
