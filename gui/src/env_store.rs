use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use relay_entry_rs::auth::{load_users_from_disk, save_users_to_disk, TenantConfig};
use relay_entry_rs::config::{RemoteConfig, RemoteLine, Settings};
use reqwest::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigMode {
    LocalUi,
    RemoteUrl,
}

#[derive(Debug, Clone)]
pub struct EditableLine {
    pub id: String,
    pub path: String,
    pub uuid: String,
    pub ur_host: String,
    pub ur_port: String,
}

impl EditableLine {
    pub fn new_default(index: usize) -> Self {
        let id = format!("line-{index}");
        Self {
            path: format!("/ws-{id}"),
            id,
            uuid: generate_uuid_v4(),
            ur_host: String::new(),
            ur_port: "443".to_string(),
        }
    }

    pub fn vless_uri(&self, local_port: &str) -> String {
        let encoded_path = self.path.replace('/', "%2F");
        format!(
            "vless://{}@127.0.0.1:{}?encryption=none&type=ws&path={}#{}",
            self.uuid.trim(),
            local_port.trim(),
            encoded_path,
            self.id.trim()
        )
    }
}

#[derive(Debug, Clone)]
pub struct EditableUser {
    pub username: String,
    pub password: String,
    pub enabled: bool,
    pub max_conns: String,
    pub quota_gb: String,
    pub rate_limit_kbps: String,
    pub note: String,
}

impl EditableUser {
    pub fn new_default(index: usize) -> Self {
        Self {
            username: format!("friend{index}"),
            password: generate_short_token(),
            enabled: true,
            max_conns: "16".to_string(),
            quota_gb: "10".to_string(),
            rate_limit_kbps: "2048".to_string(),
            note: "Friend / Tool".to_string(),
        }
    }

    pub fn to_tenant(&self) -> TenantConfig {
        let max_conns = self.max_conns.trim().parse::<usize>().unwrap_or(0);
        let gb = self.quota_gb.trim().parse::<f64>().unwrap_or(0.0);
        let quota_bytes = if gb > 0.0 && gb.is_finite() {
            (gb * 1024.0 * 1024.0 * 1024.0) as u64
        } else {
            0
        };
        let rate_limit_kbps = self.rate_limit_kbps.trim().parse::<u64>().unwrap_or(0);
        TenantConfig {
            username: self.username.trim().to_string(),
            password: self.password.clone(),
            enabled: self.enabled,
            max_conns,
            quota_bytes,
            rate_limit_kbps,
            expires_at: None,
            allowed_routes: Vec::new(),
            note: self.note.trim().to_string(),
        }
    }

    pub fn from_tenant(t: TenantConfig) -> Self {
        let gb = if t.quota_bytes == 0 {
            "0".to_string()
        } else {
            format!("{:.2}", (t.quota_bytes as f64) / (1024.0 * 1024.0 * 1024.0))
        };
        Self {
            username: t.username,
            password: t.password,
            enabled: t.enabled,
            max_conns: t.max_conns.to_string(),
            quota_gb: gb,
            rate_limit_kbps: t.rate_limit_kbps.to_string(),
            note: t.note,
        }
    }
}

pub fn load_editable_users(path: &Path) -> Vec<EditableUser> {
    load_users_from_disk(path)
        .unwrap_or_default()
        .into_iter()
        .map(EditableUser::from_tenant)
        .collect()
}

pub fn save_editable_users(path: &Path, list: &[EditableUser]) -> Result<(), String> {
    let tenants: Vec<TenantConfig> = list
        .iter()
        .filter(|u| !u.username.trim().is_empty() && !u.password.is_empty())
        .map(EditableUser::to_tenant)
        .collect();
    save_users_to_disk(path, &tenants)
}

pub fn generate_short_token() -> String {
    let u = generate_uuid_v4();
    u.chars().filter(|c| *c != '-').take(18).collect()
}

pub fn generate_uuid_v4() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut state = (nanos as u64)
        ^ ((nanos >> 64) as u64)
        ^ (std::process::id() as u64).rotate_left(17)
        ^ 0x9E37_79B9_7F4A_7C15;
    if state == 0 {
        state = 0xDEAD_BEEF_CAFE_BABE;
    }
    let mut next_u64 = || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    let a = next_u64().to_be_bytes();
    let b = next_u64().to_be_bytes();
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&a);
    bytes[8..].copy_from_slice(&b);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

