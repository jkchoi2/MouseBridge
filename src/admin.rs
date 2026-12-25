// Working in front of programs that run as administrator.
//
// While such a program has the active window, Windows does not call the mouse and keyboard
// hooks of an ordinary program, so the cursor could not leave this PC. The only cure is to
// run with the same rights. The person allows that once: a copy goes to Program Files
// (where ordinary programs can't replace it) together with a scheduled task that starts
// this copy as administrator. From then on every start, also with Windows, goes through
// the task, without a question.
//
// Explorer (an ordinary program) can't drop files on an administrator's window, so the
// window that catches dragged files then lives in a small helper process with ordinary
// rights. It also opens the folder with received files.

#[cfg(all(windows, not(feature = "testmode")))]
mod imp {
    use crate::core;
    use crate::lang::{self, t};
    use std::ffi::OsString;
    use std::io::{BufRead, BufReader, PipeReader, PipeWriter, Write};
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Security::Authorization::*;
    use windows_sys::Win32::Security::*;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows_sys::Win32::System::Threading::*;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    const TASK: &str = "MouseBridge";
    const SHOW: &str = "Local\\MouseBridge.Show";
    const QUIT: &str = "Local\\MouseBridge.Quit";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    // ---- rights ----

    /// One piece of a process's token, in a buffer aligned for any structure.
    unsafe fn token_info(process: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Option<Vec<u64>> {
        unsafe {
            let mut token = std::ptr::null_mut();
            if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
                return None;
            }
            let mut buf = vec![0u64; 64];
            let mut got = 0;
            let ok = GetTokenInformation(token, class, buf.as_mut_ptr() as *mut _, (buf.len() * 8) as u32, &mut got);
            CloseHandle(token);
            (ok != 0).then_some(buf)
        }
    }

