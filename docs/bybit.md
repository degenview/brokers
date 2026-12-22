# Bybit spot adapter

Spot trading on **Bybit.com** (the global site) through the v5 REST API (`https://api.bybit.com`)
and the private WebSocket (`wss://stream.bybit.com/v5/private`). Only the `spot` category: no
derivatives, options, margin, earn or copy trading. The regional sites (the EU, the Netherlands,
Turkey, Kazakhstan, Georgia and others) run on other hosts with their own accounts and keys, and are
**not supported**: a key of one of them fails on `api.bybit.com`, and the setup steps say so.
Sources: the official `bybit-exchange/docs` repository (the v5 pages for orders, executions,
accounts, errors, rate limits, the guide and the WebSocket pages), read on 2026-12-21. Bybit moves
these pages; re-check before relying on a detail.

**Nothing here was run with a Bybit key, and no order was ever placed.** The public market
endpoints, the error envelopes of a request with a made-up key and the WebSocket's replies to one
were called live on 2026-12-22 (see "Live-verified"). Everything that needs a valid key was built
from the documentation and from reading other clients (see "Compared with other clients"). The
fake exchange in `src/bybit/fake.rs` is **constructed** from the documentation, not captured from
the service, except for the files in `src/bybit/fixtures/`, which are real captures.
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
| Balances | `GET /v5/account/wallet-balance?accountType=UNIFIED` (classic: `SPOT`) | What is *available* is only what Bybit says or what the answer proves; see "Balances" below. Held is the rest of `walletBalance`. |
| Markets | `GET /v5/market/instruments-info?category=spot` | Step of price = `tickSize`, of size = `basePrecision`, of an amount = `quotePrecision`; minimum size `minOrderQty`, minimum value `minOrderAmt`. A market missing any of them is **not offered**. A market whose `status` is not `Trading` is shown offline. |
| Quote | `GET /v5/market/tickers?category=spot&symbol=` | Bid, ask, last; stamped with the answer's `time`. |
| Preview | estimates only | Bybit has **no order-test endpoint**. Fee and total are worked out here from the book and `GET /v5/account/fee-rate`; a limit that crosses the book pays the taker rate. The market's own rules are checked by the model before and by Bybit when the order is sent. |
| Place | `POST /v5/order/create` | Sent once, with `orderLinkId` = our client id (letters, digits, `-`, `_`, at most 36). `isLeverage: 0`, `orderFilter: Order`. |
| Cancel | `POST /v5/order/cancel` | One request per order, by market and `orderId`, after reading which kind of order it is (`orderFilter`; see "Conditional orders"). |
| Change | `POST /v5/order/amend` | In place; the order keeps its number. Sends only what differs: `qty` is the new **total**, `price` the new price. |
| Read | `GET /v5/order/realtime`, `/v5/order/history`, `GET /v5/execution/list` | See below. |
| Find by client id | every list Bybit keeps orders in, filtered by `orderLinkId`: open orders, `realtime` with `openOnly=1`, `history`, and `history` for each of `Cancelled`, `Rejected` and `Deactivated` | "Not found" is answered only when **every** list was read, each with its `list` present. A list that is missing from an answer, or an answer that cannot be read, is an error, so the order stays unconfirmed. |
| Fee summary | `GET /v5/account/fee-rate?category=spot` | BTCUSDT's rates stand for the account; the tier is the key's `vipLevel`. |
| Account stream | private WebSocket, topic `order.spot` | See below. |

Order types: limit with GTC, IOC, FOK and post-only (`PostOnly`, which at Bybit is a time in force;
combined with IOC or FOK it is refused before sending), and market orders on a **unified** account,
whose size can be in the base coin (`marketUnit: baseCoin`) or the quote coin
(`quoteCoin`). Good-til-date and day orders are refused before anything is sent. **Stop-limit orders
are not placed**: Bybit's spot stop orders are conditional orders (`orderFilter: StopOrder`/`tpslOrder`)
with their own rules; such orders placed elsewhere are shown as order type `Other`, and the stop and
TP/SL kinds can be cancelled (see "Conditional orders").

