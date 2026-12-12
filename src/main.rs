//! Example server for the `skelly` library.
//!
//! Two ways to drive the box:
//! - **HTTP play payload** — `POST /play` with `{"steps":[…]}`; plus the console-compatible
//!   `POST /setup`, `POST /speak`, `POST /move`.
//! - **WebSocket stream** — `GET /stream` (Upgrade). Each message is one command
//!   (`setup`/`speak`/`move`/`status`/`close`); each reply is a result with the frames sent and the
//!   box's `BBE1` echo. `speak` carries the TTS text that the Rust side emits through A2DP, so the
//!   audio path is a stream too, not a one-shot.
//!
//! ```bash
//! cargo run -- --port 3102                 # HTTP + WS server
//! cargo run -- --payload play.json        # one-shot: play a file, print the transcript
//! ```

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use skelly_ble::{scan, unhex, Config, Host, Mask, Part, Session, CMD_CA, CMD_C6, CMD_D0, CMD_E0, CMD_E1, CMD_E5, CMD_E6, CMD_FA, CMD_FD, CMD_FE};

mod linux_host;

/// Platform host: the macOS adapter on a Mac, the BlueZ/PulseAudio adapter on Linux.
fn host_for(cfg: &Config) -> Box<dyn Host> {
    #[cfg(target_os = "linux")]
    {
        Box::new(linux_host::LinuxHost::new(&cfg.classic_mac))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Box::new(skelly_ble::MacHost::default_skelly())
    }
}
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

#[derive(Debug, Clone)]
enum Step {
    Setup { fresh_pair: bool },
    Speak { text: String },
    Move { mask: Mask, dwell: Duration },
    Wait { ms: u64 },
    Status,
    Close,
}

fn parse_mask(v: &Value) -> Result<Mask, String> {
    if let Some(n) = v.as_u64() {
        return u8::try_from(n).map(Mask).map_err(|_| format!("mask {n} is not a byte"));
    }
    if let Some(s) = v.as_str() {
        let clean = s.trim().trim_start_matches("0x").trim_start_matches("0X");
        return u8::from_str_radix(clean, 16).map(Mask).map_err(|e| format!("bad mask '{s}': {e}"));
    }
    if let Some(items) = v.as_array() {
        let mut parts = Vec::new();
        for item in items {
            let name = item.as_str().ok_or("mask array entries must be strings")?;
            parts.push(match name.to_lowercase().as_str() {
                "head" => Part::Head,
                "arm" => Part::Arm,
                "torso" | "waist" => Part::Torso,
                other => return Err(format!("unknown part '{other}'")),
            });
        }
        return Ok(Mask::of(&parts));
    }
    Err("mask must be a hex string, a number, or an array of part names".into())
}

fn parse_steps(v: &Value) -> Result<Vec<Step>, String> {
    let steps = v
        .get("steps")
        .and_then(|s| s.as_array())
        .ok_or("payload needs a 'steps' array")?;
    if steps.is_empty() {
        return Err("payload 'steps' is empty".into());
    }
    let mut out = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let op = step
            .get("op")
            .and_then(|o| o.as_str())
            .ok_or_else(|| format!("step {i} has no 'op'"))?;
        match op {
            "setup" => out.push(Step::Setup {
                fresh_pair: step.get("fresh_pair").and_then(|f| f.as_bool()).unwrap_or(false),
            }),
            "speak" => {
                let text = step
                    .get("text")
                    .and_then(|t| t.as_str())
                    .ok_or_else(|| format!("step {i} (speak) has no 'text'"))?
                    .to_string();
                out.push(Step::Speak { text });
            }
            "move" => {
                let mask = parse_mask(step.get("mask").ok_or_else(|| format!("step {i} (move) has no 'mask'"))?)?;
                let dwell_ms = step.get("dwell_ms").and_then(|d| d.as_u64()).unwrap_or(3000);
                out.push(Step::Move { mask, dwell: Duration::from_millis(dwell_ms) });
            }
            "wait" => {
                let ms = step.get("ms").and_then(|m| m.as_u64()).unwrap_or(1000);
                out.push(Step::Wait { ms });
            }
            "status" => out.push(Step::Status),
            "close" => out.push(Step::Close),
            other => return Err(format!("step {i} has unknown op '{other}'")),
        }
    }
    Ok(out)
}

