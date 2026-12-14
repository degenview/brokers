# Kraken spot adapter

Spot trading on **Kraken** (`https://api.kraken.com`) through the Spot REST API and the Spot
WebSocket API v2 (`wss://ws-auth.kraken.com/v2`, authenticated channel `executions`). Not Kraken
Futures (other hosts, other signing), not margin, Earn / staking, tokenized stocks and ETFs
("xStocks"), or funding. Sources: Kraken's REST authentication guide (signature algorithm and its
published test vector), the Spot REST OpenAPI document and the WebSocket v2 documentation. Kraken
moves these pages; re-check before relying on a detail.

**Experimental.** The descriptor says `experimental = true`, and the application shows the badge,
until a read-only key has been run through the first live run described under "What could not be
tested live". Then the flag goes.

**Nothing that needs an API key was run against the live service.** The fake exchange in
`src/kraken/fake.rs` is *constructed, not observed*: it is written from the documentation and
answers the way the documentation says Kraken does. Everything under "Inferred" is untested against
Kraken, and the conformance suite passing proves that this adapter and that fake agree, not that
either agrees with Kraken. Only keyless calls were sent to the real service (2026-12-14, listed
under "Verified").

## Verified

Keyless calls were checked against the live service, and two things against what Kraken
published:

* **Keyless live checks (2026-12-14).**
  * `GET /0/public/AssetPairs` (1438 pairs): every entry decodes, 1421 are offered as markets, the
    rest are other classes or venues. `XXBTZUSD` reads as `BTC/USD` with a 0.1 tick and `XDGUSD` as
    `DOGE/USD`. `fees` is an empty list there, so fees cannot come from this call.
  * `GET /0/public/Time` answers whole seconds; `GET /0/public/Ticker` and the public v2 `ticker`
    channel answer with the field names the adapter assumes, numbers as JSON floats.
  * A private call with a made-up key answers `{"error":["EAPI:Invalid key"]}` with HTTP 200, for a
    form body and for a JSON body alike, so the answer to a bad key does not depend on the body
    encoding. (Whether a *valid* key is accepted with a form body is still unverified.)
  * `Broker::connect` with a made-up key and secret against the real service returns an
    authentication error that contains neither.
  * `wss://ws-auth.kraken.com/v2` sends a `status` message first (with `upcoming_maintenance`
    windows), then answers a subscription with an invalid token with
    `{"channel":"executions","error":"ESession:Invalid session","method":"subscribe","status":"error","success":false}`;
    the stream ends that connection and the next one gets a new token. Both messages are tests.
  * On the public v2 socket the heartbeat arrived every second, starting about half a second after
    the first subscription was acknowledged.
* **Every error string on Kraken's error page** (about forty, listed in `api.rs`'s test) is
  classified; the page names only `EService:Deadline elapsed` as an error after which the order may
  have been placed, and the adapter treats every service fault, internal error and unknown string
  on a write the same way (`OutcomeUnknown`).
* **Signatures against a second implementation.** Five more signatures made with Python's standard
  `hmac`, `hashlib` and `base64` (percent-encoded values, a pair with `/`, a UUID, a 17-digit
  nonce) match `signer.rs`. The Python was first checked against Kraken's documented example.
* **The documented order sequence.** The three messages of the `executions` page for one order
  (`pending_new`, `new`, `trade`) are followed to the right state, including a trade that says
  `partially_filled` with the whole quantity filled. They were rebuilt from the page's field
  lists, not downloaded as JSON.