## Conditional orders

A unified account's open orders (`/v5/order/realtime`) hold **every kind** of order unless
`orderFilter` narrows them (conditional, spot TP/SL, OCO). Bybit's cancel looks for an ordinary
order unless its own `orderFilter` (`Order`, `StopOrder`, `tpslOrder`; spot only) says otherwise, and
it leaves a conditional order live when it is not told. So a cancel first reads the order
(`realtime`, by market and number) and sends:

* no `orderFilter` for an ordinary order, and for an order that has already triggered (it rests in
  the book as an ordinary one);
* `orderFilter: StopOrder` for an order waiting for its trigger with `stopOrderType` `Stop`;
* `orderFilter: tpslOrder` for one with `stopOrderType` `tpslOrder`;
* **nothing** for any other order waiting for a trigger (`OcoOrder`, `BidirectionalTpslOrder`,
  `TakeProfit`...): the cancel endpoint documents no filter for them, so the result is `Rejected`
  with a sentence that says to cancel it on Bybit. Nothing is sent, so nothing is guessed.

If the order cannot be read, the cancel is an error and nothing is sent. An order's id stays
`SYMBOL:orderId`, so it does not change when an order triggers. Inferred, not verified: that a spot
conditional order is `stopOrderType: Stop` and a spot TP/SL order `tpslOrder` (the enum lists both),
and that an order that has triggered is cancelled as an ordinary one.

## Order ids and lists

* Bybit finds, cancels and amends an order by market and number, so an order's id is
  `SYMBOL:orderId` (`BTCUSDT:1321003749386327552`).
* Open orders are read for the whole spot category, 50 a page, following `nextPageCursor`, up to
  1000 orders; more than that is an error, not a silently short list.
* A list answer **must carry its `list`** (empty is fine). An answer without it is not "no orders":
  it is an error (`Invalid`, "could not be read") for open orders, history, executions, markets,
  prices and fee rates alike. This matters most for a lookup by client id or by number: a lookup
  that read nothing is not evidence that the order is not there, so an unconfirmed order is not
  cleared as `NotPlaced` on it.
* History is `/v5/order/history`, 50 a page. Bybit answers a **time range of at most 7 days** (for
  unified accounts; a classic account's spot history takes no range): a longer range is cut to its
  **newest** 7 days. Since 2026-12-03 a unified account's history leaves out `Cancelled`,
  `Rejected` and `Deactivated` unless the request names `orderStatus` (and for these Bybit keeps
  24 hours, not 7 days). So a history is read as up to four lists: the plain one (`Filled`,
  `PartiallyFilledCanceled`) and one request per hidden status. The pages of these lists are merged
  into one, newest first, and `next_cursor` is an opaque marker of the position in all of them. A
  history filtered by status asks only for what it needs: `Cancelled` reads the plain list (for
  `PartiallyFilledCanceled`), `Cancelled` and `Deactivated`; `Failed` reads `Rejected`. A classic
  account's history has no `orderStatus` and keeps every closed order, so it is one list. Orders
  older than 24 hours that were cancelled with nothing filled are therefore not in a unified
  account's history at all.
* An order's status is read from the lists in turn (open, recently closed, history, hidden
  statuses), so a cancelled order is still found by number or by client id for the 24 hours Bybit
  keeps it.
* Executions are `/v5/execution/list`, 100 a page, with the same 7-day limit on a range.
* A fill's fee is in the quote coin when Bybit charged it there, converted at the fill's price when
  it was charged in the base coin, and **shown as 0 when it was charged in a third coin** (no price
  for it is known). A list that names no fee coin gets the coin Bybit's own rule gives for a positive
  maker rate (the coin received).
* A market order is read with the unit Bybit states (`marketUnit`); one that states none is a size
  in the quote coin for a buy and the base coin for a sale (classic spot behaviour).

## Balances

