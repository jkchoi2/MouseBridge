// Shared settings and state used by the window, the network link, the input hooks
// and the clipboard watcher. See docs/DESIGN.md for the rules.

use crate::lang::{t, tr, Lang};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

pub const SLOTS: usize = 4;
/// Not 15100/15101: the original Mouse without Borders listens there.
pub const DEFAULT_PORT: u16 = 15110;
const OLD_DEFAULT_PORT: u16 = 15100;
const CONFIG_VERSION: u32 = 2;

/// Who may steer whom. Shared by all connected PCs (sent with the arrangement).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
pub enum Control {
    /// Nobody chose yet: the PC whose name sorts first steers (the same answer on every PC).
    #[default]
    Unset,
    /// Only this PC steers the others.
    OneWay(String),
    BothWays,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum EasyMouse {
    Enable,
    Ctrl,
    Shift,
    Disable,
}

/// A PC this PC has approved (by a click on its own screen). Its public identity is
/// remembered, so it reconnects by itself from then on. Nothing expires.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Paired {
    pub name: String,
    pub public: String,
    /// Where it was last connected, for reconnecting when its name can't be looked up.
    #[serde(default)]
    pub last_ip: String,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Settings {
    /// Names (or IP addresses) of the computers, left to right. One of them is this PC.
    pub machines: [String; SLOTS],
    /// This PC's own secret identity, made once on first start (no key to type, no expiry).
    pub identity: String,
    /// PCs approved for sharing.
    pub paired: Vec<Paired>,
    pub port: u16,
    pub language: Lang,
    pub share_clipboard: bool,
    pub share_images: bool,
    /// Drag files and folders to another PC (original option "Transfer file").
    pub transfer_files: bool,
    pub wrap_mouse: bool,
    pub block_corners: bool,
    /// Park this PC's cursor at the top edge while another PC has control (else the centre).
    pub hide_mouse: bool,
    pub easy_mouse: EasyMouse,
    pub same_subnet_only: bool,
    pub show_status: bool,
    pub keep_running_when_closed: bool,
    /// Start (in the tray) when Windows starts.
    pub start_with_windows: bool,
    /// When the left-to-right order was last set by the person (0 = never).
    pub layout_stamp: u64,
    pub control: Control,
    /// 0 in files written before this field existed.
    #[serde(default)]
    pub config_version: u32,
    /// The administrator mode (with the lock screen service) was offered once already.
    #[serde(default)]
    pub admin_offered: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let me = this_machine_name();
        Settings {
            machines: [me, String::new(), String::new(), String::new()],
            identity: crate::pairing::new_identity(),
            paired: Vec::new(),
            port: DEFAULT_PORT,
            language: Lang::English,
            share_clipboard: true,
            share_images: true,
            transfer_files: true,
            wrap_mouse: false,
            block_corners: false,
            hide_mouse: true,
            easy_mouse: EasyMouse::Enable,
            same_subnet_only: false,
            show_status: true,
            keep_running_when_closed: true,
            start_with_windows: true,
            layout_stamp: 0,
            control: Control::Unset,
            config_version: CONFIG_VERSION,
            admin_offered: false,
        }
    }
}

