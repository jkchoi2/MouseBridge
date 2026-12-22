// The window, in plain Korean: connect another PC by IP or name, arrange the screens
// with a picture and one "swap sides" button, a few options, and an activity log.
// Everything saves at once; there is no Apply button.

use crate::lang::{t, tr, Lang};
use crate::core::{self, Control, EasyMouse, LinkState, Settings};
use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, Vec2};
use std::path::PathBuf;

const BG: Color32 = Color32::from_rgb(0x1b, 0x24, 0x33);
const PANEL: Color32 = Color32::from_rgb(0x24, 0x30, 0x44);
const CARD: Color32 = Color32::from_rgb(0x2c, 0x3a, 0x52);
const ACCENT: Color32 = Color32::from_rgb(0x3d, 0x9b, 0xe9);
const OK: Color32 = Color32::from_rgb(0x4c, 0xc3, 0x7a);
const WARN: Color32 = Color32::from_rgb(0xf0, 0xb4, 0x3c);
const BAD: Color32 = Color32::from_rgb(0xe8, 0x5c, 0x5c);
const MUTED: Color32 = Color32::from_rgb(0x9d, 0xab, 0xc2);

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Connect,
    Settings,
    Activity,
}

pub struct BridgeApp {
    draft: Settings,
    port_text: String,
    tab: Tab,
    connect_to: String,
    _tray: Option<crate::tray::Tray>,
    screenshot: Option<PathBuf>,
    frames: u32,
    shot_requested: bool,
    /// Started with Windows: hide to the tray after the first frame.
    hide_on_start: bool,
    tray_tried: std::time::Instant,
    /// Result of the last press on the firewall button.
    firewall_note: Option<bool>,
    /// The message about administrator programs was put away.
    admin_seen: bool,
    /// Window size on disk, and a new size that has not been still for long enough yet.
    saved_size: Vec2,
    new_size: Option<(Vec2, std::time::Instant)>,
}

impl BridgeApp {
    pub fn new(cc: &eframe::CreationContext<'_>, screenshot: Option<String>, start_hidden: bool) -> Self {
        setup_style(&cc.egui_ctx);
        let draft = core::core().settings_copy();
        BridgeApp {
            port_text: draft.port.to_string(),
            draft,
            tab: match std::env::args().skip_while(|a| a != "--tab").nth(1).as_deref() {
                Some("settings") => Tab::Settings,
                Some("activity") => Tab::Activity,
                _ => Tab::Connect,
            },
            connect_to: String::new(),
            _tray: if screenshot.is_none() { crate::tray::create() } else { None },
            screenshot: screenshot.map(PathBuf::from),
            frames: 0,
            shot_requested: false,
            hide_on_start: start_hidden,
            tray_tried: std::time::Instant::now(),
            firewall_note: None,
            admin_seen: false,
            saved_size: core::load_window_size().into(),
            new_size: None,
        }
    }
}

fn setup_style(ctx: &egui::Context) {
    // Malgun Gothic first, so Korean text looks even; egui's own font fills the rest.
    #[cfg(windows)]
    {
        if let Ok(bytes) = std::fs::read("C:\\Windows\\Fonts\\malgun.ttf") {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert("malgun".into(), std::sync::Arc::new(egui::FontData::from_owned(bytes)));
            fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "malgun".into());
            fonts.families.entry(egui::FontFamily::Monospace).or_default().push("malgun".into());
            ctx.set_fonts(fonts);
        }
    }
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = PANEL;
    v.extreme_bg_color = Color32::from_rgb(0x14, 0x1b, 0x27);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(0x3a, 0x4c, 0x6b);
    v.widgets.inactive.bg_fill = Color32::from_rgb(0x3a, 0x4c, 0x6b);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x46, 0x5c, 0x80);
    v.widgets.active.weak_bg_fill = ACCENT;
    v.selection.bg_fill = ACCENT;
    v.hyperlink_color = ACCENT;
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = Vec2::new(6.0, 4.0);
        s.spacing.button_padding = Vec2::new(9.0, 3.0);
        for (style, font) in s.text_styles.iter_mut() {
            if matches!(style, egui::TextStyle::Body | egui::TextStyle::Button) {
                font.size = 13.0;
            }
        }
    });
}

