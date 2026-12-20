import base64
import gc
import json
import os
import tempfile
import threading
import time
import unittest
import urllib.error
import weakref
from decimal import Decimal as D
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.asymmetric.utils import encode_dss_signature

import redlion_oracle as o

NOW = 1_800_000_000.0
MARKET = "cosmos1market"


def good(atom="1.0100", usdt="0.9995", usdc="0.9999", at=NOW):
    """Every source answering, all in agreement."""
    a, t, c = D(atom), D(usdt), D(usdc)
    q = {
        "binance": {"ATOM/USDT": (a / t, at), "ATOM/USDC": (a / c, at)},
        "coinbase": {"ATOM/USD": (a, at)},
        "okx": {"ATOM/USDT": (a / t, at)},
        "bybit": {"ATOM/USDT": (a / t, at)},
        "kraken": {"ATOM/USD": (a, at), "USDT/USD": (t, at), "USDC/USD": (c, at)},
        "coinbase-usdt": {"USDT/USD": (t, at)},
        "bitstamp-usdt": {"USDT/USD": (t, at)},
        "bitstamp-usdc": {"USDC/USD": (c, at)},
        "gemini-usdc": {"USDC/USD": (c, at)},
    }
    controls = {"coingecko": {"ATOM/USD": (a, at)}, "osmosis": {"ATOM/USDC": (a / c, at)}}
    return q, controls


def close(a, b):
    return abs(a - b) / b < D("0.0000001")


