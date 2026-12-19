# Metis `.mapp` Host API v2

Normative contract for the sandboxed Market app host ABI. Firmware Mentions, Admin, and Settings screens are **not** migrated to `.mapp`; this API exists for portable Market apps (Wardrive and follow-ons).

| Symbol | Value | Role |
|--------|-------|------|
| `MAPP_VERSION` | `1` | Bundle container format (unchanged) |
| `CURRENT_OS_API` | **`7`** | Host syscall / widget ABI level (v2.5 RF Doctor diagnostics) |
| `manifest.min_os_api` | app-declared | Required host level; refused if `> CURRENT_OS_API` |

## Compatibility

- Every v1 syscall ID (`SYS_I32` / `SYS_STR` / `SYS_ACT` 1–35 / 1–13) and every v1 widget opcode (`0x40`–`0x4B`) keeps identical behavior.
- New IDs only; never reuse or repurpose v1 numbers.
- Apps with `min_os_api: 1` run on firmware that speaks API 2.
- Apps with `min_os_api: 2` are refused on older firmware (install + launch gates in `apps.rs`).
- **Firmware compatibility gates (from v0.1.21):** each `catalog.json` app entry carries `min_os_api` and `min_firmware` (the first release with that API, from `mapp::OS_API_FIRMWARE`). `scripts/sign-market-catalog.sh` fills both from the signed bundles, and a `metis-mesh-tools` test fails if they drift. On a device:
  - Market cards for apps that are too new show "Needs firmware vX+" and a muted **Locked** button instead of Install / Update.
  - Online install, SD sideload, and launch all refuse with the same message. The signed manifest's `min_os_api` is authoritative; the catalog copy only avoids a wasted download.
  - Auto-update skips updates that need newer firmware and keeps the installed version ("N update(s) need newer firmware").
  - Older firmware ignores the two catalog keys and still refuses at launch.
- When bumping `CURRENT_OS_API`, append `(api, "next release")` to `OS_API_FIRMWARE` (a core test enforces it).
- Runtime introspection: `SYS_I32` id **40** `API_VERSION` returns `CURRENT_OS_API` (no permission).

## Permissions (`mapp::perm`)

| Bit | Name | Notes |
|-----|------|-------|
| 0 | `GPS` | Fix / skyplot / geo helpers |
| 1 | `RADIO_RX` | RF reads, Discover list, Spectrum, packet-log ring |
| 2 | `RADIO_TX` | Advert, Discover scan, Signal probe |
| 3 | `CONTACTS` | Contact count + contacts / #Public message list `*_AT` |
| 4 | `STORAGE` | **Enforced** on all store / log syscalls |
| 5 | `AUDIO` | Chime |
| 6 | `NETWORK` | Consent HTTPS upload (`NETWORK_UPLOAD*`); enforced |
| 7 | `BLE` | Contact Exchange |
| 8 | `BLE_XFER` | Chunked BLE file transfer to/from SD (not Contact Exchange) |
| 9 | `RADIO_CFG` | Change radio-related settings (RF Doctor fixes) and briefly switch Wi-Fi / BT / GPS / lights off for the self-noise test |

Install still trusts catalog transport in v2.0; signature / install-time consent UI is later policy.

## Error model

Sticky host error (cleared on successful op or explicit clear):

| Kind | ID | Name |
|------|----|------|
| I32 | 41 | `LAST_ERROR` — `0` = ok |
| STR | 40 | `LAST_ERROR_STR` — short UTF-8 message |

Common codes: `0` ok, `1` permission (also traps tick), `2` not found, `3` quota, `4` I/O, `5` bad arg, `6` busy, `7` no SD, `8` unsupported.

## Widgets

### v1 (unchanged)

`SectionHeader`, `KpiRow`, `InfoCard`, `ActionButton`, `ToggleRow`, `StatusBadge`, `Skyplot`, `LineGraph`, `Waterfall`, `ButtonRow`, `Banner`.

### v2.0: `List`

- Opcode **`EMIT_LIST` (`0x4C`)**: `u16` title string id → `HostWidget::List { title }`.
- Counts as **one** of `MAX_WIDGETS` (24). At most one `List` per tick is meaningful.
- Host fills a separate Slint model `market-host-list-rows` after the tick (same pattern as skyplot sats / waterfall image):
  - `primary`, `secondary`, `meta` (strings)
  - `accent` (bool)
  - `action_id` (i32; row tap → `AppEvent(action_id)`)
