# Bitvavo adapter (spot, EUR and USDC markets)

Trading **spot** on **Bitvavo** (the Dutch exchange; euro and USDC markets such as `BTC-EUR`),
over the REST API v2 (`https://api.bitvavo.com`, every path under `/v2`) and the account
WebSocket (`wss://ws.bitvavo.com/v2/`). Not offered: staking, lending, deposits, withdrawals, and
Bitvavo's market-stop orders (`stopLoss`, `takeProfit`: they are shown and cancelled, not
placed). Sources: Bitvavo's OpenAPI and WebSocket descriptions and documentation pages
(`docs.bitvavo.com`, read 2026-12-16), and the keyless calls below. Bitvavo moves these;
re-check before relying on a detail.

**Experimental.** The descriptor says `experimental = true`, and the application shows the badge,
until a key has been run through the first live run described under "What could not be tested
live".

**Nothing that needs an API key was run against the live service.** No Bitvavo key exists for this
project. The fake exchange in `src/bitvavo/fake.rs` is *constructed, not observed*: it is written
from the documentation and answers the way the documentation says Bitvavo does. The conformance
suite passing proves that this adapter and that fake agree, not that either agrees with Bitvavo.
Everything under "Inferred" is untested.

## Verified

Keyless calls against the live service (2026-12-16):

* `GET /v2/markets` answers 431 markets without any header; `GET /v2/markets?market=BTC-EUR`
  answers **one object**, not a list of one. A market that is unknown, or written in lower case,
  answers HTTP 400 and `{"errorCode": 205, "error": ...}`. `GET /v2/time` answers
  `{"time": <ms>, "timeNs": ...}`. `GET /v2/ticker/book?market=BTC-EUR` answers
  `{"market", "bid", "bidSize", "ask", "askSize"}` and `GET /v2/ticker/price?market=BTC-EUR`
  `{"market", "price"}`, all strings. The adapter's public reads are tested against trimmed copies
  of these (`src/bitvavo/testdata/`).
* **Market rules.** `pricePrecision` is `null` on every market; the price step is `tickSize`
  (`"1.00"` for `BTC-EUR`, `"0.000000000001"` for `MOG-EUR`), the size step is `quantityDecimals`
  decimals and the money step `notionalDecimals`. Limits are `minOrderInBaseAsset`,
  `minOrderInQuoteAsset`, `maxOrderInBaseAsset` and `maxOrderInQuoteAsset`. Statuses seen:
  `trading`, `halted`. Every market lists `orderTypes` with `market`, `limit`, `stopLoss`,
  `stopLossLimit`, `takeProfit` and `takeProfitLimit`.
* **Errors.** Every error is `{"errorCode": <number>, "error": "<words>"}`. Without a key a private
  endpoint answers HTTP 403 and code 300 ("Authentication is required"); with a made-up key 305
  ("No active API key found"); with a short key 301; with a signature of the wrong length 308. A
  `POST /v2/order` without `operatorId` answers 400 and code 203. The shared HTTP client reads a
  numeric `errorCode` as the code (it used to read only text codes).
* **Headers.** Every answer carries `bitvavo-ratelimit-limit: 1000`, `-remaining` and `-resetat`
  (the allowance is 1000 weight points a minute; unauthenticated requests count against the
  address, authenticated ones against the key).
* **The WebSocket** accepts the upgrade without credentials. An `authenticate` message with a
  made-up key is answered `{"action": "authenticate", "errorCode": 305, "error": "No active API
  key found."}` (a **text** frame), and a `subscribe` before authentication
  `{"action": "subscribe", "errorCode": 300, "error": "Authentication is required for this
  endpoint."}`. Any message with an `errorCode` ends the connection here. A public action
  (`getTime`) is answered `{"action": "getTime", "response": {...}}`.
* **Signing.** Both known answers of the documentation are reproduced by the signer
  (`signer.rs` tests): the REST signature `44d02272...a016` (secret `bitvavo`, timestamp
  `1548172481125`, the `POST /v2/order` example) and the WebSocket one `653fc050...0d6f`
  (timestamp `1548175200641`).