pub fn load_local_lines(path: &Path) -> Vec<EditableLine> {
    let Ok(raw) = fs::read(path) else {
        return Vec::new();
    };
    let Ok(cfg) = serde_json::from_slice::<RemoteConfig>(&raw) else {
        return Vec::new();
    };
    let mut list: Vec<EditableLine> = cfg
        .lines
        .into_iter()
        .filter(|(_, l)| !l.ur_host.trim().is_empty())
        .map(|(id, l)| EditableLine {
            id,
            path: l.path,
            uuid: l.uuid,
            ur_host: l.ur_host,
            ur_port: l.ur_port.to_string(),
        })
        .collect();
    list.sort_by(|a, b| a.id.cmp(&b.id));
    list
}

pub fn save_local_lines(path: &Path, list: &[EditableLine]) -> Result<(), String> {
    let mut map = HashMap::new();
    for item in list {
        let id = item.id.trim();
        let host = item.ur_host.trim();
        if id.is_empty() || host.is_empty() {
            continue;
        }
        let port = item.ur_port.trim().parse::<u16>().unwrap_or(443);
        let ws_path = if item.path.trim().starts_with('/') {
            item.path.trim().to_string()
        } else {
            format!("/{}", item.path.trim())
        };
        map.insert(
            id.to_string(),
            RemoteLine {
                uuid: item.uuid.trim().to_string(),
                path: ws_path,
                ur_host: host.to_string(),
                ur_port: port,
            },
        );
    }
    let cfg = RemoteConfig { lines: map };
    let json = serde_json::to_string_pretty(&cfg).map_err(|e| format!("JSON encode error: {e}"))?;
    fs::write(path, json).map_err(|e| format!("Failed to write {}: {e}", path.display()))
}

pub fn derive_hub_host_and_admin_base(tunnel_hub_url: &str) -> Option<(String, String)> {
    let trimmed = tunnel_hub_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    let host = parsed.host_str()?.to_string();
    let http_scheme = match parsed.scheme() {
        "ws" | "http" => "http",
        "wss" | "https" => "https",
        _ => return None,
    };
    let admin_base = match parsed.port() {
        Some(p) => format!("{http_scheme}://{host}:{p}"),
        None => format!("{http_scheme}://{host}"),
    };
    Some((host, admin_base))
}

#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub mode: ConfigMode,
    pub port: String,
    pub local_http_port: String,
    pub local_socks_port: String,
    pub allow_lan: bool,
    pub block_private_egress: bool,
    pub auto_start_relay: bool,
    pub close_to_tray: bool,
    pub active_line: String,
    pub proxy_user: String,
    pub proxy_pass: String,
    pub public_host: String,
    pub public_http_port: String,
    pub public_socks_port: String,
    pub tunnel_hub_url: String,
    pub tunnel_secret: String,
    pub tunnel_agent_id: String,
    pub admin_token: String,
    pub remote_config_url: String,
    pub config_token: String,
    pub dial_timeout_ms: String,
    pub dial_race: bool,
    pub dial_race_max: String,
    pub dial_hedge_ms: String,
    pub warm_pool: bool,
    pub warm_pool_size: String,
    pub warm_max_age_ms: String,
    pub selfprobe_ms: String,
    pub selfprobe_target: String,
    pub selfheal_fail_threshold: String,
    pub selfheal_min_uptime_ms: String,
    pub selfheal_degrade: bool,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            mode: ConfigMode::LocalUi,
            port: "3000".to_string(),
            local_http_port: "10809".to_string(),
            local_socks_port: "10808".to_string(),
            allow_lan: false,
            block_private_egress: true,
            auto_start_relay: true,
            close_to_tray: true,
            active_line: String::new(),
            proxy_user: String::new(),
            proxy_pass: String::new(),
            public_host: String::new(),
            public_http_port: "20809".to_string(),
            public_socks_port: "20808".to_string(),
            tunnel_hub_url: String::new(),
            tunnel_secret: String::new(),
            tunnel_agent_id: "home-main".to_string(),
            admin_token: String::new(),
            remote_config_url: String::new(),
            config_token: String::new(),
            dial_timeout_ms: "45000".to_string(),
            dial_race: true,
            dial_race_max: "3".to_string(),
            dial_hedge_ms: "500".to_string(),
            warm_pool: true,
            warm_pool_size: "2".to_string(),
            warm_max_age_ms: "60000".to_string(),
            selfprobe_ms: "60000".to_string(),
            selfprobe_target: "www.gstatic.com:443".to_string(),
            selfheal_fail_threshold: "5".to_string(),
            selfheal_min_uptime_ms: "300000".to_string(),
            selfheal_degrade: true,
        }
    }
}

