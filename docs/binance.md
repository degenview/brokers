# Binance spot adapter

Spot trading on **Binance.com** through the REST API (`https://api.binance.com`) and the WebSocket
API (`wss://ws-api.binance.com:443/ws-api/v3`). Not Binance.US (other hosts, other account rules),
not margin, futures, options or Earn. Sources: the Binance Spot API documentation (REST, WebSocket
API, user data stream and filters pages) and the published request-signing examples. Binance moves
these pages; re-check before relying on a detail.

**Nothing here was run against the live service.** The fake exchange in `src/binance/fake.rs` is
built from the documentation. Every shape listed under "Inferred" is untested against Binance.

## Authentication

* An **HMAC-SHA256 API key** (an API key and a secret key), created in Binance's API Management.
  Ed25519 and RSA keys are not supported.
* Every private request carries `X-MBX-APIKEY: <key>` and a query ending
  `recvWindow=5000&timestamp=<ms>&signature=<hex>`; the signature is the HMAC of everything before
  `&signature=`. The adapter signs the query it sends, whichever order its own parameters are in.
  The three documented signing examples are test vectors in `signer.rs`.
* Public requests (`/api/v3/time`, `/api/v3/exchangeInfo`, `/api/v3/ticker/bookTicker`) carry
  neither the key nor a signature.
* The clock is measured when connecting (`/api/v3/time`) and every timestamp is corrected by the
  difference, so a computer whose clock is off still works. The offset is not refreshed during a
  session; a long session on a drifting clock can still see `-1021`, which is an error.
* Permissions are read from `GET /sapi/v1/account/apiRestrictions`. `enableReading` is required;
  `enableSpotAndMarginTrading` allows placing orders; `enableWithdrawals` is reported as
  *can transfer*, because a key that can withdraw is more than this adapter needs. The setup steps
  tell the user to leave withdrawals off and to restrict the key to their address.
* Never written to an error, a log or a snapshot: the key, the secret, the signature, and the signed
  query string.

## What is implemented

| Operation | Endpoint | Notes |
| --- | --- | --- |
| Account, balances | `GET /api/v3/account` | Free and locked kept apart. Account number is the `uid`. Rates come from `commissionRates`. |
| Markets | `GET /api/v3/exchangeInfo?permissions=SPOT` | Rules from `PRICE_FILTER`, `LOT_SIZE`, `NOTIONAL` (or the older `MIN_NOTIONAL`). A market whose rules are missing is **not offered**. |
| Quote | `GET /api/v3/ticker/bookTicker` | No timestamp on the answer: stamped with the time of the request. |
| Preview | `POST /api/v3/order/test` + estimates | Binance has no preview. The test endpoint validates the order and places nothing. Fees and totals are **estimated** from the book and the account's rates. |
| Place | `POST /api/v3/order` | Sent once, with `newClientOrderId` and `newOrderRespType=ACK`. |
| Cancel | `DELETE /api/v3/order` | One request per order. `-2011` is answered by looking the order up. |
| Read | `GET /api/v3/order`, `/openOrders`, `/allOrders`, `/myTrades` | See "Order ids". |
| Full trade history | `GET /api/v3/myTrades?fromId=` | `executions_after`: one market, oldest first, a page at a time, from the first trade or after a known one. Needs no order seen in this session. The fee is kept in the asset it was paid in. Binance does not list the markets an account has traded, so the caller names each one. |
| Find by client id | `GET /api/v3/order?origClientOrderId=` | Only through `find_submission`, with the market. `find_by_client_id` without a market is refused: Binance cannot search across markets, and "not found" in the markets this session knows would be wrong. |
| Account stream | WebSocket API `userDataStream.subscribe.signature` | `executionReport` events only. |

Order types: market (base amount, or an amount of quote to spend), limit GTC / IOC / FOK, post-only
(`LIMIT_MAKER`, GTC only), stop-limit (`STOP_LOSS_LIMIT` or `TAKE_PROFIT_LIMIT`, chosen from side
and direction). Good-til-date is refused before anything is sent.

## Order ids

Binance order numbers are unique **per market**, and most order endpoints need the market. The
adapter's order id is therefore `SYMBOL:number` (`BTCUSDT:123`). Calls that list orders without a
market (`/openOrders`) work across every market. Calls that need one (`/allOrders`, `/myTrades`) ask the **active markets**: the ten this session most
recently placed an order in or saw an order in. Order history and fills of a market never touched in this session do not appear
until an order in that market is seen.

## Outcomes that matter

* A write is sent once. A lost reply, a 5xx, `-1006` and `-1007` (Binance's "executed unknown") and
  an unreadable 2xx are `OutcomeUnknown`; the runtime then looks the order up by its client id.
* A duplicate client id (`-2010`, "Duplicate order sent") is also `OutcomeUnknown`, because the
  earlier order may be this one. Client ids are not idempotent at Binance: reusing one of an order
  that is finished is accepted as a new order.
* `429` and `418` (an address ban) are rate limits, with `Retry-After` kept. The adapter spaces
  requests 200 ms apart; the weights are not tracked. A `myTrades` page weighs 20, so pages asked for
  back to back would take the whole 6000 a minute that orders share: a caller copying a history with
  `executions_after` should leave about a second between pages.
* `-2015`, `-2014`, `-2008` and `-1022` are authentication errors whatever the status Binance gave
  them, and the message says which of the key or the secret to check without echoing either.

## Limits, on purpose

* **No price edit.** `order/cancelReplace` is not atomic with respect to fills, and an edit that
  cancels and does not replace would leave a user with no order. `preview_edit` and `amend` say to
  cancel and place again.
* **Time ranges are limited to a day per request** by Binance. A longer range is asked a day at a
  time, newest first, for at most the last seven days of it; fills of one order are filtered by time
  here, because `myTrades` does not take an order and a range together.
* **No paging of history.** Binance returns the latest orders of a market; the cursor is unused and
  older orders are not reachable. (Trades are: `executions_after` reads all of a market's.)
* **Fees paid in BNB are shown as 0** in the fills list, not converted (`executions_after` keeps the
  amount and the asset). Fees paid in the quote asset are exact; fees
  paid in the base asset are converted at the trade's price.
* Fee and total in a preview are estimates: a market order is priced at the best ask or bid, a stop
  at its limit price, and a limit that crosses the book pays the taker rate.
* No Binance.US, no testnet in the descriptor, no futures, margin or withdrawals. The crate never
  calls an endpoint that moves funds.

* Market orders are checked against `LOT_SIZE` and `NOTIONAL` only. Binance applies `MARKET_LOT_SIZE`
  (often a smaller maximum) and the `applyMinToMarket` / `applyMaxToMarket` flags to them, so an order
  this crate accepts can still be refused by Binance, with its own message.
* A cancel or order that fails with `-1006` / `-1007` is `Unknown`, never a refusal.

## Inferred, not verified

* Every response shape, including the error codes above, comes from the documentation.
* That `quoteOrderQty` markets are allowed on every market that says so in `exchangeInfo`.
* That `order/test` runs the same filters as `order`. Binance documents that it does; a
  difference would show as a preview that passes and a placement that is refused.
* That the WebSocket server's 20-second ping is answered by the library, and that doubling the
  silence limit is enough to tolerate it.
* That a key restricted to an address other than this computer's fails with `-2015` and not
  something that reads as a different error.