impl Settings {
    pub fn my_slot(&self) -> Option<usize> {
        let me = this_machine_name();
        self.machines.iter().position(|m| m.trim().eq_ignore_ascii_case(&me))
    }
    /// The PCs in the row, left to right, without empty places.
    pub fn order(&self) -> Vec<String> {
        self.machines.iter().map(|m| m.trim().to_string()).filter(|m| !m.is_empty()).collect()
    }
    /// The one PC that steers the others, or None when every PC may.
    pub fn main_pc(&self) -> Option<String> {
        let order = self.order();
        match &self.control {
            Control::BothWays => return None,
            Control::OneWay(n) => {
                if let Some(m) = order.iter().find(|m| m.eq_ignore_ascii_case(n)) {
                    return Some(m.clone());
                }
            }
            Control::Unset => {}
        }
        if order.len() < 2 {
            return None;
        }
        order.into_iter().min_by_key(|m| m.to_lowercase())
    }
    /// May the PC called `name` steer other PCs?
    pub fn may_steer(&self, name: &str) -> bool {
        self.main_pc().is_none_or(|m| m.eq_ignore_ascii_case(name.trim()))
    }
    pub fn both_ways(&self) -> bool {
        self.main_pc().is_none()
    }
    fn next_stamp(&self) -> u64 {
        // Never older than the arrangement it replaces, even if this PC's clock is behind.
        now_ms().max(self.layout_stamp + 1)
    }
    /// Bring settings saved by an older version up to date.
    fn migrate(&mut self, me: &str) {
        if self.config_version < 2 && self.port == OLD_DEFAULT_PORT {
            self.port = DEFAULT_PORT;
        }
        self.config_version = CONFIG_VERSION;
        if !self.machines.iter().any(|m| m.trim().eq_ignore_ascii_case(me)) {
            // This PC was renamed, or the file is from another PC.
            let i = self.machines.iter().position(|m| m.trim().is_empty()).unwrap_or(SLOTS - 1);
            self.machines[i] = me.to_string();
        }
    }
    pub fn paired_key(&self, name: &str) -> Option<&str> {
        self.paired.iter().find(|p| p.name.eq_ignore_ascii_case(name)).map(|p| p.public.as_str())
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn this_machine_name() -> String {
    if let Some(n) = test_env("MB_NAME") {
        return n;
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "THIS-PC".to_string())
}

/// Overrides for running two copies on one PC; only in builds made for testing.
pub fn test_env(name: &str) -> Option<String> {
    if cfg!(feature = "testmode") { std::env::var(name).ok() } else { None }
}

pub fn data_dir() -> PathBuf {
    if let Some(d) = test_env("MB_HOME") {
        return PathBuf::from(d);
    }
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("MouseBridge")
}

fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

/// The window size the person chose, kept apart from the settings (it is only about looks).
pub const DEFAULT_WINDOW: [f32; 2] = [600.0, 585.0];
pub const MIN_WINDOW: [f32; 2] = [520.0, 300.0];

fn window_path() -> PathBuf {
    data_dir().join("window.json")
}

pub fn load_window_size() -> [f32; 2] {
    let text = std::fs::read_to_string(window_path()).unwrap_or_default();
    parse_window_size(&text).unwrap_or(DEFAULT_WINDOW)
}

fn parse_window_size(text: &str) -> Option<[f32; 2]> {
    let [w, h] = serde_json::from_str::<[f32; 2]>(text).ok()?;
    (w.is_finite() && h.is_finite()).then(|| [w.max(MIN_WINDOW[0]), h.max(MIN_WINDOW[1])])
}

pub fn save_window_size(size: [f32; 2]) {
    let _ = std::fs::create_dir_all(data_dir());
    if let Ok(t) = serde_json::to_string(&size) {
        let _ = std::fs::write(window_path(), t);
    }
}

pub fn load_settings(save_default: bool) -> Settings {
    let p = settings_path();
    let mut s = match std::fs::read_to_string(&p) {
        Ok(text) => serde_json::from_str::<Settings>(&text).unwrap_or_else(|_| {
            // Keep the unreadable file instead of silently overwriting it.
            if save_default {
                let _ = std::fs::copy(&p, p.with_extension("bad.json"));
            }
            Settings::default()
        }),
        Err(_) => Settings::default(),
    };
    s.migrate(&this_machine_name());
    // Test copies stay off the port of a real copy running on the same PC.
    if let Some(p) = test_env("MB_PORT").and_then(|p| p.parse().ok()) {
        s.port = p;
    }
    if !crate::pairing::identity_ok(&s.identity) {
        s.identity = crate::pairing::new_identity();
    }
    if save_default {
        save_settings(&s);
    }
    s
}

pub fn save_settings(s: &Settings) {
    let p = settings_path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(s) {
        // Written beside the old file and swapped in, so a power cut can't leave half a
        // file (which would forget the approved PCs).
        static SAVING: Mutex<()> = Mutex::new(());
        let _one = SAVING.lock();
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum LinkState {
    Empty,
    ThisPc,
    Connecting,
    Connected,
    NeedsApproval,
    Unreachable(String),
}

impl LinkState {
    pub fn label(&self) -> String {
        match self {
            LinkState::Empty => t("Empty", "비어 있음").into(),
            LinkState::ThisPc => t("This PC", "이 PC").into(),
            LinkState::Connecting => t("Connecting…", "연결 중…").into(),
            LinkState::Connected => t("Connected", "연결됨").into(),
            LinkState::NeedsApproval => t("Needs [Allow]", "[허용]이 필요함").into(),
            LinkState::Unreachable(e) => tr!("Not connected ({e})", "연결 안 됨 ({e})"),
        }
    }
}

/// A PC heard on the local network that is not approved yet.
#[derive(Clone, Debug)]
pub struct Nearby {
    pub name: String,
    pub ip: IpAddr,
    pub seen: Instant,
}

/// Another PC asked to connect; the person answers with a click on this PC.
pub struct PairAsk {
    pub name: String,
    pub ip: String,
    pub code: String,
    pub reply: Sender<bool>,
}

pub struct Core {
    /// Read on every mouse event, so it is shared, not copied.
    pub settings: RwLock<Arc<Settings>>,
    /// Bumped on Apply so every link reconnects with the new names.
    pub generation: AtomicU64,
    /// Bumped whenever settings change in the background (a PC added or approved).
    pub revision: AtomicU64,
    pub links: Mutex<[LinkState; SLOTS]>,
    /// Which slot currently has the mouse and keyboard (as seen from this PC).
    pub active_slot: Mutex<Option<usize>>,
    pub log: Mutex<VecDeque<String>>,
    pub nearby: Mutex<HashMap<String, Nearby>>,
    pub asks: Mutex<VecDeque<PairAsk>>,
    /// Progress of a Connect this PC started ("waiting for …", "… declined").
    pub pair_status: Mutex<Option<String>>,
    /// Problems shown at the top of the window until they are gone.
    pub port_error: Mutex<Option<String>>,
    pub version_alert: Mutex<Option<String>>,
    pub clip_alert: Mutex<Option<String>>,
    /// The original program, or an older copy of this one, is running and fights for the mouse.
    pub original_running: AtomicBool,
    pub old_copy_running: AtomicBool,
    /// A program with more rights was in front, which hides the mouse from this one.
    pub admin_front: AtomicBool,
    pub started: Instant,
    pub screenshot_mode: bool,
}

static CORE: OnceLock<Arc<Core>> = OnceLock::new();

fn link_states(s: &Settings) -> [LinkState; SLOTS] {
    let my = s.my_slot();
    std::array::from_fn(|i| {
        if Some(i) == my {
            LinkState::ThisPc
        } else if s.machines[i].trim().is_empty() {
            LinkState::Empty
        } else {
            LinkState::Connecting
        }
    })
}

pub fn init(settings: Settings, screenshot_mode: bool) -> Arc<Core> {
    let my = settings.my_slot();
    let core = Arc::new(Core {
        links: Mutex::new(link_states(&settings)),
        settings: RwLock::new(Arc::new(settings)),
        generation: AtomicU64::new(0),
        revision: AtomicU64::new(0),
        active_slot: Mutex::new(my),
        log: Mutex::new(VecDeque::new()),
        nearby: Mutex::new(HashMap::new()),
        asks: Mutex::new(VecDeque::new()),
        pair_status: Mutex::new(None),
        port_error: Mutex::new(None),
        version_alert: Mutex::new(None),
        clip_alert: Mutex::new(None),
        original_running: AtomicBool::new(false),
        old_copy_running: AtomicBool::new(false),
        admin_front: AtomicBool::new(false),
        started: Instant::now(),
        screenshot_mode,
    });
    let _ = CORE.set(core.clone());
    core
}

pub fn core() -> &'static Arc<Core> {
    CORE.get().expect("core not initialised")
}

pub fn log(msg: impl Into<String>) {
    let Some(c) = CORE.get() else { return };
    let secs = c.started.elapsed().as_secs();
    let line = format!("[{:02}:{:02}:{:02}] {}", secs / 3600, (secs / 60) % 60, secs % 60, msg.into());
    if !c.screenshot_mode {
        log_to_file(&line);
    }
    let mut l = c.log.lock().unwrap();
    l.push_back(line);
    while l.len() > 300 {
        l.pop_front();
    }
}

/// The same lines go to log.txt, so a problem can be looked at after a restart.
/// (What was copied or typed is never logged.)
fn log_to_file(line: &str) {
    use std::io::Write;
    static FILE: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();
    let f = FILE.get_or_init(|| {
        let p = data_dir().join("log.txt");
        let _ = std::fs::create_dir_all(data_dir());
        if std::fs::metadata(&p).is_ok_and(|m| m.len() > 1_000_000) {
            let _ = std::fs::rename(&p, p.with_extension("old.txt"));
        }
        Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(p).ok())
    });
    if let Ok(mut g) = f.lock() {
        if let Some(f) = g.as_mut() {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// What to do with another PC's arrangement: None = keep ours, else the order, stamp and
/// control to use. Both PCs always settle on the same result.
fn merge_layout(mine: &Settings, me: &str, sender: &str, order: &[String], stamp: u64, control: &Control) -> Option<(Vec<String>, u64, Control)> {
    if order.len() > SLOTS || !order.iter().any(|m| m.eq_ignore_ascii_case(me)) {
        return None;
    }
    let same_order = |a: &[String], b: &[String]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y));
    if same_order(order, &mine.order()) && *control == mine.control {
        return None;
    }
    let newer = stamp > mine.layout_stamp || (stamp == mine.layout_stamp && sender.to_lowercase() < me.to_lowercase());
    if !newer {
        return None;
    }
    let mut out = order.to_vec();
    let mut control = control.clone();
    let mut added = false;
    // Keep approved PCs that only this side knows, at the end.
    for m in mine.order() {
        if !out.iter().any(|o| o.eq_ignore_ascii_case(&m)) && out.len() < SLOTS && mine.paired_key(&m).is_some() {
            out.push(m);
            added = true;
        }
    }
    if control == Control::Unset && mine.control != Control::Unset {
        control = mine.control.clone();
        added = true;
    }
    // A result that differs from what was sent is a newer arrangement of its own;
    // with the same stamp the two PCs would keep correcting each other forever.
    Some((out, if added { stamp + 1 } else { stamp }, control))
}

impl Core {
    pub fn settings(&self) -> Arc<Settings> {
        self.settings.read().unwrap().clone()
    }
    /// A copy to change and hand to `apply`.
    pub fn settings_copy(&self) -> Settings {
        (**self.settings.read().unwrap()).clone()
    }
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
    pub fn apply(&self, s: Settings) {
        save_settings(&s);
        crate::tray::set_autostart(s.start_with_windows);
        *self.links.lock().unwrap() = link_states(&s);
        *self.active_slot.lock().unwrap() = s.my_slot();
        *self.settings.write().unwrap() = Arc::new(s);
        self.generation.fetch_add(1, Ordering::SeqCst);
    }
    fn change(&self, f: impl FnOnce(&mut Settings)) -> Arc<Settings> {
        let s = {
            let mut g = self.settings.write().unwrap();
            f(Arc::make_mut(&mut g));
            g.clone()
        };
        save_settings(&s);
        self.revision.fetch_add(1, Ordering::SeqCst);
        s
    }
    /// Put a PC into the row (next to this PC if there is room) unless it is there.
    pub fn add_machine(&self, name: &str) -> Option<usize> {
        let s = self.settings();
        if let Some(i) = s.machines.iter().position(|m| m.trim().eq_ignore_ascii_case(name.trim())) {
            return Some(i);
        }
        let my = s.my_slot().unwrap_or(0);
        let order: Vec<usize> = (my + 1..SLOTS).chain((0..my).rev()).collect();
        let slot = order.into_iter().find(|&i| s.machines[i].trim().is_empty())?;
        self.change(|s| s.machines[slot] = name.trim().to_string());
        self.set_link(slot, LinkState::Connecting);
        log(tr!("Added {name} in place {}", "{name}을(를) {}번 자리에 추가했습니다", slot + 1));
        Some(slot)
    }
    pub fn approve(&self, name: &str, public: &str) {
        self.change(|s| {
            s.paired.retain(|p| !p.name.eq_ignore_ascii_case(name));
            s.paired.push(Paired { name: name.to_string(), public: public.to_string(), last_ip: String::new() });
        });
        self.nearby.lock().unwrap().remove(&name.to_lowercase());
        if let Some(i) = self.settings().machines.iter().position(|m| m.trim().eq_ignore_ascii_case(name)) {
            self.set_link(i, LinkState::Connecting);
        }
        log(tr!("{name} is allowed. The two PCs will reconnect by themselves from now on", "{name}을(를) 허용했습니다. 앞으로 두 PC는 자동으로 연결됩니다"));
    }
    pub fn forget(&self, name: &str) {
        let s = self.change(|s| {
            s.paired.retain(|p| !p.name.eq_ignore_ascii_case(name));
            for m in s.machines.iter_mut() {
                if m.trim().eq_ignore_ascii_case(name) {
                    m.clear();
                }
            }
        });
        *self.links.lock().unwrap() = link_states(&s);
        self.generation.fetch_add(1, Ordering::SeqCst);
        log(tr!("{name} was removed", "{name} 연결을 해제했습니다"));
    }
    /// Save options that don't change who is connected, without reconnecting.
    pub fn save_options(&self, s: Settings) {
        crate::tray::set_autostart(s.start_with_windows);
        // Only the options: a PC approved a moment ago must not be overwritten.
        let mut guard = self.settings.write().unwrap();
        let g = Arc::make_mut(&mut guard);
        g.language = s.language;
        g.share_clipboard = s.share_clipboard;
        g.share_images = s.share_images;
        g.transfer_files = s.transfer_files;
        g.wrap_mouse = s.wrap_mouse;
        g.block_corners = s.block_corners;
        g.hide_mouse = s.hide_mouse;
        g.easy_mouse = s.easy_mouse;
        g.same_subnet_only = s.same_subnet_only;
        g.show_status = s.show_status;
        g.keep_running_when_closed = s.keep_running_when_closed;
        g.start_with_windows = s.start_with_windows;
        save_settings(&g);
    }

    /// Choose who steers, and tell the other PCs. Nothing reconnects.
    pub fn set_control(&self, control: Control) {
        self.change(|s| {
            s.layout_stamp = s.next_stamp();
            s.control = control;
        });
        self.send_layout();
        crate::input::on_control_changed();
    }

    /// The person pressed Connect here: unless someone chose already, this PC steers.
    pub fn claim_main(&self) {
        let me = this_machine_name();
        if self.settings().control == Control::Unset {
            self.change(|s| {
                s.layout_stamp = s.next_stamp();
                s.control = Control::OneWay(me);
            });
            crate::input::on_control_changed();
        }
    }

    /// Two PCs linked and nobody chose who steers (settings from an older version, or the
    /// steering PC was removed): the first name of these two, the same answer on both. A
    /// PC that is only listed but gone must never be picked, or nobody could steer.
    pub fn settle_control(&self, other: &str) {
        let s = self.settings();
        let known = match &s.control {
            Control::Unset => false,
            Control::OneWay(n) => s.order().iter().any(|m| m.eq_ignore_ascii_case(n)),
            Control::BothWays => true,
        };
        if known {
            return;
        }
        let me = this_machine_name();
        let main = if me.to_lowercase() < other.to_lowercase() { me } else { other.to_string() };
        // The stamp stays: a direction somebody really chose still wins.
        self.change(|s| s.control = Control::OneWay(main));
        crate::input::on_control_changed();
    }

    pub fn send_layout(&self) {
        let s = self.settings();
        crate::net::broadcast(crate::proto::Msg::Layout { order: s.order(), stamp: s.layout_stamp, control: s.control.clone() });
    }

    /// Remember where an approved PC was reached.
    pub fn note_ip(&self, name: &str, ip: &str) {
        let known = self.settings().paired.iter().any(|p| p.name.eq_ignore_ascii_case(name) && p.last_ip == ip);
        if !known {
            self.change(|s| {
                for p in s.paired.iter_mut().filter(|p| p.name.eq_ignore_ascii_case(name)) {
                    p.last_ip = ip.to_string();
                }
            });
        }
    }

    /// Put the PCs in this left-to-right order and reconnect so every link matches
    /// its place. `stamp` tells which arrangement is newer.
    fn set_order(&self, order: Vec<String>, stamp: u64, control: Control) {
        let mut s = self.settings_copy();
        let mut machines: [String; SLOTS] = std::array::from_fn(|_| String::new());
        for (i, m) in order.into_iter().take(SLOTS).enumerate() {
            machines[i] = m;
        }
        s.machines = machines;
        s.layout_stamp = stamp;
        s.control = control;
        self.apply(s);
        self.revision.fetch_add(1, Ordering::SeqCst);
        crate::input::on_control_changed();
    }

    /// The person rearranged the PCs here: keep it and tell the other PCs.
    pub fn arrange(&self, order: Vec<String>) {
        let s = self.settings();
        let (stamp, control) = (s.next_stamp(), s.control.clone());
        // Sent before reconnecting; after reconnecting both PCs swap arrangements
        // again anyway, and the newer one wins.
        crate::net::broadcast(crate::proto::Msg::Layout { order: order.clone(), stamp, control: control.clone() });
        self.set_order(order, stamp, control);
        log(t("The arrangement was saved and sent to the other PCs", "화면 배치를 저장하고 다른 PC에도 보냈습니다"));
    }

    /// Another PC sent its arrangement: take it if it is newer (on a tie the PC whose
    /// name sorts first wins, so both always end up the same).
    pub fn on_layout(&self, from: usize, order: Vec<String>, stamp: u64, control: Control) {
        let s = self.settings();
        let sender = s.machines[from].trim().to_string();
        let Some((order, new_stamp, control)) = merge_layout(&s, &this_machine_name(), &sender, &order, stamp, &control) else {
            return;
        };
        let moved = order.len() != s.order().len() || order.iter().zip(s.order()).any(|(a, b)| !a.eq_ignore_ascii_case(&b));
        log(tr!("Using the arrangement and control direction from {sender}", "{sender}의 화면 배치와 조종 방향을 적용했습니다"));
        if moved {
            // Links belong to places in the row, so they reconnect (and swap arrangements again).
            self.set_order(order, new_stamp, control);
        } else {
            self.change(|s| {
                s.layout_stamp = new_stamp;
                s.control = control;
            });
            if new_stamp != stamp {
                self.send_layout();
            }
            crate::input::on_control_changed();
        }
    }

    /// A place typed as an IP address gets the PC's real name once it is known.
    pub fn rename_machine(&self, slot: usize, name: &str) {
        let s = self.settings();
        if s.machines[slot].trim().eq_ignore_ascii_case(name) || name.trim().is_empty() {
            return;
        }
        self.change(|s| s.machines[slot] = name.trim().to_string());
    }

    /// Empty a place that turned out to be a second entry for a PC already in the row.
    pub fn clear_place(&self, slot: usize) {
        self.change(|s| s.machines[slot].clear());
        self.set_link(slot, LinkState::Empty);
    }

    pub fn set_link(&self, slot: usize, state: LinkState) {
        self.links.lock().unwrap()[slot] = state;
    }
    pub fn link_connected(&self, slot: usize) -> bool {
        crate::net::is_live(slot) && self.links.lock().unwrap()[slot] == LinkState::Connected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(order: &[&str], stamp: u64, control: Control) -> Settings {
        let mut s = Settings { layout_stamp: stamp, control, ..Settings::default() };
        s.machines = std::array::from_fn(|i| order.get(i).map(|m| m.to_string()).unwrap_or_default());
        s.paired = order.iter().map(|m| Paired { name: m.to_string(), public: String::new(), last_ip: String::new() }).collect();
        s
    }

    /// Swap arrangements like two connected PCs do, until nothing changes.
    fn settle(a: &mut Settings, an: &str, b: &mut Settings, bn: &str) {
        for _ in 0..10 {
            let (oa, sa, ca) = (a.order(), a.layout_stamp, a.control.clone());
            let (ob, sb, cb) = (b.order(), b.layout_stamp, b.control.clone());
            let ra = merge_layout(a, an, bn, &ob, sb, &cb);
            let rb = merge_layout(b, bn, an, &oa, sa, &ca);
            if ra.is_none() && rb.is_none() {
                assert_eq!(a.order(), b.order());
                assert_eq!(a.main_pc(), b.main_pc());
                return;
            }
            for (s, r) in [(&mut *a, ra), (&mut *b, rb)] {
                if let Some((o, st, c)) = r {
                    s.machines = std::array::from_fn(|i| o.get(i).cloned().unwrap_or_default());
                    s.layout_stamp = st;
                    s.control = c;
                }
            }
        }
        panic!("the two PCs never agree: {:?} {:?}", a.order(), b.order());
    }

    #[test]
    fn arrangements_always_settle() {
        let one = |n: &str| Control::OneWay(n.into());
        for (oa, sa, ca, ob, sb, cb) in [
            (vec!["A", "B"], 0, Control::Unset, vec!["B", "A"], 0, Control::Unset),
            (vec!["A", "OLD", "B"], 5, Control::Unset, vec!["B", "A"], 9, one("B")),
            (vec!["A", "OLD", "B"], 0, one("A"), vec!["B", "A"], 0, Control::Unset),
            (vec!["A", "B", "X"], 7, one("A"), vec!["B", "A", "Y"], 7, Control::BothWays),
            (vec!["A", "B", "X", "Z"], 1, one("A"), vec!["B", "A", "Y", "W"], 3, one("B")),
        ] {
            settle(&mut set(&oa, sa, ca), "A", &mut set(&ob, sb, cb), "B");
        }
    }

    #[test]
    fn one_way_lets_only_the_main_pc_steer() {
        let s = set(&["B", "A"], 1, Control::OneWay("a".into()));
        assert!(s.may_steer("A") && !s.may_steer("B"));
        let s = set(&["B", "A"], 1, Control::BothWays);
        assert!(s.may_steer("A") && s.may_steer("B"));
        // Nobody chose: the first name, on both PCs; also when the main PC was removed.
        assert_eq!(set(&["LAPTOP", "DESKTOP"], 0, Control::Unset).main_pc().unwrap(), "DESKTOP");
        assert_eq!(set(&["B", "A"], 0, Control::OneWay("GONE".into())).main_pc().unwrap(), "A");
    }

    #[test]
    fn window_size_is_read_safely() {
        assert_eq!(parse_window_size("[640.0,470.0]"), Some([640.0, 470.0]));
        assert_eq!(parse_window_size("[10.0,10.0]"), Some(MIN_WINDOW));
        assert_eq!(parse_window_size(""), None);
        assert_eq!(parse_window_size("[null,5]"), None);
    }

    #[test]
    fn old_settings_move_to_the_new_port() {
        let load = |t: &str| {
            let mut s: Settings = serde_json::from_str(t).unwrap();
            s.migrate("ME");
            s
        };
        let s = load(r#"{"machines":["ME","B","",""],"port":15100,"paired":[{"name":"B","public":"00"}]}"#);
        assert_eq!((s.port, s.control.clone(), s.paired.len()), (DEFAULT_PORT, Control::Unset, 1));
        assert_eq!(load(r#"{"port":20000}"#).port, 20000);
        assert_eq!(load(r#"{"port":15100,"config_version":2}"#).port, 15100);
        assert!(load(r#"{"machines":["OLDNAME","B","",""]}"#).order().contains(&"ME".to_string()));
    }
}
