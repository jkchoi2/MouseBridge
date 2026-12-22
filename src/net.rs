// The link between the PCs. Every PC listens on the port, announces itself on the
// local network and dials the approved PCs in its row. There is no key to type: a new
// PC is approved with a click on the other PC's own screen (see pairing.rs), and from
// then on the pair reconnects by itself with a key only those two PCs know.

use crate::lang::{t, tr};
use crate::core::{self, LinkState, Nearby, PairAsk, SLOTS};
use crate::pairing;
use crate::proto::{intro_frame, plain_pieces, read_frame, read_intro, write_frame, Cipher, Intro, Joiner, Msg, FEATURES};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, sync_channel, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub const VERSION: u32 = 3;
const RECONNECT_EVERY: Duration = Duration::from_secs(3);
/// A PC that has not approved this one is asked less often, but never given up on.
const UNAPPROVED_EVERY: Duration = Duration::from_secs(30);
/// Two links to the same PC closer together than this were dialed by both PCs at once.
const SAME_TIME: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
const PING_EVERY: Duration = Duration::from_secs(2);
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the other PC's person has to click Allow.
pub const APPROVE_WAIT: Duration = Duration::from_secs(60);
/// How often this PC announces itself on the local network (UDP broadcast, same port).
const ANNOUNCE_EVERY: Duration = Duration::from_secs(3);
const ANNOUNCE_TAG: &[u8] = b"MBRG2";

/// Where other PCs were last heard from on the local network, by lower-case name.
static SEEN: OnceLock<Mutex<HashMap<String, IpAddr>>> = OnceLock::new();

fn seen() -> &'static Mutex<HashMap<String, IpAddr>> {
    SEEN.get_or_init(|| Mutex::new(HashMap::new()))
}

struct Link {
    id: u64,
    tx: Sender<Msg>,
    /// File pieces: a short queue, so mouse and keys always go out first.
    bulk: SyncSender<Msg>,
    /// Public identity of the PC that dialed, and when the link was made.
    dialer: [u8; 32],
    since: Instant,
}

static LINKS: OnceLock<Mutex<[Option<Link>; SLOTS]>> = OnceLock::new();
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn links() -> &'static Mutex<[Option<Link>; SLOTS]> {
    LINKS.get_or_init(|| Mutex::new(std::array::from_fn(|_| None)))
}

/// Send to one PC. Returns false when there is no live link to it.
pub fn send(slot: usize, msg: Msg) -> bool {
    let l = links().lock().unwrap();
    match &l[slot] {
        Some(link) => link.tx.send(msg).is_ok(),
        None => false,
    }
}

/// Send file data to one PC; waits while its queue is full. False when the link is gone.
pub fn send_bulk(slot: usize, msg: Msg) -> bool {
    let bulk = {
        let l = links().lock().unwrap();
        match &l[slot] {
            Some(link) => link.bulk.clone(),
            None => return false,
        }
    };
    bulk.send(msg).is_ok()
}

/// Send to every connected PC.
pub fn broadcast(msg: Msg) -> usize {
    let l = links().lock().unwrap();
    l.iter().flatten().filter(|link| link.tx.send(msg.clone()).is_ok()).count()
}

/// Is there a live link to this place right now?
pub fn is_live(slot: usize) -> bool {
    links().lock().unwrap()[slot].is_some()
}

pub fn start() {
    thread::spawn(listen);
    thread::spawn(dial_loop);
    thread::spawn(discovery);
}

fn current_port() -> u16 {
    core::core().settings().port
}

fn bind_ip() -> String {
    core::test_env("MB_BIND").unwrap_or_else(|| "0.0.0.0".into())
}

/// Both PCs may dial each other at the same moment. Each must then keep the same one of
/// the two links: the one dialed by the PC with the smaller public identity. An older
/// link is always replaced (the other PC would not dial if it still had it).
fn keep_existing(age: Duration, existing_dialer: &[u8; 32], new_dialer: &[u8; 32]) -> bool {
    age < SAME_TIME && existing_dialer < new_dialer
}

/// Show a state for a place, unless it has a live link or the row changed meanwhile.
fn mark(slot: usize, generation: u64, state: LinkState) {
    let l = links().lock().unwrap();
    if l[slot].is_none() && core::core().generation() == generation {
        core::core().set_link(slot, state);
    }
}

