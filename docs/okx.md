# OKX spot adapter

Spot trading on **OKX** (`https://www.okx.com`, REST under `/api/v5`) and the private WebSocket
(`wss://ws.okx.com/ws/v5/private`, channel `orders`). Not margin, futures, swaps, options, Earn,
copy trading or funding. Sources: OKX's API guide (signing, rate limits, error codes) and the v5 API
reference. OKX moves these pages; re-check before relying on a detail.

**Experimental.** The descriptor says `experimental = true`, and the application shows the badge,
until a read-only key has been run through the first live run described under "What could not be
tested live". Then the flag goes.

**Nothing that needs an API key was run against the live service.** The fake exchange in
`src/okx/fake.rs` is *constructed, not observed*: it is written from the documentation and answers
the way the documentation says OKX does. Everything under "Inferred" is untested against OKX, and
the conformance suite passing proves that this adapter and that fake agree, not that either agrees
with OKX. Only keyless calls were sent to the real service (2026-12-14, listed under "Verified").

## Regions

OKX runs separate services with separate accounts and keys. The credential has a `region` field
(`global`, `us`, `eea`; absent means `global`, so a key saved before the field existed still
works), and the adapter talks to that entity's hosts:

| Region | Sign-in | REST | Account stream |
| --- | --- | --- | --- |
| `global` | `okx.com` | `https://www.okx.com` | `wss://ws.okx.com/ws/v5/private` |
| `us` (US and Australia) | `app.okx.com` | `https://us.okx.com` | `wss://wsus.okx.com/ws/v5/private` |
| `eea` | `my.okx.com` | `https://eea.okx.com` | `wss://wseea.okx.com/ws/v5/private` |

The hosts are those of OKX's own documentation for each entity (read 2026-12-15, the global, US
and EEA pages of `docs-v5`). Signing and headers are the same for all three; the documentation
states no difference. A value this version does not know is refused (`ErrorKind::Invalid`), never
treated as global. A key the host does not know is reported with a hint to check the region (code
`50119` and its relatives); the region is not a secret and is not scrubbed from messages. Not
supported: a Turkish entity (the documentation names none), and demo-trading keys (a header
`x-simulated-trading: 1`; a demo key is refused by the live host).

**Cross-checked (2026-12-15).** Five other clients use the same hosts, with the stream at the
default port (443): ccxt (`okx`, `okxus` for the US, `myokx` for the EEA; one signing routine for
all three), Nautilus Trader's OKX adapter (which documents that a key used on another region's
host answers "API key doesn't exist"), OKX.Net, `okx-api` and passivbot. Keyless calls to each
host: `GET /api/v5/public/time` and `public/instruments` answer 200 with the same shape; an
unknown key on `account/config` answers HTTP 401 with `50119` on all three; an unknown key in the
stream's login answers `60032` on all three. Both codes are in the adapter's "check the region"
refusal.

**Not tested:** any real key on the US or EEA host. That signing is the same comes from the
documentation and from ccxt's code; `account/config` fields such as `acctLv` may differ on those
entities (ccxt lists only spot for the US), and a first run there should be read-only.

## Verified

Keyless calls against the live service (2026-12-14):

* `GET /api/v5/public/instruments?instType=SPOT` (1249 markets, all `live`): every row decodes;
  1249 are offered. Real rows (`BTC-USDT`, `PEPE-USDT`, `BABYDOGE-USDT`, `AEON-USDT`, `BTC-PLN`,
  `ETH-EUR`, and one more) are in `testdata/public_instruments.json` and read as the rules they
  state: `PEPE-USDT` has a whole-coin step, a 100 000 minimum and a ten-decimal tick;
  `BABYDOGE-USDT` a minimum of a billion coins.
* `GET /api/v5/market/ticker` answers the field names the adapter reads (`bidPx`, `askPx`, `last`,
  `ts` in milliseconds).
* `GET /api/v5/public/time` answers `ts` in milliseconds; a signed request more than 30 seconds
  from OKX's clock is refused (measured with a fake key: the key is checked first, so this was
  seen only as `50119` and not as a timestamp error).
* A private call with a made-up key answers `{"code":"50119","msg":"API key doesn't exist"}` with
  HTTP 401, on every host. `Broker::connect` with a made-up key returns an authentication error that
  contains neither the key, the secret nor the passphrase.
* **The signature** is an HMAC-SHA256 of `timestamp + METHOD + path-with-query + body`, base64.
  `signer.rs` agrees with a second implementation (Python `hmac`, `hashlib` and `base64`) on a GET
  with a query, a POST with a JSON body and the WebSocket login. The body is signed as the exact
  text sent: the shared HTTP client builds that text once and sends it.
* **Error codes** of OKX's error-code table are classified (`api.rs` tests): authentication,
  permission, rate limit, region, every `51xxx` order refusal that is named. A code the adapter does
  not know is a failure on a read and `OutcomeUnknown` on a write.
* **Names of the fields** of every endpoint used, from the v5 reference.

