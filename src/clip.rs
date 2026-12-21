// Copy/paste sharing, rebuilt to avoid the original's faults:
//  * The original dropped any clipboard change that came less than 1 second after the
//    previous one (and the 1-second window restarted each time), so the other PC kept
//    the older text. Here every change is sent once the clipboard has been still for a
//    short settle time, so the last copy always wins.
//  * The original skipped a copy when it matched the previous one ignoring upper/lower
//    case. Here the comparison is exact.
//  * Text travels with its exact length, so nothing extra is ever added to it.
//  * The original split each copy into 48-byte packets mixed in with mouse traffic and
//    gave up after 100 unrelated packets,
//    and two copies in flight could mix. Here one copy is one sealed message.
//  * Formatted copies keep their HTML part, but its header is rebuilt by the receiving
//    PC, so header or format code can never be pasted as text.

use crate::lang::{t, tr};
use crate::core;
use crate::net;
use crate::proto::{ClipData, Msg};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How often the clipboard's change counter is checked.
pub const POLL: Duration = Duration::from_millis(100);
/// A change is sent once the clipboard has not changed for this long (apps often write
/// several times in a row on one Ctrl+C).
pub const SETTLE: Duration = Duration::from_millis(300);
/// Same limits as the original: 20 971 520 characters of text, 50 MB of image.
pub const MAX_TEXT_CHARS: usize = 20_971_520;
pub const MAX_IMAGE_BYTES: usize = 52_428_800;

struct ClipState {
    last_hash: [u8; 32],
    /// The clipboard's change counter right after this program wrote to it: that change is
    /// its own echo, while any later one is a new copy, however soon it comes.
    own_seq: u32,
}

static STATE: Mutex<ClipState> = Mutex::new(ClipState { last_hash: [0; 32], own_seq: 0 });

fn hash_text(t: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"T");
    h.update(t.as_bytes());
    h.finalize().into()
}

fn hash_image(w: usize, hgt: usize, rgba: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"I");
    h.update((w as u64).to_le_bytes());
    h.update((hgt as u64).to_le_bytes());
    h.update(rgba);
    h.finalize().into()
}

enum Local {
    Text(String),
    Rich(String, String),
    Image(usize, usize, Vec<u8>),
}

/// None = nothing that can be shared; Err = another program is using the clipboard.
fn read_local(images: bool) -> Result<Option<Local>, ()> {
    let mut cb = arboard::Clipboard::new().map_err(|_| ())?;
    let text = cb.get_text();
    if matches!(text, Err(arboard::Error::ClipboardOccupied)) {
        return Err(());
    }
    if let Ok(t) = text {
        if !t.is_empty() {
            if let Ok(html) = cb.get().html() {
                // A header without fragment markers comes back whole; never pass a
                // "Version:0.9 StartHTML:…" header on as content.
                let html = html.trim_end_matches('\0');
                if !html.trim().is_empty() && !html.trim_start().starts_with("Version:") {
                    let html = html.to_string();
                    return Ok(Some(Local::Rich(t, html)));
                }
            }
            return Ok(Some(Local::Text(t)));
        }
    }
    if images {
        match cb.get_image() {
            Ok(img) => return Ok(Some(Local::Image(img.width, img.height, img.bytes.into_owned()))),
            Err(arboard::Error::ClipboardOccupied) => return Err(()),
            Err(_) => {}
        }
    }
    Ok(None)
}

/// Is this text nothing but a cryptocurrency address? Programs that swap what was copied
/// for such an address ("clippers") are a common kind of malware.
fn wallet_address(text: &str) -> bool {
    let t = text.trim();
    if t.len() == 42 && t.starts_with("0x") && t.bytes().skip(2).all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    if (t.len() == 42 || t.len() == 62) && t.starts_with("bc1") {
        return t.bytes().skip(3).all(|b| b"qpzry9x8gf2tvdw0s3jn54khce6mua7l".contains(&b));
    }
    if !(26..=35).contains(&t.len()) {
        return false;
    }
    // Base58 with a checksum (Bitcoin 1…/3…, Tron T…): random text never passes.
    const B58: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    let mut n = [0u8; 25];
    for c in t.bytes() {
        let Some(mut carry) = B58.iter().position(|b| *b == c) else { return false };
        for b in n.iter_mut().rev() {
            carry += *b as usize * 58;
            *b = carry as u8;
            carry >>= 8;
        }
        if carry != 0 {
            return false;
        }
    }
    let sum = Sha256::digest(Sha256::digest(&n[..21]));
    matches!(n[0], 0x00 | 0x05 | 0x41) && sum[..4] == n[21..]
}