fn admin_hint() -> &'static str {
    t(
        "Windows asks for permission once. Mouse Bridge is then copied to Program Files and always runs as administrator. A PC that may control this one can then use administrator windows here, too.",
        "Windows가 한 번 확인을 묻습니다. 이후 Mouse Bridge는 Program Files에 복사되어 항상 관리자 권한으로 실행됩니다. 이 PC를 조종할 수 있는 PC는 이 PC의 관리자 권한 창도 다룰 수 있게 됩니다.",
    )
}

fn status_color(st: &LinkState) -> Color32 {
    match st {
        LinkState::Connected => OK,
        LinkState::ThisPc => ACCENT,
        LinkState::Connecting | LinkState::NeedsApproval => WARN,
        LinkState::Unreachable(_) => BAD,
        LinkState::Empty => MUTED,
    }
}

fn big_button(text: &str, fill: Color32) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_string()).size(13.5).strong().color(Color32::WHITE))
        .fill(fill)
        .corner_radius(CornerRadius::same(6))
        .min_size(Vec2::new(0.0, 26.0))
}

fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.label(RichText::new(title).size(14.0).strong().color(Color32::WHITE));
    egui::Frame::new().fill(PANEL).corner_radius(CornerRadius::same(8)).inner_margin(9.0).show(ui, |ui| {
        ui.set_width(ui.available_width());
        add(ui);
    });
    ui.add_space(5.0);
}

