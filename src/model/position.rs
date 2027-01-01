//! Open positions and margin, for venues that trade derivatives.
//!
//! Every number here is the venue's own. A value it did not send is `None` and is shown as
//! unknown: a liquidation price, a margin or a profit is never worked out here, because each
//! venue's formula differs and a wrong liquidation price is worse than none.

use std::fmt;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::types::{AccountId, ActsOn, LiveOrder, OrderDraft, PositionEffect, ProductId, Side};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum PositionSide {
    Long,
    Short,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MarginMode {
    Cross,
    Isolated,
}

/// One open position. Identified by account, market and side: a venue in hedge mode can hold a
/// long and a short in one market at the same time.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Position {
    pub account: AccountId,
    /// The venue's id for the position, where it has one.
    pub id: Option<String>,
    pub product: ProductId,
    pub side: PositionSide,
    /// Base asset, always positive.
    pub size: Decimal,
    /// How much of it is free to be closed (not already committed to a closing order).
    pub closable_size: Option<Decimal>,
    pub entry_price: Decimal,
    pub mark_price: Option<Decimal>,
    pub liquidation_price: Option<Decimal>,
    pub leverage: Option<Decimal>,
    pub margin_mode: Option<MarginMode>,
    pub margin: Option<Decimal>,
    pub unrealized_pnl: Option<Decimal>,
    pub realized_pnl: Option<Decimal>,
    /// The asset profit and margin are counted in (`USDT`).
    pub settle_asset: String,
}

impl PositionSide {
    /// The side of an order that makes a position on this side smaller.
    pub fn closing_side(self) -> Side {
        match self {
            Self::Long => Side::Sell,
            Self::Short => Side::Buy,
        }
    }
}

/// Why an order that may only reduce cannot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReduceProblem {
    NoPosition,
    /// The order is on the position's own side.
    SameSide,
    /// The order is larger than the position.
    TooLarge {
        open: Decimal,
    },
}

impl fmt::Display for ReduceProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPosition => f.write_str("There is no open position to reduce."),
            Self::SameSide => f.write_str(
                "This order is on the same side as the position, so it cannot reduce it.",
            ),
            Self::TooLarge { open } => write!(
                f,
                "The position is only {}. An order that reduces it cannot be larger.",
                open.normalize()
            ),
        }
    }
}

/// The position `draft` is about, among those `open` in its market. In one-way mode that is the
/// only one; where a long and a short can both be open, it is the leg the order names.
pub fn position_of<'a>(draft: &OrderDraft, open: &'a [Position]) -> Option<&'a Position> {
    let mut here = open.iter().filter(|p| p.product == draft.product);
    match (here.next(), here.next()) {
        (Some(only), None) => Some(only),
        (Some(_), Some(_)) => {
            let leg = draft.leg();
            open.iter()
                .find(|p| p.product == draft.product && p.side == leg)
        }
        _ => None,
    }
}

/// What an order of `side` and `size` does to the position `before` it.
pub fn effect_of(before: Option<&Position>, side: Side, size: Decimal) -> PositionEffect {
    let Some(position) = before else {
        return PositionEffect::Opens;
    };
    if side != position.side.closing_side() {
        return PositionEffect::Increases;
    }
    match size.cmp(&position.size) {
        std::cmp::Ordering::Less => PositionEffect::Reduces,
        std::cmp::Ordering::Equal => PositionEffect::Closes,
        std::cmp::Ordering::Greater => PositionEffect::Flips,
    }
}

/// Why an order of `side` and `size` could not reduce the position `before` it, if it could not.
pub fn reduce_problem(
    before: Option<&Position>,
    side: Side,
    size: Decimal,
) -> Option<ReduceProblem> {
    let position = match before {
        Some(position) => position,
        None => return Some(ReduceProblem::NoPosition),
    };
    match effect_of(before, side, size) {
        PositionEffect::Reduces | PositionEffect::Closes => None,
        PositionEffect::Flips => Some(ReduceProblem::TooLarge {
            open: position.size,
        }),
        PositionEffect::Opens | PositionEffect::Increases => Some(ReduceProblem::SameSide),
    }
}

/// What is said of an order that [`lacks_reduce_only`].
pub const NOT_REDUCE_ONLY: &str = "This order would only make your position smaller, so it has to be reduce only: should the position be gone a moment before, it would open one the other way.";

