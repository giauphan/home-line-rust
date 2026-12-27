use std::collections::HashMap;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::security::constant_time_eq;

pub const MAX_TRACKED_JAIL_IPS: usize = 8192;

fn default_true() -> bool {
    true
}

fn atomic_saturating_dec(counter: &AtomicUsize) {
    let mut cur = counter.load(Ordering::Relaxed);
    loop {
        let next = cur.saturating_sub(1);
        match counter.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

fn atomic_try_inc_bounded(counter: &AtomicUsize, cap: usize) -> bool {
    let mut cur = counter.load(Ordering::SeqCst);
    loop {
        if cur >= cap {
            return false;
        }
        match counter.compare_exchange_weak(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TenantConfig {
    pub username: String,
    pub password: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub max_conns: usize,
    #[serde(default)]
    pub quota_bytes: u64,
    #[serde(default)]
    pub rate_limit_kbps: u64,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub allowed_routes: Vec<String>,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UsersFile {
    #[serde(default)]
    pub users: Vec<TenantConfig>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SanitizedTenantView {
    pub username: String,
    pub enabled: bool,
    pub max_conns: usize,
    pub quota_bytes: u64,
    pub rate_limit_kbps: u64,
    pub expires_at: Option<u64>,
    pub allowed_routes: Vec<String>,
    pub note: String,
    pub active_conns: usize,
    pub bytes_up: u64,
    pub bytes_down: u64,
    pub total_requests: u64,
    pub rejected_requests: u64,
    pub last_seen_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDirective {
    Default,
    Direct,
    HomeAny,
    HomeAgent(String),
    StickyOnly(String),
    LineOrSticky {
        selector: String,
        sticky_sid: Option<String>,
    },
}

impl RouteDirective {
    pub fn route_tag(&self) -> String {
        match self {
            RouteDirective::Default => "default".to_string(),
            RouteDirective::Direct => "direct".to_string(),
            RouteDirective::HomeAny => "home".to_string(),
            RouteDirective::HomeAgent(id) => format!("agent:{id}"),
            RouteDirective::StickyOnly(_) => "sticky".to_string(),
            RouteDirective::LineOrSticky { selector, .. } => selector.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthReject {
    IpBanned { retry_after_secs: u64 },
    InvalidCredentials,
    Disabled,
    Expired,
    QuotaExceeded,
    MaxConnsExceeded,
    RouteForbidden,
}

pub struct TenantRuntime {
    pub cfg: RwLock<TenantConfig>,
    pub active_conns: AtomicUsize,
    pub bytes_up: AtomicU64,
    pub bytes_down: AtomicU64,
    pub total_requests: AtomicU64,
    pub rejected_requests: AtomicU64,
    pub last_seen_unix: AtomicU64,
}

impl TenantRuntime {
    fn new(cfg: TenantConfig) -> Arc<Self> {
        Arc::new(Self {
            cfg: RwLock::new(cfg),
            active_conns: AtomicUsize::new(0),
            bytes_up: AtomicU64::new(0),
            bytes_down: AtomicU64::new(0),
            total_requests: AtomicU64::new(0),
            rejected_requests: AtomicU64::new(0),
            last_seen_unix: AtomicU64::new(0),
        })
    }

    pub fn used_bytes(&self) -> u64 {
        self.bytes_up
            .load(Ordering::Relaxed)
            .saturating_add(self.bytes_down.load(Ordering::Relaxed))
    }

    fn snapshot(&self) -> SanitizedTenantView {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone();
        SanitizedTenantView {
            username: cfg.username,
            enabled: cfg.enabled,
            max_conns: cfg.max_conns,
            quota_bytes: cfg.quota_bytes,
            rate_limit_kbps: cfg.rate_limit_kbps,
            expires_at: cfg.expires_at,
            allowed_routes: cfg.allowed_routes,
            note: cfg.note,
            active_conns: self.active_conns.load(Ordering::Relaxed),
            bytes_up: self.bytes_up.load(Ordering::Relaxed),
            bytes_down: self.bytes_down.load(Ordering::Relaxed),
            total_requests: self.total_requests.load(Ordering::Relaxed),
            rejected_requests: self.rejected_requests.load(Ordering::Relaxed),
            last_seen_unix: self.last_seen_unix.load(Ordering::Relaxed),
        }
    }
}

pub struct ConnPermit {
    pub username: String,
    pub directive: RouteDirective,
    pub allowed_routes: Vec<String>,
    pub rate_limit_kbps: u64,
    pub quota_bytes: u64,
    runtime: Option<Arc<TenantRuntime>>,
}

impl ConnPermit {
    pub fn anonymous(directive: RouteDirective) -> Self {
        Self {
            username: "anonymous".to_string(),
            directive,
            allowed_routes: Vec::new(),
            rate_limit_kbps: 0,
            quota_bytes: 0,
            runtime: None,
        }
    }

    pub fn is_route_allowed(&self, canonical_tag: &str) -> bool {
        if self.allowed_routes.is_empty() {
            return true;
        }
        self.allowed_routes.iter().any(|r| {
            r.eq_ignore_ascii_case(canonical_tag)
                || (canonical_tag.starts_with("agent:") && r.eq_ignore_ascii_case("home"))
        })
    }

    pub fn add_up(&self, n: u64) -> bool {
        if let Some(rt) = &self.runtime {
            let prev = rt.bytes_up.fetch_add(n, Ordering::Relaxed);
            if self.quota_bytes > 0 {
                let total = prev
                    .saturating_add(n)
                    .saturating_add(rt.bytes_down.load(Ordering::Relaxed));
                return total <= self.quota_bytes;
            }
        }
        true
    }

    pub fn add_down(&self, n: u64) -> bool {
        if let Some(rt) = &self.runtime {
            let prev = rt.bytes_down.fetch_add(n, Ordering::Relaxed);
            if self.quota_bytes > 0 {
                let total = prev
                    .saturating_add(n)
                    .saturating_add(rt.bytes_up.load(Ordering::Relaxed));
                return total <= self.quota_bytes;
            }
        }
        true
    }
}

impl Drop for ConnPermit {
    fn drop(&mut self) {
        if let Some(rt) = &self.runtime {
            atomic_saturating_dec(&rt.active_conns);
        }
    }
}

struct IpFailEntry {
    failures: Vec<Instant>,
    banned_until: Option<Instant>,
}

pub struct IpJail {
    max_failures: usize,
    window: Duration,
    ban_duration: Duration,
    entries: Mutex<HashMap<IpAddr, IpFailEntry>>,
}

impl IpJail {
    pub fn new(max_failures: usize, window_secs: u64, ban_secs: u64) -> Self {
        Self {
            max_failures,
            window: Duration::from_secs(window_secs.max(1)),
            ban_duration: Duration::from_secs(ban_secs),
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.max_failures > 0 && !self.ban_duration.is_zero()
    }

    pub fn check_banned(&self, ip: IpAddr) -> Option<u64> {
        if !self.is_enabled() {
            return None;
        }
        let now = Instant::now();
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&ip) {
            if let Some(until) = entry.banned_until {
                if until > now {
                    return Some((until - now).as_secs().max(1));
                }
                entry.banned_until = None;
                entry.failures.clear();
            }
        }
        None
    }

    pub fn record_failure(&self, ip: IpAddr) {
        if !self.is_enabled() {
            return;
        }
        let now = Instant::now();
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(&ip) && map.len() >= MAX_TRACKED_JAIL_IPS {
            map.retain(|_, v| {
                if v.banned_until.is_some_and(|u| u <= now) {
                    v.banned_until = None;
                }
                v.failures
                    .retain(|ts| now.saturating_duration_since(*ts) <= self.window);
                v.banned_until.is_some() || !v.failures.is_empty()
            });
            if map.len() >= MAX_TRACKED_JAIL_IPS {
                let evict_ip = map
                    .iter()
                    .find(|(_, v)| v.banned_until.is_none_or(|u| u <= now))
                    .or_else(|| map.iter().next())
                    .map(|(k, _)| *k);
                if let Some(victim) = evict_ip {
                    map.remove(&victim);
                }
            }
        }
        let entry = map.entry(ip).or_insert_with(|| IpFailEntry {
            failures: Vec::new(),
            banned_until: None,
        });
        entry
            .failures
            .retain(|ts| now.saturating_duration_since(*ts) <= self.window);
        entry.failures.push(now);
        if entry.failures.len() >= self.max_failures {
            entry.banned_until = Some(now + self.ban_duration);
            entry.failures.clear();
        }
    }

    pub fn record_success(&self, ip: IpAddr) {
        if !self.is_enabled() {
            return;
        }
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&ip);
    }

    pub fn banned_count(&self) -> usize {
        if !self.is_enabled() {
            return 0;
        }
        let now = Instant::now();
        let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|e| e.banned_until.is_some_and(|u| u > now))
            .count()
    }

    pub fn tracked_count(&self) -> usize {
        let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.len()
    }
}

pub struct AuthManager {
    tenants: RwLock<HashMap<String, Arc<TenantRuntime>>>,
    users_file: Option<PathBuf>,
    jail: IpJail,
}

impl AuthManager {
    pub fn new(
        legacy_user: &str,
        legacy_pass: &str,
        users_file: Option<PathBuf>,
        auth_max_failures: usize,
        auth_ban_secs: u64,
    ) -> Arc<Self> {
        let mut initial = HashMap::new();
        if !legacy_user.trim().is_empty() {
            let uname = legacy_user.trim().to_string();
            initial.insert(
                uname.clone(),
                TenantRuntime::new(TenantConfig {
                    username: uname,
                    password: legacy_pass.to_string(),
                    enabled: true,
                    max_conns: 0,
                    quota_bytes: 0,
                    rate_limit_kbps: 0,
                    expires_at: None,
                    allowed_routes: Vec::new(),
                    note: "primary (relay.env)".to_string(),
                }),
            );
        }

        if let Some(ref path) = users_file {
            if let Ok(loaded) = load_users_from_disk(path) {
                for u in loaded {
                    let uname = u.username.trim().to_string();
                    if !uname.is_empty() {
                        initial.insert(uname, TenantRuntime::new(u));
                    }
                }
            }
        }

        Arc::new(Self {
            tenants: RwLock::new(initial),
            users_file,
            jail: IpJail::new(auth_max_failures, 60, auth_ban_secs),
        })
    }

    pub fn is_auth_required(&self) -> bool {
        let guard = self.tenants.read().unwrap_or_else(|e| e.into_inner());
        !guard.is_empty()
    }

    pub fn banned_ip_count(&self) -> usize {
        self.jail.banned_count()
    }

    pub fn tracked_ip_count(&self) -> usize {
        self.jail.tracked_count()
    }

    pub fn check_ip_banned(&self, ip: IpAddr) -> Result<(), AuthReject> {
        if let Some(secs) = self.jail.check_banned(ip) {
            return Err(AuthReject::IpBanned {
                retry_after_secs: secs,
            });
        }
        Ok(())
    }

    pub fn authenticate(
        &self,
        client_ip: IpAddr,
        creds: Option<(&str, &str)>,
    ) -> Result<ConnPermit, AuthReject> {
        self.check_ip_banned(client_ip)?;

        if !self.is_auth_required() {
            let directive = creds
                .map(|(u, _)| {
                    if let Some((_, suffix)) = u.split_once('-') {
                        parse_directive_suffix(suffix)
                    } else {
                        RouteDirective::Default
                    }
                })
                .unwrap_or(RouteDirective::Default);
            return Ok(ConnPermit::anonymous(directive));
        }

        let Some((raw_user, raw_pass)) = creds else {
            self.jail.record_failure(client_ip);
            return Err(AuthReject::InvalidCredentials);
        };

        let (matched_rt, directive) = {
            let map = self.tenants.read().unwrap_or_else(|e| e.into_inner());
            match resolve_tenant_and_directive(raw_user, &map) {
                Some(pair) => pair,
                None => {
                    drop(map);
                    self.jail.record_failure(client_ip);
                    return Err(AuthReject::InvalidCredentials);
                }
            }
        };

        let cfg = matched_rt
            .cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if !constant_time_eq(raw_pass.as_bytes(), cfg.password.as_bytes()) {
            matched_rt.rejected_requests.fetch_add(1, Ordering::Relaxed);
            self.jail.record_failure(client_ip);
            return Err(AuthReject::InvalidCredentials);
        }

        self.jail.record_success(client_ip);
        let now_unix = unix_now();
        matched_rt.last_seen_unix.store(now_unix, Ordering::Relaxed);
        matched_rt.total_requests.fetch_add(1, Ordering::Relaxed);

        if !cfg.enabled {
            matched_rt.rejected_requests.fetch_add(1, Ordering::Relaxed);
            return Err(AuthReject::Disabled);
        }

        if let Some(exp) = cfg.expires_at {
            if exp > 0 && now_unix >= exp {
                matched_rt.rejected_requests.fetch_add(1, Ordering::Relaxed);
                return Err(AuthReject::Expired);
            }
        }

        if !cfg.allowed_routes.is_empty()
            && !matches!(
                directive,
                RouteDirective::Default | RouteDirective::StickyOnly(_)
            )
        {
            let tag = directive.route_tag();
            let allowed = cfg.allowed_routes.iter().any(|r| {
                r.eq_ignore_ascii_case(&tag)
                    || (tag.starts_with("agent:") && r.eq_ignore_ascii_case("home"))
            });
            if !allowed {
                matched_rt.rejected_requests.fetch_add(1, Ordering::Relaxed);
                return Err(AuthReject::RouteForbidden);
            }
        }

        if cfg.quota_bytes > 0 && matched_rt.used_bytes() >= cfg.quota_bytes {
            matched_rt.rejected_requests.fetch_add(1, Ordering::Relaxed);
            return Err(AuthReject::QuotaExceeded);
        }

        if cfg.max_conns > 0 {
            if !atomic_try_inc_bounded(&matched_rt.active_conns, cfg.max_conns) {
                matched_rt.rejected_requests.fetch_add(1, Ordering::Relaxed);
                return Err(AuthReject::MaxConnsExceeded);
            }
        } else {
            matched_rt.active_conns.fetch_add(1, Ordering::Relaxed);
        }

        Ok(ConnPermit {
            username: cfg.username,
            directive,
            allowed_routes: cfg.allowed_routes,
            rate_limit_kbps: cfg.rate_limit_kbps,
            quota_bytes: cfg.quota_bytes,
            runtime: Some(matched_rt),
        })
    }

    pub fn list_sanitized(&self) -> Vec<SanitizedTenantView> {
        let map = self.tenants.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<SanitizedTenantView> = map.values().map(|rt| rt.snapshot()).collect();
        out.sort_by(|a, b| a.username.cmp(&b.username));
        out
    }

    pub fn upsert_user(&self, mut cfg: TenantConfig, persist: bool) -> Result<(), String> {
        cfg.username = cfg.username.trim().to_string();
        if cfg.username.is_empty() || cfg.username.contains(':') {
            return Err("invalid username".to_string());
        }
        {
            let mut map = self.tenants.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&cfg.username) {
                let mut guard = existing.cfg.write().unwrap_or_else(|e| e.into_inner());
                if cfg.password.is_empty() {
                    cfg.password = guard.password.clone();
                }
                *guard = cfg;
            } else {
                if cfg.password.is_empty() {
                    return Err("password required for new user".to_string());
                }
                map.insert(cfg.username.clone(), TenantRuntime::new(cfg));
            }
        }
        if persist {
            self.persist_to_disk()?;
        }
        Ok(())
    }

    pub fn remove_user(&self, username: &str, persist: bool) -> Result<bool, String> {
        let removed = {
            let mut map = self.tenants.write().unwrap_or_else(|e| e.into_inner());
            map.remove(username.trim()).is_some()
        };
        if removed && persist {
            self.persist_to_disk()?;
        }
        Ok(removed)
    }

    pub fn reset_quota(&self, username: &str) -> bool {
        let map = self.tenants.read().unwrap_or_else(|e| e.into_inner());
        if let Some(rt) = map.get(username.trim()) {
            rt.bytes_up.store(0, Ordering::Relaxed);
            rt.bytes_down.store(0, Ordering::Relaxed);
            return true;
        }
        false
    }

    fn persist_to_disk(&self) -> Result<(), String> {
        let Some(ref path) = self.users_file else {
            return Ok(());
        };
        let configs: Vec<TenantConfig> = {
            let map = self.tenants.read().unwrap_or_else(|e| e.into_inner());
            let mut v: Vec<TenantConfig> = map
                .values()
                .map(|rt| rt.cfg.read().unwrap_or_else(|e| e.into_inner()).clone())
                .collect();
            v.sort_by(|a, b| a.username.cmp(&b.username));
            v
        };
        save_users_to_disk(path, &configs)
    }
}

pub fn load_users_from_disk(path: &Path) -> Result<Vec<TenantConfig>, String> {
    let raw = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let parsed: UsersFile =
        serde_json::from_slice(&raw).map_err(|e| format!("parse {}: {e}", path.display()))?;
    Ok(parsed.users)
}

pub fn save_users_to_disk(path: &Path, users: &[TenantConfig]) -> Result<(), String> {
    let payload = UsersFile {
        users: users.to_vec(),
    };
    let json =
        serde_json::to_vec_pretty(&payload).map_err(|e| format!("serialize users.json: {e}"))?;
    let tmp_path = path.with_extension("json.tmp");
    {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp_path)
                .map_err(|e| format!("open {}: {e}", tmp_path.display()))?;
            f.write_all(&json)
                .and_then(|_| f.sync_all())
                .map_err(|e| format!("write {}: {e}", tmp_path.display()))?;
        }
        #[cfg(not(unix))]
        {
            fs::write(&tmp_path, &json)
                .map_err(|e| format!("write {}: {e}", tmp_path.display()))?;
        }
    }
    fs::rename(&tmp_path, path).map_err(|e| format!("rename {}: {e}", path.display()))
}

fn resolve_tenant_and_directive(
    raw_user: &str,
    map: &HashMap<String, Arc<TenantRuntime>>,
) -> Option<(Arc<TenantRuntime>, RouteDirective)> {
    if let Some(exact) = map.get(raw_user) {
        return Some((exact.clone(), RouteDirective::Default));
    }
    let mut best: Option<(&str, &Arc<TenantRuntime>, &str)> = None;
    for (uname, rt) in map {
        if let Some(rest) = raw_user.strip_prefix(uname.as_str()) {
            if let Some(suffix) = rest.strip_prefix('-') {
                if !suffix.is_empty() {
                    match best {
                        Some((prev_u, _, _)) if prev_u.len() >= uname.len() => {}
                        _ => best = Some((uname.as_str(), rt, suffix)),
                    }
                }
            }
        }
    }
    best.map(|(_, rt, suffix)| (rt.clone(), parse_directive_suffix(suffix)))
}

pub fn parse_directive_suffix(suffix: &str) -> RouteDirective {
    let s = suffix.trim();
    if s.is_empty() {
        return RouteDirective::Default;
    }
    if s.eq_ignore_ascii_case("direct") {
        return RouteDirective::Direct;
    }
    if s.eq_ignore_ascii_case("home") {
        return RouteDirective::HomeAny;
    }
    if let Some(agent_id) = s.strip_prefix("agent-") {
        if !agent_id.is_empty() {
            return RouteDirective::HomeAgent(agent_id.to_string());
        }
    }
    if let Some(sid) = s.strip_prefix("sid-") {
        if !sid.is_empty() {
            return RouteDirective::StickyOnly(sid.to_string());
        }
    }
    if let Some((line_part, sid_part)) = s.split_once("-sid-") {
        if !line_part.is_empty() && !sid_part.is_empty() {
            return RouteDirective::LineOrSticky {
                selector: line_part.to_string(),
                sticky_sid: Some(sid_part.to_string()),
            };
        }
    }
    RouteDirective::LineOrSticky {
        selector: s.to_string(),
        sticky_sid: None,
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub async fn copy_bidirectional_metered<A, B>(
    client: A,
    upstream: B,
    permit: &ConnPermit,
    idle_timeout: Duration,
) -> Result<(u64, u64), String>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (mut c_rx, mut c_tx) = tokio::io::split(client);
    let (mut u_rx, mut u_tx) = tokio::io::split(upstream);
    let rate_bps = permit.rate_limit_kbps.saturating_mul(1024);

    let pump_up = async {
        let mut buf = vec![0u8; 16 * 1024];
        let mut total = 0u64;
        loop {
            let n = match tokio::time::timeout(idle_timeout, c_rx.read(&mut buf)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => n,
                Ok(Err(_)) | Err(_) => break,
            };
            total = total.saturating_add(n as u64);
            if !permit.add_up(n as u64) {
                break;
            }
            if u_tx.write_all(&buf[..n]).await.is_err() {
                break;
            }
            if let Some(wait_ms) = (n as u64).saturating_mul(1000).checked_div(rate_bps) {
                if wait_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                }
            }
        }
        let _ = u_tx.shutdown().await;
        total
    };

    let pump_down = async {
        let mut buf = vec![0u8; 16 * 1024];
        let mut total = 0u64;
        loop {
            let n = match tokio::time::timeout(idle_timeout, u_rx.read(&mut buf)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => n,
                Ok(Err(_)) | Err(_) => break,
            };
            total = total.saturating_add(n as u64);
            if !permit.add_down(n as u64) {
                break;
            }
            if c_tx.write_all(&buf[..n]).await.is_err() {
                break;
            }
            if let Some(wait_ms) = (n as u64).saturating_mul(1000).checked_div(rate_bps) {
                if wait_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                }
            }
        }
        let _ = c_tx.shutdown().await;
        total
    };

    let (up, down) = tokio::join!(pump_up, pump_down);
    Ok((up, down))
}