class Price(unittest.TestCase):
    def test_all_agree(self):
        price, info = o.compute(*good(), NOW)
        self.assertTrue(close(price, D("1.0100") / D("0.9999")))
        self.assertEqual(len(info["used"]), 5)
        self.assertEqual(info["warnings"], [])

    def test_one_wild_exchange_is_dropped(self):
        q, c = good()
        q["coinbase"]["ATOM/USD"] = (D("1.5"), NOW)
        price, info = o.compute(q, c, NOW)
        self.assertTrue(close(price, D("1.0100") / D("0.9999")))
        self.assertIn("outlier-coinbase", info["warnings"])

    def test_two_wild_exchanges_move_nothing(self):
        q, c = good()
        q["coinbase"]["ATOM/USD"] = (D("2"), NOW)
        q["kraken"]["ATOM/USD"] = (D("2"), NOW)
        price, _ = o.compute(q, c, NOW)
        self.assertTrue(close(price, D("1.0100") / D("0.9999")))

    def test_needs_three(self):
        q, c = good()
        for s in ("binance", "okx", "bybit"):
            del q[s]
        with self.assertRaisesRegex(o.Refuse, "only 2"):
            o.compute(q, c, NOW)
        q, c = good()
        q["binance"] = {}
        q["coinbase"]["ATOM/USD"] = (D("1.2"), NOW)
        q["okx"]["ATOM/USDT"] = (D("0.8"), NOW)
        with self.assertRaisesRegex(o.Refuse, "agree"):
            o.compute(q, c, NOW)

    def test_old_quotes_do_not_count(self):
        q, c = good(at=NOW - 31)
        with self.assertRaises(o.Refuse):
            o.compute(q, c, NOW)
        q, c = good(at=NOW + 31)  # a clock far off
        with self.assertRaises(o.Refuse):
            o.compute(q, c, NOW)

    def test_binance_is_one_vote_and_none_when_its_pairs_disagree(self):
        q, c = good()
        q["binance"]["ATOM/USDC"] = (D("1.2"), NOW)
        _, info = o.compute(q, c, NOW)
        self.assertNotIn("binance", info["exchanges"])
        self.assertIn("no-binance", info["warnings"])

    def test_stable_coins(self):
        q, c = good()
        for s in ("kraken", "coinbase-usdt", "bitstamp-usdt"):
            q[s].pop("USDT/USD")
        with self.assertRaisesRegex(o.Refuse, "no USDT"):
            o.compute(q, c, NOW)
        # one wrong source neither moves the rate nor stops the service
        for source, instrument in (("bitstamp-usdc", "USDC/USD"), ("coinbase-usdt", "USDT/USD")):
            q, c = good()
            q[source][instrument] = (D("1.5"), NOW)
            price, _ = o.compute(q, c, NOW)
            self.assertTrue(close(price, D("1.0100") / D("0.9999")))
        # one source alone is not a rate, and two that differ are none
        q, c = good()
        del q["gemini-usdc"]
        q["kraken"].pop("USDC/USD")
        with self.assertRaisesRegex(o.Refuse, "no USDC"):
            o.compute(q, c, NOW)
        q["kraken"]["USDC/USD"] = (D("0.97"), NOW)
        with self.assertRaisesRegex(o.Refuse, "disagree"):
            o.compute(q, c, NOW)
        q["kraken"]["USDC/USD"] = (D("1.0195"), NOW)  # each within 1% of the middle, 2% apart
        with self.assertRaisesRegex(o.Refuse, "disagree"):
            o.compute(q, c, NOW)
        q, c = good()
        q["gemini-usdc"]["USDC/USD"] = (D("1.5"), NOW)
        self.assertIn("outlier-usdc-gemini-usdc", o.compute(q, c, NOW)[1]["warnings"])
        del q["gemini-usdc"]
        self.assertIn("no-usdc-gemini-usdc", o.compute(q, c, NOW)[1]["warnings"])
        with self.assertRaisesRegex(o.Refuse, "peg"):
            o.compute(*good(usdc="0.97"), NOW)
        # USDT off its peg is converted, not refused
        price, _ = o.compute(*good(usdt="0.95"), NOW)
        self.assertTrue(close(price, D("1.0100") / D("0.9999")))

    def test_controls(self):
        q, c = good()
        c["coingecko"]["ATOM/USD"] = (D("1.2"), NOW)
        _, info = o.compute(q, c, NOW)
        self.assertIn("far-coingecko", info["warnings"])
        c["osmosis"]["ATOM/USDC"] = (D("0.9"), NOW)
        with self.assertRaisesRegex(o.Refuse, "controls"):
            o.compute(q, c, NOW)
        del c["osmosis"]
        with self.assertRaisesRegex(o.Refuse, "controls"):
            o.compute(q, c, NOW)
        # the half hour average lags in a fall: alone it only warns
        _, info = o.compute(q, {"osmosis": {"ATOM/USDC": (D("1.2"), NOW)}}, NOW)
        self.assertIn("far-osmosis", info["warnings"])
        # and an old CoinGecko price vetoes nothing
        o.compute(q, {"coingecko": {"ATOM/USD": (D("1.2"), NOW - 181)}}, NOW)
        # without any control the exchanges decide, and monitoring is told
        _, info = o.compute(q, {}, NOW)
        self.assertEqual(info["warnings"], ["no-coingecko", "no-osmosis", "no-control"])
        # then four of them have to agree, not three
        del q["okx"]
        o.compute(q, {}, NOW)
        del q["bybit"]
        for controls in ({}, {"coingecko": {"ATOM/USD": (D("1.01"), NOW - 181)}},
                         {"osmosis": {"ATOM/USDC": (D("1.2"), NOW)}}):
            with self.assertRaisesRegex(o.Refuse, "no control"):
                o.compute(q, controls, NOW)
        # with a control that agrees three are enough
        o.compute(q, {"coingecko": {"ATOM/USD": (D("1.01"), NOW)}}, NOW)

    def test_chain_units(self):
        self.assertEqual(o.chain_price(D("1.01"), 6), 1_010_000_000_000_000_000)
        self.assertEqual(o.chain_price(D("1.01"), 18), 1_010_000_000_000_000_000 * 10 ** 12)