* **Real captured answers from other clients (2015 to 2026).** About fifty answers recorded
  from the live service by open-source projects (REST: `OpenOrders`, `ClosedOrders`, `QueryOrders`,
  `QueryTrades`, `TradesHistory`, `BalanceEx`, `AddOrder` and its errors, for market, limit,
  stop, take-profit and trailing orders; WebSocket `executions`: limit, market, quote-sized market,
  amended, cancelled, partially filled and triggered stop orders, and a snapshot) were read through
  this adapter's readers once, and every one decoded. They are not in this repository (their
  licences are not ours to assume); the shapes they showed are written out by hand in
  `published_examples_tests.rs` and `stream.rs`. They found one fault, now fixed: a market buy
  sized in the quote asset (`cash_order_qty`, no `order_qty`) made every one of its frames a
  "missed message", so each re-read everything. They also showed, and the adapter handles:
  `reason` and `refid` as `null`, `userref` `null` when `cl_ord_id` is set, `aclass: "forex"` in
  `descr` and trades, no `time_in_force` on market orders, `price` as the trigger and `price2` as
  the limit of a stop-limit, trailing-stop prices written as percentages, a trade reported
  `partially_filled` with everything filled and then `filled`, a `filled` frame with no trade
  before it, an `amended` frame with only the new quantity, a stop that `triggers` before it is
  `new` again, and earning and tokenized balances (`USDT.M`, `AMBRx.T`). What they did **not**
  contain: `GetApiKeyInfo`, `AmendOrder`, current `TradeVolume`, the `status` and `heartbeat`
  channels, a WebSocket frame with a `cl_ord_id`, or any error other than `EOrder:Insufficient
  funds` and `EAPI:Invalid key`.
* **Kraken's own examples.** `published_examples_tests.rs` reads the example answer of every private
  endpoint the adapter uses (key info, extended balance, open, closed and queried orders, trades,
  fee volume, token, new order) from `testdata/published_examples.json`, copied from the OpenAPI
  document. These are documentation examples, not captures; they showed that amounts may arrive as
  JSON numbers where the schema says text (both are read) and that a margin order
  (`"leverage": "5:1"`) comes back in `OpenOrders` like any other.
* **The signature.** `signer.rs` reproduces the example in Kraken's authentication guide
  (private key `kQH5HW/...Xg==`, nonce `1616492376594`, the `AddOrder` form body, expected
  `API-Sign` `4/dpxb3i...LUQ==`) byte for byte. It is a test.
* **The names of the fields** this adapter reads and writes (`BalanceEx`, `AddOrder`, `AmendOrder`,
  `CancelOrder`, `OpenOrders`, `ClosedOrders`, `QueryOrders`, `TradesHistory`, `QueryTrades`,
  `GetApiKeyInfo`, `GetWebSocketsToken`, `TradeVolume`, `AssetPairs`, `Ticker`, `Time`, and the
  `executions` channel), taken from the OpenAPI document and the WebSocket documentation.

Nothing else is verified: no request with a real key was sent to Kraken.

## Authentication

* An **API key and a private key**, created under Settings, API. The private key is base64 and is
  shown once. The adapter refuses a private key that is not base64 before sending anything, and the
  error does not repeat it.
* Every private request is a `POST` with `Content-Type: application/x-www-form-urlencoded`, an
  `API-Key` header, and `API-Sign: base64(HMAC-SHA512(base64decode(private key), path ||
  SHA256(nonce || body)))`. The body starts `nonce=<n>&` and nothing is sent in the address.
  The shared HTTP client signs the exact text it sends (`RequestSigner::sign_form`), so the two
  cannot differ.
* **Nonces** must grow for the key. The signer takes the larger of Kraken's clock in milliseconds
  and the last nonce plus one, and `Api` sends private requests one at a time, so the order they
  are numbered in is the order they arrive in. The clock offset is measured once at connect from
  `/0/public/Time` and not refreshed. A key used by another program with larger nonces is refused
  with `EAPI:Invalid nonce`; the error says to give this program a key of its own.
* Permissions come from `GetApiKeyInfo`. **Reading** needs Query Funds, Query open orders & trades
  and Query closed orders & trades (the error names the boxes to tick that are missing).
  **Trading** needs Create & modify orders and WebSocket interface (`create-ws-token`): without the
  second the adapter cannot follow an order live and does not offer to trade with the key.
  `withdraw-funds` or `earn-funds` is reported as *can transfer*; the setup steps tell the user to
  leave them off.
* The account id is the key's `iban` (Kraken's account number). A key whose info has none is
  refused: orders and balances of an unnamed account cannot be told apart from another's.
* Never written to an error, a log, a snapshot or a `Debug` print: the API key, the private key,
  the signature, a nonce-bearing body and the WebSocket token. `leak_tests.rs` makes servers echo
  every request back, at every status and in Kraken's own envelope, and checks all of it.

