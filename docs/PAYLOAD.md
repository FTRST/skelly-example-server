# Play payload

A payload is one JSON object with a `steps` array. Steps run **in order on one session**, so a
`setup` step must come before any `speak`/`move`.

## Step schema

| `op` | fields | default | effect |
|---|---|---|---|
| `setup` | `fresh_pair` (bool) | `false` | open the session: BLE held, `FD 01`, bond path, `FE 01`, classic connect, OS output, attest. If a session already exists, reuses it (`"session reused"`) |
| `speak` | `text` (string, required) | — | `say` through the attested sink; fails closed if `attested` is not `PRESENT`; writes no BLE frames |
| `move` | `mask` (required), `dwell_ms` (number) | `3000` | `CA` write, hold `dwell_ms`, `E1` query; returns `sent` frame and `live_action` echo |
| `wait` | `ms` (number) | `1000` | sleep between actions |
| `status` | — | — | read layers; no BLE traffic |
| `close` | — | — | release BLE; classic link follows within ~2 s |

`mask` forms:

- hex string: `"01"`, `"07"`, `"FF"` (an optional `0x` prefix is stripped)
- number: `1`, `7`, `255`
- array of names: `["head","arm","torso"]` (`waist` aliases `torso`) → OR of the bits

Bit values: `01` head, `02` arm, `04` torso/waist, `07` all three, `00` none, `FF` every part.
There is **no per-servo angle** — the mask selects which body groups perform the stored choreography.

`fresh_pair: true` drives the first-time path: unpair, `FD 01`, pair PIN `1234` (up to 4 attempts
inside the ~7 s window opened by the physical MODE 7 s hold). It needs a human doing the hold while
the step runs.

## Examples

Minimum — just bring the route up and release:

```json
{"steps":[{"op":"setup"},{"op":"close"}]}
```

Speak + all three groups:

```json
{"steps":[
  {"op":"setup"},
  {"op":"speak","text":"Hello from the payload."},
  {"op":"move","mask":"07","dwell_ms":4000},
  {"op":"status"},
  {"op":"close"}
]}
```

Paced per group (head, arm, torso, all):

```json
{"steps":[
  {"op":"setup"},
  {"op":"move","mask":"01","dwell_ms":3000},
  {"op":"move","mask":"02","dwell_ms":3000},
  {"op":"move","mask":"04","dwell_ms":3000},
  {"op":"move","mask":"07","dwell_ms":3000},
  {"op":"close"}
]}
```

Reuse an existing live session (no `setup`; server keeps it from an earlier `/play`):

```json
{"steps":[{"op":"move","mask":"01","dwell_ms":3000}]}
```

## Response

```json
{
  "ok": true,
  "service": "skelly-example-server",
  "attested": "PRESENT",
  "steps": [
    {"index": 0, "op": "setup", "ok": true, "detail": "attested=PRESENT · ble=PRESENT · classic=PRESENT · profiles=PRESENT · route=PRESENT"},
    {"index": 1, "op": "move",  "ok": true, "detail": "mask 07 (head+arm+torso/waist) · sent AACA0700000000000000C2 · live_action=07"}
  ],
  "log": ["BLE connected to Animated Skelly", "TX AAFD0100000000000000D1", "…"],
  "session": {"ble":"PRESENT","classic":"PRESENT","profiles":"PRESENT","route":"PRESENT","attested":"PRESENT","services":"Services: 0x800018 < AVRCP A2DP ACL >","output":"Animated Skelly(Live)","audio_bt":true},
  "session_live": true
}
```

- `ok` — true only when **every** step succeeded.
- `attested` — the session's verdict at the last `setup`/`status` step, even if a later `close` released the link (`UNKNOWN` if no session was ever opened).
- `steps[].detail` — human transcript; `sent` is the write receipt, `live_action` is the box's own
  `BBE1` echo (the proof).
- `session` — `null` after a `close`; otherwise the five layers + evidence.
- `session_live` — server-level flag (HTTP responses only).

## Errors

- **400** — body is not JSON, no `steps` array, empty `steps`, unknown `op`, missing `text`/`mask`,
  unparsable mask. Nothing touches hardware.
- **404** — unknown route.
- Step-level failures keep the payload running (`ok:false` per step) with the library error string:
  - `"Animated Skelly not advertising"` — box asleep/demo; wake it.
  - `"fresh pair never landed inside the window — do the physical MODE 7 s hold while this runs"`
  - `"route not attested (ABSENT) — bring it up before speaking"`
  - `"no session — add a setup step first"`
  - `"no BBE1 reply"` is **not** a failure of the move — the mask was sent; `live_action` is `?`.

## Limits

- Payload body capped at 256 KB by the request reader.
- Requests are handled serially on one accept loop; a payload that speaks and moves takes its real
  time (speech duration + dwells).
- One controller at a time — don't run another BLE controller against the box during a payload.
