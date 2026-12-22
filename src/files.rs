// Drag-and-drop file transfer, like the original: drag files onto the other PC and
// they are copied to a folder on its desktop. Folders are copied too (the original
// only copied single files).
//
// To learn what is being dragged, an almost invisible "catcher" window is put under the
// cursor at the screen side. The drag passes over it and Windows tells it the paths.

use crate::lang::{t, tr};
use crate::core;
use crate::net;
use crate::proto::Msg;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Piece size for file data (mouse messages go out between pieces, so keep it small).
pub const CHUNK: usize = 64 * 1024;
/// Folder on the receiving PC's desktop.
pub const DROP_FOLDER: &str = "MouseBridge";

static DRAGGED: Mutex<Option<Vec<PathBuf>>> = Mutex::new(None);
static OFFER: Mutex<Option<Vec<PathBuf>>> = Mutex::new(None);

pub fn clear_drag() {
    *DRAGGED.lock().unwrap() = None;
}

pub fn dragged() -> Option<Vec<PathBuf>> {
    DRAGGED.lock().unwrap().clone()
}

fn set_dragged(v: Vec<PathBuf>) {
    *DRAGGED.lock().unwrap() = Some(v);
}

pub fn set_offer(v: Vec<PathBuf>) {
    *OFFER.lock().unwrap() = Some(v);
}

pub fn names(v: &[PathBuf]) -> Vec<String> {
    v.iter().filter_map(|p| p.file_name().map(|n| n.to_string_lossy().to_string())).collect()
}

// ---- sending ----

/// Every file under the dropped items, with its path relative to them; empty folders too.
fn collect(items: &[PathBuf]) -> (Vec<(PathBuf, String)>, Vec<String>) {
    fn walk(dir: &Path, rel: &str, files: &mut Vec<(PathBuf, String)>, dirs: &mut Vec<String>) {
        dirs.push(rel.to_string());
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            let r = format!("{rel}/{name}");
            // Links and junctions can lead back to a parent folder and never end.
            if e.file_type().is_ok_and(|t| t.is_symlink()) {
                core::log(tr!("Skipped a link: {}", "링크는 건너뛰었습니다: {}", p.display()));
            } else if p.is_dir() {
                walk(&p, &r, files, dirs);
            } else if p.is_file() {
                files.push((p, r));
            }
        }
    }
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for item in items {
        let Some(name) = item.file_name().map(|n| n.to_string_lossy().to_string()) else { continue };
        if item.is_dir() {
            walk(item, &name, &mut files, &mut dirs);
        } else if item.is_file() {
            files.push((item.clone(), name));
        }
    }
    (files, dirs)
}

pub fn send_files(slot: usize, items: Vec<PathBuf>) {
    if !core::core().settings().transfer_files || items.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        // One transfer at a time: the pieces are told apart by a number that starts at 0.
        static SENDING: Mutex<()> = Mutex::new(());
        let _one = SENDING.lock().unwrap_or_else(|e| e.into_inner());
        let who = core::core().settings().machines[slot].trim().to_string();
        let (files, dirs) = collect(&items);
        core::log(tr!("Sending to {who}: {} file(s)…", "{who}(으)로 파일 {}개를 보냅니다…", files.len()));
        for d in dirs {
            if !net::send_bulk(slot, Msg::Folder { path: d }) {
                return;
            }
        }
        let (mut count, mut total) = (0u32, 0u64);
        for (i, (path, rel)) in files.into_iter().enumerate() {
            let Ok(mut f) = File::open(&path) else {
                core::log(tr!("Could not read {}", "{} 파일을 읽을 수 없습니다", path.display()));
                continue;
            };
            let size = f.metadata().map(|m| m.len()).unwrap_or(0);
            let id = i as u32;
            if !net::send_bulk(slot, Msg::FileBegin { id, path: rel, size }) {
                return;
            }
            let mut buf = vec![0u8; CHUNK];
            let mut ok = true;
            loop {
                let n = match f.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) => {
                        core::log(tr!("Could not read all of {}: {e}", "{} 파일을 끝까지 읽지 못했습니다: {e}", path.display()));
                        ok = false;
                        break;
                    }
                };
                total += n as u64;
                if !net::send_bulk(slot, Msg::FileData { id, data: buf[..n].to_vec() }) {
                    core::log(tr!("The link to {who} broke while sending files", "파일을 보내는 중에 {who} 연결이 끊겼습니다"));
                    return;
                }
            }
            net::send_bulk(slot, Msg::FileEnd { id, ok });
            count += ok as u32;
        }
        net::send_bulk(slot, Msg::FilesDone { files: count, bytes: total });
        core::log(tr!("Sent {count} file(s) to {who} ({} KB)", "{who}(으)로 파일 {count}개를 보냈습니다 ({} KB)", total / 1024));
    });
}