impl eframe::App for BridgeApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = &ui.ctx().clone();
        // Keep drawing while unfocused (and refresh the link states shown).
        ctx.request_repaint_after(std::time::Duration::from_millis(if self.screenshot.is_some() { 16 } else { 500 }));

        if ctx.input(|i| i.viewport().close_requested())
            && core::core().settings().keep_running_when_closed
            && self.screenshot.is_none()
        {
            // Like the original: closing hides the window to the tray icon.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if self._tray.is_none() || !crate::tray::hide_window() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
        }
        self.handle_screenshot(ctx);
        self.remember_size(ctx);
        if self._tray.is_none() && self.screenshot.is_none() && self.tray_tried.elapsed().as_secs() >= 2 {
            // Right after sign-in the taskbar may not be ready yet.
            self.tray_tried = std::time::Instant::now();
            self._tray = crate::tray::create();
        }
        if self.hide_on_start && self._tray.is_some() && crate::tray::hide_window() {
            self.hide_on_start = false;
        }

        // Options save the moment they change.
        let c = core::core();
        let cur = c.settings();
        self.draft.machines = cur.machines.clone();
        self.draft.paired = cur.paired.clone();
        self.draft.identity = cur.identity.clone();
        self.draft.layout_stamp = cur.layout_stamp;
        self.draft.port = cur.port;
        self.draft.control = cur.control.clone();
        self.draft.config_version = cur.config_version;
        if serde_json::to_string(&*cur).ok() != serde_json::to_string(&self.draft).ok() {
            c.save_options(self.draft.clone());
        }

        let links = c.links.lock().unwrap().clone();
        let active = *c.active_slot.lock().unwrap();

        egui::Panel::top("top").frame(egui::Frame::new().fill(PANEL).inner_margin(egui::Margin::symmetric(10, 7))).show(ui, |ui| {
            ui.horizontal(|ui| {
                draw_logo(ui);
                ui.label(RichText::new("Mouse Bridge").size(16.0).strong().color(Color32::WHITE));
                ui.add_space(12.0);
                for (tab, name) in [(Tab::Connect, t("Connection", "연결")), (Tab::Settings, t("Settings", "설정")), (Tab::Activity, t("Log", "기록"))] {
                    let sel = self.tab == tab;
                    let txt = RichText::new(name).size(13.5).color(if sel { Color32::WHITE } else { MUTED });
                    let b = egui::Button::new(txt)
                        .fill(if sel { ACCENT } else { Color32::TRANSPARENT })
                        .corner_radius(CornerRadius::same(5));
                    if ui.add(b).clicked() {
                        self.tab = tab;
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // Always named in the language it switches to.
                    let (name, other) = if crate::lang::korean() { ("English", Lang::English) } else { ("한국어", Lang::Korean) };
                    if ui.button(name).on_hover_text("Language / 언어").clicked() {
                        self.draft.language = other;
                        crate::lang::set(other);
                        if let Some(tray) = &self._tray {
                            tray.relabel();
                        }
                    }
                });
            });
        });

        egui::Panel::bottom("bottom").frame(egui::Frame::new().fill(PANEL).inner_margin(egui::Margin::symmetric(10, 5))).show(ui, |ui| {
            ui.horizontal(|ui| {
                let here = active.and_then(|a| cur.machines.get(a)).map(|m| m.trim().to_string()).unwrap_or_default();
                let mine = cur.my_slot().is_some() && active == cur.my_slot();
                let connected = links.iter().filter(|l| **l == LinkState::Connected).count();
                let at = if here.is_empty() || mine { t("This PC", "이 PC").to_string() } else { here };
                ui.label(RichText::new(tr!("Mouse is on: {at}", "마우스 위치: {at}")).color(Color32::WHITE));
                ui.separator();
                ui.label(RichText::new(tr!("Connected PCs: {connected}", "연결된 PC {connected}대")).color(if connected > 0 { OK } else { MUTED }));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(t("Close", "닫기")).on_hover_text(t("It keeps running in the tray after the window is closed", "창을 닫아도 트레이에서 계속 동작합니다")).clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
            });
        });

        egui::CentralPanel::default().frame(egui::Frame::new().fill(BG).inner_margin(10.0)).show(ui, |ui| {
            self.alerts(ui);
            egui::ScrollArea::vertical().show(ui, |ui| match self.tab {
                Tab::Connect => self.connect_tab(ui, &cur, &links, active),
                Tab::Settings => self.settings_tab(ui),
                Tab::Activity => activity_tab(ui),
            });
        });

        // Another PC asks to connect: the person answers here with this PC's own mouse.
        let ask = c.asks.lock().unwrap().front().map(|a| (a.name.clone(), a.ip.clone(), a.code.clone()));
        if let Some((name, ip, code)) = ask {
            egui::Window::new(t("Connection request", "연결 요청"))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.label(RichText::new(tr!("{name} ({ip}) wants to connect.", "{name} ({ip})에서 연결을 요청했습니다.")).size(17.0).strong().color(Color32::WHITE));
                    ui.label(tr!("If you allow it, {name} can control this PC with its mouse and keyboard, and share copy & paste and files.", "허용하면 {name}의 마우스·키보드로 이 PC를 조종하고, 복사·붙여넣기와 파일을 함께 씁니다."));
                    ui.horizontal(|ui| {
                        ui.label(t("Check that the other PC shows the same number:", "상대 PC 화면에도 같은 숫자가 보이는지 확인하세요:"));
                        ui.label(RichText::new(&code).size(24.0).strong().monospace().color(ACCENT));
                    });
                    ui.add_space(6.0);
                    let mut answer = None;
                    ui.horizontal(|ui| {
                        if ui.add(big_button(t("Allow", "허용"), OK.gamma_multiply(0.8))).clicked() {
                            answer = Some(true);
                        }
                        if ui.add(big_button(t("Deny", "거절"), CARD)).clicked() {
                            answer = Some(false);
                        }
                    });
                    if let Some(ok) = answer {
                        // Answer the request that was shown, not one that took its place.
                        let mut asks = c.asks.lock().unwrap();
                        if asks.front().is_some_and(|a| a.name == name && a.code == code) {
                            if let Some(a) = asks.pop_front() {
                                let _ = a.reply.send(ok);
                            }
                        }
                    }
                });
        }
    }
}

impl BridgeApp {
    /// Save the size half a second after the person stops resizing.
    fn remember_size(&mut self, ctx: &egui::Context) {
        let (rect, special) = ctx.input(|i| {
            let v = i.viewport();
            let on = |b: Option<bool>| b.unwrap_or(false);
            (v.inner_rect, on(v.minimized) || on(v.maximized) || on(v.fullscreen))
        });
        let Some(size) = rect.map(|r| r.size()) else { return };
        if self.screenshot.is_some() || special || size.x < 100.0 || size.y < 100.0 || (size - self.saved_size).length() < 1.0 {
            self.new_size = None;
            return;
        }
        match self.new_size {
            Some((s, since)) if (s - size).length() < 1.0 => {
                if since.elapsed().as_millis() >= 500 {
                    core::save_window_size(size.into());
                    self.saved_size = size;
                    self.new_size = None;
                }
            }
            _ => self.new_size = Some((size, std::time::Instant::now())),
        }
    }

