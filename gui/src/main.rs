#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod env_store;
mod i18n;
mod process;
mod tabs;
mod updater;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use tokio::sync::{oneshot, RwLock};

use crate::env_store::{
    load_editable_users, load_local_lines, resolve_root_dir, save_editable_users, save_local_lines,
    EditableLine, EditableUser, RelayConfig,
};
use crate::i18n::{tr, Lang};
use crate::process::{open_folder, push_log, LogBuffer};
use crate::updater::{
    check_latest_release, cleanup_old_binary, download_and_apply_update, ReleaseInfo,
    CURRENT_VERSION, DEFAULT_REPO,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tab {
    Dashboard,
    Users,
    Lines,
    Config,
    Logs,
    System,
}

#[derive(Default)]
pub(crate) struct AsyncStatus {
    pub(crate) local_check: String,
    pub(crate) proxy_ip_check: String,
    pub(crate) action_msg: String,
    pub(crate) update_status: String,
    pub(crate) available_update: Option<ReleaseInfo>,
}

pub(crate) struct EmbeddedRelay {
    rt: Option<tokio::runtime::Runtime>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    running: Arc<AtomicBool>,
    active_line: Arc<RwLock<String>>,
    logs: LogBuffer,
}

impl EmbeddedRelay {
    fn new(logs: LogBuffer) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .ok();
        if rt.is_none() {
            push_log(&logs, "[err] failed to initialize Tokio async runtime");
        }
        Self {
            rt,
            shutdown_tx: None,
            running: Arc::new(AtomicBool::new(false)),
            active_line: Arc::new(RwLock::new(String::new())),
            logs,
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub(crate) fn start(&mut self, settings: Arc<relay_entry_rs::config::Settings>) {
        if self.is_running() {
            return;
        }
        let Some(ref rt) = self.rt else {
            push_log(&self.logs, "[err] runtime unavailable");
            return;
        };
        let (tx, rx) = oneshot::channel::<()>();
        self.shutdown_tx = Some(tx);
        self.running.store(true, Ordering::SeqCst);

        let running = self.running.clone();
        let active_line = self.active_line.clone();
        let logs = self.logs.clone();
        let port = settings.port;
        let http_p = settings.local_http_port;
        let socks_p = settings.local_socks_port;
        let initial_line = settings.active_line.clone();

        push_log(
            &logs,
            format!(
                "[gateway] starting HTTP:{http_p} SOCKS5:{socks_p} Main/Hub:{port} (LAN_SSRF_GUARD={})",
                settings.block_private_egress
            ),
        );

        rt.spawn(async move {
            *active_line.write().await = initial_line;
            let res = relay_entry_rs::run_server(settings, active_line, false, rx).await;
            running.store(false, Ordering::SeqCst);
            match res {
                Ok(()) => push_log(&logs, "[gateway] stopped cleanly"),
                Err(e) => push_log(&logs, format!("[err] {e}")),
            }
        });
    }

    pub(crate) fn set_active_line(&self, id: String) {
        if let Some(ref rt) = self.rt {
            let active = self.active_line.clone();
            rt.spawn(async move {
                *active.write().await = id;
            });
        }
    }

    pub(crate) fn stop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
            self.running.store(false, Ordering::SeqCst);
            push_log(&self.logs, "[gateway] stop requested");
        }
    }
}

impl Drop for EmbeddedRelay {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) struct ManagerApp {
    pub(crate) root_dir: PathBuf,
    pub(crate) env_path: PathBuf,
    pub(crate) lines_path: PathBuf,
    pub(crate) users_path: PathBuf,
    pub(crate) cfg: RelayConfig,
    pub(crate) lines: Vec<EditableLine>,
    pub(crate) users: Vec<EditableUser>,
    pub(crate) lang: Lang,
    pub(crate) show_token: bool,
    pub(crate) tab: Tab,
    pub(crate) relay: EmbeddedRelay,
    pub(crate) logs: LogBuffer,
    pub(crate) async_state: Arc<Mutex<AsyncStatus>>,
    pub(crate) update_repo: String,
    pub(crate) update_busy: Arc<AtomicBool>,
    pub(crate) confirm_clean: bool,
}

impl ManagerApp {
    fn new() -> Self {
        cleanup_old_binary();
        let root_dir = resolve_root_dir();
        let env_path = root_dir.join("relay.env");
        let lines_path = root_dir.join("lines.json");
        let users_path = root_dir.join("users.json");
        let cfg = RelayConfig::load_from_file(&env_path);
        let mut lines = load_local_lines(&lines_path);
        if lines.is_empty() && !lines_path.exists() {
            lines.push(EditableLine::new_default(1));
        }
        let users = load_editable_users(&users_path);

        let logs: LogBuffer = Arc::new(Mutex::new(std::collections::VecDeque::with_capacity(600)));
        push_log(
            &logs,
            format!("[manager] portable folder: {}", root_dir.display()),
        );
        let relay = EmbeddedRelay::new(logs.clone());

        let app = Self {
            root_dir,
            env_path,
            lines_path,
            users_path,
            cfg,
            lines,
            users,
            lang: Lang::Vi,
            show_token: false,
            tab: Tab::Dashboard,
            relay,
            logs,
            async_state: Arc::new(Mutex::new(AsyncStatus::default())),
            update_repo: DEFAULT_REPO.to_string(),
            update_busy: Arc::new(AtomicBool::new(false)),
            confirm_clean: false,
        };
        app.trigger_update_check(true);
        app
    }