Read in open-source clients (2026-12-16; **code read, not run, no key used**): the official
Python (`python-bitvavo-api`) and Node (`node-bitvavo-api`) libraries, `ccxt` (REST and `pro`),
`larscom/bitvavo-go`, `dcompoze/bitvavo-api-client` (Rust), `cyberjunky/bitvavo-aio`, `cryptoxlib-aio`
and `jorijn/bitcoin-dca` (a PHP tool that has traded real money with Bitvavo, the best evidence of
the lot). Their comments mostly copy Bitvavo's documentation, so "settled" below means code that is
used against the live service does it this way:

* **The signed string includes the query**: `timestamp + METHOD + "/v2" + path?query + body`
  (seven clients: Python, Node, Go, ccxt, `bitvavo-aio`, Rust, PHP).
* **The WebSocket authenticate success** is `{"event": "authenticate", "authenticated": true}`
  (ccxt `pro`, `cryptoxlib-aio`, the Python and Node libraries; the Go client sends no `window`,
  which is optional).
* **`operatorId`** is any integer: the official Node examples send `1`; ccxt and the documentation's
  FAQ require an integer on create, update and cancel only; no client sends one on a `GET`. A
  constant `1` is right (it only blurs attribution if another program uses `1` on the same account).
* **`clientOrderId` is accepted by `GET`, `PUT` and `DELETE /order`** (ccxt `fetchOrder` and
  `cancelOrder` send it instead of `orderId`; the documentation: "clientOrderId wins").
* **The price step is `tickSize`** (ccxt: `pricePrecision` is "deprecated, mostly 0", ignored).
* **`bitvavo-ratelimit-resetat` is a Unix time in milliseconds** (Python, Node, Go).
* **`GET /order` answers for a finished order**: `bitcoin-dca` polls it until `status` is `filled`
  and reads the `fills`.
* **`stopLossLimit` and `takeProfitLimit` use `triggerAmount`, `triggerType: "price"` and
  `triggerReference: "lastTrade"`**, and `awaitingTrigger` is an open order (ccxt).
* **Statuses.** The documentation lists `new`, `awaitingTrigger`, `partiallyFilled`, `filled`,
  `canceled` and `expired`. The Go client and ccxt also know `canceledAuction`,
  `canceledSelfTradePrevention`, `canceledIOC`, `canceledFOK`, `canceledMarketProtection` and
  `canceledPostOnly`, so every status that starts with `canceled` is read as cancelled.
* **A fee can be in the base asset**: `bitcoin-dca` reads a `feePaid` in BTC from a BTC-EUR market
  buy. It is converted to the quote asset (see "Orders").
* **Codes outside Bitvavo's table**: ccxt names `103` (rate limit), `104` (too many new orders) and
  `233` ("Order must be active (status new or partiallyFilled) to allow updating/cancelling").

## Authentication

Every private REST request carries `Bitvavo-Access-Key`, `Bitvavo-Access-Timestamp` (Unix
milliseconds), `Bitvavo-Access-Window` (10000) and `Bitvavo-Access-Signature`, the lower-case hex
of `HMAC-SHA256(secret, timestamp + METHOD + "/v2/path" [+ "?query"] + body)`. The body is the exact
JSON text sent. Public paths (`/time`, `/markets`, `/assets`, `/ticker/*`) are sent with no header
at all, which keeps the key's allowance for orders (the fake exchange checks that none carries a
key). The Python library and the Rust client sign every call once a key is set, and the
documentation says that gives a higher limit that counts against the key and not the address;
this crate does not (see "Known limits").

The timestamp must be inside the window of Bitvavo's clock, so it is this computer's clock plus
the offset measured against `GET /v2/time` when connecting (middle of the exchange against the
answer). A test with a clock an hour wrong proves requests are still accepted. The offset is
measured again when it is older than five minutes, and whenever Bitvavo refuses a request for its
time (302, 303 and 304, HTTP 403): that is a clock problem, never a revoked key, so it is not
reported as an authentication error. A read is then repeated once with the new offset; a write is
never repeated, and ends as refused with the message that the clock was out (nothing was placed).
Times kept on this computer's clock (the `since` of a client-id lookup) are converted to Bitvavo's
before they are compared with its lists.