* **Classic** (`SPOT` wallet): available is `free`, which that wallet states; held is the rest.
* **Unified**: Bybit's `locked` covers open **spot** orders only, but a unified account's funds can
  also be reserved for derivatives and liabilities, so `walletBalance - locked` can be more than
  can be traded. Available is therefore, in this order:
  1. the coin's `availableToWithdraw` when Bybit gives one (never more than `walletBalance -
     locked`; what can be withdrawn is what nothing at all uses, so it can understate but not
     overstate what can be traded);
  2. `walletBalance - locked` only when the answer itself shows nothing else is in use: the
     account's `totalInitialMargin` and the coin's `borrowAmount` are both stated and zero;
  3. otherwise **zero**: Bybit states no figure and nothing proves that no funds are reserved, so none
     of the balance is called available.
  Held is `walletBalance - available`, so the two add up to the wallet balance. In case 3 the whole
  balance is shown as held: it is there, but not offered as free to trade.
* Inferred, not verified: whether a unified wallet answers `availableToWithdraw` or leaves it empty
  (the documentation describes it without saying; the WebSocket wallet example fills it, the REST
  example's coin is zero), and that `totalInitialMargin` is `0` for an account that uses no margin.
  If Bybit leaves the field empty and the account uses margin, available shows 0 until a figure is
  read some other way.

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
* `10003` and `10007` (key), `33004` (key expired), `10004` (signature), `10009` and `10010`
  (address) are authentication errors whatever the HTTP status; `10005` is a missing permission and
  `10020` (not a unified account) a refusal; `10006`, `10018`, `170005`, `170222` and HTTP 429 are
  rate limits. (`33004` and `10018` are not in Bybit's own list of codes; they are in the lists of
  ccxt and Hummingbot.) A bare HTTP 403 is Bybit's address limit or a region block, and a bare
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
* Bybit pushes an order message for every change of an order, a cancel, an amend or a new order
  made over REST included (the private order page lists the same fields as REST, `marketUnit` too).
  The fake does that for `examples/bybit_mock.rs` (`BybitExchange::announce_rest_changes`); it is
  off in the conformance suite, which announces by hand. Inferred from the documentation, not seen.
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
* Whether `openOnly=1` on `/v5/order/realtime` returns the recent closed orders **instead of** the
  open ones or **as well as** them (the documentation says "return cancelled, rejected or totally
  filled orders"): lookups read the plain list and the `openOnly=1` list both, so either is fine. A
  classic account does not support the parameter and is not sent it.
* That the hidden-status requests (`orderStatus=Cancelled`, `Rejected`, `Deactivated`) are answered
  for a start and end time that reach back more than 24 hours with the orders that exist (Bybit
  documents 24 hours of data for them), instead of being refused; the time range is passed on as
  asked.
* That `PartiallyFilledCanceled` is in the plain history of a unified spot account (it is a closed
  status and not one of the three the documentation says are left out).
* That a classic account's `/v5/order/history` rejects no parameter this adapter sends (it sends no
  time range there).
* That `order.spot` is accepted as a topic by every account type, and that the order push carries
  the same fields as REST (the documentation says it does).
* What a wrong signature (`10004`), a missing permission (`10005`), a timestamp outside the window
  (`10002`) and a rate limit (`10006`) look like on the wire: their HTTP status and headers. Only
  `10003` and `10001` (no key) were seen (below). Both an HTTP 401 and a 200 with the code are
  handled for every code.
* The `X-Bapi-Limit*` rate-limit headers: the public replies carry none, and the private ones could
  not be read. The adapter does not use them: a rate limit is waited out for a fixed second.
* Which fee coin Bybit charges for a given fill: the rule is documented ("Spot fee currency
  instruction"); an execution that states `feeCurrency` is used as stated.
* That 120 ms between requests keeps one sync (about five calls) and a burst of cancels under every
  limit.

## Live-verified (2026-12-22, no key)

Captured from `api.bybit.com` (public) and `api-testnet.bybit.com` plus its WebSocket (a made-up key
`test` and secret `test`; nothing sensitive was sent or kept). The bodies are in `src/bybit/fixtures/`
and are decoded by `live_shapes_tests.rs` and `stream.rs`.

* `GET /v5/market/time`: `result.timeSecond/timeNano/timeMicro` are strings, the top-level `time` is
  milliseconds as a number.
* `GET /v5/market/instruments-info?category=spot`: every field the adapter reads is a string
  (`basePrecision`, `quotePrecision`, `minOrderQty`, `maxOrderQty`, `minOrderAmt`, `maxOrderAmt`,
  `maxLimitOrderQty`, `maxMarketOrderQty`, `tickSize`); BTCUSDT's quote precision is `0.0000001`,
  its tick `0.1`. **The full list is one answer** (494 markets, no `nextPageCursor`; `limit` is
  ignored for spot), every one `Trading` with every rule we need. **An unknown symbol is HTTP 200
  with an empty list**, not a parameter error (so `product()` answers "not offered").
* `GET /v5/market/tickers?category=spot`: all prices are strings; a market with no book states
  `bid1Price`, `bid1Size`, `ask1Price` and `ask1Size` as `""` (USDTBRL), read as no bid and no ask.
  **An unknown symbol is `retCode 10001` "Not supported symbols"** (here a parameter error), and so
  are a wrong or missing `category` ("Illegal category").
* A symbol is case-sensitive in the market list as sent (`btcusdt` is answered, `BTC-USDT` is not).
* **A private GET with a key Bybit does not know is HTTP 401 with an empty body** (`wallet-balance`,
  `order/realtime`, also with no headers, a bad signature or an old timestamp; the key is read
  first). `GET /v5/user/query-api` and every **POST** answer HTTP 200 with
  `{"retCode":10003,"retMsg":"API key is invalid."}`; a POST with no key headers is 200 with
  `10001` "apiKey is missing". `HttpClient` maps the 401 to an authentication error and the adapter
  maps the code to one, so both are the same to the user.
* WebSocket (`stream-testnet.bybit.com/v5/private`): a heartbeat is answered
  `{"op":"pong","args":["<ms>"],"conn_id":...}` before login (on the **public** socket
  `{"success":true,"ret_msg":"pong","op":"ping"}`); a login with an unknown key is
  `{"success":false,"ret_msg":"API key is invalid.","op":"auth"}` and **the socket stays open**
  (the stream closes it and backs off); a subscription before login is
  `{"success":false,"ret_msg":"Request not authorized","op":"subscribe"}`; an unknown topic names
  itself in `ret_msg` (so `order.spot` **is** a real topic, as it answers "not authorized" and not
  "does not exist"); an unknown op or text that is not JSON is `Params Error`.

Still documentation only: everything a valid key reads or writes (wallet fields, order and
execution rows, `openOnly`, the hidden statuses, conditional orders, amend, the order push), and the
HTTP status of `10002`, `10004`, `10005` and `10006`.

## Compared with other clients

Read on 2026-12-22, never run: pybit, the official `api-usage-examples`, `bybit-rust-api`, ccxt
(with its WebSocket), Hummingbot's connector.

| Point | Ours | Theirs | Verdict |
| --- | --- | --- | --- |
| Signed text | `timestamp+key+recvWindow+(query \| JSON body)` | the same everywhere | same |
| GET query signed | the exact text sent, percent-encoded | pybit and ccxt sign and send the raw `k=v&..` (no encoding), the Rust SDK form-encodes both | ours is right: signed text and sent text are one string, so key order does not matter |
| `X-BAPI-SIGN-TYPE: 2` header | not sent | all of Bybit's demos send it; ccxt and Hummingbot do not | not in the v5 guide; omitted |
| `recv_window` | 5000 with a measured clock offset | 5000 (pybit, Rust SDK), 50000 (Hummingbot), pybit widens on `10002` | ours is fine: the offset is measured |
| `nextPageCursor` | decoded once, then encoded once | pybit and ccxt send Bybit's text as it came; the Rust SDK double-encodes | **fixed**: Bybit hands the cursor out percent-encoded (`%3A`, `%2C` in its own examples), so a client that encodes again sends `%253A`; ours decodes first |
| `10018` | rate limit | ccxt: rate limit | **fixed** (was an unknown code on a read) |
| `33004` | authentication (key expired) | ccxt, Hummingbot: authentication | **fixed** |
| `10020` | refusal (not a unified account) | ccxt: permission denied | **fixed** |
| Unknown symbol, market list | empty list, "not offered" | n/a | ours matches the live answer; the old comment ("a parameter error") was wrong and is gone |
| Order status map | same as ccxt, `PartiallyFilledCanceled` is Cancelled | ccxt: closed; Hummingbot: cancelled | same |
| Closed and cancelled lists | `orderStatus` sent for the hidden statuses | ccxt: `orderStatus: Cancelled` / `Filled` | same idea |
| Cancel of a trigger order | `orderFilter: StopOrder` / `tpslOrder` read first | ccxt: `orderFilter: StopOrder` for a trigger | same |
| Available balance (unified) | `availableToWithdraw`, else wallet minus locked only if no margin and no borrow, else 0 | ccxt: `availableToWithdraw` else `free`, used = `locked` + margins | ours is stricter, on purpose (never overstate funds) |
| WebSocket login | `{"op":"auth","args":[key, expires, sig]}`, sig of `GET/realtime<expires>`, expires 10 s ahead | the same (pybit, Rust SDK, Bybit's demo) | same |
| WebSocket topic | `order.spot` | `order` (all categories) in pybit's and ccxt's examples; Hummingbot `order` | both exist; ours is narrower and accepted live |
| Heartbeat | `{"op":"ping"}` | pybit 20 s, Bybit's demo 15 s, ccxt 18 s; the pong is recognised as `ret_msg:"pong"` or `op:"pong"` | ours answers to both shapes |
| Login success | `success:true` | ccxt also takes `retCode == 0` | ours: both are accepted (a reply with a `retCode` is read by it) |
| Retries | writes never, reads once after a fixed 1 s on rate limit | pybit retries `10002`, `10006`, `30034`... after waiting for `X-Bapi-Limit-Reset-Timestamp` | ours does not read the header; the fixed wait is the cost |

## What a testnet key would add

A **Read-Write testnet key** (made on `testnet.bybit.com`, its own sign-up; give it Spot Trade and
nothing else) and the test coins its faucet gives would let `examples/bybit_testnet.rs` settle the
inferred list above. It is not run by anything; it refuses every host but the testnet's (fixed in
`src/bybit/testnet.rs`, behind the `testing` feature):

```text
DEGENVIEW_BYBIT_TESTNET_KEY=... DEGENVIEW_BYBIT_TESTNET_SECRET=... \
    cargo run --example bybit_testnet --features testing,bybit
