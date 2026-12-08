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