fn cmd_byte(name: &str) -> Option<u8> {
    match name.trim().to_uppercase().as_str() {
        "FD" => Some(CMD_FD),
        "FE" => Some(CMD_FE),
        "CA" => Some(CMD_CA),
        "C6" => Some(CMD_C6),
        "D0" => Some(CMD_D0),
        "E0" => Some(CMD_E0),
        "E1" => Some(CMD_E1),
        "E5" => Some(CMD_E5),
        "E6" => Some(CMD_E6),
        "FA" => Some(CMD_FA),
        _ => None,
    }
}

fn session_json(s: &Session) -> Value {
    let st = s.status();
    json!({
        "ble": st.layers.ble.label(),
        "classic": st.layers.classic.label(),
        "profiles": st.layers.profiles.label(),
        "route": st.layers.route.label(),
        "attested": st.layers.attested.label(),
        "services": st.services.clone(),
        "output": st.output.clone(),
        "audio_bt": st.audio_bt,
    })
}

/// Play a parsed payload on one session. Returns the transcript JSON and the session (if any).
async fn play(steps: &[Step], cfg: Config, existing: Option<Session>) -> (Value, Option<Session>) {
    let mut session = existing;
    let mut results = Vec::new();
    let mut attested = "UNKNOWN".to_string();
    for (i, step) in steps.iter().enumerate() {
        let (op, ok, detail): (&str, bool, String) = match step {
            Step::Setup { fresh_pair } => {
                if session.is_some() {
                    ("setup", true, "session reused (BLE already held)".into())
                } else {
                    let mut c = cfg.clone();
                    c.fresh_pair = *fresh_pair;
                    match Session::open_with(host_for(&c), c).await {
                        Ok(s) => {
                            attested = s.attested().label().to_string();
                            let d = format!("attested={} · {}", s.attested().label(), s.status().labels().iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" · "));
                            session = Some(s);
                            ("setup", true, d)
                        }
                        Err(e) => ("setup", false, e),
                    }
                }
            }
            Step::Speak { text } => match &session {
                Some(s) => match s.speak(text) {
                    Ok(()) => ("speak", true, format!("spoke: {text}")),
                    Err(e) => ("speak", false, e),
                },
                None => ("speak", false, "no session — add a setup step first".into()),
            },
            Step::Move { mask, dwell } => match &mut session {
                Some(s) => match s.move_mask(*mask, *dwell).await {
                    Ok(echo) => (
                        "move",
                        true,
                        format!(
                            "mask {:02X} ({}) · sent {} · live_action={}",
                            echo.mask,
                            echo.label,
                            echo.sent,
                            echo.live_action.map(|m| format!("{m:02X}")).unwrap_or_else(|| "?".into())
                        ),
                    ),
                    Err(e) => ("move", false, e),
                },
                None => ("move", false, "no session — add a setup step first".into()),
            },
            Step::Wait { ms } => {
                tokio::time::sleep(Duration::from_millis(*ms)).await;
                ("wait", true, format!("waited {ms} ms"))
            }
            Step::Status => match &session {
                Some(s) => {
                    attested = s.attested().label().to_string();
                    ("status", true, format!("attested={}", s.attested().label()))
                }
                None => ("status", false, "no session".into()),
            },
            Step::Close => match session.take() {
                Some(mut s) => {
                    s.close().await;
                    ("close", true, "BLE released".into())
                }
                None => ("close", true, "no session to close".into()),
            },
        };
        results.push(json!({ "index": i, "op": op, "ok": ok, "detail": detail }));
    }

    let log = session.as_ref().map(|s| s.log().to_vec()).unwrap_or_default();
    let all_ok = results.iter().all(|r| r["ok"].as_bool().unwrap_or(false));
    let out = json!({
        "ok": all_ok,
        "service": "skelly-example-server",
        "attested": attested,
        "steps": results,
        "log": log,
        "session": session.as_ref().map(session_json),
    });
    (out, session)
}

// ---------------------------------------------------------------------------------------------
// HTTP plumbing
// ---------------------------------------------------------------------------------------------

