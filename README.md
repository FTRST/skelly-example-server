# skelly-example-server

An **example WebSocket + HTTP server** for the [`skelly-ble`](https://github.com/FTRST/skelly-ble)
crate. It manages the box connection and plays payloads on the Animated Skelly: bring the route up,
speak, move servo groups, wait, read status, close.

Two seams: a JSON **play payload** over HTTP, and a **WebSocket stream** where one message is one
command (`setup`, `speak`, `move`, `status`, `cmd`, `close`). `speak` streams TTS text to the Rust
side, which emits it through A2DP.

## Run

```bash
cargo run -- --port 3102                 # HTTP + WS server
cargo run -- --payload examples/play.json   # one-shot replay, prints the transcript
```

The crate is pulled from GitHub today (`git = "https://github.com/FTRST/skelly-ble"`); once
`skelly-ble` is on crates.io the dependency becomes `skelly-ble = "0.1"`. macOS host tools
(`blueutil`, `SwitchAudioSource`, `system_profiler`, `say`) must be on `PATH`.

## Endpoints

| method | path | meaning |
|---|---|---|
| `GET` | `/health` | `{"ok":true,"service":"skelly-example-server","device":"Animated Skelly","port":3102}` |
| `GET` | `/status` | flat session layers (`ble`/`classic`/`profiles`/`route`/`attested` + evidence); all `UNKNOWN` when no session is held |
| `GET` | `/scan` | backend BLE scan (6 s): `{"ok":true,"devices":[{"id","name","address","rssi","tx_power","services","manufacturer_ids"}]}` sorted by RSSI — names + Bluetooth SIG company IDs identify devices despite macOS's `00:00` address |
| `POST` | `/connect` | `{"name":"Animated Skelly"}` — the backend makes the one BLE connection + route; returns flat layers |
| `POST` | `/disconnect` | release the backend's BLE link (classic follows in ~2 s) |
| `POST` | `/cmd` | `{"cmd":"E5","payload":""}` — any `AA` command on the held session; returns `frame` + `reply` |
| `POST` | `/play` | parse the body as a play payload and execute it; returns the transcript |
| `POST` | `/setup` | console-compatible: open (or reuse) the one live session; returns flat layers |
| `POST` | `/speak` | console-compatible: `{"text":"…"}` on the held session; BLE-silent TTS |
| `POST` | `/move` | console-compatible: `{"mask":"01","dwell_ms":2500}` on the held session; returns `sent` + `live_action` |
| `GET` | `/stream` | **WebSocket**: one command per message, one result per reply |
| `OPTIONS` | any | CORS preflight (204) |

CORS is open (`*`) so the Next.js page can call it from any origin.

## WebSocket stream

`GET /stream` upgrades to a WebSocket (manual RFC6455 handshake). Client sends one JSON message:

```json
{"type":"setup"}                          {"type":"speak","text":"…"}
{"type":"move","mask":"01","dwell_ms":2500}
{"type":"status"}                         {"type":"close"}
```

Each message gets one reply. `setup`/`status` replies are flat layers (`service`, `ble`,
`classic`, `profiles`, `route`, `attested`, `services`, `output`, `audio_bt`); `move` replies carry
`mask`, `sent`, `query`, `live_action` (the box's `BBE1` echo); `speak` replies carry `spoke`.

`speak` streams the TTS text to the Rust side, which emits it through A2DP — so the audio path is a
stream, not a one-shot payload. The stream shares the same session as the HTTP endpoints (one BLE
slot): a `setup` on the stream reuses a session opened over HTTP, and vice versa.

## Payload

```json
{
  "steps": [
    { "op": "setup" },
    { "op": "speak", "text": "The example server is playing this payload." },
    { "op": "move", "mask": "01", "dwell_ms": 3000 },
    { "op": "move", "mask": "07", "dwell_ms": 3000 },
    { "op": "status" },
    { "op": "close" }
  ]
}
```

Ops: `setup` (optional `fresh_pair`), `speak` (`text`), `move` (`mask`, `dwell_ms` default 3000),
`wait` (`ms` default 1000), `status`, `close`. Full schema and the response shape: `docs/PAYLOAD.md`.

`mask` accepts `"01"` (hex string), `7` (number), or `["head","arm","torso"]`.

```bash
curl -s http://127.0.0.1:3102/health
curl -s -X POST http://127.0.0.1:3102/play \
  -H 'content-type: application/json' \
  --data @examples/play.json
```

## Response (abridged)

```json
{
  "ok": true,
  "service": "skelly-example-server",
  "attested": "PRESENT",
  "steps": [
    {"index":0,"op":"setup","ok":true,"detail":"attested=PRESENT · ble=PRESENT · classic=PRESENT · profiles=PRESENT · route=PRESENT"},
    {"index":1,"op":"speak","ok":true,"detail":"spoke: …"},
    {"index":2,"op":"move","ok":true,"detail":"mask 01 (head) · sent AACA010000000000000051 · live_action=01"},
    {"index":3,"op":"close","ok":true,"detail":"BLE released"}
  ],
  "log": ["BLE connected to Animated Skelly", "…"],
  "session": null,
  "session_live": false
}
```

`ok` is true only when every step succeeded. A failed step carries the library's error string (e.g.
`"route not attested (ABSENT) — bring it up before speaking"`). Invalid payloads return **400** with
`{"ok":false,"error":"…"}` before any hardware action runs.

## Session lifetime

The server keeps **one live session** across requests (`GET /status` sees it, a later `/play` reuses
it via `setup`'s `session reused` branch). A payload that ends with `close` releases BLE; the classic
link follows within ~2 s. Each payload's `setup` step re-opens only when there is no live session.

## Measured (2026-12-09)

The same sequence was exercised on the box: setup attested `PRESENT` (`AVRCP A2DP ACL`, output
`Animated Skelly(Live)`), speech heard from the box, masks `01/02/04/07` moved head → arm → torso →
all with `BBE1` echoing each mask. The library's `speak`/`servo` examples produced the same frames.

Stream verified on the box: the Next.js `/e2e` panel opened `/stream`, `setup` replied `session
reused (BLE already held)`, `move 01` replied `sent AACA010000000000000051 · live_action=01`, and
`speak` replied `spoke: The live stream is speaking through the Skelly.` — the same held session
served the HTTP console simultaneously.

## Layout

```
src/main.rs     payload parser + executor + minimal HTTP + WebSocket (tokio/tungstenite)
examples/play.json
docs/PAYLOAD.md
docs/STREAM.md
```

MIT © 2026 FTRST.