## What is implemented

| Operation | Endpoint | Notes |
| --- | --- | --- |
| Account, balances | `POST /0/private/BalanceEx` | Common asset names (`XXBT` is `BTC`). Available = balance + credit - credit used - held for trades, never below 0. Earning, staked, opt-in rewards and other dotted variants (`XBT.F`, `.S`, `.M`, `.B`, `.T`) are not spendable and are left out. |
| Markets | `GET /0/public/AssetPairs` | Price increment is the larger of `tick_size` and 10^-`pair_decimals`; size increment 10^-`lot_decimals`; minimum size `ordermin`; minimum value `costmin`. A market with a rule missing is **not offered**. Only the pairs in the base asset class and the international venue. |
| Quote | `GET /0/public/Ticker` | Best bid and ask and last price, stamped with the time of the request. |
| Fee schedule | `POST /0/private/TradeVolume` | Maker and taker rates of the BTC/USD pair, as fractions (Kraken gives percentages). Cached ten minutes. |
| Preview | `AddOrder` with `validate=true` + estimates | Kraken has no preview; validation checks the order and places nothing. Fees and totals are **estimated** from the book and the schedule. |
| Place | `POST /0/private/AddOrder` | Sent once, with `cl_ord_id` set to our id. |
| Cancel | `POST /0/private/CancelOrder` | One request per order; stops at the first authentication or permission failure. |
| Change | `POST /0/private/AmendOrder` | Limit orders only; see below. |
| Read | `OpenOrders`, `ClosedOrders`, `QueryOrders`, `TradesHistory`, `QueryTrades` | See "Orders". |
| Find by client id | `OpenOrders` then `ClosedOrders`, both filtered by `cl_ord_id` | Answers "none" only if both lists were read. |
| Account stream | WebSocket v2, `executions` | `snap_orders: true`, `snap_trades: false`. |

Order types: market (base amount), limit GTC / IOC / FOK, post-only limit, stop-limit
(`stop-loss-limit` or `take-profit-limit`, chosen from side and direction; `price` is the trigger,
`price2` the limit). A limit-only market is offered limit orders only; a post-only market is not
offered market orders.

## Orders

* The order id is Kraken's `txid` (`O…-…-…`). It is unique across markets, so unlike Binance no
  market has to travel with it. An id that cannot be a txid is never sent.
* `cl_ord_id` is checked **before** sending: a UUID (32 hex digits, or 36 with dashes) or up to 18
  letters, digits, `-` and `_`. Anything else is `Invalid` and nothing is sent. Kraken may write a
  UUID back without dashes or in capitals; ids are compared in a normal form, and orders are
  reported with the id in the dashed form this crate writes.
* History is `ClosedOrders`, paged with a cursor made of Kraken's own and a count to skip, so a page
  boundary inside orders with the same close time neither repeats nor loses an order. Fills are
  `TradesHistory` (with a cursor, at most 100 a page, market filter by Kraken's name). The fills of
  one order are read from the order's own list of trades (`QueryOrders` with `trades=true`, then
  `QueryTrades`, twenty at a time).
* A fee in the quote asset is exact. A fee in the base asset is converted at the trade's price.

## Outcomes that matter

Kraken answers most errors with **HTTP 200** and `{"error": [...], "result": ...}`. `Api` reads the
`error` list (ignoring `W…` warnings) before anything else, and what a string means depends on what
was being done (`Intent::Read`, `Validate`, `Write`):

* A write is sent once. A lost reply, a 5xx, an unreadable 200, a service fault
  (`EService:Unavailable`, `Busy`, `Deadline elapsed`), an internal error, and **any string this
  adapter does not know**, are `OutcomeUnknown`: the runtime then looks the order up by its client
  id. Only a named refusal (`EOrder:…`, `EGeneral:Invalid arguments`, `ETrade:…`, `EQuery:…`,
  `EService:Market in …` modes, and `EAPI:Invalid nonce`, which is refused before the request is
  processed) is a rejection of a write.
