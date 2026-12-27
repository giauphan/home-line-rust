use std::collections::HashSet;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::net::{lookup_host, TcpStream};

/// High-risk outbound ports blocked by default when sharing a home IP:
/// - 25, 465, 587, 2525: SMTP spam prevention (protects home residential IP reputation)
/// - 135, 137, 138, 139, 445: Windows RPC / NetBIOS / SMB lateral movement
pub const DEFAULT_BLOCKED_PORTS: &[u16] = &[25, 135, 137, 138, 139, 445, 465, 587, 2525];

/// Timing-safe byte comparison that avoids early-return side channels on secret content.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff: u8 = if a.len() == b.len() { 0 } else { 1 };
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0xFF);
        diff |= x ^ y;
    }
    diff == 0 && a.len() == b.len()
}

#[derive(Debug, Clone)]
pub struct EgressPolicy {
    pub block_private_egress: bool,
    pub allow_loopback: bool,
    pub blocked_ports: HashSet<u16>,
}

impl Default for EgressPolicy {
    fn default() -> Self {
        Self {
            block_private_egress: true,
            allow_loopback: false,
            blocked_ports: DEFAULT_BLOCKED_PORTS.iter().copied().collect(),
        }
    }
}

impl EgressPolicy {
    pub fn from_config(block_private_egress: bool, blocked_ports_csv: &str) -> Self {
        let blocked_ports = parse_ports_csv(blocked_ports_csv);
        Self {
            block_private_egress,
            allow_loopback: false,
            blocked_ports,
        }
    }

    /// Used solely in local loopback integration tests where the mock upstream target
    /// listens on 127.0.0.1 while port blocking and RFC1918 LAN blocking remain active.
    pub fn with_loopback_allowed(mut self, allow: bool) -> Self {
        self.allow_loopback = allow;
        self
    }

    pub fn validate_port(&self, port: u16) -> Result<(), EgressError> {
        if port == 0 {
            return Err(EgressError::InvalidTarget("port 0 is invalid".to_string()));
        }
        if self.blocked_ports.contains(&port) {
            return Err(EgressError::BlockedPort(port));
        }
        Ok(())
    }

    pub fn validate_ip(&self, ip: IpAddr) -> Result<(), EgressError> {
        if !self.block_private_egress {
            return Ok(());
        }
        if is_forbidden_egress_ip(ip, self.allow_loopback) {
            return Err(EgressError::BlockedIp(ip));
        }
        Ok(())
    }
}

pub fn parse_ports_csv(csv: &str) -> HashSet<u16> {
    let trimmed = csv.trim();
    if trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("off") {
        return HashSet::new();
    }
    if trimmed.is_empty() {
        return DEFAULT_BLOCKED_PORTS.iter().copied().collect();
    }
    trimmed
        .split(',')
        .filter_map(|p| p.trim().parse::<u16>().ok())
        .filter(|p| *p > 0)
        .collect()
}

/// Canonical classifier for non-public / home-LAN / metadata / CGNAT IP addresses.
/// Normalizes IPv4-mapped (`::ffff:a.b.c.d`) and IPv4-compatible IPv6 addresses first
/// so dual-stack notations can never bypass IPv4 LAN guards.
pub fn is_forbidden_egress_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    match normalize_ip(ip) {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4, allow_loopback),
        IpAddr::V6(v6) => is_forbidden_ipv6(v6, allow_loopback),
    }
}

pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return IpAddr::V4(mapped);
            }
            // Legacy IPv4-compatible IPv6 `::a.b.c.d` (excluding `::` and `::1`)
            let seg = v6.segments();
            if seg[0..6] == [0, 0, 0, 0, 0, 0] {
                let low32 = ((seg[6] as u32) << 16) | (seg[7] as u32);
                if low32 > 1 {
                    return IpAddr::V4(Ipv4Addr::from(low32));
                }
            }
            IpAddr::V6(v6)
        }
    }
}

fn is_forbidden_ipv4(v4: Ipv4Addr, allow_loopback: bool) -> bool {
    let oct = v4.octets();
    if v4.is_loopback() {
        return !allow_loopback;
    }
    if v4.is_unspecified() || v4.is_broadcast() || v4.is_multicast() {
        return true;
    }
    // RFC1918 Private Home LANs: 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16
    if v4.is_private() {
        return true;
    }
    // RFC3927 Link-Local & Cloud Metadata: 169.254.0.0/16
    if v4.is_link_local() {
        return true;
    }
    // RFC6598 Carrier-Grade NAT (ISP neighbor modems & Tailscale overlay): 100.64.0.0/10
    if oct[0] == 100 && (oct[1] & 0b1100_0000) == 64 {
        return true;
    }
    // 0.0.0.0/8 ("This" network)
    if oct[0] == 0 {
        return true;
    }
    // IETF Protocol Assignments 192.0.0.0/24 & TEST-NET-1 192.0.2.0/24
    if oct[0] == 192 && oct[1] == 0 && (oct[2] == 0 || oct[2] == 2) {
        return true;
    }
    // Benchmarking 198.18.0.0/15
    if oct[0] == 198 && (oct[1] == 18 || oct[1] == 19) {
        return true;
    }
    // TEST-NET-2 198.51.100.0/24 & TEST-NET-3 203.0.113.0/24
    if (oct[0] == 198 && oct[1] == 51 && oct[2] == 100)
        || (oct[0] == 203 && oct[1] == 0 && oct[2] == 113)
    {
        return true;
    }
    // Reserved Class E 240.0.0.0/4
    if oct[0] >= 240 {
        return true;
    }
    false
}