// ---- receiving ----

struct Writing {
    file: File,
    path: PathBuf,
    ok: bool,
}

struct Incoming {
    root: PathBuf,
    /// Top-level names renamed to avoid overwriting earlier copies.
    renames: HashMap<String, String>,
    open: HashMap<u32, Writing>,
    failed: u32,
    touched: bool,
}

static INCOMING: Mutex<Option<HashMap<usize, Incoming>>> = Mutex::new(None);

fn desktop() -> PathBuf {
    if core::test_env("MB_HOME").is_some() {
        return core::data_dir();
    }
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Com::CoTaskMemFree;
        use windows::Win32::UI::Shell::{FOLDERID_Desktop, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None) {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            if !s.is_empty() {
                return PathBuf::from(s);
            }
        }
    }
    std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("Desktop")).unwrap_or_else(std::env::temp_dir)
}

/// Safe pieces of a relative path (no "..", drive letters or empty parts).
fn parts(rel: &str) -> Option<Vec<String>> {
    let v: Vec<String> = rel
        .split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != ".")
        .map(|p| p.to_string())
        .collect();
    if v.is_empty() || v.iter().any(|p| p == ".." || p.contains(':')) {
        return None;
    }
    Some(v)
}

fn unique(root: &Path, name: &str) -> String {
    if !root.join(name).exists() {
        return name.to_string();
    }
    let p = Path::new(name);
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| name.to_string());
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    for n in 2..10_000 {
        let cand = format!("{stem} ({n}){ext}");
        if !root.join(&cand).exists() {
            return cand;
        }
    }
    name.to_string()
}

fn target(inc: &mut Incoming, rel: &str) -> Option<PathBuf> {
    let mut v = parts(rel)?;
    let top = v[0].clone();
    let mapped = match inc.renames.get(&top) {
        Some(m) => m.clone(),
        None => {
            let m = unique(&inc.root, &top);
            inc.renames.insert(top, m.clone());
            m
        }
    };
    v[0] = mapped;
    let mut p = inc.root.clone();
    for part in v {
        p.push(part);
    }
    Some(p)
}

static QUEUE: Mutex<Option<std::sync::mpsc::Sender<(usize, Option<Msg>)>>> = Mutex::new(None);

/// File messages are written to disk by one worker, in order, so the link that also
/// carries the mouse is never held up by the disk.
pub fn on_remote(slot: usize, msg: Msg) {
    enqueue(slot, Some(msg));
}

/// The link broke: a transfer that was under way is over.
pub fn on_link_lost(slot: usize) {
    enqueue(slot, None);
}

fn enqueue(slot: usize, msg: Option<Msg>) {
    let mut q = QUEUE.lock().unwrap();
    let tx = q.get_or_insert_with(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(usize, Option<Msg>)>();
        std::thread::spawn(move || {
            for (slot, msg) in rx {
                match msg {
                    Some(m) => handle(slot, m),
                    None => abandon(slot),
                }
            }
        });
        tx
    });
    let _ = tx.send((slot, msg));
}

/// Remove files that only arrived in part.
fn abandon(slot: usize) {
    let Some(inc) = INCOMING.lock().unwrap().as_mut().and_then(|m| m.remove(&slot)) else { return };
    for (_, w) in inc.open {
        drop(w.file);
        let _ = std::fs::remove_file(&w.path);
    }
    crate::cursor::restore();
    core::log(t("The link broke while receiving files; the transfer was stopped", "파일을 받는 중에 연결이 끊겨 전송이 중단되었습니다"));
}