class Parsers(unittest.TestCase):
    """Shapes of the real answers, read on 2026-12-10."""

    def test_real_shapes(self):
        cases = [
            (o.parse_binance, [{"symbol": "ATOMUSDT", "bidPrice": "1.01000000", "askPrice": "1.01100000"}],
             "ATOM/USDT"),
            (o.parse_coinbase("ATOM/USD"), {"ask": "1.0111", "bid": "1.0102", "price": "1.0102"}, "ATOM/USD"),
            (o.parse_okx, {"code": "0", "data": [{"askPx": "1.011", "bidPx": "1.01", "ts": "1796901990264"}]},
             "ATOM/USDT"),
            (o.parse_bybit, {"retCode": 0, "result": {"list": [{"bid1Price": "1.01", "ask1Price": "1.012"}]},
                             "time": 1796901991174}, "ATOM/USDT"),
            (o.parse_kraken, {"error": [], "result": {
                "ATOMUSD": {"a": ["1.011100"], "b": ["1.009700"]},
                "USDTZUSD": {"a": ["0.99950"], "b": ["0.99949"]}}}, "USDT/USD"),
            (o.parse_bitstamp("USDC/USD"), {"bid": "0.99984", "ask": "0.99998"}, "USDC/USD"),
            (o.parse_coingecko, {"cosmos": {"usd": 1.01, "last_updated_at": 1796901981}}, "ATOM/USD"),
            (o.parse_osmosis, {"arithmetic_twap": "1.008305148530163296"}, "ATOM/USDC"),
        ]
        for parser, data, instrument in cases:
            self.assertIn(instrument, parser(data, NOW))

    def test_bad_answers(self):
        for bid, ask in [("0", "1"), ("-1", "1"), ("1.02", "1"), ("1", "1.02"), ("NaN", "1"), ("1", "Infinity")]:
            with self.assertRaises(o.Bad):
                o.mid(bid, ask)
        for crafted in ["1e-999999999", "1e999999999", "9" * 100]:
            with self.assertRaises(o.Bad):
                o.number(crafted)
            with self.assertRaises(o.Bad):
                o.parse_coingecko({"cosmos": {"usd": 1, "last_updated_at": D(crafted)}}, NOW)
        with self.assertRaises(o.Bad):
            o.parse_okx({"code": "51001", "msg": "no", "data": []}, NOW)
        with self.assertRaises(o.Bad):
            o.parse_kraken({"error": ["EGeneral:Too many requests"]}, NOW)