* A rejection that mentions the client id (`cl_ord_id`, duplicate, already exists) is also
  `OutcomeUnknown`: the earlier order may be this one.
* `EAPI:Invalid key` / `Invalid signature` and `EAuth:*` are authentication errors;
  `EGeneral:Permission denied` and `EAccount:Invalid permissions` are permission errors that name
  the box to tick.
* `EAPI:Rate limit exceeded`, `EService:Throttled:<timestamp>` and the lockout that follows
  too many calls (about 20 minutes) are rate limits, with the wait computed from Kraken's clock
  where it gave one. A rate-limited order is not retried.
* `EOrder:Unknown order` after a cancel is answered by reading the order: already filled, not
  found, or rejected with its state.
* A cancel is a **request**: `Requested` means Kraken said it would cancel; the order is gone when
  the stream or a read says so.
* The adapter spaces requests one second apart (see "Open questions").

## Limits, on purpose

* **Conditional orders are shown without a price they cannot be edited at.** A stop-loss or
  take-profit order (no limit) and a trailing stop are listed as an "other" order of their market
  with the size and status, and no price: their trigger is relative or not what a ticket edits.
  They can be cancelled. A stop-loss-limit or take-profit-limit shows its trigger and its limit.
* **A fill that arrives only as `filled` has no fee from the stream.** Kraken sometimes sends
  `filled` without a `trade` before it, and that frame carries only the USD equivalent of the fee,
  which is not the fee in the quote asset. The order shows the fee Kraken last gave in full and is
  corrected by the next read of the order.
* **A margin order on the account is listed like a spot order.** The adapter trades spot only and
  never places a margin order, but `OpenOrders` also returns orders placed elsewhere with leverage
  (`descr.leverage` such as `5:1`). They are shown as ordinary open orders of their market, because
  hiding an order that holds funds would be worse, and cancelling one works. Nothing marks them as
  margin. A key used only for spot trading never meets one.
* **Changing an order is `AmendOrder`, limit orders only.** It keeps the order's id and queue
  position where Kraken does. Only what changed is sent (`limit_price`, `order_qty`), and
  `post_only` is sent again for an order that is post-only. A stop-limit is not changed: Kraken's
  amend of trigger prices was not read closely enough to trust, so `preview_edit` and `amend` say to
  cancel and place again. A cancel-then-place is **never** presented as an edit, and an amend that
  fails is never followed by one.
* **A new size is the order's total size**, which Kraken may read as the new total or as the new
  remaining amount: see "Inferred". A new size below what has already filled is a problem in the
  preview, because Kraken would end the order.
* **No good-til-date.** Kraken's expiry is in whole seconds and relative or absolute forms differ;
  it is refused before anything is sent.
* **No order sized in the quote asset** (`oflags=viqc` exists, but a market buy by value is not
  offered). `quote_sized_market` is false and a request for one is `Unsupported`.
* **No sequence-gap detection on the stream.** The `executions` messages carry a `sequence`, but how
  it behaves across channels, reconnects and snapshots is undocumented, and a false gap forces a
  re-read for nothing. A missed event is caught by the runtime's re-read on every connect and by its
  periodic poll.
* **No margin, futures, Earn / staking, tokenized stocks, funding, deposits, withdrawals or
  transfers.** The crate never calls an endpoint that moves funds.
* No `snap_trades`: fills come from REST. The stream carries only what is needed to follow orders.

## The account stream

* For each connection the adapter asks for a **fresh WebSocket token** (`GetWebSocketsToken`), opens
  `wss://ws-auth.kraken.com/v2`, sends `subscribe` for `executions` with the token, and reports
  `Connected` only after Kraken answers `success: true`. A refusal is a failed connection, not a
  connected one. The token is added to the scrubber for that session.
* Executions are **partial updates**: a `trade` carries the fill and the order's running totals but
  not its price or size; a `new` carries almost nothing. `ExecutionBook` keeps what is known per
  order and merges each message into it. Fills and totals only grow, and a finished order stays
  finished, so a late event cannot undo a later one. An order not known completely (market, side,
  type, size, status, and the limit price for a limit or both prices for a stop-limit) is **not
  reported**; instead the stream reports a `Gap` and the runtime re-reads. Nothing is invented.
