"""Generates python.json with the official Python SDK. `_post_action` is captured,
so nothing is sent. Actions the SDK has no method for go to `sign_l1_action`: for
those, the vectors prove encoding and signature, not the shape of the fields.

In an empty directory:
  git clone https://github.com/hyperliquid-dex/hyperliquid-python-sdk sdk
  git -C sdk checkout 8d8e554faf30b53be91deb69679aba4ee8cdf626
  python3 -m venv venv
  venv/bin/pip install eth-account==0.14.0 msgpack==1.2.4 requests websocket-client
  PYTHONPATH=sdk venv/bin/python <this file>

The private key is the public test key of the SDK.
"""
import json
import pathlib

import eth_account
import msgpack
from hyperliquid import exchange as ex
from hyperliquid.utils import signing as sg
from hyperliquid.utils.types import Cloid

KEY = "0x0123456789012345678901234567890123456789012345678901234567890123"
NONCE = 1_700_000_000_000
EXPIRES = 1_700_000_060_000
VAULT = "0x1719884EB866cb12b2287399b15f7db5e7d775ea"
BUILDER = "0xABCDEFabcdefABCDEFabcdefABCDEFabcdef0123"
CLOID = Cloid.from_str("0x1234567890abcdef1234567890abcdef")
AGENT = "0x5e9ee1089755c3435139848e47e6635505d5a13a"
BIG_OID = 5_000_000_000
META = {"universe": [{"name": n, "szDecimals": 4} for n in ["A0", "A1", "A2", "A3", "ETH"]]}
SPOT_META = {"universe": [], "tokens": []}
wallet = eth_account.Account.from_key(KEY)
ex.get_timestamp_ms = lambda: NONCE
out = []


def client(network, vault=None, expires=None):
    url = "https://api.hyperliquid.xyz" if network == "Mainnet" else "https://api.hyperliquid-testnet.xyz"
    c = ex.Exchange(wallet, url, meta=META, spot_meta=SPOT_META, vault_address=vault)
    c.expires_after = expires
    for asset, name in ((0, "A0"), (10_107, "SPOT"), (110_003, "HIP3")):
        c.info.name_to_coin[name] = name
        c.info.coin_to_asset[name] = asset
    c.captured = None

    def capture(action, signature, nonce):
        c.captured = (json.loads(json.dumps(action)), signature, nonce)

    c._post_action = capture
    return c


def record(name, network, action, signature, nonce, vault=None, expires=None, l1=True):
    row = {"name": name, "network": network, "action": action, "nonce": nonce}
    if vault:
        row["vaultAddress"] = vault
    if expires:
        row["expiresAfter"] = expires
    row["signature"] = signature
    if l1:
        row["msgpack"] = msgpack.packb(action).hex()
        row["hash"] = "0x" + sg.action_hash(action, vault, nonce, expires).hex()
    out.append(row)


def req(coin="ETH", is_buy=True, sz=0.0147, px=1670.1, t=None, ro=False, cloid=None):
    return {
        "coin": coin, "is_buy": is_buy, "sz": sz, "limit_px": px, "reduce_only": ro, "cloid": cloid,
        "order_type": t or {"limit": {"tif": "Gtc"}},
    }


def tif(kind):
    return {"limit": {"tif": kind}}


def trig(tpsl, px, is_market):
    return {"trigger": {"isMarket": is_market, "triggerPx": px, "tpsl": tpsl}}


