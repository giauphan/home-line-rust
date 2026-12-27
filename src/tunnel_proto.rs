use bytes::Bytes;

/// 9-byte multiplexed reverse-tunnel frame header:
/// `[frame_type: u8][stream_id: u32 BE][payload_len: u32 BE][payload...]`
pub const FRAME_HEADER_LEN: usize = 9;
pub const MAX_FRAME_PAYLOAD: usize = 32 * 1024;

pub const TYPE_OPEN: u8 = 0x01;
pub const TYPE_OPEN_OK: u8 = 0x02;
pub const TYPE_OPEN_ERR: u8 = 0x03;
pub const TYPE_DATA: u8 = 0x04;
pub const TYPE_CLOSE: u8 = 0x05;
pub const TYPE_PING: u8 = 0x06;
pub const TYPE_PONG: u8 = 0x07;

pub const ERR_CODE_GENERAL: u8 = 0x01;
pub const ERR_CODE_FORBIDDEN: u8 = 0x02;
pub const ERR_CODE_UNREACHABLE: u8 = 0x04;
pub const ERR_CODE_TIMEOUT: u8 = 0x06;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelFrame {
    Open {
        stream_id: u32,
        host: String,
        port: u16,
    },
    OpenOk {
        stream_id: u32,
    },
    OpenErr {
        stream_id: u32,
        code: u8,
        message: String,
    },
    Data {
        stream_id: u32,
        data: Bytes,
    },
    Close {
        stream_id: u32,
    },
    Ping {
        ts_ms: u64,
    },
    Pong {
        ts_ms: u64,
    },
}

/// UTF-8 codepoint-safe byte truncation so multibyte strings never split mid-character.
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    let mut end = s.len().min(max_bytes);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