async fn read_request(stream: &mut TcpStream) -> io::Result<(String, String, String, String)> {
    let mut data = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut header_end = None;
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&tmp[..n]);
        if header_end.is_none() {
            if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos);
            }
        }
        if let Some(pos) = header_end {
            let head = String::from_utf8_lossy(&data[..pos]);
            let cl = head
                .lines()
                .find(|l| l.to_lowercase().starts_with("content-length:"))
                .and_then(|l| l.split(':').nth(1))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if data.len() >= pos + 4 + cl {
                break;
            }
        }
        if data.len() > 256 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&data).to_string();
    let (head, body) = match text.split_once("\r\n\r\n") {
        Some((h, b)) => (h.to_string(), b.to_string()),
        None => (text.clone(), String::new()),
    };
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("").to_string();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    Ok((method, path, body, head))
}

async fn respond(stream: &mut TcpStream, code: u16, value: &Value) -> io::Result<()> {
    let body = value.to_string();
    let head = format!(
        "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: content-type, ngrok-skip-browser-warning\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.flush().await
}

// ---------------------------------------------------------------------------------------------
// WebSocket handshake (manual, so the request headers we already read are not lost)
// ---------------------------------------------------------------------------------------------

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..80 {
            let x = w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16];
            w[i] = x.rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let tmp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b[1] & 0x0F) << 2) | (b[2] >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b[2] & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn ws_accept_key(head: &str) -> Option<String> {
    let key = head
        .lines()
        .find(|l| l.to_lowercase().starts_with("sec-websocket-key:"))
        .and_then(|l| l.split(':').nth(1))
        .map(|v| v.trim().to_string())?;
    let mut data = key.into_bytes();
    data.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    Some(base64(&sha1(&data)))
}

async fn send_upgrade(stream: &mut TcpStream, accept: &str) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nAccess-Control-Allow-Origin: *\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await
}

// ---------------------------------------------------------------------------------------------
// Shared session + command execution (used by HTTP and WS)
// ---------------------------------------------------------------------------------------------

type Shared = Arc<Mutex<Option<Session>>>;