fn is_forbidden_ipv6(v6: Ipv6Addr, allow_loopback: bool) -> bool {
    if v6.is_loopback() {
        return !allow_loopback;
    }
    if v6.is_unspecified() || v6.is_multicast() {
        return true;
    }
    let seg = v6.segments();
    // Unique Local fc00::/7
    if (seg[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // Link-Local fe80::/10
    if (seg[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // Documentation 2001:db8::/32
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return true;
    }
    // NAT64 Well-Known Prefix 64:ff9b::/96 or 64:ff9b:1::/48 wrapping forbidden IPv4
    if seg[0] == 0x0064 && seg[1] == 0xff9b {
        let embedded = Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            (seg[6] & 0xff) as u8,
            (seg[7] >> 8) as u8,
            (seg[7] & 0xff) as u8,
        );
        return is_forbidden_ipv4(embedded, allow_loopback);
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressError {
    InvalidTarget(String),
    BlockedPort(u16),
    BlockedIp(IpAddr),
    DnsFailed(String),
    ConnectTimeout,
    ConnectFailed(String),
}

impl EgressError {
    pub fn is_policy_block(&self) -> bool {
        matches!(
            self,
            EgressError::InvalidTarget(_) | EgressError::BlockedPort(_) | EgressError::BlockedIp(_)
        )
    }
}

impl fmt::Display for EgressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EgressError::InvalidTarget(msg) => write!(f, "invalid target: {msg}"),
            EgressError::BlockedPort(p) => write!(f, "outbound port {p} blocked by policy"),
            EgressError::BlockedIp(ip) => write!(f, "egress IP {ip} blocked by LAN/SSRF guard"),
            EgressError::DnsFailed(msg) => write!(f, "DNS lookup failed: {msg}"),
            EgressError::ConnectTimeout => write!(f, "outbound connect timeout"),
            EgressError::ConnectFailed(msg) => write!(f, "outbound connect failed: {msg}"),
        }
    }
}

/// Canonicalizes a host string and checks static domain-level LAN guards (including FQDN
/// trailing root dots like `localhost.` or `router.local.`).
pub fn validate_target_host_syntax<'a>(
    host: &'a str,
    policy: &EgressPolicy,
) -> Result<&'a str, EgressError> {
    let bracket_stripped = host.trim().trim_start_matches('[').trim_end_matches(']');
    if bracket_stripped.is_empty()
        || bracket_stripped.len() > 253
        || bracket_stripped
            .bytes()
            .any(|b| b.is_ascii_control() || b == b' ')
    {
        return Err(EgressError::InvalidTarget(
            "malformed target host".to_string(),
        ));
    }

    // Preserve literal IPs (e.g. IPv4/IPv6) as-is if valid; otherwise strip trailing FQDN root dots.
    let clean_host = if bracket_stripped.parse::<IpAddr>().is_ok() {
        bracket_stripped
    } else {
        let stripped = bracket_stripped.trim_end_matches('.');
        if stripped.is_empty() {
            return Err(EgressError::InvalidTarget(
                "malformed target host".to_string(),
            ));
        }
        stripped
    };

    if policy.block_private_egress && clean_host.parse::<IpAddr>().is_err() {
        let lower = clean_host.to_ascii_lowercase();
        if (lower == "localhost" || lower.ends_with(".localhost")) && !policy.allow_loopback {
            return Err(EgressError::BlockedIp(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        }
        if lower.ends_with(".local")
            || lower.ends_with(".lan")
            || lower.ends_with(".internal")
            || lower.ends_with(".home.arpa")
        {
            return Err(EgressError::InvalidTarget(format!(
                "local domain '{clean_host}' blocked by LAN guard"
            )));
        }
    }

    Ok(clean_host)
}

/// DNS-pinning outbound TCP dialer.
/// Resolves DNS once, validates EVERY returned IP against `policy` (preventing DNS-rebinding
/// TOCTOU), and connects directly to the pinned `SocketAddr`.
pub async fn safe_dial_direct(
    host: &str,
    port: u16,
    timeout: Duration,
    policy: &EgressPolicy,
) -> Result<TcpStream, EgressError> {
    let clean_host = validate_target_host_syntax(host, policy)?;
    policy.validate_port(port)?;

    // Fast path: literal IP address (zero DNS lookup needed).
    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        let normalized = normalize_ip(ip);
        policy.validate_ip(normalized)?;
        let addr = SocketAddr::new(normalized, port);
        let stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
            .await
            .map_err(|_| EgressError::ConnectTimeout)?
            .map_err(|e| EgressError::ConnectFailed(e.to_string()))?;
        let _ = stream.set_nodelay(true);
        return Ok(stream);
    }

    let resolved: Vec<SocketAddr> = tokio::time::timeout(timeout, lookup_host((clean_host, port)))
        .await
        .map_err(|_| EgressError::ConnectTimeout)?
        .map_err(|e| EgressError::DnsFailed(e.to_string()))?
        .collect();

    if resolved.is_empty() {
        return Err(EgressError::DnsFailed("no A/AAAA records".to_string()));
    }

    // Strict DNS-rebinding defense: EVERY resolved IP must pass validation before any connect attempt.
    for addr in &resolved {
        policy.validate_ip(addr.ip())?;
    }

    let mut last_err = EgressError::ConnectFailed("no reachable address".to_string());
    for addr in resolved {
        let normalized_addr = SocketAddr::new(normalize_ip(addr.ip()), addr.port());
        match tokio::time::timeout(timeout, TcpStream::connect(normalized_addr)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Ok(Err(e)) => {
                last_err = EgressError::ConnectFailed(e.to_string());
            }
            Err(_) => {
                last_err = EgressError::ConnectTimeout;
            }
        }
    }
    Err(last_err)
}
