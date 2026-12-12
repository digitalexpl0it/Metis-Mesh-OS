# Metis Market index

`catalog.json` is **schema 2**: every app/pack entry includes a `sha256` of the
downloadable file. Devices fetch `catalog.json` and `catalog.json.sig`, verify
the Ed25519 signature with `MARKET_PUBLISHER_PUBLIC_KEY`, then check each
download against the catalog hash before install.

## Publish / update

```bash
# After changing apps or packs under market/:
./scripts/sign-market-catalog.sh --secret /path/to/market_publisher.secret
git add market/catalog.json market/catalog.json.sig
```

The secret must match `keys/market_publisher.public` (never commit it).

## Trust model

| Artifact | Integrity |
|----------|-----------|
| `catalog.json` | Ed25519 `catalog.json.sig` (MMCS) |
| Apps (`.MAP`) | Catalog `sha256` + Ed25519 `.mapp` trailer |
| Packs (lang/theme/wallpaper/emoji) | Catalog `sha256` |
| Transport (GitHub raw HTTPS) | TLS **leaf** SHA-256 pin only — full CertificateVerify still deferred (flash budget); see TODO Security hardening |
| OSM map tiles | TLS leaf pin only (visual; not signed) |

After rotating `MARKET_PUBLISHER_PUBLIC_KEY`, re-sign the catalog and reinstall apps on devices (old `.mapp` trailers will fail verify). Packs only need a Market reinstall if the catalog hash changed.

## File Xfer (`apps/FXFER.MAP`)

Sideload / Market-only smoke for `perm::BLE_XFER` (not flash-seeded). Enable BT → **Recv** (advertise) or **Scan** / send a path under `/sd/APPS_DATA/fxfer/xfer/` (≤256 KiB). Incoming offers show a host Banner (Accept / Decline; 30 s auto-decline) — bytecode cannot consent. Contact Exchange stays `XFER.MAP` / `perm::BLE`.

## Wardrive (`apps/WARD.MAP`)

Market-only (not flash-seeded). Needs GPS fix + microSD. **Start** opens `/sd/LOGS/ward/WARD<unix>.CSV`, probes Discover every 20 s or ≥15 m, appends bilateral RF rows, lists sightings, **Map** shows the trail.

**Upload (consent HTTPS):** Settings → Connections → Wardrive Upload URL + optional API key. Tap **Upload** → confirm sample count → **Send** POSTs a MeshMapper-compatible `{"data":[DISC…]}` batch (≤50 points, `Content-Type: application/json`, optional `X-API-Key`) to an allowlisted host with a firmware leaf pin (`httpbin.org` self-test default; community MeshMapper/DedDrop receivers after pin rotate). Cancel leaves the CSV untouched. Bytecode never supplies URL/body.

### TLS leaf-pin rotate

Fetch the current leaf SHA-256 for a new upload host and add it to `PINNED_CERT_SHA256` / `host_allowed` in `crates/metis-mesh-firmware/src/net_market.rs`, then ship an OTA. Example:

```bash
echo | openssl s_client -connect HOST:443 -servername HOST 2>/dev/null \
  | openssl x509 -outform DER | sha256sum
```

Device check: Wi-Fi + allowlisted URL → Wardrive → Start → samples → Stop → Upload → Send → 2xx toast.
