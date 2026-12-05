# UP-AirQuality — reverse-engineered protocol

Target device: Ubiquiti **UniFi Protect UP-AirQuality** sensor, PoE, ESP32-based.
Unit tested: model string `UP-AirQuality`, firmware `UPAQ.esp32.v1.0.12.0.f93255.260605.1107`. Sensor chip:
Sensirion **SEN66**.

Everything here was derived from (a) live probing of the unit and (b) `strings`
on the public, unencrypted firmware image (see `../firmware/`). Items marked
**(confirmed live)** were observed against the device; the rest are from firmware
analysis and may need live confirmation.

## 1. Pre-adoption control API — HTTPS on tcp/8080

- TLS 1.3, self-signed cert generated on-device: `CN=ui.com` (secp256r1),
  valid 2025→2100. No client cert requested. **(confirmed live)**
- Auth is JSON body fields `username` / `password`, verified by `json_auth_verify`.
  HTTP Basic is also parsed but the JSON body is the working path. The only
  built-in user is `ubnt`; passwords are stored MD5 in NVS (`user_pswd_%02d`).
- Vendor default `ubnt`/`ubnt` works. **(confirmed live)**

Error shapes seen: empty body → `400 Missing Content-Type`; bad/no creds →
`401 Unauthorized`; unknown path → `404 Nothing matches the given URI`; wrong
method → `405`.

### Routes (from firmware)
| Route | Method | Purpose |
|---|---|---|
| `/api/info` | POST | Identity. **Confirmed live** → see below. |
| `/api/adopt` | POST | Write adoption config, start dial-back. |
| `/api/adopt/layer3` | POST | Same, host inferred from caller IP. |
| `/api/locate` | POST | Blink status LED. |
| `/api/support` | POST | Support/debug bundle. |
| `/api/ota` | — | OTA entry point (see REFLASH.md). |

### `POST /api/info` (confirmed live)
Request: `{"username":"ubnt","password":"ubnt"}`
Response `200`:
```json
{
  "type": "UP-AirQuality",
  "version": "UPAQ.esp32.v1.0.12.0.f93255.260605.1107",
  "sysid": "aea6",
  "mac": "02AABBCCDDEE",
  "uptime": 111417,
  "featureFlags": { "hasLedStatus": true }
}
```

### `POST /api/adopt` (fields confirmed; exact minimal body inferred)
The device parses and persists (to `/storage/ucpv4c.cfg` + `/storage/adopt.json`):
`protocol`, `host`, `hosts[]`, `token`, `key`, `nvr`, `consoleId`, `controller`,
`controllerId`, `fingerprint`, `timezone`, `name`, `adoptionType`, `mode`,
`wifi{enabled,auth,ssid,key}`.

`/api/adopt/layer3` carries a template `{"protocol":"wss","host":"%r:7442"}` —
`%r` = caller IP — so it builds the dial-back host from whoever called it.

A minimal adopt body this client sends:
```json
{ "username":"ubnt", "password":"ubnt",
  "protocol":"wss", "hosts":["<console-ip>:7442"],
  "token":"<uuid>", "fingerprint":"<optional sha256 of console cert>" }
```

## 2. Connect-back — UCP4 over WSS (tcp/7442)

After adoption the device dials `wss://<host>:7442/` (firmware format `%s://%s/`).
- Subprotocol header: `sec-websocket-protocol: ucp4`
- Identity headers: `x-adopted`, `x-sysid` (`%04x`), `x-type`, `x-ident` (MAC),
  `x-ip`, `x-region`, `x-guid`, and **one of** `x-token`+`x-mode:0` (first
  adoption) or `x-key`+`x-mode:1` (adopted reconnect).
- The device loads `cert.pem`/`key.pem` as a client cert → **mutual TLS is
  likely**. `fingerprint` from adopt probably pins the console cert; an empty
  value may skip the check (unconfirmed). Our server does not *request* a client
  cert, so the handshake should still complete.

### Framing ("binme") — implemented in `src/proto.rs`
One logical message = two concatenated frames in a single WS binary message:
`HEAD` (frame_type 1) + `BODY` (frame_type 2). Each frame:
```
offset 0: frame_type     (1=head, 2=body)
offset 1: payload_format  (1=JSON)
offset 2: deflated        (0=raw, 1=zlib)
offset 3: reserved (0)
offset 4..8: u32 BE payload length
offset 8..: payload (zlib-compressed if deflated==1)
```
Matches hjdhjd/unifi-protect's realtime packet decoder.

Head JSON: `{"timestamp":ms,"id":"<uuid>","type":"request|response|event","action":"…"}`.
Errors use `errorCode`/`error`; events carry `name`.

### Messages
Device → console:
- request `timeSync` body `{"t0":ms}` → expects `{t1,t2}` back (NTP-style). We answer.
- event **`readingEvent`** body:
  `{aqi, vape, tvoc, pm1p0, pm2p5, pm4p0, pm10p0, humidity, temperature, voc, nox, co2}`
- event `alertEvent`, `vapeSensitivityEvent {vape}`.

