//! Minimal HTTP/1.1 parser and RFC 6455 encrypted WebSocket transport.

use std::{
    collections::HashMap,
    io::{self, Read, Write},
    net::TcpStream,
};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::web::crypto::{aead_open, aead_seal, b64std_encode, random_bytes, rpc_aad};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_WS_PAYLOAD: usize = 4 * 1024 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

#[derive(Debug)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

pub fn read_http_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>> {
    let mut buf = Vec::with_capacity(1024);
    let mut byte = [0u8; 1024];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            bail!("HTTP header exceeds limit");
        }
        let n = match stream.read(&mut byte) {
            Ok(0) => return Ok(None),
            Ok(n) => n,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        buf.extend_from_slice(&byte[..n]);
    };

    let header_text = std::str::from_utf8(&buf[..header_end]).context("non-UTF8 HTTP headers")?;
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().context("missing request line")?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().context("missing method")?.to_string();
    let raw_target = parts.next().context("missing target")?;
    let (path, query) = split_target(raw_target);

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY_BYTES {
        bail!("HTTP body exceeds limit");
    }

    let body_start = header_end + 4;
    let mut body = Vec::with_capacity(content_length);
    if body_start < buf.len() {
        let already = (buf.len() - body_start).min(content_length);
        body.extend_from_slice(&buf[body_start..body_start + already]);
    }
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(byte.len());
        let n = stream.read(&mut byte[..to_read])?;
        if n == 0 {
            bail!("unexpected EOF reading HTTP body");
        }
        body.extend_from_slice(&byte[..n]);
    }

    Ok(Some(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    }))
}

pub fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    extra_headers: &[(&str, &str)],
) -> Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Connection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    Ok(())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn split_target(raw: &str) -> (String, HashMap<String, String>) {
    let (path, qs) = match raw.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw, None),
    };
    let mut query = HashMap::new();
    if let Some(qs) = qs {
        for pair in qs.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            query.insert(percent_decode(k), percent_decode(v));
        }
    }
    (path.to_string(), query)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// SHA-1 (RFC 3174) — solely for RFC 6455 Sec-WebSocket-Accept handshake
// ---------------------------------------------------------------------------

