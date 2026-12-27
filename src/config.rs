use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue, USER_AGENT};
use reqwest::redirect::Policy;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tokio::task::JoinHandle;

use crate::security::{is_forbidden_egress_ip, EgressPolicy};

pub fn load_dotenv() {
    let mut candidates = Vec::new();
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("relay.env"));
            candidates.push(dir.join(".env"));
        }
    }
    candidates.push(Path::new("relay.env").to_path_buf());
    candidates.push(Path::new(".env").to_path_buf());

    for path in candidates {
        if let Ok(content) = fs::read_to_string(&path) {
            for raw_line in content.lines() {
                let line = raw_line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let line = line.strip_prefix("export ").unwrap_or(line);
                if let Some((k, v)) = line.split_once('=') {
                    let key = k.trim();
                    let val = v.trim().trim_matches('"').trim_matches('\'');
                    if !key.is_empty() && env::var_os(key).is_none() {
                        env::set_var(key, val);
                    }
                }
            }
            println!("loaded env file: {}", path.display());
            break;
        }
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub port: u16,
    pub local_http_port: u16,
    pub local_socks_port: u16,
    pub bind_ephemeral_for_test: bool,
    pub allow_lan: bool,
    pub active_line: String,
    pub proxy_user: String,
    pub proxy_pass: String,
    pub users_file: String,
    pub admin_token: String,
    pub tunnel_secret: String,
    pub tunnel_hub_url: String,
    pub tunnel_agent_id: String,
    pub block_private_egress: bool,
    pub allow_loopback_egress: bool,
    pub blocked_ports: String,
    pub max_global_conns: usize,
    pub handshake_timeout_ms: u64,
    pub relay_idle_timeout_ms: u64,
    pub auth_max_failures: usize,
    pub auth_ban_secs: u64,
    pub config_url: String,
    pub config_host: Option<String>,
    pub config_token: String,
    pub selfprobe_ms: u64,
    pub selfprobe_target: String,
    pub dial_timeout_ms: u64,
    pub selfheal_fail_threshold: usize,
    pub selfheal_min_uptime_ms: u64,
    pub selfheal_degrade: bool,
    pub degrade_w1_ms: u64,
    pub degrade_w1_min: usize,
    pub degrade_w1_rate: f64,
    pub degrade_w2_ms: u64,
    pub degrade_w2_min: usize,
    pub degrade_w2_rate: f64,
    pub degrade_w2_span_ms: u64,
    pub degrade_slow_ms: u64,
    pub degrade_slow_share: f64,
    pub dial_race: bool,
    pub dial_race_max: usize,
    pub dial_hedge_ms: u64,
    pub warm_pool: bool,
    pub warm_pool_size: usize,
    pub warm_max_age_ms: u64,
}

fn env_u64(name: &str, default: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
}

fn env_usize(name: &str, default: usize) -> usize {
    env::var(name)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(default)
}

fn env_f64(name: &str, default: f64) -> f64 {
    env::var(name)
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n >= 0.0)
        .unwrap_or(default)
}

fn env_bool(name: &str, default: bool) -> bool {
    match env::var(name) {
        Ok(v) => {
            let s = v.trim();
            !(s == "0" || s.eq_ignore_ascii_case("false") || s.eq_ignore_ascii_case("off"))
        }
        Err(_) => default,
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: 3000,
            local_http_port: 10809,
            local_socks_port: 10808,
            bind_ephemeral_for_test: false,
            allow_lan: false,
            active_line: String::new(),
            proxy_user: String::new(),
            proxy_pass: String::new(),
            users_file: "users.json".to_string(),
            admin_token: String::new(),
            tunnel_secret: String::new(),
            tunnel_hub_url: String::new(),
            tunnel_agent_id: "home-main".to_string(),
            block_private_egress: true,
            allow_loopback_egress: false,
            blocked_ports: String::new(),
            max_global_conns: 1024,
            handshake_timeout_ms: 10_000,
            relay_idle_timeout_ms: 300_000,
            auth_max_failures: 8,
            auth_ban_secs: 300,
            config_url: "lines.json".to_string(),
            config_host: None,
            config_token: String::new(),
            selfprobe_ms: 60_000,
            selfprobe_target: "www.gstatic.com:443".to_string(),
            dial_timeout_ms: 45_000,
            selfheal_fail_threshold: 5,
            selfheal_min_uptime_ms: 300_000,
            selfheal_degrade: true,
            degrade_w1_ms: 8 * 60 * 1000,
            degrade_w1_min: 10,
            degrade_w1_rate: 0.10,
            degrade_w2_ms: 20 * 60 * 1000,
            degrade_w2_min: 15,
            degrade_w2_rate: 0.30,
            degrade_w2_span_ms: 15 * 60 * 1000,
            degrade_slow_ms: 3000,
            degrade_slow_share: 0.75,
            dial_race: true,
            dial_race_max: 3,
            dial_hedge_ms: 500,
            warm_pool: true,
            warm_pool_size: 2,
            warm_max_age_ms: 60_000,
        }
    }
}

