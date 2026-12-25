// Mouse and keyboard hand-off between the PCs.
//
// The PC with the physical mouse ("controller") watches its own input with low-level
// hooks. When the cursor is pushed past a screen side that has a connected neighbour,
// it keeps its own cursor still and forwards every movement, click, wheel turn and key
// to that PC. The receiving PC moves its own cursor and tells the controller when the
// cursor is pushed past one of its sides, so control can move on or come back.
//
// Windows silently removes a low-level hook that answers too slowly even once, and
// from then on keys and moves go to this PC. So the hooks themselves only read a few
// atomic flags, decide "keep here / swallow" and hand the event to a worker thread;
// they never take a lock or touch the disk or network. A watchdog reinstalls a hook if
// Windows dropped it anyway.

use crate::lang::{t, tr};
use crate::core::{self, EasyMouse, SLOTS};
use crate::net;
use crate::proto::{Button, Msg, Side};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A jump to another PC is ignored if the last one was less than this ago.
pub const JUMP_DEBOUNCE: Duration = Duration::from_millis(100);
/// With "block mouse at screen corners", the top and bottom this many pixels never switch.
pub const CORNER_BLOCK_PX: i32 = 100;
/// Mark on every input this program injects, so its own hooks skip it.
pub const INJECT_MARK: usize = 0x4D42_5247;
/// Height of the parked cursor with "hide mouse at screen edge".
pub const HIDE_MOUSE_Y: i32 = 4;
/// How long to wait for the catcher to learn about a drag before switching anyway.
pub const DRAG_PROBE: Duration = Duration::from_millis(400);
/// Right after crossing, going back through the same side needs a push this long, so a
/// hand that wobbles at the edge doesn't send the cursor back and forth.
pub const PUSH_BACK_PX: i32 = 16;
/// ...until the cursor has gone this far from that side; then it crosses at a touch again.
pub const REARM_PX: i32 = 24;

/// The side the cursor came in through, and how far it was pushed back against it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Entry {
    side: Side,
    /// The outermost pixel on that side.
    edge: i32,
    push: i32,
}

impl Entry {
    fn new(side: Side, edge: i32) -> Option<Entry> {
        Some(Entry { side, edge, push: 0 })
    }
    /// How far inside from that side (negative: pushed past it), for the leftmost and
    /// rightmost point the cursor reached.
    fn depth(&self, min_x: i32, max_x: i32) -> i32 {
        match self.side {
            Side::Left => min_x - self.edge,
            Side::Right => self.edge - max_x,
        }
    }
}

/// May the cursor cross at `pushed`? `depth` is how far inside the entry side it is.
fn edge_guard(entry: &mut Option<Entry>, pushed: Option<Side>, depth: i32) -> bool {
    let Some(e) = entry else { return pushed.is_some() };
    if depth >= REARM_PX {
        *entry = None;
        return pushed.is_some();
    }
    if pushed != Some(e.side) {
        return pushed.is_some();
    }
    e.push += (-depth).max(0);
    if e.push >= PUSH_BACK_PX {
        *entry = None;
        return true;
    }
    false
}

// ---- what the hooks may read (no locks) ----

/// 0 = this PC has the mouse; n = it is sending input to place n-1.
static MODE: AtomicUsize = AtomicUsize::new(0);
/// 0 = this keyboard types here; n = the person last used place n-1's own mouse, so
/// this keyboard types there (like the original, the keyboard follows the mouse).
static KEYS_TO: AtomicUsize = AtomicUsize::new(0);
static PIN_X: AtomicI32 = AtomicI32::new(0);
static PIN_Y: AtomicI32 = AtomicI32::new(0);
static LEFT_DOWN: AtomicBool = AtomicBool::new(false);
static LEFT_PASS_UP: AtomicBool = AtomicBool::new(false);
static DRAG_OUT: AtomicBool = AtomicBool::new(false);
static PULL: AtomicBool = AtomicBool::new(false);
static CTRL: AtomicBool = AtomicBool::new(false);
static ALT: AtomicBool = AtomicBool::new(false);
static SHIFT: AtomicBool = AtomicBool::new(false);
/// Keys held down on this PC, and keys whose release must stay on this PC.
static LOCAL_DOWN: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static PASS_KEYS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static EVENTS: OnceLock<Sender<HookEv>> = OnceLock::new();

fn bit(set: &[AtomicU64; 4], vk: u32, on: bool) {
    let (i, b) = (((vk & 0xFF) / 64) as usize, 1u64 << (vk % 64));
    if on {
        set[i].fetch_or(b, SeqCst);
    } else {
        set[i].fetch_and(!b, SeqCst);
    }
}

fn has_bit(set: &[AtomicU64; 4], vk: u32) -> bool {
    set[((vk & 0xFF) / 64) as usize].load(SeqCst) & (1u64 << (vk % 64)) != 0
}

enum HookEv {
    /// Where the cursor goes, how far the mouse itself moved for it, and the leftmost and
    /// rightmost points of moves handled together.
    LocalMove { x: i32, y: i32, travel: i32, min_x: i32, max_x: i32 },
    /// A click made by another program (remote desktop, a macro) while this PC steers
    /// another one: the person is using this PC from elsewhere.
    #[cfg_attr(feature = "testmode", allow(dead_code))]
    ForeignClick,
    Move(i32, i32),
    Button(Button, bool),
    Wheel(i32, bool),
    Key { vk: u32, scan: u32, extended: bool, down: bool },
    Hotkey(u32),
    DragRelease,
    Pull,
    /// A button was pressed on this PC's own mouse while it has control.
    LocalClick,
}

fn emit(ev: HookEv) {
    if let Some(tx) = EVENTS.get() {
        let _ = tx.send(ev);
    }
}

#[derive(Clone, Copy)]
pub enum MouseEv {
    Move(i32, i32),
    Button(Button, bool),
    Wheel(i32, bool),
}

/// Called by the mouse hook. True = swallow (the event belongs to another PC).
pub fn hook_mouse(ev: MouseEv) -> bool {
    if let MouseEv::Button(Button::Left, down) = ev {
        LEFT_DOWN.store(down, SeqCst);
    }
    if MODE.load(SeqCst) == 0 {
        if let MouseEv::Button(Button::Left, false) = ev {
            if PULL.swap(false, SeqCst) {
                emit(HookEv::Pull);
                return true;
            }
        }
        match ev {
            MouseEv::Move(x, y) => {
                let from = platform::cursor_pos();
                emit(HookEv::LocalMove { x, y, travel: (x - from.0).abs() + (y - from.1).abs(), min_x: x, max_x: x });
            }
            MouseEv::Button(_, true) => emit(HookEv::LocalClick),
            _ => {}
        }
        return false;
    }
    match ev {
        MouseEv::Move(x, y) => {
            // Windows reports "where the cursor is now + this movement", unclipped. So the
            // movement is right wherever the cursor is, even if it could not be parked.
            let from = platform::cursor_pos();
            let (dx, dy) = (x - from.0, y - from.1);
            if dx != 0 || dy != 0 {
                emit(HookEv::Move(dx, dy));
            }
            true
        }
        MouseEv::Button(Button::Left, false) if DRAG_OUT.swap(false, SeqCst) => {
            // Files dragged from here were released over the other PC: the release ends
            // the drag on this PC's catcher, and the worker sends the files.
            LEFT_PASS_UP.store(false, SeqCst);
            emit(HookEv::DragRelease);
            false
        }
        MouseEv::Button(Button::Left, false) if LEFT_PASS_UP.swap(false, SeqCst) => false,
        MouseEv::Button(b, down) => {
            emit(HookEv::Button(b, down));
            true
        }
        MouseEv::Wheel(d, h) => {
            emit(HookEv::Wheel(d, h));
            true
        }
    }
}