impl RelayConfig {
    pub fn effective_public_host(&self) -> Option<String> {
        let explicit = self.public_host.trim();
        if !explicit.is_empty() {
            return Some(explicit.to_string());
        }
        derive_hub_host_and_admin_base(&self.tunnel_hub_url).map(|(host, _)| host)
    }

    pub fn effective_hub_admin_base(&self) -> Option<String> {
        derive_hub_host_and_admin_base(&self.tunnel_hub_url).map(|(_, base)| base)
    }

    pub fn effective_public_http_port(&self) -> &str {
        let p = self.public_http_port.trim();
        if p.is_empty() {
            "20809"
        } else {
            p
        }
    }

    pub fn effective_public_socks_port(&self) -> &str {
        let p = self.public_socks_port.trim();
        if p.is_empty() {
            "20808"
        } else {
            p
        }
    }

    pub fn load_from_file(path: &Path) -> Self {
        let mut cfg = Self::default();
        let Ok(content) = fs::read_to_string(path) else {
            return cfg;
        };

        let mut map = HashMap::new();
        for raw in content.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line.strip_prefix("export ").unwrap_or(line);
            if let Some((k, v)) = line.split_once('=') {
                let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
                map.insert(k.trim().to_string(), val);
            }
        }

        let parse_bool = |v: &str| v != "0" && !v.eq_ignore_ascii_case("false");
        if let Some(v) = map.get("PORT") {
            cfg.port = v.clone();
        }
        if let Some(v) = map.get("LOCAL_HTTP_PORT") {
            cfg.local_http_port = v.clone();
        }
        if let Some(v) = map.get("LOCAL_SOCKS_PORT") {
            cfg.local_socks_port = v.clone();
        }
        if let Some(v) = map.get("ALLOW_LAN") {
            cfg.allow_lan = parse_bool(v);
        }
        if let Some(v) = map.get("BLOCK_PRIVATE_EGRESS") {
            cfg.block_private_egress = parse_bool(v);
        }
        if let Some(v) = map.get("AUTO_START_RELAY") {
            cfg.auto_start_relay = parse_bool(v);
        }
        if let Some(v) = map.get("CLOSE_TO_TRAY") {
            cfg.close_to_tray = parse_bool(v);
        }
        if let Some(v) = map.get("ACTIVE_LINE") {
            cfg.active_line = v.clone();
        }
        if let Some(v) = map.get("PROXY_USER") {
            cfg.proxy_user = v.clone();
        }
        if let Some(v) = map.get("PROXY_PASS") {
            cfg.proxy_pass = v.clone();
        }
        if let Some(v) = map.get("PUBLIC_HOST") {
            cfg.public_host = v.clone();
        }
        if let Some(v) = map.get("PUBLIC_HTTP_PORT") {
            cfg.public_http_port = v.clone();
        }
        if let Some(v) = map.get("PUBLIC_SOCKS_PORT") {
            cfg.public_socks_port = v.clone();
        }
        if let Some(v) = map.get("TUNNEL_HUB_URL") {
            cfg.tunnel_hub_url = v.clone();
        }
        if let Some(v) = map.get("TUNNEL_SECRET") {
            cfg.tunnel_secret = v.clone();
        }
        if let Some(v) = map.get("TUNNEL_AGENT_ID") {
            cfg.tunnel_agent_id = v.clone();
        }
        if let Some(v) = map.get("ADMIN_TOKEN") {
            cfg.admin_token = v.clone();
        }
        if let Some(v) = map.get("CONFIG_URL") {
            if v.starts_with("http://") || v.starts_with("https://") {
                cfg.mode = ConfigMode::RemoteUrl;
                cfg.remote_config_url = v.clone();
            } else {
                cfg.mode = ConfigMode::LocalUi;
            }
        }
        if let Some(v) = map.get("CONFIG_TOKEN") {
            cfg.config_token = v.clone();
        }
        if let Some(v) = map.get("DIAL_TIMEOUT_MS") {
            cfg.dial_timeout_ms = v.clone();
        }
        if let Some(v) = map.get("DIAL_RACE") {
            cfg.dial_race = parse_bool(v);
        }
        if let Some(v) = map.get("DIAL_RACE_MAX") {
            cfg.dial_race_max = v.clone();
        }
        if let Some(v) = map.get("DIAL_HEDGE_MS") {
            cfg.dial_hedge_ms = v.clone();
        }
        if let Some(v) = map.get("WARM_POOL") {
            cfg.warm_pool = parse_bool(v);
        }
        if let Some(v) = map.get("WARM_POOL_SIZE") {
            cfg.warm_pool_size = v.clone();
        }
        if let Some(v) = map.get("WARM_MAX_AGE_MS") {
            cfg.warm_max_age_ms = v.clone();
        }
        if let Some(v) = map.get("SELFPROBE_MS") {
            cfg.selfprobe_ms = v.clone();
        }
        if let Some(v) = map.get("SELFPROBE_TARGET") {
            cfg.selfprobe_target = v.clone();
        }
        if let Some(v) = map.get("SELFHEAL_FAIL_THRESHOLD") {
            cfg.selfheal_fail_threshold = v.clone();
        }
        if let Some(v) = map.get("SELFHEAL_MIN_UPTIME_MS") {
            cfg.selfheal_min_uptime_ms = v.clone();
        }
        if let Some(v) = map.get("SELFHEAL_DEGRADE") {
            cfg.selfheal_degrade = parse_bool(v);
        }
        cfg
    }

    pub fn effective_config_url(&self, lines_json_path: &Path) -> String {
        match self.mode {
            ConfigMode::LocalUi => lines_json_path.display().to_string(),
            ConfigMode::RemoteUrl => self.remote_config_url.trim().to_string(),
        }
    }

    pub fn save_to_file(
        &self,
        path: &Path,
        lines_json_path: &Path,
        users_json_path: &Path,
    ) -> Result<(), String> {
        let config_url = self.effective_config_url(lines_json_path);
        let mut out = String::new();
        out.push_str(&format!(
            "# Managed by Free Home Line Manager v{}\n",
            env!("CARGO_PKG_VERSION")
        ));
        out.push_str(&format!("PORT={}\n", self.port.trim()));
        out.push_str(&format!(
            "LOCAL_HTTP_PORT={}\n",
            self.local_http_port.trim()
        ));
        out.push_str(&format!(
            "LOCAL_SOCKS_PORT={}\n",
            self.local_socks_port.trim()
        ));
        out.push_str(&format!(
            "ALLOW_LAN={}\n",
            if self.allow_lan { 1 } else { 0 }
        ));
        out.push_str(&format!(
            "BLOCK_PRIVATE_EGRESS={}\n",
            if self.block_private_egress { 1 } else { 0 }
        ));
        out.push_str(&format!(
            "AUTO_START_RELAY={}\n",
            if self.auto_start_relay { 1 } else { 0 }
        ));
        out.push_str(&format!(
            "CLOSE_TO_TRAY={}\n",
            if self.close_to_tray { 1 } else { 0 }
        ));
        if !self.active_line.trim().is_empty() {
            out.push_str(&format!("ACTIVE_LINE={}\n", self.active_line.trim()));
        }
        if !self.proxy_user.trim().is_empty() {
            out.push_str(&format!("PROXY_USER={}\n", self.proxy_user.trim()));
            out.push_str(&format!("PROXY_PASS={}\n", self.proxy_pass));
        }
        if !self.public_host.trim().is_empty() {
            out.push_str(&format!("PUBLIC_HOST={}\n", self.public_host.trim()));
        }
        out.push_str(&format!(
            "PUBLIC_HTTP_PORT={}\n",
            self.effective_public_http_port()
        ));
        out.push_str(&format!(
            "PUBLIC_SOCKS_PORT={}\n",
            self.effective_public_socks_port()
        ));
        out.push_str(&format!("USERS_FILE={}\n", users_json_path.display()));
        if !self.tunnel_hub_url.trim().is_empty() {
            out.push_str(&format!("TUNNEL_HUB_URL={}\n", self.tunnel_hub_url.trim()));
        }
        if !self.tunnel_secret.trim().is_empty() {
            out.push_str(&format!("TUNNEL_SECRET={}\n", self.tunnel_secret.trim()));
        }
        if !self.tunnel_agent_id.trim().is_empty() {
            out.push_str(&format!(
                "TUNNEL_AGENT_ID={}\n",
                self.tunnel_agent_id.trim()
            ));
        }
        if !self.admin_token.trim().is_empty() {
            out.push_str(&format!("ADMIN_TOKEN={}\n", self.admin_token.trim()));
        }
        out.push_str(&format!("CONFIG_URL={config_url}\n"));
        if !self.config_token.trim().is_empty() {
            out.push_str(&format!("CONFIG_TOKEN={}\n", self.config_token.trim()));
        }
        out.push_str("\n# Hedged dialing & warm TLS pool\n");
        out.push_str(&format!(
            "DIAL_TIMEOUT_MS={}\n",
            self.dial_timeout_ms.trim()
        ));
        out.push_str(&format!(
            "DIAL_RACE={}\n",
            if self.dial_race { 1 } else { 0 }
        ));
        out.push_str(&format!("DIAL_RACE_MAX={}\n", self.dial_race_max.trim()));
        out.push_str(&format!("DIAL_HEDGE_MS={}\n", self.dial_hedge_ms.trim()));
        out.push_str(&format!(
            "WARM_POOL={}\n",
            if self.warm_pool { 1 } else { 0 }
        ));
        out.push_str(&format!("WARM_POOL_SIZE={}\n", self.warm_pool_size.trim()));
        out.push_str(&format!(
            "WARM_MAX_AGE_MS={}\n",
            self.warm_max_age_ms.trim()
        ));
        out.push_str("\n# Self-heal watchdog & idle probe\n");
        out.push_str(&format!("SELFPROBE_MS={}\n", self.selfprobe_ms.trim()));
        out.push_str(&format!(
            "SELFPROBE_TARGET={}\n",
            self.selfprobe_target.trim()
        ));
        out.push_str(&format!(
            "SELFHEAL_FAIL_THRESHOLD={}\n",
            self.selfheal_fail_threshold.trim()
        ));
        out.push_str(&format!(
            "SELFHEAL_MIN_UPTIME_MS={}\n",
            self.selfheal_min_uptime_ms.trim()
        ));
        out.push_str(&format!(
            "SELFHEAL_DEGRADE={}\n",
            if self.selfheal_degrade { 1 } else { 0 }
        ));

        fs::write(path, out).map_err(|e| format!("Failed to write {}: {e}", path.display()))
    }

    pub fn to_server_settings(
        &self,
        lines_json_path: &Path,
        users_json_path: &Path,
    ) -> Arc<Settings> {
        let config_url = self.effective_config_url(lines_json_path);
        let config_host = Url::parse(&config_url).ok().and_then(|u| {
            u.host_str().map(|h| match u.port() {
                Some(p) => format!("{h}:{p}"),
                None => h.to_string(),
            })
        });

        Arc::new(Settings {
            port: self.port.trim().parse().unwrap_or(3000),
            local_http_port: self.local_http_port.trim().parse().unwrap_or(10809),
            local_socks_port: self.local_socks_port.trim().parse().unwrap_or(10808),
            allow_lan: self.allow_lan,
            block_private_egress: self.block_private_egress,
            active_line: self.active_line.trim().to_string(),
            proxy_user: self.proxy_user.trim().to_string(),
            proxy_pass: self.proxy_pass.clone(),
            users_file: users_json_path.display().to_string(),
            tunnel_hub_url: self.tunnel_hub_url.trim().to_string(),
            tunnel_secret: self.tunnel_secret.trim().to_string(),
            tunnel_agent_id: if self.tunnel_agent_id.trim().is_empty() {
                "home-main".to_string()
            } else {
                self.tunnel_agent_id.trim().to_string()
            },
            admin_token: self.admin_token.trim().to_string(),
            config_url,
            config_host,
            config_token: self.config_token.trim().to_string(),
            selfprobe_ms: self.selfprobe_ms.trim().parse().unwrap_or(60_000),
            selfprobe_target: if self.selfprobe_target.trim().is_empty() {
                "www.gstatic.com:443".to_string()
            } else {
                self.selfprobe_target.trim().to_string()
            },
            dial_timeout_ms: self.dial_timeout_ms.trim().parse().unwrap_or(45_000),
            selfheal_fail_threshold: self.selfheal_fail_threshold.trim().parse().unwrap_or(5),
            selfheal_min_uptime_ms: self
                .selfheal_min_uptime_ms
                .trim()
                .parse()
                .unwrap_or(300_000),
            selfheal_degrade: self.selfheal_degrade,
            dial_race: self.dial_race,
            dial_race_max: self
                .dial_race_max
                .trim()
                .parse::<usize>()
                .unwrap_or(3)
                .max(1),
            dial_hedge_ms: self.dial_hedge_ms.trim().parse().unwrap_or(500),
            warm_pool: self.warm_pool,
            warm_pool_size: self.warm_pool_size.trim().parse().unwrap_or(2),
            warm_max_age_ms: self.warm_max_age_ms.trim().parse().unwrap_or(60_000),
            ..Default::default()
        })
    }
}