    /// 0x2000 = ordinary program, 0x3000 = administrator.
    unsafe fn level(process: HANDLE) -> Option<u32> {
        unsafe {
            let buf = token_info(process, TokenIntegrityLevel)?;
            let sid = (*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL)).Label.Sid;
            let n = *GetSidSubAuthorityCount(sid) as u32;
            Some(*GetSidSubAuthority(sid, n.checked_sub(1)?))
        }
    }

    fn my_level() -> u32 {
        static L: OnceLock<u32> = OnceLock::new();
        *L.get_or_init(|| unsafe { level(GetCurrentProcess()) }.unwrap_or(0))
    }

    fn window_level(h: HWND) -> Option<u32> {
        unsafe {
            let mut pid = 0;
            GetWindowThreadProcessId(h, &mut pid);
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if p.is_null() {
                return None;
            }
            let l = level(p);
            CloseHandle(p);
            l
        }
    }

    pub fn is_admin() -> bool {
        my_level() >= 0x3000
    }

    /// Does the active window belong to a program whose input is hidden from this one?
    pub fn front_is_higher() -> bool {
        let h = unsafe { GetForegroundWindow() };
        !h.is_null() && window_level(h).is_some_and(|l| l > my_level())
    }

    /// Can this person allow it? (Someone who has to use another person's administrator
    /// account can't: the task would run with ordinary rights anyway.)
    pub fn possible() -> bool {
        static P: OnceLock<bool> = OnceLock::new();
        *P.get_or_init(|| {
            is_admin()
                || unsafe { token_info(GetCurrentProcess(), TokenElevationType) }
                    .is_some_and(|b| b[0] as u32 == TokenElevationTypeLimited as u32)
        })
    }

    fn my_sid() -> Option<String> {
        unsafe {
            let buf = token_info(GetCurrentProcess(), TokenUser)?;
            let mut s = std::ptr::null_mut();
            if ConvertSidToStringSidW((*(buf.as_ptr() as *const TOKEN_USER)).User.Sid, &mut s) == 0 {
                return None;
            }
            let n = (0..).take_while(|&i| *s.add(i) != 0).count();
            let r = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
            LocalFree(s as _);
            Some(r)
        }
    }

    // ---- the installed copy ----

    // Folders are asked from Windows, not from environment variables, which ordinary
    // programs could change for the administrator's process.
    fn program_dir() -> Option<PathBuf> {
        use windows::Win32::System::Com::CoTaskMemFree;
        use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
        static D: OnceLock<Option<PathBuf>> = OnceLock::new();
        D.get_or_init(|| unsafe {
            let p = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None).ok()?;
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const _));
            Some(PathBuf::from(s?).join("MouseBridge"))
        })
        .clone()
    }

    pub fn installed() -> bool {
        program_dir().is_some_and(|d| d.join("MouseBridge.exe").is_file())
    }

    fn version(s: &str) -> Vec<u32> {
        s.trim().split('.').map(|p| p.parse().unwrap_or(0)).collect()
    }

    /// Is this file newer than the installed copy?
    fn is_update() -> bool {
        let (Some(dir), Ok(me)) = (program_dir(), std::env::current_exe()) else { return false };
        let theirs = std::fs::read_to_string(dir.join("version.txt")).unwrap_or_default();
        match version(env!("MB_VERSION")).cmp(&version(&theirs)) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => std::fs::read(me).ok() != std::fs::read(dir.join("MouseBridge.exe")).ok(),
        }
    }

    /// Run a Windows tool without a window.
    fn tool(name: &str, args: &[&str]) -> bool {
        let mut buf = [0u16; 260];
        let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        let dir = PathBuf::from(OsString::from_wide(&buf[..n.min(buf.len())]));
        Command::new(dir.join(name)).args(args).creation_flags(CREATE_NO_WINDOW).output().is_ok_and(|o| o.status.success())
    }

    fn run_task() -> bool {
        tool("schtasks.exe", &["/run", "/tn", TASK])
    }

    fn firewall(exe: &Path) {
        tool("netsh.exe", &["advfirewall", "firewall", "delete", "rule", "name=MouseBridge"]);
        let program = format!("program={}", exe.display());
        tool(
            "netsh.exe",
            &["advfirewall", "firewall", "add", "rule", "name=MouseBridge", "dir=in", "action=allow", &program, "remoteip=localsubnet", "enable=yes"],
        );
    }

    /// Start this file again with `arg`, after Windows has asked the person.
    fn ask_windows(arg: &str) -> bool {
        let Ok(exe) = std::env::current_exe() else { return false };
        let (verb, file, arg) = (wide("runas"), wide(&exe.to_string_lossy()), wide(arg));
        let r = unsafe { ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), arg.as_ptr(), std::ptr::null(), SW_SHOWNORMAL) };
        r as isize > 32
    }

    /// The person switched it on or off. The process started here does the work: it asks
    /// this one to quit, and then starts the copy that takes over.
    pub fn switch(on: bool) {
        std::thread::spawn(move || {
            if !ask_windows(if on { "--admin-install" } else { "--admin-remove" }) {
                core::log(t("Administrator permission was not given; nothing was changed", "관리자 권한을 받지 못해 바꾸지 않았습니다"));
            }
        });
    }

    fn install() -> Result<(), String> {
        let e = |x: std::io::Error| x.to_string();
        let source = std::env::current_exe().map_err(e)?;
        let dir = program_dir().ok_or("Program Files")?;
        let exe = dir.join("MouseBridge.exe");
        let sid = my_sid().ok_or("SID")?;
        std::fs::create_dir_all(&dir).map_err(e)?;
        quit_running()?;
        // The lock screen service runs the installed file too.
        crate::secure::stop_service();
        if exe.exists() {
            std::fs::rename(&exe, dir.join(format!("old-{}.exe", core::now_ms()))).map_err(e)?;
        }
        let done = (|| {
            std::fs::copy(&source, &exe).map_err(e)?;
            std::fs::write(dir.join("version.txt"), env!("MB_VERSION")).map_err(e)?;
            std::fs::write(dir.join("source.txt"), source.to_string_lossy().as_bytes()).map_err(e)?;
            create_task(&dir, &exe, &sid)?;
            firewall(&exe);
            // Without it everything else works; only the lock screen stays out of reach.
            let _ = crate::secure::install_service(&exe);
            if run_task() { Ok(()) } else { Err("schtasks /run".to_string()) }
        })();
        if done.is_err() {
            // Half an installation is of no use: go on as before, with ordinary rights.
            let _ = std::fs::remove_file(&exe);
            run_ordinary(&source, "", None);
        } else {
            show_when_ready();
        }
        clean(&dir);
        done
    }

    fn create_task(dir: &Path, exe: &Path, sid: &str) -> Result<(), String> {
        // Priority 4: tasks otherwise run below normal, too slow for input hooks.
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Starts Mouse Bridge as administrator, so the mouse also crosses in front of administrator programs.</Description></RegistrationInfo>
  <Triggers />
  <Principals><Principal id="Author"><UserId>{sid}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>Parallel</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>"{}"</Command><Arguments>--tray</Arguments></Exec></Actions>
</Task>"#,
            exe.display()
        );
        let file = dir.join("task.xml");
        let bytes: Vec<u8> = std::iter::once(0xFEFFu16).chain(xml.encode_utf16()).flat_map(u16::to_le_bytes).collect();
        std::fs::write(&file, bytes).map_err(|e| e.to_string())?;
        let made = tool("schtasks.exe", &["/create", "/tn", TASK, "/f", "/xml", &file.to_string_lossy()]);
        let _ = std::fs::remove_file(&file);
        if made { Ok(()) } else { Err("schtasks /create".into()) }
    }

    fn remove() -> Result<(), String> {
        let dir = program_dir().ok_or("Program Files")?;
        let source = std::fs::read_to_string(dir.join("source.txt")).ok().map(PathBuf::from).filter(|p| p.is_file());
        quit_running()?;
        crate::secure::remove_service();
        tool("schtasks.exe", &["/delete", "/tn", TASK, "/f"]);
        // This very file may be the installed one: it can be renamed now, and is deleted
        // when Windows starts next.
        let exe = dir.join("MouseBridge.exe");
        if exe.exists() {
            std::fs::rename(&exe, dir.join(format!("old-{}.exe", core::now_ms()))).map_err(|e| e.to_string())?;
        }
        for f in ["version.txt", "source.txt"] {
            let _ = std::fs::remove_file(dir.join(f));
        }
        clean(&dir);
        tool("netsh.exe", &["advfirewall", "firewall", "delete", "rule", "name=MouseBridge"]);
        if let Some(s) = source {
            firewall(&s);
            if run_ordinary(&s, "", None).is_some() {
                return Ok(());
            }
        }
        Err(t(
            "It is switched off. Please start your own copy of MouseBridge.exe again.",
            "해제했습니다. 가지고 있는 MouseBridge.exe를 다시 실행해 주세요.",
        )
        .to_string())
    }

    /// Delete earlier copies, now or (when still in use) at the next start of Windows.
    fn clean(dir: &Path) {
        use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT};
        let later = |p: &Path| unsafe {
            MoveFileExW(wide(&p.to_string_lossy()).as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT);
        };
        for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().to_string();
            if name.starts_with("old-") && name.ends_with(".exe") && std::fs::remove_file(f.path()).is_err() {
                later(&f.path());
            }
        }
        // (Only an empty folder is ever deleted.)
        if !dir.join("MouseBridge.exe").exists() && std::fs::remove_dir(dir).is_err() {
            later(dir);
        }
    }

    // ---- signals between copies ----

    fn signal(name: &str) -> bool {
        unsafe {
            let h = OpenEventW(EVENT_MODIFY_STATE, 0, wide(name).as_ptr());
            if h.is_null() {
                return false;
            }
            SetEvent(h);
            CloseHandle(h);
            true
        }
    }

    /// Ask the running copy to show its window.
    pub fn ask_to_show() -> bool {
        // The person just started this process, so it may hand on the front place.
        unsafe { AllowSetForegroundWindow(ASFW_ANY) };
        signal(SHOW)
    }

    fn show_when_ready() {
        let since = Instant::now();
        while !ask_to_show() && since.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn quit_running() -> Result<(), String> {
        signal(QUIT);
        let since = Instant::now();
        while crate::system::another_copy() {
            if since.elapsed() > Duration::from_secs(8) {
                return Err(t(
                    "Mouse Bridge is still running. Please quit it from the tray and try again.",
                    "Mouse Bridge가 아직 실행 중입니다. 트레이에서 끝낸 뒤 다시 해 주세요.",
                )
                .to_string());
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        Ok(())
    }

    /// Answer the signals of other copies. Anyone at this PC may ask for the window; only
    /// an administrator may end the program this way.
    pub fn listen() {
        std::thread::spawn(|| unsafe {
            let event = |name: &str, rights: &str| -> HANDLE {
                let mut sd = std::ptr::null_mut();
                if ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(rights).as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) == 0 {
                    return std::ptr::null_mut();
                }
                let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
                let h = CreateEventW(&sa, 0, 0, wide(name).as_ptr());
                LocalFree(sd as _);
                h
            };
            let quit = event(QUIT, "D:(A;;GA;;;SY)(A;;GA;;;BA)");
            let show = event(SHOW, "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x100002;;;IU)");
            if quit.is_null() || show.is_null() {
                return;
            }
            let both = [show, quit];
            loop {
                match WaitForMultipleObjects(2, both.as_ptr(), 0, INFINITE).wrapping_sub(WAIT_OBJECT_0) {
                    0 => crate::tray::show_window(),
                    1 => {
                        crate::cursor::restore();
                        std::process::exit(0);
                    }
                    _ => return,
                }
            }
        });
    }

    // ---- starting ----

    /// Special starts and hand-overs. True = this process has nothing more to do.
    pub fn at_start(args: &[String], hidden: bool) -> bool {
        let has = |a: &str| args.iter().any(|x| x == a);
        if has("--service") {
            crate::secure::service_main();
            return true;
        }
        if has("--secure-agent") {
            crate::secure::agent_main();
            return true;
        }
        if let Some(out) = args.iter().position(|a| a == "--secure-selftest").and_then(|i| args.get(i + 1)) {
            if is_admin() {
                crate::secure::selftest(out);
            }
            return true;
        }
        if has("--catcher") {
            helper_main();
            return true;
        }
        lang::set(core::load_settings(false).language);
        if has("--admin-install") || has("--admin-remove") {
            if is_admin() {
                if let Err(m) = if has("--admin-install") { install() } else { remove() } {
                    let (text, title) = (wide(&m), wide("Mouse Bridge"));
                    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONWARNING | MB_SETFOREGROUND) };
                }
            }
            return true;
        }
        if is_admin() {
            return false;
        }
        if !installed() {
            // The administrator mode is the default: offered once, at a start by the
            // person (never while Windows is starting). Declined = the ordinary way.
            let mut s = core::load_settings(false);
            if hidden || s.admin_offered || !possible() || crate::system::another_copy() {
                return false;
            }
            s.admin_offered = true;
            core::save_settings(&s);
            return ask_windows("--admin-install");
        }
        // Never a question while Windows is starting.
        if !hidden && is_update() && ask_windows("--admin-install") {
            return true;
        }
        if crate::system::another_copy() {
            if !hidden {
                ask_to_show();
            }
            return true;
        }
        // Right after sign-in the task service may not be ready yet.
        for i in 0..5 {
            if i > 0 {
                std::thread::sleep(Duration::from_secs(2));
            }
            if run_task() {
                if !hidden {
                    show_when_ready();
                }
                return true;
            }
        }
        // Better with ordinary rights than not at all.
        false
    }

    // ---- the helper with ordinary rights ----

    static HELPER: Mutex<Option<PipeWriter>> = Mutex::new(None);

    /// Start a program with the rights of the desktop (Explorer), not of this process.
    fn run_ordinary(exe: &Path, args: &str, pipes: Option<(&PipeReader, &PipeWriter)>) -> Option<u32> {
        unsafe {
            let shell = GetShellWindow();
            let mut pid = 0;
            if shell.is_null() || GetWindowThreadProcessId(shell, &mut pid) == 0 {
                return None;
            }
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if p.is_null() {
                return None;
            }
            let (mut token, mut primary) = (std::ptr::null_mut(), std::ptr::null_mut());
            let ok = OpenProcessToken(p, TOKEN_DUPLICATE | TOKEN_QUERY, &mut token) != 0
                && DuplicateTokenEx(
                    token,
                    TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID,
                    std::ptr::null(),
                    SecurityImpersonation,
                    TokenPrimary,
                    &mut primary,
                ) != 0;
            CloseHandle(p);
            if !token.is_null() {
                CloseHandle(token);
            }
            if !ok {
                return None;
            }
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = size_of::<STARTUPINFOW>() as u32;
            if let Some((r, w)) = pipes {
                let (r, w) = (r.as_raw_handle() as HANDLE, w.as_raw_handle() as HANDLE);
                SetHandleInformation(r, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
                SetHandleInformation(w, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
                si.dwFlags = STARTF_USESTDHANDLES;
                si.hStdInput = r;
                si.hStdOutput = w;
                si.hStdError = w;
            }
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let file = wide(&exe.to_string_lossy());
            let mut line = wide(&format!("\"{}\" {args}", exe.display()));
            let started = CreateProcessWithTokenW(primary, 0, file.as_ptr(), line.as_mut_ptr(), 0, std::ptr::null(), std::ptr::null(), &si, &mut pi);
            CloseHandle(primary);
            if started == 0 {
                return None;
            }
            CloseHandle(pi.hProcess);
            CloseHandle(pi.hThread);
            Some(pi.dwProcessId)
        }
    }

    /// Does the catcher window have to live in the helper?
    pub fn needs_helper() -> bool {
        // Without a desktop yet, wait for it: Explorer normally has ordinary rights.
        is_admin() && window_level(unsafe { GetShellWindow() }).is_none_or(|l| l < my_level())
    }

    /// Keep the helper running, and take in what it reports.
    pub fn start_helper(window: fn(isize), dragged: fn(Vec<PathBuf>)) {
        std::thread::spawn(move || {
            let mut told = false;
            loop {
                let started = (|| {
                    let exe = std::env::current_exe().ok()?;
                    let (child_in, to_child) = std::io::pipe().ok()?;
                    let (from_child, child_out) = std::io::pipe().ok()?;
                    run_ordinary(&exe, "--catcher", Some((&child_in, &child_out)))?;
                    Some((to_child, from_child))
                })();
                if let Some((to_child, from_child)) = started {
                    *HELPER.lock().unwrap() = Some(to_child);
                    for line in BufReader::new(from_child).lines().map_while(Result::ok) {
                        if let Ok(h) = line.parse::<isize>() {
                            window(h);
                        } else if let Ok(files) = serde_json::from_str::<Vec<PathBuf>>(&line) {
                            dragged(files);
                        }
                    }
                    window(0);
                    *HELPER.lock().unwrap() = None;
                } else if !told {
                    told = true;
                    core::log(t("The helper for dragging files could not be started yet", "파일 끌어놓기 보조 프로그램을 아직 시작하지 못했습니다"));
                }
                std::thread::sleep(Duration::from_secs(3));
            }
        });
    }

    /// Let the helper open the folder with received files. False = there is no helper.
    pub fn show_received(root: &Path, items: &[PathBuf]) -> bool {
        let mut g = HELPER.lock().unwrap();
        let Some(w) = g.as_mut() else { return false };
        let all: Vec<&Path> = std::iter::once(root).chain(items.iter().take(200).map(|p| p.as_path())).collect();
        let Ok(line) = serde_json::to_string(&all) else { return false };
        writeln!(w, "{line}").is_ok()
    }

    fn helper_main() {
        crate::files::start_catcher(
            |h| println!("{h}"),
            |files| {
                if let Ok(s) = serde_json::to_string(&files) {
                    println!("{s}");
                }
            },
        );
        // Ends together with the main program, which holds the other end.
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if let Ok(mut all) = serde_json::from_str::<Vec<PathBuf>>(&line) {
                if !all.is_empty() {
                    let root = all.remove(0);
                    crate::files::show_received(root, all);
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn versions_compare_as_numbers() {
            assert!(version("0.10.0") > version("0.9.3"));
            assert!(version("0.5.0") > version(""));
            assert_eq!(version("0.5.0\n"), version("0.5.0"));
            assert!(version("1.0.0.1") > version("1.0.0"));
            assert!(version("1.0.0.1") > version("0.5.0"));
            assert!(version("1.0.0.10") > version("1.0.0.9"));
        }
        #[test]
        fn own_rights_can_be_read() {
            assert!(my_level() >= 0x1000);
            assert!(my_sid().unwrap().starts_with("S-1-"));
        }
    }
}

#[cfg(any(not(windows), feature = "testmode"))]
mod imp {
    use std::path::{Path, PathBuf};
    pub fn front_is_higher() -> bool {
        false
    }
    pub fn possible() -> bool {
        false
    }
    pub fn installed() -> bool {
        false
    }
    pub fn switch(_on: bool) {}
    pub fn ask_to_show() -> bool {
        false
    }
    pub fn listen() {}
    pub fn at_start(_args: &[String], _hidden: bool) -> bool {
        false
    }
    pub fn needs_helper() -> bool {
        false
    }
    pub fn start_helper(_window: fn(isize), _dragged: fn(Vec<PathBuf>)) {}
    pub fn show_received(_root: &Path, _items: &[PathBuf]) -> bool {
        false
    }
}

pub use imp::*;