/// Called by the mouse hook for input made by another program (remote desktop tools,
/// macros). It always stays on this PC and never crosses to another one: such a pointer
/// is not the mouse on the desk. Never swallowed.
#[cfg_attr(feature = "testmode", allow(dead_code))]
pub fn hook_foreign_mouse(ev: MouseEv) {
    if MODE.load(SeqCst) != 0 && matches!(ev, MouseEv::Button(_, true)) {
        emit(HookEv::ForeignClick);
    }
}

pub const VK_SHIFT_KEYS: [u32; 3] = [0x10, 0xA0, 0xA1];
pub const VK_CTRL_KEYS: [u32; 3] = [0x11, 0xA2, 0xA3];
pub const VK_ALT_KEYS: [u32; 3] = [0x12, 0xA4, 0xA5];
const VK_F1: u32 = 0x70;
const VK_LBUTTON: u32 = 0x01;
const VK_R: u32 = 0x52;

/// Called by the keyboard hook. True = swallow.
pub fn hook_key(vk: u32, scan: u32, extended: bool, down: bool) -> bool {
    if VK_CTRL_KEYS.contains(&vk) {
        CTRL.store(down, SeqCst);
    }
    if VK_ALT_KEYS.contains(&vk) {
        ALT.store(down, SeqCst);
    }
    if VK_SHIFT_KEYS.contains(&vk) {
        SHIFT.store(down, SeqCst);
    }
    // Hotkeys work on every PC with the physical keyboard.
    if down && CTRL.load(SeqCst) && ALT.load(SeqCst) {
        let switch = (VK_F1..VK_F1 + SLOTS as u32).contains(&vk);
        let reconnect = vk == VK_R && !SHIFT.load(SeqCst);
        if switch || reconnect {
            emit(HookEv::Hotkey(vk));
            return true;
        }
    }
    if MODE.load(SeqCst) == 0 && KEYS_TO.load(SeqCst) == 0 {
        bit(&LOCAL_DOWN, vk, down);
        return false;
    }
    if has_bit(&PASS_KEYS, vk) {
        // Held here before control moved: its auto-repeat and release stay here.
        if !down {
            bit(&PASS_KEYS, vk, false);
            bit(&LOCAL_DOWN, vk, false);
        }
        return false;
    }
    emit(HookEv::Key { vk, scan, extended, down });
    true
}

// ---- the worker's state ----

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Local,
    Controlling(usize),
}

struct State {
    mode: Mode,
    last_jump: Instant,
    remote_down: HashSet<(u16, u16, bool)>,
    /// The catcher was put at the screen side to see if files are being dragged.
    probe_since: Option<Instant>,
    /// Files dragged from this PC onto the PC it controls (sent on release).
    drag_out: Option<Vec<std::path::PathBuf>>,
    /// Files offered by this PC's neighbour; asked for when the button is released here.
    pull_from: Option<usize>,
    // When another PC controls this one:
    controlled_by: Option<usize>,
    vpos: (f64, f64),
    last_leave: Instant,
    /// Keys and buttons another PC is holding down here (let go if its link breaks).
    held_keys: HashSet<(u16, u16, bool)>,
    held_buttons: Vec<Button>,
    /// The controlling PC's left button, as injected here.
    remote_left: bool,
    /// The catcher was put at this PC's side while the controlling PC drags something.
    remote_probe: Option<Instant>,
    /// This keyboard types on another PC because its own mouse was used last.
    keys_to: Option<usize>,
    /// This PC is where the person's last mouse use happened.
    active_here: bool,
    /// Where this PC's cursor was when control moved away (it comes back there).
    return_pos: (i32, i32),
    /// Recent movement of this PC's own mouse (small jitter must not count as use).
    travel: i32,
    last_local: Option<Instant>,
    /// Where the cursor came back to this PC, and where another PC's cursor came in.
    entry_here: Option<Entry>,
    entry_remote: Option<Entry>,
}

/// This much movement of a PC's own mouse within MOVE_WINDOW counts as using it.
const USE_DISTANCE: i32 = 24;
const MOVE_WINDOW: Duration = Duration::from_millis(300);

/// Some time ago, without the panic Windows gives when that is before it was started.
fn long_ago() -> Instant {
    Instant::now().checked_sub(Duration::from_secs(10)).unwrap_or_else(Instant::now)
}

pub fn screen_bounds() -> Bounds {
    platform::virtual_bounds()
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let s = g.get_or_insert_with(|| State {
        mode: Mode::Local,
        last_jump: long_ago(),
        remote_down: HashSet::new(),
        probe_since: None,
        drag_out: None,
        pull_from: None,
        controlled_by: None,
        vpos: (0.0, 0.0),
        last_leave: long_ago(),
        held_keys: HashSet::new(),
        held_buttons: Vec::new(),
        remote_left: false,
        remote_probe: None,
        keys_to: None,
        active_here: true,
        return_pos: platform::primary_center(),
        travel: 0,
        last_local: None,
        entry_here: None,
        entry_remote: None,
    });
    f(s)
}

/// Keys that are really held down on this PC right now keep their release here. The
/// remembered set is checked against Windows, so a missed release can never make a key
/// (such as Del) stay on this PC later.
fn snapshot_pass_keys() {
    for i in 0..4 {
        let mut held = 0u64;
        let bits = LOCAL_DOWN[i].load(SeqCst);
        for b in 0..64 {
            if bits & (1u64 << b) != 0 {
                let vk = (i * 64 + b) as u32;
                if platform::key_down(vk) {
                    held |= 1u64 << b;
                }
            }
        }
        LOCAL_DOWN[i].store(held, SeqCst);
        PASS_KEYS[i].store(held, SeqCst);
    }
}

fn set_keys_to(s: &mut State, v: Option<usize>) {
    if v.is_some() && s.keys_to.is_none() && s.mode == Mode::Local {
        snapshot_pass_keys();
    }
    if v.is_none() {
        if let Some(old) = s.keys_to {
            release_remote_keys(s, old);
        }
    }
    s.keys_to = v;
    KEYS_TO.store(v.map_or(0, |x| x + 1), SeqCst);
}

