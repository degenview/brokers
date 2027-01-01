# Hyperliquid adapter

Trading on **Hyperliquid** (hyperliquid.xyz), spot and perpetuals, through the `info` and `exchange`
endpoints (`https://api.hyperliquid.xyz`) and the WebSocket (`wss://api.hyperliquid.xyz/ws`). **No
transfer, withdrawal, deposit, staking, vault or approval action exists here**: the module can make
three actions, `order`, `cancel` and `updateLeverage`.

| Venue | What | Credential |
| --- | --- | --- |
| `hyperliquid` | Spot, real money | Account address + API wallet private key |
| `hyperliquid-testnet` | The same on the test network, play money | The same, made on the test network |
| `hyperliquid-perp` | Perpetuals, own and builder-deployed (HIP-3), real money | Account address + API wallet private key |
| `hyperliquid-perp-testnet` | Hyperliquid's own perpetuals on the test network, traded with play money | Account address + API wallet private key, made on the test network |

The adapter is `experimental`. The fake exchange in `src/hyperliquid/fake.rs` is **constructed** from the
reference and from public answers; it checks signatures the way the exchange documents them.

## Tried on the real exchange

By a person with a small amount, in December 2026, through the application, each order clicked and
confirmed by hand. What the exchange listed afterwards was compared with what the application showed.
The account was in unified mode (one balance for spot and perpetuals).

| | Tried, and as expected |
| --- | --- |
| Spot | A limit order placed and cancelled; a market buy; a market sell |
| Leverage | `BTC` changed from cross 20x to isolated 2x |
| Perpetuals orders on `BTC` | A limit order placed (listed as `Gtc`) and cancelled; the same post only (listed as `Alo`); a market buy, filled in full |
| Protection | A stop loss and a take profit for the whole position, accepted and listed as `Stop Market` and `Take Profit Market`, reduce only |
| Closing | The whole position closed at the market. The exchange ended both waiting orders itself, as `reduceOnlyCanceled` |

The fees charged were 4% below the account's rates in `userFees`, on spot and perpetuals alike, as with a
referral discount. That is stated apart from the rates and a preview does not count it, so it can name
slightly more than is charged.

**Not tried on the real exchange:** an account in standard mode (a balance for spot and one for each
perpetuals exchange), a resting limit order that fills, an order that fills in part, a stop or target
that fires, a short, closing a part of a position, a change of leverage with a position open,
isolated-only and builder-deployed markets, a liquidation, a sub-account, an API wallet that is removed
while connected, and a connection or answer lost during an order. The tests cover these against the fake
exchange only.

**Nothing was tried on the test network.** Signatures for it are checked against the official SDK's.

## The API wallet

There are no API keys. An action is signed with a private key, and the exchange recovers the
signer's address. The account (the user's own wallet) approves an **API wallet**, also called an
agent: a key pair of its own that may trade for the account and its sub-accounts and may not
withdraw. The user enters the account's public address and the API wallet's private key.

On connecting, before anything is kept (reads only):

* A key whose own address is the entered address is refused without a request. So is the key of any
  other address that `userRole` says is an account: **a wallet's own key is never accepted**.
* `userRole` must say that the key's address is an agent of the entered account, or of the master of
  the entered sub-account. `missing` means never approved, removed or expired.
* The address of an API wallet, of a vault, and one Hyperliquid does not know are each refused with
  the reason. A private key pasted into the address field is refused and not repeated. An address in
  mixed case must have a right checksum (EIP-55).

While connected the approval is checked again with the account's full read, which comes about once a minute
while nothing happens, and at most every 30 seconds. Every read is public and would go on working with a
removed key. Its stated end is watched too.

An API wallet can move money between the account's *own* spot and perpetuals balances
(`agentSendAsset`). Nothing here does.

Hyperliquid advises one API wallet per program (they share a set of nonces) and never to approve an
old one again.

## Signing

`action.rs` builds an action as one tree that yields both the MessagePack bytes that are hashed and
the JSON that is sent, in the documented field order. `wallet.rs` hashes the bytes with the nonce,
the sub-account and the expiry (Keccak-256), wraps the hash in the EIP-712 `Agent` message (`a` for
the real network, `b` for the test network) and signs it (secp256k1, RFC 6979).