    /// Problems that keep the mouse from crossing, in plain words, on every tab.
    fn alerts(&mut self, ui: &mut egui::Ui) {
        use std::sync::atomic::Ordering::SeqCst;
        let c = core::core();
        let boxed = |ui: &mut egui::Ui, text: &str, dismiss: bool| -> bool {
            egui::Frame::new()
                .fill(Color32::from_rgb(0x4a, 0x36, 0x1c))
                .stroke(Stroke::new(1.0, WARN))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(7.0)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(text).color(Color32::WHITE));
                    dismiss && ui.small_button(t("OK", "확인")).clicked()
                })
                .inner
        };
        if c.original_running.load(SeqCst) {
            boxed(ui, t("⚠ Mouse without Borders is running. Both programs would fight over the mouse, so please quit or uninstall it on both PCs.", "⚠ 원본 Mouse without Borders가 실행 중입니다. 두 프로그램이 마우스를 서로 가져가므로, 두 PC 모두에서 원본을 끝내거나 제거해 주세요."), false);
        }
        if c.old_copy_running.load(SeqCst) {
            boxed(ui, t("⚠ An older Mouse Bridge (mouse_bridge.exe) is running. Please quit it from the tray.", "⚠ 이전 버전의 Mouse Bridge(mouse_bridge.exe)가 실행 중입니다. 트레이에서 이전 버전을 끝내 주세요."), false);
        }
        if c.admin_front.load(SeqCst) && !self.admin_seen && !crate::admin::installed() {
            egui::Frame::new()
                .fill(Color32::from_rgb(0x4a, 0x36, 0x1c))
                .stroke(Stroke::new(1.0, WARN))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(7.0)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(t(
                        "⚠ A program that was in front runs as administrator. While it is in front, Windows hides the mouse from Mouse Bridge, so it can't cross to the other PC.",
                        "⚠ 관리자 권한으로 실행된 프로그램이 앞에 있었습니다. 그 프로그램이 앞에 있는 동안에는 Windows가 마우스 움직임을 알려 주지 않아 다른 PC로 넘어갈 수 없습니다.",
                    )).color(Color32::WHITE));
                    ui.horizontal(|ui| {
                        if crate::admin::possible() && ui.add(big_button(t("Make it work there too", "관리자 창에서도 사용"), ACCENT)).on_hover_text(admin_hint()).clicked() {
                            crate::admin::switch(true);
                        }
                        if ui.button(t("Not now", "나중에")).clicked() {
                            self.admin_seen = true;
                        }
                    });
                });
        }
        let port = c.port_error.lock().unwrap().clone();
        if let Some(m) = port {
            boxed(ui, &format!("⚠ {m}"), false);
        }
        for slot in [&c.version_alert, &c.clip_alert] {
            let m = slot.lock().unwrap().clone();
            if let Some(m) = m {
                if boxed(ui, &format!("⚠ {m}"), true) {
                    *slot.lock().unwrap() = None;
                }
            }
        }
    }

    fn connect_tab(&mut self, ui: &mut egui::Ui, cur: &Settings, links: &[LinkState; core::SLOTS], active: Option<usize>) {
        let c = core::core();
        let me = core::this_machine_name();
        let order = cur.order();
        let others = order.iter().filter(|m| !m.eq_ignore_ascii_case(&me)).count();

        // ① Connect.
        section(ui, t("① Connect another PC", "① 다른 PC 연결"), |ui| {
            ui.label(RichText::new(t("Type an IP address or PC name, press [Connect], then press [Allow] on that PC", "IP 주소나 PC 이름을 넣고 [연결] → 그 PC 화면에서 [허용]")).color(MUTED));
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.connect_to)
                        .hint_text(t("e.g. 192.168.0.3", "예: 192.168.0.3"))
                        .font(egui::FontId::proportional(14.0))
                        .desired_width(190.0),
                );
                let target = self.connect_to.trim().to_string();
                if ui.add_enabled(!target.is_empty(), big_button(t("Connect", "연결"), ACCENT)).clicked() {
                    crate::net::request_pair(target);
                }
                if ui.button(t("Allow in firewall", "방화벽 허용")).on_hover_text(t("If connecting fails, press this once on both PCs (Windows asks for administrator permission)", "연결이 안 될 때 두 PC에서 한 번씩 누르세요 (관리자 확인 창이 나옵니다)")).clicked() {
                    self.firewall_note = Some(crate::system::allow_firewall());
                }
                ui.label(RichText::new(match self.firewall_note {
                    Some(true) => t("added", "등록했습니다"),
                    Some(false) => t("could not be added", "등록하지 못했습니다"),
                    None => t("only if connecting fails", "연결이 안 될 때만"),
                }).size(12.0).color(MUTED));
            });
            if let Some(st) = c.pair_status.lock().unwrap().clone() {
                ui.label(RichText::new(st).color(WARN));
            }
            let mut nearby: Vec<core::Nearby> = c.nearby.lock().unwrap().values().cloned().collect();
            nearby.retain(|n| n.seen.elapsed().as_secs() < 30);
            nearby.sort_by(|a, b| a.name.cmp(&b.name));
            if !nearby.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new(t("PCs found on this network", "같은 네트워크에서 찾은 PC")).color(Color32::WHITE));
                for n in nearby {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("🖥  {}", n.name)).color(Color32::WHITE));
                        ui.label(RichText::new(n.ip.to_string()).color(MUTED));
                        if ui.button(t("Connect", "연결")).clicked() {
                            crate::net::request_pair(n.ip.to_string());
                        }
                    });
                }
            }
        });

        // ② Arrange.
        section(ui, t("② Screen arrangement — match your desk", "② 화면 배치 — 책상 위 실제 위치와 같게"), |ui| {
            if others == 0 {
                ui.label(RichText::new(t("No other PC yet. Connect one above first.", "아직 연결된 PC가 없습니다. 위에서 먼저 연결하세요.")).color(MUTED));
                return;
            }
            let mut swap: Option<usize> = None;
            let mut remove: Option<String> = None;
            ui.horizontal(|ui| {
                for (i, name) in order.iter().enumerate() {
                    if i > 0 {
                        ui.vertical(|ui| {
                            ui.add_space(38.0);
                            if ui.add(big_button(t("↔ Swap", "↔ 자리 바꾸기"), Color32::from_rgb(0x3a, 0x4c, 0x6b))).clicked() {
                                swap = Some(i - 1);
                            }
                        });
                    }
                    let slot = cur.machines.iter().position(|m| m.trim().eq_ignore_ascii_case(name));
                    let is_me = name.eq_ignore_ascii_case(&me);
                    let st = if is_me { LinkState::ThisPc } else { slot.map(|s| links[s].clone()).unwrap_or(LinkState::Empty) };
                    let has_mouse = slot.is_some() && slot == active;
                    pc_card(ui, name, is_me, &st, has_mouse, &mut remove);
                }
            });
            if let Some(i) = swap {
                let mut o = order.clone();
                o.swap(i, i + 1);
                c.arrange(o);
            }
            if let Some(name) = remove {
                c.forget(&name);
            }
            let main = cur.main_pc();
            let mine = cur.may_steer(&me);
            // Say in words where the mouse goes.
            if !mine {
                ui.add_space(4.0);
                ui.label(RichText::new(tr!("This PC is controlled from {}. Its own mouse stays on this screen.", "이 PC는 {}에서 조종합니다. 이 PC의 마우스는 이 화면 안에서만 움직입니다.", main.clone().unwrap_or_default())).color(Color32::WHITE));
            } else if let Some(i) = order.iter().position(|m| m.eq_ignore_ascii_case(&me)) {
                ui.add_space(4.0);
                if i > 0 {
                    ui.label(RichText::new(tr!("← Push the mouse past the left edge to go to {}.", "← 마우스를 화면 왼쪽 끝으로 밀면 {}(으)로 넘어갑니다.", order[i - 1])).color(Color32::WHITE));
                }
                if i + 1 < order.len() {
                    ui.label(RichText::new(tr!("→ Push the mouse past the right edge to go to {}.", "→ 마우스를 화면 오른쪽 끝으로 밀면 {}(으)로 넘어갑니다.", order[i + 1])).color(Color32::WHITE));
                }
            }
        });

        // ③ Direction.
        if others > 0 {
            section(ui, t("③ Control direction", "③ 조종 방향"), |ui| {
                let main = cur.main_pc();
                ui.horizontal_wrapped(|ui| {
                    let short = |n: &str| if n.eq_ignore_ascii_case(&me) { t("This PC", "이 PC").to_string() } else { n.to_string() };
                    for name in &order {
                        let to: Vec<String> = order.iter().filter(|m| *m != name).map(|m| short(m)).collect();
                        let sel = main.as_ref().is_some_and(|m| m.eq_ignore_ascii_case(name));
                        if ui.radio(sel, format!("{} → {}", short(name), to.join(", "))).clicked() && !sel {
                            c.set_control(Control::OneWay(name.clone()));
                        }
                        ui.add_space(10.0);
                    }
                    if ui.radio(main.is_none(), t("Both ways", "양방향")).on_hover_text(t("Any PC's mouse can control the others", "어느 PC의 마우스로도 조종합니다")).clicked() && main.is_some() {
                        c.set_control(Control::BothWays);
                    }
                });
                ui.label(RichText::new(t("The other PCs follow these choices. Copy & paste and files always work both ways.", "배치와 방향은 다른 PC에도 자동 적용됩니다. 복사·파일 전송은 항상 양쪽에서 됩니다.")).color(MUTED));
            });
        }
    }

    fn settings_tab(&mut self, ui: &mut egui::Ui) {
        section(ui, t("Copy & paste and files", "복사·붙여넣기와 파일"), |ui| {
            ui.checkbox(&mut self.draft.share_clipboard, t("Share copied text with the other PCs", "복사한 내용을 다른 PC에서도 붙여넣기"));
            ui.add_enabled(self.draft.share_clipboard, egui::Checkbox::new(&mut self.draft.share_images, t("Share copied images too", "그림도 함께 복사")));
            ui.checkbox(&mut self.draft.transfer_files, t("Copy files and folders by dragging them to another PC", "파일·폴더를 다른 PC 화면으로 끌어다 놓으면 복사"))
                .on_hover_text(t("They are saved in the MouseBridge folder on the receiving PC's desktop", "받는 PC의 바탕화면 MouseBridge 폴더에 저장됩니다"));
        });
        section(ui, t("Mouse", "마우스"), |ui| {
            ui.horizontal(|ui| {
                ui.label(t("Switch PCs:", "PC 넘어가기:"));
                let label = |e: EasyMouse| match e {
                    EasyMouse::Enable => t("by pushing past the screen edge", "화면 끝으로 밀면 바로"),
                    EasyMouse::Ctrl => t("only while holding Ctrl", "Ctrl을 누른 채 밀 때만"),
                    EasyMouse::Shift => t("only while holding Shift", "Shift를 누른 채 밀 때만"),
                    EasyMouse::Disable => t("off (hotkeys only)", "끄기 (단축키로만)"),
                };
                egui::ComboBox::from_id_salt("easy").selected_text(label(self.draft.easy_mouse)).width(220.0).show_ui(ui, |ui| {
                    for e in [EasyMouse::Enable, EasyMouse::Ctrl, EasyMouse::Shift, EasyMouse::Disable] {
                        ui.selectable_value(&mut self.draft.easy_mouse, e, label(e));
                    }
                });
            });
            ui.checkbox(&mut self.draft.wrap_mouse, t("Wrap around from the last PC to the first", "마지막 PC를 지나면 첫 PC로 돌아오기"));
            ui.checkbox(&mut self.draft.block_corners, t("Don't switch at the screen corners", "화면 모서리에서는 넘어가지 않기 (실수 방지)"));
            ui.checkbox(&mut self.draft.hide_mouse, t("Park this PC's cursor at the top edge while using another PC", "다른 PC를 쓰는 동안 이 PC의 커서를 화면 맨 위로 치우기"));
        });
        section(ui, t("Program", "프로그램"), |ui| {
            ui.checkbox(&mut self.draft.start_with_windows, t("Start with Windows (in the tray)", "Windows가 켜지면 자동으로 실행 (트레이에서)"));
            let mut admin = crate::admin::installed();
            let label = t("Also work in front of administrator programs", "관리자 권한 프로그램이 앞에 있어도 사용");
            if ui.add_enabled(admin || crate::admin::possible(), egui::Checkbox::new(&mut admin, label)).on_hover_text(admin_hint()).changed() {
                crate::admin::switch(admin);
            }
            ui.checkbox(&mut self.draft.keep_running_when_closed, t("Keep running in the tray when the window is closed", "창을 닫아도 트레이에서 계속 실행"));
            ui.checkbox(&mut self.draft.same_subnet_only, t("Only connect PCs on the same network (first two IP numbers match)", "같은 네트워크(앞 두 자리 IP가 같은)의 PC만 연결"));
            ui.checkbox(&mut self.draft.show_status, t("Show activity in the Log tab", "기록 탭에 활동 내용 보이기"));
            ui.horizontal(|ui| {
                ui.label(t("Port:", "연결 포트:"));
                ui.add(egui::TextEdit::singleline(&mut self.port_text).desired_width(70.0));
                let parsed = self.port_text.trim().parse::<u16>().ok().filter(|p| *p >= 1024);
                let changed = parsed.is_some_and(|p| p != core::core().settings().port);
                if ui.add_enabled(changed, egui::Button::new(t("Apply port", "포트 적용"))).on_hover_text(t("Must be the same on every PC (default 15110)", "모든 PC에서 같은 번호여야 합니다 (기본 15110)")).clicked() {
                    let mut s = core::core().settings_copy();
                    s.port = parsed.unwrap_or(core::DEFAULT_PORT);
                    core::core().apply(s);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(t("Quit Mouse Bridge", "프로그램 끝내기")).clicked() {
                        crate::cursor::restore();
                        std::process::exit(0);
                    }
                });
            });
        });
        section(ui, t("Hotkeys", "단축키"), |ui| {
            ui.horizontal(|ui| {
                for (k, what) in [("Ctrl+Alt+F1~F4", t("go to PC 1-4", "1~4번째 PC로 이동")), ("Ctrl+Alt+R", t("Reconnect", "다시 연결"))] {
                    ui.label(RichText::new(k).color(Color32::WHITE));
                    ui.label(RichText::new(what).color(MUTED));
                    ui.add_space(10.0);
                }
            });
        });
    }
}

