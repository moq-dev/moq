#!/usr/bin/env bash
# localhost-cert.sh <cert> <key>: write a one-day self-signed certificate for
# localhost and 127.0.0.1. The config is inline because LibreSSL in the dev shell
# has no system-wide openssl.cnf.
set -euo pipefail
umask 077

openssl req -config /dev/stdin -x509 -newkey rsa:2048 -nodes \
    -keyout "$2" -out "$1" -days 1 <<'CONFIG'
[req]
prompt = no
distinguished_name = dn
x509_extensions = extensions
[dn]
CN = localhost
[extensions]
subjectAltName = DNS:localhost,IP:127.0.0.1
CONFIG
