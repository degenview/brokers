# BingX spot adapter

Spot trading on **BingX** (bingx.com, the global exchange) through its Open API
(`https://open-api.bingx.com`) and the account WebSocket
(`wss://open-api-ws.bingx.com/market?listenKey=<key>`). Only spot: no perpetual or standard
futures, no copy trading, no margin, no sub-account, **no transfer, withdrawal or deposit**.
Symbols are written `BTC-USDT`.

**Nothing here was run with a BingX key, and no order was ever placed** (no key exists for this
work). The public market endpoints, the error envelopes of requests that carried a made-up or no key,
and the WebSocket (the heartbeat and the answers to a subscription on the public stream, the refusals
on a made-up listen key) were called live on 2026-12-22 (see "Live-verified"). Everything that
needs a valid key was built from BingX's published reference and from reading other clients. Every
shape under "Inferred" is untested against BingX. The fake exchange in `src/bingx/fake.rs` is
**constructed** from the reference, not captured from the service, except for the files in
`src/bingx/fixtures/`, which are real captures (the WebSocket ones are labelled in the test that
reads them). The adapter is `experimental`.

**Where the specification came from.** `developers.bingx.com` is a JavaScript application that could
not be rendered by the tools used here. The reference used is the official `BingX-API/api-ai-skills`
repository (BingX's own organisation on GitHub: the spot trade, account, market, wallet-permission
and listen-key pages, with their error codes and rate limits, and BingX's own signing helper),
checked point by point against the live service wherever a public endpoint or an error envelope could
show it. Re-check the page of any endpoint before relying on a detail.

## Authentication

* An **API key and a secret** from BingX's API management page. A new key is **read-only**; spot
  trading has to be switched on for it. The setup steps say to leave futures, withdrawals and every
  transfer permission off.
* Every private request carries the key in the `X-BX-APIKEY` header, a `timestamp` (milliseconds)
  and a `signature`: the lower-case hex HMAC-SHA256, keyed by the secret, of the request's
  parameters **sorted by name and joined as `name=value&name=value`, values not percent-encoded**,
  with `signature` itself left out. The signature is appended last. A `GET` or `DELETE` sends
  everything in the query; a `POST` sends it as an `application/x-www-form-urlencoded` **body**,
  which is how BingX's own helper does it. No `recvWindow` is sent (BingX's default is 5000 ms).
  The vectors in `signer.rs` were **computed independently with `openssl dgst -sha256 -hmac`** over
  the documented text, not copied from BingX.
* A value that would change the signed text when decoded (it holds `&`, `=`, `?`, `#` or a line
  break) is refused before anything is sent.
* The public market endpoints carry neither key nor signature. The listen-key endpoints carry the
  key header alone (as documented).