/// One PC in the arrangement: a monitor picture, its name and state.
fn pc_card(ui: &mut egui::Ui, name: &str, is_me: bool, st: &LinkState, has_mouse: bool, remove: &mut Option<String>) {
    egui::Frame::new()
        .fill(CARD)
        .corner_radius(CornerRadius::same(10))
        .stroke(Stroke::new(if is_me { 2.0 } else { 1.0 }, if is_me { ACCENT } else { Color32::from_rgb(0x3a, 0x4a, 0x66) }))
        .inner_margin(7.0)
        .show(ui, |ui| {
            ui.set_width(140.0);
            ui.vertical_centered(|ui| {
                draw_monitor(ui, is_me, has_mouse);
                ui.label(RichText::new(name).size(13.0).strong().color(Color32::WHITE));
                ui.label(RichText::new(format!("● {}", st.label())).size(12.0).color(status_color(st)));
                if !is_me {
                    ui.horizontal(|ui| {
                        if matches!(st, LinkState::NeedsApproval | LinkState::Unreachable(_)) && ui.small_button(t("Reconnect", "다시 연결")).clicked() {
                            crate::net::request_pair(name.to_string());
                        }
                        if ui.small_button(t("Disconnect", "연결 해제")).on_hover_text(t("Stop sharing with this PC", "이 PC와 더 이상 함께 쓰지 않습니다")).clicked() {
                            *remove = Some(name.to_string());
                        }
                    });
                }
            });
        });
}

