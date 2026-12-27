use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use eframe::egui;
use relay_entry_rs::auth::TenantConfig;
use serde::Deserialize;

use crate::env_store::{generate_short_token, EditableUser};
use crate::i18n::tr;
use crate::process::push_log;
use crate::ManagerApp;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RemoteAgentStats {
    pub agent_id: String,
    #[serde(default)]
    pub active_streams: usize,
    #[serde(default)]
    pub last_rtt_ms: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RemoteTenantStats {
    pub username: String,
    pub enabled: bool,
    pub max_conns: usize,
    pub quota_bytes: u64,
    pub rate_limit_kbps: u64,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub active_conns: usize,
    #[serde(default)]
    pub bytes_up: u64,
    #[serde(default)]
    pub bytes_down: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct RemoteAdminStats {
    pub version: String,
    #[serde(default)]
    pub tunnel_agents: Vec<RemoteAgentStats>,
    #[serde(default)]
    pub banned_ips: usize,
    #[serde(default)]
    pub tenants: Vec<RemoteTenantStats>,
}

pub fn format_bytes_human(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn build_friend_share_card(
    username: &str,
    password: &str,
    host: &str,
    http_port: &str,
    socks_port: &str,
) -> String {
    let auth = if !username.trim().is_empty() && !password.is_empty() {
        format!("{}:{}@", username.trim(), password)
    } else {
        String::new()
    };
    let http_url = format!("http://{auth}{host}:{http_port}");
    let socks_url = format!("socks5h://{auth}{host}:{socks_port}");
    format!(
        "[Proxy Mạng Nhà - Free Home Line]\n\
         HTTP Proxy  : {http_url}\n\
         SOCKS5 Proxy: {socks_url}\n\
         Test nhanh  : curl -x \"{http_url}\" https://api.ipify.org"
    )
}

fn fetch_hub_stats_blocking(base_url: &str, token: &str) -> Result<RemoteAdminStats, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;
    let url = format!("{}/_admin/stats", base_url.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .header("x-admin-token", token.trim())
        .send()
        .map_err(|e| format!("Cannot reach {url}: {e}"))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let body = resp.text().unwrap_or_default();
        return Err(format!("VPS Hub HTTP {code}: {body}"));
    }
    resp.json::<RemoteAdminStats>()
        .map_err(|e| format!("Invalid VPS stats JSON: {e}"))
}

fn format_hub_summary(stats: &RemoteAdminStats) -> String {
    let agents = if stats.tunnel_agents.is_empty() {
        "No Home Agent online".to_string()
    } else {
        stats
            .tunnel_agents
            .iter()
            .map(|a| {
                format!(
                    "{} ({} ms, {} active)",
                    a.agent_id, a.last_rtt_ms, a.active_streams
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "VPS Hub v{} • Home Tunnel: {} • Accounts: {} • Banned IPs: {}",
        stats.version,
        agents,
        stats.tenants.len(),
        stats.banned_ips
    )
}

impl ManagerApp {
    pub(crate) fn merge_pulled_hub_tenants(&mut self) {
        let incoming = {
            let mut st = self.async_state.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut st.incoming_hub_tenants)
        };
        if incoming.is_empty() {
            return;
        }
        let mut changed = false;
        for rt in incoming {
            if let Some(existing) = self
                .users
                .iter_mut()
                .find(|u| u.username.trim().eq_ignore_ascii_case(&rt.username))
            {
                existing.enabled = rt.enabled;
                existing.max_conns = rt.max_conns.to_string();
                existing.quota_gb = if rt.quota_bytes == 0 {
                    "0".to_string()
                } else {
                    format!(
                        "{:.2}",
                        (rt.quota_bytes as f64) / (1024.0 * 1024.0 * 1024.0)
                    )
                };
                existing.rate_limit_kbps = rt.rate_limit_kbps.to_string();
                if existing.note.trim().is_empty() && !rt.note.is_empty() {
                    existing.note = rt.note;
                }
            } else {
                let gb = if rt.quota_bytes == 0 {
                    "0".to_string()
                } else {
                    format!(
                        "{:.2}",
                        (rt.quota_bytes as f64) / (1024.0 * 1024.0 * 1024.0)
                    )
                };
                self.users.push(EditableUser {
                    username: rt.username,
                    password: String::new(),
                    enabled: rt.enabled,
                    max_conns: rt.max_conns.to_string(),
                    quota_gb: gb,
                    rate_limit_kbps: rt.rate_limit_kbps.to_string(),
                    note: rt.note,
                });
                changed = true;
            }
        }
        if changed {
            let _ = crate::env_store::save_editable_users(&self.users_path, &self.users);
        }
    }

    pub(crate) fn trigger_hub_pull(&self) {
        let Some(base_url) = self.cfg.effective_hub_admin_base() else {
            self.set_action_msg(
                "Chưa có Link WS của VPS Hub (điền ws://IP_VPS:23000/_tunnel/ws ở tab Cài Đặt & Tunnel)",
            );
            return;
        };
        let token = self.cfg.admin_token.trim().to_string();
        if token.is_empty() {
            self.set_action_msg(
                "Cần điền Admin Token của VPS (X-Admin-Token) ở ô bên dưới để đồng bộ với VPS Hub",
            );
            return;
        }
        if self.hub_sync_busy.swap(true, Ordering::SeqCst) {
            return;
        }

        let state = self.async_state.clone();
        let logs = self.logs.clone();
        let busy = self.hub_sync_busy.clone();
        state.lock().unwrap_or_else(|e| e.into_inner()).hub_status =
            format!("Connecting to {base_url}/_admin/stats ...");

        thread::spawn(move || {
            match fetch_hub_stats_blocking(&base_url, &token) {
                Ok(stats) => {
                    let summary = format_hub_summary(&stats);
                    push_log(&logs, format!("[vps-hub] {summary}"));
                    let mut map = HashMap::new();
                    for t in &stats.tenants {
                        map.insert(t.username.clone(), t.clone());
                    }
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.hub_status = summary;
                    st.remote_tenants = map;
                    st.incoming_hub_tenants = stats.tenants;
                    st.action_msg = "Đã tải danh sách tài khoản & lưu lượng từ VPS Hub".to_string();
                }
                Err(e) => {
                    push_log(&logs, format!("[vps-hub] pull failed: {e}"));
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.hub_status = format!("VPS sync error: {e}");
                    st.action_msg = e;
                }
            }
            busy.store(false, Ordering::SeqCst);
        });
    }

    pub(crate) fn trigger_hub_push_sync(&mut self) {
        self.save_all();
        let Some(base_url) = self.cfg.effective_hub_admin_base() else {
            self.set_action_msg(
                "Đã lưu trên máy. Điền Link WS của VPS Hub để đẩy tài khoản lên VPS.",
            );
            return;
        };
        let token = self.cfg.admin_token.trim().to_string();
        if token.is_empty() {
            self.set_action_msg(
                "Đã lưu trên máy. Cần điền Admin Token của VPS (X-Admin-Token) để đẩy lên VPS Hub.",
            );
            return;
        }
        if self.hub_sync_busy.swap(true, Ordering::SeqCst) {
            return;
        }

        let to_upsert: Vec<TenantConfig> = self
            .users
            .iter()
            .filter(|u| !u.username.trim().is_empty() && !u.password.is_empty())
            .map(EditableUser::to_tenant)
            .collect();
        let to_delete: Vec<String> = std::mem::take(&mut self.pending_hub_deletes);

        let state = self.async_state.clone();
        let logs = self.logs.clone();
        let busy = self.hub_sync_busy.clone();
        state.lock().unwrap_or_else(|e| e.into_inner()).hub_status =
            format!("Syncing {} account(s) to {base_url} ...", to_upsert.len());

        thread::spawn(move || {
            let res: Result<String, String> = (|| {
                let client = reqwest::blocking::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .build()
                    .map_err(|e| format!("HTTP client error: {e}"))?;
                let trimmed_base = base_url.trim_end_matches('/');

                for del_user in &to_delete {
                    let del_url = format!("{trimmed_base}/_admin/users/{del_user}");
                    let _ = client
                        .delete(&del_url)
                        .header("x-admin-token", &token)
                        .send();
                }

                let upsert_url = format!("{trimmed_base}/_admin/users");
                for tenant in &to_upsert {
                    let resp = client
                        .post(&upsert_url)
                        .header("x-admin-token", &token)
                        .json(tenant)
                        .send()
                        .map_err(|e| format!("Sync failed for '{}': {e}", tenant.username))?;
                    if !resp.status().is_success() {
                        let code = resp.status().as_u16();
                        let body = resp.text().unwrap_or_default();
                        return Err(format!(
                            "VPS rejected '{}' (HTTP {code}): {body}",
                            tenant.username
                        ));
                    }
                }

                let stats = fetch_hub_stats_blocking(trimmed_base, &token)?;
                let summary = format_hub_summary(&stats);
                let mut map = HashMap::new();
                for t in &stats.tenants {
                    map.insert(t.username.clone(), t.clone());
                }
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.hub_status = summary;
                st.remote_tenants = map;
                Ok(format!(
                    "Đã đồng bộ {} tài khoản lên VPS Hub thành công!",
                    to_upsert.len()
                ))
            })();

            match res {
                Ok(msg) => {
                    push_log(&logs, format!("[vps-hub] {msg}"));
                    state.lock().unwrap_or_else(|e| e.into_inner()).action_msg = msg;
                }
                Err(e) => {
                    push_log(&logs, format!("[vps-hub] sync error: {e}"));
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.hub_status = format!("Sync failed: {e}");
                    st.action_msg = e;
                }
            }
            busy.store(false, Ordering::SeqCst);
        });
    }

    pub(crate) fn trigger_hub_reset_quota(&self, username: String) {
        let Some(base_url) = self.cfg.effective_hub_admin_base() else {
            return;
        };
        let token = self.cfg.admin_token.trim().to_string();
        if token.is_empty() || self.hub_sync_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let state = self.async_state.clone();
        let logs = self.logs.clone();
        let busy = self.hub_sync_busy.clone();

        thread::spawn(move || {
            let trimmed_base = base_url.trim_end_matches('/');
            let url = format!("{trimmed_base}/_admin/users/{username}/reset-quota");
            let res = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(8))
                .build()
                .and_then(|c| c.post(&url).header("x-admin-token", &token).send());
            match res {
                Ok(r) if r.status().is_success() => {
                    if let Ok(stats) = fetch_hub_stats_blocking(trimmed_base, &token) {
                        let mut map = HashMap::new();
                        for t in &stats.tenants {
                            map.insert(t.username.clone(), t.clone());
                        }
                        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                        st.hub_status = format_hub_summary(&stats);
                        st.remote_tenants = map;
                    }
                    let msg = format!("Đã reset bộ đếm GB cho '{username}' trên VPS");
                    push_log(&logs, format!("[vps-hub] {msg}"));
                    state.lock().unwrap_or_else(|e| e.into_inner()).action_msg = msg;
                }
                Ok(r) => {
                    state.lock().unwrap_or_else(|e| e.into_inner()).action_msg =
                        format!("Reset quota HTTP {}", r.status().as_u16());
                }
                Err(e) => {
                    state.lock().unwrap_or_else(|e| e.into_inner()).action_msg =
                        format!("Reset quota failed: {e}");
                }
            }
            busy.store(false, Ordering::SeqCst);
        });
    }

    pub(crate) fn render_users(&mut self, ui: &mut egui::Ui) {
        self.merge_pulled_hub_tenants();
        let s = tr(self.lang);
        let sync_busy = self.hub_sync_busy.load(Ordering::Relaxed);

        ui.horizontal(|ui| {
            ui.heading(s.users_heading);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let sync_btn = egui::Button::new(
                    egui::RichText::new(s.btn_sync_vps)
                        .color(egui::Color32::WHITE)
                        .strong(),
                )
                .fill(egui::Color32::from_rgb(39, 174, 96));
                if ui.add_enabled(!sync_busy, sync_btn).clicked() {
                    self.trigger_hub_push_sync();
                }
                if ui
                    .add_enabled(!sync_busy, egui::Button::new(s.btn_pull_vps))
                    .clicked()
                {
                    self.trigger_hub_pull();
                }
                if ui.button(s.btn_add_user).clicked() {
                    self.users
                        .push(EditableUser::new_default(self.users.len() + 1));
                }
            });
        });
        ui.label(egui::RichText::new(s.users_subtitle).weak().small());
        ui.add_space(4.0);

        let derived_host = self.cfg.effective_public_host().unwrap_or_default();
        let (hub_status, remote_tenants, action_msg) = {
            let st = self.async_state.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.hub_status.clone(),
                st.remote_tenants.clone(),
                st.action_msg.clone(),
            )
        };

        ui.group(|ui| {
            ui.strong(s.sec_vps_hub_sync);
            ui.horizontal_wrapped(|ui| {
                ui.label(s.lbl_public_host);
                let hint = if derived_host.is_empty() {
                    "proxy.yourdomain.com or VPS IP"
                } else {
                    &derived_host
                };
                ui.add(
                    egui::TextEdit::singleline(&mut self.cfg.public_host)
                        .hint_text(hint)
                        .desired_width(175.0),
                );
                ui.label("HTTP:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.cfg.public_http_port).desired_width(55.0),
                );
                ui.label("SOCKS5:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.cfg.public_socks_port).desired_width(55.0),
                );
                ui.label("Admin Token:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.cfg.admin_token)
                        .password(!self.show_token)
                        .hint_text("X-Admin-Token on VPS")
                        .desired_width(165.0),
                );
                ui.checkbox(&mut self.show_token, s.chk_show);
                if ui.small_button(s.btn_save_users).clicked() {
                    self.save_all();
                }
            });
            if !hub_status.is_empty() {
                ui.colored_label(egui::Color32::from_rgb(46, 204, 113), &hub_status);
            }
            if !action_msg.is_empty() {
                ui.colored_label(egui::Color32::from_rgb(100, 181, 246), &action_msg);
            }
        });

        ui.add_space(6.0);

        if self.users.is_empty() {
            ui.label(s.no_users_hint);
            return;
        }

        let host_for_copy = self
            .cfg
            .effective_public_host()
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let http_p = self.cfg.effective_public_http_port().to_string();
        let socks_p = self.cfg.effective_public_socks_port().to_string();

        let mut delete_idx: Option<usize> = None;
        let mut reset_quota_user: Option<String> = None;
        let mut copied_feedback: Option<String> = None;

        egui::ScrollArea::vertical().show(ui, |ui| {
            for (idx, item) in self.users.iter_mut().enumerate() {
                let uname = item.username.trim().to_string();
                let has_pass = !item.password.is_empty();
                let remote_info = remote_tenants.get(&uname);

                ui.group(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.checkbox(&mut item.enabled, "");
                        ui.label(s.col_user);
                        ui.add(egui::TextEdit::singleline(&mut item.username).desired_width(110.0));
                        ui.label(s.col_pass);
                        ui.add(
                            egui::TextEdit::singleline(&mut item.password)
                                .hint_text(s.pass_empty_hint)
                                .desired_width(155.0),
                        );
                        if ui.small_button(s.btn_gen_pass).clicked() {
                            item.password = generate_short_token();
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button(s.btn_delete).clicked() {
                                delete_idx = Some(idx);
                            }
                            if ui
                                .add_enabled(
                                    has_pass,
                                    egui::Button::new(s.btn_copy_share_card).small(),
                                )
                                .clicked()
                            {
                                let card = build_friend_share_card(
                                    &uname,
                                    &item.password,
                                    &host_for_copy,
                                    &http_p,
                                    &socks_p,
                                );
                                ui.ctx().copy_text(card);
                                copied_feedback =
                                    Some(format!("Đã copy tin nhắn chia sẻ proxy cho '{uname}'"));
                            }
                            if ui
                                .add_enabled(has_pass, egui::Button::new("SOCKS5").small())
                                .clicked()
                            {
                                let url = format!(
                                    "socks5h://{uname}:{}@{host_for_copy}:{socks_p}",
                                    item.password
                                );
                                ui.ctx().copy_text(url);
                                copied_feedback =
                                    Some(format!("Đã copy link SOCKS5 cho '{uname}'"));
                            }
                            if ui
                                .add_enabled(has_pass, egui::Button::new("HTTP").small())
                                .clicked()
                            {
                                let url = format!(
                                    "http://{uname}:{}@{host_for_copy}:{http_p}",
                                    item.password
                                );
                                ui.ctx().copy_text(url);
                                copied_feedback = Some(format!("Đã copy link HTTP cho '{uname}'"));
                            }
                        });
                    });

                    ui.horizontal_wrapped(|ui| {
                        ui.label(s.col_max_conns);
                        ui.add(egui::TextEdit::singleline(&mut item.max_conns).desired_width(50.0));
                        ui.label(s.col_quota_gb);
                        ui.add(egui::TextEdit::singleline(&mut item.quota_gb).desired_width(55.0));
                        ui.label(s.col_speed_kbps);
                        ui.add(
                            egui::TextEdit::singleline(&mut item.rate_limit_kbps)
                                .desired_width(65.0),
                        );
                        ui.label(s.col_note);
                        ui.add(egui::TextEdit::singleline(&mut item.note).desired_width(155.0));

                        if let Some(rt) = remote_info {
                            let used = rt.bytes_up.saturating_add(rt.bytes_down);
                            let quota_str = if rt.quota_bytes == 0 {
                                "∞".to_string()
                            } else {
                                format_bytes_human(rt.quota_bytes)
                            };
                            ui.separator();
                            ui.colored_label(
                                egui::Color32::from_rgb(46, 204, 113),
                                format!(
                                    "VPS: {}/{} conns • {} / {}",
                                    rt.active_conns,
                                    rt.max_conns,
                                    format_bytes_human(used),
                                    quota_str
                                ),
                            );
                            if used > 0
                                && ui
                                    .add_enabled(
                                        !sync_busy,
                                        egui::Button::new(s.btn_reset_quota).small(),
                                    )
                                    .clicked()
                            {
                                reset_quota_user = Some(uname);
                            }
                        }
                    });
                });
                ui.add_space(4.0);
            }
        });

        if let Some(msg) = copied_feedback {
            self.set_action_msg(msg);
        }
        if let Some(u) = reset_quota_user {
            self.trigger_hub_reset_quota(u);
        }
        if let Some(i) = delete_idx {
            let removed = self.users.remove(i);
            let u = removed.username.trim().to_string();
            if !u.is_empty() {
                self.pending_hub_deletes.push(u);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{build_friend_share_card, format_bytes_human};

    #[test]
    fn test_share_card_and_byte_formatting() {
        let card =
            build_friend_share_card("friend_nam", "Tok123", "137.131.29.170", "20809", "20808");
        assert!(card.contains("http://friend_nam:Tok123@137.131.29.170:20809"));
        assert!(card.contains("socks5h://friend_nam:Tok123@137.131.29.170:20808"));
        assert_eq!(format_bytes_human(512), "512 B");
        assert_eq!(format_bytes_human(10 * 1024 * 1024), "10.0 MB");
    }
}
