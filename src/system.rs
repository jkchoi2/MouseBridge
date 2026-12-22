// Things about this PC around the program: one copy at a time, display scaling, other
// programs that fight for the mouse, and the Windows firewall.

#[cfg(windows)]
mod imp {
    use crate::core;
    use crate::lang::t;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    use windows_sys::Win32::System::Threading::{CreateMutexW, GetCurrentProcessId, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Real pixels everywhere. Must run before anything asks for a size or position, or
    /// the hooks and the cursor would use different coordinates on scaled screens.
    pub fn use_real_pixels() {
        use windows_sys::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }

    fn mark() -> Vec<u16> {
        wide(if cfg!(feature = "testmode") { "Local\\MouseBridge.Test" } else { "Local\\MouseBridge.OneCopy" })
    }

    /// Is a copy running, with whatever rights?
    #[cfg_attr(feature = "testmode", allow(dead_code))]
    pub fn another_copy() -> bool {
        unsafe {
            let h = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, mark().as_ptr());
            if h.is_null() {
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            CloseHandle(h);
            true
        }
    }

    /// False when another copy already runs. (Two copies would take the link and the
    /// mouse from each other.) The mark lives as long as this process.
    pub fn only_copy() -> bool {
        unsafe {
            CreateMutexW(std::ptr::null(), 0, mark().as_ptr());
            // "Access denied": the other copy runs as administrator.
            !matches!(GetLastError(), ERROR_ALREADY_EXISTS | ERROR_ACCESS_DENIED)
        }
    }

    fn running() -> Vec<(u32, String)> {
        let mut v = Vec::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return v;
            }
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut more = Process32FirstW(snap, &mut e);
            while more != 0 {
                let n = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
                v.push((e.th32ProcessID, String::from_utf16_lossy(&e.szExeFile[..n]).to_lowercase()));
                more = Process32NextW(snap, &mut e);
            }
            CloseHandle(snap);
        }
        v
    }

    fn look(me: u32) {
        let c = core::core();
        let all = running();
        let original = all.iter().any(|(_, n)| n == "mousewithoutborders.exe" || n == "powertoys.mousewithoutborders.exe");
        // Earlier versions had this file name and don't know the "one copy" mark.
        let old = all.iter().any(|(id, n)| *id != me && n == "mouse_bridge.exe");
        if original && !c.original_running.swap(original, Ordering::SeqCst) {
            core::log(t("Mouse without Borders is running", "원본 Mouse without Borders가 실행 중입니다"));
        }
        c.original_running.store(original, Ordering::SeqCst);
        c.old_copy_running.store(old, Ordering::SeqCst);
    }

    fn note_admin_front() {
        let c = core::core();
        let s = c.settings();
        // Only matters on a PC whose mouse goes to others.
        if s.order().len() > 1 && s.may_steer(&core::this_machine_name()) && !c.admin_front.swap(true, Ordering::SeqCst) {
            core::log(t(
                "The program in front runs as administrator, so the mouse can't leave this PC. See the message in the window",
                "앞에 있는 프로그램이 관리자 권한이라 마우스가 다른 PC로 넘어갈 수 없습니다. 창의 안내를 보세요",
            ));
        }
    }

    pub fn watch_rivals() {
        std::thread::spawn(|| loop {
            look(unsafe { GetCurrentProcessId() });
            // In front twice in a row: not just a passing window.
            let mut higher = 0;
            for _ in 0..10 {
                std::thread::sleep(Duration::from_secs(1));
                higher = if crate::admin::front_is_higher() { higher + 1 } else { 0 };
                if higher == 2 {
                    note_admin_front();
                }
            }
        });
    }

    /// Threads that carry the mouse run before ordinary work, so a busy PC can't make the
    /// cursor stutter. (The hooks themselves run at the highest level.)
    pub fn raise_priority() {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        }
    }

    /// Let other PCs on the local network in (Windows asks for permission first).
    pub fn allow_firewall() -> bool {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;
        let Ok(exe) = std::env::current_exe() else { return false };
        let args = format!(
            "/c \"netsh advfirewall firewall delete rule name=\"MouseBridge\" & netsh advfirewall firewall add rule name=\"MouseBridge\" dir=in action=allow program=\"{}\" remoteip=localsubnet enable=yes\"",
            exe.display()
        );
        let r = unsafe {
            ShellExecuteW(std::ptr::null_mut(), wide("runas").as_ptr(), wide("cmd.exe").as_ptr(), wide(&args).as_ptr(), std::ptr::null(), SW_HIDE)
        };
        r as isize > 32
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn raise_priority() {}
    pub fn use_real_pixels() {}
    pub fn only_copy() -> bool {
        true
    }
    pub fn watch_rivals() {}
    pub fn allow_firewall() -> bool {
        false
    }
}

pub use imp::*;