/// The person used this PC's own mouse: keyboards type here, and a PC steering this
/// one lets go of it.
fn claim_active(s: &mut State) {
    if !core::core().settings().both_ways() {
        // One PC steers: using another PC's own mouse never takes control away from it.
        return;
    }
    if s.active_here && s.keys_to.is_none() && s.controlled_by.is_none() {
        return;
    }
    set_keys_to(s, None);
    s.active_here = true;
    s.controlled_by = None;
    net::broadcast(Msg::Active);
}

fn set_mode(s: &mut State, m: Mode) {
    s.mode = m;
    MODE.store(
        match m {
            Mode::Local => 0,
            Mode::Controlling(slot) => slot + 1,
        },
        SeqCst,
    );
}

fn set_drag_out(s: &mut State, v: Option<Vec<std::path::PathBuf>>) {
    DRAG_OUT.store(v.is_some(), SeqCst);
    s.drag_out = v;
}

fn set_pull(s: &mut State, v: Option<usize>) {
    PULL.store(v.is_some(), SeqCst);
    s.pull_from = v;
}

#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl Bounds {
    pub fn right(&self) -> i32 {
        self.left + self.width - 1
    }
    pub fn bottom(&self) -> i32 {
        self.top + self.height - 1
    }
    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x <= self.right() && y >= self.top && y <= self.bottom()
    }
    fn nearest(&self, x: i32, y: i32) -> (i32, i32) {
        (x.clamp(self.left, self.right()), y.clamp(self.top, self.bottom()))
    }
    fn y_ratio(&self, y: f64) -> f32 {
        (((y - self.top as f64) / (self.height.max(1) as f64)) as f32).clamp(0.0, 1.0)
    }
    fn y_from(&self, r: f32) -> f64 {
        self.top as f64 + (r as f64) * (self.height.max(1) - 1) as f64
    }
}

/// The monitor closest to a point.
fn monitor_near(mons: &[Bounds], x: i32, y: i32) -> Option<Bounds> {
    mons.iter().copied().min_by_key(|m| {
        let (nx, ny) = m.nearest(x, y);
        let (dx, dy) = ((nx - x) as i64, (ny - y) as i64);
        dx * dx + dy * dy
    })
}

/// Is this side of the monitor an outer side (no other monitor beside it there)?
fn open_side(mons: &[Bounds], m: &Bounds, side: Side) -> bool {
    !mons.iter().any(|o| {
        let beside = match side {
            Side::Left => o.right() < m.left,
            Side::Right => o.left > m.right(),
        };
        beside && o.top <= m.bottom() && o.bottom() >= m.top
    })
}

/// Which outer side the mouse is pushed against. `beyond` = only when the point is past
/// the last pixel, not on it.
fn pushed_side(mons: &[Bounds], x: i32, y: i32, beyond: bool) -> Option<Side> {
    if beyond && mons.iter().any(|m| m.contains(x, y)) {
        return None;
    }
    let m = monitor_near(mons, x, y)?;
    let past = if beyond { 1 } else { 0 };
    if x <= m.left - past && open_side(mons, &m, Side::Left) {
        Some(Side::Left)
    } else if x >= m.right() + past && open_side(mons, &m, Side::Right) {
        Some(Side::Right)
    } else {
        None
    }
}

/// Where the cursor comes in on a side: on a real monitor, `inset` pixels from its edge.
fn entry_point(mons: &[Bounds], side: Side, y: i32, inset: i32) -> (i32, i32) {
    let m = mons
        .iter()
        .filter(|m| open_side(mons, m, side))
        .min_by_key(|m| (m.nearest(m.left, y).1 - y).abs())
        .copied()
        .unwrap_or_else(platform::virtual_bounds);
    let x = if side == Side::Left { m.left + inset } else { m.right() - inset };
    (x, y.clamp(m.top, m.bottom()))
}

/// The neighbour of `from` on `side` in the left-to-right list, skipping empty and
/// unconnected places. Wraps around when "wrap mouse" is on.
fn neighbour(from: usize, side: Side) -> Option<usize> {
    let c = core::core();
    let s = c.settings();
    let my = s.my_slot();
    let usable = |i: usize| -> bool {
        if Some(i) == my {
            return true;
        }
        !s.machines[i].trim().is_empty() && c.link_connected(i)
    };
    let step: isize = if side == Side::Right { 1 } else { -1 };
    let mut i = from as isize;
    for _ in 0..SLOTS {
        i += step;
        if i < 0 || i >= SLOTS as isize {
            if !s.wrap_mouse {
                return None;
            }
            i = (i + SLOTS as isize) % SLOTS as isize;
        }
        let u = i as usize;
        if u == from {
            return None;
        }
        if usable(u) {
            return Some(u);
        }
    }
    None
}

fn opposite(side: Side) -> Side {
    match side {
        Side::Left => Side::Right,
        Side::Right => Side::Left,
    }
}

fn set_active(slot: Option<usize>) {
    *core::core().active_slot.lock().unwrap() = slot;
}

/// Give the mouse and keyboard to `slot`, entering it from `enter_side` at height `y`.
fn give_to(s: &mut State, slot: usize, enter_side: Side, y: f32) {
    if let Mode::Controlling(old) = s.mode {
        release_remote_keys(s, old);
        net::send(old, Msg::Release);
    } else {
        set_keys_to(s, None);
        s.return_pos = platform::cursor_pos();
        // Keys and the left button really down here are released here.
        snapshot_pass_keys();
        let left = platform::key_down(VK_LBUTTON);
        LEFT_DOWN.store(left, SeqCst);
        LEFT_PASS_UP.store(left && s.drag_out.is_none(), SeqCst);
    }
    let p = if s.drag_out.is_some() {
        // During a file drag the cursor waits over the catcher, so the release here
        // ends the drag on it instead of dropping the files somewhere on this PC.
        let c = platform::primary_center();
        crate::files::show_catcher(c.0, c.1);
        c
    } else {
        park_point(core::core().settings().hide_mouse)
    };
    PIN_X.store(p.0, SeqCst);
    PIN_Y.store(p.1, SeqCst);
    set_mode(s, Mode::Controlling(slot));
    platform::set_cursor(p.0, p.1);
    s.last_jump = Instant::now();
    s.active_here = false;
    s.entry_here = None;
    net::send(slot, Msg::Enter { side: enter_side, y });
    set_active(Some(slot));
}

/// Where this PC's cursor waits while another PC has control:
/// x = primary.Left + width/2; y = 4 with "hide mouse", else the middle.
fn park_point(hide_mouse: bool) -> (i32, i32) {
    let (cx, cy) = platform::primary_center();
    (cx, if hide_mouse { HIDE_MOUSE_Y } else { cy })
}

/// Bring control back to this PC with the cursor on `side` of the screen.
fn take_back(s: &mut State, side: Option<Side>, y: f32) {
    if let Mode::Controlling(old) = s.mode {
        release_remote_keys(s, old);
        net::send(old, Msg::Release);
    }
    let b = platform::virtual_bounds();
    const INSET: i32 = 2;
    let (x, yy) = match side {
        Some(side) => entry_point(&platform::monitors(), side, b.y_from(y) as i32, INSET),
        None => platform::primary_center(),
    };
    s.entry_here = side.and_then(|side| Entry::new(side, if side == Side::Left { x - INSET } else { x + INSET }));
    if s.drag_out.is_some() {
        set_drag_out(s, None);
        crate::files::hide_catcher();
    }
    set_mode(s, Mode::Local);
    platform::set_cursor(x, yy);
    s.last_jump = Instant::now();
    set_active(core::core().settings().my_slot());
    // The mouse came back here: keyboards on the other PCs type here again.
    s.active_here = false;
    claim_active(s);
}