    pub(crate) fn set_action_msg(&self, msg: impl Into<String>) {
        self.async_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .action_msg = msg.into();
    }

    pub(crate) fn save_all(&mut self) {
        if let Err(e) = save_local_lines(&self.lines_path, &self.lines) {
            push_log(&self.logs, format!("[err] {e}"));
            self.set_action_msg(e);
            return;
        }
        if let Err(e) = save_editable_users(&self.users_path, &self.users) {
            push_log(&self.logs, format!("[err] {e}"));
            self.set_action_msg(e);
            return;
        }
        match self
            .cfg
            .save_to_file(&self.env_path, &self.lines_path, &self.users_path)
        {
            Ok(()) => {
                let msg = "Saved relay.env, users.json & lines.json";
                push_log(&self.logs, format!("[manager] {msg}"));
                self.set_action_msg(msg);
            }
            Err(e) => {
                push_log(&self.logs, format!("[err] {e}"));
                self.set_action_msg(e);
            }
        }
    }

    pub(crate) fn start_relay(&mut self) {
        self.save_all();
        let settings = self
            .cfg
            .to_server_settings(&self.lines_path, &self.users_path);
        self.relay.start(settings);
    }

    pub(crate) fn trigger_proxy_ip_check(&self) {
        let http_port = self.cfg.local_http_port.trim().to_string();
        let (p_user, p_pass) = if !self.cfg.proxy_user.trim().is_empty() {
            (
                self.cfg.proxy_user.trim().to_string(),
                self.cfg.proxy_pass.clone(),
            )
        } else if let Some(u) = self
            .users
            .iter()
            .find(|u| u.enabled && !u.username.trim().is_empty())
        {
            (u.username.trim().to_string(), u.password.clone())
        } else {
            (String::new(), String::new())
        };
        let state = self.async_state.clone();
        let logs = self.logs.clone();
        state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .proxy_ip_check = "Testing via HTTP proxy...".to_string();

        thread::spawn(move || {
            let proxy_url = format!("http://127.0.0.1:{http_port}");
            let t0 = Instant::now();
            let res = reqwest::Proxy::all(&proxy_url)
                .map(|p| {
                    if !p_user.is_empty() {
                        p.basic_auth(&p_user, &p_pass)
                    } else {
                        p
                    }
                })
                .and_then(|p| {
                    reqwest::blocking::Client::builder()
                        .proxy(p)
                        .timeout(Duration::from_secs(15))
                        .build()
                })
                .and_then(|c| c.get("https://api.bringyour.com/my-ip-info").send())
                .and_then(|r| r.text());
            let msg = match res {
                Ok(body) => {
                    let compact: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
                    let trimmed: String = compact.chars().take(120).collect();
                    format!("OK ({} ms): {trimmed}", t0.elapsed().as_millis())
                }
                Err(e) => format!("Failed: {e}"),
            };
            push_log(&logs, format!("[proxy-test] {msg}"));
            state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .proxy_ip_check = msg;
        });
    }

    pub(crate) fn trigger_local_check(&self) {
        let port = self.cfg.port.trim().to_string();
        let state = self.async_state.clone();
        let logs = self.logs.clone();
        state.lock().unwrap_or_else(|e| e.into_inner()).local_check = "Checking...".to_string();

        thread::spawn(move || {
            let url = format!("http://127.0.0.1:{port}/healthz");
            let client = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(5))
                .build();
            let t0 = Instant::now();
            let msg = match client.and_then(|c| c.get(&url).send()) {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let body = resp.text().unwrap_or_default();
                    format!("HTTP {status} ({} ms) {body}", t0.elapsed().as_millis())
                }
                Err(e) => format!("Offline ({e})"),
            };
            push_log(&logs, format!("[check] GET {url} -> {msg}"));
            state.lock().unwrap_or_else(|e| e.into_inner()).local_check = msg;
        });
    }

    pub(crate) fn trigger_update_check(&self, silent: bool) {
        if self.update_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let repo = self.update_repo.clone();
        let state = self.async_state.clone();
        let logs = self.logs.clone();
        let busy = self.update_busy.clone();
        if !silent {
            state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .update_status = "Checking GitHub Releases...".to_string();
        }
        thread::spawn(move || {
            match check_latest_release(&repo) {
                Ok(Some(info)) => {
                    let msg = format!(
                        "New version available: {} (current: v{})",
                        info.tag_name, CURRENT_VERSION
                    );
                    push_log(&logs, format!("[update] {msg}"));
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.update_status = msg;
                    st.available_update = Some(info);
                }
                Ok(None) => {
                    let msg = format!("Up to date (v{CURRENT_VERSION})");
                    if !silent {
                        push_log(&logs, format!("[update] {msg}"));
                    }
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.update_status = msg;
                    st.available_update = None;
                }
                Err(e) => {
                    if !silent {
                        push_log(&logs, format!("[update] check failed: {e}"));
                        state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .update_status = format!("Check failed: {e}");
                    }
                }
            }
            busy.store(false, Ordering::SeqCst);
        });
    }

    pub(crate) fn trigger_upgrade(&mut self, info: ReleaseInfo) {
        if self.update_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        self.save_all();
        self.relay.stop();

        let state = self.async_state.clone();
        let logs = self.logs.clone();
        let busy = self.update_busy.clone();
        let tag = info.tag_name.clone();
        state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .update_status =
            format!("Downloading {tag} (preserving users.json, lines.json & relay.env)...");
        push_log(
            &logs,
            format!(
                "[update] downloading {} ({})",
                info.asset_name, info.download_url
            ),
        );

        thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            match download_and_apply_update(&info) {
                Ok(_) => {
                    push_log(&logs, format!("[update] upgraded to {tag}, restarting..."));
                    state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .update_status = format!("Upgraded to {tag}! Restarting...");
                    thread::sleep(Duration::from_millis(150));
                    std::process::exit(0);
                }
                Err(e) => {
                    push_log(&logs, format!("[update] upgrade failed: {e}"));
                    state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .update_status = format!("Upgrade failed: {e}");
                    busy.store(false, Ordering::SeqCst);
                }
            }
        });
    }
}