Checked against the official Python SDK (`hyperliquid-python-sdk`, MIT): its published test vectors
for an order, an order with a client id, a sub-account and both networks, and vectors made by
calling that SDK, offline, for what its tests leave out (expiry, cancels, reduce-only orders, stop
loss and take profit, changes of leverage). See `signing_tests.rs`.

* **The exchange's time** is read when connecting and with every check of the key, and counted on by
  elapsed time: setting this computer's clock does not move it. Without it nothing is signed.
* **Nonce**: that time in milliseconds, always above the last one used.
* **Expiry**: an order carries `expiresAfter`, 60 seconds after it was signed, and so does a change of
  leverage. Everything that has to be read is read before that time is fixed, and the same time is written
  into the record of the order before it is sent. An order that is not listed is reported as never placed only a minute after that
  end, by the exchange's time: until then a request that got stuck on the way could still arrive.

Dependencies: `k256` and `sha3` (RustCrypto, pure Rust, MIT or Apache-2.0). `ring` has neither the
curve nor the hash.

`hypersdk` (MPL-2.0) was read as a second source on the protocol. It is not a dependency: it is
async on `reqwest` and `tokio`, so it would go around this crate's `Network` (proxy and name
lookups), and it brings the `alloy` tree. No code was taken from it.

## Read live (2026-12-29, public answers, no key)

* `spotMetaAndAssetCtxs`, `spotMeta`, `allPerpMetas`, `perpDexs`, `l2Book`, `userFees`, `userRole`
  (user, agent, sub-account), `extraAgents`, `userAbstraction`, `spotClearinghouseState`,
  `clearinghouseState` (with and without `dex`), `frontendOpenOrders`, `historicalOrders`,
  `orderStatus` (by number and unknown), `userFills`, `userFillsByTime`.
* A pair's number is not its place in the list, and the list of prices holds more than the pairs: it
  is matched by `coin`.
* `historicalOrders` lists an order once per state. `userFillsByTime` lists the oldest 2,000 from the
  start time, not the newest.
* A malformed request is HTTP 422 with plain text. A market that does not exist is HTTP 500 `null`
  from `l2Book`.
* The WebSocket's `orderUpdates` (no opening list; rows without the kind of order), `userFills`
  (opening list marked `isSnapshot`), `subscriptionResponse`, `error` and `pong`. A resting order that
  trades in part brings no `orderUpdates`, only the trade.
* **`filled` means done, not whole.** A market or immediate order ends as `filled` however little of
  it traded. In every such row checked, `origSz - sz` was the sum of its trades (2026-12-30: 79 rows,
  two independent checks); the same held for `canceled`. It does not hold for `reduceOnlyCanceled`,
  whose `sz` shrinks with the position, so for the other endings only the trades are believed.
* The exchange remembers an account's newest 2,000 orders. An older one is `unknownOid` in
  `orderStatus`, by its number and by its client id; for a very active account that is minutes.
* The fee of a buy is in the asset bought, that of a sell in the quote asset; a maker's rebate is in
  either.
* **Reduce-only orders worth less than 10** (2026-12-30, public orders of accounts that had just
  traded; the reference says nothing). 30 of 30 that filled closed the whole position. All 40 whose
  position could be worked out and that were refused (`minTradeNtlRejected`) would have closed only a
  part of it; those were one account's, and several hundred more refusals were seen where that was not
  looked up. So a preview refuses a part worth less than 10 and lets the whole be closed. Of stops worth
  less than 10 some were seen waiting; whether one for a part of a position is taken, or trades once it
  triggers, was not seen: a preview warns.
* **An account with one balance** (`unifiedAccount`, eight such accounts with positions). `hold` of USDC
  in `spotClearinghouseState` was the exchanges' `totalMarginUsed` to the last digits, isolated margin
  included; with high leverage, or with orders waiting, it was more. `withdrawable` was 0 or close to it
  and `accountValue` only the margin of what is open. So what is free is `total - hold`, and it can be less
  than what a new position may use: that is what `activeAssetData` says.
* **`activeAssetData`**: in live answers the first figure of `maxTradeSzs` was for buying, the second for
  selling. The reference does not say so, and nothing here depends on it.

## Inferred, not seen