Nothing else is verified: no request with a real key was sent to OKX.

## Authentication

* An **API key, a secret key and a passphrase**, all created together under Profile, API. The
  passphrase is chosen by the user and cannot be recovered. Every private request carries
  `OK-ACCESS-KEY`, `OK-ACCESS-SIGN`, `OK-ACCESS-TIMESTAMP` (ISO-8601, milliseconds, UTC) and
  `OK-ACCESS-PASSPHRASE`. Public requests carry none of them.
* The clock offset is measured at connect from `/api/v5/public/time` and applied to every timestamp
  (REST) and every login (WebSocket, whole seconds).
* Permissions come from `GET /api/v5/account/config` (`perm`: `read_only`, `trade`, `withdraw`). A
  key can trade if `perm` contains `trade`. `withdraw` is reported as *can transfer*; the setup
  steps tell the user to leave it off. An empty `perm` is refused.
* The account id is the account's `uid`. A reply without one is refused.
* **Only account modes 1 (spot) and 2 (spot and futures) place orders**, with `tdMode: cash`. In
  modes 3 (multi-currency margin) and 4 (portfolio margin) a spot order can borrow, and OKX's own
  rules for its trade mode differ; the adapter reads the balances but does not trade, and says why.
* Never written to an error, a log, a snapshot or a `Debug` print: the key, the secret, the
  passphrase and the signature. A signature exists for one request only, so the shared HTTP client
  tells the scrubber each signature it sends (any signed header whose name contains "sign", in the
  forms it takes in JSON and in a query) before the request goes out, and the WebSocket login does
  the same. `leak_tests.rs` makes servers echo every request back, at every
  status and in OKX's own envelope, and checks all of it.

## What is implemented

| Operation | Endpoint | Notes |
| --- | --- | --- |
| Account | `GET /account/config` | Permissions, account mode, uid. |
| Balances | `GET /account/balance` | `availBal` available, `frozenBal` held. |
| Markets | `GET /public/instruments?instType=SPOT` | Tick `tickSz`, step `lotSz`, minimum `minSz`. A market with a rule missing, or that is not an ordinary one (pre-market, rebase), is **not offered**; one that is not `live` is listed and says why it cannot be traded. |
| Quote | `GET /market/ticker` | Best bid and ask, last. |
| Fee schedule | `GET /account/trade-fee` | Sign flipped: OKX states a commission as negative. A market's rates are those of its fee group (`groupId` on the instrument, matched in `feeGroup`); OKX's top-level `maker` and `taker` are deprecated and for USDT and USDⓈ pairs only, so they are used only when no group is listed and the market is one of those. A group that is not listed has no fee estimate. Cached ten minutes. |
| Preview | estimates | OKX has **no test order and no preview**. Figures are worked out from the book and the fee schedule, and are estimates. |
| Place | `POST /trade/order` | Sent once. Limit (GTC, IOC, FOK), post-only, market. |
| Cancel | `POST /trade/cancel-order` | One request per order. |
| Change | `POST /trade/amend-order` | Limit orders, in place; see below. |
| Read | `trade/order`, `orders-pending`, `orders-history`, `orders-history-archive`, `fills`, `fills-history` | See "Orders". |
| Account stream | private WebSocket, `orders` (SPOT) | See "The account stream". |

Stop-limit orders are **not offered**: OKX places conditional orders through a separate
algo-order interface with its own ids and states, which this adapter does not use.

## Orders

* An order's id here is `INSTID:ordId` (`BTC-USDT:312269865356374016`): OKX finds, cancels and
  amends an order by market and number, so the market travels with the id.
* **Client ids.** OKX accepts `clOrdId` of up to 32 letters and digits, with no dashes. The crate's
  36-character id goes out as its 32 hex digits and comes back written with dashes again. A client
  id that is not a UUID or 1 to 32 letters and digits is refused before anything is sent.
* **Market orders** are sized in the asset traded (`tgtCcy=base_ccy`), because OKX's default for a
  market buy is an amount of the quote asset. `banAmend=true` is sent with them.
* **Amend** is in place and **asynchronous**: the reply says the request was accepted, the order's
  own state (read or pushed) says whether it was applied. With the account stream up, the amend
  waits (up to 3 seconds) for the push that carries its `reqId` and `amendResult`, so a refusal
  OKX makes after accepting is reported as one; without the stream the order's next read shows
  how it went. `newSz` is the *new total* size, as the
  guide states. A failed amend never cancels the order (`cxlOnFail: false`).
* **History** is two endpoints, by age (7 days, then the archive of 3 months); **fills** likewise (3
  days, then the history). The cursor names the list it belongs to, so a page boundary neither
  repeats nor loses an order. Fills are sorted newest first by the time of the trade.
* Fees are negative in the asset received (a buy pays in the base asset, a sale in the quote
  asset). They are read as positive amounts in that asset.

## Outcomes that matter

OKX answers most errors with an HTTP error status and `{"code": "...", "msg": "..."}`. **An order
failure inside a successful batch** comes back with the top-level code `1` (or `2`) and the real
reason in `data[0].sCode`; `Api` reads that first.

