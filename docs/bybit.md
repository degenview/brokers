# Bybit spot adapter

Spot trading on **Bybit.com** (the global site) through the v5 REST API (`https://api.bybit.com`)
and the private WebSocket (`wss://stream.bybit.com/v5/private`). Only the `spot` category: no
derivatives, options, margin, earn or copy trading. The regional sites (the EU, the Netherlands,
Turkey, Kazakhstan, Georgia and others) run on other hosts with their own accounts and keys, and are
**not supported**: a key of one of them fails on `api.bybit.com`, and the setup steps say so.
Sources: the official `bybit-exchange/docs` repository (the v5 pages for orders, executions,
accounts, errors, rate limits, the guide and the WebSocket pages), read on 2026-12-21. Bybit moves
these pages; re-check before relying on a detail.

**Nothing here was run with a Bybit key, and no order was ever placed.** The three public market
endpoints (`/v5/market/time`, `instruments-info`, `tickers`) were also called live to read their
real shapes. Everything private was built from the documentation. The fake exchange in
`src/bybit/fake.rs` is **constructed** from the same documentation, not captured from the service.
Every shape listed under "Inferred" is untested against Bybit.

## Authentication

* An **HMAC-SHA256 API key** (an API key and a secret), created as a *System-generated* key in
  Bybit's API management. Self-generated (RSA) keys are not supported.
* Every private request carries `X-BAPI-API-KEY`, `X-BAPI-TIMESTAMP`, `X-BAPI-RECV-WINDOW` (5000)
  and `X-BAPI-SIGN`: the lower-case hex HMAC-SHA256, keyed by the secret, of
  `timestamp + apiKey + recvWindow + (query string for a GET | the exact JSON body for a POST)`.
  The adapter signs the text it sends. Bybit publishes the recipe but no finished signature, so the
  vectors in `signer.rs` were **computed independently with `openssl dgst -sha256 -hmac`** over the
  documented text, not copied from Bybit.
