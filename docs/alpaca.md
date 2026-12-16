# Alpaca adapter (US stocks and ETFs)

Trading **US stocks and ETFs** at **Alpaca**, over the Trading API (REST, `https://api.alpaca.markets`
for the live account, `https://paper-api.alpaca.markets` for the paper account, both under `/v2`),
the account stream (`wss://api.alpaca.markets/stream`, `wss://paper-api.alpaca.markets/stream`) and
the market-data API for prices (`https://data.alpaca.markets`, the free IEX feed). Not crypto,
options, margin shorts, extended hours, brackets or trailing stops. Sources: Alpaca's OpenAPI
specification for the Trading API and its documentation pages. Alpaca moves these; re-check before
relying on a detail.

Two brokers share this adapter and differ only in their hosts and their descriptor:

| Id | Money | Keys |
| --- | --- | --- |
| `alpaca` | real (`real_money = true`) | a live-account key |
| `alpaca-paper` | simulated (`real_money = false`) | a paper-account key |

Alpaca keys belong to one environment and are refused by the other; a refused key is reported as an
authentication error that names which account it was tried against.

**Experimental.** Both descriptors say `experimental = true`, and the application shows the badge,
until a key has been run through the first live run described under "What could not be tested live".

**Nothing that needs an API key was run against the live service.** The fake exchange in
`src/alpaca/fake.rs` is *constructed, not observed*: it is written from the specification and
answers the way the specification says Alpaca does. Everything under "Inferred" is untested against
Alpaca, and the conformance suite passing proves that this adapter and that fake agree, not that
either agrees with Alpaca. Only keyless calls were sent to the real service (2026-12-14, listed
under "Verified").

## Verified

Keyless calls against the live service (2026-12-14), all with a made-up key:

* `GET /v2/account` and `GET /v2/orders/{id}` on `api.alpaca.markets` and on
  `paper-api.alpaca.markets`, with and without the two key headers, answer HTTP 401 and
  `{"message": "unauthorized."}` (no `code`). `Broker::connect` reports an authentication error
  that contains neither the key ID nor the secret.
* `GET /v2/stocks/AAPL/snapshot?feed=iex` on `data.alpaca.markets` answers HTTP 401 with an **HTML**
  page from its gateway, not JSON. It is classified by its status.
* The stream's host accepts the WebSocket upgrade and answers the `auth` message of a made-up key
  with `{"stream":"authorization","data":{"action":"auth","message":"code=401, message=Unauthorized","status":"unauthorized"}}`,
  in a **binary** frame. The adapter reads text and binary frames alike and treats this as a refused
  connection.
* **Headers.** `APCA-API-KEY-ID` and `APCA-API-SECRET-KEY` are the names the service's CORS answer
  lists. Nothing is signed: the secret itself travels, over TLS, on every request, so it is the one
  value that must never reach an error, a log or a snapshot (`leak_tests.rs` makes servers echo
  every request back at every status and checks all of it).
* The methods the gateway allows (`GET, OPTIONS, PUT, DELETE, POST, PATCH`) include the `PATCH`
  and `DELETE` this adapter uses for changing and cancelling an order.

A **paper account** with a real paper key (2026-12-14, US market closed; simulated money, orders
placed far from the market and cancelled):

* Connect, balances (`USD` cash), 14,477 active assets, one asset, the snapshot quote (a bid and an
  ask of 0 after hours, read as no ask), the fee summary, the preview, a limit order placed, found
  again by its client id, read by id, and cancelled (`DELETE` answers 204; the stream reports it)
  all behave as this adapter reads them. The account stream connects, authenticates and pushes
  order updates for a place and a cancel.
* `PATCH` of an order in status `accepted` (what every order is after hours) answers 422, code
  `42210000`, "cannot replace order in accepted status": the adapter offers an edit only for
  `new` and `partially_filled`. A replace of a working order has **not** been run (the market was
  closed).
* **A sale only closes.** `position_intent: "sell_to_close"` on a sale with no position answers 422,
  code `42210000`, "position intent mismatch, inferred: sell_to_open, specified: sell_to_close":
  Alpaca enforces it, so every sale is sent with it and a position closed elsewhere cannot turn a
  confirmed sale into a short. A sale without the field, on an account that holds an open buy of the
  same stock, was refused 403 `40310000` "cannot open a short sell while a long buy order is open".
  A sale that *does* close a position was not run (the account holds none).

Nothing else is verified.

## What is implemented

