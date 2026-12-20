#!/usr/bin/env python3
"""redlion-oracle: signs prices for redlion-lend markets (v1) and for the redlion-lend-v2 pool.

One instance, one secp256k1 key. It never sends transactions: whoever needs a price (the interface, the
liquidation bot) asks two or three instances over HTTP and puts their signatures into its own transaction.

  redlion_oracle.py keygen KEY.pem                   make a key, print its public key
  redlion_oracle.py pubkey KEY.pem                   print the public key
  redlion_oracle.py run CONFIG.json                  serve
  redlion_oracle.py collect POOL URL [URL ...]       ask instances for the prices of a v2 pool and print the
                                                     `prices` list for a transaction

HTTP:
  /v1/price[?market=ADDR]  signed prices of a v1 market; 503 with the reason when the instance refuses to sign
  /v2/prices[?pool=ADDR]   signed prices of the coins of a v2 pool, one signature per coin
  /v1/sources              what the last price was made of
  /status                  "ok ..." (200) or "crit ..." (503) for monitoring

Needs Python 3.10+ and python3-cryptography.
"""
import base64
import json
import os
import sys
import threading
import time
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor, wait
from datetime import datetime, timezone
from decimal import Decimal, ROUND_FLOOR
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.asymmetric.utils import decode_dss_signature

USER_AGENT = "redlion-oracle"
HTTP_TIMEOUT = 4
FETCH_DEADLINE = 8                  # for a whole answer: a socket timeout alone lets a trickle run for hours
MAX_BODY = 1_000_000

MAX_QUOTE_AGE = 30                  # seconds
MAX_SPREAD = Decimal("0.01")        # between bid and ask
MAX_OUTLIER = Decimal("0.02")       # from the median of the exchanges
MIN_EXCHANGES = 3
MIN_UNCHECKED = 4                  # when no control price agrees
MAX_STABLE_GAP = Decimal("0.01")    # of a USDT/USD or USDC/USD source from their median
MIN_STABLE = 2
MAX_USDC_DEPEG = Decimal("0.02")
MAX_CONTROL_GAP = Decimal("0.05")
CONTROL_EVERY = 60
CONTROL_MAX_AGE = 180
SERVE_MAX_AGE = 15                  # a signature older than this is not handed out
LOG_KEEP_DAYS = 90

# the order of the secp256k1 group, to keep s in its lower half
ORDER = 0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141

OSMOSIS_ATOM = "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2"
# the USDC of pool 3505; pool 3497 turns it one to one into its parts, injUSDC among them
OSMOSIS_USDC = "factory/osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0/alloyed/allUSDC"


# ---------------------------------------------------------------- sources

class Bad(Exception):
    """A response that must not be used."""


def number(x, low=Decimal("1e-9"), high=Decimal(10 ** 12)):
    """A decimal within bounds. Anything long or extreme is refused before arithmetic touches it: one crafted
    exponent can otherwise keep the process busy for minutes."""
    text = str(x)
    if len(text) > 64:
        raise Bad("number too long")
    d = Decimal(text)
    if not d.is_finite() or not low <= d <= high:
        raise Bad(f"out of range: {text}")
    return d


def stamp(x, per_second=1):
    """A time of an exchange, as seconds."""
    return float(number(x, Decimal(10 ** 9 * per_second), Decimal(10 ** 11 * per_second))) / per_second


def mid(bid, ask):
    bid, ask = number(bid), number(ask)
    if ask < bid or (ask - bid) / bid > MAX_SPREAD:
        raise Bad(f"spread: bid {bid} ask {ask}")
    return (bid + ask) / 2


# Each parser takes the decoded JSON and the local time of the fetch, and returns
# {instrument: (mid, time the quote is from)}.

def parse_binance(data, now):
    names = {"ATOMUSDT": "ATOM/USDT", "ATOMUSDC": "ATOM/USDC"}
    out = {}
    for row in data:
        try:
            out[names[row["symbol"]]] = (mid(row["bidPrice"], row["askPrice"]), now)
        except (Bad, KeyError):
            pass
    return out


def parse_coinbase(instrument):
    def parse(data, now):
        return {instrument: (mid(data["bid"], data["ask"]), now)}
    return parse


def parse_okx(data, now):
    if data.get("code") != "0":
        raise Bad(f"okx: {data.get('msg')}")
    row = data["data"][0]
    return {"ATOM/USDT": (mid(row["bidPx"], row["askPx"]), stamp(row["ts"], 1000))}