* Every answer that refuses an action, or carries it out only in part, beyond the examples of the
  reference. An `err` answer is taken as a refusal of the whole action (the reference calls it
  pre-validation), except texts with `duplicate` or `cloid`, which leave the outcome unknown and are looked up.
* What reusing a client id does. The adapter never does it without looking first.
* The text for a removed API wallet (`User or API Wallet 0x… does not exist.`) is from the signing
  page. That `userRole` answers `missing` for an expired one is an assumption; the end stated by
  `extraAgents`, which the reference does not list, is used as well.
* The page and buttons named in the setup steps.
* **Perpetuals.** The texts that refuse a change of leverage are not documented; whatever they are, they are
  shown. `dir: "Auto-Deleveraging"` in a trade is not in the reference (a second client names it); if it
  is something else, an auto-deleveraging shows as a trade without a notice. What
  it does with a reduce-only order larger than the position is not documented either, so none is sent.

## Spot: behaviour and limits

* **Markets.** Hyperliquid's own names: `PURR/USDC`, or `@107` for a pair with a number and no name
  (shown as `HYPE/USDC`). Outcome markets (`#10`) are not offered. On the test network only a pair
  with a name is matched to a chart: `@107` is another pair there.
* **Price rule.** At most five significant digits and `8 - szDecimals` decimals; whole numbers are
  always valid. `ProductSpec::price_figures` carries the rule, so a price is checked against the step
  at *that* price; `price_increment` is the step near the market's price, and for a perpetual the finest
  there is, as its mark and liquidation prices have more digits than an order's price may. Nothing is
  rounded.
* **Orders.** Limit (good til cancelled, immediate or cancel, post only) and market, sized in the
  base asset. At least 10 of the quote asset. No fill or kill, no stop orders.
* **Market orders** do not exist there. One is sent as an immediate-or-cancel limit order at most 5%
  from the **middle of the book** (as the official SDK does), and the preview says at what price. That
  price goes back with the order (`OrderDraft::approved`): if the market has moved, the order is sent
  no worse than that, or not at all when the best price is past it. A book whose best price is more
  than 5% from its middle, or that has one side only, takes no market order from here; more than 1% is
  warned of. This session shows it as a market order; after a restart Hyperliquid's own record shows
  a limit order at that bound.
* **An order whose answer was lost** is looked up by its client id, then, once its end is past, among
  the open orders and the past ones, and if the past ones no longer reach back to it, among the trades
  since it was sent. An order that is past its end, not open and in no trade did nothing. A record
  without an end is searched for a day further back and waited for by elapsed time.
* **No edit.** Hyperliquid's `modify` cancels the order and places a new one. Its reference does not
  say what is left when the new one is refused, and a fill in between would make the total larger
  than asked. That is not the edit this crate promises, so it is not offered.
* **Cancel** names the order's market, which is looked up when it is not known. Several orders are
  cancelled in one signed action, each with its own answer.
* **Preview** is an estimate from the book (20 levels a side) and the account's fee rates. Slippage is
  measured from the middle of the book.
* **Fees** of a buy come out of the asset bought, so slightly less of it arrives than was ordered: the
  preview says about how much, and its total is the value alone. In lists they are shown at the
  trade's price in the quote asset. A fee in any other token shows as 0. A maker's rebate is negative.
* **Average price** comes from the trades, as Hyperliquid's orders do not state it.
* **History** is the newest 2,000 entries, spot and perpetuals together. **Trades** are the newest
  2,000 when connecting and all since.
* **Sub-accounts** work: enter the sub-account's address and an API wallet of its master.
  **Vaults** and multi-signature accounts are not supported for trading.
* Balances are the spot balances. An account that keeps spot and perpetuals apart must move money to
  spot on Hyperliquid's site.

## Perpetuals: behaviour and limits

The model is the crate's own: [margin-trading.md](margin-trading.md). Hyperliquid has one position in
a market (one-way mode).

* **Orders.** Limit (good til cancelled, immediate or cancel, post only) and market, as on spot and
  with the same bound; reduce only; stop loss and take profit. A market or immediate order that would only
  make the position smaller is not sent unless it is reduce only; one that waits is warned of.