The WebSocket authenticates with `{"action": "authenticate", "key", "signature", "timestamp",
"window"}`, the signature over `timestamp + "GET" + "/v2/websocket"`, made again on every
connection.

A key has three rights: **View**, **Trade** and **Withdraw**. This crate needs View and Trade and
never Withdraw: the setup text says so, nothing here calls a transfer endpoint, and the session
reports `can_transfer = false`. Bitvavo shows orders and trades only to a key that can trade, so
connecting reads `GET /v2/balance` (View) and `GET /v2/ordersOpen?market=BTC-EUR` (Trade); a
refusal of either (codes 300 to 311) fails the connection with a permission or authentication error
that says which right is missing.

There is no call that names the account, so the account is named by a **fingerprint of the key**
(`key-` and 16 hex characters of its SHA-256). The same key is always the same account, and the
fingerprint shows nothing of the key. The unconfirmed-order journal is scoped to it.

## What is implemented

* `connect`: key check, clock offset, View and Trade probes, session.
* `balances` (`GET /v2/balance`, weight 5): `available` and `inOrder`, empty rows left out.
* `products`, `product` (`GET /v2/markets`): the tick, the steps and limits above, the status
  (`halted`, `cancelOnly` and the auction statuses block trading; a status this crate does not know
  is `offline`, never tradable), `limit_only` when `market` is not in `orderTypes`.
* `quote` (`/v2/ticker/book` and `/v2/ticker/price`): best bid, ask and last price, stamped when
  read (Bitvavo stamps none).
* `fee_summary` (`GET /v2/account/fees`): maker and taker rates and the tier.
* `preview`: computed here, because Bitvavo has no test order: the book, the maker or taker rate
  of the market's fee category (`GET /v2/account/fees?market=`), a check against the balance
  (`INSUFFICIENT_BALANCE`). It says so in its warnings.
* `place`, `cancel`, `order`, `open_orders`, `order_history`, `fills`, `find_by_client_id`,
  `find_submission`, `preview_edit`, `amend`: see below.
* `open_stream`: the `account` channel.

## Orders

* **An order's id is `MARKET:uuid`** (`BTC-EUR:1be6d0df-...`, the uuid in lower case). Bitvavo
  finds, updates and cancels an order by market *and* `orderId`, and `orderId` is unique only per
  market, so the market is part of the id the rest of the application sees.
* **Client ids are UUIDs** (`clientOrderId` must be one; `max_len` 36, `idempotent = false`: Bitvavo
  refuses a reused one with 220, which is read as unknown, because it is very likely this very
  order). A client id that is not a UUID is refused before anything is sent.
* **`operatorId`** is required on create, update and cancel and means "the trader or bot of the
  account": the constant `1`.
* **Self-trade prevention** is set to `cancelNewest`. Bitvavo's default (`decrementAndCancel`)
  would shrink a resting order of the user's that was not touched.
* **Types.** Market (sized in the base asset, or `amountQuote` to spend an amount), limit
  (`GTC`, `IOC`, `FOK`; post-only needs `GTC`), and stop-limit: `stopLossLimit` when the stop is on
  the side a stop loss is (a sell that triggers downwards, a buy upwards) and `takeProfitLimit` when
  it is on the other, with `triggerAmount`, `triggerType: price` and `triggerReference: lastTrade`.
  Stop-limits last until cancelled. `Day` and good-til-date are refused, unsent.
* **Statuses.** `new`, `partiallyFilled` and `awaitingTrigger` are working; `filled`; `canceled`;
  `expired`; anything else `Unknown`. `restatementReason` becomes the sentence shown for an order
  that ended without filling.
* **Edit.** `PUT /v2/order` changes a limit or stop-limit order **in place**, under the same id:
  `amount` is the *new total*, `price`, `triggerAmount`. Only what differs is sent. A market order,
  a money-sized order, a finished order, and the stop of a stop that has triggered are refused
  unsent. Should Bitvavo ever answer with another order id, the new one is followed
  (`ReplacedAtomically`).
