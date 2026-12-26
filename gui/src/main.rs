#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod env_store;
mod i18n;
mod process;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use serde::Deserialize;

use crate::env_store::{resolve_root_dir, RelayConfig};
use crate::i18n::{tr, Lang};
use crate::process::{
    find_relay_binary, find_singbox_binary, open_folder, push_log, query_windows_task_status,
    run_ps_script, ProcessController,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tab {
    Dashboard,
    Config,
    Logs,
    System,
}

#[derive(Debug, Clone)]
struct LinePreview {
    id: String,
    path: String,
    upstream: String,
    uuid_masked: String,
}

#[derive(Debug, Deserialize)]
struct RemoteConfigPreview {
    #[serde(default)]
    lines: HashMap<String, RemoteLinePreview>,
}

#[derive(Debug, Deserialize)]
struct RemoteLinePreview {
    uuid: String,
    path: String,
    ur_host: String,
    ur_port: u16,
}

#[derive(Default)]
struct AsyncStatus {
    local_check: String,
    config_check: String,
    lines: Vec<LinePreview>,
    action_msg: String,
    busy: bool,
}

struct ManagerApp {
    root_dir: PathBuf,
    env_path: PathBuf,
    cfg: RelayConfig,
    lang: Lang,
    show_token: bool,
    tab: Tab,
    proc: ProcessController,
    task_status: String,
    async_state: Arc<Mutex<AsyncStatus>>,
    confirm_uninstall: bool,
}

impl ManagerApp {
    fn new() -> Self {
        let root_dir = resolve_root_dir();
        let env_path = root_dir.join("relay.env");
        let cfg = RelayConfig::load_from_file(&env_path);
        let task_status = query_windows_task_status();
        let proc = ProcessController::new();
        push_log(
            &proc.logs,
            format!("[manager] workspace: {}", root_dir.display()),
        );

        Self {
            root_dir,
            env_path,
            cfg,
            lang: Lang::En,
            show_token: false,
            tab: Tab::Dashboard,
            proc,
            task_status,
            async_state: Arc::new(Mutex::new(AsyncStatus::default())),
            confirm_uninstall: false,
        }
    }

    fn save_config(&mut self) {
        match self.cfg.save_to_file(&self.env_path) {
            Ok(()) => {
                let msg = format!("Saved {}", self.env_path.display());
                push_log(&self.proc.logs, format!("[manager] {msg}"));
                self.async_state.lock().unwrap().action_msg = msg;
            }
            Err(e) => {
                push_log(&self.proc.logs, format!("[err] {e}"));
                self.async_state.lock().unwrap().action_msg = e;
            }
        }
    }

    fn trigger_local_check(&self) {
        let port = self.cfg.port.trim().to_string();
        let state = self.async_state.clone();
        let logs = self.proc.logs.clone();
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

    fn trigger_config_check(&self) {
        let url = self.cfg.config_url.trim().to_string();
        let token = self.cfg.config_token.trim().to_string();
        let state = self.async_state.clone();
        let logs = self.proc.logs.clone();

        if url.is_empty() {
            state.lock().unwrap().config_check = "CONFIG_URL is empty".to_string();
            return;
        }
        state.lock().unwrap().config_check = "Fetching...".to_string();

        thread::spawn(move || {
            let client = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(12))
                .build();
            let result = client.and_then(|c| {
                let mut req = c.get(&url).header("User-Agent", "relay-manager");
                if !token.is_empty() {
                    req = req.header("x-config-token", token);
                }
                req.send()
            });

            match result {
                Ok(resp) if resp.status().is_success() => {
                    match resp.json::<RemoteConfigPreview>() {
                        Ok(parsed) => {
                            let mut previews: Vec<LinePreview> = parsed
                                .lines
                                .into_iter()
                                .map(|(id, l)| {
                                    let masked = if l.uuid.len() >= 8 {
                                        format!(
                                            "{}...{}",
                                            &l.uuid[..4],
                                            &l.uuid[l.uuid.len() - 4..]
                                        )
                                    } else {
                                        "****".to_string()
                                    };
                                    LinePreview {
                                        id,
                                        path: l.path,
                                        upstream: format!("{}:{}", l.ur_host, l.ur_port),
                                        uuid_masked: masked,
                                    }
                                })
                                .collect();
                            previews.sort_by(|a, b| a.id.cmp(&b.id));
                            let msg = format!("OK — {} line(s) found", previews.len());
                            push_log(&logs, format!("[config] {msg}"));
                            let mut st = state.lock().unwrap();
                            st.config_check = msg;
                            st.lines = previews;
                        }
                        Err(e) => {
                            let msg = format!("Invalid JSON: {e}");
                            push_log(&logs, format!("[config] {msg}"));
                            state.lock().unwrap().config_check = msg;
                        }
                    }
                }
                Ok(resp) => {
                    let msg = format!("HTTP {}", resp.status());
                    push_log(&logs, format!("[config] {msg}"));
                    state.lock().unwrap().config_check = msg;
                }
                Err(e) => {
                    let msg = format!("Fetch error: {e}");
                    push_log(&logs, format!("[config] {msg}"));
                    state.lock().unwrap().config_check = msg;
                }
            }
        });
    }

    fn run_background_script(
        &self,
        script_rel: &'static str,
        args: &'static [&'static str],
        label: &'static str,
    ) {
        let root = self.root_dir.clone();
        let state = self.async_state.clone();
        let logs = self.proc.logs.clone();
        {
            let mut st = state.lock().unwrap();
            st.busy = true;
            st.action_msg = format!("Running {label}...");
        }
        thread::spawn(move || {
            let res = run_ps_script(&root, script_rel, args);
            let mut st = state.lock().unwrap();
            st.busy = false;
            match res {
                Ok(out) => {
                    for line in out.lines().filter(|l| !l.trim().is_empty()) {
                        push_log(&logs, format!("[ps] {line}"));
                    }
                    st.action_msg = format!("{label}: completed.");
                }
                Err(err) => {
                    push_log(&logs, format!("[err] {label}: {err}"));
                    st.action_msg = format!("{label} failed (see Logs tab).");
                }
            }
        });
    }
}