Console → device actions: `setConfig`, `setRingLedColor`, `getInfo`, `setInfo`,
`networkStatus`, `locate`, `setIndicatorLed`, `updateFirmware`, `factoryReset`,
`getSupportInfo`, `liveLogging`, `sshService`, `changeUserPassword`,
`changeLightSettings`.

`setConfig` keys: `ringLedMetric`, `ringLedBrightness`, `readingInterval`,
`alertInterval`, `vapeSensitivityEventEnabled/Threshold`,
`nightModeEnabled/StartTime/EndTime/Brightness`, `timezoneMinute`, `timezoneDst`,
and per-metric `<m>AlertEnabled`, `<m>Min`, `<m>Max`.

## 3. Reading schema & units
Console-side (`hjdhjd/unifi-protect` `airQuality`), units from retail specs:
CO2 ppm (≤40000), PM µg/m³ (≤1000), VOC index 1–500, NOx index 1–500, vape index
0–100, temperature °C, humidity %RH, AQI integer.

## 4. Confirmed live 2026-10-28 (end-to-end adopt + readings)
Adopted the real unit (console on a different VLAN, with a temporary firewall
allow from the sensor to the console's tcp/7442) and
received a live `readingEvent` stream. Resolved:
- **Mutual TLS NOT required.** Server used `with_no_client_auth()` and the device
  completed the handshake.
- **No `fingerprint` pinning needed.** We sent no `fingerprint` in `/api/adopt`
  and the device connected fine.
- **`timeSync`**: device sends it right after connect, `t0` = its wall clock in
  ms. Answer `{t0,t1,t2}` (ms, echoing id, `type:"response"`,
  `action:"timeSync"`) **with `"errorCode":0,"error":"Success [0]"` in the
  head**. Without the success code the device does not re-request, but it
  silently ignores the answer: its clock stays at uptime since 1970 (`t0` on
  the next connect equals uptime), so anything time-based, such as night mode,
  never fires. With it, the next connect's `t0` is within ~30 ms of real time.
- The device sends another `timeSync` after every `setConfig`. Answer **only
  the first one per connection** with the success code; answer the rest
  without it (ignored). When a burst of answers is applied (several
  `setConfig` in a row), the device clock can step back while a later request
  is in flight; the device's round trip (`t2 + rtt/2`) then comes out negative
  in unsigned arithmetic and its clock jumps ~2^63 µs (~292,000 years) ahead.
  Seen repeatedly: `t0` on the next connect = real time + 9223372036854667 ms.
  One success answer per connection kept the clock right across 4 reconnects.
- **First adopt** arrives with `x-mode:0` and `x-token` = a device-chosen UUID
  (not the adopt `token` we sent); reconnects are expected to use `x-mode:1`+`x-key`.
- Dial-back headers seen: `x-adopted:false`, `x-sysid:aea6`, `x-type`,
  `x-ident`(MAC), `x-ip`, `x-region:EU`, `x-guid`, `x-token`, `x-mode`.
- `readingEvent` fields all present and sane: `aqi,temperature,humidity,co2,`
  `pm2p5,pm10p0,voc,nox,vape` (PM1/PM4/tvoc may be omitted). Emitted every few
  seconds.

## 5. Console → device requests (confirmed live 2026-12-05, firmware 1.0.12)
Sent over the open connection with head
`{"timestamp":ms,"id":"<uuid>","type":"request","action":"…"}`; the device
answers with `type:"response"` and the same `id`, with `errorCode`/`error` in
the head and an empty body.
- `locate` body `{"isIndicatorEnabled":true,"duration":<ms>}` →
  `errorCode 0`, `"Success [0]"`; the status LED blinks.
- `setConfig` body `{"ringLedBrightness":<0-100>}` or `{"ringLedMetric":<0|1>}`
  (0 = CO2, 1 = AQI) → `errorCode -61`, `"error":" [195]"` on every call seen
  so far. The change is reported to apply regardless (firmware 1.0.19),
  so the bridge treats -61 as success for `setConfig` only. A distinct error
  for a rejected value has not been seen yet.
- Night mode: `setConfig` body
  `{"nightModeEnabled":true,"nightModeStartTime":"22:00","nightModeEndTime":"6:00","nightModeBrightness":10}`
  (times as `"H:MM"` strings, brightness 0-100). The ring dims to the night
  brightness at the start time and returns at the end time, on the device's
  local clock. Times sent as integer minutes did nothing. Only all four keys
  together have been tested.
- Time zone: `setConfig` body `{"timezoneMinute":-300,"timezoneDst":0}` (UTC
  offset in minutes; `timezoneDst` is added on top). Takes effect at once: a
  night window that matched in UTC ended as soon as the offset was set. The
  device has no DST rules, so the console must resend the offset when it
  changes.
- Night mode and the time zone need the device clock, which is only set by a
  `timeSync` answer carrying `errorCode:0` (see section 4).
- In CO2 mode the ring is green below ~800 ppm, yellow to ~1200 ppm and orange
  above (seen while CO2 fell from ~1950 ppm).

### Still open
- `/api/adopt` vs `/api/adopt/layer3` body differences (we used `/api/adopt`).
- Reconnect path (`x-mode:1`/`x-key`) not yet exercised.
- Other console→device actions (`setRingLedColor`, `factoryReset`, …) not yet sent.
