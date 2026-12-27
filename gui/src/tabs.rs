use std::fs;
use std::sync::atomic::Ordering;
use std::time::Duration;

use eframe::egui;

use crate::env_store::{
    generate_short_token, generate_uuid_v4, load_editable_users, load_local_lines, ConfigMode,
    EditableLine, EditableUser, RelayConfig,
};
use crate::i18n::tr;
use crate::process::push_log;
use crate::updater::{ReleaseInfo, CURRENT_VERSION};
use crate::ManagerApp;

impl ManagerApp {
    pub(crate) fn render_dashboard(&mut self, ui: &mut egui::Ui, is_running: bool) {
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
            let st = self.async_state.lock().unwrap_or_else(|e| e.into_inner());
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
        } else if let Some(first_u) = self
            .users
            .iter()
            .find(|u| u.enabled && !u.username.trim().is_empty())
        {
            format!("{}:{}@", first_u.username.trim(), first_u.password)
        } else {
            String::new()
        };
        let http_addr = format!(
            "http://{auth_prefix}{host_disp}:{}",
            self.cfg.local_http_port.trim()
        );
        let socks_addr = format!(
            "socks5h://{auth_prefix}{host_disp}:{}",
            self.cfg.local_socks_port.trim()
        );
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
                } else if self.cfg.active_line.eq_ignore_ascii_case("home") {
                    "home (Reverse Tunnel)".to_string()
                } else if self.cfg.active_line.is_empty() {
                    "auto (Home Tunnel -> Line -> Direct)".to_string()
                } else {
                    self.cfg.active_line.clone()
                };
                ui.horizontal(|ui| {
                    ui.strong(&active_label);
                    if ui.small_button(s.btn_use_direct).clicked() {
                        self.cfg.active_line = "direct".to_string();
                        self.relay.set_active_line("direct".to_string());
                        self.set_action_msg("Active exit switched to direct (Home IP)");
                    }
                    if ui.small_button(s.btn_use_home_tunnel).clicked() {
                        self.cfg.active_line = "home".to_string();
                        self.relay.set_active_line("home".to_string());
                        self.set_action_msg("Active exit switched to home (Reverse Tunnel)");
                    }
                });
                ui.end_row();

                ui.strong(s.btn_test_proxy_ip);
                ui.label(if proxy_ip_check.is_empty() {
                    "—"
                } else {
                    &proxy_ip_check
                });
                ui.end_row();

                ui.strong(s.lbl_users_count);
                ui.label(format!("{}", self.users.len()));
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
            egui::ScrollArea::vertical()
                .max_height(220.0)
                .show(ui, |ui| {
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
                            let mut copied_id: Option<String> = None;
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
                                        copied_id = Some(item.id.clone());
                                    }
                                });
                                ui.end_row();
                            }
                            if let Some(id) = copied_id {
                                self.set_action_msg(format!("Copied VLESS URI for {id}"));
                            }
                            if let Some(id) = select_line_id {
                                self.cfg.active_line = id.clone();
                                self.relay.set_active_line(id.clone());
                                self.set_action_msg(format!("Active proxy line switched to {id}"));
                            }
                        });
                });
        }
    }

    pub(crate) fn render_users(&mut self, ui: &mut egui::Ui) {
        let s = tr(self.lang);
        ui.horizontal(|ui| {
            ui.heading(s.users_heading);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(s.btn_save_users).clicked() {
                    self.save_all();
                }
                if ui.button(s.btn_add_user).clicked() {
                    self.users
                        .push(EditableUser::new_default(self.users.len() + 1));
                }
            });
        });
        ui.label(egui::RichText::new(s.users_subtitle).weak().small());
        ui.add_space(6.0);

        if self.users.is_empty() {
            ui.label(s.no_users_hint);
            return;
        }

        let host_for_copy = if !self.cfg.public_host.trim().is_empty() {
            self.cfg.public_host.trim().to_string()
        } else {
            "127.0.0.1".to_string()
        };
        let http_p = self.cfg.local_http_port.trim().to_string();
        let socks_p = self.cfg.local_socks_port.trim().to_string();

        let mut delete_idx: Option<usize> = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (idx, item) in self.users.iter_mut().enumerate() {
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut item.enabled, "");
                        ui.label(s.col_user);
                        ui.add(egui::TextEdit::singleline(&mut item.username).desired_width(110.0));
                        ui.label(s.col_pass);
                        ui.add(egui::TextEdit::singleline(&mut item.password).desired_width(140.0));
                        if ui.small_button(s.btn_gen_pass).clicked() {
                            item.password = generate_short_token();
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button(s.btn_delete).clicked() {
                                delete_idx = Some(idx);
                            }
                            if ui.small_button("SOCKS5").clicked() {
                                let url = format!(
                                    "socks5h://{}:{}@{host_for_copy}:{socks_p}",
                                    item.username.trim(),
                                    item.password
                                );
                                ui.ctx().copy_text(url);
                            }
                            if ui.small_button("HTTP").clicked() {
                                let url = format!(
                                    "http://{}:{}@{host_for_copy}:{http_p}",
                                    item.username.trim(),
                                    item.password
                                );
                                ui.ctx().copy_text(url);
                            }
                        });
                    });
                    ui.horizontal(|ui| {
                        ui.label(s.col_max_conns);
                        ui.add(egui::TextEdit::singleline(&mut item.max_conns).desired_width(55.0));
                        ui.label(s.col_quota_gb);
                        ui.add(egui::TextEdit::singleline(&mut item.quota_gb).desired_width(60.0));
                        ui.label(s.col_speed_kbps);
                        ui.add(
                            egui::TextEdit::singleline(&mut item.rate_limit_kbps)
                                .desired_width(70.0),
                        );
                        ui.label(s.col_note);
                        ui.add(egui::TextEdit::singleline(&mut item.note).desired_width(180.0));
                    });
                });
                ui.add_space(4.0);
            }
        });

        if let Some(i) = delete_idx {
            self.users.remove(i);
        }
    }

    pub(crate) fn render_lines(&mut self, ui: &mut egui::Ui) {
        let s = tr(self.lang);
        ui.horizontal(|ui| {
            ui.heading(s.lines_heading);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(s.btn_save_lines).clicked() {
                    self.save_all();
                }
                if ui.button(s.btn_add_line).clicked() {
                    self.lines
                        .push(EditableLine::new_default(self.lines.len() + 1));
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

    pub(crate) fn render_config(&mut self, ui: &mut egui::Ui) {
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
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.local_http_port)
                                .desired_width(120.0),
                        );
                        ui.end_row();

                        ui.label(s.lbl_socks_proxy);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.local_socks_port)
                                .desired_width(120.0),
                        );
                        ui.end_row();

                        ui.label(s.lbl_allow_lan);
                        ui.checkbox(&mut self.cfg.allow_lan, s.chk_enabled);
                        ui.end_row();

                        ui.label(s.lbl_block_lan_ssrf);
                        ui.checkbox(&mut self.cfg.block_private_egress, s.chk_enabled);
                        ui.end_row();

                        ui.label(s.lbl_proxy_user);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.proxy_user)
                                .hint_text("Optional master username")
                                .desired_width(220.0),
                        );
                        ui.end_row();

                        ui.label(s.lbl_proxy_pass);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.proxy_pass)
                                    .password(!self.show_token)
                                    .hint_text("Master password")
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

                        ui.label(s.lbl_admin_token);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.admin_token)
                                .password(!self.show_token)
                                .hint_text("Optional token for /_admin/* API")
                                .desired_width(280.0),
                        );
                        ui.end_row();
                    });
            });

            ui.add_space(8.0);

            ui.group(|ui| {
                ui.strong(s.sec_tunnel);
                egui::Grid::new("cfg_tunnel")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(s.lbl_tunnel_url);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.tunnel_hub_url)
                                .hint_text("ws://YOUR_VPS_IP:3000/_tunnel/ws or wss://...")
                                .desired_width(360.0),
                        );
                        ui.end_row();

                        ui.label(s.lbl_tunnel_secret);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.tunnel_secret)
                                    .password(!self.show_token)
                                    .hint_text("Shared secret between Home PC & VPS Hub")
                                    .desired_width(280.0),
                            );
                            if ui.small_button(s.btn_gen_pass).clicked() {
                                self.cfg.tunnel_secret = generate_uuid_v4();
                            }
                        });
                        ui.end_row();

                        ui.label(s.lbl_tunnel_agent_id);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.tunnel_agent_id)
                                .hint_text("home-main")
                                .desired_width(180.0),
                        );
                        ui.end_row();

                        ui.label(s.lbl_config_source);
                        ui.horizontal(|ui| {
                            ui.radio_value(&mut self.cfg.mode, ConfigMode::LocalUi, s.mode_local);
                            ui.radio_value(
                                &mut self.cfg.mode,
                                ConfigMode::RemoteUrl,
                                s.mode_remote,
                            );
                        });
                        ui.end_row();

                        if self.cfg.mode == ConfigMode::RemoteUrl {
                            ui.label(s.lbl_config_url);
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.remote_config_url)
                                    .hint_text("https://.../lines.json")
                                    .desired_width(360.0),
                            );
                            ui.end_row();

                            ui.label(s.lbl_config_token);
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.config_token)
                                    .password(!self.show_token)
                                    .desired_width(280.0),
                            );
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
                    self.users = load_editable_users(&self.users_path);
                }
            });
        });
    }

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

        let (update_status, avail_update) = {
            let st = self.async_state.lock().unwrap_or_else(|e| e.into_inner());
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
                    ui.add(egui::TextEdit::singleline(&mut self.update_repo).desired_width(260.0));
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
    }
}