* The clock is measured when connecting (`GET /openApi/swap/v2/server/time`, `data.serverTime` in
  milliseconds; the spot server-time endpoint answers in **seconds**, so it is not used) and every
  timestamp is corrected by the difference. If that read fails the computer's clock is used. The
  offset is not refreshed during a session; a drifting clock ends in code `100421` ("Invalid or
  expired timestamp"), which is reported with advice about the clock.
* **Rights** are read from `GET /openApi/v1/account/apiPermissions` (answer: an object at the root
  with `permissions`, a list of numbers: 1 spot trading, 2 reading, 3 futures, 4 universal
  transfer, 5 withdrawal, 7 internal transfer). If that cannot be read, `GET
  /openApi/v1/account/apiRestrictions` (`enableReading`, `enableSpotAndMarginTrading`,
  `enableWithdrawals`, `enableInternalTransfer`, `permitsUniversalTransfer`) is tried. If neither
  answers as documented, the rights are *not stated* (`trade_unstated`) and the first refused order
  tells. *Can transfer* is set for any of 4, 5 and 7: a key that can move funds is more than this
  adapter needs and is flagged. A read that fails because of the key, the rate limit or the network
  is an error, not "unstated". Both shapes are **inferred** (see below).
* The account number is `GET /openApi/account/v1/uid` (`data.uid`); a key without one cannot be
  connected, because orders could not be attributed to an account.
* Never written to an error, a log or a snapshot: the key, the secret, the signature (also in a
  query or a body that a server or a proxy echoes back: the HTTP client learns a signature a signer
  produces, in a header, a query or a body), the listen key, and the signed text.

## What is implemented

| Operation | Endpoint | Notes |
| --- | --- | --- |
| Key, account | `GET /openApi/v1/account/apiPermissions`, `/apiRestrictions`, `/openApi/account/v1/uid` | See above. |
| Balances | `GET /openApi/spot/v1/account/balance` | `free` is available, `locked` is held. |
| Markets | `GET /openApi/spot/v1/common/symbols` | See "Markets". |
| Quote | `GET /openApi/spot/v1/ticker/24hr?symbol=` | Bid, ask, last; stamped with the answer's top-level `timestamp`. |
| Preview | estimates only | BingX has **no order-test endpoint** for spot (`/trade/order/test` is "Endpoint does not exist", read live). Fee and total are worked out here from the book and `GET /openApi/spot/v1/user/commissionRate`; a limit that crosses the book pays the taker rate. The market's rules are checked by the model before, and by BingX when the order is sent. |
| Place | `POST /openApi/spot/v1/trade/order` | Sent once; `newClientOrderId` = our client id (see "Order ids"). |
| Cancel | `POST /openApi/spot/v1/trade/cancel` | One request per order, by market and number. |
| Change | not available | BingX has no call that changes an open order in place (its cancel-and-replace is not used): `native_edit` is false, and `preview_edit` and `amend` answer `Unsupported` with a sentence that says to cancel and place anew. |
| Read | `GET /trade/query`, `/trade/openOrders`, `/trade/historyOrders`, `/trade/myTrades` | See below. |
| Find by client id | `trade/query?clientOrderId` when the market is known, then `openOrders` and `historyOrders` filtered by client id | "Not found" is answered only when **every** list was read with its list present. A list that is missing from an answer is an error, so the order stays unconfirmed. |
| Fee summary | `GET /openApi/spot/v1/user/commissionRate?symbol=BTC-USDT` | BTC-USDT's rates stand for the account; the tier is not stated. |
| Account stream | listen key + `spot.executionReport` | See "The account stream". |

Order types: **limit** with GTC, IOC, FOK and post-only (`timeInForce: PostOnly`), **market sell**
by quantity of the base coin, and **market buy by an amount of the quote coin to spend**
(`quoteOrderQty`). A market buy by *quantity* is **refused before anything is sent**: BingX's
reading of `quantity` for a market buy is not something that could be checked without a key, and a
wrong reading would spend a different amount than the one confirmed. Good-til-date and day orders
are refused before sending. **Stop and stop-limit orders are not placed**; such orders placed
elsewhere are shown with their trigger price and as order type `Other`.

## Markets

* `common/symbols` is **rate limited to 1 request a second per address** (documented). The
  connection spaces its reads of it 4 × the request gap apart (about 1 s), so a market list and a
  market never go over.
* A symbol is `BASE-QUOTE`. The adapter reads `BTC-USDT`, `btc/usdt`, and undelimited `*USDT` or
  `*USDC` names with a base of at least two characters, and writes `BTC-USDT`. **Names with more
  than one dash or other punctuation** (BingX lists `ZK-OLD-USDT`, `D.O.G.E.-USDT`, `$RIF-USDT`,
  read live) cannot be split into base and quote with certainty, so they are **never guessed**: they
  are not offered, and a chart of one of them is "not supported", not a different market.
* Numbers in the market list are JSON numbers (`1e-06` appears) and are parsed as decimal text, not
  as floating point. An order's number, past 2^53, keeps every digit.
* Steps: price = `tickSize`, size = `stepSize`, minimum size `minQty`, minimum value `minNotional`,
  maximum size `maxQty`. The step of a quote amount (market buy by amount) is **inferred** to be the
  `tickSize`. The maximum of a market buy is `maxMarketNotional` when positive (`-1` appears: no
  limit). A market missing a rule is not offered.
* A market whose `status` is not `1` is shown offline; one whose `apiStateBuy` or `apiStateSell` is
  `false` is shown with trading disabled (both read live: `TAKER-USDT`, `RE-USDT`).
* **An unknown symbol is HTTP 200 with `"symbols": null`** (read live), read as "not a market".

## Order ids and lists

* BingX finds and cancels an order by market and number, so an order's id is `SYMBOL:orderId`
  (`BTC-USDT:1797949790285000001`).
* **Client ids.** `newClientOrderId` is 1 to 40 letters, digits and **underscores** (documented):
  no dash. This crate's ids are dashed UUIDs, so a dashed id goes out with underscores and comes
  back with dashes. An id BingX would not take (any other dash, a space, a non-ASCII letter, more
  than 40 characters) and a UUID already written with underscores (it would come back with dashes)
  are refused before sending (an `Invalid` error, nothing sent). The descriptor says
  `max_len: 36` and `idempotent: false`: a reused id of a live order is refused by BingX, so a retry
  looks the order up first. The underscore mapping is **inferred**.
* Open orders are read for every market at once (`data.orders`, no `symbol`).
* History is `historyOrders`: `pageIndex` from 1, `pageSize` up to 100, `pageIndex × pageSize` at
  most 10 000, `status` `FILLED`, `CANCELED` or `FAILED`. The cursor is the next page number as text;
  the end is known from `data.total` when BingX gives it. A history filtered by status asks only for
  what it needs, and asking for open orders asks BingX nothing (history holds finished orders).
* **Trades (fills)** are per market: `myTrades` **requires a symbol**. A request that names an order
  or a market asks that one. A request that names neither asks the markets the account is known to
  use: those of the orders placed on this connection, of the open orders, and of the newest page of
  history, **at most 8**. There is **no cursor** (BingX's `fromId` paging was not checked), so only
  the latest trades of each market are listed, and a trade in a market the account used long ago and
  not since is not found by an unfiltered read. This is a documented limitation.
* A fill's id is `SYMBOL:id`. Its fee is the absolute value of `commission` when charged in the
  quote coin, converted at the fill's price when charged in the base coin, and shown as 0 when
  charged in a third coin (no price for it is known). An order's own `fees` is zero: the fees are
  on the fills.
* A list answer **must carry its list** (an empty list, or `null` for `orders`, is fine). An answer
  without it is an error (`Invalid`, "could not be read"), so an unconfirmed order is not cleared
  as never placed on it.
* The orders BingX lists carry no time in force, so `tif` is `None` for an order read from REST or
  the stream.

## Outcomes that matter

BingX answers nearly every refusal with **HTTP 200** and a non-zero `code` (read live), so a 2xx is
not a success until the code has been read (`api.rs`). Some endpoints (the key's rights) have no
envelope.

* A write is sent once. A lost reply, a 5xx, an unreadable 2xx, an answer to an order that names no
  order number, `100500` (busy) and **every code this adapter has never seen** are
  `OutcomeUnknown`; the runtime then looks the order up by its client id.
* Only BingX's named order refusals are `Rejected`: balance (`100202`), a symbol that is not there
  (`100204`), parameters (`100400`), the limit on pending orders and the like. The list is in
  `api.rs` with a test that no code is in two groups. The same codes, on a read, are `Invalid`
  or `NotFound` as fits.
* "Order not found" (`100404`) is `NotFound`; a cancel then reads the order to say whether it had
  filled (`AlreadyFilled`), been cancelled (`NotFound`), or is still open (`Rejected`).
* `100413`/`100412` (key), `100001` (signature) and `100419` (the IP address is not allowed for the
  key) are authentication errors whatever the HTTP status; `100004` is a missing permission.
  `401` is `Auth`, `403` is `Permission`, a bare `404` is a wrong path, **never** "no such order".
* `100421` with "timestamp" in its words is the clock: `Transient` on a read, `Rejected` on a write
  (BingX checks the time before it does anything).
* `100410` and `109429` and HTTP `418`/`429` are rate limits. BingX blocks the endpoint for a fixed
  **300 seconds** when a limit is exceeded and says so as "(in Ns)": the wait is read from the
  message, or 300 s. A `100410` naming no time at all is a momentary throttle and waits only the
  runtime's few seconds. A rate-limited write is **never resent**.
* The adapter spaces requests 250 ms apart (4 a second). BingX's limits: 10 order creations a
  second, 5 cancels, 5 trade-list reads a second, 2 commission-rate reads a second, 1 market-list
  read a second per address.

## The account stream

* A **listen key** is made with `POST /openApi/user/auth/userDataStream` (the API key header, no
  signature); the socket is `wss://open-api-ws.bingx.com/market?listenKey=<key>`. Every connection
  gets a key of its own, and a key BingX ended is never reused. The key is made known to the
  scrubber at once.
* The key is valid for an hour and is extended with `PUT` every half hour (90 silence limits at the
  default timing). A failed extension ends the session; the next one starts with a new key. **The
  key is never `DELETE`d**: the endpoint takes no account-specific argument other than the key and
  a key may be shared with another client of the same account.
* **Every frame is a gzip-compressed binary message** (read live: the server's pings and the
  answers to subscriptions). The adapter decompresses them, bounded in size, and reads plain text
  frames as well.
* **Heartbeat.** The server sends `{"ping": "<id>", "time": "<text>"}` about every 30 seconds
  (seen at 5.5, 35.7, 65.8 and 95.9 s on the public stream) and the client answers
  `{"pong": "<id>", "time": "<same text>"}`; the stream continued for 100 s that way. **A WebSocket
  ping frame sent before any subscription made the server reset the connection** (read live), so
  none is ever sent: the silence that ends a connection is three times the stream timing's limit.
* **Subscription.** `{"id": "<id>", "reqType": "sub", "dataType": "spot.executionReport"}`,
  acknowledged by `{"code": 0, "id": "<id>", "msg": "SUCCESS"}`; `Connected` is reported only after
  the acknowledgement. A data message carries `"code": 0` too, so the code alone says nothing.
  With a made-up listen key the socket opens (HTTP 101) and BingX sends `{"code": 100401, "msg":
  "listenKey expired, order message will not be pushed.", "dataType": "public.listenKeyExpired"}`
  and an error with the same code for the subscription: either ends the session.
* An `executionReport` is read as one order (`s` market, `S` side, `o` type, `q` and `Q` size, `p`
  price, `X` status, `i` order id, `C` client id, `z` filled, `Z` filled value, `T` time). It is a
  change to one order, with no snapshot: a connection that opens or reopens says `Connected` and
  the runtime reads the orders, which is how anything missed while it was down is found. A change
  can arrive twice; the book ignores the repeat. Only `spot.executionReport` is subscribed.
* The fake pushes a report for every order the REST calls create or cancel
  (`BingxExchange::announce_rest_changes`, used by `examples/bingx_mock.rs`); it is off in the
  conformance suite, which announces by hand.

## Limits, on purpose

* Global bingx.com and spot only. No testnet or demo host (a loopback override exists for tests
  only), no margin, no futures.
* No stop orders, no take-profit or stop-loss, no brackets, no batch endpoints, no change in place.
* No funds-movement endpoint is ever called. A key with a withdrawal or transfer permission is
  reported as such, and the setup steps tell the user not to enable them.
* A market buy is by amount only (see above); a market sell is by quantity only.
* Fills have no cursor and an unfiltered read covers at most 8 markets (see above).
* Exotic symbols (more than one dash, dots, `$`) are not supported (see above).
* The permission endpoints and the account number need the key's read permission.

## Inferred, not verified

* **Every private response shape**: order creation, cancel, query, open orders, history, trades,
  balances, commission rates, `uid`, `apiPermissions` and `apiRestrictions`. They come from the
  reference's examples.
* That a `POST` with the signature in the form body is accepted (the reference's own helper does
  exactly this) and that the parameters need to be sorted for the signature (the helper sorts them).
* That `newClientOrderId` with the dashes turned into underscores is accepted and returned as sent.
* That `GET /openApi/v1/account/apiPermissions` lists `1` for a key with spot trading enabled and
  `4`, `5` or `7` for those that can move funds (the reference lists the numbers, not which settings
  produce them).
* The listen key's success shape (a top-level `listenKey`, or under `data`; both are read), the
  `PUT` answer, and the `executionReport` fields and codes above. Whether BingX sends its heartbeat
  on the private stream the way it does on the public one.
* The quote-amount step of a market buy (taken to be the market's `tickSize`).
* That `orders: null` means "no orders" for a list read.
* That `data.total` of the history is the number of matching orders.
* Which fee coin BingX charges for a given fill.
* The `X-RateLimit-*` headers: not used. A rate limit is waited out as BingX words it, else 300 s.
* That 250 ms between requests keeps one sync and a burst of cancels under every limit.

## Live-verified (2026-12-22, no key)

Captured from `open-api.bingx.com` (public endpoints, and private endpoints answering a made-up
key or none) and its WebSocket. The bodies are in `src/bingx/fixtures/` and are decoded by
`live_shapes_tests.rs` and `stream.rs`.

* `GET /openApi/spot/v1/common/symbols`: numbers are JSON numbers (`tickSize`, `stepSize`, `minQty`
  (`1e-06` appears), `status` is `1` or `0`, `apiStateBuy`/`apiStateSell` booleans, `maxMarketNotional`
  can be `-1`); an unknown symbol is HTTP 200 with `data.symbols: null`; some names have more than
  one dash.
* `GET /openApi/spot/v1/ticker/24hr?symbol=`: `data` is an **array**, with numeric `lastPrice`,
  `bidPrice` and `askPrice`, and the top-level `timestamp`; an unknown symbol is `100204`
  "symbol is not found.".
* `GET /openApi/swap/v2/server/time` is milliseconds; `/openApi/spot/v1/server/time` is seconds.
* **A private request with a key BingX does not know is HTTP 200 with code `100413`**; one with no
  key header is `100413` "Missing API key"; a wrong method is `100400` "Please use the correct
  request method"; an endpoint that does not exist (`/spot/v1/trade/order/test`) is `100400`
  "Endpoint does not exist". The listen-key `POST` with an unknown key is a bare 404 with an empty
  body (mapped to an authentication error).
* WebSocket: all frames gzip binary; the heartbeat and pong exchange; a made-up listen key opens the
  socket and is then told `100401`; a WebSocket ping before a subscription resets the connection.

Still documentation only: everything a valid key reads or writes, and the HTTP status of `100001`,
`100004`, `100410`, `100421`.

## What a real key would add

A **read-only key** would settle the shapes of `apiPermissions`, `uid`, `balance`, `openOrders`,
`historyOrders`, `myTrades` and `commissionRate`, the listen key's answer and the private
stream's heartbeat, without any risk. A key with spot trading and a small amount would settle the
write path (the signature in the form body, the underscored client id, the order and cancel
answers, `executionReport`) with one far-from-the-market post-only limit order and its
cancellation. Neither exists yet, and nothing in this crate or its tests uses one.

## Not done

* Nothing was run against a real BingX account (read-only or trading). The first run with a key
  should be read-only, checking the connect step, balances and open orders, before a trade key.
* Sub-account keys and master-key behaviour were not looked at.
* A refresh of the clock offset during a long session.
* The `fromId` paging of trades and the account-wide trade list.

## Perpetual futures (read only)

Two venues in `bingx/perp/`: `bingx-perp` (`open-api.bingx.com`) and `bingx-perp-demo`
(`open-api-vst.bingx.com`, VST demo money). They read margin, positions, open and finished orders
and fills, and send nothing else: the runtime refuses every write at a `read_only` venue, and the
adapter refuses them too.

**BingX has one key for both.** The demo has no key of its own, so each venue's host is fixed in
the code and a test holds the demo venue to the `vst` hosts.

**Nothing here was run with a key.** The fields are from the swap pages of
[`api-ai-skills`](https://github.com/BingX-API/api-ai-skills) (read 2026-12-27), compared with ccxt,
BingX.Net and the public and unsigned answers of both hosts (2026-12-28). Where they differed the
live answer won (the book ticker writes `bid_price`, `ask_price`). The fake in `bingx/perp/fake.rs`
follows them; private answers are unconfirmed.

Read again 2026-12-28, with [`docs-v3`](https://github.com/BingX-API/docs-v3), the source of BingX's
reference pages: every endpoint below is marked **API Key Permission: Read** (opening the stream's
listen key states none), and its example replies were read by the adapter's mapping without loss.

| Read | Endpoint |
| --- | --- |
| Margin | `GET /openApi/swap/v3/user/balance` |
| Positions | `GET /openApi/swap/v2/user/positions`, marks from the row's `markPrice`, else `quote/premiumIndex` |
| Markets, prices | `quote/contracts`, `quote/bookTicker` |
| Orders | `trade/openOrders`, `trade/order`, `trade/allOrders` (a week per request, 12 weeks; halved while 1000 rows come back) |
| Fills | `trade/fillHistory`, per settlement currency (the demo names none, as BingX lists only USDT and USDC here): the last 7 days, oldest first, `startTs` exclusive, halved while 1000 rows come back |
| Stream | listen key on `swap-market`; a message only says something changed, and the account is read again |

To check with a key, in this order:

* a read-only key can connect and see positions, as the reference says it may;
* `apiPermissions` and `uid` answer on the demo host;
* the list shapes (`data` itself, or under `orders` / `fill_history_orders`);
* the signs of `positionAmt` in one-way mode, and `liquidationPrice` for a cross position;
* the fields of a fill (`tradeId`, `qty` or `volume`, the form of `filledTime`);
* stop and take-profit orders carry `stopPrice`;
* a listed order carries `positionSide` (`LONG`, `SHORT`, or `BOTH` in one-way mode), as the reference
  says, and `reduceOnly` in one-way mode, which only its examples show: without it, whether an order
  closes a position is not known;
* the demo account settles in `VST` in the balance and positions, and its fills are listed when no
  currency is named;
* `fillHistory` rows carry `side` and `qty`, as the reference's example does: a row without them
  is left out, so an empty Fills tab after a trade means the shape differs.