fn activity_tab(ui: &mut egui::Ui) {
    let show = core::core().settings().show_status;
    let log = core::core().log.lock().unwrap().clone();
    section(ui, t("Log", "기록"), |ui| {
        ui.set_min_height(200.0);
        if !show {
            ui.label(RichText::new(t("The log is turned off in Settings.", "설정에서 기록 보기를 끈 상태입니다.")).color(MUTED));
            return;
        }
        for line in log.iter().rev() {
            ui.label(RichText::new(line).monospace().size(12.0).color(Color32::from_rgb(0xc8, 0xd3, 0xe6)));
        }
    });
}

fn draw_logo(ui: &mut egui::Ui) {
    let (r, p) = ui.allocate_painter(Vec2::new(26.0, 26.0), egui::Sense::hover());
    let rect = r.rect;
    p.rect_filled(rect, CornerRadius::same(6), ACCENT);
    let c = rect.center();
    let a = egui::Rect::from_center_size(c + Vec2::new(-4.2, 0.0), Vec2::new(7.2, 11.0));
    let b = egui::Rect::from_center_size(c + Vec2::new(4.2, 0.0), Vec2::new(7.2, 11.0));
    p.rect_stroke(a, CornerRadius::same(4), Stroke::new(1.4, Color32::WHITE), egui::StrokeKind::Middle);
    p.rect_stroke(b, CornerRadius::same(4), Stroke::new(1.4, Color32::WHITE), egui::StrokeKind::Middle);
    p.line_segment([c + Vec2::new(-2.0, 0.0), c + Vec2::new(2.0, 0.0)], Stroke::new(1.4, Color32::WHITE));
}

