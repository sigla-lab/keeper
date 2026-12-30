// Generates nktkas.json with the real client methods of @nktkas/hyperliquid. A
// fake transport captures each request body, so nothing is sent.
//
// In an empty directory:
//   npm init -y && npm install --ignore-scripts @nktkas/hyperliquid@0.33.1 viem@2.58.15
//   node <this file> "$PWD"
//
// The private key is the public test key of the official Python SDK.
import { writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { pathToFileURL } from "node:url";

const root = path.resolve(process.argv[2]);
const require = createRequire(path.join(root, "package.json"));
const sdk = path.join(root, "node_modules/@nktkas/hyperliquid/esm");
const load = (file) => import(pathToFileURL(path.join(sdk, file)).href);
const { ExchangeClient } = await load("mod.js");
const { createL1ActionHash, signL1Action } = await load("signing/mod.js");
const { encode } = await load("_deps/jsr.io/@std/msgpack/1.0.3/encode.js");
const { privateKeyToAccount } = await import(pathToFileURL(require.resolve("viem/accounts")).href);

const KEY = "0x0123456789012345678901234567890123456789012345678901234567890123";
const NONCE = 1_700_000_000_000;
const EXPIRES = 1_700_000_060_000;
const VAULT = "0x1719884EB866cb12b2287399b15f7db5e7d775ea";
const BUILDER = "0xABCDEFabcdefABCDEFabcdefABCDEFabcdef0123";
const CLOID = "0x1234567890abcdef1234567890abcdef";
const AGENT = "0x5e9ee1089755c3435139848e47e6635505d5a13a";
const wallet = privateKeyToAccount(KEY);

const limit = (extra = {}, tif = "Gtc") => ({
  a: 4,
  b: true,
  p: "1670.1",
  s: "0.0147",
  r: false,
  t: { limit: { tif } },
  ...extra,
});
const order = (orders, extra = {}) => ["order", { orders, grouping: "na", ...extra }];
const trigger = (tpsl, triggerPx, isMarket) => ({ trigger: { isMarket, triggerPx, tpsl } });
const stop = (s) => limit({
  b: false, p: "1350", s, r: true, t: trigger("sl", "1500", true),
  c: "0xabcdef1234567890abcdef1234567890",
});
const BIG_OID = 5_000_000_000;

const cases = {
  limit_gtc: order([limit()]),
  limit_alo: order([limit({}, "Alo")]),
  limit_trailing_zeros: order([limit({ p: "1670.1000", s: "100.0" })]),
  limit_min_decimals: order([limit({ p: "0.00001231", s: "12345678" })]),
  limit_sell_reduce_only: order([limit({ b: false, r: true })]),
  market_ioc: order([limit({ p: "1753.6" }, "Ioc")]),
  market_frontend: order([limit({ p: "1753.6" }, "FrontendMarket")]),
  limit_cloid: order([limit({ c: CLOID })]),
  limit_builder: order([limit()], { builder: { b: BUILDER, f: 50 } }),
  limit_expires: [...order([limit()]), { expiresAfter: EXPIRES }],
  limit_vault: [...order([limit()]), { vaultAddress: VAULT }],
  limit_everything: [
    ...order([limit({ c: CLOID })], { builder: { b: BUILDER, f: 50 } }),
    { vaultAddress: VAULT, expiresAfter: EXPIRES },
  ],
  limit_spot_asset: order([limit({ a: 10_107 })]),
  limit_hip3_asset: order([limit({ a: 110_003 })]),
  trigger_sl_market: order([limit({ b: false, r: true, t: trigger("sl", "1500.50", true) })]),
  position_stop: order([stop("0")], {
    grouping: "positionTpsl", builder: { b: BUILDER, f: 50 },
  }),
  attached_stop: [
    ...order([limit({ c: CLOID }), stop("0.0147")], {
      grouping: "normalTpsl", builder: { b: BUILDER, f: 50 },
    }),
    { expiresAfter: EXPIRES },
  ],
  bracket_normal_tpsl: order(
    [
      limit(),
      limit({ b: false, r: true, t: trigger("tp", "1900", false) }),
      limit({ b: false, r: true, t: trigger("sl", "1500", true) }),
    ],
    { grouping: "normalTpsl" },
  ),
  batch_20: order(Array.from({ length: 20 }, () => limit())),
  cancel: ["cancel", { cancels: [{ a: 4, o: 123_456 }] }],
  cancel_big_oid: [
    "cancel",
    {
      cancels: [
        { a: 4, o: BIG_OID },
        { a: 0, o: 1 },
      ],
    },
  ],
  cancel_fast: ["cancel", { cancels: [{ a: 4, o: 123_456 }], f: true }],
  cancel_expires: ["cancel", { cancels: [{ a: 4, o: 123_456 }] }, { expiresAfter: EXPIRES }],
  cancel_by_cloid: ["cancelByCloid", { cancels: [{ asset: 4, cloid: CLOID }] }],
  cancel_by_cloid_fast: ["cancelByCloid", { cancels: [{ asset: 4, cloid: CLOID }], f: true }],
  modify_oid: ["modify", { oid: BIG_OID, order: limit({ p: "1660" }) }],
  modify_cloid: ["modify", { oid: CLOID, order: limit({ p: "1660", c: CLOID }) }],
  modify_always_place: ["modify", { oid: BIG_OID, order: limit({ p: "1660" }), a: true }],
  batch_modify: ["batchModify", { modifies: [{ oid: BIG_OID, order: limit({ p: "1660" }) }] }],
  batch_modify_always_place: [
    "batchModify",
    { modifies: [{ oid: BIG_OID, order: limit({ p: "1660" }) }], a: true },
  ],
  leverage_isolated: ["updateLeverage", { asset: 4, isCross: false, leverage: 3 }],
  leverage_cross: ["updateLeverage", { asset: 4, isCross: true, leverage: 20 }],
  margin_add: ["updateIsolatedMargin", { asset: 4, isBuy: true, ntli: 1_000_000 }],
  margin_remove: ["updateIsolatedMargin", { asset: 4, isBuy: true, ntli: -1_000_000 }],
  twap_order: ["twapOrder", { twap: { a: 4, b: true, s: "0.0500", r: false, m: 30, t: true } }],
  twap_cancel: ["twapCancel", { a: 4, t: 17_147 }],
  schedule_cancel: ["scheduleCancel", { time: EXPIRES }],
  schedule_cancel_clear: ["scheduleCancel", {}],
  noop: ["noop", { nonce: NONCE }],
  approve_agent_named: [
    "approveAgent",
    { agentAddress: AGENT, agentName: "keeper valid_until 1707776000000" },
  ],
  approve_agent_unnamed: ["approveAgent", { agentAddress: AGENT }],
  approve_builder_fee: ["approveBuilderFee", { maxFeeRate: "0.05%", builder: BUILDER }],
  usd_send: ["usdSend", { destination: AGENT, amount: "1" }],
  usd_class_transfer: ["usdClassTransfer", { amount: "1", toPerp: true }],
};

// The SDK has no `details` on twapOrder, so these go to its lower-level signing function.
const rawCases = {
  twap_trigger: {
    type: "twapOrder",
    twap: { a: 4, b: true, s: "0.0579", r: false, m: 10_080, t: false },
    details: { t: { p: "3803", a: true }, s: "5704" },
  },
  twap_bound_only: {
    type: "twapOrder",
    twap: { a: 4, b: true, s: "0.0579", r: false, m: 30, t: false },
    details: { t: null, s: "5704" },
  },
};

const hex = (bytes) => Buffer.from(bytes).toString("hex");
// The SDK turns integers of 2^32 and above into BigInt (u64) before encoding. Repeated
// here only to export the msgpack bytes.
const adjust = (value) => {
  if (Array.isArray(value)) return value.map(adjust);
  if (value && typeof value === "object")
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, adjust(v)]));
  return Number.isInteger(value) && value >= 2 ** 32 ? BigInt(value) : value;
};
const USER_SIGNED = new Set(["approveAgent", "approveBuilderFee", "usdSend", "usdClassTransfer"]);
const out = [];