* WebSocket v2 sends amounts as **JSON numbers**, not strings. Parsed as floats they would lose
  digits, so the raw text goes through `quote_numbers` first, which quotes number literals outside
  strings; amounts are then read as exact decimals. See "Inferred" for the residual risk.
* Fees of a trade are collected per order and de-duplicated by `exec_id`, so a repeated event does
  not count a fee twice.
* The silence limit is the shared `max_silence`. Kraken documents a `heartbeat` about once a second
  on a subscription, but no client or capture shows one on the private `executions` channel, and a
  live `ws-auth` connection that had only connected sent none in forty seconds (2026-12-14). So the
  adapter does not rely on it: after half the limit of quiet it sends Kraken's own
  `{"method":"ping"}`, which `ws-auth` answers with `{"method":"pong"}` (seen live, as is the answer
  to a WebSocket ping frame), and any frame counts as proof of life. A connection that is quiet
  longer than the limit despite that is dropped and replaced.
* Without the WebSocket permission `open_stream` is a permission error; the runtime then polls
  every minute and the key does not trade.

## Inferred, not verified

* **Form versus JSON body.** The OpenAPI document lists JSON request bodies; the authentication
  guide's example and this adapter use `application/x-www-form-urlencoded`. The signature is over the
  body either way, so only the format differs. If Kraken refuses forms on a given endpoint, every
  private call fails with an `EGeneral` error at connect, which is loud rather than silent.
* **`cl_ord_id` behaviour.** That it is echoed in `OpenOrders`, `ClosedOrders`, `QueryOrders` and the
  WebSocket events; that those endpoints accept it as a filter; what Kraken answers to a reused id
  (the fake's text is made up); and that an echoed UUID may lose its dashes.
* **WebSocket shapes.** That the snapshot lists open orders with their full details; that
  `new` / `trade` / `filled` / `canceled` updates are partial as described; the field names
  `cum_qty`, `cum_cost`, `avg_price`, `last_qty`, `last_price`, `exec_id`, `fees`, `liquidity_ind`,
  `triggers.price` and `triggers.status`; which status strings exist; and that a missing field
  means "unchanged" and not "zero".
* **Numbers on the wire.** That every amount arrives as a JSON number that `quote_numbers` can turn
  into an exact decimal. If Kraken writes a number in exponent form with many digits the digits are
  Kraken's, not ours, but nothing has been seen. A string amount is read the same way.
* **Heartbeat.** Whether a subscribed `executions` connection receives `heartbeat` messages at all
  (the adapter no longer needs them), and how long Kraken waits before closing a connection that
  sends nothing (forty seconds with no subscription was tolerated).
* **Fee asset.** That `fees[].asset` is a currency code that can be told from the base or quote
  asset by its common name, and that a base-asset fee is in the base asset's own units.
* **`AmendOrder` `order_qty`.** Sent as the new total of the order. If Kraken reads it as the
  amount still to fill, an order that has partly filled changes to the wrong size. The preview
  flags a size below the filled amount, but cannot catch a size above it that is misread.
* **`TradeVolume`.** That the pair key in the answer is Kraken's own name for BTC/USD (`XXBTZUSD`)
  or its alternative (`XBTUSD`), and that `fee` and `maker_fee` are percentages.
* **Held funds.** That `hold_trade` in `BalanceEx` is what open orders reserve, so that subtracting it
  gives what can be spent.
* **Rate-limit gap.** One second between requests is chosen from the counter Kraken documents (15
  points for a Starter key and 20 for the others, 1 point a call and 2 for ledger and trade
  history, draining 0.33, 0.5 and 1 a second; `AddOrder` and `CancelOrder` use the trading-engine
  limiter instead). A sync is about five calls and costs about four points, so a burst is far
  below the maximum, and a sync a minute drains well within a Starter key's 0.33 a second. What
  this does not prevent is a loop of syncs (a stream that keeps dropping): back to back they cost
  about 0.7 points a second, more than a Starter key drains, so after about forty seconds Kraken
  would answer `EAPI:Rate limit exceeded`, which is read as a rate limit (the runtime waits) and
  not as a failure. There is no counter model in the adapter.
* **Rejection before processing.** That `EAPI:Invalid nonce` means the order was not looked at. If
  Kraken can also answer it for an order it did process, that order would be reported as rejected.
* **Unsupported listings.** That a pair with `aclass_base` other than currency, or a venue other
  than international, is not tradable by this key type and is correctly hidden.
* **Legacy names.** That an asset or pair written with Kraken's legacy `X` / `Z` prefixes always has
  a common name by stripping them and renaming `XBT` to `BTC` and `XDG` to `DOGE`. A name that does
  not fit is reported as unrecognised and never guessed.
* **Restrictions by state.** Kraken limits some products by US state or country; how that is
  reported on an order or a market is unknown, and any such refusal arrives as an `EOrder:` or
  `EGeneral:` string.

## What could not be tested live

All of it. No account was used; no request left this computer. In particular untested: the form
body at every endpoint, the clock offset against Kraken's real clock, the token and subscription
exchange, the shape of every order event, the partial-fill sequence, a rate limit or lockout, a
reused `cl_ord_id`, an amend of a partly filled order, history paging across a close time shared by
two orders, a stop-limit order, a base-asset fee, a key with a missing permission, and a key with an
IP restriction used from another address. A first live run should be with a key that can read only,
then a small post-only limit far from the market, then its amend and cancel, with the stream open.

## Open questions

* How long does a WebSocket token last, and does an open connection outlive it? The adapter asks
  for a new token for every connection and never reuses one.
* How long may an authenticated connection be silent before Kraken closes it, and is the
  `heartbeat` sent on the `executions` channel at all?
* The counter's cost per endpoint is documented only as a rule (ledger and trade history 2, the
  rest 1); `ClosedOrders` is not named, and the one-second gap treats it as costing 2. How long a
  rate-limited key must wait is documented as "a few seconds, or longer if calls continue".