- Cap: **32 rows** per frame. Page via store keys or host list page args (app convention).
- Renderer: Theme cards, ~11–12 px type, ≥28 px touch targets, `Text` + elide (no marquee swarm).

### v2.1: `TextField` / `Progress` / `ChoiceRow` (`CURRENT_OS_API` = 3)

| Opcode | Widget | Notes |
|--------|--------|-------|
| `EMIT_TEXTFIELD` `0x4E` | `TextField { action_id, label, placeholder, value }` | ≤1 per tick; ↵ → host draft + `AppEvent(action_id)`; read draft via `SYS_STR TEXTFIELD_VALUE` (43), cleared after read |
| `EMIT_PROGRESS` `0x4F` | `Progress { label, pct, caption }` | pops `pct` (clamped `0..=100`); Theme fill bar in Market chrome |
| `EMIT_CHOICE_ROW` `0x50` | `ChoiceRow { options, selected }` | chip row like `ButtonRow`; `selected` = accented option `action_id` |

Slint `HostWidgetItem.value` carries Progress pct or ChoiceRow selected id. Wardrive may emit Progress during upload; URL/key stay in Settings.

### v2.2: Contacts / Messages / Packet-log lists (`CURRENT_OS_API` = 4)

Same packed `(field << 16) | index` pattern as Discover. Apps paint with `EMIT_LIST` / `EMIT_LIST_ROW` (cap 32). Read-only — no mutate/delete/send from bytecode.

| Kind | ID | Name | Perm | Notes |
|------|----|------|------|-------|
| I32 | 6 | `CONTACTS_COUNT` | CONTACTS | Non-deleted `heard_contacts` total (≤128); **not** the Slint page size |
| I32 | 59 | `CONTACT_I32_AT` | CONTACTS | Fields: `0` role, `1` favorite, `2` saved, `3` claimed, `4` rssi_dbm, `5` snr_x10, `6` hops, `7` last_seen_ts, `8` has_loc, `9` lat_e6, `10` lon_e6 |
| STR_AT | 44 | `CONTACT_STR_AT` | CONTACTS | `0` name, `1` pubkey8, `2` role_label |
| I32 | 7 | `MESSAGES_COUNT` | CONTACTS | Length of selected thread RAM window (≤64); default thread = #Public |
| I32 | 60 | `MSG_I32_AT` | CONTACTS | `0` outgoing, `1` tx_ok, `2` hops, `3` rssi_dbm, `4` snr_x10, `5` timestamp_s (unix), `6` has_self_mention |
| STR_AT | 45 | `MSG_STR_AT` | CONTACTS | `0` sender_name, `1` body (≤96 chars in snapshot), `2` time_label, `3` channel_tag |
| I32 | 61 | `PKT_COUNT` | RX | Ephemeral **32-entry** in-RAM RX ring (not persisted) |
| I32 | 62 | `PKT_I32_AT` | RX | `0` kind (`0` other/control, `1` advert, `2` text/channel), `1` rssi_dbm, `2` snr_x10, `3` hops, `4` unix_secs; index **0 = newest**. Fields **6**/`7` added in v2.4 |
| STR_AT | 46 | `PKT_STR_AT` | RX | `0` name (or `"?"`), `1` pubkey8, `2` detail (short type tag) |

### v2.3: BLE file pipe (`CURRENT_OS_API` = 5)

Separate from Contact Exchange (`perm::BLE` / `XFER_*` / `…6c01`). Framework GATT `…6d01` (Control `…6d02`, Data `…6d03`); MMXF framing; stop-and-wait chunks; files under `/sd/APPS_DATA/<app_id>/xfer/` (≤256 KiB). **Host consent only** (Market Banner Accept/Decline action ids `9001`/`9002`; 30 s auto-decline) — bytecode has no accept/decline syscall.

| Kind | ID | Name | Perm | Notes |
|------|----|------|------|-------|
| I32 | 63–68 | `FXFER_STATE` / `PCT` / `BYTES` / `PEER_COUNT` / `BT_ON` / `CONSENT_PENDING` | BLE_XFER | State `0` idle … `7` error |
| STR | 47 / 49 / 50 | `FXFER_STATUS` / `FILE_NAME` / `LAST_ERROR` | BLE_XFER | |
| STR_AT | 48 | `FXFER_PEER_NAME` | BLE_XFER | peer index |
| ACT | 36–40 | `FXFER_ENABLE_BT` / `SCAN` / `RECV_START` / `RECV_STOP` / `CANCEL` | BLE_XFER | |
| ACT_AT | 41–42 | `FXFER_SEND_TO` / `FXFER_SET_PATH` | BLE_XFER | path relative under app `xfer/` |

