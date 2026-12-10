# WebSocket stream

`GET /stream` on `skelly-example-server` upgrades to a WebSocket. It is the low-latency seam for
the Next.js page: **one command per message, one result per reply**, on the same live session as the
HTTP endpoints.

## Handshake

The server reads the HTTP request itself and completes the RFC6455 handshake (manual SHA-1 + base64
accept key; the `Sec-WebSocket-Key` from the headers we already read). No extra upgrade headers are
required beyond the standard:

```text
GET /stream HTTP/1.1
Host: 127.0.0.1:3102
Upgrade: websocket
Connection: Upgrade
Sec-WebSocket-Key: <base64 nonce>
Sec-WebSocket-Version: 13
```

→ `101 Switching Protocols`, then unmasked text frames server→client.

## Client → server messages

Each message is one JSON object with a `type`:

| `type` | fields | effect |
|---|---|---|
| `setup` | `fresh_pair` (bool, optional) | open the session if none exists; otherwise reply `session reused (BLE already held)` |
| `speak` | `text` (required) | `say` through the attested A2DP sink; **no BLE frames**; fails if route not `PRESENT` |
| `move` | `mask` (required; `"01"`/`7`/`["head","arm"]`), `dwell_ms` (default 3000) | `CA` write, hold, `E1` query; reply carries `sent` + `live_action` |
| `status` | — | flat layers; no BLE traffic |
| `cmd` | `cmd` (required: FD/FE/CA/C6/D0/E0/E1/E5/E6/FA), `payload` (hex), `timeout_ms` (default 2000) | write one `AA` frame, wait its `BB<cmd>` reply; reply carries `frame` + `reply` |
| `close` | — | release BLE; classic link follows in ~2 s |

## Server → client replies

```json
{"type":"result","op":"setup","ok":true,"service":"skelly-example-server","detail":"attested=PRESENT · …","ble":"PRESENT","classic":"PRESENT","profiles":"PRESENT","route":"PRESENT","attested":"PRESENT","services":"Services: 0x800018 < AVRCP A2DP ACL >","output":"Animated Skelly(Live)","audio_bt":true,"log":[…]}
{"type":"result","op":"move","ok":true,"mask":"01","label":"head","sent":"AACA010000000000000051","query":"AAE10000000000000000D7","live_action":"01","detail":"mask 01 (head) · sent … · live_action=01"}
{"type":"result","op":"speak","ok":true,"spoke":"…","detail":"spoke: …"}
{"type":"status","ok":true,"service":"skelly-example-server","attested":"PRESENT","session":{…}}
```

`ok` is per-command. Failures keep the stream open and return `ok:false` + `detail` (the library's
error string), e.g. `"Animated Skelly not advertising"`, `"route not attested (ABSENT) — bring it up
before speaking"`, `"no session — send setup first"`.

`sent` is the write receipt; `live_action` is the box's own `BBE1` echo (the proof). A missing echo
gives `live_action: null` — the mask still moved the parts.

## Semantics

- **One session, one BLE slot.** The stream and HTTP share the same session. A stream `setup` reuses
  a session opened by `POST /setup` or `/play`, and an HTTP `/move` sees a stream-opened session.
- **Audio as a stream.** `speak` streams TTS text to the Rust side, which emits it through A2DP;
  there is no audio file written first and no per-chunk HTTP round-trip.
- **Pacing.** `dwell_ms` paces consecutive `move` messages — the firmware replaces, it does not
  queue. Streaming moves faster than ~2500 ms flashes through then blanks.
- **No BLE during speech.** `speak` writes no frames, so it is safe to speak while the session holds
  the link.

## Next.js client (the `/e2e` panel)

```ts
const w = new WebSocket("ws://127.0.0.1:3102/stream");
w.onmessage = (e) => { const j = JSON.parse(e.data); /* render j.type/j.ok/j.detail */ };
w.onopen = () => w.send(JSON.stringify({ type: "setup" }));
w.send(JSON.stringify({ type: "move", mask: "01", dwell_ms: 2500 }));
w.send(JSON.stringify({ type: "speak", text: "Hello from the stream." }));
```

## Measured (2026-12-09)

From the Next.js `/e2e` panel on the live box (session opened over HTTP first):

```text
→ {"type":"setup"}                    result setup: ok · session reused (BLE already held)
→ {"type":"move","mask":"01"}          result move: ok · sent AACA010000000000000051 · live_action=01
→ {"type":"speak","text":"The live stream…"} result speak: ok · spoke: The live stream is speaking through the Skelly.
```

Speech was emitted by the Rust side through `Animated Skelly(Live)`; the same held session served
the HTTP console simultaneously (`GET /status` → `attested=PRESENT`).
