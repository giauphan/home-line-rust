use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub port: String,
    pub config_url: String,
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
            port: "3000".to_string(),
            config_url: String::new(),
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

        if let Some(v) = map.get("PORT") {
            cfg.port = v.clone();
        }
        if let Some(v) = map.get("CONFIG_URL") {
            cfg.config_url = v.clone();
        }
        if let Some(v) = map.get("CONFIG_TOKEN") {
            cfg.config_token = v.clone();
        }
        if let Some(v) = map.get("DIAL_TIMEOUT_MS") {
            cfg.dial_timeout_ms = v.clone();
        }
        if let Some(v) = map.get("DIAL_RACE") {
            cfg.dial_race = v != "0" && v.to_lowercase() != "false";
        }
        if let Some(v) = map.get("DIAL_RACE_MAX") {
            cfg.dial_race_max = v.clone();
        }
        if let Some(v) = map.get("DIAL_HEDGE_MS") {
            cfg.dial_hedge_ms = v.clone();
        }
        if let Some(v) = map.get("WARM_POOL") {
            cfg.warm_pool = v != "0" && v.to_lowercase() != "false";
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
            cfg.selfheal_degrade = v != "0" && v.to_lowercase() != "false";
        }

        cfg
    }

    pub fn save_to_file(&self, path: &Path) -> Result<(), String> {
        let mut out = String::new();
        out.push_str("# Managed by Free Home Line Manager\n");
        out.push_str(&format!("PORT={}\n", self.port.trim()));
        out.push_str(&format!("CONFIG_URL={}\n", self.config_url.trim()));
        if !self.config_token.trim().is_empty() {
            out.push_str(&format!("CONFIG_TOKEN={}\n", self.config_token.trim()));
        }
        out.push_str("\n# Hedged dialing & warm TLS pool\n");
        out.push_str(&format!("DIAL_TIMEOUT_MS={}\n", self.dial_timeout_ms.trim()));
        out.push_str(&format!("DIAL_RACE={}\n", if self.dial_race { 1 } else { 0 }));
        out.push_str(&format!("DIAL_RACE_MAX={}\n", self.dial_race_max.trim()));
        out.push_str(&format!("DIAL_HEDGE_MS={}\n", self.dial_hedge_ms.trim()));
        out.push_str(&format!("WARM_POOL={}\n", if self.warm_pool { 1 } else { 0 }));
        out.push_str(&format!("WARM_POOL_SIZE={}\n", self.warm_pool_size.trim()));
        out.push_str(&format!("WARM_MAX_AGE_MS={}\n", self.warm_max_age_ms.trim()));
        out.push_str("\n# Self-heal watchdog & idle probe\n");
        out.push_str(&format!("SELFPROBE_MS={}\n", self.selfprobe_ms.trim()));
        out.push_str(&format!("SELFPROBE_TARGET={}\n", self.selfprobe_target.trim()));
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
}

/// Resolve the portable root folder (parent of `bin/` if running from `bin/`, else current dir).
pub fn resolve_root_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.file_name().and_then(|n| n.to_str()) == Some("bin") {
                if let Some(parent) = dir.parent() {
                    return parent.to_path_buf();
                }
            }
            if dir.join("relay.env").exists() || dir.join("relay.env.example").exists() {
                return dir.to_path_buf();
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}