def parse_bybit(data, now):
    if data.get("retCode") != 0:
        raise Bad(f"bybit: {data.get('retMsg')}")
    row = data["result"]["list"][0]
    return {"ATOM/USDT": (mid(row["bid1Price"], row["ask1Price"]), stamp(data["time"], 1000))}


def parse_kraken(data, now):
    if data.get("error"):
        raise Bad(f"kraken: {data['error']}")
    names = {"ATOMUSD": "ATOM/USD", "USDTZUSD": "USDT/USD", "USDCUSD": "USDC/USD"}
    out = {}
    for key, row in data["result"].items():
        try:
            out[names[key]] = (mid(row["b"][0], row["a"][0]), now)
        except (Bad, KeyError):
            pass
    return out


def parse_bitstamp(instrument):
    def parse(data, now):
        return {instrument: (mid(data["bid"], data["ask"]), now)}
    return parse


def parse_coingecko(data, now):
    row = data["cosmos"]
    return {"ATOM/USD": (number(row["usd"]), stamp(row["last_updated_at"]))}


def parse_osmosis(data, now):
    return {"ATOM/USDC": (number(data["arithmetic_twap"]), now)}


def osmosis_url():
    start = datetime.fromtimestamp(time.time() - 1800, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    query = urllib.parse.urlencode({"pool_id": 3505, "base_asset": OSMOSIS_ATOM,
                                    "quote_asset": OSMOSIS_USDC, "start_time": start})
    return "https://lcd.osmosis.zone/osmosis/twap/v1beta1/ArithmeticTwapToNow?" + query


# name -> (url, parser). One name is one source; the five in EXCHANGES vote on the price.
SOURCES = {
    "binance": ('https://data-api.binance.vision/api/v3/ticker/bookTicker?symbols=["ATOMUSDT","ATOMUSDC"]',
                parse_binance),
    "coinbase": ("https://api.exchange.coinbase.com/products/ATOM-USD/ticker", parse_coinbase("ATOM/USD")),
    "okx": ("https://www.okx.com/api/v5/market/ticker?instId=ATOM-USDT", parse_okx),
    "bybit": ("https://api.bybit.com/v5/market/tickers?category=spot&symbol=ATOMUSDT", parse_bybit),
    "kraken": ("https://api.kraken.com/0/public/Ticker?pair=ATOMUSD,USDTUSD,USDCUSD", parse_kraken),
    "coinbase-usdt": ("https://api.exchange.coinbase.com/products/USDT-USD/ticker", parse_coinbase("USDT/USD")),
    "bitstamp-usdt": ("https://www.bitstamp.net/api/v2/ticker/usdtusd/", parse_bitstamp("USDT/USD")),
    "bitstamp-usdc": ("https://www.bitstamp.net/api/v2/ticker/usdcusd/", parse_bitstamp("USDC/USD")),
    "gemini-usdc": ("https://api.gemini.com/v1/pubticker/usdcusd", parse_bitstamp("USDC/USD")),
}
EXCHANGES = ("binance", "coinbase", "okx", "bybit", "kraken")
CONTROLS = {
    "coingecko": ("https://api.coingecko.com/api/v3/simple/price?ids=cosmos&vs_currencies=usd"
                  "&include_last_updated_at=true", parse_coingecko),
    "osmosis": (osmosis_url, parse_osmosis),
}


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """No source needs one, and urllib reads the whole body of a redirect without any limit."""

    def redirect_request(self, *args):
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def fetch(url, parser):
    url = url() if callable(url) else urllib.parse.quote(url, safe=":/?=&,")
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT, "Accept": "application/json"})
    # quotes without a time of their own date from the question, not from the end of a slow answer
    asked, deadline = time.time(), time.monotonic() + FETCH_DEADLINE
    body = b""
    with OPENER.open(request, timeout=HTTP_TIMEOUT) as response:
        while len(body) <= MAX_BODY:
            part = response.read1(65536)
            if time.monotonic() > deadline:
                raise Bad("answer too slow")
            if not part:
                break
            body += part
    if len(body) > MAX_BODY:
        raise Bad("response too large")
    return parser(json.loads(body, parse_float=Decimal), asked)


# ---------------------------------------------------------------- the price