impl Settings {
    pub fn from_env() -> Self {
        let config_url = env::var("CONFIG_URL").unwrap_or_else(|_| "lines.json".to_string());
        let config_host = Url::parse(&config_url).ok().and_then(|u| {
            u.host_str().map(|h| match u.port() {
                Some(p) => format!("{h}:{p}"),
                None => h.to_string(),
            })
        });

        Self {
            port: env_u64("PORT", 3000) as u16,
            local_http_port: env_u64("LOCAL_HTTP_PORT", 10809) as u16,
            local_socks_port: env_u64("LOCAL_SOCKS_PORT", 10808) as u16,
            bind_ephemeral_for_test: false,
            allow_lan: env_bool("ALLOW_LAN", false),
            active_line: env::var("ACTIVE_LINE").unwrap_or_default(),
            proxy_user: env::var("PROXY_USER").unwrap_or_default(),
            proxy_pass: env::var("PROXY_PASS").unwrap_or_default(),
            users_file: env::var("USERS_FILE").unwrap_or_else(|_| "users.json".to_string()),
            admin_token: env::var("ADMIN_TOKEN").unwrap_or_default(),
            tunnel_secret: env::var("TUNNEL_SECRET").unwrap_or_default(),
            tunnel_hub_url: env::var("TUNNEL_HUB_URL").unwrap_or_default(),
            tunnel_agent_id: env::var("TUNNEL_AGENT_ID")
                .unwrap_or_else(|_| "home-main".to_string()),
            block_private_egress: env_bool("BLOCK_PRIVATE_EGRESS", true),
            allow_loopback_egress: false,
            blocked_ports: env::var("BLOCKED_PORTS").unwrap_or_default(),
            max_global_conns: env_usize("MAX_GLOBAL_CONNS", 1024).max(8),
            handshake_timeout_ms: env_u64("HANDSHAKE_TIMEOUT_MS", 10_000).max(500),
            relay_idle_timeout_ms: env_u64("RELAY_IDLE_TIMEOUT_MS", 300_000).max(1_000),
            auth_max_failures: env_usize("AUTH_MAX_FAILURES", 8),
            auth_ban_secs: env_u64("AUTH_BAN_SECS", 300),
            config_url,
            config_host,
            config_token: env::var("CONFIG_TOKEN").unwrap_or_default(),
            selfprobe_ms: env_u64("SELFPROBE_MS", 60 * 1000),
            selfprobe_target: env::var("SELFPROBE_TARGET")
                .unwrap_or_else(|_| "www.gstatic.com:443".to_string()),
            dial_timeout_ms: env_u64("DIAL_TIMEOUT_MS", 45_000).max(500),
            selfheal_fail_threshold: env_usize("SELFHEAL_FAIL_THRESHOLD", 5).max(1),
            selfheal_min_uptime_ms: env_u64("SELFHEAL_MIN_UPTIME_MS", 5 * 60 * 1000),
            selfheal_degrade: env_bool("SELFHEAL_DEGRADE", true),
            degrade_w1_ms: env_u64("DEGRADE_W1_MS", 8 * 60 * 1000),
            degrade_w1_min: env_usize("DEGRADE_W1_MIN", 10),
            degrade_w1_rate: env_f64("DEGRADE_W1_RATE", 0.10),
            degrade_w2_ms: env_u64("DEGRADE_W2_MS", 20 * 60 * 1000),
            degrade_w2_min: env_usize("DEGRADE_W2_MIN", 15),
            degrade_w2_rate: env_f64("DEGRADE_W2_RATE", 0.30),
            degrade_w2_span_ms: env_u64("DEGRADE_W2_SPAN_MS", 15 * 60 * 1000),
            degrade_slow_ms: env_u64("DEGRADE_SLOW_MS", 3000),
            degrade_slow_share: env_f64("DEGRADE_SLOW_SHARE", 0.75),
            dial_race: env_bool("DIAL_RACE", true),
            dial_race_max: env_usize("DIAL_RACE_MAX", 3).max(1),
            dial_hedge_ms: env_u64("DIAL_HEDGE_MS", 500),
            warm_pool: env_bool("WARM_POOL", true),
            warm_pool_size: env_usize("WARM_POOL_SIZE", 2),
            warm_max_age_ms: env_u64("WARM_MAX_AGE_MS", 60 * 1000),
        }
    }

