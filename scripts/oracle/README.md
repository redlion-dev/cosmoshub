# redlion-oracle

Signs prices for the markets of `contracts/redlion-lend` (v1) and for the pool of `contracts/redlion-lend-v2` (v2).
One instance, one secp256k1 key. It never sends transactions: whoever needs a price asks several instances over HTTP
and puts their signatures into its own transaction. The contract requires a threshold of them.

| | Signed text | Price |
|---|---|---|
| v1 | `redlion-oracle/v1\|<chain_id>\|<market>\|<price>\|<unix time>` | debt coin units per uatom, times 1e18 |
| v2 | `redlion-oracle/v2\|<chain_id>\|<pool>\|<denom>\|<price>\|<unix time>` | millionths of a dollar per base unit of the coin, times 1e18 |

The signature is secp256k1 over the sha256 of the text, 64 bytes r||s.

## How the price is made

| Step | Rule |
|---|---|
| quote | middle of bid and ask; dropped if the spread is over 1% or it is older than 30 s |
| exchanges | Binance (its two pairs are one vote), Coinbase, OKX, Bybit, Kraken |
| USDT/USD, USDC/USD | three sources each; one further than 1% from the median is dropped, two must remain and two alone must be within 1% of each other |
| median | exchanges further than 2% are dropped, at least 3 must remain |
| controls | CoinGecko and the 30 minute Osmosis average, once a minute |
| refusal to sign | a CoinGecko price at most 180 s old is more than 5% away and Osmosis does not agree either; or no control price agrees and fewer than 4 exchanges do; for v1 also USDC more than 2% off $1 |

An answer that has not arrived within 8 s is dropped. Signatures are renewed every 5 s and one older than 15 s is not
handed out.

A v1 market is priced in USDC, so it needs USDC at its peg. The v2 pool needs real prices also when a stable coin has
left its peg (liquidations depend on them, and the contract itself stops new borrowing), so v2 signs the real
USDC/USD and adds the warning `usdc-off-peg`.

## Coins of a v2 pool

The config names them:

```json
"pools": [{"address": "<pool>", "coins": [
  {"denom": "uatom", "kind": "atom", "decimals": 6},
  {"denom": "ibc/<USDC>", "kind": "usdc", "decimals": 6}]}]
```

`atom` is the USD price of ATOM, `usdc` the USDC/USD rate. Other kinds are not supported yet: the service refuses to
start with them. liATOM is not signed, the contract derives it from the hub rate and the price of ATOM.

## HTTP

| Path | Answer |
|---|---|
| `/v1/price?market=<address>` | the signed price of a market; `503` with the reason when the instance does not sign |
| `/v2/prices?pool=<address>[&denom=...]` | one signature per coin of the pool |
| `/v1/sources` | what the last price was made of, errors of the sources |
| `/status` | `200 ok ...` or `503 crit ...` for monitoring |

The service listens on `127.0.0.1` by default. To open it, put a reverse proxy with HTTPS and a rate limit in front and
pass only the price paths.

## Running

Needs Python 3.10+, python3-cryptography and a synchronised clock. `redlion-oracle.service` is a systemd unit that runs
it from `/opt/redlion-oracle` with the config `/etc/redlion-oracle/config.json` (see `config.example.json`).

    python3 redlion_oracle.py keygen key.pem
    python3 redlion_oracle.py run config.json
    python3 redlion_oracle.py collect <pool> http://127.0.0.1:9110 https://second https://third
    python3 -m unittest test_redlion_oracle

`collect` prints the `prices` list to put into a transaction; an instance that does not answer is skipped.

## Known limits

- USDC is priced on centralised exchanges only; there is no on-chain control of its bridged form.
- No CoinMarketCap: it needs an API key.
- How the exchanges' rate limits behave over long runs has not been measured.