def median(values):
    s = sorted(values)
    n = len(s)
    return s[n // 2] if n % 2 else (s[n // 2 - 1] + s[n // 2]) / 2


def gap(a, b):
    return abs(a - b) / b


class Refuse(Exception):
    """No price may be signed now."""


def fresh(quotes, source, instrument, now, max_age=MAX_QUOTE_AGE):
    q = quotes.get(source, {}).get(instrument)
    if q and -max_age <= now - q[1] <= max_age:
        return q[0]
    return None


def stable(quotes, instrument, sources, now):
    """The rate, and warnings about the sources that are missing or were dropped as outliers."""
    named = {s: v for s in sources if (v := fresh(quotes, s, instrument, now)) is not None}
    found = list(named.values())
    if len(found) < MIN_STABLE:
        raise Refuse(f"no {instrument} rate")
    # one wrong source is dropped; it neither moves the rate nor stops the service
    middle = median(found)
    kept = [v for v in found if gap(v, middle) <= MAX_STABLE_GAP]
    # two alone must agree with each other, not merely with the point between them
    if len(kept) < MIN_STABLE or (len(kept) == 2 and gap(max(kept), min(kept)) > MAX_STABLE_GAP):
        raise Refuse(f"{instrument} sources disagree")
    coin = instrument[:4].lower()
    notes = [f"no-{coin}-{s}" for s in sources if s not in named]
    return median(kept), notes + [f"outlier-{coin}-{s}" for s, v in named.items() if v not in kept]


def compute(quotes, controls, now, enforce_peg=True):
    """quotes, controls: {source: {instrument: (mid, time)}}. Returns the price of 1 ATOM in USDC and how it
    was made, or raises Refuse. A v1 market is priced in USDC, so it needs USDC at its peg (`enforce_peg`); the v2
    pool signs the real USD price of each coin, depegged or not, and leaves it to the contract to stop new risk."""
    usdt, usdt_dropped = stable(quotes, "USDT/USD", ("kraken", "coinbase-usdt", "bitstamp-usdt"), now)
    usdc, usdc_dropped = stable(quotes, "USDC/USD", ("kraken", "bitstamp-usdc", "gemini-usdc"), now)
    off_peg = gap(usdc, Decimal(1)) > MAX_USDC_DEPEG
    if off_peg and enforce_peg:
        raise Refuse("USDC is off its peg")

    rates = {"USD": Decimal(1), "USDT": usdt, "USDC": usdc}
    votes = {}
    for source in EXCHANGES:
        usd = []
        for quote_coin, rate in rates.items():
            value = fresh(quotes, source, f"ATOM/{quote_coin}", now)
            if value is not None:
                usd.append(value * rate)
        # two pairs of one exchange are one vote; if they disagree, none
        if usd and gap(max(usd), min(usd)) <= MAX_OUTLIER:
            votes[source] = sum(usd) / len(usd)
    if len(votes) < MIN_EXCHANGES:
        raise Refuse(f"only {len(votes)} exchanges")
    middle = median(votes.values())
    kept = {s: v for s, v in votes.items() if gap(v, middle) <= MAX_OUTLIER}
    if len(kept) < MIN_EXCHANGES:
        raise Refuse(f"only {len(kept)} exchanges agree")
    in_usd = median(kept.values())
    price = in_usd / usdc

    warnings = sorted(f"no-{s}" for s in EXCHANGES if s not in votes)
    warnings += sorted(f"outlier-{s}" for s in votes if s not in kept)
    warnings += usdt_dropped + usdc_dropped
    if off_peg:
        warnings.append("usdc-off-peg")
    checked, agreed = {}, []
    for source, instrument, mine in (("coingecko", "ATOM/USD", in_usd), ("osmosis", "ATOM/USDC", price)):
        value = fresh(controls, source, instrument, now, CONTROL_MAX_AGE)
        if value is None:
            warnings.append(f"no-{source}")
            continue
        checked[source] = value
        if gap(mine, value) <= MAX_CONTROL_GAP:
            agreed.append(source)
        else:
            warnings.append(f"far-{source}")
    # Only CoinGecko can veto, and only if nothing agrees. The Osmosis average runs half an hour behind: alone it
    # would silence the oracle during a fall, which is when liquidations need it.
    if "coingecko" in checked and not agreed:
        raise Refuse("the controls disagree: " + " ".join(f"{s}={v:.4f}" for s, v in checked.items()))
    # With nothing outside the exchanges to compare with, a bare majority of them is not enough.
    if not agreed:
        warnings.append("no-control")
        if len(kept) < MIN_UNCHECKED:
            raise Refuse(f"no control price and only {len(kept)} exchanges agree")
    return price, {"price_usdc": price, "price_usd": in_usd, "usdt_usd": usdt, "usdc_usd": usdc,
                   "exchanges": votes, "used": sorted(kept), "controls": checked, "warnings": warnings, "off_peg": off_peg}


def chain_price(price, debt_decimals):
    """Debt coin units per uatom, times 1e18: what the contract takes."""
    return int(price.scaleb(18 + debt_decimals - 6).to_integral_value(ROUND_FLOOR))


def usd_price_units(usd, decimals):
    """What redlion-lend-v2 takes: millionths of a dollar per base unit of a coin of `decimals`, times 1e18."""
    return int(Decimal(usd).scaleb(24 - decimals).to_integral_value(ROUND_FLOOR))


# ---------------------------------------------------------------- signing

def load_key(path):
    with open(path, "rb") as f:
        key = serialization.load_pem_private_key(f.read(), password=None)
    if not isinstance(key, ec.EllipticCurvePrivateKey) or key.curve.name != "secp256k1":
        raise SystemExit(f"{path} is not a secp256k1 key")
    return key


def keygen(path):
    key = ec.generate_private_key(ec.SECP256K1())
    pem = key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8,
                            serialization.NoEncryption())
    # never overwrite: a replaced key means a week without this signer
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "wb") as f:
        f.write(pem)
    return key