    pub fn build_egress_policy(&self) -> EgressPolicy {
        EgressPolicy::from_config(self.block_private_egress, &self.blocked_ports)
            .with_loopback_allowed(self.allow_loopback_egress)
    }
}

#[derive(Debug, Clone)]
pub struct Line {
    pub id: String,
    #[allow(dead_code)]
    pub path: String,
    pub uuid_bytes: [u8; 16],
    pub ur_host: String,
    pub ur_port: u16,
}

impl Line {
    pub fn warm_key(&self) -> String {
        format!("{}|{}:{}", self.id, self.ur_host, self.ur_port)
    }
}

pub type LineMap = Arc<RwLock<HashMap<String, Arc<Line>>>>;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RemoteConfig {
    #[serde(default)]
    pub lines: HashMap<String, RemoteLine>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteLine {
    pub uuid: String,
    pub path: String,
    pub ur_host: String,
    pub ur_port: u16,
}

pub fn parse_uuid_bytes(u: &str) -> Option<[u8; 16]> {
    let hex: String = u.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, chunk) in hex.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let s = std::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(out)
}

pub fn parse_lines_json(buf: &[u8]) -> Result<HashMap<String, Arc<Line>>, String> {
    let cfg: RemoteConfig = serde_json::from_slice(buf).map_err(|e| {
        let snippet = String::from_utf8_lossy(&buf[..buf.len().min(80)]);
        format!("parse error ({e}) body: {snippet}")
    })?;

    let mut next = HashMap::new();
    for (id, l) in cfg.lines {
        if let Some(uuid_bytes) = parse_uuid_bytes(&l.uuid) {
            if !l.path.is_empty() && !l.ur_host.is_empty() && l.ur_port > 0 {
                let path = l.path.clone();
                next.insert(
                    path,
                    Arc::new(Line {
                        id,
                        path: l.path,
                        uuid_bytes,
                        ur_host: l.ur_host,
                        ur_port: l.ur_port,
                    }),
                );
            }
        }
    }

    if next.is_empty() {
        return Err("no usable lines found".to_string());
    }
    Ok(next)
}

fn is_remote_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

fn local_config_path(spec: &str) -> PathBuf {
    let stripped = spec
        .strip_prefix("file:///")
        .or_else(|| spec.strip_prefix("file://"))
        .unwrap_or(spec);
    PathBuf::from(stripped)
}

fn host_with_optional_port(url: &Url) -> Option<String> {
    url.host_str().map(|h| match url.port() {
        Some(p) => format!("{h}:{p}"),
        None => h.to_string(),
    })
}

fn validate_remote_config_url(url: &Url, settings: &Settings) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("CONFIG_URL must use http or https".to_string());
    }
    if settings.block_private_egress {
        if let Some(host) = url.host_str() {
            let clean = host.trim_start_matches('[').trim_end_matches(']');
            if let Ok(ip) = clean.parse() {
                if is_forbidden_egress_ip(ip, settings.allow_loopback_egress) {
                    return Err(format!("CONFIG_URL target IP {ip} blocked by SSRF guard"));
                }
            }
        }
    }
    Ok(())
}

