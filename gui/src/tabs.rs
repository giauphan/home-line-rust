use std::time::Duration;

use eframe::egui;

use crate::env_store::{
    generate_uuid_v4, load_editable_users, load_local_lines, ConfigMode, EditableLine, RelayConfig,
};
use crate::hub_sync::build_friend_share_card;
use crate::i18n::tr;
use crate::win_shell::{pin_current_to_start_menu, set_autostart_minimized};
use crate::{ManagerApp, Tab};

impl ManagerApp {
    pub(crate) fn render_dashboard(&mut self, ui: &mut egui::Ui, is_running: bool) {
        let s = tr(self.lang);
        ui.heading(s.control_center);
        ui.add_space(6.0);

        let mut request_hide_tray = false;
        ui.group(|ui| {
            ui.horizontal_wrapped(|ui| {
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
                if self.tray.is_available() {
                    ui.separator();
                    if ui.button(s.btn_hide_tray).clicked() {
                        request_hide_tray = true;
                    }
                }
            });

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.strong(s.lbl_bg_tray_mode);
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
                            self.set_action_msg(msg);
                        }
                        Err(e) => self.set_action_msg(e),
                    }
                }
                if !self.win_start_menu_pinned && ui.small_button(s.btn_pin_start_menu).clicked() {
                    match pin_current_to_start_menu(&self.root_dir) {
                        Ok(p) => {
                            self.win_start_menu_pinned = true;
                            self.set_action_msg(format!(
                                "Start Menu shortcut ready: {}",
                                p.display()
                            ));
                        }
                        Err(e) => self.set_action_msg(e),
                    }
                }
            });
        });

        if request_hide_tray {
            self.hide_to_tray(ui.ctx());
        }

        ui.add_space(8.0);

        let (local_check, proxy_ip_check, action_msg) = {
            let st = self.async_state.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.local_check.clone(),
                st.proxy_ip_check.clone(),
                st.action_msg.clone(),
            )
        };

        let local_host = if self.cfg.allow_lan {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        };
        let (cred_user, cred_pass) = if !self.cfg.proxy_user.trim().is_empty() {
            (
                self.cfg.proxy_user.trim().to_string(),
                self.cfg.proxy_pass.clone(),
            )
        } else if let Some(first_u) = self
            .users
            .iter()
            .find(|u| u.enabled && !u.username.trim().is_empty() && !u.password.is_empty())
        {
            (
                first_u.username.trim().to_string(),
                first_u.password.clone(),
            )
        } else {
            (String::new(), String::new())
        };
        let auth_prefix = if !cred_user.is_empty() && !cred_pass.is_empty() {
            format!("{cred_user}:{cred_pass}@")
        } else {
            String::new()
        };

        let local_http_addr = format!(
            "http://{auth_prefix}{local_host}:{}",
            self.cfg.local_http_port.trim()
        );
        let local_socks_addr = format!(
            "socks5h://{auth_prefix}{local_host}:{}",
            self.cfg.local_socks_port.trim()
        );
        let local_curl_cmd = format!(
            "curl.exe -x \"http://{auth_prefix}127.0.0.1:{}\" https://api.bringyour.com/my-ip-info",
            self.cfg.local_http_port.trim()
        );

        let pub_host_opt = self.cfg.effective_public_host();
        let pub_http_p = self.cfg.effective_public_http_port().to_string();
        let pub_socks_p = self.cfg.effective_public_socks_port().to_string();

        let mut switch_to_friends = false;

        egui::Grid::new("dash_grid")
            .num_columns(2)
            .spacing([16.0, 6.0])
            .show(ui, |ui| {
                if let Some(ref pub_host) = pub_host_opt {
                    let pub_http = format!("http://{auth_prefix}{pub_host}:{pub_http_p}");
                    let pub_socks = format!("socks5h://{auth_prefix}{pub_host}:{pub_socks_p}");
                    let pub_curl = format!("curl -x \"{pub_http}\" https://api.ipify.org");

                    ui.strong(s.lbl_public_share_row);
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(
                            egui::Color32::from_rgb(46, 204, 113),
                            egui::RichText::new(&pub_http).monospace(),
                        );
                        if ui.small_button("Copy HTTP").clicked() {
                            ui.ctx().copy_text(pub_http.clone());
                            self.set_action_msg("Đã copy link HTTP Public gửi bạn bè");
                        }
                        if ui.small_button("Copy SOCKS5").clicked() {
                            ui.ctx().copy_text(pub_socks);
                            self.set_action_msg("Đã copy link SOCKS5 Public gửi bạn bè");
                        }
                        if ui.small_button(s.btn_copy_share_card).clicked() {
                            let card = build_friend_share_card(
                                &cred_user,
                                &cred_pass,
                                pub_host,
                                &pub_http_p,
                                &pub_socks_p,
                            );
                            ui.ctx().copy_text(card);
                            self.set_action_msg("Đã copy trọn bộ tin nhắn proxy gửi bạn bè");
                        }
                        if ui.small_button(s.btn_copy_curl).clicked() {
                            ui.ctx().copy_text(pub_curl);
                        }
                        if ui.small_button(s.btn_manage_friends).clicked() {
                            switch_to_friends = true;
                        }
                    });
                    ui.end_row();
                }

                ui.strong(s.lbl_http_proxy);
                ui.horizontal(|ui| {
                    ui.monospace(&local_http_addr);
                    if ui.small_button("Copy").clicked() {
                        ui.ctx().copy_text(local_http_addr.clone());
                    }
                    if ui.small_button(s.btn_copy_curl).clicked() {
                        ui.ctx().copy_text(local_curl_cmd.clone());
                    }
                });
                ui.end_row();

                ui.strong(s.lbl_socks_proxy);
                ui.horizontal(|ui| {
                    ui.monospace(&local_socks_addr);
                    if ui.small_button("Copy").clicked() {
                        ui.ctx().copy_text(local_socks_addr.clone());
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
                ui.horizontal(|ui| {
                    ui.label(format!("{}", self.users.len()));
                    if ui.small_button(s.btn_manage_friends).clicked() {
                        switch_to_friends = true;
                    }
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

        if switch_to_friends {
            self.tab = Tab::Users;
        }

        if !action_msg.is_empty() {
            ui.add_space(6.0);
            ui.colored_label(egui::Color32::from_rgb(100, 181, 246), action_msg);
        }

        if !self.lines.is_empty() {
            ui.add_space(12.0);
            ui.heading(s.active_lines_heading);
            egui::ScrollArea::vertical()
                .max_height(200.0)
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

        let derived_host = self.cfg.effective_public_host().unwrap_or_default();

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
                                .hint_text(if derived_host.is_empty() {
                                    "e.g. home.yourdomain.com or VPS IP"
                                } else {
                                    &derived_host
                                })
                                .desired_width(280.0),
                        );
                        ui.end_row();

                        ui.label(s.lbl_public_ports);
                        ui.horizontal(|ui| {
                            ui.label("HTTP:");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.public_http_port)
                                    .desired_width(70.0),
                            );
                            ui.label("SOCKS5:");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.public_socks_port)
                                    .desired_width(70.0),
                            );
                        });
                        ui.end_row();

                        ui.label(s.lbl_port);
                        ui.add(egui::TextEdit::singleline(&mut self.cfg.port).desired_width(120.0));
                        ui.end_row();

                        ui.label(s.lbl_admin_token);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.admin_token)
                                .password(!self.show_token)
                                .hint_text("VPS X-Admin-Token for syncing friend accounts")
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
                                .hint_text("ws://YOUR_VPS_IP:23000/_tunnel/ws or wss://...")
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
}
