use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue, USER_AGENT};
use reqwest::redirect::Policy;
use reqwest::Url;
use serde::Deserialize;
use tokio::sync::RwLock;

/// Lightweight .env loader (no external crate needed).
/// Reads `relay.env` or `.env` next to the binary or in the current working directory.
/// Existing process environment variables always take precedence.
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
                        // Safe here: called once at startup before spawning threads.
                        unsafe { env::set_var(key, val) };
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

impl Settings {
    pub fn from_env() -> Self {
        let config_url = env::var("CONFIG_URL").unwrap_or_default();
        let config_host = Url::parse(&config_url)
            .ok()
            .and_then(|u| {
                u.host_str().map(|h| match u.port() {
                    Some(p) => format!("{h}:{p}"),
                    None => h.to_string(),
                })
            });

        Self {
            port: env_u64("PORT", 3000) as u16,
            config_url,
            config_host,
            config_token: env::var("CONFIG_TOKEN").unwrap_or_default(),
            selfprobe_ms: env_u64("SELFPROBE_MS", 60 * 1000),
            selfprobe_target: env::var("SELFPROBE_TARGET")
                .unwrap_or_else(|_| "www.gstatic.com:443".to_string()),
            dial_timeout_ms: env_u64("DIAL_TIMEOUT_MS", 45_000),
            selfheal_fail_threshold: env_usize("SELFHEAL_FAIL_THRESHOLD", 5),
            selfheal_min_uptime_ms: env_u64("SELFHEAL_MIN_UPTIME_MS", 5 * 60 * 1000),
            selfheal_degrade: env_u64("SELFHEAL_DEGRADE", 1) != 0,
            degrade_w1_ms: env_u64("DEGRADE_W1_MS", 8 * 60 * 1000),
            degrade_w1_min: env_usize("DEGRADE_W1_MIN", 10),
            degrade_w1_rate: env_f64("DEGRADE_W1_RATE", 0.10),
            degrade_w2_ms: env_u64("DEGRADE_W2_MS", 20 * 60 * 1000),
            degrade_w2_min: env_usize("DEGRADE_W2_MIN", 15),
            degrade_w2_rate: env_f64("DEGRADE_W2_RATE", 0.30),
            degrade_w2_span_ms: env_u64("DEGRADE_W2_SPAN_MS", 15 * 60 * 1000),
            degrade_slow_ms: env_u64("DEGRADE_SLOW_MS", 3000),
            degrade_slow_share: env_f64("DEGRADE_SLOW_SHARE", 0.75),
            dial_race: env_u64("DIAL_RACE", 1) != 0,
            dial_race_max: env_usize("DIAL_RACE_MAX", 3).max(1),
            dial_hedge_ms: env_u64("DIAL_HEDGE_MS", 500),
            warm_pool: env_u64("WARM_POOL", 1) != 0,
            warm_pool_size: env_usize("WARM_POOL_SIZE", 2),
            warm_max_age_ms: env_u64("WARM_MAX_AGE_MS", 60 * 1000),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Line {
    pub id: String,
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

#[derive(Debug, Deserialize)]
struct RemoteConfig {
    #[serde(default)]
    lines: HashMap<String, RemoteLine>,
}

#[derive(Debug, Deserialize)]
struct RemoteLine {
    uuid: String,
    path: String,
    ur_host: String,
    ur_port: u16,
}

pub fn parse_uuid_bytes(u: &str) -> Option<[u8; 16]> {
    let hex: String = u.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, chunk) in hex.as_bytes().chunks_exact(2).enumerate() {
        let s = std::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(out)
}

fn host_with_optional_port(url: &Url) -> Option<String> {
    url.host_str().map(|h| match url.port() {
        Some(p) => format!("{h}:{p}"),
        None => h.to_string(),
    })
}

async fn fetch_config_once(
    client: &reqwest::Client,
    settings: &Settings,
) -> Result<HashMap<String, Arc<Line>>, String> {
    let mut current =
        Url::parse(&settings.config_url).map_err(|e| format!("invalid CONFIG_URL: {e}"))?;

    for hop in 0..=3 {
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

        let cfg: RemoteConfig = serde_json::from_slice(&buf).map_err(|e| {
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
            return Err("status 200 but no usable lines".to_string());
        }
        return Ok(next);
    }

    Err("redirect loop".to_string())
}

pub fn spawn_config_refresher<F>(settings: Arc<Settings>, lines: LineMap, on_reload: F)
where
    F: Fn(Vec<Arc<Line>>) + Send + Sync + 'static,
{
    if settings.config_url.is_empty() {
        eprintln!("CONFIG_URL not set; no lines will be loaded");
        return;
    }

    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .expect("failed to build reqwest client");

    tokio::spawn(async move {
        let mut fetch_failures: usize = 0;
        loop {
            match fetch_config_once(&client, &settings).await {
                Ok(next) => {
                    let keys: Vec<String> = next.keys().cloned().collect();
                    let line_list: Vec<Arc<Line>> = next.values().cloned().collect();
                    *lines.write().await = next;
                    fetch_failures = 0;
                    println!("config loaded: {}", keys.join(","));
                    on_reload(line_list);
                    tokio::time::sleep(Duration::from_secs(5 * 60)).await;
                }
                Err(reason) => {
                    fetch_failures += 1;
                    eprintln!(
                        "config fetch failed: {reason} (consecutive failures: {fetch_failures})"
                    );
                    let delay = if fetch_failures < 3 { 30 } else { 5 * 60 };
                    tokio::time::sleep(Duration::from_secs(delay)).await;
                }
            }
        }
    });
}