def public_key(key):
    raw = key.public_key().public_bytes(serialization.Encoding.X962, serialization.PublicFormat.CompressedPoint)
    return base64.b64encode(raw).decode()


def message(chain_id, market, price, when):
    return f"redlion-oracle/v1|{chain_id}|{market}|{price}|{when}"


def message_v2(chain_id, pool, denom, price, when):
    """What redlion-lend-v2 checks (contracts/redlion-lend-v2/src/oracle.rs): the coin is part of it."""
    return f"redlion-oracle/v2|{chain_id}|{pool}|{denom}|{price}|{when}"


def sign(key, chain_id, market, price, when):
    return sign_text(key, message(chain_id, market, price, when))


def sign_text(key, text):
    der = key.sign(text.encode(), ec.ECDSA(hashes.SHA256()))
    r, s = decode_dss_signature(der)
    s = min(s, ORDER - s)
    return base64.b64encode(r.to_bytes(32, "big") + s.to_bytes(32, "big")).decode()


# ---------------------------------------------------------------- service

def load_config(path):
    with open(path, encoding="utf-8") as f:
        cfg = json.load(f)
    if not isinstance(cfg["chain_id"], str) or not 0 <= int(cfg["signer"]) < 5:
        raise SystemExit("config: chain_id and signer (0..4) are required")
    for m in cfg.get("markets", []):
        if "|" in m["address"] or not 0 <= int(m["debt_decimals"]) <= 18:
            raise SystemExit(f"config: bad market {m}")
    for p in cfg.get("pools", []):
        if not isinstance(p.get("address"), str) or not p["address"] or "|" in p["address"]:
            raise SystemExit(f"config: bad pool {p}")
        denoms = [c.get("denom") for c in p.get("coins", [])]
        if not denoms or len(set(denoms)) != len(denoms):
            raise SystemExit(f"config: a pool lists its coins once each: {p['address']}")
        for c in p["coins"]:
            if not isinstance(c.get("denom"), str) or not c["denom"] or "|" in c["denom"]:
                raise SystemExit(f"config: bad coin {c}")
            if c.get("kind") not in COIN_KINDS:
                raise SystemExit(f"config: coin {c['denom']}: kind is one of {', '.join(COIN_KINDS)}")
            if not isinstance(c.get("decimals"), int) or not 0 <= c["decimals"] <= 18:
                raise SystemExit(f"config: coin {c['denom']}: decimals 0..18")
    return cfg


# what a coin of a v2 pool is priced as: "atom" the ATOM price, "usdc" the USDC/USD rate (a USDC bridged in)
COIN_KINDS = ("atom", "usdc")


