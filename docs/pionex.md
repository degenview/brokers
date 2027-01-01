# Pionex

`src/pionex/`, feature `pionex`. Spot trading in real money, over Pionex's Trade API
(`https://api.pionex.com`) and its private WebSocket (`wss://ws.pionex.com/ws`), as documented at
[pionex.com/docs](https://www.pionex.com/docs/api-docs/trade-api/general-info) (read 2026-12-31).

**It has never been used with a real key.** What needs one was built from the documentation and is
tested against a fake written from the same documentation, so the descriptor says `experimental`.

## Setting up a key

In Pionex: Account, API Management, Create API. **Enable reading** is needed to connect and
**Enable trading** to place and cancel orders. Leave Enable transfer and the bot, earn and
institutional permissions off. If the key is restricted to IP addresses, this computer's public
address must be among them.

Credential fields: `api_key`, `api_secret`. Descriptor id and market source: `pionex`.

No documented read says what a key may do or which account it belongs to. So the session says
trading is *unstated* (a key without the permission is refused with `PERMISSION_DENIED` when it
tries), and the account's id is a fingerprint of the key, which a new key changes.

## What it does

| Area | How |
| --- | --- |
| Markets | Spot only. `BTCUSDT`, `BTC_USDT`, `BTC-USDT` and `BTC/USDT` are one market, quoted in USDT, USDC, BTC or ETH. A chart's `BTCUSDT.P` is refused. |
| Order types | Limit (good-till-cancelled or immediate-or-cancel) and market. A market buy is an amount to spend, a market sale a size: Pionex takes no other form. |
| Not available at Pionex | Post-only, fill-or-kill, end dates, stop orders, changing an order, checking an order without placing it. |
| Preview | Worked out here from the best prices and the balance. No fee: Pionex states no rates. |
| Order id | `BTC_USDT:1234567890`: a cancel needs the market. |
| Client id | Up to 64 letters, digits and hyphens. The crate's UUIDs go out as they are. |
| Balances | The trading account. Coins in bots and earn products are not in it. |

### Market rules

`basePrecision`, `quotePrecision` and `amountPrecision` are the steps of a size, a price and an
amount to spend; `minAmount` is the least value. A limit order (`minTradeSize`, `maxTradeSize`) and a
market sale (`minTradeDumping`, `maxTradeDumping`) have limits of their own. The product
specification has room for one pair and carries the wider; the order's own limit is checked before
it is sent. `buyCeiling` and `sellFloor` only make a warning in the preview, because the
documentation does not say which price they are measured from. A market with `enable` not true is
listed and cannot be traded.

### How an order ended

Pionex has two statuses, `OPEN` and `CLOSED`. A closed order is **filled** when its whole size
traded and **cancelled** otherwise, with whatever it filled. A market buy cannot spend its amount to
the last digit, so it is filled when what is left would not buy one more step of the size. The
account stream leaves that amount out: such an order is read again instead of guessed at.

### Errors

A refusal is HTTP 200 with `"result": false` and a code. On a write, only a code documented as a
refusal is one; every other code, status or unreadable answer is `OutcomeUnknown`, and nothing is
sent twice. That holds for HTTP 400 as well when its body names no known code; HTTP 401 and 403 are
refusals. `TRADE_REPEAT_CLIENT_ORDER_ID` is `OutcomeUnknown` too: the order under that id may be the
one just sent.

An unconfirmed order is looked up by its client id. When Pionex says there is none, the market's
orders are read back to before it was made, and only then is it "not placed". A refusal of that
list is an error, whatever its code.

## Lists are per market

Open orders, past orders and trades can only be asked for one market at a time. The adapter asks:

* markets where an order was seen on this connection (placed, read or streamed);
* markets of coins that are frozen (an open sale), and when a quote coin is frozen (an open buy)
  those of the coins held;
* when a quote coin is frozen for more than the orders found explain, that quote coin's other
  markets, the busiest first, two in each round.

One read asks at most three markets for open orders and three for trades, so that an order or a
cancel is not held up by it. The open orders of the other markets are those last seen, which the
stream and every single order read keep current. After connecting, and when frozen money moved
without an explanation, further reads follow at once until the 12 likeliest markets were asked; the
search begins after that. The rest take turns, those read longest ago first. History asks four.

A list of several markets names them in its cursor, so its next page continues the same ones.

**Limits of this.** An open buy placed elsewhere, before connecting, in a coin that is not held can
take many rounds to show up (365 markets are quoted in USDT, a round is about a minute). Naming a
market always asks that one. A market traded in the past and emptied since is not asked for its
history.

## The account stream

One connection follows `BALANCE` and the `ORDER` topic of every market known (99 at most), adding
markets as they become known. The runtime is told to read the account again when a market is added,
and when frozen money moves without an order that explains it, which is how an order in an unknown
market is noticed at once. `FILL` is not used: fills are read when an order changes. Pionex repeats a
market's last order while nothing happens there, so one that last changed before this connection
began is passed on as what there was, not as news. Pionex allows a connection five messages a
second; the subscriptions go out at four, one after the other's answer.

## Rate limits

Pionex allows a weight of 10 a second for each address and each account. Lists weigh 5, everything
else 1. An excess is HTTP 429 and a ban of 60 seconds, which grows with every request made during
it. An application's Pionex charts spend from the same allowance, so this adapter keeps to 5 a
second with a burst of 5 (`min_request_gap_ms`, 200, is per unit of weight; every repeat of a read
counts), and after a 429 sends nothing for a minute. An order made in that time is refused here and
says that nothing was sent.

## Verified, inferred, untested

**Verified** against the live service on 2026-12-31, with reads only and no valid key:

* both signature examples of the documentation, digests included (`signer.rs`). The REST example
  signs a body with a space after its colon; without it the digest differs;
* the market list (387 spot markets), best prices and tickers, and how an unknown market is refused;
* the refusals of a missing key, a missing signature and an unknown key, over REST and at the
  WebSocket, where a refused sign-in is an HTTP 200 instead of a 101;
* binary frames, the server's ping every 15 seconds and the close after three unanswered, the close
  for sending too fast, and the error for a refused topic (the last ones on the public socket).

`fixtures/` holds those answers as recorded. Everything else in the tests is constructed.

**Inferred** from the documentation:

* every answer about an order, a trade or a balance, and every `ORDER` and `BALANCE` message;
* how a closed order ended (above);
* that a fee may be in the base coin, which is converted at the trade's price, or in a third coin,
  which shows as zero;
* that `coin` in the balances is the market list's `baseCurrency` (for three markets that is not the
  name in the symbol: `8BALL_USDT` trades `EIGHTBALL`);