* A write is sent once. A lost reply, a 5xx, an unreadable 200 and **any code this adapter does not
  know** are `OutcomeUnknown`: the runtime then looks the order up by its client id. Only a named
  refusal of a write is a rejection.
* A rejection that mentions the client id (a duplicate) is also `OutcomeUnknown`: the earlier order
  may be this one.
* `50111`, `50113`, `50119` and friends are authentication errors; `50120` is a permission error;
  `50011`, `50013`, `50040` and `50061` are rate limits (the order is not retried).
* Only OKX's own `51603` ("order does not exist") says an order is absent when its client id is
  looked up. A 404 without it (a gateway, a proxy) leaves the order unconfirmed, so a placed order
  is never settled as "not placed" by a bare 404 and sent twice.
* `51400`, `51401`, `51402` and `51503` after a cancel or amend (already cancelled, filled, or not found) are answered by
  reading the order.
* A cancel is a **request**: `Requested` means OKX said it would cancel.
* Requests are spaced 250 ms apart. OKX's limits are per endpoint (60 per 2 seconds for orders,
  5 per second for a few reads); the gap keeps a normal sync far below them.

## The account stream

* One connection: `login` (key, passphrase, timestamp in whole seconds, signature of
  `timestamp + GET + /users/self/verify`), then `subscribe` to `{"channel":"orders","instType":"SPOT"}`.
  `Connected` is reported only after OKX answered both. A refusal at either step is a failed
  connection.
* OKX sends **no snapshot** when a subscription is made; the runtime re-reads the orders on every
  connect, which finds whatever changed while the stream was down. Pushes carry the same fields REST
  lists, and a push may arrive twice (the book ignores a repeat).
* **Subscription ended.** OKX limits the connections that may hold the `orders` channel; past it
  the server acknowledges the subscription and then sends `channel-conn-count-error`, leaving the
  socket open and silent. That is a lost connection: it is dropped, replaced, and the orders
  re-read.
* **Keepalive.** OKX closes a connection with no message for 30 seconds and sends no pings of its
  own. After half the silence limit of quiet the adapter sends the text `ping`; the text `pong`
  that comes back is the proof of life.

## Limits, on purpose

* **Spot only**, global host, account modes 1 and 2.
* **No stop orders**, good-til-date, iceberg, TWAP or other algo orders.
* **No order sized in the quote asset.** `quote_sized_market` is false.
* **No test order.** A preview is an estimate (and says so).
* **No funds movement.** The crate never calls an endpoint that moves funds.

## Inferred, not verified

* **`tdMode: cash`** is what the guide says for a spot order in account modes 1 and 2. Not sent
  to a real account.
* **`clOrdId` rules.** That a dash or underscore is refused (the adapter never sends one), and
  which code a duplicate pending id returns (assumed `51016`; any `51xxx` that mentions the id is
  treated as unknown anyway).
* **Order failure envelope.** The HTTP status and top-level code of a failed `trade/order`,
  `cancel-order` and `amend-order` are taken from the guide's examples and from other clients'
  comments, not seen.
* **`perm`.** The exact strings of a read-only and of a trade-only key (the guide's sample shows the
  full set). The adapter requires `trade` to be present and never requires `read_only`.
* **Pushes.** The shape of an `orders` push for an amend, a partial fill and a cancel is read from
  the field list; only the guide's example (a new limit sell) is a whole frame. The login success
  frame is likewise from the guide.
* **Sort order.** That order and fill lists are newest first (read from hints, not from a sentence
  of the guide); the adapter sorts fills itself and does not depend on it for orders, except for
  where a search for an order stops reading history.
* **Amend and the queue.** Whether an amend of a price keeps the queue place; whether `newSz` below
  the filled size ends the order as filled (the preview warns).
* **Fee of a maker sale.** Whether the reported `fee` nets a rebate.
* **Region errors.** Which code a real key gets on the wrong region's host, and whether the US and EEA entities answer `account/config`, `account/balance` and the order endpoints as the global one does.
* **Port 8443.** OKX announced the retirement of port 8443 for the public internet; the adapter uses
  the default port.

## What could not be tested live

All of it that needs a key. In particular untested: the signature against OKX, the clock offset,
`account/config` for a real key, every order endpoint, the login and subscription exchange, the
shape of every push, a partial fill, an amend, a rate limit, a reused `clOrdId`, a read-only key
placing an order, a key with an IP allow-list used from another address, and a US or EEA key. A
first live run should be with a key that can read only, then a small post-only limit far from the
market, then its amend and cancel, with the stream open.

## Open questions

* What does OKX answer to a reused `clOrdId`: a refusal, or the existing order?
* Does OKX accept `tdMode: cash` in account modes 3 and 4 for a spot order, and is it safe from
  borrowing there? (Until known, those modes do not trade.)
* Does an amend that changes only the price keep the order's place in the queue?
* How long may a private connection be silent before OKX closes it, in practice?