impl TunnelFrame {
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        match self {
            TunnelFrame::Open {
                stream_id,
                host,
                port,
            } => {
                if *port == 0 {
                    return Err("OPEN port cannot be 0".to_string());
                }
                let hb = host.as_bytes();
                if hb.is_empty() || hb.len() > 255 {
                    return Err("OPEN host length must be 1..=255".to_string());
                }
                let payload_len = 2 + 2 + hb.len();
                let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload_len);
                write_header(&mut out, TYPE_OPEN, *stream_id, payload_len as u32);
                out.extend_from_slice(&port.to_be_bytes());
                out.extend_from_slice(&(hb.len() as u16).to_be_bytes());
                out.extend_from_slice(hb);
                Ok(out)
            }
            TunnelFrame::OpenOk { stream_id } => {
                let mut out = Vec::with_capacity(FRAME_HEADER_LEN);
                write_header(&mut out, TYPE_OPEN_OK, *stream_id, 0);
                Ok(out)
            }
            TunnelFrame::OpenErr {
                stream_id,
                code,
                message,
            } => {
                let capped = truncate_utf8_bytes(message, 512).as_bytes();
                let payload_len = 1 + capped.len();
                let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload_len);
                write_header(&mut out, TYPE_OPEN_ERR, *stream_id, payload_len as u32);
                out.push(*code);
                out.extend_from_slice(capped);
                Ok(out)
            }
            TunnelFrame::Data { stream_id, data } => {
                if data.len() > MAX_FRAME_PAYLOAD {
                    return Err(format!(
                        "DATA payload {} exceeds MAX_FRAME_PAYLOAD {}",
                        data.len(),
                        MAX_FRAME_PAYLOAD
                    ));
                }
                let mut out = Vec::with_capacity(FRAME_HEADER_LEN + data.len());
                write_header(&mut out, TYPE_DATA, *stream_id, data.len() as u32);
                out.extend_from_slice(data);
                Ok(out)
            }
            TunnelFrame::Close { stream_id } => {
                let mut out = Vec::with_capacity(FRAME_HEADER_LEN);
                write_header(&mut out, TYPE_CLOSE, *stream_id, 0);
                Ok(out)
            }
            TunnelFrame::Ping { ts_ms } => {
                let mut out = Vec::with_capacity(FRAME_HEADER_LEN + 8);
                write_header(&mut out, TYPE_PING, 0, 8);
                out.extend_from_slice(&ts_ms.to_be_bytes());
                Ok(out)
            }
            TunnelFrame::Pong { ts_ms } => {
                let mut out = Vec::with_capacity(FRAME_HEADER_LEN + 8);
                write_header(&mut out, TYPE_PONG, 0, 8);
                out.extend_from_slice(&ts_ms.to_be_bytes());
                Ok(out)
            }
        }
    }

    pub fn decode(buf: &[u8]) -> Result<Self, String> {
        if buf.len() < FRAME_HEADER_LEN {
            return Err("frame shorter than 9-byte header".to_string());
        }
        let frame_type = buf[0];
        let stream_id = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
        let payload_len = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]) as usize;

        if payload_len > MAX_FRAME_PAYLOAD {
            return Err(format!("frame payload {payload_len} exceeds limit"));
        }
        if buf.len() != FRAME_HEADER_LEN + payload_len {
            return Err(format!(
                "frame size mismatch: expected {}, got {}",
                FRAME_HEADER_LEN + payload_len,
                buf.len()
            ));
        }

        let payload = &buf[FRAME_HEADER_LEN..];
        match frame_type {
            TYPE_OPEN => {
                if stream_id == 0 {
                    return Err("OPEN stream_id cannot be 0".to_string());
                }
                if payload.len() < 5 {
                    return Err("OPEN payload truncated".to_string());
                }
                let port = u16::from_be_bytes([payload[0], payload[1]]);
                if port == 0 {
                    return Err("OPEN port cannot be 0".to_string());
                }
                let host_len = u16::from_be_bytes([payload[2], payload[3]]) as usize;
                if host_len == 0 || host_len > 255 || payload.len() != 4 + host_len {
                    return Err("OPEN host_len mismatch".to_string());
                }
                let host = std::str::from_utf8(&payload[4..])
                    .map_err(|_| "OPEN host invalid UTF-8".to_string())?
                    .to_string();
                if host.bytes().any(|b| b.is_ascii_control() || b == b' ') {
                    return Err("OPEN host contains illegal characters".to_string());
                }
                Ok(TunnelFrame::Open {
                    stream_id,
                    host,
                    port,
                })
            }
            TYPE_OPEN_OK => {
                if stream_id == 0 || !payload.is_empty() {
                    return Err("invalid OPEN_OK frame".to_string());
                }
                Ok(TunnelFrame::OpenOk { stream_id })
            }
            TYPE_OPEN_ERR => {
                if stream_id == 0 || payload.is_empty() {
                    return Err("invalid OPEN_ERR frame".to_string());
                }
                let code = payload[0];
                let message = String::from_utf8_lossy(&payload[1..]).into_owned();
                Ok(TunnelFrame::OpenErr {
                    stream_id,
                    code,
                    message,
                })
            }
            TYPE_DATA => {
                if stream_id == 0 {
                    return Err("DATA stream_id cannot be 0".to_string());
                }
                Ok(TunnelFrame::Data {
                    stream_id,
                    data: Bytes::copy_from_slice(payload),
                })
            }
            TYPE_CLOSE => {
                if stream_id == 0 || !payload.is_empty() {
                    return Err("invalid CLOSE frame".to_string());
                }
                Ok(TunnelFrame::Close { stream_id })
            }
            TYPE_PING => {
                if payload.len() != 8 {
                    return Err("PING payload must be 8 bytes".to_string());
                }
                let mut ts = [0u8; 8];
                ts.copy_from_slice(payload);
                Ok(TunnelFrame::Ping {
                    ts_ms: u64::from_be_bytes(ts),
                })
            }
            TYPE_PONG => {
                if payload.len() != 8 {
                    return Err("PONG payload must be 8 bytes".to_string());
                }
                let mut ts = [0u8; 8];
                ts.copy_from_slice(payload);
                Ok(TunnelFrame::Pong {
                    ts_ms: u64::from_be_bytes(ts),
                })
            }
            other => Err(format!("unknown frame type 0x{other:02x}")),
        }
    }
}

fn write_header(out: &mut Vec<u8>, frame_type: u8, stream_id: u32, payload_len: u32) {
    out.push(frame_type);
    out.extend_from_slice(&stream_id.to_be_bytes());
    out.extend_from_slice(&payload_len.to_be_bytes());
}