* that a refused cancel (`TRADE_OPERATION_DENIED`) of a finished order can be told by reading it.

**Not tested**, because it needs a real key or would have meant provoking it: placing and cancelling
an order, a key without a permission, an expired key or one bound to another address, a real 429.

**Not implemented:** futures (the API is marked internal), bots, earn, transfers, sending several
orders at once and cancelling all of a market.

## Compared with other clients

Read on 2026-12-31, for what cannot be tried without a key: Pionex's own
[API specification](https://github.com/pionex-official/pionex-open-api) and
[AI kit](https://github.com/pionex-official/pionex-ai-kit), and the clients
[Pionex.Net](https://github.com/JKorf/Pionex.Net), [OsEngine](https://github.com/AlexWan/OsEngine),
[StockSharp](https://github.com/StockSharp/Connectors),
[pionex-go](https://github.com/tigusigalpa/pionex-go) and
[pionex_python](https://github.com/LeoThern/pionex_python).

* All agree with this adapter on the signature of requests and of the stream, the body of an order
  and of a cancel, the amount of a market buy, the paths, and the shape of orders, trades, balances
  and stream messages.
* A single order is read by `orderId` alone, as in the specification; the AI kit adds the symbol.
* OsEngine calls a closed order done when anything filled and cancelled otherwise, and takes the fee
  off the size when it is in the base coin. Here a partly filled one is cancelled with its fills.

## Trying it without an account

```bash
cargo run --example pionex_mock --features testing,pionex
```

It prints the two addresses to start the application with (`DEGENVIEW_MOCK_BROKER_URL`,
`DEGENVIEW_MOCK_BROKER_WS_URL`) and the throwaway key and secret it accepts.