/// The person picked up the mouse of the PC this one was steering: let go of it, put
/// this PC's cursor back where it left (a little inside the side), and let this
/// keyboard type over there.
fn let_go_to(s: &mut State, slot: usize) {
    release_remote_keys(s, slot);
    net::send(slot, Msg::Release);
    if s.drag_out.is_some() {
        set_drag_out(s, None);
        crate::files::hide_catcher();
    }
    let b = platform::virtual_bounds();
    let (mut x, y) = s.return_pos;
    if x <= b.left + 1 {
        x = b.left + 30;
    } else if x >= b.right() - 1 {
        x = b.right() - 30;
    }
    set_mode(s, Mode::Local);
    platform::set_cursor(x, y.clamp(b.top, b.bottom()));
    s.last_jump = Instant::now();
    s.active_here = false;
    set_keys_to(s, Some(slot));
    set_active(Some(slot));
    core::log(t("The other PC's own mouse was used: this mouse is back, and this keyboard types there", "상대 PC의 마우스가 움직여 이 마우스는 돌아왔고, 키보드는 상대 PC에 입력됩니다"));
}

fn release_remote_keys(s: &mut State, slot: usize) {
    for (vk, scan, extended) in s.remote_down.drain() {
        net::send(slot, Msg::Key { vk, scan, extended, down: false });
    }
}

/// Switch straight to place `n` (hotkey Ctrl+Alt+F1..F4).
fn switch_to_slot(s: &mut State, n: usize) {
    let c = core::core();
    let settings = c.settings();
    if !settings.may_steer(&core::this_machine_name()) {
        return;
    }
    let my = settings.my_slot();
    if Some(n) == my {
        if s.mode != Mode::Local {
            take_back(s, None, 0.5);
        }
    } else if n < SLOTS && c.link_connected(n) {
        give_to(s, n, Side::Left, 0.5);
    }
}

// ---- the worker: everything the hooks hand over ----

fn worker(rx: Receiver<HookEv>) {
    crate::system::raise_priority();
    let mut pending: Option<HookEv> = None;
    loop {
        let ev = match pending.take() {
            Some(e) => e,
            None => match rx.recv() {
                Ok(e) => e,
                Err(_) => return,
            },
        };
        // Moves that piled up are sent as one, so a fast mouse costs one message.
        let ev = match ev {
            HookEv::Move(mut dx, mut dy) => {
                while let Ok(next) = rx.try_recv() {
                    match next {
                        HookEv::Move(a, b) => {
                            dx += a;
                            dy += b;
                        }
                        other => {
                            pending = Some(other);
                            break;
                        }
                    }
                }
                HookEv::Move(dx, dy)
            }
            HookEv::LocalMove { mut x, mut y, mut travel, mut min_x, mut max_x } => {
                while let Ok(next) = rx.try_recv() {
                    match next {
                        HookEv::LocalMove { x: a, y: b, travel: t, min_x: lo, max_x: hi } => {
                            x = a;
                            y = b;
                            travel += t;
                            min_x = min_x.min(lo);
                            max_x = max_x.max(hi);
                        }
                        other => {
                            pending = Some(other);
                            break;
                        }
                    }
                }
                HookEv::LocalMove { x, y, travel, min_x, max_x }
            }
            other => other,
        };
        with(|s| handle(s, ev));
    }
}

fn handle(s: &mut State, ev: HookEv) {
    match ev {
        HookEv::Move(dx, dy) => {
            if let Mode::Controlling(slot) = s.mode {
                net::send(slot, Msg::MouseMove { dx, dy });
                // Something else moved this PC's cursor: put it back where it waits.
                let pin = (PIN_X.load(SeqCst), PIN_Y.load(SeqCst));
                if platform::cursor_pos() != pin {
                    platform::set_cursor(pin.0, pin.1);
                }
            }
        }
        HookEv::Button(button, down) => {
            if let Mode::Controlling(slot) = s.mode {
                net::send(slot, Msg::MouseButton { button, down });
            }
        }
        HookEv::Wheel(delta, horizontal) => {
            if let Mode::Controlling(slot) = s.mode {
                net::send(slot, Msg::Wheel { delta, horizontal });
            }
        }
        HookEv::LocalClick => {
            if s.mode == Mode::Local {
                claim_active(s);
            }
        }
        HookEv::Key { vk, scan, extended, down } => {
            let target = match s.mode {
                Mode::Controlling(slot) => Some(slot),
                Mode::Local => s.keys_to,
            };
            if let Some(slot) = target {
                let key = (vk as u16, scan as u16, extended);
                if down {
                    s.remote_down.insert(key);
                } else {
                    s.remote_down.remove(&key);
                }
                net::send(slot, Msg::Key { vk: key.0, scan: key.1, extended, down });
            }
        }
        HookEv::Hotkey(vk) => {
            if (VK_F1..VK_F1 + SLOTS as u32).contains(&vk) {
                switch_to_slot(s, (vk - VK_F1) as usize);
            } else if vk == VK_R {
                core::log(t("Reconnecting (Ctrl+Alt+R)", "다시 연결합니다 (Ctrl+Alt+R)"));
                if s.mode != Mode::Local {
                    take_back(s, None, 0.5);
                }
                let c = core::core();
                c.apply(c.settings_copy());
            }
        }
        HookEv::DragRelease => {
            if let (Mode::Controlling(slot), Some(items)) = (s.mode, s.drag_out.take()) {
                net::send(slot, Msg::DragHover { active: false });
                crate::files::send_files(slot, items);
            }
            set_drag_out(s, None);
        }
        HookEv::Pull => {
            if let Some(from) = s.pull_from.take() {
                crate::cursor::restore_if_copy();
                net::send(from, Msg::FileRequest);
            }
            set_pull(s, None);
        }
        HookEv::LocalMove { x, y, travel, min_x, max_x } => local_move(s, x, y, travel, min_x, max_x),
        HookEv::ForeignClick => {
            if s.mode != Mode::Local {
                take_back(s, None, 0.5);
                core::log(t(
                    "This PC was clicked by remote control or another program, so its mouse came back here",
                    "원격 제어나 다른 프로그램이 이 PC를 클릭해서 마우스를 이 PC로 되돌렸습니다",
                ));
            }
        }
    }
}

