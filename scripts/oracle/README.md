# redlion-oracle

Signs the ATOM price that the injUSDC market of `contracts/redlion-lend` accepts. One instance, one secp256k1 key.
It never sends transactions: whoever needs a price asks several instances over HTTP and puts their signatures into
its own transaction. The market requires a threshold of them (2 of 3 planned).

Signature: secp256k1 over sha256 of `redlion-oracle/v1|<chain_id>|<market>|<price>|<unix time>`, 64 bytes r||s.
Price: debt coin units per uatom, times 1e18.

## How the price is made

| Step | Rule |
|---|---|
| quote | middle of bid and ask; dropped if the spread is over 1% or it is older than 30 s |
| exchanges | Binance (its two pairs are one vote), Coinbase, OKX, Bybit, Kraken |
| USDT/USD, USDC/USD | three sources each; one further than 1% from the median is dropped, two must remain and two alone must be within 1% of each other |
| median | exchanges further than 2% are dropped, at least 3 must remain |
| controls | CoinGecko and the 30 minute Osmosis average, once a minute |
| refusal to sign | USDC more than 2% off $1; or a CoinGecko price at most 180 s old is more than 5% away and Osmosis does not agree either; or no control price agrees and fewer than 4 exchanges do |

An answer that has not arrived within 8 s is dropped.

HTTP: `/v1/price`, `/v1/sources`, `/status`. Needs Python 3.10+ and python3-cryptography.

    python3 redlion_oracle.py keygen key.pem
    python3 redlion_oracle.py run config.json
    python3 -m unittest test_redlion_oracle
