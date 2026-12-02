# MeshCore Repeater Admin Command Matrix

Frozen command surface for the Repeater Admin app. Source of truth: MeshCore
`docs/cli_commands.md` and `CommonCLI.cpp` in the upstream MeshCore repository.
CLI replies usually start with `> `. Replies starting with `Err`, `Error`, or
`??` are failures, never values. Binary requests use `PayloadType::Req`;
CLI commands use encrypted `TxtMsg` with `txt_type = CliData (1)`.

## Sections

- **Status** — Binary Req `0x01` (no data). Reply echoes the request timestamp,
  then a 56-byte stats block. Independent extra steps: `clock`, `ver`.
- **Neighbours** — Binary Req `0x06`, data `reserved(0), count, offset LE16,
  order_by, pubkey_prefix_len(8)`. Reply: `total u16, results u16`, then
  `(pubkey prefix[8], heard_secs_ago u32, snr_q4 i8)` per row. Page with offset
  until the reported total is reached. Mutations: `neighbor.remove <prefix>`
  (confirmed), `discover.neighbors`.
- **Access Control** — Binary Req `0x05`, admin only. Reply rows are
  `(pubkey prefix[6], permissions u8)`; `permissions & 3`: 0 Guest, 1 Read-only,
  2 Read-write, 3 Admin. Add/edit: `setperm <full-pubkey-hex> <0..3>` (levels
  1-3 need the full key). Remove: `setperm <prefix-hex> 0`. Re-fetch after edits.
- **Radio** — `get radio` replies `<freqMHz>,<bwKHz>,<sf>,<cr>`;
  `set radio <freq>,<bw>,<sf>,<cr>` replies `OK - reboot to apply`.
  `get tx` / `set tx <dBm>` (immediate). `get repeat` / `set repeat on|off`
  (immediate). Presets only fill the editors; Apply is explicit.
- **Device** — `get name` / `set name <name>` (max 31 bytes, 23 with location;
  bad chars are rejected). `get owner.info` / `set owner.info <text>` uses `|`
  for newlines and needs firmware 1.12+.
- **Position** — `get lat`, `get lon`, `set lat <deg>`, `set lon <deg>`.
  Parse floats tolerantly; never string-compare.
- **Path / Routing** — `get path.hash.mode` / `set path.hash.mode <0|1|2>`;
  modes mean 1, 2, or 3-byte advert hashes. Feature added in firmware 1.14.
- **Regions** — `region` (indented tree, `^` home, `F` flood allowed),
  `region home`, `region home <name>`, `region put <name> [parent]`,
  `region allowf <name>`, `region denyf <name>`, `region remove <name>`,
  `region get <name>`, `region save`. Region edits are not persisted until
  `region save`. Interactive `region load` does not work remotely and is excluded.
  Replies can truncate at 160 chars.
- **Security** — Admin password: `password <new>` (max 15 chars) replies
  `password now: <new>`; the echoed secret must never be shown or logged.
  Guest password: `get guest.password`, `set guest.password <password>`
  (max 15 chars).
- **Maintenance** — `clock` reads remote time; `clock sync` sets it from the
  message timestamp and only moves forward. `advert` and `advert.zerohop`
  send adverts. `get/set flood.advert.interval` is hours (`0` or 3-168);
  `get/set advert.interval` is minutes (`0` or 60-240). `reboot` has no reply.

## Excluded

- Change Identity Key (`prv.key` get/set) is deliberately not implemented,
  including through Advanced CLI.
- Password commands are blocked in Advanced CLI so secrets cannot bypass the
  guided, claim-updating flows.

## Hardware verification still needed

Reply formats marked from upstream docs should be confirmed on a real repeater
and recorded in CHANGELOG when verified: remote `region` tree behaviour and
truncation, `get lat/lon` float formatting, guest-password default, and `ver`
output used for version gating.