/// The physical mouse moved on this PC while it has control: switch at a side?
fn local_move(s: &mut State, x: i32, y: i32, travel: i32, min_x: i32, max_x: i32) {
    if s.mode != Mode::Local {
        return;
    }
    let mons = platform::monitors();
    // The farthest point toward each side counts, also when moves were handled together.
    let pushed = match pushed_side(&mons, min_x, y, false) {
        Some(Side::Left) => Some(Side::Left),
        _ => pushed_side(&mons, max_x, y, false).filter(|s| *s == Side::Right),
    };
    let depth = s.entry_here.map_or(0, |e| e.depth(min_x, max_x));
    let pushed = pushed.filter(|_| edge_guard(&mut s.entry_here, pushed, depth));
    if s.controlled_by.is_some() {
        // Both mice move this cursor; the other PC's movement goes on from here.
        let m = platform::monitors();
        let (px, py) = monitor_near(&m, x, y).map_or((x, y), |m| m.nearest(x, y));
        s.vpos = (px as f64, py as f64);
    }
    // Real use of this PC's own mouse (not desk jitter) makes this PC the active one.
    let now = Instant::now();
    if s.last_local.is_some_and(|t| now.duration_since(t) <= MOVE_WINDOW) {
        s.travel += travel;
    } else {
        s.travel = travel;
    }
    s.last_local = Some(now);
    if s.travel >= USE_DISTANCE {
        s.travel = 0;
        claim_active(s);
    }
    let c = core::core();
    let settings = c.settings();
    let allowed = match settings.easy_mouse {
        EasyMouse::Enable => true,
        EasyMouse::Ctrl => platform::key_down(VK_CTRL_KEYS[0]),
        EasyMouse::Shift => platform::key_down(VK_SHIFT_KEYS[0]),
        EasyMouse::Disable => false,
    };
    if !allowed || s.last_jump.elapsed() < JUMP_DEBOUNCE {
        return;
    }
    if !settings.may_steer(&core::this_machine_name()) {
        return;
    }
    let Some(my) = settings.my_slot() else { return };
    let b = platform::virtual_bounds();
    let Some(side) = pushed else {
        if s.probe_since.take().is_some() {
            crate::files::hide_catcher();
        }
        return;
    };
    if settings.block_corners && (y <= b.top + CORNER_BLOCK_PX || y >= b.bottom() - CORNER_BLOCK_PX) {
        return;
    }
    let Some(target) = neighbour(my, side) else { return };
    if target == my {
        return;
    }
    // Left button held at the side: maybe files are being dragged. Put the catcher
    // under the cursor and give the drag a moment to pass over it.
    // Ask Windows rather than trust a remembered state (a missed release must not make
    // every crossing wait for a drag).
    let left = platform::key_down(VK_LBUTTON);
    LEFT_DOWN.store(left, SeqCst);
    if left && settings.transfer_files && s.drag_out.is_none() {
        match s.probe_since {
            None => {
                crate::files::clear_drag();
                crate::files::show_catcher(x, y);
                s.probe_since = Some(Instant::now());
                return;
            }
            Some(t) => match crate::files::dragged() {
                Some(items) => {
                    core::log(tr!("Dragging {} item(s) to {}", "{}개 항목을 {}(으)로 끌고 있습니다", items.len(), settings.machines[target].trim()));
                    set_drag_out(s, Some(items));
                    s.probe_since = None;
                }
                None if t.elapsed() < DRAG_PROBE => return,
                None => {
                    crate::files::hide_catcher();
                    s.probe_since = None;
                }
            },
        }
    }
    let _ = x;
    give_to(s, target, opposite(side), b.y_ratio(y as f64));
    if s.drag_out.is_some() {
        // The other PC shows the "copy" cursor while the files hover over it.
        net::send(target, Msg::DragHover { active: true });
    }
    core::log(tr!("The mouse moved to {}", "마우스가 {}(으)로 넘어갔습니다", settings.machines[target].trim()));
}

// ---- messages from the other PCs ----

/// Let go of everything another PC is holding down on this one.
fn release_held(s: &mut State) {
    s.remote_left = false;
    for b in std::mem::take(&mut s.held_buttons) {
        platform::button(b, false);
    }
    for (vk, scan, extended) in std::mem::take(&mut s.held_keys) {
        platform::key(vk, scan, extended, false);
    }
}

/// Input that may only come from a PC that is allowed to steer this one. (Letting go of
/// a key or button is always fine, so nothing stays stuck when the direction changes.)
fn steers(msg: &Msg) -> bool {
    matches!(
        msg,
        Msg::Enter { .. }
            | Msg::MouseMove { .. }
            | Msg::Wheel { .. }
            | Msg::DragHover { active: true }
            | Msg::MouseButton { down: true, .. }
            | Msg::Key { down: true, .. }
    )
}

/// Who may steer changed (here or on another PC): stop what is no longer allowed.
pub fn on_control_changed() {
    let settings = core::core().settings();
    let may = settings.may_steer(&core::this_machine_name());
    let one_way = !settings.both_ways();
    with(|s| {
        if !may && s.mode != Mode::Local {
            take_back(s, None, 0.5);
        }
        if one_way {
            set_keys_to(s, None);
        }
        if let Some(by) = s.controlled_by {
            if !settings.may_steer(&settings.machines[by]) {
                s.controlled_by = None;
                release_held(s);
            }
        }
    })
}

