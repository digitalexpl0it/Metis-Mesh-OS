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

`dispatch(frame, ctx) -> CompanionResult` returns zero or more reply frames plus `CompanionIntent` values. Firmware notifies each reply on TX and applies intents on the main loop.

## Metis behavior notes

- **Private key export/import** (`CMD_EXPORT_PRIVATE_KEY` / `CMD_IMPORT_PRIVATE_KEY`): always `RESP_CODE_DISABLED`. Identity stays on-device.
- **Factory reset** via companion: settings defaults only (same as Settings factory reset), not a full `kv` wipe.
- **DM send** (`CMD_SEND_TXT_MSG`): contact lookup + Flood encrypted `TxtMsg` TX (ECDH/`PeerDatagram`/`CliTextMsg`). Direct routing, real `expected_ack`, and `SEND_CONFIRMED` remain deferred (`MSG_SENT` still reports flood=1, ack=0, timeout=500). Channel text TX is live.
- **Repeater bridge** intents (login/status/telemetry/anon/binary/control/trace/discovery): parsed and acknowledged; full Admin job-engine bridge is progressive.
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