* **Listed orders** say whether they are reduce only, and `LiveOrder::closes` goes by that.
* **Stop loss and take profit** are market orders that wait for the **mark** price (not the last
  trade), always reduce only, of a fixed size, and sent by themselves (`grouping: "na"`) for a position
  that exists. Once triggered one trades no worse than 10% past its trigger, which is what Hyperliquid
  allows its own; if the market jumps further it may not trade.
* **Not offered: protection attached to an entry (`normalTpsl`) or to a whole position
  (`positionTpsl`).** The reference does not say what the answers for the attached orders look like, so
  a lost or odd answer could not be told from a refused one. It does say that they are cancelled with
  an entry that filled only in part, which would leave a position without them.
* **Which market.** An order names a number: the place in the list of Hyperliquid's own markets, or
  `100000 + 10000 x exchange + place` for a builder's. For those the two lists (`allPerpMetas`,
  `perpDexs`) must agree on the exchange's place, or its markets are not tradable here.
* **Leverage and margin mode** are read for each market with `activeAssetData`, which also states the
  largest order the margin allows, **in every account mode**, unified and portfolio margin included. So
  nothing is worked out from balances. Which of the two figures is for buying is not documented: a
  market order is refused here only if neither allows it, and warned of if one does not.
* **Changing leverage** (`updateLeverage`) is an action of its own, with the whole number and mode the
  user confirmed. A market with isolated margin only does not offer cross. Isolated margin is not added
  or removed from here.
* **Margin needed** is `size x mark price / leverage`, the reference's own rule, for the part of the
  order that opens. **The liquidation price** is shown when Hyperliquid states it for a position that
  exists, never predicted for an order.
* **Fees** are the account's rates for Hyperliquid's own markets. A builder sets another, so there the
  fee is not shown.
* **Liquidation.** A trade names the account that was liquidated. When that is this one, the user is told
  once for each of the exchange's orders; the other side of such a trade sees an ordinary trade. Orders
  it cancelled say why (`liquidatedCanceled`, `marginCanceled`).
* **The test network** has dozens of builders' exchanges, whose lists take longer than a request may, so
  only Hyperliquid's own markets are covered there. Its numbers differ (`BTC` is not 0) and are read
  from its own list. Its prices are not those on the chart.
* The value of a position divided by its size is shown as its mark price, on the market's decimals.
  Every other figure is Hyperliquid's own. Funding paid is not shown.
* **Margin.** An account in standard mode has a balance on each exchange: equity (`accountValue`), used
  margin (`totalMarginUsed`) and available margin are added up by settlement asset. Available margin is
  the field `withdrawable`, and unknown where an answer does not have it. What the exchange counts into
  it is not documented. Its rule for transfers names a tenth of the positions' value, which a real
  account's figures did not fit, so do not work it out from the others: it can differ from what new
  positions could still use. In unified and portfolio margin mode the exchanges' own figures mean
  nothing (says the reference), so the spot balances of the settlement assets are shown, and the
  equity is not known.
* Each builder's exchange is asked separately. One where the account holds nothing is asked once a
  minute, or when the stream names one of its markets.

## Rate limits

1,200 of weight a minute for one address, shared with everything else on this computer that uses
Hyperliquid (charts too). Most reads weigh 20, `userRole` 60, a full list up to 120. Quiet, the spot
venue uses about 160 a minute and the perpetuals venue about 300. There are also limits by account:
10,000 actions and then one for each dollar traded.

## Still to be tried

What a person should see with a real API wallet, on the test network or with a small amount. Use an API
wallet of its own for each connection: Hyperliquid counts nonces for each wallet.

1. Removing the API wallet on the site stops trading here within about a minute.
2. Changing the leverage while a position is open changes the position's too, here and on the site.
3. In a market the site offers with isolated margin only, cross is not offered here.
4. A short, opened and closed.
5. A partial close leaves the rest. A part worth less than 10 is not offered; the whole always is.
6. Preview a close, close the position on the site, then send: nothing is sent, and the message says so.
7. A stop loss close to the mark price triggers: the position closes, and the order ends as filled here.
8. A stop loss for a part of a position, worth less than 10: whether it is taken, and whether it trades when
   it triggers.
9. The network cable pulled right after sending an order: it is shown as unconfirmed and then found.
10. A small position at the market's highest leverage, liquidated: one notice, the position gone, its orders
    cancelled with the reason.

Write down anything that differs from "Inferred, not seen" above and correct it there, with a test.