pub fn on_remote(slot: usize, msg: Msg) {
    let settings = core::core().settings();
    let one_way = !settings.both_ways();
    if steers(&msg) && !settings.may_steer(&settings.machines[slot]) {
        if matches!(msg, Msg::Enter { .. }) {
            net::send(slot, Msg::Release);
        }
        return;
    }
    with(|s| match msg {
        Msg::Enter { side, y } => {
            s.controlled_by = Some(slot);
            let b = platform::virtual_bounds();
            const INSET: i32 = 1;
            let (x, y) = entry_point(&platform::monitors(), side, b.y_from(y) as i32, INSET);
            s.vpos = (x as f64, y as f64);
            s.entry_remote = Entry::new(side, if side == Side::Left { x - INSET } else { x + INSET });
            platform::move_abs(s.vpos.0 as i32, s.vpos.1 as i32);
            // If this PC was itself sending input elsewhere, stop.
            if let Mode::Controlling(other) = s.mode {
                release_remote_keys(s, other);
                set_mode(s, Mode::Local);
            }
            // The pointer is here now: this PC's own keyboard types here too.
            set_keys_to(s, None);
            s.active_here = true;
            set_active(core::core().settings().my_slot());
        }
        // With one PC steering, nobody's mouse takes the keyboard or control away.
        Msg::Active if one_way => {}
        Msg::Active => {
            // The person used place `slot`'s own mouse.
            s.active_here = false;
            if s.controlled_by == Some(slot) {
                s.controlled_by = None;
            }
            match s.mode {
                Mode::Controlling(c) if c == slot => let_go_to(s, slot),
                Mode::Controlling(_) => {}
                Mode::Local => set_keys_to(s, Some(slot)),
            }
        }
        Msg::Release => {
            crate::cursor::restore_if_copy();
            if s.controlled_by == Some(slot) {
                s.controlled_by = None;
            }
            // Whatever was held when control left is let go of here.
            release_held(s);
            if one_way && s.mode == Mode::Controlling(slot) {
                // That PC does not accept being steered from here.
                take_back(s, None, 0.5);
            }
        }
        Msg::MouseMove { dx, dy } => {
            s.controlled_by = Some(slot);
            let b = platform::virtual_bounds();
            let mons = platform::monitors();
            let (tx, ty) = ((s.vpos.0 + dx as f64) as i32, (s.vpos.1 + dy as f64) as i32);
            // Moving off the top or bottom is not a push against a side.
            let pushed = pushed_side(&mons, tx, ty.clamp(b.top, b.bottom()), true);
            let depth = s.entry_remote.map_or(0, |e| e.depth(tx, tx));
            let pushed = pushed.filter(|_| edge_guard(&mut s.entry_remote, pushed, depth));
            let (x, y) = monitor_near(&mons, tx, ty).map_or((tx, ty), |m| m.nearest(tx, ty));
            let (x, y) = (x as f64, y as f64);
            s.vpos = (x, y);
            platform::move_abs(x as i32, y as i32);
            if let Some(side) = pushed {
                // Dragging something off this PC? Let the drag pass over the catcher first.
                if s.remote_left && core::core().settings().transfer_files {
                    let nudge = |x: f64| if side == Side::Left { x + 2.0 } else { x - 2.0 };
                    match s.remote_probe {
                        None => {
                            crate::files::clear_drag();
                            crate::files::show_catcher(x as i32, y as i32);
                            s.remote_probe = Some(Instant::now());
                            platform::move_abs(nudge(x) as i32, y as i32);
                            platform::move_abs(x as i32, y as i32);
                            return;
                        }
                        Some(t) => match crate::files::dragged() {
                            Some(items) => {
                                net::send(slot, Msg::DragOffer { names: crate::files::names(&items) });
                                crate::files::set_offer(items);
                                s.remote_probe = None;
                            }
                            None if t.elapsed() < DRAG_PROBE => {
                                platform::move_abs(nudge(x) as i32, y as i32);
                                platform::move_abs(x as i32, y as i32);
                                return;
                            }
                            None => {
                                crate::files::hide_catcher();
                                s.remote_probe = None;
                            }
                        },
                    }
                }
                if s.last_leave.elapsed() >= JUMP_DEBOUNCE {
                    s.last_leave = Instant::now();
                    net::send(slot, Msg::Leave { side, y: b.y_ratio(y) });
                }
            } else if s.remote_probe.take().is_some() {
                crate::files::hide_catcher();
            }
        }
        Msg::MouseButton { button, down } => {
            if let Button::Left = button {
                s.remote_left = down;
            }
            s.held_buttons.retain(|b| *b != button);
            if down {
                s.held_buttons.push(button);
            }
            platform::button(button, down)
        }
        Msg::DragOffer { names } => {
            if s.mode == Mode::Controlling(slot) {
                core::log(tr!("Release the mouse on this PC to copy {} item(s)", "이 PC에서 마우스를 놓으면 {}개 항목을 복사합니다", names.len()));
                set_pull(s, Some(slot));
            }
        }
        Msg::DragHover { active } => {
            if active {
                crate::cursor::set_copy();
            } else {
                crate::cursor::restore_if_copy();
            }
        }
        Msg::Wheel { delta, horizontal } => platform::wheel(delta, horizontal),
        Msg::Key { vk, scan, extended, down } => {
            if down {
                s.held_keys.insert((vk, scan, extended));
            } else {
                s.held_keys.remove(&(vk, scan, extended));
            }
            platform::key(vk, scan, extended, down)
        }
        Msg::Leave { side, y } => {
            if s.mode != Mode::Controlling(slot) || s.last_jump.elapsed() < JUMP_DEBOUNCE {
                return;
            }
            let Some(next) = neighbour(slot, side) else { return };
            let my = core::core().settings().my_slot();
            if s.pull_from == Some(slot) {
                if Some(next) == my {
                    // End the drag over the other PC's catcher; the files come on release here.
                    net::send(slot, Msg::MouseButton { button: Button::Left, down: false });
                    crate::cursor::set_copy();
                } else {
                    set_pull(s, None);
                }
            }
            if Some(next) == my {
                take_back(s, Some(opposite(side)), y);
                core::log(t("The mouse is back on this PC", "마우스가 이 PC로 돌아왔습니다"));
            } else if next != slot {
                give_to(s, next, opposite(side), y);
            }
        }
        _ => {}
    })
}

pub fn on_link_lost(slot: usize) {
    crate::cursor::restore();
    with(|s| {
        if s.mode == Mode::Controlling(slot) {
            s.remote_down.clear();
            take_back(s, None, 0.5);
            core::log(t("The controlled PC went away; the mouse is back on this PC", "조종하던 PC의 연결이 끊겨 마우스가 이 PC로 돌아왔습니다"));
        }
        if s.pull_from == Some(slot) {
            set_pull(s, None);
        }
        if s.keys_to == Some(slot) {
            s.remote_down.clear();
            set_keys_to(s, None);
            s.active_here = true;
        }
        if s.controlled_by == Some(slot) {
            s.controlled_by = None;
        }
        release_held(s);
    })
}

pub fn start() {
    let (tx, rx) = channel();
    let _ = EVENTS.set(tx);
    std::thread::spawn(move || worker(rx));
    platform::start_hooks();
}

#[cfg(all(windows, not(feature = "testmode")))]
mod platform {
    use super::{hook_foreign_mouse, hook_key, hook_mouse, Bounds, MouseEv, INJECT_MARK};
    use crate::lang::tr;
    use crate::proto::Button;
    use std::mem::size_of;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
    use windows_sys::Win32::Foundation::{LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    /// When each hook last ran (any input, also injected), for the watchdog.
    static LAST_MOUSE: AtomicU32 = AtomicU32::new(0);
    static LAST_KEY: AtomicU32 = AtomicU32::new(0);
    /// Input newer than both hooks by this much means Windows dropped a hook.
    const WATCHDOG_SLACK_MS: u32 = 750;
    /// One reinstall order per hook. (With one shared mark, the hook that looked first
    /// cleared it, and the other one stayed dead for good.)
    static REDO_MOUSE: AtomicBool = AtomicBool::new(false);
    static REDO_KEY: AtomicBool = AtomicBool::new(false);
    /// This program moved the cursor itself (that does not call the hook).
    static MOVED_HERE: AtomicBool = AtomicBool::new(false);

    /// Every monitor's rectangle (asked again at most twice a second).
    pub fn monitors() -> Vec<Bounds> {
        static CACHE: Mutex<Option<(Instant, Vec<Bounds>)>> = Mutex::new(None);
        unsafe extern "system" fn add(_: HMONITOR, _: HDC, r: *mut RECT, out: LPARAM) -> i32 {
            let (r, out) = unsafe { (&*r, &mut *(out as *mut Vec<Bounds>)) };
            out.push(Bounds { left: r.left, top: r.top, width: r.right - r.left, height: r.bottom - r.top });
            1
        }
        let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((t, v)) = g.as_ref() {
            if t.elapsed() < Duration::from_millis(500) {
                return v.clone();
            }
        }
        let mut v: Vec<Bounds> = Vec::new();
        unsafe {
            EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(add), &mut v as *mut _ as LPARAM);
        }
        if v.is_empty() {
            v.push(virtual_bounds());
        }
        *g = Some((Instant::now(), v.clone()));
        v
    }