```

It reports one line for each, naming what Bybit answered:

1. a wrong secret: the HTTP status and code of `10004`;
2. the key: `uta` and `permissions` of `query-api` (are `SpotTrade` and `Wallet` as assumed?);
3. the wallet rows: whether a unified wallet states `availableToWithdraw`, `totalInitialMargin`,
   `borrowAmount`;
4. the market's rules, quote and fee rates, open orders, history of every status and of Cancelled
   alone, fills, a client id that does not exist (the list shapes with real rows, `nextPageCursor`);
5. a **post-only limit buy at half the best bid**: preview, place, read back, found by client id,
   in the open list, and its push on `order.spot` (the order stream's login and message shapes);
6. an amend of its price (`/v5/order/amend`: native, same id);
7. the cancel, the order afterwards as `Cancelled` (via `order/realtime`), in the history **only**
   because `orderStatus=Cancelled` is asked, and found by client id; a second cancel is `NotFound`;
8. whatever is left is cancelled at the end.

What it cannot cover: conditional and TP/SL orders (the cancel routes by `orderFilter`), a rate
limit, the hidden statuses older than 24 hours, a key with Withdrawal ticked, and mainnet-only rules.

## Not done

* Nothing was run against a real Bybit account (read-only or trading). The first run with a key
  should be Read-Only, checking the connect step, balances and open orders, before a trade key.
* Sub-account keys and master-key behaviour were not looked at.
* UTA-specific behaviour such as spot margin or the "auto borrow" flags is not handled: `isLeverage`
  is fixed at 0.