impl eframe::App for ManagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(250));
        let is_running = self.relay.is_running();
        let s = tr(self.lang);

        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading(s.app_title);
                ui.label(
                    egui::RichText::new(format!("v{CURRENT_VERSION}"))
                        .weak()
                        .small(),
                );
                ui.separator();
                let (dot_color, status_text) = if is_running {
                    (egui::Color32::from_rgb(46, 204, 113), s.status_running)
                } else {
                    (egui::Color32::from_rgb(231, 76, 60), s.status_stopped)
                };
                ui.colored_label(dot_color, format!("● {status_text}"));

                let avail_top = self
                    .async_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .available_update
                    .clone();
                let mut trigger_top_upgrade: Option<ReleaseInfo> = None;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.selectable_value(&mut self.lang, Lang::Vi, Lang::Vi.label());
                    ui.selectable_value(&mut self.lang, Lang::En, Lang::En.label());
                    ui.separator();
                    if let Some(info) = avail_top {
                        let busy = self.update_busy.load(Ordering::Relaxed);
                        let label = format!("⬆ {} {}", s.top_upgrade_prefix, info.tag_name);
                        let btn = egui::Button::new(
                            egui::RichText::new(label)
                                .color(egui::Color32::WHITE)
                                .strong(),
                        )
                        .fill(egui::Color32::from_rgb(39, 174, 96));
                        if ui.add_enabled(!busy, btn).clicked() {
                            trigger_top_upgrade = Some(info);
                        }
                        ui.separator();
                    }
                    ui.label(
                        egui::RichText::new(format!("{} {}", s.port_label, self.cfg.port))
                            .weak()
                            .small(),
                    );
                });
                if let Some(info) = trigger_top_upgrade {
                    self.trigger_upgrade(info);
                }
            });
        });

        egui::SidePanel::left("sidebar")
            .resizable(false)
            .default_width(185.0)
            .show(ctx, |ui| {
                ui.add_space(6.0);
                ui.selectable_value(&mut self.tab, Tab::Dashboard, s.tab_dashboard);
                ui.selectable_value(&mut self.tab, Tab::Users, s.tab_users);
                ui.selectable_value(&mut self.tab, Tab::Lines, s.tab_lines);
                ui.selectable_value(&mut self.tab, Tab::Config, s.tab_config);
                ui.selectable_value(&mut self.tab, Tab::Logs, s.tab_logs);
                ui.selectable_value(&mut self.tab, Tab::System, s.tab_system);

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(6.0);
                    if ui.button(s.open_folder).clicked() {
                        open_folder(&self.root_dir);
                    }
                    ui.label(egui::RichText::new(s.footer_tagline).weak().small());
                });
            });

        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            Tab::Dashboard => self.render_dashboard(ui, is_running),
            Tab::Users => self.render_users(ui),
            Tab::Lines => self.render_lines(ui),
            Tab::Config => self.render_config(ui),
            Tab::Logs => self.render_logs(ui),
            Tab::System => self.render_system(ui),
        });
    }
}

fn install_system_fonts(ctx: &egui::Context) {
    let candidates = [
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("system_ui".to_owned(), egui::FontData::from_owned(bytes));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "system_ui".to_owned());
            ctx.set_fonts(fonts);
            break;
        }
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([980.0, 660.0])
            .with_min_inner_size([780.0, 520.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Free Home Line",
        options,
        Box::new(|cc| {
            install_system_fonts(&cc.egui_ctx);
            Ok(Box::new(ManagerApp::new()))
        }),
    )
}
