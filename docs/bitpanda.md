# Bitpanda adapter (Bitpanda Fusion, spot)

Trading crypto on **Bitpanda Fusion**, Bitpanda's trading product, over its REST API
(`https://api.fusion.bitpanda.com`). Not the Bitpanda broker app's own buy and sell, which has no
trading API. Not offered: transfers, deposits and withdrawals. Sources: the documentation and the
OpenAPI descriptions at `docs.fusion.bitpanda.com`, read 2026-12-20; re-check before relying on a
detail.

**Experimental.** The descriptor says `experimental = true`, and the application shows the badge,
until a key has been run through the first live run described below.

**Nothing that needs a key was run against the live service**, and every Fusion endpoint needs
one. The only live observation is that a request without a key is answered
`401 {"errors":[{"code":"unauthorized",...}]}`. The fake exchange in `src/bitpanda/fake.rs` is
*constructed, not observed*: the conformance suite passing proves that this adapter and that fake
agree, not that either agrees with Bitpanda.

## Key

One secret, sent as `x-api-key`. A Fusion key is created on the Fusion tab of the API keys page;
a key for the Bitpanda Public API does not work. Scopes are Read, Trade and Transfer; the adapter
needs the first two at most. Fusion does not say which scopes a key has, so the session is marked
`trade_unstated` and a Read-only key is refused when it places an order. There is no account id to read: the journal's account is derived
from a hash of the key, so a new key is a new account.

## What Fusion does not have, and what stands in

| Missing | Instead |
| --- | --- |
| Client order id | A lost order is looked for by its terms: see below. |
| Account stream | The orders changed since the last look are read every 5 seconds. Each change is reported once. |
| Order preview | Worked out from the order book and the account's fee tier, and labelled an estimate. |
| Editing an order | Refused (`native_edit = false`); no cancel-and-replace. |
| Sandbox | None. Every order is real. |
| Account id | A hash of the key. |

Order types: market (sized in the asset or in the quote currency), limit and stop-limit, good til
cancelled. A buy stop must be above the price and a sell stop below it. Not placed, though Fusion
has them: stop-market, `GTD`, `IOC` and `FOK`. No post-only.

## A lost order

`Connection::find_by_client_id` answers `Unsupported` (never "not found", which would clear the
record of a live order). `find_pending` is used instead: the orders of the pair around the time of
sending, on Fusion's clock (`/v1/time`), matched on side, type, size and prices, as Fusion's
"placing orders safely" page says to. An order already named to the session for another submission
is skipped. **Limit:** two identical orders sent within the same two minutes, one of them from
somewhere else (another program, the website), cannot be told apart; the earliest is taken. Both
show in the order list. After a restart the session remembers no answered orders, so an identical
order answered before the restart can be taken for the lost one.

A `422` whose title says "An upstream error occurred" leaves the outcome unknown; other refusals
are final. A cancel answered `409` is settled by reading the order.

## Inferred, not verified

- Decimal fields arrive as strings or numbers; both are read.
- `currentTier.fee` is a fraction (`0.0025` is 0.25 %), charged on top in the quote currency.
- A preview rounds the fee up to the cent, or to the pair's `amountIncrement` where that is finer
  (a quote asset that is a coin).
- A trade's size is read as `amount`, which the reference gives, or `quantity`, which other
  clients also accept.
- A paged list can answer a changed order twice; rows are kept once by `id`.
- `quantity` is in the base asset, `amount` in the quote currency when `pricedIn` names it.
- The order list's `status=open` and `status=closed` split all orders.
- A cancel is accepted before the order shows as cancelled.

## First live run (needs a key, spends nothing until step 4)

1. A Read key connects; balances, markets, a price and open orders look like the website.
2. An order placed on the website appears within 5 seconds, and disappears when cancelled there.
3. A preview matches the website's ticket to within the book's movement.
4. With Trade added: a small limit order far from the price is placed, shown and cancelled.
5. A small market order: the fill and its fee match the website.