async fn fetch_config_once(
    client: &reqwest::Client,
    settings: &Settings,
) -> Result<HashMap<String, Arc<Line>>, String> {
    if !is_remote_url(&settings.config_url) {
        let path = local_config_path(&settings.config_url);
        let bytes = fs::read(&path)
            .map_err(|e| format!("failed to read local config {}: {e}", path.display()))?;
        return parse_lines_json(&bytes);
    }

    let mut current =
        Url::parse(&settings.config_url).map_err(|e| format!("invalid CONFIG_URL: {e}"))?;

    for hop in 0..=3 {
        validate_remote_config_url(&current, settings)?;
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static("relay-entry-rs"));

        if !settings.config_token.is_empty() {
            if let (Some(target_host), Some(cfg_host)) =
                (host_with_optional_port(&current), &settings.config_host)
            {
                if target_host == *cfg_host {
                    if let Ok(val) = HeaderValue::from_str(&settings.config_token) {
                        headers.insert("x-config-token", val);
                    }
                }
            }
        }

        let resp = client
            .get(current.clone())
            .headers(headers)
            .send()
            .await
            .map_err(|e| format!("network error: {e}"))?;

        let status = resp.status();
        if status.is_redirection() {
            if hop == 3 {
                return Err(format!("too many redirects (last status {status})"));
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| format!("redirect without location (status {status})"))?;
            current = current
                .join(loc)
                .map_err(|_| format!("bad redirect location (status {status})"))?;
            continue;
        }

        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let snippet: String = body.chars().take(80).collect();
            return Err(format!("status {status} body: {snippet}"));
        }

        let mut buf = Vec::new();
        let mut resp = resp;
        while let Some(chunk) = resp.chunk().await.map_err(|e| format!("read error: {e}"))? {
            if buf.len() + chunk.len() > 1024 * 1024 {
                return Err("config body too large".to_string());
            }
            buf.extend_from_slice(&chunk);
        }

        return parse_lines_json(&buf);
    }

    Err("redirect loop".to_string())
}

pub fn spawn_config_refresher<F>(
    settings: Arc<Settings>,
    lines: LineMap,
    on_reload: F,
) -> Option<JoinHandle<()>>
where
    F: Fn(Vec<Arc<Line>>) + Send + Sync + 'static,
{
    if settings.config_url.is_empty() {
        return None;
    }

    let is_local = !is_remote_url(&settings.config_url);
    let client = match reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("failed to build config HTTP client: {e}");
            return None;
        }
    };

    Some(tokio::spawn(async move {
        let mut fetch_failures: usize = 0;
        let mut last_local_signature: Option<String> = None;

        loop {
            match fetch_config_once(&client, &settings).await {
                Ok(next) => {
                    let mut keys: Vec<String> = next.keys().cloned().collect();
                    keys.sort();
                    let sig = format!(
                        "{:?}",
                        next.values()
                            .map(|l| (&l.id, &l.ur_host, l.ur_port))
                            .collect::<Vec<_>>()
                    );
                    let changed =
                        !is_local || last_local_signature.as_deref() != Some(sig.as_str());
                    if changed {
                        let line_list: Vec<Arc<Line>> = next.values().cloned().collect();
                        *lines.write().await = next;
                        last_local_signature = Some(sig);
                        println!("config loaded: {}", keys.join(","));
                        on_reload(line_list);
                    }
                    fetch_failures = 0;
                    let sleep_secs = if is_local { 3 } else { 5 * 60 };
                    tokio::time::sleep(Duration::from_secs(sleep_secs)).await;
                }
                Err(reason) => {
                    fetch_failures += 1;
                    if !is_local {
                        eprintln!(
                            "config fetch failed: {reason} (consecutive failures: {fetch_failures})"
                        );
                    }
                    let delay = if is_local {
                        3
                    } else if fetch_failures < 3 {
                        30
                    } else {
                        5 * 60
                    };
                    tokio::time::sleep(Duration::from_secs(delay)).await;
                }
            }
        }
    }))
}