for net in ("Mainnet", "Testnet"):

    def orders(name, requests, builder=None, grouping="na", vault=None, expires=None):
        c = client(net, vault, expires)
        c.bulk_orders(requests, builder, grouping)
        record(name, net, *c.captured, vault, expires)

    def call(name, fn, vault=None, expires=None, l1=True):
        c = client(net, vault, expires)
        fn(c)
        record(name, net, *c.captured, vault, expires, l1)

    def raw(name, action):
        record(name, net, action, sg.sign_l1_action(wallet, action, None, NONCE, None, net == "Mainnet"), NONCE)

    orders("limit_gtc", [req()])
    orders("limit_alo", [req(t=tif("Alo"))])
    orders("limit_trailing_zeros", [req(sz=100.0)])
    orders("limit_min_decimals", [req(px=0.00001231, sz=12345678)])
    orders("limit_sell_reduce_only", [req(is_buy=False, ro=True)])
    orders("market_ioc", [req(px=1753.6, t=tif("Ioc"))])
    orders("market_frontend", [req(px=1753.6, t=tif("FrontendMarket"))])
    orders("limit_cloid", [req(cloid=CLOID)])
    orders("limit_builder", [req()], {"b": BUILDER, "f": 50})
    orders("limit_expires", [req()], expires=EXPIRES)
    orders("limit_vault", [req()], vault=VAULT)
    orders("limit_everything", [req(cloid=CLOID)], {"b": BUILDER, "f": 50}, vault=VAULT, expires=EXPIRES)
    orders("limit_spot_asset", [req(coin="SPOT")])
    orders("limit_hip3_asset", [req(coin="HIP3")])
    orders("trigger_sl_market", [req(is_buy=False, ro=True, t=trig("sl", 1500.5, True))])
    stop = req(is_buy=False, ro=True, px=1350, t=trig("sl", 1500, True),
               cloid=Cloid.from_str("0xabcdef1234567890abcdef1234567890"))
    orders("position_stop", [{**stop, "sz": 0}], {"b": BUILDER, "f": 50}, "positionTpsl")
    orders("attached_stop", [req(cloid=CLOID), stop], {"b": BUILDER, "f": 50}, "normalTpsl", expires=EXPIRES)
    orders(
        "bracket_normal_tpsl",
        [
            req(),
            req(is_buy=False, ro=True, t=trig("tp", 1900, False)),
            req(is_buy=False, ro=True, t=trig("sl", 1500, True)),
        ],
        grouping="normalTpsl",
    )
    orders("batch_20", [req() for _ in range(20)])
    call("cancel", lambda c: c.cancel("ETH", 123_456))
    call("cancel_big_oid", lambda c: c.bulk_cancel([{"coin": "ETH", "oid": BIG_OID}, {"coin": "A0", "oid": 1}]))
    call("cancel_expires", lambda c: c.cancel("ETH", 123_456), expires=EXPIRES)
    call("cancel_by_cloid", lambda c: c.cancel_by_cloid("ETH", CLOID))
    call("batch_modify", lambda c: c.modify_order(BIG_OID, "ETH", True, 0.0147, 1660, tif("Gtc")))
    call("leverage_isolated", lambda c: c.update_leverage(3, "ETH", False))
    call("leverage_cross", lambda c: c.update_leverage(20, "ETH", True))
    call("margin_add", lambda c: c.update_isolated_margin(1.0, "ETH"))
    call("margin_remove", lambda c: c.update_isolated_margin(-1.0, "ETH"))
    call("schedule_cancel", lambda c: c.schedule_cancel(EXPIRES))
    call("schedule_cancel_clear", lambda c: c.schedule_cancel(None))
    call("noop", lambda c: c.noop(NONCE))
    call("approve_builder_fee", lambda c: c.approve_builder_fee(BUILDER, "0.05%"), l1=False)
    call("usd_send", lambda c: c.usd_transfer("1", AGENT), l1=False)
    call("usd_class_transfer", lambda c: c.usd_class_transfer("1", True), l1=False)

    # Exchange.approve_agent creates a random agent key, so call the function it signs with
    for name, agent_name in (("approve_agent_named", "keeper valid_until 1707776000000"), ("approve_agent_unnamed", "")):
        action = {"type": "approveAgent", "agentAddress": AGENT, "agentName": agent_name, "nonce": NONCE}
        signature = sg.sign_agent(wallet, action, net == "Mainnet")
        record(name, net, action, signature, NONCE, l1=False)

    # No SDK method
    wire = {"a": 4, "b": True, "p": "1660", "s": "0.0147", "r": False, "t": tif("Gtc")}
    twap = {"a": 4, "b": True, "s": "0.0579", "r": False, "m": 30, "t": False}
    raw("cancel_fast", {"type": "cancel", "cancels": [{"a": 4, "o": 123_456}], "f": True})
    raw("cancel_by_cloid_fast", {"type": "cancelByCloid", "cancels": [{"asset": 4, "cloid": CLOID.to_raw()}], "f": True})
    raw("batch_modify_always_place", {"type": "batchModify", "modifies": [{"oid": BIG_OID, "order": wire}], "a": True})
    raw("modify_oid", {"type": "modify", "oid": BIG_OID, "order": wire})
    raw("modify_cloid", {"type": "modify", "oid": CLOID.to_raw(), "order": {**wire, "c": CLOID.to_raw()}})
    raw("modify_always_place", {"type": "modify", "oid": BIG_OID, "order": wire, "a": True})
    raw("twap_order", {"type": "twapOrder", "twap": {**twap, "s": "0.05", "t": True}})
    raw("twap_cancel", {"type": "twapCancel", "a": 4, "t": 17_147})
    raw("twap_trigger", {"type": "twapOrder", "twap": {**twap, "m": 10_080}, "details": {"t": {"p": "3803", "a": True}, "s": "5704"}})
    raw("twap_bound_only", {"type": "twapOrder", "twap": twap, "details": {"t": None, "s": "5704"}})

path = pathlib.Path(__file__).with_name("python.json")
path.write_text("[\n" + ",\n".join(json.dumps(row) for row in out) + "\n]\n")
print(f"python: {len(out)}")
