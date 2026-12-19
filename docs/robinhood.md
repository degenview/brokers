# Robinhood adapter (crypto, US dollar markets)

Trading **crypto** on **Robinhood** over its official Crypto Trading API
(`https://trading.robinhood.com`). **US customers only**, which the descriptor says (`us_only`). Robinhood has no public API for stocks or options,
and this adapter does not use the private endpoints of its apps. Not offered: transfers,
deposits, withdrawals, and stop-market orders (`stop_loss`: they are shown and cancelled, not
placed). Sources: Robinhood's documentation and the OpenAPI description inside it
(`docs.robinhood.com/crypto/trading`, read 2026-12-18), its help article on the API, and the
keyless calls below. Robinhood moves these; re-check before relying on a detail.

**Experimental.** The descriptor says `experimental = true`, and the application shows the badge,
until a key has been run through the first live run described under "What could not be tested
live".

**Nothing that needs an API key was run against the live service.** No Robinhood key exists for
this project. The fake exchange in `src/robinhood/fake.rs` is *constructed, not observed*: it is
written from the documentation and answers the way the documentation says Robinhood does. The
conformance suite passing proves that this adapter and that fake agree, not that either agrees
with Robinhood.

## Signing

The user makes an Ed25519 key pair, registers the public key at `robinhood.com/account/crypto`
("Add key") and gets an API key (`rh-api-…`). Every request carries `x-api-key`, `x-timestamp`
(seconds, valid for 30) and `x-signature`: the base64 signature over
`api key + timestamp + path with query + method + body`. The private key never leaves the
computer. The documentation's published example is reproduced by a test in `signer.rs`.

## Two versions of the API

Robinhood serves a version 1 (the spread is in the price) and a version 2 (fee tiers, "for
eligible jurisdictions"). An account whose listing carries `fee_tier_status` uses version 2 for
markets, prices, estimates, placing and cancelling; any other account uses version 1 for those.
A key that may only place orders without fee tiers uses version 1 too: that is chosen when
connecting, before anything is previewed. Accounts, holdings and orders are read through version 2
for both, as the documentation says all reads are, except the partly filled orders (below).

## What Robinhood does not have, and what stands in

| Missing | Instead |
| --- | --- |
| Account stream | The orders changed since the last look are read every 5 seconds (12 of the 100 requests a minute allowed). Each change is reported once. |
| Order preview | Worked out from `estimated_price`, and labelled an estimate. Checks: funds, holdings, sell-only, what the API cannot express. |
| Editing an order | Refused (`native_edit = false`); no cancel-and-replace. |
| A list of fills | The executions inside each order. They have no id, so one is made from the order, time, size and price; `fee_charged` is shared among them by what each was worth. |
| Buying power held by open orders | Only what can be spent is reported for US dollars (`held` is 0). |
| Key permissions | Not stated. A key without the trading permission is refused when it places an order. Placing with fee tiers and without are separate actions, so the connect form asks which one the key has. |

Order types: market (size in the asset), limit and stop-limit, `gtc` or `gfd`. Version 1's limit
order has no time in force, so without fee tiers a limit order is good til cancelled only. An
account listed as `sell_only` previews a buy as a problem, as does an order worth less than the
market's `min_order_amount`. A sale from an account under backup withholding
(`is_subject_to_tax_withholding`) previews with a warning, because Robinhood refuses such sales
with HTTP 422 until the tax status is confirmed. A buy stop triggers
rising and a sell stop falling; the other direction cannot be expressed and is refused. No
post-only, no market orders sized in dollars.

## Prices and the request allowance

`best_bid_ask` takes many markets. One request names every market asked about in the last 6 seconds
and serves them for 1.5 seconds, so prices cost at most 40 requests a minute however many charts
show them; a failed request serves the same way. A market the API may not trade
(`is_api_tradable: false`) is never named, since it would refuse the whole request. With the order
poll's 12 a minute this leaves about half of the 100 for reconciling and what a person does.

## Orders are sent once

A `client_order_id` (a UUID) goes with each order. Robinhood documents it "for idempotency" but
says nothing about what a repeat answers, so it is not treated as idempotent: a lost reply is
`OutcomeUnknown`, settled only by finding that id among the orders created since.

A cancel is accepted when the status is a success; version 1 answers it in plain text, version 2
with the order, and neither body is read. The order's own state says when it is cancelled.

## Verified

* The signing example in the documentation produces the documented signature.
* Keyless calls against the live service (2026-12-18): without the three headers a request is
  answered HTTP 400 with plain text naming them; with an unknown API key HTTP 401 with plain text.

## Compared with other clients

Read 2026-12-19: `jamestford/pyhood`, `LuxAlgo/broker-sdk`, `nirholas/robinhood-toolkit`,
`garagesteve1155/PowerTrader_AI` and the script inside Robinhood's documentation. Signing, headers,
paths, the order body and the response field names used here agree with them and with the
specification. Where `pyhood` differs (holding field names, an estimate `side` of `buy`/`sell`),
the specification has what is sent and read here.

* `/orders/{id}/` is in the documentation's script, not in the specification's list of paths.
* `limit` is sent to version 2's order list, which the specification does not name it for.
* `pyhood` reports that Robinhood can answer HTTP 401 instead of 429 when throttling. A 401 ends
  the session here, as a disabled key would. The steady reads stay below the allowance (above).
* The official script sends the `:` of a time filter as it is; here it is sent as `%3A`.

## Inferred (untested)

* The account to trade is the first that is not `deactivated` and not `is_api_tradable: false`.
* `partially_filled` orders are working orders. Version 2's state filter cannot ask for them, so
  open orders are those version 2 lists as `open` and `pending`, those version 1 lists as
  `partially_filled` (whatever their age), and any working one changed in the last 7 days.
* Version 1's order list holds orders placed through either version, and a key that may read
  orders may read both lists. Its rows state no fee, so a partly filled order found only there is
  asked of version 2 by id.
* A version 1 market's smallest order is `min_order_size`; a version 2 market's is the dollar
  `min_order_amount` and one size step.
* A version 2 price carries no time and is taken as of the answer.
* A version 1 limit order stays until it is cancelled.
* A market order's fee and total are the estimate's `est_fee` and `est_total_cost` (a sale's,
  `est_total_credit`). A limit order's are `fee_ratio` times its value at the limit price.
* A buy stop triggers when the price rises to it and a sell stop when it falls to it.
* Every listed order carries its `client_order_id`, as the specification says. A lost order is
  looked up by it.
* A change becomes visible no more than 5 minutes behind a newer one.
* `updated_at_start` and `created_at_start` take ISO 8601 times.
* A list of orders says nothing about when each filled, so fills read every page of the orders
  changed in the window (up to 20 pages of 100, then a cursor).
* An order is called missing only when every row of both versions' lists was seen to be another
  order; a row that cannot be read and names no client id fails the lookup, and the record stays.

## What could not be tested live

First live run, with a small amount, in this order:

1. Connect with a read-only key: account, balances, markets, a price.
2. Compare the order history and fills with Robinhood's own.
3. With trading enabled, place a limit buy far below the market; see it open; cancel it.
4. Place the smallest market buy; compare its fill, fee and the holdings.
5. Sell it back.
