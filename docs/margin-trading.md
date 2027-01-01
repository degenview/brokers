# Trading on margin

How this crate's order model covers positions with leverage, for any venue. It follows stages 2 and
3 of the application's `docs/futures-trading.md`. The first venue is Hyperliquid
([hyperliquid.md](hyperliquid.md)); the BingX futures adapter still only reads.

## Principles

* **A close can never open.** An order that would only make a position smaller, and trades at once, has
  to say so to the exchange (`reduce_only`): without it the preview has a problem and `submit` refuses.
  The exchange enforces it at the moment the order trades, which is the only moment that counts.
  Everything checked here before that is for a better message. An order that waits is reduce only
  unless the user turns that off, since it can be meant to open a position later.
* **The user approves an effect, not only an order.** "Sell 1" opens, reduces, closes or flips
  depending on the position. The preview says which, and the order is sent only if it would still do
  the same.
* **Leverage is never a side effect.** It belongs to the market on the account, not to an order, and
  changing it touches the open position. It has its own command and its own confirmation.
* **Figures come from the exchange.** What it does not state is `None` and is shown as unknown. A
  liquidation price is never worked out here.

## What the model gains

| Item | Meaning |
| --- | --- |
| `OrderDraft::reduce_only` | The order may only make a position smaller. Off for a spot order, and in a record written before the field existed |
| `Approved::effect`, `held`, `margin` | In `OrderDraft::approved`, beside the worst price of a market order: the `PositionEffect`, the size of the position there was, and the leverage and margin mode the user was told and agreed to. `OrderPreview::approved` fills them all |
| `LiveOrder::acts_on`, `LiveOrder::closes` | What the exchange says about the position a listed order is for (`ActsOn`), and whether the order closes a given one: yes, no, or not known. A stop on the closing side of a position is not always its stop loss: in hedge mode it can open the other leg |
| `PositionEffect` | `Opens`, `Increases`, `Reduces`, `Closes`, `Flips` |
| `OrderKind::Trigger { base_size, trigger_price, role }` | A market order that waits for the price: a `StopLoss` or a `TakeProfit` on a position. Always reduce only |
| `Capabilities::margin: Option<MarginCaps>` | The market is traded on margin: `reduce_only` and `leverage` say what may be asked. `None` for spot |
| `MarketMargin` | Leverage and margin mode in force in one market, its maximum, the modes it allows, the mark price, and how much may be opened, as the exchange states them |
| `LeverageChange { from, to }` | A change of leverage or margin mode, and what the user saw before it |
| `OrderPreview::position` | The position before, the effect, the notional value, leverage and mode in force, the margin the order needs |
| `LiveFill::cause`, `NoticeKind::{Liquidated, AutoDeleveraged}` | A trade nobody ordered |

Everything has a default, so a spot adapter gains only `None`s.

**One-way and hedge.** In one-way mode a market has one position and a sell works against a long. In
hedge mode it can have both, and an order must name one. The model needs no extra field for it:
side and `reduce_only` name the leg (a buy that may open is for the long, a sell that only reduces is
for the long, and so on: `OrderDraft::leg`). An adapter for a venue in hedge mode sends that leg; one
for a one-way venue does not need it. `effect_of` takes the leg's position in either case.

## What happens to a close

1. The application builds a draft from the position on screen: the opposite side, a size up to the
   position's, `reduce_only`.
2. `preview` reads the position again and answers with the effect (`Reduces` or `Closes`), or with a
   problem: there is no position, it is on the same side, or it is smaller than the order.
3. The draft that is sent carries that effect.
4. Right before the order goes out, `submit` reads what it needs, the position last
   (`Connection::prepare`, `market_margin`, `positions_in`). If the effect is no longer the one
   approved, or the position can no longer be reduced by this much, nothing is sent and the answer says
   why. The same for an order that opens or increases a position when the leverage or margin mode is no
   longer the approved one, or none was approved. If any of it cannot be read, nothing is sent either.
   An order that only reduces needs no leverage and does not wait for it.
5. The exchange gets a reduce-only order. If the position went away in the milliseconds since, it
   refuses the order.

An order without `reduce_only` that is larger than an opposite position flips it. That is allowed,
since it is what the user asked for, and the preview says `Flips`; step 4 applies to it too, and it is not
sent either when the position has become smaller, since more would be opened than was shown. One that
opens or increases always opens its whole size, and one that reduces opens nothing, so for those the
position's size makes no difference as long as the effect is the same.

**An order that waits against a position** is the dangerous one: a long with a stop loss, and a limit
sell to take the profit. If the stop fires first, the limit has nothing left to sell and opens a
short. So a ticket for an order that would reduce or close a position is reduce only until somebody
chooses otherwise (`TicketDraft::only_reduces`), and the preview of one that is not says what can
happen and how many other orders wait on that side.

Resting reduce-only orders are left to the exchange: it cancels or shrinks them when the position no
longer needs them, and the reason is shown.

## Trades nobody ordered

A liquidation or an auto-deleveraging is told once for each of the exchange's orders. If more of its
trades come in a later read, the notice is given again under the same order with the whole of it. The
first list of trades after connecting describes the past, so **one that happened while the application
was closed gives no notice**: it is in the list of trades, and the position is gone.

## When an answer is lost

* **An order, a trigger included**: as on spot. It is recorded before it is sent, sent once, and
  looked up by its client id. A trigger is an order like any other here, so the lookup finds it
  while it waits, after it fired and after it was cancelled. A repeat at the user's request looks
  first and then goes through step 4 again.
* **A change of leverage**: it is not an order and has no id. It is sent once. If the answer is lost,
  the setting is read again: if it is what was asked for, the change is reported as done; if not, as
  not in force; and if that read fails too, as not known. It is never repeated by itself.

## What is refused

* `reduce_only`, a trigger or a leverage change in a market whose capabilities do not list it. Every
  spot market is one.
* A trigger that is not reduce only: a stop that opens a position is not offered.
* A market, immediate-or-cancel or fill-or-kill order that would only make a position smaller and is not
  reduce only.
* A close larger than the position, and one with nothing to close.
* A leverage that is not a whole number from 1 to the market's maximum, and a margin mode the market
  does not allow.
* A change of leverage when what is in force is no longer what the user saw.

## What is left out, and why

* **Stop loss and take profit attached to an entry.** Venues differ in what becomes of them when the
  entry fills in part, and some drop them when a partly filled entry is cancelled: a position that looks
  protected and is not. Protection is placed on the position that exists.
* **Protection that follows the position's size.** The size is fixed when it is placed. It is reduce
  only, so it can be too small after the position grows, and never too large.
* **Adding or removing isolated margin**, and switching between one-way and hedge.

## Tests

`testing::margin_conformance` holds the scenarios every adapter that trades on margin must pass,
driven through the runtime against its fake exchange: a close larger than the position; a position
closed elsewhere between the preview and the order; a close at once that is not reduce only; an order that
turns a smaller position round than was shown; one that opens with no leverage approved; a changed
leverage; whether a listed order closes the position; a stop and a limit that wait together; a close
that fills in part; a trigger accepted whose answer is lost; a refused change of leverage and one whose
answer is lost; a market that allows isolated margin only; a reduce-only order the exchange refuses; a
liquidation while an order rests; and a dropped stream.