/// Run one command against the shared session; returns the reply JSON.
async fn run_command(shared: &Shared, cfg: &Config, v: &Value) -> Value {
    let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("status");
    let mut guard = shared.lock().await;
    match kind {
        "setup" => {
            if let Some(s) = guard.as_ref() {
                let mut out = json!({ "type": "result", "op": "setup", "ok": true, "detail": "session reused (BLE already held)", "service": "skelly-example-server" });
                if let Some(obj) = out.as_object_mut() {
                    if let Some(sj) = session_json(s).as_object() {
                        for (k, val) in sj {
                            obj.insert(k.clone(), val.clone());
                        }
                    }
                }
                return out;
            }
            let mut c = cfg.clone();
            if let Some(name) = v.get("name").and_then(|n| n.as_str()) {
                c.device_name = name.to_string();
            }
            c.fresh_pair = v.get("fresh_pair").and_then(|f| f.as_bool()).unwrap_or(false);
            match Session::open_with(host_for(&c), c).await {
                Ok(s) => {
                    let detail = format!("attested={} · {}", s.attested().label(), s.status().labels().iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" · "));
                    let sj = session_json(&s);
                    let log = s.log().to_vec();
                    *guard = Some(s);
                    let mut out = json!({ "type": "result", "op": "setup", "ok": true, "detail": detail, "log": log, "service": "skelly-example-server" });
                    if let Some(obj) = out.as_object_mut() {
                        if let Some(sjo) = sj.as_object() {
                            for (k, val) in sjo {
                                obj.insert(k.clone(), val.clone());
                            }
                        }
                    }
                    out
                }
                Err(e) => json!({ "type": "result", "op": "setup", "ok": false, "detail": e }),
            }
        }
        "speak" => {
            let text = v.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
            if text.is_empty() {
                return json!({ "type": "result", "op": "speak", "ok": false, "detail": "speak needs 'text'" });
            }
            match guard.as_ref() {
                Some(s) => match s.speak(&text) {
                    Ok(()) => json!({ "type": "result", "op": "speak", "ok": true, "detail": format!("spoke: {text}"), "spoke": text }),
                    Err(e) => json!({ "type": "result", "op": "speak", "ok": false, "detail": e }),
                },
                None => json!({ "type": "result", "op": "speak", "ok": false, "detail": "no session — send setup first" }),
            }
        }
        "move" => {
            let mask = match v.get("mask") {
                Some(m) => match parse_mask(m) {
                    Ok(mask) => mask,
                    Err(e) => return json!({ "type": "result", "op": "move", "ok": false, "detail": e }),
                },
                None => return json!({ "type": "result", "op": "move", "ok": false, "detail": "move needs 'mask'" }),
            };
            let dwell = Duration::from_millis(v.get("dwell_ms").and_then(|d| d.as_u64()).unwrap_or(3000));
            match guard.as_mut() {
                Some(s) => match s.move_mask(mask, dwell).await {
                    Ok(echo) => json!({
                        "type": "result",
                        "op": "move",
                        "ok": true,
                        "mask": format!("{:02X}", echo.mask),
                        "label": echo.label,
                        "sent": echo.sent,
                        "query": echo.query,
                        "live_action": echo.live_action.map(|m| format!("{m:02X}")),
                        "detail": format!("mask {:02X} ({}) · sent {} · live_action={}", echo.mask, echo.label, echo.sent, echo.live_action.map(|m| format!("{m:02X}")).unwrap_or_else(|| "?".into())),
                    }),
                    Err(e) => json!({ "type": "result", "op": "move", "ok": false, "detail": e }),
                },
                None => json!({ "type": "result", "op": "move", "ok": false, "detail": "no session — send setup first" }),
            }
        }
        "cmd" => {
            let name = v.get("cmd").and_then(|c| c.as_str()).unwrap_or("");
            let Some(cmd) = cmd_byte(name) else {
                return json!({ "type": "result", "op": "cmd", "ok": false, "detail": format!("unknown cmd '{name}' (FD/FE/CA/C6/D0/E0/E1/E5/E6/FA)") });
            };
            let payload_hex = v.get("payload").and_then(|p| p.as_str()).unwrap_or("");
            let payload = match unhex(payload_hex) {
                Ok(p) => p,
                Err(e) => return json!({ "type": "result", "op": "cmd", "ok": false, "detail": e }),
            };
            let timeout = Duration::from_millis(v.get("timeout_ms").and_then(|t| t.as_u64()).unwrap_or(2000));
            match guard.as_mut() {
                Some(s) => match s.command(cmd, &payload, timeout).await {
                    Ok(cr) => json!({
                        "type": "result",
                        "op": "cmd",
                        "ok": true,
                        "cmd": format!("{:02X}", cmd),
                        "frame": cr.frame,
                        "reply": cr.reply,
                        "detail": format!("TX {} · RX {}", cr.frame, cr.reply.clone().unwrap_or_else(|| "none".into())),
                    }),
                    Err(e) => json!({ "type": "result", "op": "cmd", "ok": false, "detail": e }),
                },
                None => json!({ "type": "result", "op": "cmd", "ok": false, "detail": "no session — send setup first" }),
            }
        }
        "status" => match guard.as_ref() {
            Some(s) => {
                let sj = session_json(s);
                let mut out = json!({ "type": "status", "ok": true, "detail": format!("attested={}", s.attested().label()), "service": "skelly-example-server", "session": sj });
                if let Some(obj) = out.as_object_mut() {
                    if let Some(sjo) = sj.as_object() {
                        for (k, val) in sjo {
                            obj.insert(k.clone(), val.clone());
                        }
                    }
                }
                out
            }
            None => json!({ "type": "status", "ok": true, "detail": "no session", "session": null, "attested": "UNKNOWN", "service": "skelly-example-server" }),
        },
        "close" => match guard.take() {
            Some(mut s) => {
                s.close().await;
                json!({ "type": "result", "op": "close", "ok": true, "detail": "BLE released" })
            }
            None => json!({ "type": "result", "op": "close", "ok": true, "detail": "no session to close" }),
        },
        other => json!({ "type": "result", "op": other, "ok": false, "detail": format!("unknown type '{other}'") }),
    }
}

