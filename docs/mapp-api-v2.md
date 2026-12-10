# Metis `.mapp` Host API v2

Normative contract for the sandboxed Market app host ABI. Firmware Mentions, Admin, and Settings screens are **not** migrated to `.mapp`; this API exists for portable Market apps (Wardrive and follow-ons).

| Symbol | Value | Role |
|--------|-------|------|
| `MAPP_VERSION` | `1` | Bundle container format (unchanged) |
| `CURRENT_OS_API` | **`2`** | Host syscall / widget ABI level |
| `manifest.min_os_api` | app-declared | Required host level; refused if `> CURRENT_OS_API` |

## Compatibility

- Every v1 syscall ID (`SYS_I32` / `SYS_STR` / `SYS_ACT` 1–35 / 1–13) and every v1 widget opcode (`0x40`–`0x4B`) keeps identical behavior.
- New IDs only; never reuse or repurpose v1 numbers.
- Apps with `min_os_api: 1` run on firmware that speaks API 2.
- Apps with `min_os_api: 2` are refused on older firmware (install + launch gates in `apps.rs`).
- Runtime introspection: `SYS_I32` id **40** `API_VERSION` returns `CURRENT_OS_API` (no permission).

## Permissions (`mapp::perm`)

| Bit | Name | Notes |
|-----|------|-------|
| 0 | `GPS` | Fix / skyplot / geo helpers |
| 1 | `RADIO_RX` | RF reads, Discover list, Spectrum |
| 2 | `RADIO_TX` | Advert, Discover scan, Signal probe |
| 3 | `CONTACTS` | Contact count (v1); list APIs deferred |
| 4 | `STORAGE` | **Enforced** on all store / log syscalls |
| 5 | `AUDIO` | Chime |
| 6 | `NETWORK` | Reserved for HTTPS (v2.1+); enforce when landed |
| 7 | `BLE` | Contact Exchange |
| 8 | `BLE_XFER` | Future chunked file transfer (not Contact Exchange) |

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

Deferred to v2.1+: `TextField`, `Progress`, `ChoiceRow`.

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

### Log helpers / Maps trail / consent upload

| Kind | ID | Name | Perm | Notes |
|------|----|------|------|-------|
| ACT_AT | 28 | `LOG_APPEND_DISC` | STORAGE+RX | Arg = Discover index; host appends one CSV row (`unix,lat_e6,lon_e6,alt_m,name,pubkey8,role,rssi_dbm,snr_x10,remote_snr_x10,route`) and dedupes by `pubkey8` for the open log |
| ACT | 29 | `MAP_TRAIL_CLEAR` | GPS | Clears the in-RAM Maps trail ring (160 pts) |
| ACT | 30 | `MAP_TRAIL_PUSH` | GPS | R0=lat_e6, R1=lon_e6, R2=accent → push trail point (drained by Maps pins) |
| ACT | 31 | `OPEN_MAPS` | — | Switches host UI to the Maps screen |
| ACT | 32 | `NETWORK_UPLOAD` | NETWORK | Consent HTTPS upload request; host must never auto-upload. Phase 3 stub toasts until MeshCore map API lands |
| ACT | 33 | `WARD_MARK_PROBE` | GPS+TX | Records current uptime + lat/lon for `WARD_PROBE_DUE` |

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

## Roadmap v2.1+

- Settings get/set by TLV (Settings UI stays firmware).
- Contacts / messages / packet-log list APIs.
- Consent-gated HTTPS POST body to MeshCore public map (`NETWORK` + `NETWORK_UPLOAD` — host stub exists; real POST TBD).
- Richer map trail styling (accent-colored pins / polyline).
- `BLE_XFER` chunked file pipe.
- TextField / Progress / Choice widgets.
- Background Discover session while app closed (`DISC_SESSION_*`).

## Authoring notes

`ProgramBuilder` gains: `emit_list(title)`, and sys helpers for new IDs. Sample non-seeded `LISTDEMO.MAP` in tools exercises `API_VERSION`, store put/get, `DISC_SCAN_NOW`, and `EMIT_LIST`.

Host shells (`TERM` / `ADV` / `DISC`) remain native Slint; they may call v2 store APIs from firmware later without changing their stubs.
