// No console window next to the program, in any build.
#![windows_subsystem = "windows"]

mod admin;
mod app;
mod clip;
mod core;
mod cursor;
mod files;
mod input;
mod lang;
mod net;
mod pairing;
mod proto;
mod secure;
mod system;
#[cfg(feature = "testmode")]
mod testmode;
mod tray;

use crate::lang::tr;
use eframe::egui;
use proto::Msg;

/// Messages from another PC go to the part that handles them.
pub fn dispatch(slot: usize, msg: Msg) {
    match msg {
        Msg::Clipboard { data, .. } => clip::on_remote(slot, data),
        Msg::Layout { order, stamp, control } => core::core().on_layout(slot, order, stamp, control),
        // File pieces must be written in order, so they are handled right here.
        m @ (Msg::FileRequest
        | Msg::Folder { .. }
        | Msg::FileBegin { .. }
        | Msg::FileData { .. }
        | Msg::FileEnd { .. }
        | Msg::FilesDone { .. }) => files::on_remote(slot, m),
        other => input::on_remote(slot, other),
    }
}

fn main() -> eframe::Result<()> {
    system::use_real_pixels();
    #[cfg(feature = "testmode")]
    if std::env::var_os("MB_HOME").is_some() {
        testmode::run();
        return Ok(());
    }
    let args: Vec<String> = std::env::args().collect();
    let screenshot = args
        .iter()
        .position(|a| a == "--screenshot")
        .and_then(|i| args.get(i + 1).cloned());

    // Started by Windows at sign-in: go straight to the tray, like the original.
    let start_hidden = args.iter().any(|a| a == "--tray") && screenshot.is_none();

    if screenshot.is_none() && admin::at_start(&args, start_hidden) {
        return Ok(());
    }

    if screenshot.is_none() && !system::only_copy() {
        // Already running (maybe hidden in the tray): bring that one up instead.
        if !start_hidden && !admin::ask_to_show() {
            tray::show_window();
        }
        return Ok(());
    }

    let settings = core::load_settings(screenshot.is_none());
    let autostart = settings.start_with_windows;
    lang::set(settings.language);
    core::init(settings, screenshot.is_some());
    if screenshot.is_none() {
        tray::set_autostart(autostart);
        admin::listen();
        cursor::reset_at_start();
        net::start();
        input::start();
        clip::start();
        files::start();
        system::watch_rivals();
    }
    core::log(tr!("Mouse Bridge {} started", "Mouse Bridge {} 시작", env!("MB_VERSION")));

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(tray::WINDOW_TITLE)
        .with_inner_size(core::load_window_size())
        .with_min_inner_size(core::MIN_WINDOW);
    if screenshot.is_some() {
        viewport = viewport.with_active(false);
        #[cfg(windows)]
        {
            viewport = viewport.with_window_level(egui::WindowLevel::AlwaysOnBottom);
        }
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(
        "Mouse Bridge",
        options,
        Box::new(move |cc| Ok(Box::new(app::BridgeApp::new(cc, screenshot, start_hidden)))),
    )
}