* **Cancel.** `DELETE /v2/order?market&orderId&operatorId`. An accepted cancel is `Requested`; it is
  not a cancellation, the order's own status is. A 404 with code 240 ("no such order") makes the
  adapter read the order to say whether it filled (`AlreadyFilled`) or is gone (`NotFound`).
* **Lists are per market.** `GET /v2/orders` and `GET /v2/trades` *require* `market`; only
  `GET /v2/ordersOpen` works for the whole account (weight 100, against 5 with a market). A list of
  everything therefore reads the markets this connection has seen the account use (orders it
  placed or read, markets of the assets it holds), most recent first, at most **8 markets** a page.
  An order or fill in a market never seen and not held is not listed until it is: this is the
  main limit of the adapter.
* **History** pages by `t:<created ms>` cursors (newest first, each market asked for `limit`, the
  merge sorted and cut, `created < end` applied here so no order is on two pages).
* **Fills.** `GET /v2/trades` answers no more than **24 hours** at a time, so a page is one day
  (`start = max(filter.start, end - 24h)`), across the same markets; the cursor `t:<ms>` is the
  end of the next page's day (or where a full market stopped); the floor is `filter.start`, the
  order's own creation time when a single order is asked for, else seven days back. A trade's own
  `side` is the **taker's** (documented that way for REST, as the order's for the WebSocket
  `fill`), so a fill's side is read from the order (remembered when seen, else one
  `GET /v2/order`, at most 20 lookups a call) and only when the order cannot be read is the
  taker's side used (flipped when `taker` is false).
* **Fees are in the quote asset.** A fee in the quote asset (EUR) is taken as it is. A market buy may
  carry its fee in the base asset (BTC): it is multiplied by the fill's price (an order's fee by
  its average price) to give the quote amount, so it is not recorded as 0. A fee in any other asset,
  or one in the base asset of an order with nothing filled, cannot be added and counts as 0 (not
  known).
