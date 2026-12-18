# MeshCore Companion Protocol (Metis Mesh OS)

Metis Mesh OS implements the MeshCore companion radio protocol over BLE Nordic UART Service (NUS) so the official MeshCore mobile app can use a T-Deck Plus as a companion radio.

## Upstream reference

Authoritative layouts and command list:

- [meshcore-dev/MeshCore `docs/companion_protocol.md`](https://github.com/meshcore-dev/MeshCore/blob/main/docs/companion_protocol.md)
- [`examples/companion_radio/MyMesh.cpp`](https://github.com/meshcore-dev/MeshCore/blob/main/examples/companion_radio/MyMesh.cpp)

This file documents **Metis deltas** only.

## BLE

- Service / RX / TX UUIDs match MeshCore NUS.
- Pairing: Settings 6-digit PIN (`DisplayOnly` + fixed passkey). Bonds persist in `kv`.
- **NUS RX writes** are rejected with ATT `INSUFFICIENT_AUTHENTICATION` until the link is `EncryptedAuthenticated`.
- Replies redact BLE PIN / private channel secrets until authenticated (Public channel key may still be disclosed).

## Implementation map

| Layer | Path |
|-------|------|
| Codec + `dispatch` | `crates/metis-mesh-core/src/companion/` |
| NUS GATT + offline queue | `crates/metis-mesh-firmware/src/wireless.rs` |
| Intent apply / snapshot | `crates/metis-mesh-firmware/src/companion_bridge.rs` |
| Mesh link (routes, ACKs, DMs, repeater requests) | `crates/metis-mesh-firmware/src/companion_link.rs` |
| Pure link helpers (ack hash, path return, timeouts) | `crates/metis-mesh-core/src/companion/link.rs` |

`dispatch(frame, ctx) -> CompanionResult` returns zero or more reply frames plus `CompanionIntent` values. Firmware notifies each reply on TX and applies intents on the main loop.

## Metis behavior notes

- **Private key export/import** (`CMD_EXPORT_PRIVATE_KEY` / `CMD_IMPORT_PRIVATE_KEY`): always `RESP_CODE_DISABLED`. Identity stays on-device.
- **Factory reset** via companion: settings defaults only (same as Settings factory reset), not a full `kv` wipe.
- **Contact routes (`out_path`)** live in RAM only (128 peers, oldest evicted) and are lost on reboot, so the first DM after boot floods and re-learns the path. Sources: PATH returns from peers, `CMD_ADD_UPDATE_CONTACT` / import frames from the app, cleared by `CMD_RESET_PATH` or contact removal. Learned paths are stored as received (first hop nearest us), matching MeshCore `onContactPathRecv`. Contact export/sync reports the live `out_path_len` (`0xFF` = unknown).
- **DM send** (`CMD_SEND_TXT_MSG`): `PLAIN`, `CLI_DATA` and `CLI_COMMAND` are supported; `SIGNED_PLAIN` → `ERR_UNSUPPORTED_CMD`, text > 160 B → `ERR_TABLE_FULL`. `MSG_SENT` reports the real route (flood flag), `expected_ack` (sha256 of the plaintext + our pubkey) and MeshCore's airtime-based timeout. TX is Direct when a route is known, else Flood. Matching ACKs (bare `Ack` or `Path`-return extras) push `PUSH_CODE_SEND_CONFIRMED` with the round-trip ms. Up to 8 outstanding ACKs are tracked; the device queues at most 12 companion radio jobs (overflow → `ERR_TABLE_FULL` for request commands, toast for DMs).
- **DM receive**: `TxtMsg` from a known contact (or the active login/request peer) is decrypted, queued as a v3 contact message (`PUSH_CODE_MSG_WAITING` when the app is attached) and ACKed like MeshCore: Flood arrivals get a Flood PATH return carrying the ACK plus a Direct reciprocal PATH return once a route exists; Direct arrivals get a bare ACK. `CLI_DATA` replies are not ACKed. A device toast ("DM · name") shows the preview.
- **Mesh pushes** (only while an authenticated app link is live): `PUSH_CODE_NEW_ADVERT` (full contact) for first-seen nodes, `PUSH_CODE_ADVERT` for repeats, `PUSH_CODE_PATH_UPDATED` when a route changes, zero-hop Direct `CONTROL` frames with the high bit set → `PUSH_CODE_CONTROL_DATA`.
- **Repeater bridge** (`CMD_SEND_LOGIN`, `CMD_SEND_STATUS_REQ`, `CMD_SEND_TELEMETRY_REQ`, `CMD_SEND_BINARY_REQ`, `CMD_SEND_ANON_REQ`, `CMD_SEND_PATH_DISCOVERY_REQ`, `CMD_SEND_TRACE_PATH`, `CMD_SEND_CONTROL_DATA`, `CMD_LOGOUT`, `CMD_HAS_CONNECTION`): `MSG_SENT` / errors are sent by the firmware **after** the radio TX (`dispatch` only validates). Only the newest request is outstanding (MeshCore `clearPendingReqs`); responses push `LOGIN_SUCCESS` / `LOGIN_FAIL`, `STATUS_RESPONSE`, `TELEMETRY_RESPONSE`, `BINARY_RESPONSE`, `PATH_DISCOVERY_RESPONSE` (route not adopted) and `TRACE_DATA`. Stale responses are dropped. Logins to Room Servers send `sync_since = 0`. Successful logins are kept in an 8-entry RAM table for `HAS_CONNECTION`. When the on-device Admin screen holds a session with the same peer, Admin consumes that peer's replies first.
- **Self telemetry** (`CMD_SEND_TELEMETRY_REQ` with no pubkey): replies immediately with Cayenne LPP channel 1 battery voltage.
- **Path hash**: `CMD_SET_PATH_HASH_MODE` maps to Settings `path_hash_bytes` (`mode + 1`).
- Offline RX for the phone: accepted `#Public` / joined-channel `GrpTxt` enqueue v3 channel-msg frames + `PUSH_CODE_MSG_WAITING`.

## Connect sequence (phone)

1. Connect + enable TX notifications  
2. Pair with Settings PIN  
3. `CMD_APP_START` → `SELF_INFO`  
4. `CMD_DEVICE_QUERY` → `DEVICE_INFO`  
5. `CMD_SET_DEVICE_TIME`  
6. `CMD_GET_CONTACTS` (multi-frame START / CONTACT×N / END)  
7. `CMD_GET_CHANNEL` for each slot  
8. `CMD_SYNC_NEXT_MESSAGE` until `NO_MORE_MSGS`  
9. Listen for `PUSH_CODE_MSG_WAITING` and other pushes  