/// Tell the person when a wallet address appears on the clipboard, and which program put it there.
fn warn_wallet(text: &str, owner: &str) {
    if wallet_address(text) {
        let m = tr!(
            "A cryptocurrency wallet address was copied (by: {owner}). If you did not copy it yourself, malware may be replacing your clipboard: run a full antivirus scan.", "가상화폐 지갑 주소가 복사되었습니다 (복사한 프로그램: {owner}). 직접 복사한 것이 아니라면 클립보드를 바꿔치기하는 악성코드일 수 있으니 백신으로 전체 검사를 하세요."
        );
        core::log(m.clone());
        *core::core().clip_alert.lock().unwrap() = Some(m);
    }
}

fn send_change(owner: &str) {
    let s = core::core().settings();
    if STATE.lock().unwrap().own_seq == sequence() {
        return;
    }
    let mut tries = 0;
    let local = loop {
        match read_local(s.share_images) {
            Ok(l) => break l,
            Err(()) if tries < 10 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(()) => {
                core::log(t("Could not read the copied content: another program is using the clipboard", "다른 프로그램이 클립보드를 쓰고 있어 복사한 내용을 읽지 못했습니다"));
                return;
            }
        }
    };
    if let Some(Local::Text(t) | Local::Rich(t, _)) = &local {
        warn_wallet(t, owner);
    }
    let Some(local) = local else {
        // Something else is on the clipboard now, so an equal copy later is a new one.
        STATE.lock().unwrap().last_hash = [0; 32];
        return;
    };
    if !s.share_clipboard {
        return;
    }
    let (hash, data, what) = match local {
        Local::Text(t) => {
            let n = t.chars().count();
            if n > MAX_TEXT_CHARS {
                core::log(tr!("The copied text is too big to share ({n} characters)", "복사한 글이 너무 커서 공유하지 않았습니다 ({n}자)"));
                return;
            }
            (hash_text(&t), ClipData::Text(t), tr!("text ({n} characters)", "글 {n}자"))
        }
        Local::Rich(t, html) => {
            let n = t.chars().count();
            if n + html.chars().count() > MAX_TEXT_CHARS {
                core::log(tr!("The copied text is too big to share ({n} characters)", "복사한 글이 너무 커서 공유하지 않았습니다 ({n}자)"));
                return;
            }
            (hash_text(&t), ClipData::Rich { text: t, html }, tr!("formatted text ({n} characters)", "서식 있는 글 {n}자"))
        }
        Local::Image(w, h, rgba) => {
            if rgba.len() > MAX_IMAGE_BYTES {
                core::log(t("The copied image is too big to share", "복사한 그림이 너무 커서 공유하지 않았습니다"));
                return;
            }
            let hash = hash_image(w, h, &rgba);
            let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
            if z.write_all(&rgba).is_err() {
                return;
            }
            let Ok(packed) = z.finish() else { return };
            (hash, ClipData::Image { width: w as u32, height: h as u32, rgba_deflated: packed }, tr!("image ({w}×{h})", "{w}×{h} 그림"))
        }
    };
    {
        let mut st = STATE.lock().unwrap();
        if hash == st.last_hash {
            return;
        }
        st.last_hash = hash;
    }
    let id = u64::from_le_bytes(hash[..8].try_into().unwrap());
    let n = net::broadcast(Msg::Clipboard { id, data });
    if n > 0 {
        core::log(tr!("Shared copied {what} with {n} PC(s)", "복사한 {what}을(를) PC {n}대와 공유했습니다"));
    }
}

static INBOX: Mutex<Option<std::sync::mpsc::Sender<(usize, ClipData)>>> = Mutex::new(None);

/// Copies from other PCs are applied one at a time, in order; if several are waiting,
/// only the newest is applied (so an older copy can never land last).
pub fn on_remote(from: usize, data: ClipData) {
    let mut g = INBOX.lock().unwrap();
    let tx = g.get_or_insert_with(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(usize, ClipData)>();
        std::thread::spawn(move || {
            while let Ok(mut item) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    item = newer;
                }
                apply(item.0, item.1);
            }
        });
        tx
    });
    let _ = tx.send((from, data));
}

