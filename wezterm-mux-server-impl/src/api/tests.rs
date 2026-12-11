use super::http::{find_header_end, read_http_request};
use super::ws::{
    compute_ws_accept, handle_pane_websocket, WsFrameReader, WsMessage, WS_OPCODE_CLOSE,
    WS_OPCODE_CONT, WS_OPCODE_PING, WS_OPCODE_TEXT,
};
use super::{run_on_main_thread, ApiListener};
use anyhow::anyhow;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use mux::client::ClientId;
use mux::domain::{Domain, LocalDomain};
use mux::pane::PaneId;
use mux::Mux;
use portable_pty::cmdbuilder::CommandBuilder;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use wezterm_term::TerminalSize;
use wezterm_uds::UnixStream;

struct TestServer {
    sock_path: PathBuf,
    _tempdir: tempfile::TempDir,
    gui_lock: StdMutex<()>,
}

impl TestServer {
    fn pane(&self, id: &str) -> serde_json::Value {
        let (status, body) = http_request(&self.sock_path, "GET", "/v1/panes", None);
        assert_eq!(status, 200);
        let mut list: serde_json::Value = serde_json::from_str(&body).unwrap();
        list["panes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|p| p["id"] == id)
            .unwrap()
            .take()
    }

    fn wait_for_sleep(&self, id: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.pane(id)["foreground"]["name"] != "sleep" {
            assert!(
                Instant::now() < deadline,
                "sleep did not take the foreground"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

fn test_server() -> &'static TestServer {
    static SERVER: OnceLock<TestServer> = OnceLock::new();
    SERVER.get_or_init(|| {
        let tempdir = tempfile::tempdir().unwrap();
        let sock_dir = tempdir.path().join("api-dir");
        let sock_path = sock_dir.join("api.sock");
        let (ready_tx, ready_rx) = smol::channel::bounded::<()>(1);
        let sock_path_bg = sock_path.clone();

        std::thread::spawn(move || {
            config::designate_this_as_the_main_thread();
            let domain: Arc<dyn Domain> = Arc::new(LocalDomain::new("local").unwrap());
            let mux = Arc::new(Mux::new(Some(domain)));
            Mux::set_mux(&mux);

            let executor = promise::spawn::SimpleExecutor::new();
            let mut api_listener = ApiListener::bind(&sock_path_bg).unwrap();
            std::thread::spawn(move || api_listener.run());

            let _ = ready_tx.send_blocking(());
            loop {
                let _ = executor.tick();
            }
        });

        ready_rx.recv_blocking().unwrap();
        TestServer {
            sock_path,
            _tempdir: tempdir,
            gui_lock: StdMutex::new(()),
        }
    })
}

fn http_request(sock_path: &Path, method: &str, target: &str, body: Option<&str>) -> (u16, String) {
    let (status, _, bytes) = http_request_raw(sock_path, method, target, body.map(str::as_bytes));
    (status, String::from_utf8(bytes).unwrap())
}

fn http_request_raw(
    sock_path: &Path,
    method: &str,
    target: &str,
    body: Option<&[u8]>,
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let mut stream = UnixStream::connect(sock_path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let body_bytes = body.unwrap_or(&[]);
    let req = format!(
        "{} {} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        method,
        target,
        body_bytes.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes).unwrap();
    }
    stream.flush().unwrap();

    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).unwrap();
    let split = find_header_end(&resp).expect("valid HTTP response");
    let header_str = std::str::from_utf8(&resp[..split]).unwrap();
    let mut lines = header_str.lines();
    let status: u16 = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    (status, headers, resp[split..].to_vec())
}

struct TestWsClient {
    stream: UnixStream,
    buf: Vec<u8>,
    pos: usize,
}

impl TestWsClient {
    fn connect(sock_path: &Path, target: &str) -> Self {
        let mut stream = UnixStream::connect(sock_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let expected_accept = compute_ws_accept(key);
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
            target, key
        );
        stream.write_all(req.as_bytes()).unwrap();
        stream.flush().unwrap();

        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let end = loop {
            if let Some(e) = find_header_end(&buf) {
                break e;
            }
            let n = stream.read(&mut chunk).unwrap();
            assert!(n > 0, "EOF waiting for 101");
            buf.extend_from_slice(&chunk[..n]);
        };
        let hdr = std::str::from_utf8(&buf[..end]).unwrap();
        assert!(
            hdr.starts_with("HTTP/1.1 101"),
            "expected 101, got: {}",
            hdr
        );
        assert!(
            hdr.contains(&expected_accept),
            "missing Sec-WebSocket-Accept in {}",
            hdr
        );
        Self {
            stream,
            buf: buf[end..].to_vec(),
            pos: 0,
        }
    }

    fn send_masked(&mut self, opcode: u8, payload: &[u8]) {
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x80 | (opcode & 0x0F));
        let len = payload.len();
        if len <= 125 {
            frame.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        self.stream.write_all(&frame).unwrap();
        self.stream.flush().unwrap();
    }

    fn disconnect(mut self) {
        // The server drops the socket only after releasing the viewer and restoring size.
        self.stream.shutdown(std::net::Shutdown::Write).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut buf = [0; 4096];
        loop {
            self.set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())));
            if self.stream.read(&mut buf).unwrap() == 0 {
                return;
            }
        }
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.stream.set_read_timeout(timeout).unwrap();
    }

    fn send_text(&mut self, text: &str) {
        self.send_masked(WS_OPCODE_TEXT, text.as_bytes());
    }

    fn send_json(&mut self, value: &serde_json::Value) {
        self.send_text(&value.to_string());
    }

    fn ack(&mut self, seqno: u64) {
        self.send_json(&serde_json::json!({"type": "ack", "seqno": seqno}));
    }

    fn recv_json(&mut self) -> Option<serde_json::Value> {
        let (op, payload) = self.recv_frame()?;
        assert_eq!(op, WS_OPCODE_TEXT, "expected WS text JSON frame");
        Some(serde_json::from_slice(&payload).unwrap())
    }

    fn read_exact_buf(&mut self, n: usize) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(n);
        let avail = self.buf.len().saturating_sub(self.pos);
        if avail > 0 {
            let take = avail.min(n);
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            if self.pos == self.buf.len() {
                self.buf.clear();
                self.pos = 0;
            }
        }
        if out.len() == n {
            return Some(out);
        }
        let start = out.len();
        out.resize(n, 0);
        let mut filled = start;
        while filled < n {
            let r = self.stream.read(&mut out[filled..]).ok()?;
            if r == 0 {
                return None;
            }
            filled += r;
        }
        Some(out)
    }

    fn recv_frame(&mut self) -> Option<(u8, Vec<u8>)> {
        let hdr = self.read_exact_buf(2)?;
        let opcode = hdr[0] & 0x0F;
        let len7 = (hdr[1] & 0x7F) as u64;
        let len = match len7 {
            0..=125 => len7 as usize,
            126 => {
                let ext = self.read_exact_buf(2)?;
                u16::from_be_bytes([ext[0], ext[1]]) as usize
            }
            127 => {
                let ext = self.read_exact_buf(8)?;
                u64::from_be_bytes([
                    ext[0], ext[1], ext[2], ext[3], ext[4], ext[5], ext[6], ext[7],
                ]) as usize
            }
            _ => unreachable!(),
        };
        let payload = if len > 0 {
            self.read_exact_buf(len)?
        } else {
            Vec::new()
        };
        Some((opcode, payload))
    }
}