fn draw_monitor(ui: &mut egui::Ui, is_me: bool, has_mouse: bool) {
    let (r, p) = ui.allocate_painter(Vec2::new(84.0, 60.0), egui::Sense::hover());
    let rect = r.rect;
    let screen = egui::Rect::from_min_size(rect.min + Vec2::new(6.0, 2.0), Vec2::new(72.0, 44.0));
    let fill = if has_mouse {
        Color32::from_rgb(0x2a, 0x6f, 0xb0)
    } else if is_me {
        Color32::from_rgb(0x2a, 0x55, 0x86)
    } else {
        Color32::from_rgb(0x33, 0x45, 0x63)
    };
    let frame = Color32::from_rgb(0x8a, 0x9b, 0xb8);
    p.rect_filled(screen, CornerRadius::same(4), fill);
    p.rect_stroke(screen, CornerRadius::same(4), Stroke::new(2.0, frame), egui::StrokeKind::Middle);
    let stand = egui::Rect::from_center_size(egui::pos2(screen.center().x, screen.bottom() + 5.0), Vec2::new(6.0, 8.0));
    p.rect_filled(stand, CornerRadius::ZERO, frame);
    let base = egui::Rect::from_center_size(egui::pos2(screen.center().x, screen.bottom() + 10.0), Vec2::new(30.0, 3.0));
    p.rect_filled(base, CornerRadius::same(2), frame);
    if has_mouse {
        // A little cursor arrow on the PC that has the mouse.
        let o = screen.center() + Vec2::new(-4.0, -9.0);
        let pts = vec![o, o + Vec2::new(0.0, 18.0), o + Vec2::new(5.0, 13.5), o + Vec2::new(12.5, 13.5)];
        p.add(egui::Shape::convex_polygon(pts, Color32::WHITE, Stroke::new(1.0, Color32::BLACK)));
    }
}

impl BridgeApp {
    fn handle_screenshot(&mut self, ctx: &egui::Context) {
        let Some(path) = self.screenshot.clone() else { return };
        self.frames += 1;
        if self.frames >= 120 && !self.shot_requested {
            self.shot_requested = true;
            ctx.request_screenshot(move |img| {
                if let Err(e) = save_png(&path, &img) {
                    eprintln!("could not save screenshot: {e}");
                }
                std::process::exit(0);
            });
        }
    }
}

fn save_png(path: &PathBuf, img: &egui::ColorImage) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    let file = std::fs::File::create(path)?;
    let w = std::io::BufWriter::new(file);
    let mut enc = png::Encoder::new(w, img.resolution()[0] as u32, img.resolution()[1] as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header()?;
    let mut data = Vec::with_capacity(img.pixels().len() * 4);
    for p in img.pixels() {
        data.extend_from_slice(&[p.r(), p.g(), p.b(), 255]);
    }
    writer.write_image_data(&data)?;
    Ok(())
}
