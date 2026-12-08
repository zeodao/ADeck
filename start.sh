#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT_DIR"

CA_CERT=".scratch/certs/ca.crt"
CA_KEY=".scratch/certs/ca.key"
TLS_CERT=".scratch/certs/dev.crt"
TLS_KEY=".scratch/certs/dev.key"
FRP_DOMAIN="${FRP_DOMAIN:-frp-sea.com}"

if [ ! -f "$CA_CERT" ] || [ ! -f "$CA_KEY" ] || [ ! -f "$TLS_CERT" ] || [ ! -f "$TLS_KEY" ]; then
  mkdir -p "$(dirname "$TLS_CERT")"
  if [ ! -f "$CA_CERT" ] || [ ! -f "$CA_KEY" ]; then
    openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
      -keyout "$CA_KEY" \
      -out "$CA_CERT" \
      -subj "/CN=Panel Dev Root CA" \
      -addext "basicConstraints=critical,CA:TRUE" \
      -addext "keyUsage=critical,keyCertSign,cRLSign"
    chmod 600 "$CA_KEY"
  fi

  TLS_CSR=".scratch/certs/dev.csr"
  openssl req -newkey rsa:2048 -nodes \
    -keyout "$TLS_KEY" \
    -out "$TLS_CSR" \
    -subj "/CN=${FRP_DOMAIN}"
  openssl x509 -req -in "$TLS_CSR" \
    -CA "$CA_CERT" \
    -CAkey "$CA_KEY" \
    -CAcreateserial \
    -out "$TLS_CERT" \
    -days 365 \
    -extfile <(printf "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:%s,DNS:*.%s,DNS:localhost,IP:127.0.0.1\n" "$FRP_DOMAIN" "$FRP_DOMAIN")
  rm -f "$TLS_CSR" ".scratch/certs/ca.srl"
  chmod 600 "$TLS_KEY"
fi

export PANEL_HUB_BIND="${PANEL_HUB_BIND:-127.0.0.1:5001}"
export SOLUTION_MCP_ADDR="${SOLUTION_MCP_ADDR:-127.0.0.1:5002}"
export PANEL_WEB_PORT="${PANEL_WEB_PORT:-5173}"
export PANEL_BIND_HOST="${PANEL_BIND_HOST:-0.0.0.0}"
export PANEL_DEV_TLS_CERT="$TLS_CERT"
export PANEL_DEV_TLS_KEY="$TLS_KEY"
export PANEL_HUB_CA_CERT="${PANEL_HUB_CA_CERT:-$CA_CERT}"
export PANEL_WEB_ALLOWED_HOSTS="${PANEL_WEB_ALLOWED_HOSTS:-${FRP_DOMAIN},localhost,127.0.0.1}"

exec bash scripts/dev-up.sh --dev "$@"