class Oracle:
    def __init__(self, cfg, key):
        self.cfg, self.key = cfg, key
        self.quotes, self.controls = {}, {}
        self.errors = {}
        self.running = {}
        self.controls_at = float("-inf")
        self.pool = ThreadPoolExecutor(max_workers=len(SOURCES) + len(CONTROLS))
        self.lock = threading.Lock()
        self.state = {"time": 0, "refused": "starting", "refused_v1": None, "signed": {}, "signed2": {}, "info": {}}

    def collect(self, table, store):
        started = []
        for name, spec in table.items():
            # a source that has not finished is not asked again, so it can hold one worker at most
            if name not in self.running:
                self.running[name] = self.pool.submit(fetch, *spec)
                started.append(self.running[name])
        # only for what was asked now: a source that hangs must not slow every round
        wait(started, timeout=FETCH_DEADLINE)
        for name in table:
            if not self.running[name].done():
                self.errors[name] = "no answer in time"
                continue
            future = self.running.pop(name)
            # not future.result(): raising here would tie the failed answer into a cycle that keeps it in memory
            e = future.exception()  # one broken source must never stop the others
            if e is None:
                store[name] = {**store.get(name, {}), **future.result()}
                self.errors.pop(name, None)
            else:
                self.errors[name] = f"{type(e).__name__}: {e}"[:200]

    def tick(self):
        if time.monotonic() - self.controls_at >= CONTROL_EVERY:
            self.controls_at = time.monotonic()
            self.collect(CONTROLS, self.controls)
        self.collect(SOURCES, self.quotes)
        self.publish(time.time())

    def publish(self, now):
        when = int(now)
        try:
            price, info = compute(self.quotes, self.controls, now, enforce_peg=False)
        except Exception as e:  # whatever goes wrong, say so instead of going quiet
            if not isinstance(e, Refuse):
                e = f"error {type(e).__name__}"
            state = {"time": when, "refused": str(e), "refused_v1": None, "signed": {}, "signed2": {}, "info": {}}
        else:
            chain_id, signer = self.cfg["chain_id"], int(self.cfg["signer"])
            # a v1 market is priced in USDC: not while USDC is off its peg
            refused_v1 = "USDC is off its peg" if info["off_peg"] else None
            signed = {}
            for m in self.cfg.get("markets", []) if not refused_v1 else []:
                value = chain_price(price, int(m["debt_decimals"]))
                signed[m["address"]] = {
                    "signer": signer, "price": str(value), "time": when,
                    "signature": sign(self.key, chain_id, m["address"], value, when),
                }
            # the v2 pool: the real USD price of every coin, one signature each
            signed2 = {}
            for p in self.cfg.get("pools", []):
                rows = []
                for c in p["coins"]:
                    usd = info["price_usd"] if c["kind"] == "atom" else info["usdc_usd"]
                    value = usd_price_units(usd, c["decimals"])
                    rows.append({
                        "denom": c["denom"], "signer": signer, "price": str(value), "time": when,
                        "signature": sign_text(self.key, message_v2(chain_id, p["address"], c["denom"], value, when)),
                    })
                signed2[p["address"]] = rows
            state = {"time": when, "refused": None, "refused_v1": refused_v1, "signed": signed, "signed2": signed2, "info": info}
        with self.lock:
            changed = state["refused"] != self.state["refused"]
            self.state = state
        if changed:
            print(f"refusing to sign: {state['refused']}" if state["refused"] else "signing", flush=True)
        self.record(state)

    def record(self, state):
        directory = self.cfg.get("log_dir")
        if not directory:
            return
        day = datetime.fromtimestamp(state["time"], timezone.utc).strftime("%Y-%m-%d")
        path = os.path.join(directory, f"{day}.jsonl")
        new = not os.path.exists(path)
        with open(path, "a", encoding="utf-8") as f:
            f.write(json.dumps(state, default=str, separators=(",", ":")) + "\n")
        if new:
            names = sorted(n for n in os.listdir(directory) if n.endswith(".jsonl"))
            for name in names[:-LOG_KEEP_DAYS]:
                os.remove(os.path.join(directory, name))

    def answer(self, path, query, now):
        """(status, content type, body) for a GET."""
        with self.lock:
            state = self.state
        old = now - state["time"] > SERVE_MAX_AGE
        reason = "stale" if old else state["refused"]
        if path == "/status":
            if reason:
                return 503, "text/plain", f"crit {reason}"
            if state.get("refused_v1") and self.cfg.get("markets"):
                return 503, "text/plain", f"crit {state['refused_v1']} (v1 markets)"
            info = state["info"]
            warn = " warn=" + ",".join(info["warnings"]) if info["warnings"] else ""
            return 200, "text/plain", f"ok price={info['price_usdc']:.4f} n={len(info['used'])}{warn}"
        if path == "/v1/sources":
            body = {"time": state["time"], "refused": reason, **state["info"], "errors": self.errors.copy()}
            return 200, "application/json", json.dumps(body, default=str)
        if path == "/v1/price":
            reason = reason or state.get("refused_v1")
            if reason:
                return 503, "application/json", json.dumps({"error": reason})
            market = urllib.parse.parse_qs(query).get("market", [None])[0]
            signed = state["signed"]
            if market is not None:
                if market not in signed:
                    return 404, "application/json", json.dumps({"error": "unknown market"})
                signed = {market: signed[market]}
            return 200, "application/json", json.dumps({
                "chain_id": self.cfg["chain_id"], "price_usdc": str(state["info"]["price_usdc"]), "markets": signed})
        if path == "/v2/prices":
            if reason:
                return 503, "application/json", json.dumps({"error": reason})
            query = urllib.parse.parse_qs(query)
            pool = query.get("pool", [None])[0]
            pools = state["signed2"]
            if pool is not None and pool not in pools:
                return 404, "application/json", json.dumps({"error": "unknown pool"})
            wanted = set(query.get("denom", []))
            body = {"chain_id": self.cfg["chain_id"], "pools": {
                a: [r for r in rows if not wanted or r["denom"] in wanted]
                for a, rows in pools.items() if pool is None or a == pool}}
            return 200, "application/json", json.dumps(body)
        return 404, "text/plain", "not found"

    def loop(self):
        interval = float(self.cfg.get("interval", 5))
        while True:
            started = time.monotonic()
            try:
                self.tick()
            except Exception as e:  # keep serving; the state goes stale and monitoring sees it
                print(f"tick failed: {type(e).__name__}: {e}", flush=True)
            time.sleep(max(0.5, interval - (time.monotonic() - started)))


