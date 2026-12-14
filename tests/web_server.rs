//! End-to-end IPv6 encrypted HTTP + WebSocket tests for `muxloom web`.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use muxloom::{
    approvals::{Approvals, Pending},
    config::{Config, State},
    web::{
        crypto::{
            AuthMode, PBKDF2_ITERATIONS, WebKeyMaterial, aead_open, aead_seal, b64url_decode,
            b64url_encode, hkdf_expand_32, hkdf_extract, pbkdf2_hmac_sha256_32, random_bytes,
            rpc_aad, unix_ms,
        },
        server::WebServer,
        ws::websocket_accept_key,
    },
};
use serde_json::{Value, json};

fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "muxloom-web-test-{name}-{}-{}",
        std::process::id(),
        unix_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn http_call(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).expect("connect to IPv6 server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    stream.flush().unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = std::str::from_utf8(&raw[..split]).unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, raw[split + 4..].to_vec())
}

fn send_ws_client_binary(stream: &mut TcpStream, payload: &[u8]) {
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut frame = vec![0x82u8];
    if payload.len() <= 125 {
        frame.push(0x80 | (payload.len() as u8));
    } else {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i & 3]);
    }
    stream.write_all(&frame).unwrap();
    stream.flush().unwrap();
}

fn read_ws_server_binary(stream: &mut TcpStream) -> Vec<u8> {
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).unwrap();
    assert_eq!(head[0] & 0x0f, 0x2, "expected binary frame");
    let mut len = usize::from(head[1] & 0x7f);
    if len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext).unwrap();
        len = usize::from(u16::from_be_bytes(ext));
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).unwrap();
    payload
}

