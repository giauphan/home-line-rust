#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod env_store;
mod i18n;
mod process;
mod updater;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use tokio::sync::{oneshot, RwLock};

use crate::env_store::{
    generate_uuid_v4, load_local_lines, resolve_root_dir, save_local_lines, ConfigMode,
    EditableLine, RelayConfig,
};
use crate::i18n::{tr, Lang};
use crate::process::{open_folder, push_log, LogBuffer};
use crate::updater::{
    check_latest_release, cleanup_old_binary, download_and_apply_update, ReleaseInfo,
    CURRENT_VERSION, DEFAULT_REPO,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tab {
    Dashboard,
    Lines,
    Config,
    Logs,
    System,
}

#[derive(Default)]
struct AsyncStatus {
    local_check: String,
    proxy_ip_check: String,
    action_msg: String,
    update_status: String,
    available_update: Option<ReleaseInfo>,
}

struct EmbeddedRelay {
    rt: tokio::runtime::Runtime,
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
            .expect("failed to create tokio runtime");
        Self {
            rt,
            shutdown_tx: None,
            running: Arc::new(AtomicBool::new(false)),
            active_line: Arc::new(RwLock::new(String::new())),
            logs,
        }
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn start(&mut self, settings: Arc<relay_entry_rs::config::Settings>) {
        if self.is_running() {
            return;
        }
        let (tx, rx) = oneshot::channel::<()>();
        self.shutdown_tx = Some(tx);
        self.running.store(true, Ordering::SeqCst);

        let running = self.running.clone();
        let active_line = self.active_line.clone();
        let logs = self.logs.clone();
        let port = settings.port;
        let http_p = settings.local_http_port;
        let socks_p = settings.local_socks_port;
        let source = settings.config_url.clone();
        let initial_line = settings.active_line.clone();

        push_log(
            &logs,
            format!("[relay] starting HTTP:{http_p} SOCKS5:{socks_p} VLESS:{port} (config: {source})"),
        );

        self.rt.spawn(async move {
            *active_line.write().await = initial_line;
            let res = relay_entry_rs::run_server(settings, active_line, false, rx).await;
            running.store(false, Ordering::SeqCst);
            match res {
                Ok(()) => push_log(&logs, "[relay] stopped cleanly"),
                Err(e) => push_log(&logs, format!("[err] {e}")),
            }
        });
    }

    fn set_active_line(&self, id: String) {
        let active = self.active_line.clone();
        self.rt.spawn(async move {
            *active.write().await = id;
        });
    }

    fn stop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
            self.running.store(false, Ordering::SeqCst);
            push_log(&self.logs, "[relay] stop requested");
        }
    }
}

impl Drop for EmbeddedRelay {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ManagerApp {
    root_dir: PathBuf,
    env_path: PathBuf,
    lines_path: PathBuf,
    cfg: RelayConfig,
    lines: Vec<EditableLine>,
    lang: Lang,
    show_token: bool,
    tab: Tab,
    relay: EmbeddedRelay,
    logs: LogBuffer,
    async_state: Arc<Mutex<AsyncStatus>>,
    update_repo: String,
    update_busy: Arc<AtomicBool>,
    confirm_clean: bool,
}

impl ManagerApp {
    fn new() -> Self {
        cleanup_old_binary();
        let root_dir = resolve_root_dir();
        let env_path = root_dir.join("relay.env");
        let lines_path = root_dir.join("lines.json");
        let cfg = RelayConfig::load_from_file(&env_path);
        let mut lines = load_local_lines(&lines_path);
        if lines.is_empty() && !lines_path.exists() {
            lines.push(EditableLine::new_default(1));
        }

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
            cfg,
            lines,
            lang: Lang::En,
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

    fn save_all(&mut self) {
        if let Err(e) = save_local_lines(&self.lines_path, &self.lines) {
            push_log(&self.logs, format!("[err] {e}"));
            self.async_state.lock().unwrap().action_msg = e;
            return;
        }
        match self.cfg.save_to_file(&self.env_path, &self.lines_path) {
            Ok(()) => {
                let msg = "Saved relay.env & lines.json".to_string();
                push_log(&self.logs, format!("[manager] {msg}"));
                self.async_state.lock().unwrap().action_msg = msg;
            }
            Err(e) => {
                push_log(&self.logs, format!("[err] {e}"));
                self.async_state.lock().unwrap().action_msg = e;
            }
        }
    }

    fn start_relay(&mut self) {
        self.save_all();
        let settings = self.cfg.to_server_settings(&self.lines_path);
        self.relay.start(settings);
    }

    fn trigger_proxy_ip_check(&self) {
        let http_port = self.cfg.local_http_port.trim().to_string();
        let p_user = self.cfg.proxy_user.trim().to_string();
        let p_pass = self.cfg.proxy_pass.clone();
        let state = self.async_state.clone();
        let logs = self.logs.clone();
        state.lock().unwrap().proxy_ip_check = "Testing via HTTP proxy...".to_string();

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
            state.lock().unwrap().proxy_ip_check = msg;
        });
    }