| Operation | Endpoint | Notes |
| --- | --- | --- |
| Account | `GET /v2/account` | Id (the account's id), `status`, `currency`, `cash`, `buying_power`, `trading_blocked`, `account_blocked`, `trade_suspended_by_user`. |
| Balances | `GET /v2/account`, `GET /v2/positions` | Cash in USD (`cash`, not `buying_power`) and every **long** position: `qty_available` available, the rest held by open orders. A short position is not shown. |
| Markets | `GET /v2/assets?status=active&asset_class=us_equity`, `GET /v2/assets/{symbol}` | Tick one cent, step one share (or a nine-decimal fraction for a `fractionable` stock), minimum one dollar for an amount. A stock that is not `tradable`, or not `active`, is listed and says why it cannot be traded. |
| Quote | `GET /v2/stocks/{symbol}/snapshot?feed=iex` | Best bid and ask and last trade, from the free IEX feed, stamped by Alpaca. The consolidated feed needs a paid plan and is not used. |
| Fee schedule | none | Stock trades are commission-free: 0 and 0. Small regulatory fees on a sale are billed later as account activities and are not in any figure here; the preview says so. |
| Preview | estimates | Alpaca has **no test order and no preview**. Figures are worked out from the quote and checked against `buying_power` and the shares available; they are estimates. |
| Place | `POST /v2/orders` | Sent once. Market, limit, stop-limit. |
| Cancel | `DELETE /v2/orders/{id}` | One request per order. 204 means *requested*. |
| Change | `PATCH /v2/orders/{id}` | Atomic replace; see below. |
| Read | `GET /v2/orders`, `GET /v2/orders/{id}`, `GET /v2/orders:by_client_order_id`, `GET /v2/account/activities/FILL` | See "Orders". |
| Account stream | `trade_updates` | See "The account stream". |

## Orders

* An order's id is Alpaca's own UUID. Anything that is not one is never put in a request path.
* **Tickers.** A chart's symbol is read only when it is a plain ticker (`AAPL`, `aapl`, `BRK.B`).
  A crypto pair, `BRK-B` and anything else is not recognised: it may be another asset.
* **Time in force.** `Day` (new to the model: it is Alpaca's default and the only one a fractional
  order may have), `GTC`, `IOC` and `FOK` for limits; `Day` and `GTC` for stop-limits. A **market
  order always lasts the day.** Good-till-date and the on-open and on-close auctions are not offered.
* **Fractional shares.** A `fractionable` stock takes parts of a share, in **day orders only**:
  a part of a share with another time in force is refused before anything is sent. An order sized in
  dollars (`notional`, market buys only) is offered for those stocks.
* **Stops.** Alpaca triggers a buy stop when the price rises to it and a sell stop when it falls to
  it, and has no other. A stop-limit whose direction is the other way (a take-profit) is refused
  before sending. Stop-market orders are not placed, and are shown, but never edited, when they
  exist.
* **Client ids.** `client_order_id` is 1 to 128 printable characters; the crate's 36-character UUID
  is passed as it is. An id that is longer or has spaces is refused before sending.
* **Change is an atomic replace.** `PATCH` takes the new quantity, price and stop price and answers
  with a **new order under a new id**, the old one ending as `replaced`. `EditOutcome::ReplacedAtomically`
  carries the new id, and the old order is shown as cancelled with the reason `REPLACED_REASON`,
  which raises no "cancelled" notice (the model's reducer ignores a replacement). Every figure of the
  order is sent, so the new order is exactly what was reviewed. Only **limit and stop-limit orders for
  whole shares**, in the open state, are changed: Alpaca's own note is that only whole shares can be
  patched. Other orders are cancelled and placed again.
* **History** is `GET /v2/orders?status=all|closed&direction=desc&limit=`; the cursor is the id of
  the last order read (`before_order_id`). **Fills** are the `FILL` account activities with
  `page_token` paging, sorted newest first by the time of the trade. An order lists no fee.
* Open orders are read in pages of up to 500; more than five pages is reported as an error rather
  than a list that quietly leaves orders out.

## Outcomes that matter

Alpaca answers an error with an HTTP status and `{"code": 40410000, "message": "..."}`.

* A write is sent once. A lost reply, a 5xx, an unreadable 200, a conflict and **a client id that is
  already used** are `OutcomeUnknown`: the runtime then looks the order up by its client id with
  `/v2/orders:by_client_order_id`. A 400 or 422 and a 403 that gives a reason are rejections.
* A 401, or a 403 whose message is `forbidden`, is an authentication error.
* **Absent orders.** Only Alpaca's `40410000` on a request about one order says it is not there; a
  404 without it (a gateway, a proxy) leaves the order unconfirmed, so a placed order is never
  settled as "not placed" by a bare 404 and sent twice. On a **new** order the same code says the
  asset is unknown, which is a refusal.
* A cancel is a **request**: `Requested` means Alpaca said it would cancel (204). A refusal
  (`422`) is answered by reading the order: filled, already ended, being replaced, or refused.
* Requests are spaced 350 ms apart. Alpaca's limit is 200 requests a minute per key; the gap keeps
  a normal sync (and the price reads) far below it.
* The account is not traded in when it is `account_blocked`, `trading_blocked`,
  `trade_suspended_by_user`, not `ACTIVE`, or held in a currency other than USD: the session says it
  cannot trade, says why, and nothing is sent.

## The account stream

* One connection: `{"action": "auth", "key": ..., "secret": ...}`, then
  `{"action": "listen", "data": {"streams": ["trade_updates"]}}`. `Connected` is reported only
  after Alpaca answered both (`authorized`, then `listening`). A refusal at either step is a failed
  connection.
* Alpaca sends **no snapshot** on subscribing; the runtime re-reads the orders on every connect.
  An update's `order` is the same object REST lists, and the order's own `status` is what is read,
  not the event's name. An update may arrive twice; the book ignores a repeat.
* **Liveness.** An account that is not trading sends nothing for days, so silence is not a sign of
  death. After half the silence limit with nothing heard the adapter sends a WebSocket ping and a
  connection that answers neither it nor anything else within the limit is replaced.
* **One connection.** The adapter opens one. Whether Alpaca refuses or replaces a second
  connection of the same key (another running copy of the app) is not known; either way the loser
  reconnects with a backoff and the orders are re-read each time.

## Limits, on purpose

* **US stocks and ETFs only.** Crypto, options and OTC assets are not listed, and an order for anything that is not a listed stock or ETF (a crypto pair, a ticker Alpaca does not list as a stock) is refused before it is sent, whoever calls `place`.
* **Long only.** A sale is checked against the shares available in the preview, and is sent as `position_intent: sell_to_close`, which Alpaca refuses if it would open a short. Making a sale larger is checked against the free shares too. A change of a sale (even of its price alone) is allowed only when Alpaca says the order is `sell_to_close`: a replacement keeps the order's intent, so a `sell_to_open` order placed elsewhere would still open a short when repriced. The intent is read from the order at the time of the preview and of the change (a paper account states it on every stock order, 2026-12-16).
* **No extended-hours orders**, no brackets or OCO/OTO, no trailing stops, no good-till-date.
* **Prices below one dollar** are quoted by Alpaca in finer steps than a cent. The market's rules
  carry one tick, so a limit price on such a stock is held to a cent.
* **No test order.** A preview is an estimate (and says so).
* **No funds movement.** The Trading API has endpoints for transfers; this crate calls none of them
  and the session reports `can_transfer = false`.
* **Keys cannot be restricted.** Alpaca's keys all read and trade. The setup text says so.

## Inferred, not verified

* **Every authenticated response shape.** The fields of an order, an account, a position, an asset,
  a `FILL` activity and a snapshot are read from the OpenAPI specification; none was seen with a
  real key. A field that is missing or null is read as absent, and one row that cannot be read is
  skipped, not an error.
* **`accepted` and `pending_new`.** That a new order is first reported as `accepted` or
  `pending_new` and is treated as pending, and that `held`, `pending_review` and
  `accepted_for_bidding` are too.
* **Error codes.** `40110000` and `40410000`, and which status Alpaca gives for a refused order
  (assumed 403 with a reason for buying power and shares, 422 for a bad figure), a reused
  `client_order_id` (assumed 422 and a message that names it; any rejection that does is treated as
  unknown anyway), and a cancel of a finished order (assumed 422).
* **`403 forbidden`.** That a key Alpaca cannot verify can come back as 403 and the word
  `forbidden`; it is treated as an authentication error.
* **`PATCH` details.** That the reply is the new order, that the new order has no client id of its
  own unless one is sent (the adapter sends none and the runtime finds the replacement by the id in
  the reply), and that a replace of a partly filled order carries the remaining quantity.
* **Stream details.** The first frame after `listen`, the shape of an update for each event, and
  that the server does not answer WebSocket pings (the adapter then relies on any data to show
  life, and would reconnect every silence limit on a quiet account: watch for it).
* **The data host.** That the IEX feed is open to every account and that `latestQuote` and
  `latestTrade` are always present for a listed stock.
* **Minimum order.** That one dollar is the smallest amount for a dollar-sized order, and that the
  quote's `0.01` tick holds above a dollar.
* **`day` for the first fill of a market order** outside market hours: the order waits for the next
  session.

## What could not be tested live

All of it that needs a key. In particular untested: every authenticated read, the account
object of a real key, every order endpoint, the stream's authorization and subscription frames, the
shape of every update, a partial fill, a replace, a rate limit, a reused `client_order_id`, a
fractional order, a paper key used on the live host (and the reverse), and the data host with a
free key. A first live run should be with a **paper** key: read the account, place a day limit far
from the market in `alpaca-paper`, change it, cancel it, with the stream open; then the same with
a live key and one share.

## Open questions

* What does Alpaca answer to a reused `client_order_id`: a refusal, or the existing order?
* Does the trade stream answer WebSocket pings, and how long may a connection stay idle?
* Is a second stream connection refused, or does it replace the first?