fn my_public() -> [u8; 32] {
    pairing::my_public(&core::core().settings().identity)
}

fn is_approved(name: &str, public: &[u8; 32]) -> bool {
    core::core().settings().paired_key(name) == Some(pairing::to_hex(public).as_str())
}

/// Announce this PC (name + public identity) and note the others.
fn discovery() {
    loop {
        let port = current_port();
        if let Ok(sock) = UdpSocket::bind((bind_ip().as_str(), port)) {
            announce_and_hear(sock, port);
        } else {
            thread::sleep(RECONNECT_EVERY);
        }
    }
}

/// Runs until the port is changed.
fn announce_and_hear(sock: UdpSocket, port: u16) {
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
    let me = core::this_machine_name();
    let mut last_announce: Option<Instant> = None;
    let mut buf = vec![0u8; 2048];
    while current_port() == port {
        if last_announce.is_none_or(|t| t.elapsed() >= ANNOUNCE_EVERY) {
            last_announce = Some(Instant::now());
            let nb = &me.as_bytes()[..me.len().min(255)];
            let mut pkt = ANNOUNCE_TAG.to_vec();
            pkt.extend_from_slice(&my_public());
            pkt.push(nb.len() as u8);
            pkt.extend_from_slice(nb);
            let _ = sock.send_to(&pkt, (Ipv4Addr::BROADCAST, port));
        }
        let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
        let t = ANNOUNCE_TAG.len();
        if n < t + 33 || &buf[..t] != ANNOUNCE_TAG {
            continue;
        }
        let mut public = [0u8; 32];
        public.copy_from_slice(&buf[t..t + 32]);
        let nl = buf[t + 32] as usize;
        if n < t + 33 + nl {
            continue;
        }
        let name = String::from_utf8_lossy(&buf[t + 33..t + 33 + nl]).to_string();
        if name.eq_ignore_ascii_case(&me) || name.trim().is_empty() {
            continue;
        }
        let ip = from.ip();
        seen().lock().unwrap().insert(name.to_lowercase(), ip);
        let c = core::core();
        if is_approved(&name, &public) {
            if slot_for(&name, Some(from)).is_none() {
                c.add_machine(&name);
            }
        } else {
            c.nearby.lock().unwrap().insert(name.to_lowercase(), Nearby { name, ip, seen: Instant::now() });
        }
    }
}

fn listen() {
    loop {
        let port = current_port();
        let listener = match TcpListener::bind((bind_ip().as_str(), port)) {
            Ok(l) => l,
            Err(e) => {
                let mut g = core::core().port_error.lock().unwrap();
                if g.is_none() {
                    core::log(tr!("Cannot open port {port}: {e}", "포트 {port}을(를) 열 수 없습니다: {e}"));
                }
                *g = Some(tr!("Another program is using port {port}, so other PCs cannot connect to this one.", "포트 {port}을(를) 다른 프로그램이 쓰고 있어 다른 PC의 연결을 받을 수 없습니다."));
                drop(g);
                // Keep trying: the other program may be closed later.
                thread::sleep(RECONNECT_EVERY);
                continue;
            }
        };
        *core::core().port_error.lock().unwrap() = None;
        core::log(tr!("Waiting for connections on port {port}", "포트 {port}에서 연결을 기다립니다"));
        let _ = listener.set_nonblocking(true);
        while current_port() == port {
            match listener.accept() {
                Ok((stream, peer)) => {
                    let _ = stream.set_nonblocking(false);
                    thread::spawn(move || {
                        run_link(stream, None, Some(peer), false);
                    });
                }
                Err(_) => thread::sleep(Duration::from_millis(100)),
            }
        }
    }
}

/// Places being dialed right now, so slow attempts never pile up into several links.
static DIALING: [AtomicBool; SLOTS] = [const { AtomicBool::new(false) }; SLOTS];