fn handle(slot: usize, msg: Msg) {
    match msg {
        Msg::DragOffer { .. } | Msg::FileRequest => {
            if matches!(msg, Msg::FileRequest) {
                if let Some(items) = OFFER.lock().unwrap().take() {
                    send_files(slot, items);
                }
            }
            return;
        }
        _ => {}
    }
    if !core::core().settings().transfer_files {
        return;
    }
    let mut g = INCOMING.lock().unwrap();
    let map = g.get_or_insert_with(HashMap::new);
    let inc = map.entry(slot).or_insert_with(|| Incoming {
        root: desktop().join(DROP_FOLDER),
        renames: HashMap::new(),
        open: HashMap::new(),
        failed: 0,
        touched: false,
    });
    let _ = std::fs::create_dir_all(&inc.root);
    match msg {
        Msg::Folder { path } => {
            crate::cursor::set_busy();
            if let Some(p) = target(inc, &path) {
                let _ = std::fs::create_dir_all(p);
                inc.touched = true;
            }
        }
        Msg::FileBegin { id, path, .. } => {
            crate::cursor::set_busy();
            if let Some(p) = target(inc, &path) {
                if let Some(dir) = p.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                match File::create(&p) {
                    Ok(file) => {
                        inc.open.insert(id, Writing { file, path: p, ok: true });
                        inc.touched = true;
                    }
                    Err(e) => {
                        inc.failed += 1;
                        core::log(tr!("Could not create {}: {e}", "{} 파일을 만들 수 없습니다: {e}", p.display()));
                    }
                }
            } else {
                inc.failed += 1;
            }
        }
        Msg::FileData { id, data } => {
            if let Some(w) = inc.open.get_mut(&id).filter(|w| w.ok) {
                if let Err(e) = w.file.write_all(&data) {
                    w.ok = false;
                    core::log(tr!("Could not save {}: {e}", "{} 파일을 저장하지 못했습니다: {e}", w.path.display()));
                }
            }
        }
        Msg::FileEnd { id, ok } => {
            if let Some(w) = inc.open.remove(&id) {
                if !(ok && w.ok) {
                    // Half a file is worse than none.
                    inc.failed += 1;
                    drop(w.file);
                    let _ = std::fs::remove_file(&w.path);
                }
            }
        }
        Msg::FilesDone { files, bytes } => {
            let root = inc.root.clone();
            let (touched, failed) = (inc.touched, inc.failed);
            let items: Vec<PathBuf> = inc.renames.values().map(|n| root.join(n)).filter(|p| p.exists()).collect();
            map.remove(&slot);
            crate::cursor::restore();
            let who = core::core().settings().machines[slot].trim().to_string();
            core::log(tr!("Received {files} file(s) from {who} ({} KB): {}", "{who}에서 파일 {files}개를 받았습니다 ({} KB): {}", bytes / 1024, root.display()));
            if failed > 0 {
                core::log(tr!("{failed} file(s) could not be received", "{failed}개 파일은 받지 못했습니다"));
            }
            if touched && !cfg!(feature = "testmode") {
                // Like the original, open the folder so the files are easy to find.
                #[cfg(windows)]
                let_explorer_come_forward();
                if !crate::admin::show_received(&root, &items) {
                    show_received(root, items);
                }
            }
        }
        _ => {}
    }
}

/// Show the folder with the new items selected. A window that already shows the folder is
/// brought to the front; starting "explorer" would open one more every time.
#[cfg(windows)]
pub fn show_received(root: PathBuf, items: Vec<PathBuf>) {
    // On its own thread: Explorer may take a while, and more files may be arriving.
    std::thread::spawn(move || unsafe {
        use windows::core::HSTRING;
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
        use windows::Win32::UI::Shell::Common::ITEMIDLIST;
        use windows::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let id = |p: &Path| ILCreateFromPathW(&HSTRING::from(p.as_os_str())) as *const ITEMIDLIST;
        let folder = id(&root);
        // With very many items, selecting the first ones is enough.
        let ids: Vec<*const ITEMIDLIST> = items.iter().take(200).map(|p| id(p)).filter(|i| !i.is_null()).collect();
        let front = let_explorer_come_forward();
        let shown = !folder.is_null() && !ids.is_empty() && SHOpenFolderAndSelectItems(folder, Some(&ids), 0).is_ok();
        // A newly opened window can stay behind the others; asking again brings it forward.
        std::thread::sleep(std::time::Duration::from_millis(800));
        if shown && !explorer_in_front() {
            let_explorer_come_forward();
            let _ = SHOpenFolderAndSelectItems(folder, Some(&ids), 0);
        }
        for i in ids.into_iter().chain([folder]).filter(|i| !i.is_null()) {
            ILFree(Some(i));
        }
        if cfg!(feature = "testmode") {
            core::log(format!("SHOW allowed={front} shown={shown}"));
        }
        if com {
            CoUninitialize();
        }
        if !shown {
            let _ = std::process::Command::new("explorer").arg(&root).spawn();
        }
    });
}