    pub fn virtual_bounds() -> Bounds {
        unsafe {
            Bounds {
                left: GetSystemMetrics(SM_XVIRTUALSCREEN),
                top: GetSystemMetrics(SM_YVIRTUALSCREEN),
                width: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
                height: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
            }
        }
    }

    pub fn primary_center() -> (i32, i32) {
        unsafe { (GetSystemMetrics(SM_CXSCREEN) / 2, GetSystemMetrics(SM_CYSCREEN) / 2) }
    }

    pub fn set_cursor(x: i32, y: i32) {
        MOVED_HERE.store(true, SeqCst);
        unsafe {
            SetCursorPos(x, y);
        }
    }

    /// Is this key (or mouse button) really down on this PC right now?
    pub fn key_down(vk: u32) -> bool {
        unsafe { GetAsyncKeyState(vk as i32) as u16 & 0x8000 != 0 }
    }

    pub fn cursor_pos() -> (i32, i32) {
        let mut p = POINT { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut p);
        }
        (p.x, p.y)
    }

    fn send_mouse(dx: i32, dy: i32, data: i32, flags: u32) {
        // On the lock screen the input goes through the agent (see secure.rs).
        if crate::secure::input_elsewhere() && crate::secure::mouse(dx, dy, data, flags) {
            return;
        }
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: INJECT_MARK },
            },
        };
        unsafe {
            SendInput(1, &input, size_of::<INPUT>() as i32);
        }
    }

    pub fn move_abs(x: i32, y: i32) {
        let b = virtual_bounds();
        let nx = ((x - b.left) as i64 * 65535 / (b.width - 1).max(1) as i64) as i32;
        let ny = ((y - b.top) as i64 * 65535 / (b.height - 1).max(1) as i64) as i32;
        send_mouse(nx, ny, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
    }

    pub fn button(b: Button, down: bool) {
        let (flag, data) = match (b, down) {
            (Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (Button::X1, true) => (MOUSEEVENTF_XDOWN, XBUTTON1 as i32),
            (Button::X1, false) => (MOUSEEVENTF_XUP, XBUTTON1 as i32),
            (Button::X2, true) => (MOUSEEVENTF_XDOWN, XBUTTON2 as i32),
            (Button::X2, false) => (MOUSEEVENTF_XUP, XBUTTON2 as i32),
        };
        send_mouse(0, 0, data, flag);
    }

    pub fn wheel(delta: i32, horizontal: bool) {
        send_mouse(0, 0, delta, if horizontal { MOUSEEVENTF_HWHEEL } else { MOUSEEVENTF_WHEEL });
    }

    pub fn key(vk: u16, scan: u16, extended: bool, down: bool) {
        let mut flags = 0;
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if crate::secure::input_elsewhere() && crate::secure::key(vk, scan, flags) {
            return;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: INJECT_MARK } },
        };
        unsafe {
            SendInput(1, &input, size_of::<INPUT>() as i32);
        }
    }

    unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            LAST_MOUSE.store(unsafe { GetTickCount() }, SeqCst);
            let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
            let foreign = info.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED) != 0;
            if info.dwExtraInfo != INJECT_MARK {
                let hi = (info.mouseData >> 16) as u16;
                let pt: POINT = info.pt;
                let ev = match wparam as u32 {
                    WM_MOUSEMOVE => Some(MouseEv::Move(pt.x, pt.y)),
                    WM_LBUTTONDOWN => Some(MouseEv::Button(Button::Left, true)),
                    WM_LBUTTONUP => Some(MouseEv::Button(Button::Left, false)),
                    WM_RBUTTONDOWN => Some(MouseEv::Button(Button::Right, true)),
                    WM_RBUTTONUP => Some(MouseEv::Button(Button::Right, false)),
                    WM_MBUTTONDOWN => Some(MouseEv::Button(Button::Middle, true)),
                    WM_MBUTTONUP => Some(MouseEv::Button(Button::Middle, false)),
                    WM_XBUTTONDOWN | WM_XBUTTONUP => {
                        let b = if hi == XBUTTON2 as u16 { Button::X2 } else { Button::X1 };
                        Some(MouseEv::Button(b, wparam as u32 == WM_XBUTTONDOWN))
                    }
                    WM_MOUSEWHEEL => Some(MouseEv::Wheel(hi as i16 as i32, false)),
                    WM_MOUSEHWHEEL => Some(MouseEv::Wheel(hi as i16 as i32, true)),
                    _ => None,
                };
                match ev {
                    Some(ev) if foreign => hook_foreign_mouse(ev),
                    Some(ev) if hook_mouse(ev) => return 1,
                    _ => {}
                }
            }
        }
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }

    unsafe extern "system" fn key_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            LAST_KEY.store(unsafe { GetTickCount() }, SeqCst);
            let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            // Keys typed by another program (remote desktop, a macro) stay on this PC.
            let foreign = info.flags & (LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED) != 0;
            if info.dwExtraInfo != INJECT_MARK && !foreign {
                let down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
                let extended = info.flags & LLKHF_EXTENDED != 0;
                if hook_key(info.vkCode, info.scanCode, extended, down) {
                    return 1;
                }
            }
        }
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }

    /// True when the system saw input that neither hook was called for.
    fn hook_missed_input() -> bool {
        let mut lii = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        if unsafe { GetLastInputInfo(&mut lii) } == 0 {
            return false;
        }
        let newest_hook = LAST_MOUSE.load(SeqCst).max(LAST_KEY.load(SeqCst));
        lii.dwTime.wrapping_sub(newest_hook) as i32 > WATCHDOG_SLACK_MS as i32
    }

    /// One hook on its own thread (so a slow mouse path can never delay keys),
    /// reinstalled by a once-a-second watchdog if Windows dropped it.
    fn run_hook(kind: i32, redo: &'static AtomicBool, proc_: unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT, name: (&'static str, &'static str)) {
        std::thread::spawn(move || unsafe {
            let name = || crate::lang::t(name.0, name.1);
            use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            let module = GetModuleHandleW(std::ptr::null());
            let mut hook = SetWindowsHookExW(kind, Some(proc_), module, 0);
            if hook.is_null() {
                crate::core::log({
                    let name = name();
                    tr!("Could not watch the {name}", "{name} 입력을 감지할 수 없습니다")
                });
            }
            SetTimer(std::ptr::null_mut(), 0, 1000, None);
            let mut last_note: u32 = 0;
            let mut last_pos = cursor_pos();
            let mut last_seen = LAST_MOUSE.load(SeqCst);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                if msg.message == WM_TIMER {
                    // On the lock screen no hook of the person's session is called.
                    if crate::secure::input_elsewhere() {
                        LAST_MOUSE.store(GetTickCount(), SeqCst);
                        LAST_KEY.store(GetTickCount(), SeqCst);
                        last_pos = cursor_pos();
                        last_seen = LAST_MOUSE.load(SeqCst);
                        continue;
                    }
                    if hook_missed_input() {
                        REDO_MOUSE.store(true, SeqCst);
                        REDO_KEY.store(true, SeqCst);
                        let now = GetTickCount();
                        LAST_MOUSE.store(now, SeqCst);
                        LAST_KEY.store(now, SeqCst);
                    }
                    if kind == WH_MOUSE_LL {
                        // While someone types, the check above can't see a dead mouse hook;
                        // a cursor that moves without the hook being called can.
                        let (pos, seen) = (cursor_pos(), LAST_MOUSE.load(SeqCst));
                        let moved_here = MOVED_HERE.swap(false, SeqCst);
                        if pos != last_pos && seen == last_seen && !moved_here {
                            redo.store(true, SeqCst);
                        }
                        last_pos = pos;
                        last_seen = seen;
                    }
                    if redo.swap(false, SeqCst) {
                        if !hook.is_null() {
                            UnhookWindowsHookEx(hook);
                        }
                        hook = SetWindowsHookExW(kind, Some(proc_), module, 0);
                        let now = GetTickCount();
                        if now.wrapping_sub(last_note) > 60_000 {
                            last_note = now;
                            crate::core::log({
                                let name = name();
                                tr!("Windows had stopped watching the {name}; it was restarted", "Windows가 중단한 {name} 감지를 다시 시작했습니다")
                            });
                        }
                    }
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });
    }

    pub fn start_hooks() {
        let now = unsafe { GetTickCount() };
        LAST_MOUSE.store(now, SeqCst);
        LAST_KEY.store(now, SeqCst);
        run_hook(WH_MOUSE_LL, &REDO_MOUSE, mouse_proc, ("mouse", "마우스"));
        run_hook(WH_KEYBOARD_LL, &REDO_KEY, key_proc, ("keyboard", "키보드"));
    }
}