fn dial_loop() {
    let mut last_try: [Option<Instant>; SLOTS] = [None; SLOTS];
    loop {
        let c = core::core();
        let s = c.settings();
        let my = s.my_slot();
        for slot in 0..SLOTS {
            let name = s.machines[slot].trim().to_string();
            if name.is_empty() || Some(slot) == my || links().lock().unwrap()[slot].is_some() {
                continue;
            }
            let unapproved = c.links.lock().unwrap()[slot] == LinkState::NeedsApproval;
            if unapproved && last_try[slot].is_some_and(|t| t.elapsed() < UNAPPROVED_EVERY) {
                continue;
            }
            if DIALING[slot].swap(true, Ordering::SeqCst) {
                continue;
            }
            last_try[slot] = Some(Instant::now());
            let port = s.port;
            thread::spawn(move || {
                struct Done(usize);
                impl Drop for Done {
                    fn drop(&mut self) {
                        DIALING[self.0].store(false, Ordering::SeqCst);
                    }
                }
                let _done = Done(slot);
                dial(Some(slot), name, port, false);
            });
        }
        thread::sleep(RECONNECT_EVERY);
    }
}

/// The person pressed Connect for this PC (a name or an IP address).
pub fn request_pair(target: String) {
    let port = current_port();
    *core::core().pair_status.lock().unwrap() = Some(tr!("Connecting to {target}…", "{target}에 연결하는 중…"));
    thread::spawn(move || dial(None, target, port, true));
}

fn dial(slot: Option<usize>, name: String, port: u16, pair: bool) {
    let c = core::core();
    let generation = c.generation();
    let mut tried: Vec<SocketAddr> = Vec::new();
    let attempt = |addrs: Vec<SocketAddr>, tried: &mut Vec<SocketAddr>| -> bool {
        for addr in addrs {
            if tried.contains(&addr) {
                continue;
            }
            tried.push(addr);
            if let Ok(stream) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
                if run_link(stream, slot, Some(addr), pair) {
                    return true;
                }
            }
        }
        false
    };
    if let Some(peers) = core::test_env("MB_PEERS") {
        // NAME=ip,NAME=ip
        let ip = peers.split(',').filter_map(|p| p.split_once('=')).find(|(n, _)| n.eq_ignore_ascii_case(&name)).and_then(|(_, ip)| ip.parse().ok());
        if let Some(ip) = ip {
            attempt(vec![SocketAddr::new(ip, port)], &mut tried);
            return;
        }
    }
    // Where it was heard or connected last, then what Windows says about the name.
    let mut known: Vec<SocketAddr> = Vec::new();
    if let Some(ip) = seen().lock().unwrap().get(&name.to_lowercase()) {
        known.push(SocketAddr::new(*ip, port));
    }
    if let Some(p) = c.settings().paired.iter().find(|p| p.name.eq_ignore_ascii_case(&name)) {
        if let Ok(ip) = p.last_ip.parse() {
            known.push(SocketAddr::new(ip, port));
        }
    }
    if attempt(known, &mut tried) {
        return;
    }
    let mut looked_up: Vec<SocketAddr> = (name.as_str(), port).to_socket_addrs().map(|a| a.collect()).unwrap_or_default();
    looked_up.sort_by_key(|a| !a.is_ipv4());
    if attempt(looked_up, &mut tried) {
        return;
    }
    let found = !tried.is_empty();
    if let Some(s) = slot {
        mark(s, generation, LinkState::Unreachable(if found { t("no answer", "응답 없음") } else { t("PC not found", "PC를 찾을 수 없음") }.into()));
    }
    if pair {
        *c.pair_status.lock().unwrap() = Some(if found {
            tr!("{name} does not answer. Check that Mouse Bridge is running on that PC and that [Allow in firewall] was pressed there.", "{name}이(가) 응답하지 않습니다. 그 PC에서 새 버전의 Mouse Bridge가 실행 중인지, [방화벽 허용]을 눌렀는지 확인해 주세요.")
        } else {
            tr!("{name} was not found on the network. Please check the IP address.", "{name}을(를) 네트워크에서 찾지 못했습니다. IP 주소를 확인해 주세요.")
        });
    }
}

fn same_subnet(peer: IpAddr) -> bool {
    // Same intranet NNN.NNN.*.* as one of this PC's addresses.
    let IpAddr::V4(p) = peer else { return true };
    if p.is_loopback() {
        return true;
    }
    let probe = UdpSocket::bind("0.0.0.0:0").and_then(|s| {
        s.connect((p, 9))?;
        s.local_addr()
    });
    match probe {
        Ok(SocketAddr::V4(me)) => me.ip().octets()[..2] == p.octets()[..2],
        _ => true,
    }
}

