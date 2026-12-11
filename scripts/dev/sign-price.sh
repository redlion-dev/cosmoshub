#!/usr/bin/env bash
# Signs one oracle price the way redlion-lend checks it, with openssl only (test keys; the reference for the
# oracle service).
#   sign-price.sh pubkey KEY.pem                       -> 33-byte compressed public key, base64
#   sign-price.sh sign KEY.pem INDEX CHAIN MARKET PRICE TIME -> one SignedPrice, JSON
# PRICE is debt coin units per uatom, times 1e18. Make a key with:
#   openssl ecparam -name secp256k1 -genkey -noout -out KEY.pem
set -euo pipefail
case ${1:?pubkey or sign} in
pubkey)
  openssl ec -in "$2" -pubout -conv_form compressed -outform DER 2>/dev/null | tail -c 33 | base64 -w0
  echo ;;
sign)
  key=$2 index=$3 chain=$4 market=$5 price=$6 time=$7
  der=$(printf '%s' "redlion-oracle/v1|$chain|$market|$price|$time" | openssl dgst -sha256 -sign "$key" | xxd -p -c 256)
  # DER (30 len 02 len r 02 len s) to the 64 bytes r || s
  sig=$(python3 -I -c '
import sys, base64
d = bytes.fromhex(sys.argv[1]); out = b""; i = 2
for _ in range(2):
    n = d[i + 1]; v = d[i + 2:i + 2 + n]; i += 2 + n
    out += v.lstrip(b"\0").rjust(32, b"\0")
print(base64.b64encode(out).decode())' "$der")
  printf '{"signer":%s,"price":"%s","time":%s,"signature":"%s"}\n' "$index" "$price" "$time" "$sig" ;;
*) echo "unknown command $1" >&2; exit 2 ;;
esac
