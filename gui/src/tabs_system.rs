use std::fs;
use std::sync::atomic::Ordering;

use eframe::egui;

use crate::env_store::RelayConfig;
use crate::i18n::tr;
use crate::process::push_log;
use crate::updater::{ReleaseInfo, CURRENT_VERSION};
use crate::win_shell::{
    cleanup_tray_icon, create_desktop_shortcut, has_start_menu_shortcut,
    install_to_local_appdata_and_pin, is_autostart_enabled, open_start_menu_folder,
    pin_current_to_start_menu, remove_all_windows_integrations, set_autostart_minimized,
    spawn_installed_exe,
};
use crate::ManagerApp;

impl ManagerApp {
    pub(crate) fn render_logs(&mut self, ui: &mut egui::Ui) {
        let s = tr(self.lang);
        ui.horizontal(|ui| {
            ui.heading(s.logs_heading);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(s.btn_clear).clicked() {
                    self.logs.lock().unwrap_or_else(|e| e.into_inner()).clear();
                }
                if ui.button(s.btn_copy_all).clicked() {
                    let all = self
                        .logs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n");
                    ui.ctx().copy_text(all);
                }
            });
        });
        ui.separator();

        let snapshot: Vec<String> = self
            .logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for line in &snapshot {
                    ui.monospace(line);
                }
            });
    }

    pub(crate) fn render_system(&mut self, ui: &mut egui::Ui) {
        let s = tr(self.lang);
        ui.heading(s.system_heading);
        ui.add_space(6.0);

        let (update_status, avail_update, action_msg) = {
            let st = self.async_state.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.update_status.clone(),
                st.available_update.clone(),
                st.action_msg.clone(),
            )
        };
        let busy = self.update_busy.load(Ordering::Relaxed);
        let mut upgrade_to_run: Option<ReleaseInfo> = None;

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.group(|ui| {
                ui.strong(s.sec_win_shell);
                ui.label(s.win_shell_desc);
                ui.add_space(4.0);

                ui.horizontal_wrapped(|ui| {
                    let startup_color = if self.win_autostart_enabled {
                        egui::Color32::from_rgb(46, 204, 113)
                    } else {
                        egui::Color32::from_rgb(160, 170, 180)
                    };
                    let startup_txt = if self.win_autostart_enabled {
                        s.badge_startup_on
                    } else {
                        s.badge_startup_off
                    };
                    ui.colored_label(startup_color, startup_txt);
                    ui.separator();

                    let sm_color = if self.win_start_menu_pinned {
                        egui::Color32::from_rgb(46, 204, 113)
                    } else {
                        egui::Color32::from_rgb(160, 170, 180)
                    };
                    let sm_txt = if self.win_start_menu_pinned {
                        s.badge_startmenu_yes
                    } else {
                        s.badge_startmenu_no
                    };
                    ui.colored_label(sm_color, sm_txt);
                });

                ui.add_space(4.0);
                if ui
                    .checkbox(&mut self.cfg.auto_start_relay, s.chk_auto_start_relay)
                    .changed()
                {
                    self.save_all();
                }
                if ui
                    .checkbox(&mut self.cfg.close_to_tray, s.chk_close_to_tray)
                    .changed()
                {
                    self.save_all();
                }
                let mut auto_win = self.win_autostart_enabled;
                if ui.checkbox(&mut auto_win, s.chk_win_startup).changed() {
                    match set_autostart_minimized(auto_win, None) {
                        Ok(msg) => {
                            self.win_autostart_enabled = auto_win;
                            push_log(&self.logs, format!("[win-shell] {msg}"));
                            self.set_action_msg(msg);
                        }
                        Err(e) => self.set_action_msg(e),
                    }
                }

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    let install_btn = egui::Button::new(
                        egui::RichText::new(s.btn_install_appdata_pin)
                            .color(egui::Color32::WHITE)
                            .strong(),
                    )
                    .fill(egui::Color32::from_rgb(39, 174, 96));
                    if ui.add(install_btn).clicked() {
                        self.save_all();
                        match install_to_local_appdata_and_pin(&self.root_dir, true) {
                            Ok((dest, switched_exe)) => {
                                if let Some(dest_exe) = switched_exe {
                                    self.relay.stop();
                                    cleanup_tray_icon();
                                    win_hwnd_ffi::release_single_instance();
                                    if spawn_installed_exe(&dest_exe, &dest).is_ok() {
                                        std::process::exit(0);
                                    }
                                }
                                self.win_autostart_enabled = is_autostart_enabled();
                                self.win_start_menu_pinned = has_start_menu_shortcut();
                                let msg = format!(
                                    "Installed to {} + added to Start Menu & Windows Startup",
                                    dest.display()
                                );
                                push_log(&self.logs, format!("[win-shell] {msg}"));
                                self.set_action_msg(msg);
                            }
                            Err(e) => self.set_action_msg(e),
                        }
                    }

                    if ui.button(s.btn_pin_start_menu).clicked() {
                        match pin_current_to_start_menu(&self.root_dir) {
                            Ok(lnk) => {
                                self.win_start_menu_pinned = true;
                                let msg = format!("Added Start Menu shortcut: {}", lnk.display());
                                push_log(&self.logs, format!("[win-shell] {msg}"));
                                self.set_action_msg(msg);
                            }
                            Err(e) => self.set_action_msg(e),
                        }
                    }

                    if ui.button(s.btn_open_start_folder).clicked() {
                        open_start_menu_folder();
                    }

                    if ui.button(s.btn_desktop_shortcut).clicked() {
                        match create_desktop_shortcut(&self.root_dir) {
                            Ok(lnk) => {
                                let msg = format!("Created Desktop shortcut: {}", lnk.display());
                                push_log(&self.logs, format!("[win-shell] {msg}"));
                                self.set_action_msg(msg);
                            }
                            Err(e) => self.set_action_msg(e),
                        }
                    }

                    if ui.button(s.btn_remove_win_shell).clicked() {
                        let msg = remove_all_windows_integrations();
                        self.win_autostart_enabled = false;
                        self.win_start_menu_pinned = false;
                        push_log(&self.logs, format!("[win-shell] {msg}"));
                        self.set_action_msg(msg);
                    }
                });

                if !action_msg.is_empty() {
                    ui.add_space(4.0);
                    ui.colored_label(egui::Color32::from_rgb(100, 181, 246), &action_msg);
                }
            });

            ui.add_space(8.0);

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
                            egui::RichText::new(format!(
                                "⬆ {} ({})",
                                s.btn_upgrade_now, info.tag_name
                            ))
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
                            let _ = fs::remove_file(&self.users_path);
                            self.cfg = RelayConfig::default();
                            self.lines.clear();
                            self.users.clear();
                            push_log(
                                &self.logs,
                                "[manager] deleted relay.env, users.json and lines.json",
                            );
                        }
                        if ui.button(s.btn_cancel).clicked() {
                            self.confirm_clean = false;
                        }
                    });
                }
            });
        });
    }
}