fn slot_for(name: &str, peer: Option<SocketAddr>) -> Option<usize> {
    let s = core::core().settings();
    let my = s.my_slot();
    for (i, m) in s.machines.iter().enumerate() {
        if Some(i) != my && !m.trim().is_empty() && m.trim().eq_ignore_ascii_case(name.trim()) {
            return Some(i);
        }
    }
    let ip = peer?.ip();
    for (i, m) in s.machines.iter().enumerate() {
        if Some(i) == my || m.trim().is_empty() {
            continue;
        }
        if m.trim().parse::<IpAddr>().ok() == Some(ip) {
            return Some(i);
        }
    }
    None
}

/// Ask the person on this PC; wait for the click.
fn ask_person(name: &str, ip: &str, code: &str) -> bool {
    let (tx, rx) = channel();
    {
        // One question per PC, and never a pile of them.
        let asks = core::core().asks.lock().unwrap();
        if asks.len() >= 3 || asks.iter().any(|a| a.name == name) {
            return false;
        }
    }
    core::core().asks.lock().unwrap().push_back(PairAsk {
        name: name.to_string(),
        ip: ip.to_string(),
        code: code.to_string(),
        reply: tx,
    });
    crate::tray::show_window();
    let ok = rx.recv_timeout(APPROVE_WAIT).unwrap_or(false);
    core::core().asks.lock().unwrap().retain(|a| a.name != name);
    ok
}

