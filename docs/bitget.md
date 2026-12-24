# Bitget spot adapter

Spot trading on **Bitget** (bitget.com) through the **Unified Trading Account** (v3) API
(`https://api.bitget.com`) and its private WebSocket (`wss://ws.bitget.com/v3/ws/private`). Only
spot: no margin, no futures, **no transfer, withdrawal or deposit**. Symbols are `BTCUSDT`.

**Nothing here was run with a Bitget key, and no order was ever placed.** The adapter is
`experimental`. The fake exchange in `src/bitget/fake.rs` is **constructed** from the references,
not captured from the service.

## Demo trading

`bitget-demo` is the same adapter on Bitget's demo trading: the same host and paths, a
`paptrading: 1` header on every request (public reads included) and the account stream on
`wss://wspap.bitget.com/v3/ws/private`. It needs its own Demo API key. `real_money` is false.
Verified live without a key (2026-12-24): the public spot markets and tickers answer with the
header, with a shorter market list and another order book than the real ones. Whether the demo
behaves like the real account for keyed requests is not verified.

## References

Bitget's UTA documentation (bitget.com/api-doc/uta), the OpenAPI of Bitget's own agent SDK
(`Bitget-AI/agent-sdk`, `openapi.yaml`), and the response examples recorded in ccxt's Bitget
client. The documentation site renders by script and shows few response bodies.

## Verified live (2026-12-24, no valid key)

* `GET /api/v2/public/time`: `data.serverTime` in milliseconds, as text.
* `GET /api/v3/market/instruments?category=SPOT` and `/market/tickers`: field names and types.
* An unknown symbol is HTTP 400 with code `25100`; an unknown key is HTTP 400 with `40037`.

## Inferred (never seen with a key)

* Every private response: `account/info` (`userId`, `permType`, `permissions`), `account/settings`
  (`accountMode`), `account/assets`, `account/fee-rate`, order, order list and fill shapes.
* That a Classic account is answered with code `25245` (or `40084`) by `account/settings`.
* That `order-info` takes `clientOid` alone and needs no category.
* The codes for an order that is not there (`25204`, `40109`, `40768`, `43001`) and for a reused
  client id (`25212`).
* The WebSocket login (`timestamp + "GET" + "/user/verify"`, the timestamp in **seconds** as ccxt
  sends it; Bitget's page says milliseconds in one place), the subscription
  (`{"instType": "UTA", "topic": "order"}`), the order push and the text `ping`/`pong`.
* That `qty` of a spot market buy is the quote amount (stated in the OpenAPI), and that such an
  order reads back with its amount in `amount`.
* How many decimals a market buy's amount may have (`quotePrecision` is used).

## Behaviour and limits

* **Account mode.** A Classic account is refused when connecting, with how to upgrade.
* **Key.** API key, secret key and passphrase. Unified account management (read) and Unified
  account trade (read, or read and write). A key with `withdraw` is flagged as able to move funds.
* **Orders.** Limit (GTC, IOC, FOK, post-only) and market; a market buy is sized in the quote
  asset. No stop-limit. Limit orders are changed in place (`modify-order`, `autoCancel: no`).
* **Client ids.** `clientOid` holds 32 characters, so our dashed UUIDs are sent without dashes and
  read back with them.
* **Preview** is an estimate: Bitget has no order-test endpoint.
* **History and fills** cover 90 days and at most 30 days per request; they are read window by
  window. Bitget keeps cancelled orders that never filled for only a short time, so they can be
  missing from history.
* Tokenized assets (`isReality`) use other endpoints and are not offered.
* A fee paid in a third coin (BGB) shows as 0.
* Bitget's demo trading (`paptrading` header, `wspap` host) is not offered.

The first run with a real key should be read-only.