#[test]
fn ipv6_encrypted_http_rpc_and_websocket_roundtrip() {
    let dir = scratch_dir("ipv6-e2e");
    let state_path = dir.join("state.json");
    let config = Config::default();
    let state = State::default();
    let key = WebKeyMaterial::load_or_create(&dir, Some("hunter2-passphrase"), false, false)
        .expect("mint password key");
    assert_eq!(key.auth_mode, AuthMode::Password);

    // Seed an open approval so we can verify approvals.list + approvals.decide over E2EE RPC.
    let mut ledger = Approvals::default();
    ledger.park(
        "approve-1".into(),
        Pending {
            session: "muxloomd-agy-1-1-0".into(),
            machine: "gpu".into(),
            origin: "local".into(),
            tool: "launch_session".into(),
            ask: "Start claude in /work".into(),
            detail: "/work".into(),
            asker: "lead".into(),
            via: muxloom::approvals::AskVia::Both,
            at_ms: unix_ms(),
            open: true,
        },
    );
    ledger.save(&dir.join("approvals.json")).unwrap();

    let shutdown = Arc::new(AtomicBool::new(false));
    let server = WebServer::bind(
        "[::1]:0",
        config,
        state,
        state_path,
        key,
        Arc::clone(&shutdown),
        None,
    )
    .expect("bind IPv6 loopback");
    let addr = server.local_addr();
    assert!(addr.is_ipv6());

    let handle = thread::spawn(move || server.run());

    // 1. Static SPA shell & public info expose zero private data.
    let (st, html) = http_call(addr, "GET", "/", &[], &[]);
    assert_eq!(st, 200);
    assert!(String::from_utf8_lossy(&html).contains("/crypto.js"));

    let (st, info_raw) = http_call(addr, "GET", "/api/info", &[], &[]);
    assert_eq!(st, 200);
    let info: Value = serde_json::from_slice(&info_raw).unwrap();
    assert_eq!(info["auth"], "password");
    assert_eq!(info["iterations"], PBKDF2_ITERATIONS);
    assert!(info.get("sessions").is_none());
    assert!(info.get("machines").is_none());

    // 2. Unauthenticated RPC is rejected.
    let (st, _) = http_call(addr, "POST", "/api/rpc", &[], b"plaintext-nope");
    assert_eq!(st, 401);

    // 3. Client derives master key locally from password + public salt (never sending password!).
    let salt = b64url_decode(info["salt"].as_str().unwrap()).unwrap();
    let master_key = pbkdf2_hmac_sha256_32(b"hunter2-passphrase", &salt, PBKDF2_ITERATIONS);

    // Wrong password fails handshake with 401.
    let bad_key = pbkdf2_hmac_sha256_32(b"wrong-password", &salt, PBKDF2_ITERATIONS);
    let bad_nonce = random_bytes::<12>().unwrap();
    let mut bad_body = bad_nonce.to_vec();
    bad_body.extend_from_slice(&aead_seal(
        &bad_key,
        &bad_nonce,
        b"muxloom-handshake-req",
        b"{}",
    ));
    let (st, _) = http_call(addr, "POST", "/api/handshake", &[], &bad_body);
    assert_eq!(st, 401);

    // Correct password succeeds handshake and establishes directional HKDF keys.
    let client_nonce = random_bytes::<16>().unwrap();
    let hs_req = serde_json::to_vec(&json!({
        "hello": "muxloom-web-v1",
        "ts": unix_ms(),
        "client_nonce": b64url_encode(&client_nonce),
    }))
    .unwrap();
    let hs_nonce = random_bytes::<12>().unwrap();
    let mut hs_body = hs_nonce.to_vec();
    hs_body.extend_from_slice(&aead_seal(
        &master_key,
        &hs_nonce,
        b"muxloom-handshake-req",
        &hs_req,
    ));
    let (st, hs_res_env) = http_call(addr, "POST", "/api/handshake", &[], &hs_body);
    assert_eq!(st, 200);

    let res_nonce: [u8; 12] = hs_res_env[..12].try_into().unwrap();
    let res_pt = aead_open(
        &master_key,
        &res_nonce,
        b"muxloom-handshake-res",
        &hs_res_env[12..],
    )
    .unwrap();
    let hs_res: Value = serde_json::from_slice(&res_pt).unwrap();
    let sid = hs_res["session_id"].as_str().unwrap().to_string();
    let server_nonce = b64url_decode(hs_res["server_nonce"].as_str().unwrap()).unwrap();
    let mut hkdf_salt = [0u8; 32];
    hkdf_salt[..16].copy_from_slice(&client_nonce);
    hkdf_salt[16..].copy_from_slice(&server_nonce);
    let prk = hkdf_extract(&hkdf_salt, &master_key);
    let c2s = hkdf_expand_32(&prk, b"muxloom-web-c2s");
    let s2c = hkdf_expand_32(&prk, b"muxloom-web-s2c");

    let mut seq = 0u64;
    let mut rpc = |method: &str, params: Value| -> Value {
        seq += 1;
        let nonce = random_bytes::<12>().unwrap();
        let aad = rpc_aad("rpc-req", &sid, seq);
        let pt = serde_json::to_vec(&json!({ "method": method, "params": params })).unwrap();
        let mut body = Vec::new();
        body.extend_from_slice(&seq.to_be_bytes());
        body.extend_from_slice(&nonce);
        body.extend_from_slice(&aead_seal(&c2s, &nonce, &aad, &pt));
        let (st, env) = http_call(
            addr,
            "POST",
            "/api/rpc",
            &[("X-Muxloom-Session", &sid)],
            &body,
        );
        assert_eq!(st, 200);
        let rnonce: [u8; 12] = env[..12].try_into().unwrap();
        let raad = rpc_aad("rpc-res", &sid, seq);
        let rpt = aead_open(&s2c, &rnonce, &raad, &env[12..]).unwrap();
        let val: Value = serde_json::from_slice(&rpt).unwrap();
        assert_eq!(val["ok"], true, "rpc {method} failed: {val}");
        val["result"].clone()
    };

    // 4. Encrypted RPC calls: ping, snapshot, approvals.list, approvals.decide.
    let ping = rpc("ping", json!({}));
    assert_eq!(ping["ok"], true);

    let snap = rpc("snapshot", json!({}));
    assert_eq!(snap["approvals_count"], 1);
    assert!(
        snap["machines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "local")
    );

    let approvals = rpc("approvals.list", json!({}));
    assert_eq!(approvals["approvals"].as_array().unwrap().len(), 1);
    assert_eq!(approvals["approvals"][0]["id"], "approve-1");

    let decided = rpc(
        "approvals.decide",
        json!({ "id": "approve-1", "verdict": "once" }),
    );
    assert_eq!(decided["ok"], true);
    assert_eq!(
        rpc("approvals.list", json!({}))["approvals"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // 5. Encrypted WebSocket ping/pong over IPv6!
    let ws_nonce = random_bytes::<16>().unwrap();
    let wn_b64 = b64url_encode(&ws_nonce);
    let mut ws_c2s_info = b"ws-c2s:".to_vec();
    ws_c2s_info.extend_from_slice(&ws_nonce);
    let mut ws_s2c_info = b"ws-s2c:".to_vec();
    ws_s2c_info.extend_from_slice(&ws_nonce);
    let ws_c2s = hkdf_expand_32(&c2s, &ws_c2s_info);
    let ws_s2c = hkdf_expand_32(&s2c, &ws_s2c_info);

    let mut ws_stream = TcpStream::connect(addr).unwrap();
    ws_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let ws_key = "dGhlIHNhbXBsZSBub25jZQ==";
    let upgrade = format!(
        "GET /ws/terminal?sid={sid}&wn={wn_b64} HTTP/1.1\r\n\
         Host: localhost\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {ws_key}\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    ws_stream.write_all(upgrade.as_bytes()).unwrap();
    ws_stream.flush().unwrap();

    let mut head_buf = Vec::new();
    let mut b = [0u8; 1];
    while !head_buf.ends_with(b"\r\n\r\n") {
        ws_stream.read_exact(&mut b).unwrap();
        head_buf.push(b[0]);
    }
    let head_str = String::from_utf8_lossy(&head_buf);
    assert!(head_str.starts_with("HTTP/1.1 101"), "{head_str}");
    assert!(head_str.contains(&websocket_accept_key(ws_key)));

    let ws_seq = 1u64;
    let wnonce = random_bytes::<12>().unwrap();
    let waad = rpc_aad("ws-c2s", &sid, ws_seq);
    let mut frame_pt = Vec::new();
    frame_pt.extend_from_slice(&ws_seq.to_be_bytes());
    frame_pt.extend_from_slice(&wnonce);
    frame_pt.extend_from_slice(&aead_seal(&ws_c2s, &wnonce, &waad, br#"{"type":"ping"}"#));
    send_ws_client_binary(&mut ws_stream, &frame_pt);

    let reply_frame = read_ws_server_binary(&mut ws_stream);
    let rseq = u64::from_be_bytes(reply_frame[..8].try_into().unwrap());
    assert_eq!(rseq, 1);
    let rnonce: [u8; 12] = reply_frame[8..20].try_into().unwrap();
    let raad = rpc_aad("ws-s2c", &sid, rseq);
    let rpt = aead_open(&ws_s2c, &rnonce, &raad, &reply_frame[20..]).unwrap();
    let pong: Value = serde_json::from_slice(&rpt).unwrap();
    assert_eq!(pong["type"], "pong");

    drop(ws_stream);
    shutdown.store(true, Ordering::Relaxed);
    handle.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