Sample non-seeded `FXFER.MAP` exercises the UI; Contact Exchange remains `XFER.MAP`.

### v2.4: Message threads + richer PKT (`CURRENT_OS_API` = 6)

RAM-only channel/message selection (still ≤64 rows / thread). Joined-channel **RX** now appends to the flash message ring (+ optional SD mirror) like #Public; **boot still restores only `conversation_id == 0`**. Clear-#Public still wipes the whole flash ring (known limit). Flash paging / per-thread load is deferred.

| Kind | ID | Name | Perm | Notes |
|------|----|------|------|-------|
| ACT_AT | 43 | `MSG_SET_THREAD` | CONTACTS | arg = `conv_id` (`0` = #Public). Sticky for subsequent MSG queries. Unknown id → `LAST_ERROR` `8` ("unknown thread"); previous thread kept |
| I32 | 69 | `CHAN_COUNT` | CONTACTS | Joined channels only (`extra_channels`; #Public not listed) |
| I32 | 70 | `CHAN_I32_AT` | CONTACTS | field `0` = channel `id` |
| STR_AT | 51 | `CHAN_STR_AT` | CONTACTS | field `0` = name |
| I32 | 62 | `PKT_I32_AT` field **6** | RX | MeshCore `PayloadType as u8` (field `0` coarse kinds unchanged) |
| I32 | 62 | `PKT_I32_AT` field **7** | RX | `0` Flood (incl. transport-flood), `1` Direct (incl. transport-direct) |

`MSG_I32_AT` field `5` is real unix seconds when known (`MessageItem.unix-secs` from `StoredMessage.timestamp_s`).

### v2.5: RF Doctor (`CURRENT_OS_API` = 7)

The firmware owns the engine (`metis-mesh-firmware/src/rf_diag.rs`, rules in `metis_mesh_core::rf_diag`); the app reads numbers and compact codes and owns every string. `MAX_STRINGS` (static + runtime handles per tick) is raised from 96 to **256**.

| Kind | ID | Name | Perm | Notes |
|------|----|------|------|-------|
| I32 | 71 | `RFD_I32_AT` | RADIO_RX | Pops packed `(field<<16)\|idx`. Field `0` = scalar `rf_diag::key` (floor, peak, busy %, rise, sensitivity, LBT holds, self-test state/progress, graph bounds, health, radio-ok, charger, reach). Fields `1`/`2` = self-noise source/delta, `3`–`6` = finding code/severity/value/fix. `rf_diag::NO_VALUE` (`-9999`) = not measured |
| STR | 52 | `RFD_GRAPH_PATH` | RADIO_RX | 60 s floor polyline for `LineGraph` (264×44) |
| ACT | 44 | `RFD_SELFTEST` | RADIO_CFG | Start the self-noise A/B test (hardware switched directly, Settings untouched, always restored) |
| ACT | 45 | `RFD_ABORT` | RADIO_RX | Stop the test and restore what it switched off |
| ACT_AT | 46 | `RFD_APPLY` | RADIO_CFG | Apply `rf_diag::fix` code; the host only acts on a fix a current finding offers, via the Settings path (live + saved) |

The two-way reach check reuses `DISC_SET_FILTER` / `DISC_SCAN_NOW` and `DISC_I32_AT` field `5` (remote SNR ×10).

## Syscall catalog — v2.0 additions

Namespaces are separate (`SYS_I32`, `SYS_STR`, `SYS_ACT`, `SYS_STR_AT`, `SYS_ACT_AT`).

### Core

| Kind | ID | Name | Perm | Behavior |
|------|----|------|------|----------|
| I32 | 40 | `API_VERSION` | none | `CURRENT_OS_API` |
| I32 | 41 | `LAST_ERROR` | none | sticky error code |
| STR | 40 | `LAST_ERROR_STR` | none | sticky message |

### App store (`STORAGE`)

Paths: `/flash/APPS_DATA/<app_id>/` (primary). Optional SD mirror under `/sd/APPS_DATA/<app_id>/` only when Save-to-SD is on and SD is mounted; never overwrite flash from SD.

| Kind | ID | Name | Notes |
|------|----|------|-------|
| ACT_AT | 20 | `STORE_PUT` | stack: value str handle, then key str handle (pop value then key); max key 32 B, val 256 B; CRC file per key; quota **8 KiB / app** on flash |
| STR_AT | 40 | `STORE_GET` | arg = key str handle; empty string on miss |
| ACT_AT | 21 | `STORE_DEL` | arg = key str handle |
| I32 | 42 | `STORE_USED` | bytes used |
| I32 | 43 | `STORE_QUOTA` | quota bytes (8192) |

### SD append log (`STORAGE`)

| Kind | ID | Name | Notes |
|------|----|------|-------|
| ACT_AT | 22 | `LOG_OPEN` | arg = relative path str under `/sd/APPS_DATA/<app_id>/` or `/sd/LOGS/<app_id>/`; max 1 open log per running app |
| ACT_AT | 23 | `LOG_APPEND` | arg = line str; host appends `\n`; max 512 B/line; fail if SD missing |
| ACT | 24 | `LOG_CLOSE` | flush / close |
| I32 | 44 | `LOG_LINES` | lines written this session |
| STR | 41 | `LOG_PATH` | absolute display path |

Open/append enqueue work; tick returns immediately; `LAST_ERROR` reflects prior drain failure. Main loop drains intents like Market XFER/SIG.

### Discover (`RADIO_RX` / `RADIO_TX`)

Exposes the firmware Discover engine (same data as `DiscoverView`).

| Kind | ID | Name | Perm | Notes |
|------|----|------|------|-------|
| I32 | 45 | `DISC_COUNT` | RX | filtered count |
| I32 | 46 | `DISC_SCANNING` | RX | 0/1 |
| I32 | 47 | `DISC_SECS_LEFT` | RX | countdown |
| I32 | 48 | `DISC_I32_AT` | RX | **pops** packed `(field << 16) \| (index & 0xFFFF)` then pushes value. Fields: `0` rssi_dbm, `1` snr_x10 (local RX), `2` role (0 companion / 1 repeater / 2 room), `3` favorite, `4` saved, `5` remote_snr_x10 (peer-reported ×10; `0` if unknown). Route class stays in `DISC_STR_AT` field `1` |
| STR_AT | 42 | `DISC_STR_AT` | RX | arg packs `(field << 16) \| index`; fields: `0` name, `1` route, `2` pubkey8, `3` role_label |
| ACT | 25 | `DISC_SCAN_NOW` | TX | same as UI Scan Now |
| ACT_AT | 26 | `DISC_SET_FILTER` | RX | `0` = all, `1` = repeaters-only |

Discover RESP has no hop count — expose **route class** (`Direct` vs other) via `DISC_STR_AT` route field; do not invent hops.

### Advert (`RADIO_TX`)

| Kind | ID | Name | Notes |
|------|----|------|-------|
| ACT_AT | 27 | `SEND_ADVERT_MODE` | `0` = flood, `1` = zero-hop; host toasts |

v1 `SEND_ADVERT` remains flood-only.

### GPS numerics (`GPS`)

| Kind | ID | Name | Notes |
|------|----|------|-------|
| I32 | 49 | `GPS_ALT_M` | meters; `0` if no fix |
| I32 | 50 | `GPS_SPEED_X10` | **km/h × 10** |
| I32 | 51 | `GPS_HEADING_DEG` | `0`–`359`, or `-1` if unknown |

### Geo helpers (`GPS`)

Multi-arg via registers (avoids deep stacks):

| Kind | ID | Name | Registers |
|------|----|------|-----------|
| I32 | 52 | `GEO_DISTANCE_M` | R0=lat1_e6, R1=lon1_e6, R2=lat2_e6, R3=lon2_e6 → metres |
| I32 | 53 | `GEO_BEARING_DEG` | same → degrees `0`–`359` |
| I32 | 54 | `UNIX_SECS` | Wall / GNSS Unix epoch seconds; `0` if unknown |
| I32 | 55 | `SD_MOUNTED` | `1` when microSD is mounted |
| I32 | 56 | `BATTERY_SAVER` | `1` when Settings Battery Saver is on |
| I32 | 57 | `WARD_PROBE_DUE` | GPS+TX | `1` when ≥20 s or ≥15 m since `WARD_MARK_PROBE` (and fix + SD + not Battery Saver) |
| I32 | 58 | `WARD_UPLOAD_PENDING` | NETWORK | Sample count while upload confirm is armed (`0` = idle); cap 50 |

### Log helpers / Maps trail / consent upload

| Kind | ID | Name | Perm | Notes |
|------|----|------|------|-------|
| ACT_AT | 28 | `LOG_APPEND_DISC` | STORAGE+RX | Arg = Discover index; host appends one CSV row (`unix,lat_e6,lon_e6,alt_m,name,pubkey8,role,rssi_dbm,snr_x10,remote_snr_x10,route`) and dedupes by `pubkey8` for the open log |
| ACT | 29 | `MAP_TRAIL_CLEAR` | GPS | Clears the in-RAM Maps trail ring (160 pts) |
| ACT | 30 | `MAP_TRAIL_PUSH` | GPS | R0=lat_e6, R1=lon_e6, R2=accent → push trail point (drained by Maps pins) |
| ACT | 31 | `OPEN_MAPS` | — | Switches host UI to the Maps screen |
| ACT | 32 | `NETWORK_UPLOAD` | NETWORK | Arms confirm only (never POSTs). Host gates on Wi-Fi + Settings `ward_upload_url` (allowlisted HTTPS + leaf pin). Empty URL → toast to set URL in Settings |
| ACT | 33 | `WARD_MARK_PROBE` | GPS+TX | Records current uptime + lat/lon for `WARD_PROBE_DUE` |
| ACT | 34 | `NETWORK_UPLOAD_CONFIRM` | NETWORK | After confirm UI: host builds MeshMapper DISC JSON from last Wardrive CSV (≤50 rows) + enqueues async HTTPS POST (`X-API-Key` from Settings when set). CSV on SD is never deleted |
| ACT | 35 | `NETWORK_UPLOAD_CANCEL` | NETWORK | Clears armed confirm |

**Upload body (MeshMapper / DedDrop compatible):** `Content-Type: application/json`

```json
{"data":[{"type":"DISC","lat":..,"lon":..,"timestamp":..,"rssi":..,"snr":..,"name":"..","contact":"PUBKEY8","uploader":"DEVICE8","radio_freq":910.525}]}
```

Allowlisted hosts + leaf pins live in firmware `net_market.rs` (rotate pins via device update). `https://map.meshcore.dev/api/v1/uploader/node` expects signed ADVERT packets — **not** used for Wardrive CSV; use a MeshMapper Custom API / DedDrop `/api/wardrive` receiver (or `httpbin.org/post` for self-test).

Opcode **`STR_CAT` (`0x36`)**: pops rhs then lhs string handles → pushes concatenated handle.

## Storage layout & quotas

| Resource | Cap |
|----------|-----|
| App flash store | 8 KiB / app |
| Key length | 32 bytes |
| Value length | 256 bytes |
| Open log files | 1 / running app |
| Log line | 512 bytes |
| List rows / frame | 32 |
| VM | `MAX_STEPS` 4096, `MAX_WIDGETS` 24, `MAX_STACK` 64 |

## Async I/O / intent drain

1. Snapshot `HostTelemetry` in `run_market_action`.
2. `run_tick` → widgets + list-row buffer + intents.
3. Drain intents after tick (store / log / disc / advert_mode).
4. Bridge maps `List`; `market_view` renders `host-list-rows`.

## Roadmap v2.4+

- Settings get/set by TLV (Settings UI stays firmware).
- Contacts / messages / packet-log lists (**landed** v2.2); message threads + richer PKT (**landed** v2.4 / `CURRENT_OS_API` = 6). Follow-ons: flash per-thread paging / boot restore of joined channels; clear-#Public ring semantics.
- Consent HTTPS POST for Wardrive (**landed**): MeshMapper DISC JSON via Settings URL + API key; map.meshcore.dev advert uploader remains a separate follow-on.
- Richer map trail styling (accent-colored pins / polyline).
- `BLE_XFER` chunked file pipe (**landed** in v2.3 / `CURRENT_OS_API` = 5). Follow-ons: SMP gate on file writes, resume, multi-file.
- TextField / Progress / Choice widgets (**landed** in v2.1 / `CURRENT_OS_API` = 3).
- Background Discover session while app closed (`DISC_SESSION_*`).

## Authoring notes

`ProgramBuilder` gains: `emit_list(title)`, and sys helpers for new IDs. Sample non-seeded `LISTDEMO.MAP` in tools exercises `API_VERSION`, store put/get, `DISC_SCAN_NOW`, contacts/pkt `*_AT`, and `EMIT_LIST`.

Host shells (`TERM` / `ADV` / `DISC`) remain native Slint; they may call v2 store APIs from firmware later without changing their stubs.
