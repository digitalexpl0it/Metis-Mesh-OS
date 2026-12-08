#!/usr/bin/env bash
# Refresh market/catalog.json content hashes (schema 2) and sign catalog.json.sig.
#
# Usage:
#   ./scripts/sign-market-catalog.sh --secret /path/to/market_publisher.secret
#   METIS_MARKET_SECRET=/path/to/secret ./scripts/sign-market-catalog.sh
#
# The secret must match keys/market_publisher.public / MARKET_PUBLISHER_PUBLIC_KEY.
# Never commit the secret.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

SECRET="${METIS_MARKET_SECRET:-}"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --secret)
      SECRET="${2:?}"
      shift 2
      ;;
    *)
      echo "Unknown arg: $1" >&2
      exit 2
      ;;
  esac
done

if [[ -z "$SECRET" ]]; then
  echo "ERROR: pass --secret <FILE> or set METIS_MARKET_SECRET" >&2
  exit 2
fi

python3 - <<'PY'
import hashlib, json
from pathlib import Path
root = Path("market")
cat_path = root / "catalog.json"
cat = json.loads(cat_path.read_text())
cat["schema"] = 2
for section in ("apps", "packs"):
    for e in cat.get(section, []):
        data = (root / e["file"]).read_bytes()
        e["sha256"] = hashlib.sha256(data).hexdigest()
        e["size"] = len(data)
cat_path.write_text(json.dumps(cat, indent=2, ensure_ascii=False) + "\n")
print(f"updated {cat_path} (schema 2, hashed)")
PY

cargo run -q -p metis-mesh-tools -- sign-catalog \
  --secret "$SECRET" \
  --catalog market/catalog.json \
  --out market/catalog.json.sig \
  --force

cargo run -q -p metis-mesh-tools -- verify-catalog \
  --public keys/market_publisher.public \
  --catalog market/catalog.json \
  --sig market/catalog.json.sig

echo "Market catalog signed."
