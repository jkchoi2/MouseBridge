// System tray icon, like the original: closing the window hides it to the tray, a click
// on the icon brings it back, and the icon's menu can quit the program.

pub const WINDOW_TITLE: &str = "Mouse Bridge Settings";

#[cfg(windows)]
mod imp {
    use super::WINDOW_TITLE;
    use crate::lang::t;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SetForegroundWindow, ShowWindow, SW_HIDE, SW_RESTORE, SW_SHOW,
    };

    fn window() -> windows_sys::Win32::Foundation::HWND {
        let title: Vec<u16> = WINDOW_TITLE.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) }
    }

    pub fn show_window() {
        let h = window();
        if !h.is_null() {
            unsafe {
                ShowWindow(h, SW_SHOW);
                ShowWindow(h, SW_RESTORE);
                SetForegroundWindow(h);
            }
        }
    }

    pub fn hide_window() -> bool {
        let h = window();
        if h.is_null() {
            return false;
        }
        unsafe {
            ShowWindow(h, SW_HIDE);
        }
        true
    }

    /// The same blue tile as the window's logo, drawn in code.
    fn icon() -> Option<Icon> {
        let n = 32u32;
        let mut rgba = vec![0u8; (n * n * 4) as usize];
        for y in 0..n {
            for x in 0..n {
                let i = ((y * n + x) * 4) as usize;
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                // Rounded square.
                let r = 7.0;
                let cx = fx.clamp(r, n as f32 - r);
                let cy = fy.clamp(r, n as f32 - r);
                let inside = (fx - cx).powi(2) + (fy - cy).powi(2) <= r * r;
                if !inside {
                    continue;
                }
                let mut c = [0x3d, 0x9b, 0xe9, 255];
                // Two white "mouse" outlines.
                for ox in [10.5f32, 21.5] {
                    let dx = (fx - ox) / 4.5;
                    let dy = (fy - 16.0) / 7.5;
                    let d = (dx * dx + dy * dy).sqrt();
                    if (0.78..=1.0).contains(&d) {
                        c = [255, 255, 255, 255];
                    }
                }
                if (14.0..=18.0).contains(&fx) && (15.0..=17.0).contains(&fy) {
                    c = [255, 255, 255, 255];
                }
                rgba[i..i + 4].copy_from_slice(&c);
            }
        }
        Icon::from_rgba(rgba, n, n).ok()
    }

    pub struct Tray {
        _icon: TrayIcon,
        open: MenuItem,
        quit: MenuItem,
    }

    impl Tray {
        /// The language was changed.
        pub fn relabel(&self) {
            self.open.set_text(t("Open settings", "설정 열기"));
            self.quit.set_text(t("Quit Mouse Bridge", "Mouse Bridge 끝내기"));
        }
    }

    pub fn create() -> Option<Tray> {
        let menu = Menu::new();
        let open = MenuItem::new(t("Open settings", "설정 열기"), true, None);
        let quit = MenuItem::new(t("Quit Mouse Bridge", "Mouse Bridge 끝내기"), true, None);
        menu.append(&open).ok()?;
        menu.append(&quit).ok()?;
        let (open_id, quit_id) = (open.id().clone(), quit.id().clone());
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
            if e.id == open_id {
                show_window();
            } else if e.id == quit_id {
                crate::cursor::restore();
                std::process::exit(0);
            }
        })));
        TrayIconEvent::set_event_handler(Some(|e: TrayIconEvent| match e {
            TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
            | TrayIconEvent::DoubleClick { .. } => show_window(),
            _ => {}
        }));
        let mut b = TrayIconBuilder::new()
            .with_tooltip("Mouse Bridge")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false);
        if let Some(i) = icon() {
            b = b.with_icon(i);
        }
        let icon = b.build().ok()?;
        Some(Tray { _icon: icon, open, quit })
    }
}

/// Start with Windows: this program in the user's own "Run" list, started into the tray.
#[cfg(windows)]
pub fn set_autostart(on: bool) {
    if cfg!(feature = "testmode") {
        return;
    }
    use windows_sys::Win32::System::Registry::{RegDeleteKeyValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ};
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let key = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let name = wide("MouseBridge");
    unsafe {
        if on {
            let Ok(exe) = std::env::current_exe() else { return };
            let cmd = wide(&format!("\"{}\" --tray", exe.display()));
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                cmd.as_ptr() as *const _,
                (cmd.len() * 2) as u32,
            );
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr());
        }
    }
}

#[cfg(not(windows))]
pub fn set_autostart(_on: bool) {}

#[cfg(not(windows))]
mod imp {
    pub struct Tray;
    impl Tray {
        pub fn relabel(&self) {}
    }
    pub fn create() -> Option<Tray> {
        None
    }
    pub fn show_window() {}
    pub fn hide_window() -> bool {
        false
    }
}

pub use imp::{create, hide_window, show_window, Tray};
