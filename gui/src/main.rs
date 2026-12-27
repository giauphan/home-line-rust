#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod env_store;
mod i18n;
mod process;
mod tabs;
mod tabs_system;
mod updater;
mod win_shell;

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
use crate::win_shell::{
    build_app_icon_rgba, cleanup_tray_icon, has_start_menu_shortcut, is_autostart_enabled,
    parse_cli_mode, CliLaunchMode, TrayAction, TrayController, ICON_DIM,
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

struct RelayRuntimeCore {
    rt: Option<tokio::runtime::Runtime>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

#[derive(Clone)]
pub(crate) struct EmbeddedRelay {
    core: Arc<Mutex<RelayRuntimeCore>>,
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
            core: Arc::new(Mutex::new(RelayRuntimeCore {
                rt,
                shutdown_tx: None,
            })),
            running: Arc::new(AtomicBool::new(false)),
            active_line: Arc::new(RwLock::new(String::new())),
            logs,
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub(crate) fn start(&self, settings: Arc<relay_entry_rs::config::Settings>) {
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
        if guard.rt.is_none() {
            self.running.store(false, Ordering::SeqCst);
            push_log(&self.logs, "[err] runtime unavailable");
            return;
        }
        let (tx, rx) = oneshot::channel::<()>();
        guard.shutdown_tx = Some(tx);
        let Some(ref rt) = guard.rt else {
            return;
        };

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
        let guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref rt) = guard.rt {
            let active = self.active_line.clone();
            rt.spawn(async move {
                *active.write().await = id;
            });
        }
    }

    pub(crate) fn stop(&self) {
        let tx_opt = self
            .core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shutdown_tx
            .take();
        if let Some(tx) = tx_opt {
            let _ = tx.send(());
            self.running.store(false, Ordering::SeqCst);
            push_log(&self.logs, "[gateway] stop requested");
        }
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
    pub(crate) latest_settings: Arc<Mutex<Arc<relay_entry_rs::config::Settings>>>,
    pub(crate) logs: LogBuffer,
    pub(crate) async_state: Arc<Mutex<AsyncStatus>>,
    pub(crate) update_repo: String,
    pub(crate) update_busy: Arc<AtomicBool>,
    pub(crate) confirm_clean: bool,
    pub(crate) tray: TrayController,
    pub(crate) main_hwnd: Option<isize>,
    pub(crate) window_hidden: Arc<AtomicBool>,
    pub(crate) force_quit: bool,
    pub(crate) win_autostart_enabled: bool,
    pub(crate) win_start_menu_pinned: bool,
}

impl ManagerApp {
    fn new(cc: &eframe::CreationContext<'_>, start_hidden: bool) -> Self {
        cleanup_old_binary();
        let root_dir = resolve_root_dir();
        let env_path = root_dir.join("relay.env");
        let lines_path = root_dir.join("lines.json");
        let users_path = root_dir.join("users.json");
        let cfg = RelayConfig::load_from_file(&env_path);
        let lines = load_local_lines(&lines_path);
        let users = load_editable_users(&users_path);

        let logs: LogBuffer = Arc::new(Mutex::new(std::collections::VecDeque::with_capacity(600)));
        push_log(
            &logs,
            format!("[manager] portable folder: {}", root_dir.display()),
        );
        let relay = EmbeddedRelay::new(logs.clone());
        let initial_settings = cfg.to_server_settings(&lines_path, &users_path);
        let latest_settings = Arc::new(Mutex::new(initial_settings));

        let main_hwnd = win_hwnd_ffi::extract_win32_hwnd(cc);
        let window_hidden = Arc::new(AtomicBool::new(start_hidden));

        let relay_for_tray = relay.clone();
        let settings_for_tray = latest_settings.clone();
        let hidden_for_tray = window_hidden.clone();
        let tray = TrayController::init(
            &cc.egui_ctx,
            main_hwnd,
            Arc::new(move |act| match act {
                TrayAction::ShowWindow => {
                    hidden_for_tray.store(false, Ordering::SeqCst);
                }
                TrayAction::StartGateway => {
                    let s = settings_for_tray
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    relay_for_tray.start(s);
                }
                TrayAction::StopGateway | TrayAction::QuitApp => {
                    relay_for_tray.stop();
                }
            }),
        );

        let mut app = Self {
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
            latest_settings,
            logs,
            async_state: Arc::new(Mutex::new(AsyncStatus::default())),
            update_repo: DEFAULT_REPO.to_string(),
            update_busy: Arc::new(AtomicBool::new(false)),
            confirm_clean: false,
            tray,
            main_hwnd,
            window_hidden,
            force_quit: false,
            win_autostart_enabled: is_autostart_enabled(),
            win_start_menu_pinned: has_start_menu_shortcut(),
        };

        if app.cfg.auto_start_relay || start_hidden {
            let settings = app
                .cfg
                .to_server_settings(&app.lines_path, &app.users_path);
            *app.latest_settings
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = settings.clone();
            app.relay.start(settings);
        }
        if start_hidden {
            push_log(
                &app.logs,
                "[tray] launched silently in Windows System Tray (--minimized)",
            );
        }
        app.tray
            .sync_status(app.relay.is_running(), app.lang == Lang::Vi);
        app.trigger_update_check(true);
        app
    }

    pub(crate) fn hide_to_tray(&self, ctx: &egui::Context) {
        if !self.tray.is_available() {
            return;
        }
        self.window_hidden.store(true, Ordering::SeqCst);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        if let Some(hwnd) = self.main_hwnd {
            win_hwnd_ffi::hide_hwnd(hwnd);
        }
        push_log(
            &self.logs,
            "[tray] minimized to Windows System Tray (Gateway keeps running in background)",
        );
    }

    pub(crate) fn quit_completely(&mut self, ctx: &egui::Context) {
        self.force_quit = true;
        self.relay.stop();
        cleanup_tray_icon();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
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
                *self
                    .latest_settings
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = self
                    .cfg
                    .to_server_settings(&self.lines_path, &self.users_path);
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
        *self
            .latest_settings
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = settings.clone();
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
        cleanup_tray_icon();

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

impl Drop for ManagerApp {
    fn drop(&mut self) {
        self.relay.stop();
        cleanup_tray_icon();
    }
}

impl eframe::App for ManagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        for act in self.tray.poll_actions() {
            match act {
                TrayAction::ShowWindow => {
                    self.window_hidden.store(false, Ordering::SeqCst);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayAction::StartGateway => {
                    if !self.relay.is_running() {
                        self.start_relay();
                    }
                }
                TrayAction::StopGateway => {
                    self.relay.stop();
                }
                TrayAction::QuitApp => {
                    self.quit_completely(ctx);
                    return;
                }
            }
        }

        if ctx.input(|i| i.viewport().close_requested())
            && !self.force_quit
            && self.cfg.close_to_tray
            && self.tray.is_available()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_to_tray(ctx);
        }

        let is_running = self.relay.is_running();
        self.tray.sync_status(is_running, self.lang == Lang::Vi);

        let poll_ms = if self.window_hidden.load(Ordering::Relaxed) {
            2000
        } else {
            250
        };
        ctx.request_repaint_after(Duration::from_millis(poll_ms));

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
                let mut trigger_hide = false;
                let mut trigger_quit = false;

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.selectable_value(&mut self.lang, Lang::Vi, Lang::Vi.label());
                    ui.selectable_value(&mut self.lang, Lang::En, Lang::En.label());
                    ui.separator();
                    if ui.small_button(s.btn_quit_app).clicked() {
                        trigger_quit = true;
                    }
                    if self.tray.is_available() && ui.small_button(s.btn_hide_tray).clicked() {
                        trigger_hide = true;
                    }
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
                if trigger_hide {
                    self.hide_to_tray(ctx);
                }
                if trigger_quit {
                    self.quit_completely(ctx);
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

fn run_headless_daemon() {
    let root_dir = resolve_root_dir();
    let env_path = root_dir.join("relay.env");
    let lines_path = root_dir.join("lines.json");
    let users_path = root_dir.join("users.json");
    let cfg = RelayConfig::load_from_file(&env_path);
    let settings = cfg.to_server_settings(&lines_path, &users_path);
    let initial_line = settings.active_line.clone();

    let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
    else {
        return;
    };

    rt.block_on(async move {
        let (tx, rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            let _ = tx.send(());
        });
        let active_line = Arc::new(RwLock::new(initial_line));
        let _ = relay_entry_rs::run_server(settings, active_line, false, rx).await;
    });
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mode = parse_cli_mode(&args);
    if mode == CliLaunchMode::HeadlessDaemon {
        run_headless_daemon();
        return Ok(());
    }

    let start_hidden = mode == CliLaunchMode::MinimizedToTray;
    let icon = egui::IconData {
        rgba: build_app_icon_rgba(),
        width: ICON_DIM,
        height: ICON_DIM,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([980.0, 660.0])
            .with_min_inner_size([780.0, 520.0])
            .with_visible(!start_hidden)
            .with_icon(Arc::new(icon)),
        ..Default::default()
    };
    eframe::run_native(
        "Free Home Line",
        options,
        Box::new(move |cc| {
            install_system_fonts(&cc.egui_ctx);
            Ok(Box::new(ManagerApp::new(cc, start_hidden)))
        }),
    )
}