impl eframe::App for ManagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(250));
        let is_running = self.proc.is_running();
        let s = tr(self.lang);

        // Top bar with status badge and EN/VI language toggle
        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading(s.app_title);
                ui.separator();
                let (dot_color, status_text) = if is_running {
                    (egui::Color32::from_rgb(46, 204, 113), s.status_running_gui)
                } else if self.task_status.contains("Running") {
                    (egui::Color32::from_rgb(52, 152, 219), s.status_running_task)
                } else {
                    (egui::Color32::from_rgb(231, 76, 60), s.status_stopped)
                };
                ui.colored_label(dot_color, format!("● {status_text}"));

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.selectable_value(&mut self.lang, Lang::Vi, Lang::Vi.label());
                    ui.selectable_value(&mut self.lang, Lang::En, Lang::En.label());
                    ui.separator();
                    ui.label(
                        egui::RichText::new(format!("{} {}", s.port_label, self.cfg.port))
                            .weak()
                            .small(),
                    );
                });
            });
        });

        // Left sidebar navigation
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .default_width(175.0)
            .show(ctx, |ui| {
                ui.add_space(6.0);
                ui.selectable_value(&mut self.tab, Tab::Dashboard, s.tab_dashboard);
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

        // Main panel
        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            Tab::Dashboard => self.render_dashboard(ui, is_running),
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
                    self.save_config();
                    if let Err(e) = self.proc.start(&self.root_dir) {
                        self.async_state.lock().unwrap().action_msg = e.clone();
                        push_log(&self.proc.logs, format!("[err] {e}"));
                    }
                }
                if ui
                    .add_enabled(is_running, egui::Button::new(format!("■ {}", s.btn_stop)))
                    .clicked()
                {
                    self.proc.stop();
                }
                if ui.button(format!("↻ {}", s.btn_restart)).clicked() {
                    self.proc.stop();
                    self.save_config();
                    if let Err(e) = self.proc.start(&self.root_dir) {
                        self.async_state.lock().unwrap().action_msg = e.clone();
                    }
                }
                ui.separator();
                if ui.button(s.btn_test_local).clicked() {
                    self.trigger_local_check();
                }
                if ui.button(s.btn_fetch_config).clicked() {
                    self.trigger_config_check();
                }
            });
        });

        ui.add_space(8.0);

        let relay_bin = find_relay_binary(&self.root_dir);
        let singbox_bin = find_singbox_binary(&self.root_dir);
        let (local_check, config_check, lines, action_msg, busy) = {
            let st = self.async_state.lock().unwrap();
            (
                st.local_check.clone(),
                st.config_check.clone(),
                st.lines.clone(),
                st.action_msg.clone(),
                st.busy,
            )
        };

        egui::Grid::new("status_grid")
            .num_columns(2)
            .spacing([16.0, 6.0])
            .show(ui, |ui| {
                ui.strong(s.lbl_relay_bin);
                match relay_bin {
                    Some(p) => ui.colored_label(
                        egui::Color32::from_rgb(46, 204, 113),
                        p.display().to_string(),
                    ),
                    None => ui.colored_label(
                        egui::Color32::from_rgb(231, 76, 60),
                        s.msg_missing_relay,
                    ),
                };
                ui.end_row();

                ui.strong(s.lbl_singbox_bin);
                ui.horizontal(|ui| match singbox_bin {
                    Some(p) => {
                        ui.colored_label(
                            egui::Color32::from_rgb(46, 204, 113),
                            p.display().to_string(),
                        );
                    }
                    None => {
                        ui.colored_label(
                            egui::Color32::from_rgb(241, 196, 15),
                            s.msg_singbox_missing,
                        );
                        if ui
                            .add_enabled(!busy, egui::Button::new(s.btn_download_singbox))
                            .clicked()
                        {
                            self.run_background_script(
                                "scripts\\setup-windows.ps1",
                                &[],
                                "setup-windows",
                            );
                        }
                    }
                });
                ui.end_row();

                ui.strong(s.lbl_bg_task);
                ui.horizontal(|ui| {
                    ui.label(&self.task_status);
                    if ui.small_button(s.btn_refresh).clicked() {
                        self.task_status = query_windows_task_status();
                    }
                });
                ui.end_row();

                ui.strong(s.lbl_local_check);
                ui.label(if local_check.is_empty() {
                    "—"
                } else {
                    &local_check
                });
                ui.end_row();

                ui.strong(s.lbl_config_check);
                ui.label(if config_check.is_empty() {
                    "—"
                } else {
                    &config_check
                });
                ui.end_row();
            });

        if !action_msg.is_empty() {
            ui.add_space(6.0);
            ui.colored_label(egui::Color32::from_rgb(100, 181, 246), action_msg);
        }

        if !lines.is_empty() {
            ui.add_space(10.0);
            ui.heading(s.lines_heading);
            egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                egui::Grid::new("lines_table")
                    .striped(true)
                    .num_columns(4)
                    .spacing([18.0, 5.0])
                    .show(ui, |ui| {
                        ui.strong(s.col_id);
                        ui.strong(s.col_path);
                        ui.strong(s.col_upstream);
                        ui.strong(s.col_uuid);
                        ui.end_row();

                        for l in &lines {
                            ui.label(&l.id);
                            ui.monospace(&l.path);
                            ui.monospace(&l.upstream);
                            ui.monospace(&l.uuid_masked);
                            ui.end_row();
                        }
                    });
            });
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
                        ui.label(s.lbl_port);
                        ui.add(egui::TextEdit::singleline(&mut self.cfg.port).desired_width(120.0));
                        ui.end_row();

                        ui.label(s.lbl_config_url);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.config_url)
                                .hint_text("https://example.com/lines.json")
                                .desired_width(440.0),
                        );
                        ui.end_row();

                        ui.label(s.lbl_config_token);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.config_token)
                                    .password(!self.show_token)
                                    .hint_text("Optional x-config-token")
                                    .desired_width(360.0),
                            );
                            ui.checkbox(&mut self.show_token, s.chk_show);
                        });
                        ui.end_row();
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
                    self.save_config();
                }
                if ui.button(s.btn_reload_disk).clicked() {
                    self.cfg = RelayConfig::load_from_file(&self.env_path);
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
                    self.proc.logs.lock().unwrap().clear();
                }
                if ui.button(s.btn_copy_all).clicked() {
                    let all = self
                        .proc
                        .logs
                        .lock()
                        .unwrap()
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n");
                    ui.output_mut(|o| o.copied_text = all);
                }
            });
        });
        ui.separator();

        let snapshot: Vec<String> = self.proc.logs.lock().unwrap().iter().cloned().collect();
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

        let busy = self.async_state.lock().unwrap().busy;

        ui.group(|ui| {
            ui.strong(s.sec_task);
            ui.label(format!("{} {}", s.lbl_current_status, self.task_status));
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!busy, egui::Button::new(s.btn_install_task))
                    .clicked()
                {
                    self.save_config();
                    self.proc.stop();
                    self.run_background_script(
                        "scripts\\setup-windows.ps1",
                        &["-InstallTask"],
                        "Install Scheduled Task",
                    );
                    self.task_status = query_windows_task_status();
                }
                if ui
                    .add_enabled(!busy, egui::Button::new(s.btn_remove_task))
                    .clicked()
                {
                    self.run_background_script(
                        "scripts\\uninstall-windows.ps1",
                        &[],
                        "Remove Task & Binaries",
                    );
                    self.task_status = query_windows_task_status();
                }
            });
        });

        ui.add_space(10.0);

        ui.group(|ui| {
            ui.colored_label(egui::Color32::from_rgb(231, 76, 60), s.sec_uninstall);
            ui.label(s.uninstall_desc_1);
            ui.label(s.uninstall_desc_2);
            ui.add_space(6.0);
            if !self.confirm_uninstall {
                if ui.button(s.btn_clean_uninstall).clicked() {
                    self.confirm_uninstall = true;
                }
            } else {
                ui.horizontal(|ui| {
                    if ui.button(s.btn_confirm_clean).clicked() {
                        self.confirm_uninstall = false;
                        self.proc.stop();
                        self.run_background_script(
                            "scripts\\uninstall-windows.ps1",
                            &[],
                            "Clean Uninstall",
                        );
                        self.task_status = query_windows_task_status();
                    }
                    if ui.button(s.btn_cancel).clicked() {
                        self.confirm_uninstall = false;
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
            .with_inner_size([920.0, 620.0])
            .with_min_inner_size([740.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Free Home Line Manager",
        options,
        Box::new(|cc| {
            install_system_fonts(&cc.egui_ctx);
            Ok(Box::new(ManagerApp::new()))
        }),
    )
}