pub fn sha1_digest(input: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(input.len() + 72);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in padded.chunks_exact(64) {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC_u32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub fn websocket_accept_key(client_key: &str) -> String {
    let mut combined = String::with_capacity(client_key.len() + WS_GUID.len());
    combined.push_str(client_key.trim());
    combined.push_str(WS_GUID);
    b64std_encode(&sha1_digest(combined.as_bytes()))
}

// ---------------------------------------------------------------------------
// RFC 6455 Encrypted WebSocket Stream
// ---------------------------------------------------------------------------

pub enum WsRead {
    Message(Value),
    Timeout,
    Closed,
}

pub struct EncryptedWs {
    stream: TcpStream,
    session_id: String,
    c2s_key: [u8; 32],
    s2c_key: [u8; 32],
    c2s_seq: u64,
    s2c_seq: u64,
}

impl EncryptedWs {
    pub fn upgrade(
        mut stream: TcpStream,
        req: &HttpRequest,
        session_id: String,
        c2s_key: [u8; 32],
        s2c_key: [u8; 32],
    ) -> Result<Self> {
        let client_key = req
            .header("sec-websocket-key")
            .context("missing Sec-WebSocket-Key")?;
        let accept = websocket_accept_key(client_key);
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        stream.write_all(response.as_bytes())?;
        stream.flush()?;
        Ok(Self {
            stream,
            session_id,
            c2s_key,
            s2c_key,
            c2s_seq: 0,
            s2c_seq: 0,
        })
    }

    pub fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> Result<()> {
        self.stream.set_read_timeout(timeout)?;
        Ok(())
    }

    pub fn send_json(&mut self, value: &Value) -> Result<()> {
        let plaintext = serde_json::to_vec(value)?;
        self.s2c_seq += 1;
        let seq = self.s2c_seq;
        let nonce = random_bytes::<12>()?;
        let aad = rpc_aad("ws-s2c", &self.session_id, seq);
        let sealed = aead_seal(&self.s2c_key, &nonce, &aad, &plaintext);
        let mut payload = Vec::with_capacity(8 + 12 + sealed.len());
        payload.extend_from_slice(&seq.to_be_bytes());
        payload.extend_from_slice(&nonce);
        payload.extend_from_slice(&sealed);
        write_ws_frame(&mut self.stream, 0x2, &payload)
    }

    pub fn send_close(&mut self) {
        let _ = write_ws_frame(&mut self.stream, 0x8, &[]);
    }

    pub fn recv_json(&mut self) -> Result<WsRead> {
        let mut assembled: Option<Vec<u8>> = None;
        loop {
            let mut head = [0u8; 2];
            match self.stream.read_exact(&mut head) {
                Ok(()) => {}
                Err(err)
                    if assembled.is_none()
                        && matches!(
                            err.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                {
                    return Ok(WsRead::Timeout);
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::BrokenPipe
                    ) =>
                {
                    return Ok(WsRead::Closed);
                }
                Err(err) => return Err(err.into()),
            }

            let fin = (head[0] & 0x80) != 0;
            let opcode = head[0] & 0x0f;
            let masked = (head[1] & 0x80) != 0;
            let mut len = u64::from(head[1] & 0x7f);
            if len == 126 {
                let mut ext = [0u8; 2];
                self.stream.read_exact(&mut ext)?;
                len = u64::from(u16::from_be_bytes(ext));
            } else if len == 127 {
                let mut ext = [0u8; 8];
                self.stream.read_exact(&mut ext)?;
                len = u64::from_be_bytes(ext);
            }
            if len as usize > MAX_WS_PAYLOAD {
                bail!("WebSocket frame exceeds limit");
            }
            let mask = if masked {
                let mut m = [0u8; 4];
                self.stream.read_exact(&mut m)?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; len as usize];
            if !payload.is_empty() {
                self.stream.read_exact(&mut payload)?;
            }
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i & 3];
                }
            }

            match opcode {
                0x8 => {
                    let _ = write_ws_frame(&mut self.stream, 0x8, &[]);
                    return Ok(WsRead::Closed);
                }
                0x9 => {
                    // Ping -> Pong
                    let _ = write_ws_frame(&mut self.stream, 0xA, &payload);
                    if assembled.is_none() {
                        continue;
                    }
                }
                0xA => {
                    // Pong -> ignore
                    if assembled.is_none() {
                        continue;
                    }
                }
                0x1 | 0x2 => {
                    if fin {
                        return self.decrypt_ws_payload(&payload).map(WsRead::Message);
                    }
                    assembled = Some(payload);
                }
                0x0 => {
                    let Some(buf) = assembled.as_mut() else {
                        bail!("unexpected continuation frame");
                    };
                    if buf.len() + payload.len() > MAX_WS_PAYLOAD {
                        bail!("fragmented WebSocket message exceeds limit");
                    }
                    buf.extend_from_slice(&payload);
                    if fin {
                        let full = assembled.take().unwrap();
                        return self.decrypt_ws_payload(&full).map(WsRead::Message);
                    }
                }
                _ => bail!("unsupported WebSocket opcode {opcode}"),
            }
        }
    }

    fn decrypt_ws_payload(&mut self, payload: &[u8]) -> Result<Value> {
        if payload.len() < 8 + 12 + 16 {
            bail!("truncated encrypted WebSocket frame");
        }
        let seq = u64::from_be_bytes(payload[..8].try_into().unwrap());
        if seq == 0 || seq <= self.c2s_seq {
            bail!("replayed or out-of-order WebSocket frame");
        }
        let mut nonce = [0u8; 12];
        nonce.copy_from_slice(&payload[8..20]);
        let aad = rpc_aad("ws-c2s", &self.session_id, seq);
        let plaintext = aead_open(&self.c2s_key, &nonce, &aad, &payload[20..])?;
        self.c2s_seq = seq;
        let value: Value = serde_json::from_slice(&plaintext)?;
        Ok(value)
    }
}

fn write_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> Result<()> {
    let mut header = Vec::with_capacity(10);
    header.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len <= 125 {
        header.push(len as u8);
    } else if len <= 65535 {
        header.push(126);
        header.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        header.push(127);
        header.extend_from_slice(&(len as u64).to_be_bytes());
    }
    stream.write_all(&header)?;
    if !payload.is_empty() {
        stream.write_all(payload)?;
    }
    stream.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_websocket_accept_vector() {
        assert_eq!(
            websocket_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }
}
