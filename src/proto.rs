// What the PCs say to each other, and how it is locked with the pair's link key.

use crate::core::Control;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

/// Biggest single message accepted (a large image on the clipboard fits).
pub const MAX_FRAME: usize = 64 * 1024 * 1024;
/// Messages bigger than this go in parts, so mouse and keys can go in between.
pub const PART: usize = 64 * 1024;
/// What this version can do, told inside the sealed Hello. (The introduction keeps
/// saying 3, so version 0.5.0 still connects.) 4 = understands `Part`.
pub const FEATURES: u32 = 4;
/// Biggest introduction accepted from a PC that has not proved who it is yet.
const MAX_INTRO: usize = 4096;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum ClipData {
    Text(String),
    /// Formatted copy (web page, Word, Excel): the HTML part without its CF_HTML
    /// header (the receiver writes a new header with correct offsets) plus the plain text.
    Rich { text: String, html: String },
    /// RGBA pixels, deflate-compressed.
    Image { width: u32, height: u32, rgba_deflated: Vec<u8> },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum Msg {
    Hello { name: String, version: u32 },
    /// "You have the mouse now": put the cursor on the given side at this height (0..1).
    Enter { side: Side, y: f32 },
    /// The controlling PC took the mouse back or gave it to another PC.
    Release,
    MouseMove { dx: i32, dy: i32 },
    MouseButton { button: Button, down: bool },
    Wheel { delta: i32, horizontal: bool },
    Key { vk: u16, scan: u16, extended: bool, down: bool },
    /// The cursor on the receiving PC was pushed past one of its sides.
    Leave { side: Side, y: f32 },
    /// A complete copy of what was copied, with its exact length (no padding).
    Clipboard { id: u64, data: ClipData },
    /// Files or folders are being dragged off the controlled PC; the controlling PC asks
    /// for them with FileRequest when the button is released.
    DragOffer { names: Vec<String> },
    /// The left-to-right order of the PCs, so every PC agrees which side leads where.
    /// `control` says which PC may steer the others. The newer arrangement wins
    /// (`stamp` = when it was set, ms since 1970).
    Layout { order: Vec<String>, stamp: u64, control: Control },
    /// The person just used this PC's own mouse: keyboards everywhere now type here,
    /// and a PC that was steering this one with its mouse lets go.
    Active,
    /// Files from the controlling PC are being dragged over this PC (cursor shows "copy").
    DragHover { active: bool },
    FileRequest,
    /// A transfer: files (with paths relative to the dropped items) sent in pieces.
    Folder { path: String },
    FileBegin { id: u32, path: String, size: u64 },
    FileData { id: u32, data: Vec<u8> },
    /// `ok` is false when the sender could not read the whole file.
    FileEnd { id: u32, ok: bool },
    FilesDone { files: u32, bytes: u64 },
    Ping,
    /// A piece of a big message (postcard bytes); `last` completes it.
    Part { last: bool, bytes: Vec<u8> },
}

/// Puts the pieces of a big message back together.
#[derive(Default)]
pub struct Joiner {
    buf: Vec<u8>,
}

impl Joiner {
    /// Err = too big or damaged; the link should end.
    pub fn add(&mut self, last: bool, bytes: Vec<u8>) -> Result<Option<Msg>, ()> {
        if self.buf.len() + bytes.len() > MAX_FRAME {
            return Err(());
        }
        self.buf.extend_from_slice(&bytes);
        if !last {
            return Ok(None);
        }
        let whole = std::mem::take(&mut self.buf);
        match postcard::from_bytes::<Msg>(&whole) {
            Ok(Msg::Part { .. }) | Err(_) => Err(()),
            Ok(m) => Ok(Some(m)),
        }
    }
}

/// A message as one or more frames' worth of plain bytes: itself, or its parts.
pub fn plain_pieces(msg: &Msg, parts: bool) -> Vec<Vec<u8>> {
    let plain = postcard::to_allocvec(msg).expect("encode");
    if !parts || plain.len() <= PART {
        return vec![plain];
    }
    let n = plain.len().div_ceil(PART);
    plain
        .chunks(PART)
        .enumerate()
        .map(|(i, c)| postcard::to_allocvec(&Msg::Part { last: i + 1 == n, bytes: c.to_vec() }).expect("encode"))
        .collect()
}

/// The unencrypted introduction at the start of every link.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum Intro {
    /// Name and public identity. `pair` = "please ask your person to approve me".
    Hello { name: String, public: [u8; 32], pair: bool, version: u32 },
    /// Sent by both PCs after Hello: is the other PC approved here? (For a pair request,
    /// this is the person's click.)
    Answer { ok: bool },
}