/// Windows only lets a program hand over the front place if it made the latest input, so
/// tap a key that means nothing first. False when Windows still refuses.
#[cfg(windows)]
fn let_explorer_come_forward() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};
    const VK_UNASSIGNED: u16 = 0xE8;
    let tap = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VK_UNASSIGNED, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: crate::input::INJECT_MARK },
        },
    };
    let keys = [tap(0), tap(KEYEVENTF_KEYUP)];
    unsafe {
        SendInput(2, keys.as_ptr(), std::mem::size_of::<INPUT>() as i32);
        AllowSetForegroundWindow(ASFW_ANY) != 0
    }
}

#[cfg(windows)]
fn explorer_in_front() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetForegroundWindow};
    let mut buf = [0u16; 32];
    let n = unsafe { GetClassNameW(GetForegroundWindow(), buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize]) == "CabinetWClass"
}

#[cfg(not(windows))]
pub fn show_received(_root: PathBuf, _items: Vec<PathBuf>) {}

// ---- the catcher window ----

#[cfg(windows)]
mod catcher {
    use std::path::PathBuf;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use windows::core::{implement, Ref, Result as WinResult};
    use windows::Win32::Foundation::{HWND, POINTL};
    use windows::Win32::System::Com::{IDataObject, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
    use windows::Win32::System::Ole::{
        IDropTarget, IDropTarget_Impl, OleInitialize, RegisterDragDrop, ReleaseStgMedium, CF_HDROP, DROPEFFECT,
        DROPEFFECT_COPY, DROPEFFECT_NONE,
    };
    use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    pub const SIZE: i32 = 48;
    static HWND_VAL: AtomicIsize = AtomicIsize::new(0);
    /// Who is told about dragged files.
    static TELL: OnceLock<fn(Vec<PathBuf>)> = OnceLock::new();

    /// The window may live in the helper process (see admin.rs).
    pub fn set_window(h: isize) {
        HWND_VAL.store(h, Ordering::SeqCst);
    }

    fn hdrop_files(obj: &IDataObject) -> Option<Vec<PathBuf>> {
        let fmt = FORMATETC {
            cfFormat: CF_HDROP.0,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        unsafe {
            let mut med = obj.GetData(&fmt).ok()?;
            let hdrop = HDROP(med.u.hGlobal.0);
            let n = DragQueryFileW(hdrop, u32::MAX, None);
            let mut out = Vec::new();
            for i in 0..n {
                let len = DragQueryFileW(hdrop, i, None) as usize;
                let mut buf = vec![0u16; len + 1];
                let got = DragQueryFileW(hdrop, i, Some(&mut buf)) as usize;
                out.push(PathBuf::from(String::from_utf16_lossy(&buf[..got])));
            }
            ReleaseStgMedium(&mut med);
            if out.is_empty() { None } else { Some(out) }
        }
    }

    #[implement(IDropTarget)]
    struct Target;

    impl IDropTarget_Impl for Target_Impl {
        fn DragEnter(&self, obj: Ref<IDataObject>, _k: MODIFIERKEYS_FLAGS, _pt: &POINTL, effect: *mut DROPEFFECT) -> WinResult<()> {
            let files = obj.as_ref().and_then(hdrop_files);
            let ok = files.is_some();
            if let Some(f) = files {
                if let Some(tell) = TELL.get() {
                    tell(f);
                }
            }
            unsafe { *effect = if ok { DROPEFFECT_COPY } else { DROPEFFECT_NONE } };
            Ok(())
        }
        fn DragOver(&self, _k: MODIFIERKEYS_FLAGS, _pt: &POINTL, effect: *mut DROPEFFECT) -> WinResult<()> {
            unsafe { *effect = DROPEFFECT_COPY };
            Ok(())
        }
        fn DragLeave(&self) -> WinResult<()> {
            Ok(())
        }
        fn Drop(&self, _obj: Ref<IDataObject>, _k: MODIFIERKEYS_FLAGS, _pt: &POINTL, effect: *mut DROPEFFECT) -> WinResult<()> {
            // Nothing is dropped here; the copy happens on the other PC.
            unsafe { *effect = DROPEFFECT_NONE };
            hide();
            Ok(())
        }
    }

    fn hwnd() -> windows_sys::Win32::Foundation::HWND {
        HWND_VAL.load(Ordering::SeqCst) as _
    }

    pub fn start(window: fn(isize), dragged: fn(Vec<PathBuf>)) {
        let _ = TELL.set(dragged);
        std::thread::spawn(move || unsafe {
            use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
            use windows_sys::Win32::UI::WindowsAndMessaging::*;
            if OleInitialize(None).is_err() {
                return;
            }
            let class: Vec<u16> = "MouseBridgeCatcher\0".encode_utf16().collect();
            let module = GetModuleHandleW(std::ptr::null());
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(DefWindowProcW),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: module,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
            };
            RegisterClassW(&wc);
            let h = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP,
                0,
                0,
                SIZE,
                SIZE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                module,
                std::ptr::null(),
            );
            if h.is_null() {
                return;
            }
            // Alpha 1 of 255: practically invisible but still receives the drag.
            SetLayeredWindowAttributes(h, 0, 1, LWA_ALPHA);
            let target: IDropTarget = Target.into();
            let _ = RegisterDragDrop(HWND(h as _), &target);
            set_window(h as isize);
            window(h as isize);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            drop(target);
        });
    }

