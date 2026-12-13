#!/usr/bin/env bash
# Print current leaf SHA-256 pins for Market / map HTTPS hosts.
# Paste into PINNED_CERT_SHA256 in crates/metis-mesh-firmware/src/net_market.rs
# when Market sync fails with TLS InvalidCertificate after a leaf reissue.

set -euo pipefail

hosts=(
  raw.githubusercontent.com
  objects.githubusercontent.com
  github.com
  tile.openstreetmap.org
)

for host in "${hosts[@]}"; do
  echo "=== ${host} ==="
  pem="$(echo | openssl s_client -showcerts -servername "$host" -connect "${host}:443" 2>/dev/null \
    | awk '/BEGIN CERTIFICATE/{n++} n==1{print} /END CERTIFICATE/{if(n==1) exit}')"
  echo "$pem" | openssl x509 -noout -subject -issuer -dates
  echo -n "sha256: "
  echo "$pem" | openssl x509 -outform DER | sha256sum | awk '{print $1}'
  echo
done
