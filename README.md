# skelly-example-server

An **example HTTP server** for the [`skelly`](../skelly-lib) library. It ingests a JSON **play
payload** — an ordered list of connection/action requests — and plays it out on the Animated Skelly:
bring the route up, speak, move servo groups, wait, read status, close.

This is the demo seam for the Next.js e2e example: the page posts a payload, the server plays it on
the box, and the response is a per-step transcript (frames sent, box echoes, layer verdicts).

## Run

```bash
cargo run -- --port 3102                 # HTTP server
cargo run -- --payload examples/play.json   # one-shot replay, prints the transcript
```

Requires the `skelly` library checkout next to this repo (`path = "../skelly-lib"`). macOS host tools
(`blueutil`, `SwitchAudioSource`, `system_profiler`, `say`) must be on `PATH`.

## Endpoints

| method | path | meaning |
|---|---|---|
| `GET` | `/health` | `{"ok":true,"service":"skelly-example-server","device":"Animated Skelly","port":3102}` |
| `GET` | `/status` | live session status, or `null` when no session is held |
| `POST` | `/play` | parse the body as a play payload and execute it; returns the transcript |
| `OPTIONS` | any | CORS preflight (204) |

CORS is open (`*`) so the Next.js page can call it from any origin.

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

## Layout

```
src/main.rs     payload parser + executor + minimal HTTP (tokio)
examples/play.json
docs/PAYLOAD.md
```

MIT © 2026 FTRST.
