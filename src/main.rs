//! Example server for the `skelly` library.
//!
//! It ingests a **play payload** — an ordered list of connection/action requests — and plays it out
//! on the box: `setup`, `speak`, `move` (servo masks), `wait`, `status`, `close`.
//!
//! ```bash
//! cargo run -- --port 3102                 # HTTP: GET /health, GET /status, POST /play
//! cargo run -- --payload play.json        # one-shot: play a file, print the transcript
//! ```
//!
//! The payload schema and response shape are in `docs/PAYLOAD.md`.

use serde_json::{json, Value};
use skelly::{Config, Mask, Part, Session};
use std::io;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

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
                    match Session::open(c).await {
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

async fn read_request(stream: &mut TcpStream) -> io::Result<(String, String, String)> {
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
    Ok((method, path, body))
}

async fn respond(stream: &mut TcpStream, code: u16, value: &Value) -> io::Result<()> {
    let body = value.to_string();
    let head = format!(
        "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: content-type\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.flush().await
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

    let listener = TcpListener::bind(("127.0.0.1", port)).await.map_err(|e| format!("bind {port}: {e}"))?;
    println!("skelly-example-server on http://127.0.0.1:{port} — GET /health · GET /status · POST /play");
    let mut session: Option<Session> = None;

    loop {
        let (mut stream, peer) = listener.accept().await.map_err(|e| format!("accept: {e}"))?;
        let (method, path, body) = match read_request(&mut stream).await {
            Ok(req) => req,
            Err(e) => {
                let _ = respond(&mut stream, 400, &json!({"ok": false, "error": format!("read: {e}")})).await;
                continue;
            }
        };
        println!("{peer} {method} {path}");
        let (code, value) = match (method.as_str(), path.as_str()) {
            ("OPTIONS", _) => (204, json!({})),
            ("GET", "/health") => (200, json!({"ok": true, "service": "skelly-example-server", "device": "Animated Skelly", "port": port})),
            ("GET", "/status") => (200, json!({"ok": true, "session": session.as_ref().map(session_json)})),
            ("POST", "/play") => match serde_json::from_str::<Value>(&body) {
                Ok(v) => match parse_steps(&v) {
                    Ok(steps) => {
                        println!("playing {} steps", steps.len());
                        let (mut out, next) = play(&steps, cfg.clone(), session.take()).await;
                        session = next;
                        if let Some(obj) = out.as_object_mut() {
                            obj.insert("session_live".into(), json!(session.is_some()));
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
}