    /// Put the catcher under the point (kept fully on the screen).
    pub fn show_at(x: i32, y: i32) {
        use windows_sys::Win32::UI::WindowsAndMessaging::*;
        let h = hwnd();
        if h.is_null() {
            return;
        }
        let b = crate::input::screen_bounds();
        let left = (x - SIZE / 2).clamp(b.left, b.right() - SIZE + 1);
        let top = (y - SIZE / 2).clamp(b.top, b.bottom() - SIZE + 1);
        // Asynchronous: the mouse hook calls this and must never wait for the catcher's
        // thread (which may be busy talking to the drag source).
        unsafe {
            SetWindowPos(h, HWND_TOPMOST, left, top, SIZE, SIZE, SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS);
        }
    }

    pub fn hide() {
        use windows_sys::Win32::UI::WindowsAndMessaging::*;
        let h = hwnd();
        if !h.is_null() {
            unsafe {
                ShowWindowAsync(h, SW_HIDE);
            }
        }
    }
}

#[cfg(not(windows))]
mod catcher {
    pub fn set_window(_h: isize) {}
    pub fn start(_window: fn(isize), _dragged: fn(Vec<std::path::PathBuf>)) {}
    pub fn show_at(_x: i32, _y: i32) {}
    pub fn hide() {}
}

pub fn start() {
    if crate::admin::needs_helper() {
        crate::admin::start_helper(catcher::set_window, set_dragged);
    } else {
        catcher::start(|_| {}, set_dragged);
    }
}

/// Only the catcher, for the helper process.
#[cfg_attr(feature = "testmode", allow(dead_code))]
pub fn start_catcher(window: fn(isize), dragged: fn(Vec<PathBuf>)) {
    catcher::start(window, dragged);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_paths_are_refused() {
        assert_eq!(parts("photos/2024/a.jpg").unwrap(), vec!["photos", "2024", "a.jpg"]);
        assert_eq!(parts("photos\\a.jpg").unwrap(), vec!["photos", "a.jpg"]);
        assert!(parts("../evil.exe").is_none());
        assert!(parts("C:/Windows/evil.exe").is_none());
        assert!(parts("").is_none());
    }

    #[test]
    fn folders_are_collected_with_their_files() {
        let base = std::env::temp_dir().join(format!("mb-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("docs/sub")).unwrap();
        std::fs::create_dir_all(base.join("docs/empty")).unwrap();
        std::fs::write(base.join("docs/a.txt"), b"a").unwrap();
        std::fs::write(base.join("docs/sub/b.txt"), b"b").unwrap();
        std::fs::write(base.join("c.txt"), b"c").unwrap();
        let (files, dirs) = collect(&[base.join("docs"), base.join("c.txt")]);
        let mut rel: Vec<String> = files.into_iter().map(|(_, r)| r).collect();
        rel.sort();
        assert_eq!(rel, vec!["c.txt", "docs/a.txt", "docs/sub/b.txt"]);
        assert!(dirs.contains(&"docs/empty".to_string()));
        let _ = std::fs::remove_dir_all(&base);
    }
}
pub fn show_catcher(x: i32, y: i32) {
    catcher::show_at(x, y);
}
pub fn hide_catcher() {
    catcher::hide();
}