    fn trigger_local_check(&self) {
        let port = self.cfg.port.trim().to_string();
        let state = self.async_state.clone();
        let logs = self.logs.clone();
        state.lock().unwrap().local_check = "Checking...".to_string();

        thread::spawn(move || {
            let url = format!("http://127.0.0.1:{port}/");
            let client = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(5))
                .build();
            let t0 = Instant::now();
            let msg = match client.and_then(|c| c.get(&url).send()) {
                Ok(resp) => format!(
                    "HTTP {} ({} ms)",
                    resp.status().as_u16(),
                    t0.elapsed().as_millis()
                ),
                Err(e) => format!("Offline ({e})"),
            };
            push_log(&logs, format!("[check] GET {url} -> {msg}"));
            state.lock().unwrap().local_check = msg;
        });
    }

    fn trigger_update_check(&self, silent: bool) {
        if self.update_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let repo = self.update_repo.clone();
        let state = self.async_state.clone();
        let logs = self.logs.clone();
        let busy = self.update_busy.clone();
        if !silent {
            state.lock().unwrap().update_status = "Checking GitHub Releases...".to_string();
        }
        thread::spawn(move || {
            match check_latest_release(&repo) {
                Ok(Some(info)) => {
                    let msg = format!(
                        "New version available: {} (current: v{})",
                        info.tag_name, CURRENT_VERSION
                    );
                    push_log(&logs, format!("[update] {msg}"));
                    let mut st = state.lock().unwrap();
                    st.update_status = msg;
                    st.available_update = Some(info);
                }
                Ok(None) => {
                    let msg = format!("Up to date (v{CURRENT_VERSION})");
                    if !silent {
                        push_log(&logs, format!("[update] {msg}"));
                    }
                    let mut st = state.lock().unwrap();
                    st.update_status = msg;
                    st.available_update = None;
                }
                Err(e) => {
                    if !silent {
                        push_log(&logs, format!("[update] check failed: {e}"));
                        state.lock().unwrap().update_status = format!("Check failed: {e}");
                    }
                }
            }
            busy.store(false, Ordering::SeqCst);
        });
    }

    fn trigger_upgrade(&mut self, info: ReleaseInfo) {
        if self.update_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        // Save config and stop relay cleanly before swapping the EXE so ports are released.
        self.save_all();
        self.relay.stop();

        let state = self.async_state.clone();
        let logs = self.logs.clone();
        let busy = self.update_busy.clone();
        let tag = info.tag_name.clone();
        state.lock().unwrap().update_status =
            format!("Downloading {tag} (preserving lines.json & relay.env)...");
        push_log(&logs, format!("[update] downloading {} ({})", info.asset_name, info.download_url));

        thread::spawn(move || {
            // Brief pause so embedded server releases sockets cleanly.
            thread::sleep(Duration::from_millis(200));
            match download_and_apply_update(&info) {
                Ok(_) => {
                    push_log(&logs, format!("[update] upgraded to {tag}, restarting..."));
                    state.lock().unwrap().update_status = format!("Upgraded to {tag}! Restarting...");
                    thread::sleep(Duration::from_millis(150));
                    std::process::exit(0);
                }
                Err(e) => {
                    push_log(&logs, format!("[update] upgrade failed: {e}"));
                    state.lock().unwrap().update_status = format!("Upgrade failed: {e}");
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

        // Top bar with live status + EN/VI switcher
        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading(s.app_title);
                ui.label(egui::RichText::new(format!("v{CURRENT_VERSION}")).weak().small());
                ui.separator();
                let (dot_color, status_text) = if is_running {
                    (egui::Color32::from_rgb(46, 204, 113), s.status_running)
                } else {
                    (egui::Color32::from_rgb(231, 76, 60), s.status_stopped)
                };
                ui.colored_label(dot_color, format!("● {status_text}"));

                let avail_top = self.async_state.lock().unwrap().available_update.clone();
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

        // Left sidebar
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .default_width(175.0)
            .show(ctx, |ui| {
                ui.add_space(6.0);
                ui.selectable_value(&mut self.tab, Tab::Dashboard, s.tab_dashboard);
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

        // Main content
        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            Tab::Dashboard => self.render_dashboard(ui, is_running),
            Tab::Lines => self.render_lines(ui),
            Tab::Config => self.render_config(ui),
            Tab::Logs => self.render_logs(ui),
            Tab::System => self.render_system(ui),
        });
    }
}

impl ManagerApp {
    fn render_dashboard(&mut self, ui: &mut egui::Ui, is_running: bool) {
        let s = tr(self.lang);
        ui.heading(s.control_center);
        ui.add_space(6.0);

        ui.group(|ui| {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!is_running, egui::Button::new(format!("▶ {}", s.btn_start)))
                    .clicked()
                {
                    self.start_relay();
                }
                if ui
                    .add_enabled(is_running, egui::Button::new(format!("■ {}", s.btn_stop)))
                    .clicked()
                {
                    self.relay.stop();
                }
                if ui.button(format!("↻ {}", s.btn_restart)).clicked() {
                    self.relay.stop();
                    std::thread::sleep(Duration::from_millis(120));
                    self.start_relay();
                }
                ui.separator();
                if ui.button(s.btn_test_proxy_ip).clicked() {
                    self.trigger_proxy_ip_check();
                }
                if ui.button(s.btn_test_local).clicked() {
                    self.trigger_local_check();
                }
            });
        });

        ui.add_space(8.0);

        let (local_check, proxy_ip_check, action_msg) = {
            let st = self.async_state.lock().unwrap();
            (
                st.local_check.clone(),
                st.proxy_ip_check.clone(),
                st.action_msg.clone(),
            )
        };
        let host_disp = if !self.cfg.public_host.trim().is_empty() {
            self.cfg.public_host.trim()
        } else if self.cfg.allow_lan {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        };
        let auth_prefix = if !self.cfg.proxy_user.trim().is_empty() {
            format!("{}:{}@", self.cfg.proxy_user.trim(), self.cfg.proxy_pass)
        } else {
            String::new()
        };
        let http_addr = format!("http://{auth_prefix}{host_disp}:{}", self.cfg.local_http_port.trim());
        let socks_addr = format!("socks5h://{auth_prefix}{host_disp}:{}", self.cfg.local_socks_port.trim());
        let curl_host = if !self.cfg.public_host.trim().is_empty() {
            self.cfg.public_host.trim()
        } else {
            "127.0.0.1"
        };
        let curl_cmd = format!(
            "curl.exe -x \"http://{auth_prefix}{curl_host}:{}\" https://api.bringyour.com/my-ip-info",
            self.cfg.local_http_port.trim()
        );

        egui::Grid::new("dash_grid")
            .num_columns(2)
            .spacing([16.0, 6.0])
            .show(ui, |ui| {
                ui.strong(s.lbl_http_proxy);
                ui.horizontal(|ui| {
                    ui.monospace(&http_addr);
                    if ui.small_button("Copy").clicked() {
                        ui.ctx().copy_text(http_addr.clone());
                    }
                    if ui.small_button(s.btn_copy_curl).clicked() {
                        ui.ctx().copy_text(curl_cmd.clone());
                    }
                });
                ui.end_row();

                ui.strong(s.lbl_socks_proxy);
                ui.horizontal(|ui| {
                    ui.monospace(&socks_addr);
                    if ui.small_button("Copy").clicked() {
                        ui.ctx().copy_text(socks_addr.clone());
                    }
                });
                ui.end_row();

                ui.strong(s.lbl_active_line);
                let active_label = if self.cfg.active_line.eq_ignore_ascii_case("direct") {
                    "direct (Home IP)".to_string()
                } else if self.cfg.active_line.is_empty() {
                    self.lines
                        .first()
                        .map(|l| l.id.clone())
                        .unwrap_or_else(|| "direct (Home IP)".to_string())
                } else {
                    self.cfg.active_line.clone()
                };
                ui.horizontal(|ui| {
                    ui.strong(&active_label);
                    if ui.small_button(s.btn_use_direct).clicked() {
                        self.cfg.active_line = "direct".to_string();
                        self.relay.set_active_line("direct".to_string());
                        self.async_state.lock().unwrap().action_msg =
                            "Active exit switched to direct (Home IP)".to_string();
                    }
                });
                ui.end_row();

                ui.strong(s.btn_test_proxy_ip);
                ui.label(if proxy_ip_check.is_empty() { "—" } else { &proxy_ip_check });
                ui.end_row();

                ui.strong(s.lbl_mode);
                ui.label(match self.cfg.mode {
                    ConfigMode::LocalUi => s.mode_local,
                    ConfigMode::RemoteUrl => s.mode_remote,
                });
                ui.end_row();

                ui.strong(s.lbl_lines_count);
                ui.label(format!("{}", self.lines.len()));
                ui.end_row();

                ui.strong(s.lbl_local_check);
                ui.label(if local_check.is_empty() {
                    "—"
                } else {
                    &local_check
                });
                ui.end_row();

                ui.strong(s.lbl_data_dir);
                ui.monospace(self.root_dir.display().to_string());
                ui.end_row();
            });

        if !action_msg.is_empty() {
            ui.add_space(6.0);
            ui.colored_label(egui::Color32::from_rgb(100, 181, 246), action_msg);
        }

        if !self.lines.is_empty() {
            ui.add_space(12.0);
            ui.heading(s.active_lines_heading);
            egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                egui::Grid::new("dash_lines")
                    .striped(true)
                    .num_columns(4)
                    .spacing([16.0, 6.0])
                    .show(ui, |ui| {
                        ui.strong(s.col_id);
                        ui.strong(s.col_path);
                        ui.strong(s.col_host);
                        ui.strong("");
                        ui.end_row();

                        let mut select_line_id: Option<String> = None;
                        for item in &self.lines {
                            ui.label(&item.id);
                            ui.monospace(&item.path);
                            ui.monospace(format!("{}:{}", item.ur_host, item.ur_port));
                            ui.horizontal(|ui| {
                                if ui.small_button(s.btn_use_line).clicked() {
                                    select_line_id = Some(item.id.clone());
                                }
                                if ui.small_button(s.btn_copy_vless).clicked() {
                                    let uri = item.vless_uri(&self.cfg.port);
                                    ui.ctx().copy_text(uri);
                                    self.async_state.lock().unwrap().action_msg =
                                        format!("Copied VLESS URI for {}", item.id);
                                }
                            });
                            ui.end_row();
                        }
                        if let Some(id) = select_line_id {
                            self.cfg.active_line = id.clone();
                            self.relay.set_active_line(id.clone());
                            self.async_state.lock().unwrap().action_msg =
                                format!("Active proxy line switched to {id}");
                        }
                    });
            });
        }
    }

    fn render_lines(&mut self, ui: &mut egui::Ui) {
        let s = tr(self.lang);
        ui.horizontal(|ui| {
            ui.heading(s.lines_heading);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(s.btn_save_lines).clicked() {
                    self.save_all();
                }
                if ui.button(s.btn_add_line).clicked() {
                    self.lines.push(EditableLine::new_default(self.lines.len() + 1));
                }
            });
        });
        ui.label(egui::RichText::new(s.lines_subtitle).weak().small());
        ui.add_space(6.0);

        if self.lines.is_empty() {
            ui.label(s.no_lines_hint);
            return;
        }

        let mut delete_idx: Option<usize> = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (idx, item) in self.lines.iter_mut().enumerate() {
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.strong(format!("#{}", idx + 1));
                        ui.label(s.col_id);
                        ui.add(egui::TextEdit::singleline(&mut item.id).desired_width(100.0));
                        ui.label(s.col_path);
                        ui.add(egui::TextEdit::singleline(&mut item.path).desired_width(120.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button(s.btn_delete).clicked() {
                                delete_idx = Some(idx);
                            }
                            if ui.small_button(s.btn_copy_vless).clicked() {
                                let uri = item.vless_uri(&self.cfg.port);
                                ui.ctx().copy_text(uri);
                            }
                        });
                    });
                    ui.horizontal(|ui| {
                        ui.label(s.col_uuid);
                        ui.add(egui::TextEdit::singleline(&mut item.uuid).desired_width(270.0));
                        if ui.small_button(s.btn_gen_uuid).clicked() {
                            item.uuid = generate_uuid_v4();
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(s.col_host);
                        ui.add(
                            egui::TextEdit::singleline(&mut item.ur_host)
                                .hint_text("token.edge-host.example.com")
                                .desired_width(290.0),
                        );
                        ui.label(s.col_port);
                        ui.add(egui::TextEdit::singleline(&mut item.ur_port).desired_width(60.0));
                    });
                });
                ui.add_space(4.0);
            }
        });

        if let Some(i) = delete_idx {
            self.lines.remove(i);
        }
    }

    fn render_config(&mut self, ui: &mut egui::Ui) {
        let s = tr(self.lang);
        ui.heading(s.config_heading);
        ui.add_space(4.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.group(|ui| {
                ui.strong(s.sec_core);
                egui::Grid::new("cfg_core")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(s.lbl_http_proxy);
                        ui.add(egui::TextEdit::singleline(&mut self.cfg.local_http_port).desired_width(120.0));
                        ui.end_row();

                        ui.label(s.lbl_socks_proxy);
                        ui.add(egui::TextEdit::singleline(&mut self.cfg.local_socks_port).desired_width(120.0));
                        ui.end_row();

                        ui.label(s.lbl_allow_lan);
                        ui.checkbox(&mut self.cfg.allow_lan, s.chk_enabled);
                        ui.end_row();

                        ui.label(s.lbl_proxy_user);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.proxy_user)
                                .hint_text("Leave empty for no auth")
                                .desired_width(220.0),
                        );
                        ui.end_row();

                        ui.label(s.lbl_proxy_pass);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.proxy_pass)
                                    .password(!self.show_token)
                                    .hint_text("Password for HTTP & SOCKS5")
                                    .desired_width(220.0),
                            );
                            ui.checkbox(&mut self.show_token, s.chk_show);
                        });
                        ui.end_row();

                        ui.label(s.lbl_public_host);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.public_host)
                                .hint_text("e.g. proxy.yourdomain.com or VPS IP")
                                .desired_width(280.0),
                        );
                        ui.end_row();

                        ui.label(s.lbl_port);
                        ui.add(egui::TextEdit::singleline(&mut self.cfg.port).desired_width(120.0));
                        ui.end_row();

                        ui.label(s.lbl_config_source);
                        ui.horizontal(|ui| {
                            ui.radio_value(&mut self.cfg.mode, ConfigMode::LocalUi, s.mode_local);
                            ui.radio_value(&mut self.cfg.mode, ConfigMode::RemoteUrl, s.mode_remote);
                        });
                        ui.end_row();

                        if self.cfg.mode == ConfigMode::RemoteUrl {
                            ui.label(s.lbl_config_url);
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.remote_config_url)
                                    .hint_text("https://gist.githubusercontent.com/.../lines.json")
                                    .desired_width(430.0),
                            );
                            ui.end_row();

                            ui.label(s.lbl_config_token);
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.cfg.config_token)
                                        .password(!self.show_token)
                                        .hint_text("Optional x-config-token")
                                        .desired_width(350.0),
                                );
                                ui.checkbox(&mut self.show_token, s.chk_show);
                            });
                            ui.end_row();
                        }
                    });
            });

            ui.add_space(8.0);

            ui.group(|ui| {
                ui.strong(s.sec_perf);
                egui::Grid::new("cfg_perf")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(s.lbl_dial_race);
                        ui.checkbox(&mut self.cfg.dial_race, s.chk_enabled);
                        ui.end_row();

                        ui.label(s.lbl_max_attempts);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.dial_race_max)
                                .desired_width(100.0),
                        );
                        ui.end_row();

                        ui.label(s.lbl_hedge_ms);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.dial_hedge_ms)
                                .desired_width(100.0),
                        );
                        ui.end_row();

                        ui.label(s.lbl_warm_pool);
                        ui.checkbox(&mut self.cfg.warm_pool, s.chk_enabled);
                        ui.end_row();

                        ui.label(s.lbl_warm_size_age);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.warm_pool_size)
                                    .desired_width(60.0),
                            );
                            ui.label("/");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.warm_max_age_ms)
                                    .desired_width(100.0),
                            );
                        });
                        ui.end_row();
                    });
            });

            ui.add_space(8.0);

            ui.group(|ui| {
                ui.strong(s.sec_watchdog);
                egui::Grid::new("cfg_wd")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(s.lbl_degrade_wd);
                        ui.checkbox(&mut self.cfg.selfheal_degrade, s.chk_sliding_window);
                        ui.end_row();

                        ui.label(s.lbl_fail_uptime);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.selfheal_fail_threshold)
                                    .desired_width(60.0),
                            );
                            ui.label("/");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.selfheal_min_uptime_ms)
                                    .desired_width(100.0),
                            );
                        });
                        ui.end_row();

                        ui.label(s.lbl_probe_interval);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.selfprobe_ms)
                                .desired_width(100.0),
                        );
                        ui.end_row();

                        ui.label(s.lbl_probe_target);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.selfprobe_target)
                                .desired_width(240.0),
                        );
                        ui.end_row();
                    });
            });

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button(s.btn_save_env).clicked() {
                    self.save_all();
                }
                if ui.button(s.btn_reload_disk).clicked() {
                    self.cfg = RelayConfig::load_from_file(&self.env_path);
                    self.lines = load_local_lines(&self.lines_path);
                }
            });
        });
    }

    fn render_logs(&mut self, ui: &mut egui::Ui) {
        let s = tr(self.lang);
        ui.horizontal(|ui| {
            ui.heading(s.logs_heading);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(s.btn_clear).clicked() {
                    self.logs.lock().unwrap().clear();
                }
                if ui.button(s.btn_copy_all).clicked() {
                    let all = self
                        .logs
                        .lock()
                        .unwrap()
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n");
                    ui.ctx().copy_text(all);
                }
            });
        });
        ui.separator();

        let snapshot: Vec<String> = self.logs.lock().unwrap().iter().cloned().collect();
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for line in &snapshot {
                    ui.monospace(line);
                }
            });
    }

    fn render_system(&mut self, ui: &mut egui::Ui) {
        let s = tr(self.lang);
        ui.heading(s.system_heading);
        ui.add_space(6.0);

        let (update_status, avail_update) = {
            let st = self.async_state.lock().unwrap();
            (st.update_status.clone(), st.available_update.clone())
        };
        let busy = self.update_busy.load(Ordering::Relaxed);
        let mut upgrade_to_run: Option<ReleaseInfo> = None;

        ui.group(|ui| {
            ui.strong(s.sec_updates);
            ui.label(s.update_preserve_note);
            ui.add_space(4.0);
            egui::Grid::new("sys_update_grid")
                .num_columns(2)
                .spacing([12.0, 6.0])
                .show(ui, |ui| {
                    ui.label(s.lbl_current_ver);
                    ui.monospace(format!("v{CURRENT_VERSION}"));
                    ui.end_row();

                    ui.label(s.lbl_update_repo);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.update_repo).desired_width(260.0),
                    );
                    ui.end_row();
                });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!busy, egui::Button::new(s.btn_check_update))
                    .clicked()
                {
                    self.trigger_update_check(false);
                }
                if let Some(info) = avail_update {
                    let btn = egui::Button::new(
                        egui::RichText::new(format!("⬆ {} ({})", s.btn_upgrade_now, info.tag_name))
                            .color(egui::Color32::WHITE)
                            .strong(),
                    )
                    .fill(egui::Color32::from_rgb(39, 174, 96));
                    if ui.add_enabled(!busy, btn).clicked() {
                        upgrade_to_run = Some(info);
                    }
                }
            });

            if !update_status.is_empty() {
                ui.add_space(4.0);
                ui.monospace(&update_status);
            }
        });

        if let Some(info) = upgrade_to_run {
            self.trigger_upgrade(info);
        }

        ui.add_space(8.0);

        ui.group(|ui| {
            ui.strong(s.sec_portable);
            ui.label(s.portable_desc_1);
            ui.label(s.portable_desc_2);
            ui.add_space(6.0);

            if !self.confirm_clean {
                if ui.button(s.btn_clean_data).clicked() {
                    self.confirm_clean = true;
                }
            } else {
                ui.horizontal(|ui| {
                    if ui.button(s.btn_confirm_clean).clicked() {
                        self.confirm_clean = false;
                        self.relay.stop();
                        let _ = fs::remove_file(&self.env_path);
                        let _ = fs::remove_file(&self.lines_path);
                        self.cfg = RelayConfig::default();
                        self.lines.clear();
                        push_log(&self.logs, "[manager] deleted relay.env and lines.json");
                    }
                    if ui.button(s.btn_cancel).clicked() {
                        self.confirm_clean = false;
                    }
                });
            }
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
            fonts.font_data.insert(
                "system_ui".to_owned(),
                egui::FontData::from_owned(bytes),
            );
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
            .with_inner_size([960.0, 640.0])
            .with_min_inner_size([760.0, 500.0]),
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