function record(name, network, body) {
  const { action, nonce, signature, vaultAddress, expiresAfter } = body;
  const row = { name, network, action, nonce, vaultAddress, expiresAfter, signature };
  if (!USER_SIGNED.has(action.type)) {
    row.msgpack = hex(encode(adjust(action)));
    row.hash = createL1ActionHash({ action, nonce, vaultAddress, expiresAfter });
  }
  out.push(row);
}

for (const network of ["Mainnet", "Testnet"]) {
  const isTestnet = network === "Testnet";
  for (const [name, [method, params, opts]] of Object.entries(cases)) {
    let body;
    const transport = {
      isTestnet,
      request: async (_endpoint, payload) => {
        body = payload;
        throw new Error("captured");
      },
    };
    const client = new ExchangeClient({
      wallet,
      transport,
      signatureChainId: "0x66eee",
      nonceManager: async () => NONCE,
    });
    await client[method](params, opts).catch((error) => {
      if (!body) throw error;
    });
    record(name, network, body);
  }
  for (const [name, action] of Object.entries(rawCases)) {
    const signature = await signL1Action({ wallet, action, nonce: NONCE, isTestnet });
    record(name, network, { action, nonce: NONCE, signature });
  }
}
writeFileSync(
  path.join(import.meta.dirname, "nktkas.json"),
  `[\n${out.map((row) => JSON.stringify(row)).join(",\n")}\n]\n`,
);
console.log(`nktkas: ${out.length}`);