* The three public market endpoints carry neither the key nor a signature.
* The clock is measured when connecting (`GET /v5/market/time`, the answer's top-level `time`) and
  every timestamp is corrected by the difference, so a computer whose clock is off still works. The
  offset is not refreshed during a session; a long session on a drifting clock can still see
  `10002`, which is reported with advice about the clock.
* Permissions are read from `GET /v5/user/query-api`: `readOnly`, `permissions.Spot` (needs
  `SpotTrade`) and `permissions.Wallet` (any entry is reported as *can transfer*, because a key that
  can withdraw or transfer is more than this adapter needs). `uta` says whether the account is a
  unified trading account. The account number is `userID`. If the answer has no `permissions` at
  all, a key that is not read-only is reported with `trade_unstated`.
* Never written to an error, a log or a snapshot: the key, the secret, the signature (also the one
  of the WebSocket login), and the signed text. Bybit quotes the signed text back in a `10004`
  answer; every message passes the scrubber.

## What is implemented

| Operation | Endpoint | Notes |
| --- | --- | --- |
| Key, account | `GET /v5/user/query-api` | See above. |
| Balances | `GET /v5/account/wallet-balance?accountType=UNIFIED` (classic: `SPOT`) | Held is `locked`. Available is `free` when the wallet states it (classic spot only), else `walletBalance - locked`. |
| Markets | `GET /v5/market/instruments-info?category=spot` | Step of price = `tickSize`, of size = `basePrecision`, of an amount = `quotePrecision`; minimum size `minOrderQty`, minimum value `minOrderAmt`. A market missing any of them is **not offered**. A market whose `status` is not `Trading` is shown offline. |
| Quote | `GET /v5/market/tickers?category=spot&symbol=` | Bid, ask, last; stamped with the answer's `time`. |
| Preview | estimates only | Bybit has **no order-test endpoint**. Fee and total are worked out here from the book and `GET /v5/account/fee-rate`; a limit that crosses the book pays the taker rate. The market's own rules are checked by the model before and by Bybit when the order is sent. |
| Place | `POST /v5/order/create` | Sent once, with `orderLinkId` = our client id (letters, digits, `-`, `_`, at most 36). `isLeverage: 0`, `orderFilter: Order`. |
| Cancel | `POST /v5/order/cancel` | One request per order, by market and `orderId`. |
| Change | `POST /v5/order/amend` | In place; the order keeps its number. Sends only what differs: `qty` is the new **total**, `price` the new price. |
| Read | `GET /v5/order/realtime`, `/v5/order/history`, `GET /v5/execution/list` | See below. |
| Find by client id | `realtime` (with `openOnly=1`), then `history`, filtered by `orderLinkId` | "Not found" is answered only when both were read. |
| Fee summary | `GET /v5/account/fee-rate?category=spot` | BTCUSDT's rates stand for the account; the tier is the key's `vipLevel`. |
| Account stream | private WebSocket, topic `order.spot` | See below. |

Order types: limit with GTC, IOC, FOK and post-only (`PostOnly`, which at Bybit is a time in force;
combined with IOC or FOK it is refused before sending), and market orders on a **unified** account,
whose size can be in the base coin (`marketUnit: baseCoin`) or the quote coin
(`quoteCoin`). Good-til-date and day orders are refused before anything is sent. **Stop-limit orders
are not placed**: Bybit's spot stop orders are conditional orders (`orderFilter: StopOrder`/`tpslOrder`)
with their own rules; such orders placed elsewhere are shown, and can be cancelled, as order type
`Other`.

## Order ids and lists

* Bybit finds, cancels and amends an order by market and number, so an order's id is
  `SYMBOL:orderId` (`BTCUSDT:1321003749386327552`).
* Open orders are read for the whole spot category, 50 a page, following `nextPageCursor`, up to
  1000 orders; more than that is an error, not a silently short list.
* History is `/v5/order/history`, 50 a page. Bybit answers a **time range of at most 7 days** (for
  unified accounts; a classic account's spot history takes no range): a longer range is cut to its
  **newest** 7 days. Cancelled and rejected orders older than 24 hours are not in Bybit's history
  for unified accounts.
* Executions are `/v5/execution/list`, 100 a page, with the same 7-day limit on a range.
* A fill's fee is in the quote coin when Bybit charged it there, converted at the fill's price when
  it was charged in the base coin, and **shown as 0 when it was charged in a third coin** (no price
  for it is known). A list that names no fee coin gets the coin Bybit's own rule gives for a positive
  maker rate (the coin received).
* A market order is read with the unit Bybit states (`marketUnit`); one that states none is a size
  in the quote coin for a buy and the base coin for a sale (classic spot behaviour).

## Account types

* **Unified trading account** (`uta = 1`): balances from `UNIFIED`, market orders in either unit.
* **Classic account** (`uta = 0`): balances from the `SPOT` wallet. `marketUnit` is a unified-only
  parameter and a classic market buy's quantity is an amount of the quote coin, so **market orders
  are not offered** there and are refused before sending; limit orders work.
* A key answer that does not say (`uta` missing) is tried as unified first, then classic.

## Outcomes that matter

Bybit answers nearly every refusal with HTTP 200 and a non-zero `retCode`, so a 2xx is not a success
until the code has been read (`api.rs`).

* A write is sent once. A lost reply, a 5xx, an unreadable 2xx, a timeout (`10000`, `170146`,
  `170147`, `170310`...), "being processed" (`170212`), a server error (`10016`, `170001`, `170007`)
  and **every code this adapter has never seen** are `OutcomeUnknown`; the runtime then looks the
  order up by its client id.
* A duplicate client id (`170141`, `110072`) is also `OutcomeUnknown`, because the earlier order may
  be this one.
* Only Bybit's named order refusals are `Rejected`: parameter errors (`10001`), price, size and
  amount rules (`170132` to `170137`, `170140`, `170148`), balance (`170131`), a market that is not
  open (`170151`, `170157`), and the like. The list is in `api.rs` with a test that no code is in
  two groups.
* "The order is not open" (`170213`, `170139`, `170142`, `170190`, `110001`) is `NotFound`; a cancel
  then reads the order to say whether it had filled or been cancelled.
* `10003` and `10007` (key), `10004` (signature), `10009` and `10010` (address) are authentication
  errors whatever the HTTP status; `10005` is a missing permission; `10006`, `170005`, `170222` and
  HTTP 429 are rate limits. A bare HTTP 403 is Bybit's address limit or a region block, and a bare
  404 is a wrong path or an account mode without that endpoint: **never** "no such order".
* `10002` (time window) on a write is `Rejected`: Bybit checks the time before it does anything.
* The adapter spaces requests 120 ms apart (about 8 a second). Bybit's limits are 600 requests per
  5 seconds per address and 10 to 20 a second per account for spot orders and queries.

## The account stream

* `wss://stream.bybit.com/v5/private`. Login: `{"op":"auth","args":[key, expires, signature]}` with
  the signature an HMAC of `GET/realtime<expires>` (expires 10 seconds ahead, in the corrected
  clock). Every reconnect logs in again with a signature of its own.
* One subscription, `order.spot`. The `execution` and `wallet` topics are **not** subscribed: this
  crate's stream events carry orders only (fills and balances are read when the runtime syncs), so
  they would only be traffic.
* The heartbeat is `{"op":"ping"}`, sent after half the silence limit with nothing heard; the
  answer (`"op":"pong"`) is the proof of life. No answer in the silence limit replaces the
  connection.
* Bybit sends no snapshot: a connection that opens or reopens says `Connected` and the runtime reads
  the orders, which is how anything missed while it was down is found. A change can arrive twice;
  the book ignores the repeat.
* An amend of a post-only order on a unified account that would now take is accepted and then
  rejected **asynchronously** (an order push with `Rejected`); the amend call itself returns
  success and the order's own state, read or pushed, says how it went.

## Limits, on purpose

* Global bybit.com and spot only. No regional host, no testnet or demo host (a loopback override
  exists for tests only), no margin (`isLeverage` is always 0), no derivatives.
* No stop orders, no take-profit or stop-loss, no brackets, no batch endpoints.
* No funds-movement endpoint is ever called. A key with Withdrawal or transfer permission is
  reported as such, and the setup steps tell the user not to tick them.
* Market orders are checked against the limit-order maximum (`maxLimitOrderQty`, else
  `maxOrderQty`) and the amount limits only. Bybit gives market orders their own smaller maximum
  (`maxMarketOrderQty`) which is not applied here, so a large market order can still be refused by
  Bybit with its own message.
* A key's expiry (`expiredAt`) is not read: Bybit expires keys with no address bound after a while,
  which shows up as `10003`.
* History does not reach older than 7 days in one call and has no archive endpoint.

## Inferred, not verified

* Every private response shape, including every error code above, comes from the documentation.
* That `GET /v5/user/query-api` reports `permissions.Spot` containing `SpotTrade` for a key with
  Spot Trade ticked, and that `Wallet` is non-empty only for keys with a transfer or withdraw
  permission (the documentation lists the possible values, not which ticks produce them).
* That `openOnly=1` on `/v5/order/realtime` returns recent closed orders for the spot category of a
  unified account (documented as "a maximum of recent 500 closed status records"), and that a
  classic account ignores it: the history is read next either way.
* That a classic account's `/v5/order/history` rejects no parameter this adapter sends (it sends no
  time range there).
* That `order.spot` is accepted as a topic by every account type, and that the order push carries
  the same fields as REST (the documentation says it does).
* That a wrong signature (`10004`) and a bad key (`10003`) arrive as HTTP 200 with the code, as the
  documentation and community reports say, and that HTTP 401 also occurs; both are handled.
* Which fee coin Bybit charges for a given fill: the rule is documented ("Spot fee currency
  instruction"); an execution that states `feeCurrency` is used as stated.
* That 120 ms between requests keeps one sync (about five calls) and a burst of cancels under every
  limit.

## Not done

* Nothing was run against a real Bybit account (read-only or trading). The first run with a key
  should be Read-Only, checking the connect step, balances and open orders, before a trade key.
* Sub-account keys and master-key behaviour were not looked at.
* UTA-specific behaviour such as spot margin or the "auto borrow" flags is not handled: `isLeverage`
  is fixed at 0.