class Signing(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.path = os.path.join(self.dir.name, "key.pem")
        self.key = o.keygen(self.path)

    def tearDown(self):
        self.dir.cleanup()

    def verify(self, signature, text):
        raw = base64.b64decode(signature)
        self.assertEqual(len(raw), 64)
        s = int.from_bytes(raw[32:], "big")
        self.assertLessEqual(s, o.ORDER // 2)
        der = encode_dss_signature(int.from_bytes(raw[:32], "big"), s)
        self.key.public_key().verify(der, text.encode(), ec.ECDSA(hashes.SHA256()))

    def test_key_file(self):
        self.assertEqual(o.public_key(o.load_key(self.path)), o.public_key(self.key))
        self.assertEqual(len(base64.b64decode(o.public_key(self.key))), 33)
        with self.assertRaises(FileExistsError):
            o.keygen(self.path)

    def test_what_is_signed(self):
        for _ in range(20):
            self.verify(o.sign(self.key, "c", MARKET, 5, 7), "redlion-oracle/v1|c|cosmos1market|5|7")
        with self.assertRaises(InvalidSignature):
            self.verify(o.sign(self.key, "c", MARKET, 5, 7), "redlion-oracle/v1|c|cosmos1other|5|7")

    def service(self, **extra):
        cfg = {"chain_id": "cosmoshub-4", "signer": 2, "markets": [{"address": MARKET, "debt_decimals": 6}], **extra}
        return o.Oracle(cfg, self.key)

    def test_serving(self):
        service = self.service(log_dir=self.dir.name)
        self.assertEqual(service.answer("/v1/price", "", NOW)[0], 503)
        service.quotes, service.controls = good()
        service.publish(NOW)
        status, _, body = service.answer("/v1/price", "market=" + MARKET, NOW + 5)
        self.assertEqual(status, 200)
        signed = json.loads(body)["markets"][MARKET]
        self.assertEqual((signed["signer"], signed["time"]), (2, int(NOW)))
        self.verify(signed["signature"], o.message("cosmoshub-4", MARKET, signed["price"], signed["time"]))
        self.assertEqual(service.answer("/v1/price", "market=cosmos1other", NOW)[0], 404)
        self.assertEqual(service.answer("/status", "", NOW)[::2], (200, "ok price=1.0101 n=5"))
        # nothing old is handed out
        self.assertEqual(service.answer("/status", "", NOW + 16)[::2], (503, "crit stale"))
        self.assertEqual(service.answer("/v1/price", "", NOW + 16)[0], 503)
        # and nothing after a refusal
        service.quotes = {}
        service.publish(NOW + 20)
        status, _, body = service.answer("/v1/price", "", NOW + 20)
        self.assertEqual((status, json.loads(body)), (503, {"error": "no USDT/USD rate"}))
        self.assertEqual(len([n for n in os.listdir(self.dir.name) if n.endswith(".jsonl")]), 1)

    def test_a_broken_source_does_not_stop_the_others(self):
        service = self.service()
        real = o.fetch
        try:
            def fake(url, parser):
                if parser is o.parse_okx:
                    raise TimeoutError("slow")
                q, _ = good()
                name = next(n for n, spec in o.SOURCES.items() if spec[1] is parser)
                return q[name]
            o.fetch = fake
            store = {}
            service.collect(o.SOURCES, store)
        finally:
            o.fetch = real
        self.assertNotIn("okx", store)
        self.assertEqual(len(store), len(o.SOURCES) - 1)
        self.assertIn("slow", service.errors["okx"])

    def test_a_hanging_source_does_not_stop_the_service(self):
        service = self.service()
        release = threading.Event()
        real, deadline, calls = o.fetch, o.FETCH_DEADLINE, []
        try:
            def fake(url, parser):
                if parser is o.parse_okx:
                    calls.append(1)
                    release.wait(10)
                return {}
            o.fetch, o.FETCH_DEADLINE = fake, 0.2
            started, store = time.monotonic(), {}
            service.collect(o.SOURCES, store)
            service.collect(o.SOURCES, store)
            self.assertLess(time.monotonic() - started, 2)
            self.assertEqual((len(calls), service.errors["okx"]), (1, "no answer in time"))
            third = time.monotonic()
            service.collect(o.SOURCES, store)
            self.assertLess(time.monotonic() - third, 0.15, "a hung source must not slow later rounds")
        finally:
            release.set()
            o.fetch, o.FETCH_DEADLINE = real, deadline

    def test_a_trickled_answer_is_dropped(self):
        class Trickle(BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(200)
                self.end_headers()
                try:
                    for _ in range(50):
                        self.wfile.write(b" ")
                        time.sleep(0.05)
                except OSError:
                    pass

            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Trickle)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        deadline = o.FETCH_DEADLINE
        try:
            o.FETCH_DEADLINE = 0.3
            with self.assertRaisesRegex(o.Bad, "too slow"):
                o.fetch(f"http://127.0.0.1:{server.server_address[1]}/", o.parse_osmosis)
        finally:
            o.FETCH_DEADLINE = deadline
            server.shutdown()
            server.server_close()

    def test_no_redirects(self):
        class Elsewhere(BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(302)
                self.send_header("Location", "/again")
                self.end_headers()
                try:
                    self.wfile.write(b" " * 10_000)
                except OSError:
                    pass

            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Elsewhere)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with self.assertRaisesRegex(urllib.error.HTTPError, "302"):
                o.fetch(f"http://127.0.0.1:{server.server_address[1]}/", o.parse_osmosis)
        finally:
            server.shutdown()
            server.server_close()

    def test_a_failed_answer_is_not_kept(self):
        class Answer:
            pass

        kept, real = [], o.fetch

        def fake(url, parser):
            answer = Answer()
            kept.append(weakref.ref(answer))
            raise o.Bad("no")

        service = self.service()
        gc.disable()
        try:
            o.fetch = fake
            service.collect({"okx": (None, None)}, {})
            time.sleep(0.05)
            self.assertIsNone(kept[0]())
        finally:
            o.fetch = real
            gc.enable()


POOL = "cosmos1pool"
INJ_USDC = "ibc/E107DB3E8AABB49C87CB737A1ABBFDBA9803ECAE05E295D8D7A0B1A7FE83706C"
COINS = [{"denom": "uatom", "kind": "atom", "decimals": 6}, {"denom": INJ_USDC, "kind": "usdc", "decimals": 6}]


class PoolV2(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.key = o.keygen(os.path.join(self.dir.name, "key.pem"))

    def tearDown(self):
        self.dir.cleanup()

    def verify(self, signature, text):
        raw = base64.b64decode(signature)
        der = encode_dss_signature(int.from_bytes(raw[:32], "big"), int.from_bytes(raw[32:], "big"))
        self.key.public_key().verify(der, text.encode(), ec.ECDSA(hashes.SHA256()))

    def service(self, markets=True, **extra):
        cfg = {"chain_id": "cosmoshub-4", "signer": 1, "pools": [{"address": POOL, "coins": COINS}],
               "markets": [{"address": MARKET, "debt_decimals": 6}] if markets else [], **extra}
        return o.Oracle(cfg, self.key)

    def test_units(self):
        # millionths of a dollar per base unit, times 1e18: a coin of 6 decimals at $1.01 is 1.01e18
        self.assertEqual(o.usd_price_units(D("1.0101"), 6), 1_010_100_000_000_000_000)
        self.assertEqual(o.usd_price_units(D("1"), 6), 10 ** 18)
        self.assertEqual(o.usd_price_units(D("1"), 18), 10 ** 6)
        self.assertEqual(o.usd_price_units(D("2000"), 8), 2000 * 10 ** 16)
        self.assertEqual(o.usd_price_units(D("0.99991"), 6), 999_910_000_000_000_000)

    def test_the_message_is_the_contracts(self):
        self.assertEqual(o.message_v2("cosmoshub-4", "cosmos1pool", "uatom", 5, 7), "redlion-oracle/v2|cosmoshub-4|cosmos1pool|uatom|5|7")

    def test_every_coin_signed_for_this_pool(self):
        service = self.service()
        service.quotes, service.controls = good()
        service.publish(NOW)
        status, _, body = service.answer("/v2/prices", "pool=" + POOL, NOW + 3)
        self.assertEqual(status, 200)
        rows = json.loads(body)["pools"][POOL]
        self.assertEqual([r["denom"] for r in rows], ["uatom", INJ_USDC])
        by = {r["denom"]: r for r in rows}
        self.assertEqual(int(by["uatom"]["price"]), o.usd_price_units(D("1.0100"), 6))
        self.assertEqual(int(by[INJ_USDC]["price"]), o.usd_price_units(D("0.9999"), 6))
        for r in rows:
            self.assertEqual((r["signer"], r["time"]), (1, int(NOW)))
            self.verify(r["signature"], o.message_v2("cosmoshub-4", POOL, r["denom"], r["price"], r["time"]))
            # good for nothing else: another pool, another coin, another chain
            for text in (o.message_v2("cosmoshub-4", "cosmos1other", r["denom"], r["price"], r["time"]),
                         o.message_v2("cosmoshub-4", POOL, "uosmo", r["price"], r["time"]),
                         o.message_v2("other-1", POOL, r["denom"], r["price"], r["time"])):
                with self.assertRaises(InvalidSignature):
                    self.verify(r["signature"], text)
        # a v1 signature does not pass as a v2 one
        v1 = o.sign(self.key, "cosmoshub-4", POOL, int(by["uatom"]["price"]), int(NOW))
        with self.assertRaises(InvalidSignature):
            self.verify(v1, o.message_v2("cosmoshub-4", POOL, "uatom", by["uatom"]["price"], int(NOW)))

    def test_questions(self):
        service = self.service()
        self.assertEqual(service.answer("/v2/prices", "", NOW)[0], 503)  # nothing signed yet
        service.quotes, service.controls = good()
        service.publish(NOW)
        self.assertEqual(service.answer("/v2/prices", "pool=cosmos1other", NOW)[0], 404)
        only = json.loads(service.answer("/v2/prices", "pool=" + POOL + "&denom=uatom", NOW)[2])["pools"][POOL]
        self.assertEqual([r["denom"] for r in only], ["uatom"])
        every = json.loads(service.answer("/v2/prices", "", NOW)[2])["pools"]
        self.assertEqual(list(every), [POOL])
        # nothing old is handed out, nothing after a refusal
        self.assertEqual(service.answer("/v2/prices", "", NOW + 16)[0], 503)
        service.quotes = {}
        service.publish(NOW + 20)
        self.assertEqual(service.answer("/v2/prices", "", NOW + 20)[0], 503)

    def test_a_depegged_usdc_is_signed_as_it_is(self):
        service = self.service()
        service.quotes, service.controls = good(usdc="0.9500")
        service.publish(NOW)
        rows = {r["denom"]: r for r in json.loads(service.answer("/v2/prices", "", NOW)[2])["pools"][POOL]}
        # the contract stops new loans outside its band; the oracle tells the truth and stays quiet about nothing
        self.assertEqual(int(rows[INJ_USDC]["price"]), o.usd_price_units(D("0.9500"), 6))
        self.assertEqual(int(rows["uatom"]["price"]), o.usd_price_units(D("1.0100"), 6))
        # a v1 market is priced in USDC: it is not signed, and monitoring of a service with v1 markets sees it
        self.assertEqual(service.answer("/v1/price", "", NOW)[0], 503)
        self.assertEqual(service.answer("/status", "", NOW)[0], 503)
        self.assertIn("off its peg", service.answer("/status", "", NOW)[2])
        # a service with only a v2 pool is healthy, with the warning
        v2 = self.service(markets=False)
        v2.quotes, v2.controls = good(usdc="0.9500")
        v2.publish(NOW)
        status, _, text = v2.answer("/status", "", NOW)
        self.assertEqual(status, 200)
        self.assertIn("usdc-off-peg", text)

    def test_usdc_that_the_sources_do_not_agree_on_is_not_signed(self):
        service = self.service()
        q, c = good()
        q["kraken"]["USDC/USD"] = (D("0.97"), NOW)
        del q["gemini-usdc"]
        service.quotes, service.controls = q, c
        service.publish(NOW)
        self.assertEqual(service.answer("/v2/prices", "", NOW)[0], 503)

    def test_config(self):
        def load(pools):
            path = os.path.join(self.dir.name, "c.json")
            with open(path, "w", encoding="utf-8") as f:
                json.dump({"chain_id": "cosmoshub-4", "signer": 0, "pools": pools}, f)
            return o.load_config(path)
        self.assertEqual(len(load([{"address": POOL, "coins": COINS}])["pools"]), 1)
        for bad in ([{"address": "a|b", "coins": COINS}], [{"address": POOL, "coins": []}],
                    [{"address": POOL, "coins": [COINS[0], COINS[0]]}],
                    [{"address": POOL, "coins": [{"denom": "x", "kind": "oracle", "decimals": 6}]}],
                    [{"address": POOL, "coins": [{"denom": "x|y", "kind": "atom", "decimals": 6}]}],
                    [{"address": POOL, "coins": [{"denom": "x", "kind": "atom", "decimals": 19}]}],
                    [{"address": POOL, "coins": [{"denom": "x", "kind": "atom"}]}]):
            with self.assertRaises(SystemExit):
                load(bad)

    def test_collect_puts_the_signatures_of_every_instance_under_the_coin(self):
        answers = []
        for signer in (2, 0):
            service = self.service()
            service.cfg["signer"] = signer
            service.quotes, service.controls = good()
            service.publish(NOW)
            answers.append(json.loads(service.answer("/v2/prices", "pool=" + POOL, NOW)[2]))
        got = o.assemble(POOL, answers)
        self.assertEqual([g["denom"] for g in got], ["uatom", INJ_USDC])
        self.assertEqual([x["signer"] for x in got[0]["signatures"]], [0, 2])
        self.assertEqual(set(got[0]["signatures"][0]), {"signer", "price", "time", "signature"})
        self.assertEqual(o.assemble(POOL, [answers[0]])[0]["signatures"][0]["signer"], 2)
        self.assertEqual(o.assemble("cosmos1other", answers), [])


if __name__ == "__main__":
    unittest.main()
