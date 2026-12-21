// Cursor shapes that show what is going on, on the PC the person is looking at:
//  * Copy  — files are being dragged onto this PC (arrow with a "+" badge).
//  * Busy  — files are arriving (Windows' "working in background" arrow).
// The normal arrow comes back with Windows' own cursor scheme.

use std::sync::atomic::{AtomicU8, Ordering};

const NORMAL: u8 = 0;
const COPY: u8 = 1;
const BUSY: u8 = 2;
static CURRENT: AtomicU8 = AtomicU8::new(NORMAL);

pub fn set_copy() {
    set(COPY);
}
pub fn set_busy() {
    set(BUSY);
}
pub fn restore() {
    set(NORMAL);
}

/// Copy is only replaced by busy or normal, never the other way round mid-transfer.
pub fn restore_if_copy() {
    if CURRENT.load(Ordering::SeqCst) == COPY {
        set(NORMAL);
    }
}

fn set(state: u8) {
    if CURRENT.swap(state, Ordering::SeqCst) == state {
        return;
    }
    imp::apply(state);
}

/// At start, undo a cursor left changed by an earlier run that ended suddenly.
pub fn reset_at_start() {
    CURRENT.store(NORMAL, Ordering::SeqCst);
    imp::apply(NORMAL);
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    /// 32×32 monochrome arrow with a "+" box at the lower right.
    fn copy_cursor() -> HCURSOR {
        const N: usize = 32;
        // 0 = transparent, 1 = black, 2 = white
        let mut px = [[0u8; N]; N];
        // Arrow: rows 0..=16, white fill with black outline.
        for y in 0..17usize {
            for x in 0..=y.min(11) {
                let edge = x == 0 || x == y.min(11) || y == 16;
                px[y][x] = if edge { 1 } else { 2 };
            }
        }
        // Stem.
        for y in 12..21usize {
            for x in 4..8usize {
                if px[y][x] == 0 || y >= 17 {
                    px[y][x] = if x == 4 || x == 7 || y == 20 { 1 } else { 2 };
                }
            }
        }
        // "+" box.
        for y in 18..30usize {
            for x in 14..26usize {
                let edge = y == 18 || y == 29 || x == 14 || x == 25;
                px[y][x] = if edge { 1 } else { 2 };
            }
        }
        for i in 20..28usize {
            px[23][i] = 1;
            px[24][i] = 1;
            px[i][19] = 1;
            px[i][20] = 1;
        }
        let mut and = [0xFFu8; N * N / 8];
        let mut xor = [0u8; N * N / 8];
        for (y, row) in px.iter().enumerate() {
            for (x, &p) in row.iter().enumerate() {
                let byte = y * (N / 8) + x / 8;
                let bit = 0x80u8 >> (x % 8);
                match p {
                    1 => and[byte] &= !bit,
                    2 => {
                        and[byte] &= !bit;
                        xor[byte] |= bit;
                    }
                    _ => {}
                }
            }
        }
        unsafe {
            CreateCursor(
                std::ptr::null_mut(),
                0,
                0,
                N as i32,
                N as i32,
                and.as_ptr() as *const _,
                xor.as_ptr() as *const _,
            )
        }
    }

    pub fn apply(state: u8) {
        unsafe {
            match state {
                super::COPY => {
                    let c = copy_cursor();
                    if !c.is_null() {
                        SetSystemCursor(c, OCR_NORMAL);
                    }
                }
                super::BUSY => {
                    let c = CopyIcon(LoadCursorW(std::ptr::null_mut(), IDC_APPSTARTING));
                    if !c.is_null() {
                        SetSystemCursor(c, OCR_NORMAL);
                    }
                }
                _ => {
                    SystemParametersInfoW(SPI_SETCURSORS, 0, std::ptr::null_mut(), 0);
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn apply(_state: u8) {}
}
