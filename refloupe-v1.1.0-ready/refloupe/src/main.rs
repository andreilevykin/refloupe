#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod canvas;
mod io;
mod platform;
mod ui;
mod viewer;

use std::path::PathBuf;

use app::RefLoupeApp;
use iced::{window, Size};

fn main() -> iced::Result {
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