* What does Kraken answer to a reused `cl_ord_id`: a refusal, a new order after the first is
  finished, or the existing order? The adapter looks first in every case.
* Which US states and countries may use which markets, and how is a restriction reported?
* JSON or form body for private calls: does it matter for any endpoint?
* Does `AmendOrder` accept `order_qty` as a total, and is the order's queue position kept?
* Does `ClosedOrders` with a `cl_ord_id` filter search all time or the most recent page only?

## Compared with other clients (2026-12-14)

The requests this adapter sends were compared with what ccxt, Kraken's own CLI and Rust SDK,
python-kraken-sdk, nautilus_trader, Kraken.Net, hummingbot and XChange send (read from their source
and issues, not run). Agreements: form-encoded bodies signed as sent; the nonce re-made on every
retry; `AddOrder` sent once and verified by `cl_ord_id` after an unknown outcome; plain decimal
strings cut to `lot_decimals` and `pair_decimals`; `start` and `end` in whole seconds; `txid` for
amend and cancel; a fresh WebSocket token per connection and `snap_orders: true` on every
(re)subscribe; fills de-duplicated on `exec_id`; amounts read as exact decimals.

Differences, none changed:

* **Nonce scale.** This adapter uses milliseconds, kept strictly increasing. Others use nanoseconds
  (kraken-cli), 1e8 per second (python-kraken-sdk) or ticks (Kraken.Net). Kraken refuses a nonce
  below the largest the key has seen, so a key that another program has used with a larger scale
  fails here with `EAPI:Invalid nonce`; the adapter says to give DegenView a key of its own.
* **`trading_agreement=agree`.** Only Kraken.Net sends it (added for a German account in 2022). Not
  sent here; an account that needs it would see a refusal at the first order.
* **Pair spelling.** The alternate name (`XBTUSD`), as hummingbot does; ccxt sends the internal id
  and Kraken.Net the `wsname`. Kraken accepts all three.
* **`sequence`.** Only Kraken's own Rust SDK checks it, and does not recover itself. Here a missed
  message shows as an order the stream was not told the whole of, which makes the runtime re-read.
* **Not done by any client or here:** refreshing the WebSocket token during a connection.