/// Run one connection until it ends. False = this was not the PC we were looking for
/// (another program, or another PC now has that address), so other addresses are tried.
fn run_link(stream: TcpStream, dialed_slot: Option<usize>, peer: Option<SocketAddr>, pair: bool) -> bool {
    let c = core::core();
    let generation = c.generation();
    let settings = c.settings();
    let dialed = pair || dialed_slot.is_some();
    let set_status = |m: String| {
        if pair {
            *core::core().pair_status.lock().unwrap() = Some(m);
        }
    };
    if settings.same_subnet_only {
        if let Some(p) = peer {
            if !same_subnet(p.ip()) {
                core::log(tr!("Refused {} (not on the same network)", "{} 연결을 거절했습니다 (같은 네트워크가 아님)", p.ip()));
                set_status(t("Not connected: that PC is not on the same network. You can change this in Settings.", "같은 네트워크의 PC가 아니어서 연결하지 않았습니다. 설정에서 바꿀 수 있습니다.").into());
                return true;
            }
        }
    }
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(READ_TIMEOUT));
    let Ok(mut reader) = stream.try_clone() else { return true };
    let mut writer = stream;
    let ip = peer.map(|p| p.ip().to_string()).unwrap_or_default();

    // 1. Introductions (not secret: name and public identity).
    let me = core::this_machine_name();
    let mine = Intro::Hello { name: me.clone(), public: my_public(), pair, version: VERSION };
    if write_frame(&mut writer, &intro_frame(&mine)).is_err() {
        return false;
    }
    let Some(Intro::Hello { name, public, pair: they_ask, version }) = read_intro(&mut reader) else {
        return false;
    };
    if name.eq_ignore_ascii_case(&me) {
        set_status(t("That is this PC's own address. Please type the other PC's IP address.", "이 PC 자신의 주소입니다. 다른 PC의 IP 주소를 넣어 주세요.").into());
        return true;
    }
    if version != VERSION {
        let m = tr!("{name} runs a different version of Mouse Bridge. Please use the same new version on both PCs.", "{name}의 Mouse Bridge 버전이 다릅니다. 두 PC 모두 같은 새 버전으로 바꿔 주세요.");
        set_status(m.clone());
        *c.version_alert.lock().unwrap() = Some(m);
        if let Some(s) = dialed_slot {
            mark(s, generation, LinkState::Unreachable(t("different version", "버전이 다름").into()));
        }
        return true;
    }
    if let Some(s) = dialed_slot {
        // The address may belong to another PC by now.
        let wanted = settings.machines[s].trim();
        if wanted.parse::<IpAddr>().is_err() && !wanted.eq_ignore_ascii_case(&name) {
            return false;
        }
    }
    let key = pairing::link_key(&settings.identity, &public);
    let code = pairing::code(&key);
    let public_hex = pairing::to_hex(&public);

    // 2. Approval. Both PCs say whether the other one is approved, so a link that just
    // breaks is never mistaken for a refusal.
    let mut approved = is_approved(&name, &public);
    if they_ask && !approved {
        approved = ask_person(&name, &ip, &code);
        if approved {
            c.approve(&name, &public_hex);
        } else {
            core::log(tr!("Did not allow {name}", "{name}의 연결 요청을 허용하지 않았습니다"));
        }
    }
    if write_frame(&mut writer, &intro_frame(&Intro::Answer { ok: approved || pair })).is_err() {
        return true;
    }
    if pair {
        set_status(tr!("Press [Allow] on {name}. Both screens show this number: {code}", "{name} 화면에서 '허용'을 눌러 주세요. 두 화면의 확인 숫자: {code}"));
        let _ = reader.set_read_timeout(Some(APPROVE_WAIT + Duration::from_secs(5)));
    }
    let answer = read_intro(&mut reader);
    let _ = reader.set_read_timeout(Some(READ_TIMEOUT));
    let Some(Intro::Answer { ok: they_approve }) = answer else {
        set_status(tr!("The connection to {name} broke. Please try again.", "{name}과(와) 연결하는 중에 끊겼습니다. 다시 눌러 주세요."));
        return true;
    };
    if pair && they_approve {
        if !approved {
            c.approve(&name, &public_hex);
            approved = true;
        }
        c.claim_main();
        set_status(tr!("Connected to {name}.", "{name}에 연결되었습니다."));
    } else if pair {
        set_status(tr!("{name} did not allow the connection.", "{name}에서 연결을 허용하지 않았습니다."));
    }
    if !approved || !they_approve {
        if let Some(s) = slot_for(&name, peer) {
            mark(s, generation, LinkState::NeedsApproval);
        }
        if !approved {
            c.nearby.lock().unwrap().insert(
                name.to_lowercase(),
                Nearby { name: name.clone(), ip: peer.map(|p| p.ip()).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)), seen: Instant::now() },
            );
        }
        return true;
    }

    // 3. Sealed link with the key only this pair knows.
    let cipher = Cipher::from_bytes(&key);
    if write_frame(&mut writer, &cipher.seal(&Msg::Hello { name: me, version: FEATURES })).is_err() {
        return true;
    }
    let Ok(first) = read_frame(&mut reader) else { return true };
    // Version 0.5.0 says 3 here and gets big messages whole.
    let parts = match cipher.open(&first) {
        Some(Msg::Hello { version, .. }) => version >= 4,
        _ => {
            core::log(tr!("Closed the link to {name}: the encryption keys do not match", "{name}과(와) 암호가 맞지 않아 연결을 끊었습니다"));
            return true;
        }
    };
    // Only now is it certain who this is.
    if let Some(p) = peer {
        seen().lock().unwrap().insert(name.to_lowercase(), p.ip());
        c.note_ip(&name, &ip);
    }
    let slot = match slot_for(&name, peer) {
        Some(s) => s,
        None => match c.add_machine(&name) {
            Some(s) => s,
            None => {
                core::log(tr!("Cannot add {name}: all 4 places are taken", "4자리가 모두 차서 {name}을(를) 추가할 수 없습니다"));
                return true;
            }
        },
    };
    if let Some(d) = dialed_slot.filter(|d| *d != slot) {
        if settings.machines[d].trim().parse::<IpAddr>().is_ok() {
            // This IP address is the same PC as the one listed by name.
            c.clear_place(d);
        }
    }
    let dialer = if dialed { my_public() } else { public };

    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = channel::<Msg>();
    let (btx, brx) = sync_channel::<Msg>(8);
    let fresh = {
        let mut l = links().lock().unwrap();
        if c.generation() != generation {
            // The row changed while connecting: this place may be another PC's now.
            return true;
        }
        if l[slot].as_ref().is_some_and(|k| keep_existing(k.since.elapsed(), &k.dialer, &dialer)) {
            return true;
        }
        let old = l[slot].replace(Link { id, tx, bulk: btx, dialer, since: Instant::now() });
        c.set_link(slot, LinkState::Connected);
        old.is_none()
    };
    if !fresh {
        // The other PC started over; it no longer knows it was being steered.
        crate::input::on_link_lost(slot);
        crate::files::on_link_lost(slot);
    }
    *c.version_alert.lock().unwrap() = None;
    // A place typed as an IP gets the PC's real name, and both PCs compare
    // arrangements so they agree which side leads where.
    c.rename_machine(slot, &name);
    c.settle_control(&name);
    {
        let s = c.settings();
        send(slot, Msg::Layout { order: s.order(), stamp: s.layout_stamp, control: s.control.clone() });
    }
    if fresh {
        core::log(tr!("Connected to {name} ({ip})", "{name}에 연결되었습니다 ({ip})"));
    }

    let wstream = writer.try_clone().ok();
    let wcipher = Cipher::from_bytes(&key);
    let writer_thread = thread::spawn(move || {
        crate::system::raise_priority();
        let mut last_sent = Instant::now();
        // Parts of a big message (a large copied image), sent between mouse messages.
        let mut pieces: VecDeque<Vec<u8>> = VecDeque::new();
        loop {
            if core::core().generation() != generation {
                break;
            }
            // Mouse and keys first, then one piece of a big message, then one file piece,
            // then wait briefly for any of them.
            let msg = match rx.try_recv() {
                Ok(m) => Some(m),
                Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) if !pieces.is_empty() => None,
                Err(TryRecvError::Empty) => match brx.try_recv() {
                    Ok(m) => Some(m),
                    Err(_) => match rx.recv_timeout(Duration::from_millis(15)) {
                        Ok(m) => Some(m),
                        Err(RecvTimeoutError::Timeout) => {
                            if last_sent.elapsed() < PING_EVERY {
                                continue;
                            }
                            Some(Msg::Ping)
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    },
                },
            };
            let plain = match msg {
                Some(m) => {
                    let mut p = plain_pieces(&m, parts);
                    let first = p.remove(0);
                    pieces.extend(p);
                    first
                }
                None => pieces.pop_front().unwrap_or_default(),
            };
            last_sent = Instant::now();
            if write_frame(&mut writer, &wcipher.seal_plain(&plain)).is_err() {
                break;
            }
        }
        let _ = writer.shutdown(Shutdown::Both);
    });

    crate::system::raise_priority();
    let mut joiner = Joiner::default();
    loop {
        if c.generation() != generation {
            break;
        }
        let Ok(frame) = read_frame(&mut reader) else { break };
        match cipher.open(&frame) {
            Some(Msg::Ping) | Some(Msg::Hello { .. }) => {}
            Some(Msg::Part { last, bytes }) => match joiner.add(last, bytes) {
                Ok(Some(m)) => crate::dispatch(slot, m),
                Ok(None) => {}
                Err(()) => break,
            },
            Some(m) => crate::dispatch(slot, m),
            None => break,
        }
    }
    if let Some(w) = wstream {
        let _ = w.shutdown(Shutdown::Both);
    }
    let gone = {
        let mut l = links().lock().unwrap();
        if l[slot].as_ref().map(|k| k.id) == Some(id) {
            l[slot] = None;
            if c.generation() == generation {
                c.set_link(slot, LinkState::Connecting);
            }
            true
        } else {
            false
        }
    };
    if gone {
        if c.generation() == generation {
            core::log(tr!("Lost the link to {name}; reconnecting by itself", "{name} 연결이 끊겼습니다. 자동으로 다시 연결합니다"));
        }
        crate::input::on_link_lost(slot);
        crate::files::on_link_lost(slot);
    }
    let _ = writer_thread.join();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_pcs_keep_the_same_link_when_dialing_at_once() {
        let (a, b) = ([1u8; 32], [2u8; 32]);
        let now = Duration::from_millis(50);
        // Whatever order the two links are finished in, the one dialed by `a` stays.
        for order in [[a, b], [b, a]] {
            let mut kept = order[0];
            if !keep_existing(now, &kept, &order[1]) {
                kept = order[1];
            }
            assert_eq!(kept, a);
        }
        // A PC that was restarted gets in at once, whoever dials.
        assert!(!keep_existing(Duration::from_secs(6), &a, &b));
    }
}
