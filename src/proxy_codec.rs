use std::collections::HashSet;

/// Scrubs hop-by-hop and proxy-identifying headers for Elite Anonymity (RFC 9110 §7.6.1).
pub fn scrub_plain_http_request(
    method: &str,
    origin_path: &str,
    version: &str,
    head: &str,
) -> String {
    let mut custom_hop_headers: HashSet<String> = HashSet::new();
    let mut kept_conn_tokens: Vec<&'static str> = Vec::new();

    for hline in head.lines().skip(1) {
        if let Some((k, v)) = hline.split_once(':') {
            if k.trim().eq_ignore_ascii_case("connection") {
                for tok in v.split(',') {
                    let clean = tok.trim().to_ascii_lowercase();
                    match clean.as_str() {
                        "" => {}
                        "close" => {
                            if !kept_conn_tokens.contains(&"close") {
                                kept_conn_tokens.push("close");
                            }
                        }
                        "keep-alive" => {
                            if !kept_conn_tokens.contains(&"keep-alive") {
                                kept_conn_tokens.push("keep-alive");
                            }
                        }
                        "upgrade" => {
                            if !kept_conn_tokens.contains(&"upgrade") {
                                kept_conn_tokens.push("upgrade");
                            }
                        }
                        _ => {
                            custom_hop_headers.insert(clean);
                        }
                    }
                }
            }
        }
    }

    let mut rebuilt = format!("{method} {origin_path} {version}\r\n");
    for hline in head.lines().skip(1) {
        let Some((k, _)) = hline.split_once(':') else {
            continue;
        };
        let key_lower = k.trim().to_ascii_lowercase();
        if key_lower.starts_with("proxy-")
            || key_lower == "connection"
            || key_lower == "via"
            || key_lower == "forwarded"
            || key_lower == "x-forwarded-for"
            || key_lower == "x-real-ip"
            || custom_hop_headers.contains(&key_lower)
        {
            continue;
        }
        rebuilt.push_str(hline);
        rebuilt.push_str("\r\n");
    }
    if !kept_conn_tokens.is_empty() {
        rebuilt.push_str("Connection: ");
        rebuilt.push_str(&kept_conn_tokens.join(", "));
        rebuilt.push_str("\r\n");
    }
    rebuilt.push_str("\r\n");
    rebuilt
}

/// Extracts `Proxy-Authorization: Basic <base64>` with case-insensitive scheme matching
/// and rejects duplicate `Proxy-Authorization` headers to eliminate header-smuggling ambiguity.
pub fn extract_proxy_basic_auth(head: &str) -> Option<(String, String)> {
    let mut raw_auth_val: Option<&str> = None;
    for line in head.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("proxy-authorization") {
            if raw_auth_val.is_some() {
                return None;
            }
            raw_auth_val = Some(v.trim());
        }
    }
    let val = raw_auth_val?;
    if val.len() < 6 || !val.as_bytes()[..6].eq_ignore_ascii_case(b"basic ") {
        return None;
    }
    let b64 = val[6..].trim();
    let decoded = decode_base64(b64)?;
    let text = String::from_utf8(decoded).ok()?;
    let (u, p) = text.split_once(':')?;
    Some((u.to_string(), p.to_string()))
}

pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for (idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = idx + 1 == bytes.len() / 4;
        if (!is_last && (chunk[2] == b'=' || chunk[3] == b'='))
            || (chunk[2] == b'=' && chunk[3] != b'=')
        {
            return None;
        }
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

pub fn parse_host_port(target: &str, default_port: u16) -> Option<(String, u16)> {
    if target.is_empty()
        || target.contains('@')
        || target.bytes().any(|b| b.is_ascii_control() || b == b' ')
    {
        return None;
    }
    if target.starts_with('[') {
        let end = target.find(']')?;
        let host = &target[1..end];
        if host.is_empty() || host.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        let rest = &target[end + 1..];
        let port = if rest.is_empty() {
            default_port
        } else {
            let p_str = rest.strip_prefix(':')?;
            if p_str.is_empty() || !p_str.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            p_str.parse::<u16>().ok()?
        };
        if port == 0 {
            return None;
        }
        return Some((host.to_string(), port));
    }
    if target.contains(']') || target.matches(':').count() > 1 {
        return None;
    }
    let (host, port) = match target.rsplit_once(':') {
        Some((h, p)) => {
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (h.to_string(), p.parse::<u16>().ok()?)
        }
        None => (target.to_string(), default_port),
    };
    if host.is_empty() || port == 0 {
        return None;
    }
    Some((host, port))
}

pub fn parse_http_url(url: &str) -> Option<(String, u16, String)> {
    if url.len() < 7 || !url.as_bytes()[..7].eq_ignore_ascii_case(b"http://") {
        return None;
    }
    let without_frag = url[7..].split('#').next().unwrap_or(&url[7..]);
    let (authority, path) = match without_frag.find(['/', '?']) {
        Some(idx) if without_frag.as_bytes()[idx] == b'?' => {
            (&without_frag[..idx], format!("/{}", &without_frag[idx..]))
        }
        Some(idx) => (&without_frag[..idx], without_frag[idx..].to_string()),
        None => (without_frag, "/".to_string()),
    };
    let (host, port) = parse_host_port(authority, 80)?;
    Some((host, port, path))
}

pub fn fnv1a_hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}
