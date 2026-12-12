#!/usr/bin/env bash
# Signs one oracle price the way redlion-lend-v2 checks it (test keys; the reference for the oracle service).
#   sign-price-v2.sh KEY.pem INDEX CHAIN POOL DENOM PRICE TIME -> one SignedPrice, JSON
# PRICE is millionths of a dollar per base unit of the coin, times 1e18. The public key is printed by
# sign-price.sh pubkey.
set -euo pipefail
key=$1 index=$2 chain=$3 pool=$4 denom=$5 price=$6 time=$7
der=$(printf '%s' "redlion-oracle/v2|$chain|$pool|$denom|$price|$time" | openssl dgst -sha256 -sign "$key" | xxd -p -c 256)
# DER (30 len 02 len r 02 len s) to the 64 bytes r || s
sig=$(python3 -I -c '
import sys, base64
d = bytes.fromhex(sys.argv[1]); out = b""; i = 2
for _ in range(2):
    n = d[i + 1]; v = d[i + 2:i + 2 + n]; i += 2 + n
    out += v.lstrip(b"\0").rjust(32, b"\0")
print(base64.b64encode(out).decode())' "$der")
printf '{"signer":%s,"price":"%s","time":%s,"signature":"%s"}\n' "$index" "$price" "$time" "$sig"
