#!/usr/bin/env sh
set -eu

OUT_DIR="${1:-/certs}"
FORCE="${2:-0}"

if [ "$FORCE" != "1" ] && [ -f "$OUT_DIR/ca.crt" ] && [ -f "$OUT_DIR/caddy.crt" ] && [ -f "$OUT_DIR/vsftpd.pem" ]; then
  echo "[certs] Existing lab PKI found in $OUT_DIR (pass 1 to regenerate)."
  exit 0
fi

mkdir -p "$OUT_DIR"
umask 077

echo "[certs] Generating ephemeral Spid3r Stdlib Lab CA..."
openssl req -x509 -newkey rsa:2048 -nodes -days 30 \
  -keyout "$OUT_DIR/ca.key" \
  -out "$OUT_DIR/ca.crt" \
  -subj "/CN=Spid3r Stdlib Lab CA/O=Spid3r Test Lab"

issue_cert() {
  NAME="$1"
  SANS="$2"
  EXT_FILE="$OUT_DIR/$NAME.ext"
  cat > "$EXT_FILE" <<EOF
authorityKeyIdentifier=keyid,issuer
basicConstraints=CA:FALSE
keyUsage=digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=$SANS
EOF
  openssl req -newkey rsa:2048 -nodes \
    -keyout "$OUT_DIR/$NAME.key" \
    -out "$OUT_DIR/$NAME.csr" \
    -subj "/CN=$NAME/O=Spid3r Test Lab"
  openssl x509 -req -in "$OUT_DIR/$NAME.csr" \
    -CA "$OUT_DIR/ca.crt" -CAkey "$OUT_DIR/ca.key" -CAcreateserial \
    -out "$OUT_DIR/$NAME.crt" -days 30 -sha256 -extfile "$EXT_FILE"
  rm -f "$OUT_DIR/$NAME.csr" "$EXT_FILE"
}

issue_cert "postgres" "DNS:postgres,DNS:localhost,IP:127.0.0.1"
issue_cert "mysql"    "DNS:mysql,DNS:mariadb,DNS:localhost,IP:127.0.0.1"
issue_cert "nginx"    "DNS:nginx,DNS:localhost,IP:127.0.0.1"
issue_cert "mailpit"  "DNS:mailpit,DNS:localhost,IP:127.0.0.1"
issue_cert "vsftpd"   "DNS:vsftpd,DNS:localhost,IP:127.0.0.1"
issue_cert "caddy"    "DNS:caddy,DNS:localhost,IP:127.0.0.1"

cat "$OUT_DIR/vsftpd.crt" "$OUT_DIR/vsftpd.key" > "$OUT_DIR/vsftpd.pem"

# Permissions: readable by service containers (postgres copies & chmods 600 on startup)
chmod 644 "$OUT_DIR"/*.crt "$OUT_DIR"/*.key "$OUT_DIR/vsftpd.pem"
echo "[certs] Generated CA + 6 SAN server certificates in $OUT_DIR."