pub fn resolve_root_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.file_name().and_then(|n| n.to_str()) == Some("bin") {
                if let Some(parent) = dir.parent() {
                    return parent.to_path_buf();
                }
            }
            return dir.to_path_buf();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::{
        derive_hub_host_and_admin_base, generate_uuid_v4, load_local_lines, save_local_lines,
        EditableLine, RelayConfig,
    };

    #[test]
    fn test_relay_config_v072_public_ports_and_hub_url_derivation() {
        assert_eq!(
            derive_hub_host_and_admin_base("ws://137.131.29.170:23000/_tunnel/ws"),
            Some((
                "137.131.29.170".to_string(),
                "http://137.131.29.170:23000".to_string()
            ))
        );
        assert_eq!(
            derive_hub_host_and_admin_base("wss://proxy.example.com/_tunnel/ws"),
            Some((
                "proxy.example.com".to_string(),
                "https://proxy.example.com".to_string()
            ))
        );

        let dir = std::env::temp_dir().join(format!("homeline_test_{}", generate_uuid_v4()));
        let _ = std::fs::create_dir_all(&dir);
        let env_p = dir.join("relay.env");
        let lines_p = dir.join("lines.json");
        let users_p = dir.join("users.json");

        let mut cfg = RelayConfig {
            tunnel_hub_url: "ws://137.131.29.170:23000/_tunnel/ws".to_string(),
            ..Default::default()
        };
        assert_eq!(
            cfg.effective_public_host().as_deref(),
            Some("137.131.29.170")
        );
        cfg.public_host = "home.genrostore.com".to_string();
        assert_eq!(
            cfg.effective_public_host().as_deref(),
            Some("home.genrostore.com")
        );
        cfg.public_http_port = "20809".to_string();
        cfg.public_socks_port = "20808".to_string();
        cfg.save_to_file(&env_p, &lines_p, &users_p)
            .expect("save env");

        let loaded = RelayConfig::load_from_file(&env_p);
        assert_eq!(loaded.public_http_port, "20809");
        assert_eq!(loaded.public_socks_port, "20808");

        let empty_line = EditableLine::new_default(1);
        let mut valid_line = EditableLine::new_default(2);
        valid_line.ur_host = "edge.example.com".to_string();
        save_local_lines(&lines_p, &[empty_line, valid_line]).expect("save lines");

        let loaded_lines = load_local_lines(&lines_p);
        assert_eq!(loaded_lines.len(), 1);
        assert_eq!(loaded_lines[0].ur_host, "edge.example.com");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