async fn handle_stream(stream: TcpStream, shared: Shared, cfg: Config) -> Result<(), String> {
    let ws = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
    let (mut write, mut read) = ws.split();
    while let Some(msg) = read.next().await {
        let msg = msg.map_err(|e| format!("ws read: {e}"))?;
        let text = match msg {
            Message::Text(t) => t.to_string(),
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => continue,
        };
        let v: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                let out = json!({ "type": "result", "op": "parse", "ok": false, "detail": format!("bad JSON: {e}") });
                let _ = write.send(Message::Text(out.to_string())).await;
                continue;
            }
        };
        println!("ws command: {}", v.get("type").and_then(|t| t.as_str()).unwrap_or("?"));
        let out = run_command(&shared, &cfg, &v).await;
        if write.send(Message::Text(out.to_string())).await.is_err() {
            break;
        }
    }
    Ok(())
}

/// Relay PCM from a browser (Ultravox agent audio) into PulseAudio's default sink via `pacat`.
/// First text message is `{"type":"init","rate":48000,"channels":2}`; binary frames are s16le.
async fn handle_audio(stream: TcpStream) -> Result<(), String> {
    use std::io::Write;
    use std::process::{Child, Command, Stdio};

    let ws = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
    let (mut write, mut read) = ws.split();
    let mut child: Option<Child> = None;
    let mut stdin: Option<std::process::ChildStdin> = None;

    while let Some(msg) = read.next().await {
        let msg = msg.map_err(|e| format!("audio ws read: {e}"))?;
        match msg {
            Message::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap_or(json!({}));
                let rate = v.get("rate").and_then(|r| r.as_u64()).unwrap_or(48000);
                let channels = v.get("channels").and_then(|c| c.as_u64()).unwrap_or(2);
                let mut cmd = Command::new("pacat");
                cmd.args([
                    "--playback",
                    "--format=s16le",
                    &format!("--rate={rate}"),
                    &format!("--channels={channels}"),
                    "--latency-msec=60",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
                match cmd.spawn() {
                    Ok(mut c) => {
                        stdin = c.stdin.take();
                        child = Some(c);
                        let out = json!({"type":"result","op":"audio","ok":true,"rate":rate,"channels":channels});
                        let _ = write.send(Message::Text(out.to_string())).await;
                        println!("audio relay: pacat rate={rate} ch={channels}");
                    }
                    Err(e) => {
                        let out = json!({"type":"result","op":"audio","ok":false,"detail":format!("spawn pacat: {e}")});
                        let _ = write.send(Message::Text(out.to_string())).await;
                    }
                }
            }
            Message::Binary(b) => {
                if let Some(si) = stdin.as_mut() {
                    si.write_all(b.as_ref()).map_err(|e| format!("pacat write: {e}"))?;
                }
            }
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => continue,
        }
    }
    drop(stdin);
    if let Some(mut c) = child {
        let _ = c.kill();
    }
    println!("audio relay closed");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut port: u16 = 3102;
    let mut payload_path: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--port" => {
                port = args.get(i + 1).and_then(|p| p.parse().ok()).unwrap_or(3102);
                i += 2;
            }
            "--payload" => {
                payload_path = args.get(i + 1).cloned();
                i += 2;
            }
            other => {
                println!("unknown argument '{other}'");
                i += 1;
            }
        }
    }
    let cfg = Config::default();

    if let Some(path) = payload_path {
        let text = std::fs::read_to_string(&path).map_err(|e| format!("read {path}: {e}"))?;
        let value: Value = serde_json::from_str(&text).map_err(|e| format!("parse {path}: {e}"))?;
        let steps = parse_steps(&value)?;
        println!("playing {} steps from {path}", steps.len());
        let (out, mut live) = play(&steps, cfg, None).await;
        if let Some(mut s) = live.take() {
            s.close().await;
        }
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return Ok(());
    }

    let listener = TcpListener::bind(("0.0.0.0", port)).await.map_err(|e| format!("bind {port}: {e}"))?;
    println!("skelly-example-server on http://0.0.0.0:{port} (LAN-reachable) — GET /health · GET /status · POST /play · POST /setup /speak /move · WS /stream /audio");
    let shared: Shared = Arc::new(Mutex::new(None));

    loop {
        let (mut stream, peer) = listener.accept().await.map_err(|e| format!("accept: {e}"))?;
        let (method, path, body, head) = match read_request(&mut stream).await {
            Ok(req) => req,
            Err(e) => {
                let _ = respond(&mut stream, 400, &json!({"ok": false, "error": format!("read: {e}")})).await;
                continue;
            }
        };
        println!("{peer} {method} {path}");

        if method == "GET" && (path == "/stream" || path == "/audio") {
            let accept = match ws_accept_key(&head) {
                Some(a) => a,
                None => {
                    let _ = respond(&mut stream, 400, &json!({"ok": false, "error": "missing Sec-WebSocket-Key"})).await;
                    continue;
                }
            };
            if let Err(e) = send_upgrade(&mut stream, &accept).await {
                println!("ws upgrade error: {e}");
                continue;
            }
            if path == "/audio" {
                tokio::spawn(async move {
                    if let Err(e) = handle_audio(stream).await {
                        println!("audio ws closed: {e}");
                    }
                });
            } else {
                let sh = shared.clone();
                let c = cfg.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_stream(stream, sh, c).await {
                        println!("ws closed: {e}");
                    }
                });
            }
            continue;
        }

        let (code, value) = match (method.as_str(), path.as_str()) {
            ("OPTIONS", _) => (204, json!({})),
            ("GET", "/health") => (200, json!({"ok": true, "service": "skelly-example-server", "device": "Animated Skelly", "port": port})),
            ("GET", "/status") => {
                let guard = shared.lock().await;
                let mut out = json!({"ok": true, "service": "skelly-example-server"});
                if let Some(obj) = out.as_object_mut() {
                    if let Some(s) = guard.as_ref() {
                        if let Some(sj) = session_json(s).as_object() {
                            for (k, val) in sj {
                                obj.insert(k.clone(), val.clone());
                            }
                        }
                    } else {
                        for k in ["ble", "classic", "profiles", "route", "attested"] {
                            obj.insert(k.into(), json!("UNKNOWN"));
                        }
                        obj.insert("services".into(), Value::Null);
                        obj.insert("output".into(), Value::Null);
                        obj.insert("audio_bt".into(), json!(false));
                    }
                }
                (200, out)
            }
            ("GET", "/scan") => match scan(Duration::from_secs(6)).await {
                Ok(list) => {
                    let mut rows: Vec<(i64, Value)> = list
                        .iter()
                        .map(|d| {
                            let rssi = d.rssi.unwrap_or(-999) as i64;
                            (rssi, json!({ "id": d.id, "name": d.name, "address": d.address, "rssi": d.rssi, "tx_power": d.tx_power, "services": d.services, "manufacturer_ids": d.manufacturer_ids }))
                        })
                        .collect();
                    rows.sort_by(|a, b| b.0.cmp(&a.0));
                    let devices: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();
                    (200, json!({ "ok": true, "service": "skelly-example-server", "devices": devices }))
                }
                Err(e) => (500, json!({ "ok": false, "error": e })),
            },
            ("POST", "/connect") => {
                let v = serde_json::from_str::<Value>(&body).unwrap_or(json!({}));
                let name = v.get("name").and_then(|n| n.as_str()).unwrap_or("Animated Skelly");
                let mut req = json!({ "type": "setup", "name": name });
                if let Some(fp) = v.get("fresh_pair") {
                    req["fresh_pair"] = fp.clone();
                }
                let out = run_command(&shared, &cfg, &req).await;
                let code = if out["ok"].as_bool().unwrap_or(false) { 200 } else { 500 };
                (code, out)
            }
            ("POST", "/disconnect") => {
                let out = run_command(&shared, &cfg, &json!({ "type": "close" })).await;
                (200, out)
            }
            ("POST", "/cmd") => {
                let v = serde_json::from_str::<Value>(&body).unwrap_or(json!({}));
                let out = run_command(&shared, &cfg, &json!({ "type": "cmd", "cmd": v.get("cmd").cloned().unwrap_or(json!("")), "payload": v.get("payload").cloned().unwrap_or(json!("")) })).await;
                let code = if out["ok"].as_bool().unwrap_or(false) { 200 } else { 409 };
                (code, out)
            }
            ("POST", "/setup") => {
                let out = run_command(&shared, &cfg, &json!({"type": "setup"})).await;
                let code = if out["ok"].as_bool().unwrap_or(false) { 200 } else { 500 };
                (code, out)
            }
            ("POST", "/speak") => {
                let v = serde_json::from_str::<Value>(&body)
                    .unwrap_or_else(|_| json!({"text": body.trim()}));
                let out = run_command(&shared, &cfg, &json!({"type": "speak", "text": v.get("text").cloned().unwrap_or(json!(body.trim()))})).await;
                let code = if out["ok"].as_bool().unwrap_or(false) { 200 } else { 409 };
                (code, out)
            }
            ("POST", "/move") => {
                let v = serde_json::from_str::<Value>(&body).unwrap_or(json!({}));
                let out = run_command(&shared, &cfg, &json!({"type": "move", "mask": v.get("mask").cloned().unwrap_or(json!(null)), "dwell_ms": v.get("dwell_ms").cloned().unwrap_or(json!(3000))})).await;
                let code = if out["ok"].as_bool().unwrap_or(false) { 200 } else { 409 };
                (code, out)
            }
            ("POST", "/play") => match serde_json::from_str::<Value>(&body) {
                Ok(v) => match parse_steps(&v) {
                    Ok(steps) => {
                        println!("playing {} steps", steps.len());
                        let mut guard = shared.lock().await;
                        let (mut out, next) = play(&steps, cfg.clone(), guard.take()).await;
                        let live = next.is_some();
                        *guard = next;
                        if let Some(obj) = out.as_object_mut() {
                            obj.insert("session_live".into(), json!(live));
                        }
                        (200, out)
                    }
                    Err(e) => (400, json!({"ok": false, "error": e})),
                },
                Err(e) => (400, json!({"ok": false, "error": format!("bad JSON: {e}")})),
            },
            _ => (404, json!({"ok": false, "error": "not found"})),
        };
        if let Err(e) = respond(&mut stream, code, &value).await {
            println!("respond error: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_full_payload() {
        let v: Value = serde_json::from_str(
            r#"{"steps":[{"op":"setup"},{"op":"speak","text":"hi"},{"op":"move","mask":"07","dwell_ms":1500},{"op":"wait","ms":100},{"op":"status"},{"op":"close"}]}"#,
        )
        .unwrap();
        let steps = parse_steps(&v).unwrap();
        assert_eq!(steps.len(), 6);
        assert!(matches!(steps[0], Step::Setup { fresh_pair: false }));
        assert!(matches!(steps[2], Step::Move { mask: Mask(0x07), .. }));
    }

    #[test]
    fn mask_accepts_hex_number_and_part_array() {
        let v: Value = serde_json::from_str(r#"{"steps":[{"op":"move","mask":"01"},{"op":"move","mask":7},{"op":"move","mask":["head","torso"]}]}"#).unwrap();
        let steps = parse_steps(&v).unwrap();
        assert!(matches!(steps[0], Step::Move { mask: Mask(0x01), .. }));
        assert!(matches!(steps[1], Step::Move { mask: Mask(0x07), .. }));
        assert!(matches!(steps[2], Step::Move { mask: Mask(0x05), .. }));
    }

    #[test]
    fn rejects_missing_or_empty_steps() {
        assert!(parse_steps(&json!({})).is_err());
        assert!(parse_steps(&json!({"steps": []})).is_err());
    }

    #[test]
    fn rejects_unknown_op_and_missing_text() {
        let bad_op = json!({"steps": [{"op": "dance"}]});
        assert!(parse_steps(&bad_op).is_err());
        let no_text = json!({"steps": [{"op": "speak"}]});
        assert!(parse_steps(&no_text).is_err());
        let no_mask = json!({"steps": [{"op": "move"}]});
        assert!(parse_steps(&no_mask).is_err());
    }

    #[test]
    fn defaults_dwell_and_wait() {
        let v = json!({"steps": [{"op": "move", "mask": "01"}, {"op": "wait"}]});
        let steps = parse_steps(&v).unwrap();
        assert!(matches!(steps[0], Step::Move { dwell, .. } if dwell == Duration::from_millis(3000)));
        assert!(matches!(steps[1], Step::Wait { ms: 1000 }));
    }

    #[test]
    fn websocket_accept_key_matches_rfc_example() {
        // RFC 6455 example key -> "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        let head = "GET /stream HTTP/1.1\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
        assert_eq!(ws_accept_key(head).as_deref(), Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
    }
}