* **Find by client id.** The open orders (all markets when no market is given, else the market's)
  and then the market's orders since the submission time; "not found" is answered only when every
  list was read. `find_submission` uses the order's market.

## Outcomes that matter

* A refusal Bitvavo names (400 with its code; 403 for the key; 409 with 431 for a market not
  trading) is a refusal, because each is decided before an order exists. The words are Bitvavo's
  plainer ones for the common codes (210 to 239, 422 to 426).
* Anything else on a write (a 5xx, a timeout, 109 "may or may not have succeeded", a reply that
  cannot be read, a reused client id) is **`OutcomeUnknown`**: the order is looked up by client id,
  never sent again. A reply to a create that has no uuid for `orderId` is unknown too.
* **Rate limit.** 429 with code 105 blocks the key until the time in the `bitvavo-ratelimit-resetat`
  header (Unix ms; Bitvavo sends no `Retry-After`). When the header is missing the time in the text
  ("The ban expires at <ms>.", which the Python and Node libraries also read) is used, else a minute.
  Codes 103 and 104 (too many requests, too many new orders: ccxt, not in Bitvavo's table, status
  not known) are rate limits too, whatever their status. A read
  waits for it only if that is short; a longer wait is returned as a rate limit with the wait
  (`retry_after_ms`), which the runtime honours, rather than held inside a sync. A 105 is not
  retried inside a read more than the shared client allows. A write is never repeated.
* **Code 233 and 240.** A cancel or an edit of an order that is not active (240, or 233 from ccxt)
  is "no such open order": a cancel then reads the order to say whether it filled, and an edit says
  the order is gone, not that the change was refused. The adapter
  keeps at least 150 ms between requests.
* **Finding an order by client id** (`find_submission`, which has the market) never answers "not found" unless it read
  everything it could be in. It asks `GET /order` with market and `clientOrderId`, then the open
  orders, then the market's orders newest first back to two minutes before the time the order was
  made (on Bitvavo's clock), up to ten pages of 1000. "Not found" needs: every page readable, every
  row's client id readable, and the last page either short or reaching the start of the window.
  A failed read, a row whose client id cannot be read, an order that is ours but cannot be read,
  a page that cannot be walked back (a full page of one millisecond) or more than ten pages are all
  `OutcomeUnknown`: the order stays unconfirmed and is not sent again. A 240 from `GET /order` is
  not an answer (see Known limits).
* **Paging** of order history and fills reads each market from the same time and merges them: the
  page holds only rows newer than the highest point to which any market is complete, so a busy
  market is never skipped by a quiet one. The cursor is that time and the ids already shown at
  exactly it (`t:<ms>:<ids>`), and every market is asked from one millisecond past it, so it makes
  no difference whether Bitvavo's `end` includes its limit. A page of only repeats is read again at
  1000; more than 1000 rows at one millisecond in one market ends the list rather than looping.
  Trade requests span 23 hours 59 minutes, under the documented 24 hours.

## The account stream

* One connection. `authenticate`, then `{"action": "subscribe", "channels": [{"name": "account",
  "markets": "*"}]}`. `Connected` is reported only after the `subscribed` answer lists the account
  channel; `{"event": "order", ...}` frames become `Orders` events (not snapshots, Bitvavo sends
  none: the runtime re-reads the orders on every connect); `fill` frames are ignored, the order's
  `filledAmount` says it and the fills are read from the trades list.
* `"markets": "*"` is what Bitvavo's AsyncAPI description allows for the account channel
  (`accountSubscriptionRequest`: "Instead of an array of markets, use `*` as the value"). **No
  open-source client sends it** (all list markets) and it was not tried with a key, so it is
  unproven. If Bitvavo refused it, the stream would never open: an error reply to the subscription
  (or a `subscribed` answer without the account channel) ends the connection with a reason that
  says the subscription failed (`the subscription to the account's order updates failed: ... (205)`),
  and it is never reported connected without events. The first live run settles it; the fallback
  would be to list the known markets and subscribe again when one appears.
* Any message with an `errorCode` ends the connection (reason scrubbed of credentials and
  signatures, control characters dropped, cut to 200 characters) and a new one is made with a
  backoff. An account that does not trade is silent for days: liveness is the WebSocket ping after
  half the silence limit, not the absence of data.

## Limits, on purpose

* **No withdrawals, deposits, staking or lending.** No call to any of them exists in this crate.
* **No market-stop orders, no trailing stops, no good-til-date, no brackets.**
* **Lists are per market** (see above): an order or fill of a market this connection never saw and
  the account does not hold is not listed.
* **No test order.** A preview is an estimate (and says so).
* **The REST trade `side` and the fee currency** are read defensively (see "Inferred").

## Inferred, not verified

* **Every authenticated response shape.** Orders, trades, balances, fees and the stream's frames
  are read from the documentation; none was seen with a key. A missing or null field is read as
  absent, and one row that cannot be read is skipped.
* **Query in the signature.** Settled by seven open-source clients (see "Verified"); still not run
  with a key. If it were wrong every read with a query would be refused with 309, at the first
  connect.
* **`"markets": "*"` is accepted** by the account subscription, as the AsyncAPI description says
  (an array of markets is the other form). Still unknown: no client sends it. A refusal would
  fail the stream with a clear reason (see "The account stream").
* **Weights.** `ordersOpen` without a market 100, with one 5; `/balance` 5; `/orders` and `/trades`
  5 each and *requiring* `market`; `/account/fees` 1; the order endpoints 1 (from the
  documentation's weight lines).
* **`/trades` window.** That a request spanning more than 24 hours is refused (the documentation says
  `end` "cannot be more than 24 hours after" `start`, which may include exactly 24 hours: requests
  span a minute less), and whether `end` is inclusive (paging asks for one millisecond more and
  drops what was shown, so it does not matter). `orderIdFrom/To` and `tradeIdFrom/To` are not used:
  their meaning is undocumented, so paging is by time and ids.
* **`PUT` keeps the order id.** The documentation says the order is updated; if Bitvavo answers
  with a different id it is followed. No client states or tests either way (ccxt and the Go client
  just parse the answer).
* **The REST trade `side`** (taker's or order's): the REST page says the taker's, the WebSocket fill
  page the order's, the Go client's field follows the taker, ccxt reads it as ours. Still unknown;
  the order's own side is used whenever the order is known.
* **Fee currency and the fee on a buy.** Corrected by `bitcoin-dca`: a market buy may carry its fee
  in the **base** asset, which is converted to the quote asset at the fill's price (an order's
  average price). A fee in any other asset is not known and counts as 0. Whether a limit buy ever
  does is not known.
* **Status after a cancel.** That an order stays `new` until the stream and the next read say
  `canceled` (or one of the `canceled...` variants; Bitvavo may cancel before answering).
* **`restatementReason` values** are read from the documentation's enumeration; no client uses
  them. `awaitingTrigger` and the stop-limit parameters are settled (see "Verified").

## Known limits

Found in review, and left as they are (none can place an order twice or lose one):

* **`GET /order` may answer 240 for a finished order.** Probably false: `bitcoin-dca` polls it for a
  filled order and ccxt's sample is a `filled` one; 240 is also what a concurrent update of the same
  order produces (ccxt's wording). The documentation words the code "does not exist or is no longer
  active", so a 240 is still never taken as "not placed" and the lists are read as well.
* **A rate-limited write ends as `OutcomeUnknown`.** A write is sent once; a 429 on it is reported
  with its wait, and the order is looked up by client id, which is safe.
* **Request weight.** A sync reads `ordersOpen` (100 without a market), balances (5) and, per
  market, orders and trades (5 each), against 1000 a minute for the key; a sync of many markets is
  paced by the runtime. The stream's ping assumption (that Bitvavo answers a WebSocket ping) is not
  verified.
* **Public calls are counted per IP** (not per key) and shared with whatever else on this computer
  reads Bitvavo's market data, such as the application's charts; a 15-minute block applies to the
  address, not the key. They are sent unsigned on purpose: signing them would count them against the
  key (the Python library and the Rust client do, for the higher limit the documentation names), and
  the key's allowance is what orders need. The trade-off is the address's allowance, which the
  charts share.
* **A fee in an unrelated currency shows as 0.** A fee in the market's quote currency is added to
  `fees` as it is and one in its base currency converted at the fill's price; any other is not known
  and counts as 0, which is how this crate says a fee is not known (the neutral model has no
  "unknown" fee). A trade not yet settled has no fee at first and the fee is learned when it
  settles (a repeat of the fill with a larger fee updates the fill instead of being dropped).
* **A status this crate does not know** (not `canceled...`) is shown as still working, with its name
  in the reason, until one it knows arrives.
* **Stop-limit is offered even if the market's `orderTypes` lack `stopLossLimit`.** Bitvavo refuses
  it (237 or 238), which is reported as a refusal.
* **One failed read in a sync loses the others.** A sync reads several lists; the runtime, not the
  adapter, decides to drop the whole sync on a failure of one. Not changed here.

## What could not be tested live

All of it that needs a key: every authenticated read, the permission probes (codes 310 and 311), the
query in the signature (settled by clients, not run), an order of each type, the stream's authentication success and its update
frames, a partial fill, an edit, a rate limit, a reused client id, the 24-hour window of the trade
list, the fees of a non-default category.

**First live run, with a key that can view and trade, a small amount and an order far from the
market:** connect (a signature refusal at this step means the query rule above is wrong); read the
balances; place a limit buy a long way under the price (the smallest EUR order is 5 EUR), find it by
client id, read it, edit its price and size, cancel it and watch the stream report each; place a
market order for a few euros and read its fill and fee; read the history and fills pages across a
day boundary; and read `GET /v2/trades` for a span over 24 hours to see what Bitvavo says.

## Open questions

* **`operatorId`.** Always `1`. If Bitvavo ever distinguishes operators, orders placed by this
  crate cannot be told from the user's own in its web app.
* **Finding an order across markets.** `find_by_client_id` with no market scans the open orders and
  the history of the markets known (up to eight, the ones seen most recently first); an order placed
  elsewhere and finished is not found, and a lookup that stops there is not conclusive about
  markets it did not read.
* **Fills in a market never seen.** As above; a history import would need the user to name the
  markets.
* **Keyword.** The crate's keywords are limited to five by a test; `kraken` was dropped from the
  list for `bitvavo` (the description still names every broker).