def serve(oracle):
    origin = oracle.cfg.get("cors_origin")

    class Handler(BaseHTTPRequestHandler):
        timeout = 10

        def do_GET(self):
            path, _, query = self.path.partition("?")
            status, kind, body = oracle.answer(path, query, time.time())
            data = body.encode()
            self.send_response(status)
            self.send_header("Content-Type", kind + "; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Cache-Control", "no-store")
            if origin:
                self.send_header("Access-Control-Allow-Origin", origin)
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *args):
            pass

    host, _, port = oracle.cfg.get("listen", "127.0.0.1:9110").rpartition(":")
    threading.Thread(target=oracle.loop, daemon=True).start()
    ThreadingHTTPServer((host, int(port)), Handler).serve_forever()


def assemble(pool, answers):
    """The `prices` list of a v2 transaction from the answers of several instances (each the decoded
    /v2/prices?pool=... answer): per coin, every signature. Which signatures the contract takes is its business:
    it needs the threshold and drops what is stale or does not verify."""
    by_coin = {}
    for a in answers:
        for row in a["pools"].get(pool, []):
            by_coin.setdefault(row["denom"], []).append(
                {"signer": row["signer"], "price": row["price"], "time": row["time"], "signature": row["signature"]})
    return [{"denom": d, "signatures": sorted(sigs, key=lambda x: x["signer"])} for d, sigs in by_coin.items()]


def collect(pool, urls):
    answers = []
    for url in urls:
        try:
            query = urllib.parse.urlencode({"pool": pool})
            answers.append(fetch(url.rstrip("/") + "/v2/prices?" + query, lambda data, now: data))
        except Exception as e:  # an instance that is down is the reason for asking several
            print(f"{url}: {type(e).__name__}: {e}", file=sys.stderr)
    if not answers:
        raise SystemExit("no instance answered")
    return assemble(pool, answers)


def main(argv):
    if len(argv) == 3 and argv[1] == "keygen":
        print(public_key(keygen(argv[2])))
    elif len(argv) == 3 and argv[1] == "pubkey":
        print(public_key(load_key(argv[2])))
    elif len(argv) >= 4 and argv[1] == "collect":
        print(json.dumps(collect(argv[2], argv[3:])))
    elif len(argv) == 3 and argv[1] == "run":
        cfg = load_config(argv[2])
        key = load_key(cfg["key"])
        print(f"signer {cfg['signer']}, public key {public_key(key)}, {len(cfg.get('markets', []))} markets, "
              f"{len(cfg.get('pools', []))} pools", flush=True)
        serve(Oracle(cfg, key))
    else:
        raise SystemExit(__doc__)


if __name__ == "__main__":
    main(sys.argv)