#[test]
fn rejects_transfer_encoding_on_pane_creation() {
    let srv = test_server();
    for (length, expected) in [("", 501), ("Content-Length: 0\r\n", 400)] {
        let mut stream = UnixStream::connect(&srv.sock_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(stream, "POST /v1/panes HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n{length}\r\n0\r\n\r\n").unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(
            response.starts_with(&format!("HTTP/1.1 {expected} ")),
            "{}",
            response
        );
    }
}

fn create_sleeping_pane(srv: &TestServer) -> PaneId {
    let (status, body) = http_request(
        &srv.sock_path,
        "POST",
        "/v1/panes",
        Some(r#"{"command":["sleep","30"],"closeOnExit":false}"#),
    );
    assert_eq!(status, 201);
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    created["pane"]["id"].as_str().unwrap().parse().unwrap()
}

#[test]
fn websocket_closes_if_pane_was_deleted_before_subscription() {
    let srv = test_server();
    let id = create_sleeping_pane(srv);
    // Keep the same pane reference the upgrade acquired before writing 101.
    let pane = smol::block_on(run_on_main_thread(move || async move {
        Ok(Mux::get().get_pane(id).unwrap())
    }))
    .unwrap();
    let path = format!("/v1/panes/{id}?force=true");
    assert_eq!(http_request(&srv.sock_path, "DELETE", &path, None).0, 204);

    let socket = srv.sock_path.with_extension("upgraded");
    let listener = wezterm_uds::UnixListener::bind(&socket).unwrap();
    let mut client = TestWsClient {
        stream: UnixStream::connect(&socket).unwrap(),
        buf: Vec::new(),
        pos: 0,
    };
    client.set_read_timeout(Some(Duration::from_secs(5)));
    let stream = smol::Async::new(listener.accept().unwrap().0).unwrap();
    let server = smol::spawn(handle_pane_websocket(stream, Vec::new(), id, pane));
    let (opcode, payload) = client
        .recv_frame()
        .expect("expected Close before initial frame");
    assert_eq!(opcode, WS_OPCODE_CLOSE);
    assert_eq!(u16::from_be_bytes([payload[0], payload[1]]), 1000);
    smol::block_on(server).unwrap();
}

#[test]
fn rejects_invalid_client_frames_with_close_code() {
    let srv = test_server();
    let path = format!("/v1/panes/{}", create_sleeping_pane(srv));
    let mut long_ping = vec![0x89, 0xfe, 0, 126];
    long_ping.resize(4 + 4 + 126, 0);
    for (frame, code) in [
        (vec![0x81, 0], 1002),
        (long_ping, 1002),
        (vec![0xc1, 0x80, 0, 0, 0, 0], 1002),
        (vec![0x09, 0x80, 0, 0, 0, 0], 1002),
        (vec![0x88, 0x81, 0, 0, 0, 0, 0], 1002),
        (vec![0x81, 0x81, 0, 0, 0, 0, 0xff], 1007),
        (vec![0x82, 0xff, 0, 0, 0, 0, 1, 0, 0, 1], 1009),
    ] {
        let mut ws = TestWsClient::connect(&srv.sock_path, &format!("{path}/ws"));
        ws.stream.write_all(&frame).unwrap();
        loop {
            let (opcode, payload) = ws.recv_frame().expect("expected Close");
            if opcode == WS_OPCODE_TEXT {
                // The initial render and GUI attachment notifications can precede Close.
                let event: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                assert!(
                    matches!(event["type"].as_str(), Some("frame" | "shared")),
                    "{}",
                    event
                );
                continue;
            }
            assert_eq!(opcode, WS_OPCODE_CLOSE, "frame {:?}", frame);
            assert_eq!(u16::from_be_bytes([payload[0], payload[1]]), code);
            break;
        }
    }
    assert_eq!(
        http_request(
            &srv.sock_path,
            "DELETE",
            &format!("{path}?force=true"),
            None
        )
        .0,
        204
    );
}

#[test]
fn rfc6455_accept_vector_and_frame_roundtrip() {
    // RFC 6455 Section 4.2.2 test vector
    assert_eq!(
        compute_ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );

    // Fragmented masked text frame + ping roundtrip
    let mut wire = Vec::new();
    let mask = [0xAA, 0xBB, 0xCC, 0xDD];
    // Fragment 1: FIN=0, opcode=TEXT, "hel"
    wire.push(0x01);
    wire.push(0x80 | 3);
    wire.extend_from_slice(&mask);
    for (i, b) in b"hel".iter().enumerate() {
        wire.push(b ^ mask[i & 3]);
    }
    // Interleaved Ping: FIN=1, opcode=PING, "hi"
    wire.push(0x80 | WS_OPCODE_PING);
    wire.push(0x80 | 2);
    wire.extend_from_slice(&mask);
    for (i, b) in b"hi".iter().enumerate() {
        wire.push(b ^ mask[i & 3]);
    }
    // Fragment 2: FIN=1, opcode=CONT, "lo"
    wire.push(0x80 | WS_OPCODE_CONT);
    wire.push(0x80 | 2);
    wire.extend_from_slice(&mask);
    for (i, b) in b"lo".iter().enumerate() {
        wire.push(b ^ mask[i & 3]);
    }

    smol::block_on(async {
        let mut reader = WsFrameReader::new(futures::io::Cursor::new(Vec::<u8>::new()), wire);
        assert_eq!(
            reader.read_message().await.unwrap(),
            WsMessage::Ping(b"hi".to_vec())
        );
        assert_eq!(
            reader.read_message().await.unwrap(),
            WsMessage::Text("hello".to_string())
        );
    });
}

fn rows_text(rows: &serde_json::Value) -> String {
    let mut out = String::new();
    if let Some(arr) = rows.as_array() {
        for row in arr {
            if let Some(runs) = row.get(2).and_then(|v| v.as_array()) {
                for run in runs {
                    if let Some(t) = run.get(0).and_then(|v| v.as_str()) {
                        out.push_str(t);
                    }
                }
            }
            out.push('\n');
        }
    }
    out
}

#[test]
fn ws_frame_encoding_deltas_and_palette_overrides() {
    let srv = test_server();
    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-encode",
        "closeOnExit": false,
        "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

    let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
    let init = ws.recv_json().unwrap();
    assert_eq!(init["type"], "frame");
    assert_eq!(init["full"], true);
    assert_eq!(init["cols"], 80);
    assert_eq!(init["rows"], 24);
    assert_eq!(init["altScreen"], false);
    assert_eq!(init["reverseVideo"], false);
    assert_eq!(init["mouseMode"], "none");
    assert!(init["paletteOverrides"].is_null());
    ws.ack(init["seqno"].as_u64().unwrap());

    // Print styled ASCII, TrueColor, PaletteIndex, CJK wide char, block element U+2588, and OSC 11/4 palette override.
    ws.send_json(&serde_json::json!({
        "type": "text",
        "data": "printf '\\033[1;3;4;38;2;18;52;86;48;5;196mHELLO\\033[0m漢█\\033]11;#112233\\007\\033]4;1;#aa00bb\\007\\n'\n"
    }));

    let mut saw_styled = false;
    let mut saw_wide = false;
    let mut saw_block = false;
    let mut saw_palette = false;
    let mut saw_delta = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(saw_styled && saw_wide && saw_block && saw_palette) {
        let v = ws.recv_json().unwrap();
        if v["type"] == "frame" {
            ws.ack(v["seqno"].as_u64().unwrap());
            if v["full"] == false {
                saw_delta = true;
            }
            if let Some(pal) = v.get("paletteOverrides").and_then(|p| p.as_object()) {
                if pal.get("background").and_then(|b| b.as_str()) == Some("#112233")
                    && pal
                        .get("colors")
                        .and_then(|c| c.get("1"))
                        .and_then(|c| c.as_str())
                        == Some("#aa00bb")
                {
                    saw_palette = true;
                }
            }
            if let Some(changed) = v["changed"].as_array() {
                for row in changed {
                    if let Some(runs) = row.get(2).and_then(|r| r.as_array()) {
                        for run in runs {
                            let arr = run.as_array().unwrap();
                            // Coalesced styled ASCII run: 4-tuple [text, fg, bg, flags]
                            if arr.len() == 4
                                && arr[0] == "HELLO"
                                && arr[1] == (0x0100_0000 | (18 << 16) | (52 << 8) | 86)
                                && arr[2] == 196
                                && arr[3] == (1 | 2 | 8)
                            {
                                saw_styled = true;
                            }
                            // Wide CJK cell: 5-tuple [text, fg, bg, flags, width=2]
                            if arr.len() == 5 && arr[0] == "漢" && arr[4] == 2 {
                                saw_wide = true;
                            }
                            // Unicode Block Element U+2588: 5-tuple [text, fg, bg, flags, width=1]
                            if arr.len() == 5 && arr[0] == "█" && arr[4] == 1 {
                                saw_block = true;
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(saw_delta, "expected incremental full=false delta frame");
    assert!(
        saw_styled,
        "expected coalesced styled TrueColor/Palette ASCII run"
    );
    assert!(saw_wide, "expected 5-tuple wide CJK cell");
    assert!(saw_block, "expected 5-tuple block element cell");
    assert!(saw_palette, "expected OSC 4/11 paletteOverrides");

    drop(ws);
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn ws_ack_seqno_flood_coalescing() {
    let srv = test_server();
    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-flood",
        "closeOnExit": false,
        "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

    let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
    let init = ws.recv_json().unwrap();
    assert_eq!(init["type"], "frame");
    // Intentionally do NOT ack `init` (in_flight == 1).

    // Trigger a large flood followed by a tail marker.
    ws.send_json(&serde_json::json!({
        "type": "text",
        "data": "seq 1 25000; echo FLOOD_TAIL_MARKER_999\n"
    }));

    // Server may send at most 1 more frame (bringing in_flight to MAX_IN_FLIGHT_FRAMES = 2),
    // then must pause and drop intermediate frames until acked.
    let second = loop {
        let event = ws.recv_json().unwrap();
        if event["type"] == "frame" {
            break event;
        }
    };
    let second_seqno = second["seqno"].as_u64().unwrap();

    // Wait until the PTY has finished printing FLOOD_TAIL_MARKER_999.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut tail_ready = false;
    while Instant::now() < deadline {
        let (st, txt_body) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/panes/{}/text?scope=screen", pane_id),
            None,
        );
        assert_eq!(st, 200);
        let parsed: serde_json::Value = serde_json::from_str(&txt_body).unwrap();
        if parsed["text"]
            .as_str()
            .unwrap_or("")
            .contains("FLOOD_TAIL_MARKER_999")
        {
            tail_ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(tail_ready, "expected FLOOD_TAIL_MARKER_999 on screen");

    // Verify no third unacked `frame` was pushed while in_flight == 2.
    ws.set_read_timeout(Some(Duration::from_millis(250)));
    while let Some(v) = ws.recv_json() {
        assert_ne!(
            v["type"], "frame",
            "server must not push >2 unacked frames during flood, got: {}",
            v
        );
    }
    ws.set_read_timeout(Some(Duration::from_secs(10)));

    // Ack up to second_seqno -> server must deliver coalesced frame containing tail marker!
    ws.ack(second_seqno);
    let mut saw_tail = rows_text(&second["changed"]).contains("FLOOD_TAIL_MARKER_999");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !saw_tail {
        let v = ws.recv_json().unwrap();
        if v["type"] == "frame" {
            ws.ack(v["seqno"].as_u64().unwrap());
            if rows_text(&v["changed"]).contains("FLOOD_TAIL_MARKER_999") {
                saw_tail = true;
            }
        }
    }
    assert!(
        saw_tail,
        "expected coalesced frame with FLOOD_TAIL_MARKER_999 after ack"
    );

    drop(ws);
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn ws_get_lines_scrollback_and_initial_prefetch() {
    let srv = test_server();
    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-scrollback",
        "closeOnExit": false,
        "command": ["/bin/sh", "-c", "i=1; while [ $i -le 120 ]; do printf 'SCROLL_ROW_%03d\\n' $i; i=$((i+1)); done; sleep 30"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

    // Wait until all 120 lines are in the terminal model.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut ready = false;
    while Instant::now() < deadline {
        let (st, txt) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/panes/{}/text?scope=screen", pane_id),
            None,
        );
        assert_eq!(st, 200);
        if txt.contains("SCROLL_ROW_120") {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(ready, "expected SCROLL_ROW_120 to be rendered");

    // Attach WS -> initial full frame MUST be followed immediately by 64-row scrollback prefetch.
    let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
    let init = ws.recv_json().unwrap();
    assert_eq!(init["type"], "frame");
    assert_eq!(init["full"], true);
    let physical_top = init["physicalTop"].as_i64().unwrap();
    let scrollback_top = init["scrollbackTop"].as_i64().unwrap();
    assert!(physical_top - scrollback_top >= 64);

    let prefetch = ws.recv_json().unwrap();
    assert_eq!(prefetch["type"], "lines");
    let prefetched_rows = prefetch["rows"].as_array().unwrap();
    assert_eq!(prefetched_rows.len(), 64);
    assert_eq!(prefetch["start"].as_i64().unwrap(), physical_top - 64);

    // Request getLines for earliest scrollback with count > 256 (clamped to <= 256).
    ws.send_json(&serde_json::json!({
        "type": "getLines",
        "start": scrollback_top,
        "count": 500
    }));
    let resp = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| v["type"] == "lines");
    assert_eq!(resp["start"].as_i64().unwrap(), scrollback_top);
    assert!(resp["rows"].as_array().unwrap().len() <= 256);
    assert!(rows_text(&resp["rows"]).contains("SCROLL_ROW_001"));

    drop(ws);
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn ws_alt_screen_and_reverse_video_force_full_frame() {
    let srv = test_server();
    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-alt",
        "closeOnExit": false,
        "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

    let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
    let init = ws.recv_json().unwrap();
    assert_eq!(init["altScreen"], false);
    ws.ack(init["seqno"].as_u64().unwrap());

    // Enter alt screen -> must push full=true with altScreen=true.
    ws.send_json(&serde_json::json!({
        "type": "text",
        "data": "printf '\\033[?1049h\\033[HALT_SCREEN_LINE'\n"
    }));
    let alt_frame = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["altScreen"] == true
    });
    assert_eq!(alt_frame["full"], true);
    assert_eq!(alt_frame["changed"].as_array().unwrap().len(), 24);

    // Leave alt screen -> must push full=true with altScreen=false.
    ws.send_json(&serde_json::json!({
        "type": "text",
        "data": "printf '\\033[?1049l'\n"
    }));
    let main_frame = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["altScreen"] == false
    });
    assert_eq!(main_frame["full"], true);

    // Toggle reverse video -> must push full=true with reverseVideo=true.
    ws.send_json(&serde_json::json!({
        "type": "text",
        "data": "printf '\\033[?5h'\n"
    }));
    let rev_frame = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["reverseVideo"] == true
    });
    assert_eq!(rev_frame["full"], true);

    drop(ws);
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn ws_key_text_paste_mouse_and_ctrl_d_exit_ordering() {
    let srv = test_server();
    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-input",
        "closeOnExit": true,
        "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

    let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
    let init = ws.recv_json().unwrap();
    assert_eq!(init["type"], "frame");
    assert_eq!(init["status"], "running");
    assert_eq!(init["closeOnExit"], true);
    assert_eq!(init["userInputSent"], false);
    ws.ack(init["seqno"].as_u64().unwrap());

    // 1. Test `paste` + `key` (Enter).
    ws.send_json(&serde_json::json!({"type": "paste", "data": "echo PASTE_AND_KEY_OK"}));
    ws.send_json(&serde_json::json!({"type": "key", "code": "Enter", "key": "Enter"}));
    let _ = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && rows_text(&v["changed"]).contains("PASTE_AND_KEY_OK")
    });

    // 2. Test `mouse` reporting (enable SGR mouse tracking, check mouseMode="click", send press).
    ws.send_json(&serde_json::json!({
        "type": "text",
        "data": "printf '\\033[?1000;1006h'; stty -icanon -echo min 9 time 20; dd bs=9 count=1 2>/dev/null | od -An -tx1; stty sane; printf '\\033[?1000;1006l'\n"
    }));
    let _ = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["mouseMode"] == "click"
    });
    ws.send_json(&serde_json::json!({
        "type": "mouse",
        "kind": "press",
        "button": "left",
        "col": 4,
        "row": 2
    }));
    // SGR press at (col=4,row=2) is `\x1b[<0;5;3M` (hex 1b 5b 3c 30 3b 35 3b 33 4d).
    let mouse_frame = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && rows_text(&v["changed"]).contains("1b 5b 3c 30")
    });
    // Wait for shell to re-disable mouse tracking if not already coalesced into mouse_frame.
    if mouse_frame["mouseMode"] != "none" {
        let _ = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
            v["type"] == "frame" && v["mouseMode"] == "none"
        });
    }

    // 3. Install EXIT trap to verify final dirty frame is flushed BEFORE `exit` on Ctrl+D.
    ws.send_json(&serde_json::json!({
        "type": "text",
        "data": "trap 'echo FINAL_EXIT_FRAME_777' EXIT; printf '\\033[2J\\033[HREADY_FOR_EOF\\n'\n"
    }));
    let _ = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && rows_text(&v["changed"]).contains("READY_FOR_EOF")
    });

    // Send Ctrl+D via `key` message.
    ws.send_json(&serde_json::json!({
        "type": "key",
        "code": "KeyD",
        "key": "d",
        "ctrl": true
    }));

    let mut saw_final_frame_before_exit = false;
    let mut exit_msg: Option<serde_json::Value> = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let v = ws.recv_json().expect("ws frame waiting for exit");
        if v["type"] == "frame" {
            ws.ack(v["seqno"].as_u64().unwrap());
            if rows_text(&v["changed"]).contains("FINAL_EXIT_FRAME_777") {
                saw_final_frame_before_exit = true;
            }
        } else if v["type"] == "exit" {
            exit_msg = Some(v);
            break;
        }
    }
    assert!(
        saw_final_frame_before_exit,
        "final dirty frame with FINAL_EXIT_FRAME_777 must arrive BEFORE exit message"
    );
    let exit_msg = exit_msg.expect("expected exit message after Ctrl+D");
    assert_eq!(exit_msg["exitCode"], 0);
    assert_eq!(exit_msg["closeOnExit"], true);
    assert_eq!(exit_msg["userInputSent"], true);

    // 4. Close WS; pane should auto-close cleanly.
    drop(ws);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut removed = false;
    while Instant::now() < deadline {
        let (st, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
        assert_eq!(st, 200);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        if !list["panes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == pane_id)
        {
            removed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        removed,
        "expected closeOnExit pane to be removed after WS disconnect"
    );
}

#[test]
fn api_socket_permissions_and_lock() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("secure-dir");
    let sock = dir.join("api.sock");

    let listener = ApiListener::bind(&sock).unwrap();
    let dir_mode = dir.symlink_metadata().unwrap().permissions().mode() & 0o777;
    let sock_mode = sock.symlink_metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(sock_mode, 0o600);

    // Second bind fails because flock + live socket are held.
    assert!(ApiListener::bind(&sock).is_err());
    drop(listener);

    // Stale socket is cleanly replaced.
    let listener2 = ApiListener::bind(&sock).unwrap();
    drop(listener2);
}

#[test]
fn api_health_crud_and_text_endpoint() {
    let srv = test_server();

    let (status, body) = http_request(&srv.sock_path, "GET", "/v1/health", None);
    assert_eq!(status, 200);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], true);

    let create_body = serde_json::json!({
        "cwd": "/tmp",
        "cols": 90,
        "rows": 30,
        "workspace": "agibot-crud",
        "closeOnExit": false,
        "command": ["/bin/sh", "-c", "printf 'LINE_ONE\\nLINE_TWO\\n'; sleep 30"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201, "POST /v1/panes body: {}", body);
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane_id = created["pane"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["pane"]["workspace"], "agibot-crud");
    assert_eq!(created["pane"]["cols"], 90);
    assert_eq!(created["pane"]["rows"], 30);
    assert_eq!(created["pane"]["closeOnExit"], false);
    assert_eq!(created["pane"]["status"], "running");

    // GET /v1/panes lists our new pane.
    let (status, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
    assert_eq!(status, 200);
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(list["panes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["id"] == pane_id));

    // Poll GET /v1/panes/:id/text until output appears.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_text = false;
    while Instant::now() < deadline {
        let (st, txt_body) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/panes/{}/text?scope=all", pane_id),
            None,
        );
        assert_eq!(st, 200);
        let parsed: serde_json::Value = serde_json::from_str(&txt_body).unwrap();
        assert!(parsed["semanticZones"].is_array());
        let txt = parsed["text"].as_str().unwrap_or("");
        if txt.contains("LINE_ONE") && txt.contains("LINE_TWO") {
            saw_text = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(saw_text, "expected LINE_ONE and LINE_TWO in /text");

    // DELETE /v1/panes/:id?force=true removes the pane.
    let (status, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id),
        None,
    );
    assert_eq!(status, 204);

    let (status, _) = http_request(
        &srv.sock_path,
        "GET",
        &format!("/v1/panes/{}/text", pane_id),
        None,
    );
    assert_eq!(status, 404);
}

#[test]
fn early_crash_is_retained_until_deleted() {
    let srv = test_server();
    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-crash",
        "closeOnExit": true,
        "command": ["/bin/sh", "-c", "echo STARTUP_CRASH_ERR; exit 42"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

    // Wait until pane transitions to exited with exitCode 42 and stays retained.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_exited = false;
    while Instant::now() < deadline {
        let (st, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
        assert_eq!(st, 200);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        if let Some(p) = list["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pane_id)
        {
            if p["status"] == "exited" {
                assert_eq!(p["exitCode"], 42);
                assert_eq!(p["userInputSent"], false);
                saw_exited = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        saw_exited,
        "early crash pane should be retained in exited state"
    );

    // Attaching via WS delivers the crash output and exitCode=42 in initial full frame.
    let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
    let frame = ws.recv_json().unwrap();
    assert_eq!(frame["type"], "frame");
    assert_eq!(frame["full"], true);
    assert_eq!(frame["status"], "exited");
    assert_eq!(frame["exitCode"], 42);
    assert_eq!(frame["userInputSent"], false);
    assert!(rows_text(&frame["changed"]).contains("STARTUP_CRASH_ERR"));
    drop(ws);

    // Explicit DELETE removes it.
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}", pane_id),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn delete_returns_409_when_foreground_job_active_and_force_overrides() {
    let srv = test_server();
    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-fg",
        "closeOnExit": true,
        "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

    let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
    let init = ws.recv_json().unwrap();
    ws.ack(init["seqno"].as_u64().unwrap());
    ws.send_json(&serde_json::json!({"type": "text", "data": "sleep 30\n"}));

    srv.wait_for_sleep(&pane_id);

    // DELETE without force -> 409 Conflict with foreground info.
    let (st, conflict_body) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}", pane_id),
        None,
    );
    assert_eq!(st, 409, "expected 409, got {} {}", st, conflict_body);
    let conflict: serde_json::Value = serde_json::from_str(&conflict_body).unwrap();
    assert!(conflict["foreground"]["pid"].as_u64().unwrap() > 0);
    assert_eq!(conflict["foreground"]["name"], "sleep");

    // DELETE with ?force=true -> 204 No Content.
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id),
        None,
    );
    assert_eq!(st, 204);
    drop(ws);
}

#[test]
fn shared_with_gui_resize_policy_and_restore_on_disconnect() {
    let srv = test_server();
    let _guard = srv.gui_lock.lock().unwrap();

    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-resize",
        "closeOnExit": false,
        "command": ["/bin/sh", "-c", "sleep 30"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

    // Register a mock native wezterm-gui client in Mux.
    let client_id = Arc::new(ClientId::new());
    let cid_reg = Arc::clone(&client_id);
    smol::block_on(run_on_main_thread(move || async move {
        Mux::get().register_client(cid_reg);
        Ok(())
    }))
    .unwrap();

    let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
    let init = ws.recv_json().unwrap();
    assert_eq!(init["type"], "frame");
    assert_eq!(init["sharedWithGui"], true);
    assert_eq!(init["cols"], 80);
    assert_eq!(init["rows"], 24);
    ws.ack(init["seqno"].as_u64().unwrap());

    // Non-forced resize is ignored while GUI is connected.
    ws.send_text(&serde_json::json!({"type": "resize", "cols": 110, "rows": 35}).to_string());
    let _ = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["full"] == true && v["cols"] == 80 && v["rows"] == 24
    });
    let (_, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane = list["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == pane_id)
        .unwrap();
    assert_eq!(pane["cols"], 80);
    assert_eq!(pane["rows"], 24);

    // Forced resize succeeds and pushes a full resized `frame`.
    ws.send_text(
        &serde_json::json!({"type": "resize", "cols": 110, "rows": 35, "force": true}).to_string(),
    );
    let resized = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["full"] == true && v["cols"] == 110 && v["rows"] == 35
    });
    assert_eq!(resized["cols"], 110);

    // Disconnecting the WS client restores the GUI client's cached 80x24 size!
    drop(ws);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut restored = false;
    while Instant::now() < deadline {
        let (_, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        if let Some(p) = list["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pane_id)
        {
            if p["cols"] == 80 && p["rows"] == 24 {
                restored = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        restored,
        "expected GUI size 80x24 to be restored on WS disconnect"
    );

    // Cleanup mock GUI client and pane.
    smol::block_on(run_on_main_thread(move || async move {
        Mux::get().unregister_client(&client_id);
        Ok(())
    }))
    .unwrap();
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id),
        None,
    );
    assert_eq!(st, 204);
}

struct MockGuiClient {
    id: Arc<ClientId>,
    unregistered: bool,
}

impl MockGuiClient {
    fn register() -> Self {
        let id = Arc::new(ClientId::new());
        let cid = Arc::clone(&id);
        smol::block_on(run_on_main_thread(move || async move {
            Mux::get().register_client(cid);
            Ok(())
        }))
        .unwrap();
        Self {
            id,
            unregistered: false,
        }
    }

    fn unregister(mut self) {
        self.unregister_inner();
    }

    fn unregister_inner(&mut self) {
        if !self.unregistered {
            self.unregistered = true;
            let cid = Arc::clone(&self.id);
            let _ = smol::block_on(run_on_main_thread(move || async move {
                Mux::get().unregister_client(&cid);
                Ok(())
            }));
        }
    }
}

impl Drop for MockGuiClient {
    fn drop(&mut self) {
        self.unregister_inner();
    }
}

fn recv_ws_json_matching(
    ws: &mut TestWsClient,
    timeout: Duration,
    pred: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let (op, data) = ws.recv_frame().expect("ws frame");
        if op == WS_OPCODE_TEXT {
            let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
            if v["type"] == "frame" {
                if let Some(seq) = v["seqno"].as_u64() {
                    ws.ack(seq);
                }
            }
            if pred(&v) {
                return v;
            }
        }
    }
    panic!("timed out waiting for matching WS JSON frame");
}

fn send_session_pdu(
    handler: &mut crate::sessionhandler::SessionHandler,
    pdu: codec::Pdu,
    serial: u64,
    rx: &smol::channel::Receiver<codec::DecodedPdu>,
) -> codec::Pdu {
    handler.process_one(codec::DecodedPdu { pdu, serial });
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let decoded = smol::block_on(rx.recv()).expect("sessionhandler response");
        if decoded.serial == serial {
            return decoded.pdu;
        }
    }
    panic!(
        "timed out waiting for SessionHandler response for serial {}",
        serial
    );
}

#[test]
fn ws_dynamic_clients_changed_and_rejected_resize_resync() {
    let srv = test_server();
    let _guard = srv.gui_lock.lock().unwrap();

    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-clients-changed",
        "closeOnExit": false,
        "command": ["/bin/sh", "-c", "sleep 30"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane_id = created["pane"]["id"].as_str().unwrap().to_string();

    // Connect WS while no GUI client is attached -> sharedWithGui: false.
    let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
    let init = ws.recv_json().unwrap();
    assert_eq!(init["type"], "frame");
    assert_eq!(init["sharedWithGui"], false);
    ws.ack(init["seqno"].as_u64().unwrap());

    // Register first GUI client -> false -> true transition pushes `shared: true`.
    let gui1 = MockGuiClient::register();
    let ev = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| v["type"] == "shared");
    assert_eq!(ev["sharedWithGui"], true);

    // Rejected non-forced resize pushes `shared: true` + full `frame` (80x24).
    ws.send_text(&serde_json::json!({"type": "resize", "cols": 110, "rows": 35}).to_string());
    let rej_shared =
        recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| v["type"] == "shared");
    assert_eq!(rej_shared["sharedWithGui"], true);
    let rej_frame = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["full"] == true
    });
    assert_eq!(rej_frame["cols"], 80);
    assert_eq!(rej_frame["rows"], 24);

    // Forced resize stashes 80x24 and resizes pane to 110x35.
    ws.send_text(
        &serde_json::json!({"type": "resize", "cols": 110, "rows": 35, "force": true}).to_string(),
    );
    let forced_frame = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["full"] == true && v["cols"] == 110 && v["rows"] == 35
    });
    assert_eq!(forced_frame["cols"], 110);

    // Second GUI client attaches (true -> true) and first detaches (true -> true):
    // neither should emit a `shared: false` transition.
    let gui2 = MockGuiClient::register();
    gui1.unregister();

    // Last GUI client detaches (true -> false) -> pushes `shared: false` and clears saved_gui_size.
    gui2.unregister();
    let ev = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| v["type"] == "shared");
    assert_eq!(ev["sharedWithGui"], false);

    // A new viewer must be able to restore the new GUI size while ws stays connected.
    let gui3 = MockGuiClient::register();
    let ev = recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| v["type"] == "shared");
    assert_eq!(ev["sharedWithGui"], true);
    let mut other = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{pane_id}/ws"));
    other.send_json(&serde_json::json!({"type":"resize", "cols":95, "rows":28, "force":true}));
    recv_ws_json_matching(&mut other, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["cols"] == 95 && v["rows"] == 28
    });
    other.disconnect();
    assert_eq!(srv.pane(&pane_id)["cols"], 110);
    ws.disconnect();
    let pane = srv.pane(&pane_id);
    assert_eq!(pane["cols"], 110);
    assert_eq!(pane["rows"], 35);

    gui3.unregister();
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn pdu_resize_clears_stale_saved_gui_size() {
    let srv = test_server();
    let _guard = srv.gui_lock.lock().unwrap();

    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-pdu-resize",
        "closeOnExit": false,
        "command": ["/bin/sh", "-c", "sleep 30"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane_id_str = created["pane"]["id"].as_str().unwrap().to_string();
    let pane_id: PaneId = pane_id_str.parse().unwrap();

    let gui = MockGuiClient::register();
    let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id_str));
    let init = ws.recv_json().unwrap();
    ws.ack(init["seqno"].as_u64().unwrap());

    // Forced web resize stashes 80x24 and resizes pane to 110x35.
    ws.send_text(
        &serde_json::json!({"type": "resize", "cols": 110, "rows": 35, "force": true}).to_string(),
    );
    recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["full"] == true && v["cols"] == 110 && v["rows"] == 35
    });

    // GUI resizes pane via Pdu::Resize to 100x30 -> clears stale 80x24 saved_gui_size.
    let tab_id = smol::block_on(run_on_main_thread(move || async move {
        let (_, _, tab_id) = Mux::get()
            .resolve_pane_id(pane_id)
            .ok_or_else(|| anyhow!("missing tab for pane {}", pane_id))?;
        Ok(tab_id)
    }))
    .unwrap();

    let (pdu_tx, pdu_rx) = smol::channel::unbounded();
    let mut handler = crate::sessionhandler::SessionHandler::new(
        crate::sessionhandler::PduSender::new(move |decoded| {
            let _ = pdu_tx.send_blocking(decoded);
            Ok(())
        }),
    );
    let resp = send_session_pdu(
        &mut handler,
        codec::Pdu::Resize(codec::Resize {
            containing_tab_id: tab_id,
            pane_id,
            size: TerminalSize {
                rows: 30,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
                dpi: 96,
            },
        }),
        1,
        &pdu_rx,
    );
    assert!(matches!(resp, codec::Pdu::UnitResponse(_)));

    // WS observes the GUI's new 100x30 size via full frame.
    recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["full"] == true && v["cols"] == 100 && v["rows"] == 30
    });

    // Disconnecting WS must NOT revert to stale 80x24.
    ws.disconnect();
    let pane = srv.pane(&pane_id_str);
    assert_eq!(pane["cols"], 100);
    assert_eq!(pane["rows"], 30);

    gui.unregister();
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id_str),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn pdu_send_key_down_and_paste_reclaim_saved_gui_size() {
    let srv = test_server();
    let _guard = srv.gui_lock.lock().unwrap();

    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-pdu-key",
        "closeOnExit": false,
        "command": ["/bin/sh", "-c", "sleep 30"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane_id_str = created["pane"]["id"].as_str().unwrap().to_string();
    let pane_id: PaneId = pane_id_str.parse().unwrap();

    let gui = MockGuiClient::register();
    let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id_str));
    let init = ws.recv_json().unwrap();
    ws.ack(init["seqno"].as_u64().unwrap());

    // Forced web resize stashes 80x24 and resizes pane to 110x35.
    ws.send_text(
        &serde_json::json!({"type": "resize", "cols": 110, "rows": 35, "force": true}).to_string(),
    );
    recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["full"] == true && v["cols"] == 110 && v["rows"] == 35
    });

    let (pdu_tx, pdu_rx) = smol::channel::unbounded();
    let mut handler = crate::sessionhandler::SessionHandler::new(
        crate::sessionhandler::PduSender::new(move |decoded| {
            let _ = pdu_tx.send_blocking(decoded);
            Ok(())
        }),
    );

    // SendMouseEvent must NOT reclaim saved_gui_size.
    let resp = send_session_pdu(
        &mut handler,
        codec::Pdu::SendMouseEvent(codec::SendMouseEvent {
            pane_id,
            event: wezterm_term::MouseEvent {
                kind: wezterm_term::MouseEventKind::Move,
                x: 1,
                y: 1,
                x_pixel_offset: 0,
                y_pixel_offset: 0,
                button: wezterm_term::MouseButton::None,
                modifiers: wezterm_term::KeyModifiers::NONE,
            },
        }),
        1,
        &pdu_rx,
    );
    assert!(matches!(resp, codec::Pdu::UnitResponse(_)));
    let (_, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane = list["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == pane_id_str)
        .unwrap();
    assert_eq!(pane["cols"], 110);
    assert_eq!(pane["rows"], 35);

    // SendKeyDown immediately reclaims saved 80x24 size and notifies WS.
    let resp = send_session_pdu(
        &mut handler,
        codec::Pdu::SendKeyDown(codec::SendKeyDown {
            pane_id,
            event: termwiz::input::KeyEvent {
                key: termwiz::input::KeyCode::Char('a'),
                modifiers: termwiz::input::Modifiers::NONE,
            },
            input_serial: codec::InputSerial::empty(),
        }),
        2,
        &pdu_rx,
    );
    assert!(matches!(resp, codec::Pdu::UnitResponse(_)));
    recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["full"] == true && v["cols"] == 80 && v["rows"] == 24
    });

    // Forced web resize again to 115x32, then SendPaste also reclaims 80x24.
    ws.send_text(
        &serde_json::json!({"type": "resize", "cols": 115, "rows": 32, "force": true}).to_string(),
    );
    recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["full"] == true && v["cols"] == 115 && v["rows"] == 32
    });

    let resp = send_session_pdu(
        &mut handler,
        codec::Pdu::SendPaste(codec::SendPaste {
            pane_id,
            data: "hi".to_string(),
        }),
        3,
        &pdu_rx,
    );
    assert!(matches!(resp, codec::Pdu::UnitResponse(_)));
    recv_ws_json_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["full"] == true && v["cols"] == 80 && v["rows"] == 24
    });

    drop(ws);
    gui.unregister();
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id_str),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn forced_resize_split_protection_and_last_viewer_restore() {
    let srv = test_server();
    let _guard = srv.gui_lock.lock().unwrap();

    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-split-multi",
        "closeOnExit": false,
        "command": ["/bin/sh", "-c", "sleep 30"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane_id_str = created["pane"]["id"].as_str().unwrap().to_string();
    let pane_id: PaneId = pane_id_str.parse().unwrap();

    let gui = MockGuiClient::register();

    // Two WS viewers both force-resize the pane: restore only when the LAST disconnects.
    let mut ws1 = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id_str));
    let init1 = ws1.recv_json().unwrap();
    ws1.ack(init1["seqno"].as_u64().unwrap());
    let mut ws2 = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id_str));
    let init2 = ws2.recv_json().unwrap();
    ws2.ack(init2["seqno"].as_u64().unwrap());

    ws1.send_text(
        &serde_json::json!({"type": "resize", "cols": 110, "rows": 35, "force": true}).to_string(),
    );
    recv_ws_json_matching(&mut ws1, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["full"] == true && v["cols"] == 110 && v["rows"] == 35
    });

    ws2.send_text(
        &serde_json::json!({"type": "resize", "cols": 95, "rows": 28, "force": true}).to_string(),
    );
    recv_ws_json_matching(&mut ws2, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["full"] == true && v["cols"] == 95 && v["rows"] == 28
    });

    // First forced-fit viewer disconnects -> pane stays 95x28.
    ws1.disconnect();
    let pane = srv.pane(&pane_id_str);
    assert_eq!(pane["cols"], 95);
    assert_eq!(pane["rows"], 28);

    // Last forced-fit viewer disconnects -> restores original GUI 80x24 size.
    drop(ws2);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut restored = false;
    while Instant::now() < deadline {
        let (_, body) = http_request(&srv.sock_path, "GET", "/v1/panes", None);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        if let Some(p) = list["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pane_id_str)
        {
            if p["cols"] == 80 && p["rows"] == 24 {
                restored = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        restored,
        "expected 80x24 restore after last forced-fit viewer disconnected"
    );

    // Now split the tab so it has 2 panes -> forced resize while shared must be refused!
    let sibling_id = smol::block_on(run_on_main_thread(move || async move {
        let mux = Mux::get();
        let (_, _, tab_id) = mux
            .resolve_pane_id(pane_id)
            .ok_or_else(|| anyhow!("missing tab"))?;
        let tab = mux.get_tab(tab_id).ok_or_else(|| anyhow!("missing tab"))?;
        let domain = mux.default_domain();
        let mut cb =
            CommandBuilder::from_argv(vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()]);
        cb.cwd("/tmp");
        let sibling = domain
            .spawn_pane(
                TerminalSize {
                    rows: 24,
                    cols: 40,
                    pixel_width: 0,
                    pixel_height: 0,
                    dpi: 96,
                },
                Some(cb),
                Some("/tmp".to_string()),
            )
            .await?;
        let sibling_id = sibling.pane_id();
        tab.split_and_insert(
            0,
            mux::tab::SplitRequest {
                direction: mux::tab::SplitDirection::Horizontal,
                target_is_second: true,
                top_level: false,
                size: mux::tab::SplitSize::Percent(50),
            },
            Arc::clone(&sibling),
        )?;
        mux.add_pane(&sibling)?;
        assert_eq!(tab.iter_panes_ignoring_zoom().len(), 2);
        Ok(sibling_id)
    }))
    .unwrap();

    let mut ws3 = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id_str));
    let init3 = ws3.recv_json().unwrap();
    ws3.ack(init3["seqno"].as_u64().unwrap());
    let pre_cols = init3["cols"].as_u64().unwrap();
    let pre_rows = init3["rows"].as_u64().unwrap();

    ws3.send_text(
        &serde_json::json!({"type": "resize", "cols": 120, "rows": 40, "force": true}).to_string(),
    );
    let refused_shared =
        recv_ws_json_matching(&mut ws3, Duration::from_secs(5), |v| v["type"] == "shared");
    assert_eq!(refused_shared["sharedWithGui"], true);
    let refused_frame = recv_ws_json_matching(&mut ws3, Duration::from_secs(5), |v| {
        v["type"] == "frame" && v["full"] == true
    });
    assert_eq!(refused_frame["cols"].as_u64().unwrap(), pre_cols);
    assert_eq!(refused_frame["rows"].as_u64().unwrap(), pre_rows);

    drop(ws3);
    gui.unregister();
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", sibling_id),
        None,
    );
    assert_eq!(st, 204);
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id_str),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn wire_run_ext_undercurl_underline_color_and_hyperlink() {
    let srv = test_server();
    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-run-ext",
        "closeOnExit": false,
        "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let pane_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["pane"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
    let init = ws.recv_json().unwrap();
    ws.ack(init["seqno"].as_u64().unwrap());

    // Emit plain text + curly underline + truecolor underline color + OSC 8 hyperlink (ASCII & wide).
    ws.send_json(&serde_json::json!({
        "type": "text",
        "data": "printf 'PLAIN \\033[4:3m\\033[58:2::255:0:128m\\033]8;;https://example.com/doc\\007LINK漢\\033]8;;\\007\\033[0m\\n'\n"
    }));

    let expected_uc = 0x0100_0000i64 | (255i64 << 16) | 128i64;
    let mut saw_plain = false;
    let mut saw_styled_ascii = false;
    let mut saw_styled_wide = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(saw_plain && saw_styled_ascii && saw_styled_wide) {
        let v = ws.recv_json().unwrap();
        if v["type"] != "frame" {
            continue;
        }
        ws.ack(v["seqno"].as_u64().unwrap());
        if let Some(changed) = v["changed"].as_array() {
            for row in changed {
                let row_arr = row.as_array().unwrap();
                // Plain rows have no 4th images element.
                assert_eq!(row_arr.len(), 3, "expected 3-tuple WireRow without images");
                if let Some(runs) = row_arr[2].as_array() {
                    for run in runs {
                        let arr = run.as_array().unwrap();
                        if arr.len() == 4 && arr[0].as_str().is_some_and(|s| s.contains("PLAIN")) {
                            saw_plain = true;
                        }
                        if arr.len() == 5 && arr[0].as_str() == Some("LINK") && arr[4].is_object() {
                            let flags = arr[3].as_u64().unwrap();
                            assert_ne!(flags & u64::from(mux::wire::STYLE_UNDERLINE), 0);
                            let ext = arr[4].as_object().unwrap();
                            assert_eq!(ext.get("u").and_then(|x| x.as_u64()), Some(3));
                            assert_eq!(ext.get("uc").and_then(|x| x.as_i64()), Some(expected_uc));
                            assert_eq!(
                                ext.get("h").and_then(|x| x.as_str()),
                                Some("https://example.com/doc")
                            );
                            saw_styled_ascii = true;
                        }
                        if arr.len() == 6
                            && arr[0].as_str() == Some("漢")
                            && arr[4].as_u64() == Some(2)
                            && arr[5].is_object()
                        {
                            let ext = arr[5].as_object().unwrap();
                            assert_eq!(ext.get("u").and_then(|x| x.as_u64()), Some(3));
                            assert_eq!(
                                ext.get("h").and_then(|x| x.as_str()),
                                Some("https://example.com/doc")
                            );
                            saw_styled_wide = true;
                        }
                    }
                }
            }
        }
    }

    assert!(saw_plain, "expected plain 4-tuple run with zero overhead");
    assert!(
        saw_styled_ascii,
        "expected StyledText 5-tuple with WireRunExt"
    );
    assert!(
        saw_styled_wide,
        "expected StyledCell 6-tuple with WireRunExt"
    );

    drop(ws);
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn inline_image_placement_and_http_image_endpoint() {
    let srv = test_server();
    // Omit pixelWidth/pixelHeight to verify default cols*8 x rows*16 spawn fix.
    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-images",
        "closeOnExit": false,
        "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let pane_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["pane"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
    let init = ws.recv_json().unwrap();
    ws.ack(init["seqno"].as_u64().unwrap());

    // 2x2 solid red RGBA8 image via Kitty graphics protocol spanning 2 cols x 1 row.
    let rgba: Vec<u8> = vec![
        255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
    ];
    let b64 = BASE64_STANDARD.encode(&rgba);
    let cmd = format!(
        "printf '\\033_Ga=T,i=42,p=7,f=32,s=2,v=2,c=2,r=1;{}\\033\\\\\\n'\n",
        b64
    );
    ws.send_json(&serde_json::json!({ "type": "text", "data": cmd }));

    let mut image_hash: Option<String> = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && image_hash.is_none() {
        let v = ws.recv_json().unwrap();
        if v["type"] != "frame" {
            continue;
        }
        ws.ack(v["seqno"].as_u64().unwrap());
        if let Some(changed) = v["changed"].as_array() {
            for row in changed {
                let row_arr = row.as_array().unwrap();
                if row_arr.len() == 4 {
                    if let Some(imgs) = row_arr[3].as_array() {
                        for img in imgs {
                            if img["imageId"].as_u64() == Some(42) {
                                assert_eq!(img["placementId"].as_u64(), Some(7));
                                assert_eq!(img["cols"].as_u64(), Some(2));
                                let h = img["hash"].as_str().unwrap().to_string();
                                assert_eq!(h.len(), 64);
                                image_hash = Some(h);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    let hash = image_hash.expect("expected 4-tuple WireRow with coalesced WireRowImage");

    // Fetch the image over HTTP and verify PNG payload + private cache headers.
    let (st, hdrs, bytes) =
        http_request_raw(&srv.sock_path, "GET", &format!("/v1/images/{}", hash), None);
    assert_eq!(st, 200);
    assert_eq!(
        hdrs.get("content-type").map(|s| s.as_str()),
        Some("image/png")
    );
    assert_eq!(
        hdrs.get("cache-control").map(|s| s.as_str()),
        Some("private, max-age=3600")
    );
    assert!(
        bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "expected valid PNG header, got {} bytes",
        bytes.len()
    );

    // Invalid hash -> 400; unknown valid hash -> 404.
    let (st_bad, _) = http_request(&srv.sock_path, "GET", "/v1/images/not-valid-hex", None);
    assert_eq!(st_bad, 400);
    let (st_miss, _) = http_request(
        &srv.sock_path,
        "GET",
        &format!("/v1/images/{}", "0".repeat(64)),
        None,
    );
    assert_eq!(st_miss, 404);

    drop(ws);
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn ws_bell_and_live_cwd_in_frame() {
    let srv = test_server();
    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "cwd": "/tmp",
        "workspace": "agibot-bell-cwd",
        "closeOnExit": false,
        "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let pane_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["pane"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut ws = TestWsClient::connect(&srv.sock_path, &format!("/v1/panes/{}/ws", pane_id));
    let init = ws.recv_json().unwrap();
    assert_eq!(init["type"], "frame");
    assert_eq!(
        init["cwd"].as_str().map(|s| s.trim_end_matches('/')),
        Some("/tmp")
    );
    ws.ack(init["seqno"].as_u64().unwrap());

    // Trigger BEL and OSC 7 CWD update.
    ws.send_json(&serde_json::json!({
        "type": "text",
        "data": "printf '\\007\\033]7;file://localhost/var/tmp\\007'\n"
    }));

    let mut saw_bell = false;
    let mut saw_new_cwd = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(saw_bell && saw_new_cwd) {
        let v = ws.recv_json().unwrap();
        if v["type"] == "bell" {
            saw_bell = true;
        } else if v["type"] == "frame" {
            ws.ack(v["seqno"].as_u64().unwrap());
            if v["cwd"].as_str() == Some("/var/tmp") {
                saw_new_cwd = true;
            }
        }
    }
    assert!(saw_bell, "expected WS bell event on Alert::Bell");
    assert!(saw_new_cwd, "expected WS frame with updated cwd /var/tmp");

    drop(ws);
    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn pane_search_endpoint() {
    let srv = test_server();
    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 10,
        "workspace": "agibot-search",
        "closeOnExit": false,
        "command": ["/bin/sh", "-c", "printf 'NeedleOne\\n'; for i in 1 2 3 4 5 6 7 8 9 10 11 12; do echo filler_$i; done; printf 'needleTwo regex9876\\nNEEDLEthree\\nSEARCH_READY\\n'; sleep 30"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let pane_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["pane"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Wait for output to appear.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (st, txt_body) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/panes/{}/text?scope=all", pane_id),
            None,
        );
        assert_eq!(st, 200);
        if txt_body.contains("SEARCH_READY") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for search output"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // Case-insensitive search across scrollback + screen.
    let (st, body) = http_request(
        &srv.sock_path,
        "GET",
        &format!("/v1/panes/{}/search?q=needle", pane_id),
        None,
    );
    assert_eq!(st, 200);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    let matches = json["matches"].as_array().unwrap();
    assert_eq!(
        matches.len(),
        3,
        "expected 3 case-insensitive matches: {json}"
    );
    for m in matches {
        assert!(m["stableRow"].is_i64());
        assert_eq!(m["startCol"].as_u64(), Some(0));
        assert_eq!(m["endCol"].as_u64(), Some(6));
    }

    // Case-sensitive search.
    let (st, body) = http_request(
        &srv.sock_path,
        "GET",
        &format!("/v1/panes/{}/search?q=Needle&case=true", pane_id),
        None,
    );
    assert_eq!(st, 200);
    let matches = serde_json::from_str::<serde_json::Value>(&body).unwrap()["matches"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(matches.len(), 1);

    // Regex search.
    let (st, body) = http_request(
        &srv.sock_path,
        "GET",
        &format!(
            "/v1/panes/{}/search?q=regex%5B0-9%5D%2B&regex=true",
            pane_id
        ),
        None,
    );
    assert_eq!(st, 200);
    let matches = serde_json::from_str::<serde_json::Value>(&body).unwrap()["matches"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["startCol"].as_u64(), Some(10));
    assert_eq!(matches[0]["endCol"].as_u64(), Some(19));

    // Form-encoded multi-word search (`+` decoded as space, like URLSearchParams).
    let (st, body) = http_request(
        &srv.sock_path,
        "GET",
        &format!("/v1/panes/{}/search?q=needleTwo+regex9876", pane_id),
        None,
    );
    assert_eq!(st, 200);
    let matches = serde_json::from_str::<serde_json::Value>(&body).unwrap()["matches"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["startCol"].as_u64(), Some(0));
    assert_eq!(matches[0]["endCol"].as_u64(), Some(19));

    // Limit enforcement.
    let (st, body) = http_request(
        &srv.sock_path,
        "GET",
        &format!("/v1/panes/{}/search?q=filler_&limit=2", pane_id),
        None,
    );
    assert_eq!(st, 200);
    let matches = serde_json::from_str::<serde_json::Value>(&body).unwrap()["matches"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(matches.len(), 2);

    // Error cases: missing q, invalid regex, missing pane.
    let (st, _) = http_request(
        &srv.sock_path,
        "GET",
        &format!("/v1/panes/{}/search", pane_id),
        None,
    );
    assert_eq!(st, 400);
    let (st, _) = http_request(
        &srv.sock_path,
        "GET",
        &format!("/v1/panes/{}/search?q=%5B&regex=true", pane_id),
        None,
    );
    assert_eq!(st, 400);
    let (st, _) = http_request(&srv.sock_path, "GET", "/v1/panes/999999/search?q=abc", None);
    assert_eq!(st, 404);

    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn tree_endpoint_enumerates_workspaces_windows_tabs_and_panes() {
    let srv = test_server();
    let create_body = serde_json::json!({
        "cols": 90,
        "rows": 30,
        "cwd": "/tmp",
        "workspace": "agibot-tree-test",
        "closeOnExit": false,
        "command": ["/bin/sh", "-c", "sleep 30"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let pane_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["pane"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (st, tree_body) = http_request(&srv.sock_path, "GET", "/v1/tree", None);
    assert_eq!(st, 200);
    let tree: serde_json::Value = serde_json::from_str(&tree_body).unwrap();
    let ws = tree["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == "agibot-tree-test")
        .expect("workspace agibot-tree-test in /v1/tree");
    let mut found_pane = None;
    for win in ws["windows"].as_array().unwrap() {
        assert!(win["id"].is_string());
        for tab in win["tabs"].as_array().unwrap() {
            assert!(tab["id"].is_string());
            assert!(tab["title"].is_string());
            for p in tab["panes"].as_array().unwrap() {
                if p["id"] == pane_id {
                    found_pane = Some(p.clone());
                }
            }
        }
    }
    let p = found_pane.expect("pane present in /v1/tree");
    assert_eq!(p["cols"].as_u64(), Some(90));
    assert_eq!(p["rows"].as_u64(), Some(30));
    assert_eq!(p["isActive"].as_bool(), Some(true));
    assert_eq!(p["local"].as_bool(), Some(true));
    assert_eq!(
        p["cwd"].as_str().map(|s| s.trim_end_matches('/')),
        Some("/tmp")
    );
    assert!(p.get("foreground").is_some());

    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn pane_input_endpoint_text_submit_and_key() {
    let srv = test_server();
    let create_body = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "workspace": "agibot-input-api",
        "closeOnExit": false,
        "command": ["/bin/bash", "--norc", "--noprofile", "-i"]
    })
    .to_string();
    let (status, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&create_body));
    assert_eq!(status, 201);
    let pane_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["pane"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Validation errors.
    let (st, _) = http_request(
        &srv.sock_path,
        "POST",
        &format!("/v1/panes/{}/input", pane_id),
        Some("{}"),
    );
    assert_eq!(st, 400);
    let (st, _) = http_request(
        &srv.sock_path,
        "POST",
        &format!("/v1/panes/{}/input", pane_id),
        Some(r#"{"key":"NoSuchKeyName"}"#),
    );
    assert_eq!(st, 400);
    let (st, _) = http_request(
        &srv.sock_path,
        "POST",
        "/v1/panes/999999/input",
        Some(r#"{"text":"hi"}"#),
    );
    assert_eq!(st, 404);

    // Send text + submit=true and verify output + userInputSent.
    let (st, resp) = http_request(
        &srv.sock_path,
        "POST",
        &format!("/v1/panes/{}/input", pane_id),
        Some(r#"{"text":"echo INPUT_API_OK","submit":true}"#),
    );
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&resp).unwrap()["ok"],
        true
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_, txt) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/panes/{}/text", pane_id),
            None,
        );
        if txt.contains("INPUT_API_OK") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for INPUT_API_OK"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    assert_eq!(srv.pane(&pane_id)["userInputSent"], true);

    // Start sleep 30, interrupt with Ctrl+C via key input, then verify shell responds.
    let (st, _) = http_request(
        &srv.sock_path,
        "POST",
        &format!("/v1/panes/{}/input", pane_id),
        Some(r#"{"text":"sleep 30","submit":true}"#),
    );
    assert_eq!(st, 200);
    srv.wait_for_sleep(&pane_id);

    let (st, resp) = http_request(
        &srv.sock_path,
        "POST",
        &format!("/v1/panes/{}/input", pane_id),
        Some(r#"{"key":"c","ctrl":true}"#),
    );
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&resp).unwrap()["ok"],
        true
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while !srv.pane(&pane_id)["foreground"].is_null() {
        assert!(
            Instant::now() < deadline,
            "shell did not regain the foreground"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let (st, _) = http_request(
        &srv.sock_path,
        "POST",
        &format!("/v1/panes/{}/input", pane_id),
        Some(r#"{"text":"printf '%s%s' AFTER_CTRL_ C_API","submit":true}"#),
    );
    assert_eq!(st, 200);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_, txt) = http_request(
            &srv.sock_path,
            "GET",
            &format!("/v1/panes/{}/text", pane_id),
            None,
        );
        if txt.contains("AFTER_CTRL_C_API") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for AFTER_CTRL_C_API"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let (st, _) = http_request(
        &srv.sock_path,
        "DELETE",
        &format!("/v1/panes/{}?force=true", pane_id),
        None,
    );
    assert_eq!(st, 204);
}

#[test]
fn http_request_decodes_form_plus_and_percent() {
    let mut request = &b"GET /?q=hello+world&expr=a%2Bb+c&k+1=v%202 HTTP/1.1\r\n\r\n"[..];
    let q = smol::block_on(read_http_request(&mut request))
        .unwrap()
        .unwrap()
        .query;
    assert_eq!(q.get("q").map(String::as_str), Some("hello world"));
    assert_eq!(q.get("expr").map(String::as_str), Some("a+b c"));
    assert_eq!(q.get("k 1").map(String::as_str), Some("v 2"));
}

#[test]
fn create_pane_rejects_pixel_dimensions_above_u16_max() {
    let srv = test_server();
    let bad_w = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "pixelWidth": 65536
    })
    .to_string();
    let (st, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&bad_w));
    assert_eq!(
        st, 400,
        "expected 400 for pixelWidth > u16::MAX, got {body}"
    );

    let bad_h = serde_json::json!({
        "cols": 80,
        "rows": 24,
        "pixelHeight": 70000
    })
    .to_string();
    let (st, body) = http_request(&srv.sock_path, "POST", "/v1/panes", Some(&bad_h));
    assert_eq!(
        st, 400,
        "expected 400 for pixelHeight > u16::MAX, got {body}"
    );
}
