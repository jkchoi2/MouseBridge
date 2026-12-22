// Test builds only: a copy without window, mouse or clipboard, driven by lines on
// standard input. Two of these on one PC exercise the real network link.

use crate::core::{self, Control};
use std::io::BufRead;

pub fn run() {
    if std::env::var("MB_LANG").as_deref() == Ok("ko") {
        crate::lang::set(crate::lang::Lang::Korean);
    }
    core::init(core::load_settings(true), false);
    crate::net::start();
    crate::input::start();
    std::thread::spawn(|| loop {
        // Requests are answered as the person would; "deny" in MB_ANSWER refuses.
        if let Some(a) = core::core().asks.lock().unwrap().pop_front() {
            let _ = a.reply.send(std::env::var("MB_ANSWER").as_deref() != Ok("deny"));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    });
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let w: Vec<&str> = line.split_whitespace().collect();
        let n = |i: usize| w.get(i).and_then(|x| x.parse::<i32>().ok()).unwrap_or(0);
        let c = core::core();
        match w.first().copied() {
            Some("pair") => crate::net::request_pair(w[1].to_string()),
            Some("move") => crate::input::testing::move_mouse(n(1), n(2)),
            Some("key") => println!("swallowed={}", crate::input::testing::key(n(1) as u32, n(2) == 1)),
            Some("both") => c.set_control(Control::BothWays),
            Some("main") => c.set_control(Control::OneWay(w[1].to_string())),
            Some("order") => c.arrange(w[1..].iter().map(|s| s.to_string()).collect()),
            Some("port") => {
                let mut s = c.settings_copy();
                s.port = n(1) as u16;
                c.apply(s);
            }
            // A big message (like a large copied image) to place n(1), n(2) bytes long.
            Some("big") => {
                let names = vec!["x".repeat(n(2).max(0) as usize)];
                println!("sent={}", crate::net::send(n(1) as usize, crate::proto::Msg::DragOffer { names }));
            }
            Some("send") => crate::files::send_files(n(1) as usize, vec![w[2].into()]),
            Some("state") => {
                let s = c.settings();
                println!(
                    "STATE order={:?} main={:?} links={:?} input={} status={:?} port_error={:?}",
                    s.order(),
                    s.main_pc(),
                    c.links.lock().unwrap(),
                    crate::input::testing::state(),
                    c.pair_status.lock().unwrap(),
                    c.port_error.lock().unwrap()
                );
            }
            Some("show") => crate::files::show_received(w[1].into(), w[2..].iter().map(|n| std::path::Path::new(w[1]).join(n)).collect()),
            Some("quit") => return,
            _ => println!("?"),
        }
    }
}