/// No real mouse: other systems, and test builds (two copies on one PC). The cursor is
/// only remembered, and injected input is only written to the log.
#[cfg(any(not(windows), feature = "testmode"))]
mod platform {
    use super::Bounds;
    use crate::proto::Button;
    use std::sync::Mutex;
    static CURSOR: Mutex<(i32, i32)> = Mutex::new((960, 540));
    pub fn virtual_bounds() -> Bounds {
        Bounds { left: 0, top: 0, width: 1920, height: 1080 }
    }
    pub fn monitors() -> Vec<Bounds> {
        vec![virtual_bounds()]
    }
    pub fn primary_center() -> (i32, i32) {
        (960, 540)
    }
    pub fn set_cursor(x: i32, y: i32) {
        *CURSOR.lock().unwrap() = (x, y);
    }
    pub fn cursor_pos() -> (i32, i32) {
        *CURSOR.lock().unwrap()
    }
    pub fn key_down(_vk: u32) -> bool {
        false
    }
    pub fn move_abs(x: i32, y: i32) {
        set_cursor(x, y);
    }
    pub fn button(b: Button, down: bool) {
        crate::core::log(format!("INJECT button {b:?} {down}"));
    }
    pub fn wheel(_d: i32, _h: bool) {}
    pub fn key(vk: u16, _scan: u16, _e: bool, down: bool) {
        crate::core::log(format!("INJECT key {vk} {down}"));
    }
    pub fn start_hooks() {}
}

/// What a test build can ask and do.
#[cfg(feature = "testmode")]
pub mod testing {
    use super::*;
    /// The mouse moves by this much, as the hook would report it.
    pub fn move_mouse(dx: i32, dy: i32) {
        let (x, y) = platform::cursor_pos();
        if !hook_mouse(MouseEv::Move(x + dx, y + dy)) {
            let (x, y) = platform::virtual_bounds().nearest(x + dx, y + dy);
            platform::set_cursor(x, y);
        }
    }
    pub fn key(vk: u32, down: bool) -> bool {
        hook_key(vk, 0, false, down)
    }
    pub fn state() -> String {
        with(|s| format!("{:?} by={:?} cursor={:?}", s.mode, s.controlled_by, platform::cursor_pos()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(left: i32, top: i32, width: i32, height: i32) -> Bounds {
        Bounds { left, top, width, height }
    }

    #[test]
    fn only_outer_sides_lead_to_another_pc() {
        // 1920x1080 with 1280x1024 on its right.
        let m = [mon(0, 0, 1920, 1080), mon(1920, 0, 1280, 1024)];
        assert_eq!(pushed_side(&m, 3230, 500, false), Some(Side::Right));
        assert_eq!(pushed_side(&m, 3199, 500, false), Some(Side::Right));
        assert_eq!(pushed_side(&m, 3199, 500, true), None);
        assert_eq!(pushed_side(&m, 3200, 500, true), Some(Side::Right));
        assert_eq!(pushed_side(&m, -5, 500, false), Some(Side::Left));
        assert_eq!(pushed_side(&m, 1919, 500, false), None);
        // The strip where the second monitor is shorter is not a way out.
        assert_eq!(pushed_side(&m, 1925, 1060, false), None);
        let p = entry_point(&m, Side::Right, 1070, 2);
        assert_eq!(p, (3197, 1023));
    }

    #[test]
    fn a_wobble_at_the_edge_does_not_cross_back() {
        // Came in through the right side, whose last pixel is x = 1919.
        let mut e = Entry::new(Side::Right, 1919);
        let depth = |e: &Option<Entry>, x: i32| e.map_or(0, |e| e.depth(x, x));
        // A few pixels back against the side: stays.
        for x in [1919, 1921, 1922, 1920] {
            let d = depth(&e, x);
            assert!(!edge_guard(&mut e, Some(Side::Right), d), "x={x}");
        }
        // A real push goes through.
        let d = depth(&e, 1935);
        assert!(edge_guard(&mut e, Some(Side::Right), d));
        assert!(e.is_none());
        // Once well inside, the side works at a touch again.
        let mut e = Entry::new(Side::Right, 1919);
        let d = depth(&e, 1890);
        assert!(!edge_guard(&mut e, None, d));
        assert!(e.is_none());
        assert!(edge_guard(&mut e, Some(Side::Right), 0));
        // The other side is never held back.
        let mut e = Entry::new(Side::Right, 1919);
        assert!(edge_guard(&mut e, Some(Side::Left), 5));
        // Sliding along the side without pushing does not add up.
        let mut e = Entry::new(Side::Left, 0);
        for _ in 0..100 {
            assert!(!edge_guard(&mut e, Some(Side::Left), 0));
        }
    }

    #[test]
    fn a_narrow_monitor_above_a_wide_one_has_its_own_side() {
        let m = [mon(0, 0, 2560, 1440), mon(320, -1080, 1920, 1080)];
        assert_eq!(pushed_side(&m, 2245, -500, false), Some(Side::Right));
        assert_eq!(pushed_side(&m, 2245, 500, false), None);
        assert_eq!(entry_point(&m, Side::Left, -500, 1), (321, -500));
    }
}