/// Whether an order that trades at once would only make a position smaller and does not say so to
/// the exchange. Nothing is gained by that, and if the position is closed in the same moment it opens
/// one. An order that waits is left to the user: it can be meant to open one later.
pub fn lacks_reduce_only(draft: &OrderDraft, effect: PositionEffect) -> bool {
    !draft.reduce_only
        && draft.trades_at_once()
        && matches!(effect, PositionEffect::Reduces | PositionEffect::Closes)
}

/// Whether a listed order closes a position.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Closes {
    /// It can do nothing but make it smaller.
    Yes,
    /// It is about something else, or can do more than that: one that is not reduce only opens a
    /// position once this one is gone.
    No,
    /// It is on the side that would close it, and the venue does not say whether it is for that.
    NotKnown,
}

impl LiveOrder {
    /// Whether this order closes `position`, whole or in part, when it trades. That says nothing
    /// about the kind of order or whether it still waits.
    pub fn closes(&self, position: &Position) -> Closes {
        if self.product != position.product || self.side != position.side.closing_side() {
            return Closes::No;
        }
        match self.acts_on {
            ActsOn::NotStated => Closes::NotKnown,
            ActsOn::Market { reduce_only: true } => Closes::Yes,
            ActsOn::Market { reduce_only: false } => Closes::No,
            ActsOn::Leg(side) if side == position.side => Closes::Yes,
            ActsOn::Leg(_) => Closes::No,
        }
    }
}

/// What an order does to the position in its market, as the exchange stands when it is asked.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PositionPreview {
    /// The position before the order: its side and size. `None` when there is none.
    pub before: Option<(PositionSide, Decimal)>,
    /// What the order does if all of it trades. It belongs in
    /// [`Approved`](super::types::Approved) of the order that is sent.
    pub effect: PositionEffect,
    /// The order's size at the price it is expected to trade at.
    pub notional: Option<Decimal>,
    /// The leverage and margin mode in force in this market now; the order does not change them.
    /// `None` when they could not be read, which is an error for an order that opens anything. They
    /// belong in [`Approved`](super::types::Approved) of the order that is sent.
    pub terms: Option<MarginTerms>,
    /// The margin that the part of the order that opens needs, by the exchange's own rule. `None`
    /// when nothing is opened or the figures for it are not stated.
    pub margin: Option<Decimal>,
    /// The asset margin and notional are counted in.
    pub settle_asset: String,
}

/// The leverage and margin mode of a market.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MarginTerms {
    pub leverage: u32,
    pub mode: MarginMode,
}

impl fmt::Display for MarginTerms {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mode = match self.mode {
            MarginMode::Cross => "cross",
            MarginMode::Isolated => "isolated",
        };
        write!(f, "{}x {mode}", self.leverage)
    }
}

/// How one market is margined on this account, as the exchange states it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MarketMargin {
    pub product: ProductId,
    /// What is in force now.
    pub terms: MarginTerms,
    pub max_leverage: u32,
    /// The modes this market allows, never empty.
    pub modes: Vec<MarginMode>,
    pub mark_price: Option<Decimal>,
    /// The largest orders the account's margin allows here, one for each side, the smaller first:
    /// an exchange may not say which is which.
    pub max_order: Option<(Decimal, Decimal)>,
    pub settle_asset: String,
}

/// A change of a market's leverage or margin mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LeverageChange {
    /// What the user saw in force and decided to change. If something else is in force by now,
    /// nothing is sent.
    pub from: MarginTerms,
    pub to: MarginTerms,
}

/// Why a change of leverage cannot be asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeverageProblem {
    Unchanged,
    OutOfRange {
        max: u32,
    },
    ModeNotAllowed(MarginMode),
    /// Something else is in force than the user saw.
    Outdated(MarginTerms),
}

impl fmt::Display for LeverageProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unchanged => f.write_str("That is what is in force already."),
            Self::OutOfRange { max } => write!(
                f,
                "Leverage in this market is a whole number from 1 to {max}."
            ),
            Self::ModeNotAllowed(MarginMode::Cross) => {
                f.write_str("This market allows isolated margin only.")
            }
            Self::ModeNotAllowed(MarginMode::Isolated) => {
                f.write_str("This market allows cross margin only.")
            }
            Self::Outdated(now) => write!(
                f,
                "The leverage changed since you looked: it is {}x now. Check it again.",
                now.leverage
            ),
        }
    }
}