/// Another PC copied something: put exactly that on this PC's clipboard.
fn apply(from: usize, data: ClipData) {
    let s = core::core().settings();
    if !s.share_clipboard {
        return;
    }
    let who = s.machines[from].trim().to_string();
    let Ok(mut cb) = arboard::Clipboard::new() else { return };
    match data {
        ClipData::Text(t) => {
            let hash = hash_text(&t);
            {
                let mut st = STATE.lock().unwrap();
                if st.last_hash == hash {
                    return;
                }
                st.last_hash = hash;
            }
            let n = t.chars().count();
            if cb.set_text(t).is_ok() {
                core::log(tr!("Received copied text from {who} ({n} characters)", "{who}에서 복사한 글 {n}자를 받았습니다"));
            }
        }
        ClipData::Rich { text, html } => {
            let hash = hash_text(&text);
            {
                let mut st = STATE.lock().unwrap();
                if st.last_hash == hash {
                    return;
                }
                st.last_hash = hash;
            }
            let n = text.chars().count();
            // Writes the HTML with a freshly built header and the plain text beside it.
            if cb.set_html(html, Some(text.clone())).is_ok() || cb.set_text(text).is_ok() {
                core::log(tr!("Received copied formatted text from {who} ({n} characters)", "{who}에서 복사한 서식 있는 글 {n}자를 받았습니다"));
            }
        }
        ClipData::Image { width, height, rgba_deflated } => {
            if !s.share_images {
                return;
            }
            let mut rgba = Vec::new();
            let mut z = flate2::read::DeflateDecoder::new(rgba_deflated.as_slice()).take(MAX_IMAGE_BYTES as u64 + 1);
            if z.read_to_end(&mut rgba).is_err() || rgba.len() != width as usize * height as usize * 4 {
                core::log(tr!("An image from {who} arrived damaged and was not used", "{who}에서 받은 그림이 손상되어 쓰지 않았습니다"));
                return;
            }
            let hash = hash_image(width as usize, height as usize, &rgba);
            {
                let mut st = STATE.lock().unwrap();
                if st.last_hash == hash {
                    return;
                }
                st.last_hash = hash;
            }
            let img = arboard::ImageData { width: width as usize, height: height as usize, bytes: rgba.into() };
            if cb.set_image(img).is_ok() {
                core::log(tr!("Received a copied {width}×{height} image from {who}", "{who}에서 복사한 {width}×{height} 그림을 받았습니다"));
            }
        }
    }
    STATE.lock().unwrap().own_seq = sequence();
}

pub fn start() {
    std::thread::spawn(|| {
        let mut last_seq = sequence();
        let mut changed_at: Option<Instant> = None;
        let mut writer = String::new();
        loop {
            std::thread::sleep(POLL);
            let seq = sequence();
            if seq != last_seq {
                last_seq = seq;
                changed_at = Some(Instant::now());
                writer = owner();
            }
            if changed_at.is_some_and(|t| t.elapsed() >= SETTLE) {
                changed_at = None;
                send_change(&writer);
            }
        }
    });
}

/// The program that wrote to the clipboard last, as far as Windows knows.
#[cfg(windows)]
fn owner() -> String {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::DataExchange::GetClipboardOwner;
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    let unknown = t("unknown", "알 수 없음").to_string();
    unsafe {
        let mut pid = 0u32;
        let h = GetClipboardOwner();
        if h.is_null() || GetWindowThreadProcessId(h, &mut pid) == 0 {
            return unknown;
        }
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if p.is_null() {
            return tr!("process {pid}", "프로세스 {pid}");
        }
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(p, 0, buf.as_mut_ptr(), &mut n);
        CloseHandle(p);
        if ok == 0 { unknown } else { String::from_utf16_lossy(&buf[..n as usize]) }
    }
}

#[cfg(not(windows))]
fn owner() -> String {
    "?".into()
}

#[cfg(windows)]
fn sequence() -> u32 {
    unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() }
}

#[cfg(not(windows))]
fn sequence() -> u32 {
    // Without a change counter, look at the text itself.
    let t = arboard::Clipboard::new().and_then(|mut c| c.get_text()).unwrap_or_default();
    let h = hash_text(&t);
    u32::from_le_bytes(h[..4].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wallet_addresses_are_recognised() {
        assert!(wallet_address("1PAzUW1XfuqMBbvQncgRD7TJgrpCCXdYkL"));
        assert!(wallet_address(" 1PAzUW1XfuqMBbvQncgRD7TJgrpCCXdYkL\r\n"));
        // One letter off: the checksum fails, so it is just text.
        assert!(!wallet_address("1PAzUW1XfuqMBbvQncgRD7TJgrpCCXdYkM"));
        assert!(!wallet_address("안녕하세요 오늘 회의는 세 시입니다"));
        assert!(!wallet_address("https://example.com/abcdefghijk"));
    }
}
