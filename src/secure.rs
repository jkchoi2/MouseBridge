// The lock screen and the sign-in screen.
//
// They live on Windows' secure desktop (WinSta0\Winlogon). No program in the person's
// session can put input there, not even one run as administrator, so another PC's mouse
// and keyboard stopped at a locked PC. Like the original's service, a Windows service
// (installed together with the administrator mode, see admin.rs) starts a small agent
// with system rights on that desktop of the active session. While the secure desktop
// takes the input, the program sends its input to the agent through a named pipe, and
// the agent puts it in.
//
// Both ends check each other: the agent only takes input from the installed program
// running as administrator, and the program only sends to an agent that runs as the
// system (otherwise any program could take the pipe's name first and read a password
// typed on the lock screen).

#[cfg(all(windows, not(feature = "testmode")))]
mod imp {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows_sys::Win32::Security::*;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
    use windows_sys::Win32::System::Pipes::*;
    use windows_sys::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId};
    use windows_sys::Win32::System::Services::*;
    use windows_sys::Win32::System::StationsAndDesktops::*;
    use windows_sys::Win32::System::Threading::*;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

    pub const SERVICE: &str = "MouseBridgeSvc";
    const MOUSE: u32 = 1;
    const KEY: u32 = 2;
    const WHERE: u32 = 3;
    const RECORD: usize = 20;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn pipe_name(session: u32) -> Vec<u16> {
        wide(&format!("\\\\.\\pipe\\MouseBridge.Secure.{session}"))
    }

    fn image_of(pid: u32) -> Option<PathBuf> {
        unsafe {
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if p.is_null() {
                return None;
            }
            let mut buf = [0u16; 1024];
            let mut n = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(p, 0, buf.as_mut_ptr(), &mut n) != 0;
            CloseHandle(p);
            ok.then(|| PathBuf::from(String::from_utf16_lossy(&buf[..n as usize])))
        }
    }

    fn runs_as_system(pid: u32) -> bool {
        unsafe {
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if p.is_null() {
                return false;
            }
            let mut token = std::ptr::null_mut();
            let mut yes = false;
            if OpenProcessToken(p, TOKEN_QUERY, &mut token) != 0 {
                let mut buf = vec![0u64; 32];
                let mut got = 0;
                if GetTokenInformation(token, TokenUser, buf.as_mut_ptr() as *mut _, 256, &mut got) != 0 {
                    yes = IsWellKnownSid((*(buf.as_ptr() as *const TOKEN_USER)).User.Sid, WinLocalSystemSid) != 0;
                }
                CloseHandle(token);
            }
            CloseHandle(p);
            yes
        }
    }

    fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    }

    // ---- in the program: is the secure desktop taking the input? ----

    static ELSEWHERE: AtomicBool = AtomicBool::new(false);
    static CHECKED: AtomicU64 = AtomicU64::new(0);

    fn now_ms() -> u64 {
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
    }

    /// True while the lock screen (or another secure desktop) takes the input.
    pub fn input_elsewhere() -> bool {
        let now = now_ms();
        let last = CHECKED.load(SeqCst);
        if last != 0 && now - last < 250 {
            return ELSEWHERE.load(SeqCst);
        }
        CHECKED.store(now, SeqCst);
        let elsewhere = unsafe {
            let d = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
            if d.is_null() {
                // The secure desktop can't even be opened from the person's session.
                true
            } else {
                let mut buf = [0u16; 64];
                let mut n = 0;
                let ok = GetUserObjectInformationW(d as HANDLE, UOI_NAME, buf.as_mut_ptr() as *mut _, (buf.len() * 2) as u32, &mut n) != 0;
                CloseDesktop(d);
                let name = String::from_utf16_lossy(&buf[..(n as usize / 2).saturating_sub(1).min(buf.len())]);
                ok && !name.eq_ignore_ascii_case("Default")
            }
        };
        ELSEWHERE.store(elsewhere, SeqCst);
        elsewhere
    }

    // ---- in the program: the agent's pipe ----

    static PIPE: Mutex<Option<File>> = Mutex::new(None);
    static LAST_TRY: AtomicU64 = AtomicU64::new(0);

    fn connect() -> Option<File> {
        let mut session = 0;
        unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) };
        let name = String::from_utf16_lossy(&pipe_name(session)[..pipe_name(session).len() - 1]);
        let f = std::fs::OpenOptions::new().read(true).write(true).open(name).ok()?;
        let mut pid = 0;
        if unsafe { GetNamedPipeServerProcessId(f.as_raw_handle() as HANDLE, &mut pid) } == 0 || !runs_as_system(pid) {
            return None;
        }
        Some(f)
    }

    fn exchange(rec: [i32; 5], reply: Option<&mut [u8; 8]>) -> bool {
        let mut g = PIPE.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            // A missing agent is asked again at most every 2 seconds.
            let now = now_ms();
            if now - LAST_TRY.load(SeqCst) < 2000 && LAST_TRY.load(SeqCst) != 0 {
                return false;
            }
            LAST_TRY.store(now, SeqCst);
            *g = connect();
        }
        let Some(f) = g.as_mut() else { return false };
        let bytes: Vec<u8> = rec.iter().flat_map(|v| v.to_le_bytes()).collect();
        let ok = f.write_all(&bytes).is_ok() && reply.is_none_or(|r| f.read_exact(r).is_ok());
        if !ok {
            *g = None;
        }
        ok
    }

    /// Put mouse input in through the agent. False = no agent.
    pub fn mouse(dx: i32, dy: i32, data: i32, flags: u32) -> bool {
        exchange([MOUSE as i32, dx, dy, data, flags as i32], None)
    }

    pub fn key(vk: u16, scan: u16, flags: u32) -> bool {
        exchange([KEY as i32, vk as i32, scan as i32, flags as i32, 0], None)
    }

    /// The cursor on the secure desktop, as the agent sees it.
    pub fn cursor() -> Option<(i32, i32)> {
        let mut r = [0u8; 8];
        exchange([WHERE as i32, 0, 0, 0, 0], Some(&mut r)).then(|| {
            (i32::from_le_bytes(r[..4].try_into().unwrap()), i32::from_le_bytes(r[4..].try_into().unwrap()))
        })
    }

    // ---- the agent (system rights, on the secure desktop) ----

    /// Follow the desktop that takes the input (the lock screen, or the normal one).
    fn follow_input_desktop() {
        unsafe {
            let d = OpenInputDesktop(0, 0, GENERIC_ALL);
            if !d.is_null() && SetThreadDesktop(d) == 0 {
                CloseDesktop(d);
            }
        }
    }

    fn agent_serve(f: &mut File) {
        let mut rec = [0u8; RECORD];
        let mut last_follow = Instant::now() - Duration::from_secs(1);
        while f.read_exact(&mut rec).is_ok() {
            let v = |i: usize| i32::from_le_bytes(rec[i * 4..i * 4 + 4].try_into().unwrap());
            if last_follow.elapsed() > Duration::from_millis(200) {
                follow_input_desktop();
                last_follow = Instant::now();
            }
            let mark = crate::input::INJECT_MARK;
            match v(0) as u32 {
                MOUSE => {
                    let input = INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: v(1), dy: v(2), mouseData: v(3) as u32, dwFlags: v(4) as u32, time: 0, dwExtraInfo: mark } },
                    };
                    unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
                }
                KEY => {
                    let input = INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: v(1) as u16, wScan: v(2) as u16, dwFlags: v(3) as u32, time: 0, dwExtraInfo: mark } },
                    };
                    unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
                }
                WHERE => {
                    let mut p = POINT { x: 0, y: 0 };
                    unsafe { GetCursorPos(&mut p) };
                    let out: Vec<u8> = [p.x, p.y].iter().flat_map(|v| v.to_le_bytes()).collect();
                    if f.write_all(&out).is_err() {
                        return;
                    }
                }
                _ => return,
            }
        }
    }

    pub fn agent_main() {
        let Ok(me) = std::env::current_exe() else { return };
        let mut session = 0;
        unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) };
        // Only the system and administrators whose rights are switched on (high level).
        let rights = wide("D:P(A;;GA;;;SY)(A;;GA;;;BA)S:(ML;;NWNRNX;;;HI)");
        loop {
            let pipe = unsafe {
                let mut sd = std::ptr::null_mut();
                if ConvertStringSecurityDescriptorToSecurityDescriptorW(rights.as_ptr(), 1, &mut sd, std::ptr::null_mut()) == 0 {
                    return;
                }
                let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
                let h = CreateNamedPipeW(
                    pipe_name(session).as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    4096,
                    4096,
                    0,
                    &sa,
                );
                LocalFree(sd as _);
                h
            };
            if pipe == INVALID_HANDLE_VALUE {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            let connected = unsafe { ConnectNamedPipe(pipe, std::ptr::null_mut()) != 0 || GetLastError() == ERROR_PIPE_CONNECTED };
            let mut f = unsafe { File::from_raw_handle(pipe as _) };
            if !connected {
                continue;
            }
            let mut pid = 0;
            let trusted = unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) } != 0 && image_of(pid).is_some_and(|p| same_file(&p, &me));
            if trusted {
                agent_serve(&mut f);
            }
            unsafe { DisconnectNamedPipe(pipe) };
        }
    }

    // ---- the service (system rights, session 0) ----

    static STATUS: AtomicU64 = AtomicU64::new(0);
    static STOP: AtomicBool = AtomicBool::new(false);
    static AGENT_SESSION: AtomicU32 = AtomicU32::new(u32::MAX);

    fn report(state: SERVICE_STATUS_CURRENT_STATE) {
        let h = STATUS.load(SeqCst) as SERVICE_STATUS_HANDLE;
        let st = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 },
            dwWin32ExitCode: 0,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: 3000,
        };
        unsafe { SetServiceStatus(h, &st) };
    }

    unsafe extern "system" fn control(code: u32, _: u32, _: *mut core::ffi::c_void, _: *mut core::ffi::c_void) -> u32 {
        if code == SERVICE_CONTROL_STOP || code == SERVICE_CONTROL_SHUTDOWN {
            STOP.store(true, SeqCst);
            report(SERVICE_STOP_PENDING);
        }
        NO_ERROR
    }

    /// Start the agent in a session, on its secure desktop, with this service's rights.
    fn start_agent(session: u32) -> Option<HANDLE> {
        let exe = std::env::current_exe().ok()?;
        unsafe {
            let mut mine = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY, &mut mine) == 0 {
                return None;
            }
            let mut token = std::ptr::null_mut();
            let dup = DuplicateTokenEx(mine, windows_sys::Win32::System::SystemServices::MAXIMUM_ALLOWED, std::ptr::null(), SecurityIdentification, TokenPrimary, &mut token) != 0;
            CloseHandle(mine);
            if !dup {
                return None;
            }
            let mut s = session;
            if SetTokenInformation(token, TokenSessionId, &mut s as *mut u32 as *mut _, 4) == 0 {
                CloseHandle(token);
                return None;
            }
            let mut desktop = wide("winsta0\\winlogon");
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = size_of::<STARTUPINFOW>() as u32;
            si.lpDesktop = desktop.as_mut_ptr();
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let app = wide(&exe.to_string_lossy());
            let mut line = wide(&format!("\"{}\" --secure-agent", exe.display()));
            let ok = CreateProcessAsUserW(token, app.as_ptr(), line.as_mut_ptr(), std::ptr::null(), std::ptr::null(), 0, CREATE_NO_WINDOW, std::ptr::null(), std::ptr::null(), &si, &mut pi) != 0;
            CloseHandle(token);
            if !ok {
                return None;
            }
            CloseHandle(pi.hThread);
            Some(pi.hProcess)
        }
    }

    unsafe extern "system" fn service_entry(_: u32, _: *mut windows_sys::core::PWSTR) {
        let name = wide(SERVICE);
        let h = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(control), std::ptr::null_mut()) };
        if h.is_null() {
            return;
        }
        STATUS.store(h as u64, SeqCst);
        report(SERVICE_RUNNING);
        let mut agent: Option<HANDLE> = None;
        while !STOP.load(SeqCst) {
            let session = unsafe { WTSGetActiveConsoleSessionId() };
            let alive = agent.is_some_and(|a| unsafe { WaitForSingleObject(a, 0) } == WAIT_TIMEOUT);
            if session != u32::MAX && (!alive || AGENT_SESSION.load(SeqCst) != session) {
                if let Some(a) = agent.take() {
                    unsafe {
                        TerminateProcess(a, 0);
                        CloseHandle(a);
                    }
                }
                agent = start_agent(session);
                AGENT_SESSION.store(session, SeqCst);
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        if let Some(a) = agent {
            unsafe {
                TerminateProcess(a, 0);
                CloseHandle(a);
            }
        }
        report(SERVICE_STOPPED);
    }

    pub fn service_main() {
        let mut name = wide(SERVICE);
        let table = [
            SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_entry) },
            SERVICE_TABLE_ENTRYW { lpServiceName: std::ptr::null_mut(), lpServiceProc: None },
        ];
        unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    }

    // ---- installing (called by the administrator's installer in admin.rs) ----

    fn manager() -> Option<SC_HANDLE> {
        let m = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_ALL_ACCESS) };
        (!m.is_null()).then_some(m)
    }

    /// Stop the service (and with it the agent), waiting up to a few seconds.
    pub fn stop_service() {
        let Some(m) = manager() else { return };
        unsafe {
            let s = OpenServiceW(m, wide(SERVICE).as_ptr(), SERVICE_ALL_ACCESS);
            if !s.is_null() {
                let mut st: SERVICE_STATUS = std::mem::zeroed();
                ControlService(s, SERVICE_CONTROL_STOP, &mut st);
                for _ in 0..40 {
                    if QueryServiceStatus(s, &mut st) == 0 || st.dwCurrentState == SERVICE_STOPPED {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(150));
                }
                CloseServiceHandle(s);
            }
            CloseServiceHandle(m);
        }
    }

    /// Make the service run `exe` and start it.
    pub fn install_service(exe: &std::path::Path) -> Result<(), String> {
        let m = manager().ok_or("OpenSCManager")?;
        let path = wide(&format!("\"{}\" --service", exe.display()));
        let display = wide("Mouse Bridge (lock screen)");
        let name = wide(SERVICE);
        unsafe {
            let mut s = CreateServiceW(
                m,
                name.as_ptr(),
                display.as_ptr(),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                path.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            );
            if s.is_null() {
                s = OpenServiceW(m, name.as_ptr(), SERVICE_ALL_ACCESS);
                if !s.is_null() {
                    ChangeServiceConfigW(s, SERVICE_WIN32_OWN_PROCESS, SERVICE_AUTO_START, SERVICE_ERROR_NORMAL, path.as_ptr(), std::ptr::null(), std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), display.as_ptr());
                }
            }
            if s.is_null() {
                CloseServiceHandle(m);
                return Err("CreateService".into());
            }
            let mut text = wide("Lets the other PCs' mouse and keyboard work on the lock screen of this PC.");
            let desc = SERVICE_DESCRIPTIONW { lpDescription: text.as_mut_ptr() };
            ChangeServiceConfig2W(s, SERVICE_CONFIG_DESCRIPTION, &desc as *const _ as *const _);
            // Started again by Windows if it ever ends unexpectedly.
            let mut actions = [SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5000 }; 3];
            let fail = SERVICE_FAILURE_ACTIONSW { dwResetPeriod: 86400, lpRebootMsg: std::ptr::null_mut(), lpCommand: std::ptr::null_mut(), cActions: 3, lpsaActions: actions.as_mut_ptr() };
            ChangeServiceConfig2W(s, SERVICE_CONFIG_FAILURE_ACTIONS, &fail as *const _ as *const _);
            let started = StartServiceW(s, 0, std::ptr::null()) != 0 || GetLastError() == ERROR_SERVICE_ALREADY_RUNNING;
            CloseServiceHandle(s);
            CloseServiceHandle(m);
            if started { Ok(()) } else { Err("StartService".into()) }
        }
    }

    pub fn remove_service() {
        stop_service();
        let Some(m) = manager() else { return };
        unsafe {
            let s = OpenServiceW(m, wide(SERVICE).as_ptr(), SERVICE_ALL_ACCESS);
            if !s.is_null() {
                DeleteService(s);
                CloseServiceHandle(s);
            }
            CloseServiceHandle(m);
        }
    }

    /// `--secure-selftest <file>`: lock this PC, move the cursor through the agent and
    /// write down what happened. For checking an installation; the person signs in again.
    pub fn selftest(out: &str) {
        use windows_sys::Win32::System::Shutdown::LockWorkStation;
        let mut log = String::new();
        let before = input_elsewhere();
        unsafe { LockWorkStation() };
        std::thread::sleep(Duration::from_secs(4));
        CHECKED.store(0, SeqCst);
        log += &format!("secure desktop before={before} after locking={}\n", input_elsewhere());
        log += &format!("agent cursor at start: {:?}\n", cursor());
        let b = crate::input::screen_bounds();
        for (x, y) in [(200, 200), (b.left + b.width / 2, b.top + b.height / 2), (b.right() - 200, b.bottom() - 200)] {
            let nx = ((x - b.left) as i64 * 65535 / (b.width - 1).max(1) as i64) as i32;
            let ny = ((y - b.top) as i64 * 65535 / (b.height - 1).max(1) as i64) as i32;
            let sent = mouse(nx, ny, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
            std::thread::sleep(Duration::from_millis(300));
            log += &format!("move to ({x},{y}): sent={sent} cursor now {:?}\n", cursor());
        }
        let _ = std::fs::write(out, log);
    }
}

#[cfg(any(not(windows), feature = "testmode"))]
mod imp {
    #[allow(dead_code)]
    pub fn input_elsewhere() -> bool {
        false
    }
}

pub use imp::*;