impl MarketMargin {
    /// What is wrong with `change` in this market, if anything.
    pub fn problem_with(&self, change: &LeverageChange) -> Option<LeverageProblem> {
        if change.from != self.terms {
            Some(LeverageProblem::Outdated(self.terms))
        } else if change.to == self.terms {
            Some(LeverageProblem::Unchanged)
        } else if !(1..=self.max_leverage).contains(&change.to.leverage) {
            Some(LeverageProblem::OutOfRange {
                max: self.max_leverage,
            })
        } else if !self.modes.contains(&change.to.mode) {
            Some(LeverageProblem::ModeNotAllowed(change.to.mode))
        } else {
            None
        }
    }
}

/// The money behind the positions that settle in one asset.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MarginSummary {
    pub account: AccountId,
    pub asset: String,
    pub wallet_balance: Option<Decimal>,
    /// The wallet balance with unrealized profit or loss.
    pub equity: Option<Decimal>,
    pub available_margin: Option<Decimal>,
    pub used_margin: Option<Decimal>,
    pub unrealized_pnl: Option<Decimal>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::test_support::d;
    use crate::model::types::{OrderKind, OrderSize};

    fn position(side: PositionSide, size: &str) -> Position {
        Position {
            account: AccountId::new("a"),
            id: None,
            product: ProductId::new("BTC"),
            side,
            size: d(size),
            closable_size: None,
            entry_price: d("100"),
            mark_price: None,
            liquidation_price: None,
            leverage: None,
            margin_mode: None,
            margin: None,
            unrealized_pnl: None,
            realized_pnl: None,
            settle_asset: "USDC".to_owned(),
        }
    }

    #[test]
    fn an_order_does_one_of_five_things_to_a_position() {
        use PositionEffect::{Closes, Flips, Increases, Opens, Reduces};
        let long = position(PositionSide::Long, "2");
        let short = position(PositionSide::Short, "2");
        for (before, side, size, effect) in [
            (None, Side::Buy, "1", Opens),
            (None, Side::Sell, "1", Opens),
            (Some(&long), Side::Buy, "9", Increases),
            (Some(&long), Side::Sell, "1", Reduces),
            (Some(&long), Side::Sell, "2.0", Closes),
            (Some(&long), Side::Sell, "2.1", Flips),
            (Some(&short), Side::Sell, "1", Increases),
            (Some(&short), Side::Buy, "2", Closes),
            (Some(&short), Side::Buy, "3", Flips),
        ] {
            assert_eq!(effect_of(before, side, d(size)), effect, "{side:?} {size}");
        }
    }

    /// Only what is over at once: an order that waits can be meant to open a position later.
    #[test]
    fn a_close_at_once_has_to_say_that_it_only_closes() {
        use crate::model::types::{OrderKind, OrderSize, TimeInForce};
        let limit = |tif| OrderKind::Limit {
            base_size: d("1"),
            price: d("100"),
            tif,
            post_only: false,
        };
        let market = OrderKind::Market {
            size: OrderSize::Base(d("1")),
        };
        let lacks = |kind: &OrderKind, reduce_only, effect| {
            let draft = OrderDraft {
                product: ProductId::new("BTC"),
                side: Side::Sell,
                kind: kind.clone(),
                approved: Default::default(),
                reduce_only,
            };
            lacks_reduce_only(&draft, effect)
        };
        for (kind, at_once) in [
            (market, true),
            (limit(TimeInForce::ImmediateOrCancel), true),
            (limit(TimeInForce::FillOrKill), true),
            (limit(TimeInForce::GoodTilCancelled), false),
            (limit(TimeInForce::Day), false),
        ] {
            for effect in [PositionEffect::Reduces, PositionEffect::Closes] {
                assert_eq!(lacks(&kind, false, effect), at_once, "{kind:?}");
                assert!(!lacks(&kind, true, effect), "{kind:?}");
            }
            for effect in [
                PositionEffect::Opens,
                PositionEffect::Increases,
                PositionEffect::Flips,
            ] {
                assert!(!lacks(&kind, false, effect), "{kind:?}");
            }
        }
    }

    #[test]
    fn whether_a_listed_order_closes_a_position_is_the_venues_to_say() {
        use crate::model::edit::tests::order as an_order;
        let long = position(PositionSide::Long, "2");
        let short = position(PositionSide::Short, "2");
        let order = |side, acts_on| LiveOrder {
            product: ProductId::new("BTC"),
            side,
            acts_on,
            ..an_order()
        };
        let one_way = |reduce_only| ActsOn::Market { reduce_only };
        let (of_long, of_short) = (
            ActsOn::Leg(PositionSide::Long),
            ActsOn::Leg(PositionSide::Short),
        );
        for (side, acts_on, closes_long, closes_short) in [
            (Side::Sell, one_way(true), Closes::Yes, Closes::No),
            (Side::Buy, one_way(true), Closes::No, Closes::Yes),
            // It can open a short once the long is gone.
            (Side::Sell, one_way(false), Closes::No, Closes::No),
            // Hedge mode: a sell for the short opens more of it and leaves the long alone.
            (Side::Sell, of_long, Closes::Yes, Closes::No),
            (Side::Sell, of_short, Closes::No, Closes::No),
            (Side::Buy, of_short, Closes::No, Closes::Yes),
            (Side::Buy, of_long, Closes::No, Closes::No),
            // A buy cannot close a long whatever is not said.
            (Side::Sell, ActsOn::NotStated, Closes::NotKnown, Closes::No),
            (Side::Buy, ActsOn::NotStated, Closes::No, Closes::NotKnown),
        ] {
            let order = order(side, acts_on);
            assert_eq!(order.closes(&long), closes_long, "{side:?} {acts_on:?}");
            assert_eq!(order.closes(&short), closes_short, "{side:?} {acts_on:?}");
        }
        let elsewhere = Position {
            product: ProductId::new("ETH"),
            ..long
        };
        assert_eq!(order(Side::Sell, of_long).closes(&elsewhere), Closes::No);
    }

    #[test]
    fn a_reducing_order_needs_an_opposite_position_at_least_as_large() {
        let long = position(PositionSide::Long, "2");
        let problem = |before, side, size: &str| reduce_problem(before, side, d(size));
        assert_eq!(problem(Some(&long), Side::Sell, "2"), None);
        assert_eq!(problem(Some(&long), Side::Sell, "0.5"), None);
        assert_eq!(
            problem(Some(&long), Side::Sell, "2.5"),
            Some(ReduceProblem::TooLarge { open: d("2") })
        );
        assert_eq!(
            problem(Some(&long), Side::Buy, "1"),
            Some(ReduceProblem::SameSide)
        );
        assert_eq!(
            problem(None, Side::Sell, "1"),
            Some(ReduceProblem::NoPosition)
        );
    }

    #[test]
    fn with_a_long_and_a_short_open_the_order_names_its_leg() {
        let both = [
            position(PositionSide::Long, "2"),
            position(PositionSide::Short, "5"),
        ];
        let draft = |side, reduce_only| OrderDraft {
            product: ProductId::new("BTC"),
            side,
            kind: OrderKind::Market {
                size: OrderSize::Base(d("1")),
            },
            reduce_only,
            approved: Default::default(),
        };
        let size = |draft: &OrderDraft, open: &[Position]| position_of(draft, open).map(|p| p.size);
        assert_eq!(size(&draft(Side::Sell, true), &both), Some(d("2")));
        assert_eq!(size(&draft(Side::Sell, false), &both), Some(d("5")));
        assert_eq!(size(&draft(Side::Buy, true), &both), Some(d("5")));
        // One position: a sell is about it, whatever its side.
        assert_eq!(size(&draft(Side::Sell, false), &both[..1]), Some(d("2")));
        let mut elsewhere = draft(Side::Sell, true);
        elsewhere.product = ProductId::new("ETH");
        assert_eq!(size(&elsewhere, &both), None);
    }

    #[test]
    fn a_change_of_leverage_must_be_possible_and_be_about_what_was_seen() {
        let terms = |leverage, mode| MarginTerms { leverage, mode };
        let margin = MarketMargin {
            product: ProductId::new("BTC"),
            terms: terms(5, MarginMode::Isolated),
            max_leverage: 20,
            modes: vec![MarginMode::Isolated],
            mark_price: None,
            max_order: None,
            settle_asset: "USDC".to_owned(),
        };
        let problem = |from, to| margin.problem_with(&LeverageChange { from, to });
        let now = margin.terms;
        assert_eq!(problem(now, terms(20, MarginMode::Isolated)), None);
        assert_eq!(problem(now, now), Some(LeverageProblem::Unchanged));
        for leverage in [0, 21] {
            assert_eq!(
                problem(now, terms(leverage, MarginMode::Isolated)),
                Some(LeverageProblem::OutOfRange { max: 20 })
            );
        }
        assert_eq!(
            problem(now, terms(5, MarginMode::Cross)),
            Some(LeverageProblem::ModeNotAllowed(MarginMode::Cross))
        );
        let seen = terms(3, MarginMode::Isolated);
        assert_eq!(
            problem(seen, terms(10, MarginMode::Isolated)),
            Some(LeverageProblem::Outdated(now))
        );
    }
}