pub fn intro_frame(i: &Intro) -> Vec<u8> {
    let body = postcard::to_allocvec(i).expect("encode");
    let mut f = (body.len() as u32).to_be_bytes().to_vec();
    f.extend_from_slice(&body);
    f
}

pub fn read_intro(r: &mut impl Read) -> Option<Intro> {
    let body = read_frame_max(r, MAX_INTRO).ok()?;
    postcard::from_bytes(&body).ok()
}

pub struct Cipher(ChaCha20Poly1305);

impl Cipher {
    pub fn from_bytes(key: &[u8; 32]) -> Cipher {
        Cipher(ChaCha20Poly1305::new(Key::from_slice(key)))
    }

    pub fn seal(&self, msg: &Msg) -> Vec<u8> {
        self.seal_plain(&postcard::to_allocvec(msg).expect("encode"))
    }

    /// Seal bytes that are already an encoded message.
    pub fn seal_plain(&self, plain: &[u8]) -> Vec<u8> {
        use rand::RngCore;
        let mut nonce = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let ct = self.0.encrypt(Nonce::from_slice(&nonce), plain).expect("encrypt");
        let mut frame = Vec::with_capacity(4 + 12 + ct.len());
        frame.extend_from_slice(&((12 + ct.len()) as u32).to_be_bytes());
        frame.extend_from_slice(&nonce);
        frame.extend_from_slice(&ct);
        frame
    }

    pub fn open(&self, body: &[u8]) -> Option<Msg> {
        if body.len() < 12 {
            return None;
        }
        let plain = self.0.decrypt(Nonce::from_slice(&body[..12]), &body[12..]).ok()?;
        postcard::from_bytes(&plain).ok()
    }
}

pub fn write_frame(w: &mut impl Write, frame: &[u8]) -> std::io::Result<()> {
    w.write_all(frame)?;
    w.flush()
}

pub fn read_frame(r: &mut impl Read) -> std::io::Result<Vec<u8>> {
    read_frame_max(r, MAX_FRAME)
}

fn read_frame_max(r: &mut impl Read, max: usize) -> std::io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > max {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "frame too big"));
    }
    let mut body = vec![0u8; n];
    r.read_exact(&mut body)?;
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_arrives_exactly_as_sent() {
        let a = Cipher::from_bytes(&[1u8; 32]);
        let text = "안녕하세요 Hello\r\n\u{1F600}".to_string();
        let frame = a.seal(&Msg::Clipboard { id: 1, data: ClipData::Text(text.clone()) });
        let body = read_frame(&mut &frame[..]).unwrap();
        match a.open(&body) {
            Some(Msg::Clipboard { data: ClipData::Text(t), .. }) => assert_eq!(t, text),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn big_messages_arrive_whole_in_parts() {
        let a = Cipher::from_bytes(&[3u8; 32]);
        let text: String = (0..300_000).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        let msg = Msg::Clipboard { id: 9, data: ClipData::Text(text.clone()) };
        let pieces = plain_pieces(&msg, true);
        assert!(pieces.len() >= 5);
        let mut j = Joiner::default();
        let mut got = None;
        for p in &pieces {
            let frame = a.seal_plain(p);
            let body = read_frame(&mut &frame[..]).unwrap();
            assert!(body.len() <= PART + 64);
            match a.open(&body) {
                Some(Msg::Part { last, bytes }) => got = j.add(last, bytes).unwrap(),
                other => panic!("unexpected {other:?}"),
            }
        }
        match got {
            Some(Msg::Clipboard { data: ClipData::Text(t), .. }) => assert_eq!(t, text),
            other => panic!("unexpected {other:?}"),
        }
        // Small messages, and links to PCs that don't know parts, stay whole.
        assert_eq!(plain_pieces(&Msg::Ping, true).len(), 1);
        assert_eq!(plain_pieces(&msg, false).len(), 1);
        // Too big in total, or a part inside a part, ends the link.
        let mut j = Joiner::default();
        assert!(j.add(false, vec![0; MAX_FRAME]).is_ok());
        assert!(j.add(true, vec![0; 1]).is_err());
        let inner = postcard::to_allocvec(&Msg::Part { last: true, bytes: vec![1] }).unwrap();
        assert!(Joiner::default().add(true, inner).is_err());
    }

    #[test]
    fn wrong_key_is_refused() {
        let a = Cipher::from_bytes(&[1u8; 32]);
        let b = Cipher::from_bytes(&[2u8; 32]);
        let frame = a.seal(&Msg::Ping);
        let body = read_frame(&mut &frame[..]).unwrap();
        assert!(b.open(&body).is_none());
    }
}
