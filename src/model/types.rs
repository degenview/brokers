//! The venue-neutral trading vocabulary. Every price, size and fee is a [`Decimal`]: an exchange
//! sends them as strings and an order must go back out with exactly the digits the user confirmed.
//!
//! Identifiers are the broker's own strings and are never rewritten (`BTC-USD` stays `BTC-USD`).

use std::fmt;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::position::{MarginTerms, PositionSide};
use crate::error::BrokerError;
use crate::registry;

/// Which broker. Interned: the only values are the ones a [`crate::Broker`] in the registry
/// declares, so comparing is a pointer-sized copy and a stored id that no longer exists fails to
/// load instead of becoming a broker nobody can talk to.
#[derive(Clone, Copy, Eq, Hash, PartialEq, PartialOrd, Ord)]
pub struct BrokerId(&'static str);

impl BrokerId {
    /// For a broker's own descriptor. Ids are lower-case ASCII (`acme`).
    pub const fn new(id: &'static str) -> Self {
        Self(id)
    }

    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl fmt::Debug for BrokerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl fmt::Display for BrokerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl Serialize for BrokerId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0)
    }
}

impl<'de> Deserialize<'de> for BrokerId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        registry::id_for(&text)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown broker `{text}`")))
    }
}

macro_rules! string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Debug, Default, Eq, Hash, PartialEq, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }
    };
}

string_id! {
    /// A tradable market in the broker's own spelling (`BTC-USD`).
    ProductId
}
string_id! {
    /// The broker's id for an order.
    OrderId
}
string_id! {
    /// The id we chose for an order before sending it. It is how an order whose submission outcome
    /// is unknown is found again.
    ClientOrderId
}
string_id! {
    /// A portfolio, sub-account or account at the broker.
    AccountId
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn opposite(self) -> Self {
        match self {
            Self::Buy => Self::Sell,
            Self::Sell => Self::Buy,
        }
    }
}

/// A size is stated in the base asset (0.01 BTC) or the quote asset (25 USD). Never both.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum OrderSize {
    Base(Decimal),
    Quote(Decimal),
}

impl OrderSize {
    pub fn amount(self) -> Decimal {
        match self {
            Self::Base(value) | Self::Quote(value) => value,
        }
    }
}

/// How long an order stays working.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TimeInForce {
    /// Until the end of the trading session in which it is placed (a stock exchange's day). An
    /// order placed while the market is shut waits for the next session.
    Day,
    GoodTilCancelled,
    /// Until this instant (milliseconds since the Unix epoch).
    GoodTilDate(i64),
    ImmediateOrCancel,
    FillOrKill,
}

impl TimeInForce {
    pub fn kind(self) -> TifKind {
        match self {
            Self::Day => TifKind::Day,
            Self::GoodTilCancelled => TifKind::GoodTilCancelled,
            Self::GoodTilDate(_) => TifKind::GoodTilDate,
            Self::ImmediateOrCancel => TifKind::ImmediateOrCancel,
            Self::FillOrKill => TifKind::FillOrKill,
        }
    }
}

/// [`TimeInForce`] without its payload, for capability lists.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum TifKind {
    Day,
    GoodTilCancelled,
    GoodTilDate,
    ImmediateOrCancel,
    FillOrKill,
}

/// The kinds of order a user can ask for.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum OrderType {
    Market,
    Limit,
    /// A limit order that rests until the stop price trades. Spot venues rarely have a plain
    /// stop-market, so "stop" always means this.
    StopLimit,
    /// A market order sent when the stop price trades: a stop loss on a derivatives venue. Placed
    /// only on a position ([`OrderKind::Trigger`]).
    StopMarket,
    /// A limit order sent when the price reaches the target. Shown, not placed.
    TakeProfit,
    /// A market order sent when the price reaches the target. Placed only on a position
    /// ([`OrderKind::Trigger`]).
    TakeProfitMarket,
    /// A kind this crate can show and cancel but not create or edit (a bracket or TWAP placed in
    /// the broker's own app, say).
    Other,
}

/// Which way price must move through the stop to trigger it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum StopDirection {
    /// Triggers when price rises to or through the stop.
    Up,
    /// Triggers when price falls to or through the stop.
    Down,
}

impl StopDirection {
    /// The direction a stop-limit has when it protects against a move the wrong way: a sell stop
    /// below the market triggers downward, a buy stop above it upward. Derived from the draft
    /// rather than asked for, but shown to the user.
    pub fn for_stop(side: Side, stop: Decimal, reference: Decimal) -> Self {
        match side {
            Side::Sell if stop <= reference => Self::Down,
            Side::Sell => Self::Up,
            Side::Buy if stop >= reference => Self::Up,
            Side::Buy => Self::Down,
        }
    }
}

/// What a user is asking the broker to do. Built by a ticket, checked by
/// [`crate::validate::validate_draft`], translated by an adapter.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OrderDraft {
    pub product: ProductId,
    pub side: Side,
    pub kind: OrderKind,
    /// The order may only make a position smaller. The exchange enforces it when the order trades,
    /// so such an order never opens a position, whatever happened in between.
    #[serde(default)]
    pub reduce_only: bool,
    /// What the preview said and the user agreed to. Empty in an order nobody previewed, and in a
    /// record written before there was such a thing.
    #[serde(default)]
    pub approved: Approved,
}

/// What a user was told about an order and agreed to. The order is sent only within it: if the
/// market has moved so that it would do something else, nothing is sent and the user is asked again.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Approved {
    /// The worst price a market order may trade at ([`OrderPreview::worst_price`]).
    ///
    /// [`OrderPreview::worst_price`]: crate::model::orders::OrderPreview::worst_price
    pub worst_price: Option<Decimal>,
    /// What the order does to the position in its market
    /// ([`OrderPreview::position`](crate::model::orders::OrderPreview::position)).
    #[serde(default)]
    pub effect: Option<PositionEffect>,
    /// The size of the position there was. An order that closes it and opens one the other way opens
    /// more when this has become smaller, which takes more margin than was shown.
    #[serde(default)]
    pub held: Option<Decimal>,
    /// The leverage and margin mode the market had then. An order that opens or increases a
    /// position is sent only if they are still in force, and not at all without them.
    #[serde(default)]
    pub margin: Option<MarginTerms>,
}

/// What an order does to the position in its market.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum PositionEffect {
    /// There is no position; the order makes one.
    Opens,
    Increases,
    Reduces,
    /// The order is as large as the opposite position.
    Closes,
    /// The order is larger than the opposite position: it closes it and opens one the other way.
    Flips,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum OrderKind {
    /// Executes at the best available price now.
    Market { size: OrderSize },
    Limit {
        base_size: Decimal,
        price: Decimal,
        tif: TimeInForce,
        post_only: bool,
    },
    StopLimit {
        base_size: Decimal,
        stop_price: Decimal,
        limit_price: Decimal,
        direction: StopDirection,
        tif: TimeInForce,
    },
    /// A market order that waits for the price and then makes a position smaller: its stop loss or
    /// its take profit. Only ever reduce only.
    Trigger {
        base_size: Decimal,
        trigger_price: Decimal,
        role: TriggerRole,
    },
}

/// Which of a position's two protections a trigger is.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum TriggerRole {
    StopLoss,
    TakeProfit,
}

impl TriggerRole {
    /// Which way the price must move to set off a trigger that closes with an order of `side`.
    pub fn direction(self, side: Side) -> StopDirection {
        match (self, side) {
            // A sell closes a long: its loss is below, its profit above. A buy the other way.
            (Self::StopLoss, Side::Sell) | (Self::TakeProfit, Side::Buy) => StopDirection::Down,
            (Self::StopLoss, Side::Buy) | (Self::TakeProfit, Side::Sell) => StopDirection::Up,
        }
    }
}

impl OrderDraft {
    /// The position the order is about where a market can hold a long and a short at once (hedge
    /// mode): the side and whether it may only reduce name it. In one-way mode there is only one.
    pub fn leg(&self) -> PositionSide {
        match (self.side, self.reduce_only) {
            (Side::Buy, false) | (Side::Sell, true) => PositionSide::Long,
            (Side::Sell, false) | (Side::Buy, true) => PositionSide::Short,
        }
    }

    /// The refusal of an adapter whose markets have no positions, for an order that protects one.
    pub fn needs_a_position() -> BrokerError {
        BrokerError::unsupported(
            "There are no positions in this market, so there is none to protect.",
        )
    }

    /// Whether the order trades at once or not at all, and never waits.
    pub fn trades_at_once(&self) -> bool {
        match self.kind {
            OrderKind::Market { .. } => true,
            OrderKind::Limit { tif, .. } => {
                matches!(
                    tif,
                    TimeInForce::ImmediateOrCancel | TimeInForce::FillOrKill
                )
            }
            OrderKind::StopLimit { .. } | OrderKind::Trigger { .. } => false,
        }
    }

    pub fn order_type(&self) -> OrderType {
        match self.kind {
            OrderKind::Market { .. } => OrderType::Market,
            OrderKind::Limit { .. } => OrderType::Limit,
            OrderKind::StopLimit { .. } => OrderType::StopLimit,
            OrderKind::Trigger { role, .. } => match role {
                TriggerRole::StopLoss => OrderType::StopMarket,
                TriggerRole::TakeProfit => OrderType::TakeProfitMarket,
            },
        }
    }

    /// The price that decides notional for a limit-style order; `None` for a market order, one that
    /// waits for its trigger included.
    pub fn working_price(&self) -> Option<Decimal> {
        match self.kind {
            OrderKind::Market { .. } | OrderKind::Trigger { .. } => None,
            OrderKind::Limit { price, .. } => Some(price),
            OrderKind::StopLimit { limit_price, .. } => Some(limit_price),
        }
    }

    pub fn base_size(&self) -> Option<Decimal> {
        match self.kind {
            OrderKind::Market {
                size: OrderSize::Base(size),
            }
            | OrderKind::Limit {
                base_size: size, ..
            }
            | OrderKind::StopLimit {
                base_size: size, ..
            }
            | OrderKind::Trigger {
                base_size: size, ..
            } => Some(size),
            OrderKind::Market {
                size: OrderSize::Quote(_),
            } => None,
        }
    }
}

/// The broker's order lifecycle, as the broker reports it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum OrderStatus {
    /// Accepted but not yet working.
    Pending,
    Open,
    /// A cancel was accepted and is being processed. The order can still fill.
    CancelQueued,
    /// An edit was accepted and is being processed. The order can still fill at its old terms.
    EditQueued,
    Filled,
    Cancelled,
    Expired,
    Failed,
    /// The broker sent a status this crate does not know. Treated as non-terminal.
    Unknown,
}

impl OrderStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Filled | Self::Cancelled | Self::Expired | Self::Failed
        )
    }

    /// Whether the order may still trade.
    pub fn is_working(self) -> bool {
        matches!(
            self,
            Self::Pending | Self::Open | Self::CancelQueued | Self::EditQueued | Self::Unknown
        )
    }

    /// How far along the lifecycle a status is, so an old update never undoes a newer one.
    /// Terminal states outrank everything.
    pub fn rank(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Pending => 1,
            Self::Open => 2,
            Self::EditQueued => 3,
            Self::CancelQueued => 4,
            Self::Filled | Self::Cancelled | Self::Expired | Self::Failed => 10,
        }
    }
}

/// An order as the broker reports it. Authoritative: nothing local edits one of these.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LiveOrder {
    pub id: OrderId,
    pub client_id: Option<ClientOrderId>,
    pub product: ProductId,
    pub side: Side,
    pub order_type: OrderType,
    pub status: OrderStatus,
    pub tif: Option<TimeInForce>,
    /// The size as it was asked for, in the unit it was asked in.
    pub size: Option<OrderSize>,
    pub limit_price: Option<Decimal>,
    pub stop_price: Option<Decimal>,
    pub stop_direction: Option<StopDirection>,
    pub post_only: bool,
    /// Base amount filled so far.
    pub filled_size: Decimal,
    /// Quote value filled so far.
    pub filled_value: Decimal,
    pub average_price: Option<Decimal>,
    pub fees: Decimal,
    pub created_ms: Option<i64>,
    pub updated_ms: Option<i64>,
    /// The broker's reason when it refused or cancelled the order, in its words.
    pub reason: Option<String>,
    /// Whether the stop of a stop-limit has triggered.
    pub stop_triggered: bool,
    /// What the venue says about the position it is for. Ask [`LiveOrder::closes`].
    #[serde(default)]
    pub acts_on: ActsOn,
}

/// What an order says about the position it works on, as the venue lists it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum ActsOn {
    /// The venue does not say, or the market has no positions.
    #[default]
    NotStated,
    /// One-way mode: the market's only position, whichever side it is on.
    Market {
        /// It may only make that position smaller.
        reduce_only: bool,
    },
    /// Hedge mode: this side's position, whatever the other side holds. An order on the position's
    /// own side makes it larger, one on the other side only makes it smaller.
    Leg(PositionSide),
}

/// The [`LiveOrder::reason`] of an order that ended because the broker replaced it with another
/// (an edit made by cancelling and re-creating atomically). It is not a cancellation the user
/// asked for, so it raises no "cancelled" notice.
pub const REPLACED_REASON: &str = "Replaced by an edit.";

impl LiveOrder {
    /// Whether this order ended by being replaced under a new id (see [`REPLACED_REASON`]).
    pub fn was_replaced(&self) -> bool {
        self.reason.as_deref() == Some(REPLACED_REASON)
    }

    /// Base amount still to fill, when the order was sized in base. A quote-sized order has no
    /// remaining base until it has filled, so it is `None`.
    pub fn remaining_base(&self) -> Option<Decimal> {
        match self.size? {
            OrderSize::Base(size) => Some((size - self.filled_size).max(Decimal::ZERO)),
            OrderSize::Quote(_) => None,
        }
    }

    /// The price an order line sits at: a stop-limit rests at its stop until it triggers.
    pub fn marker_price(&self) -> Option<Decimal> {
        match self.order_type {
            OrderType::StopLimit
            | OrderType::StopMarket
            | OrderType::TakeProfit
            | OrderType::TakeProfitMarket
                if !self.stop_triggered =>
            {
                self.stop_price.or(self.limit_price)
            }
            _ => self.limit_price.or(self.stop_price),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Liquidity {
    Maker,
    Taker,
}

/// Why a trade happened.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum FillCause {
    /// An order of the account's.
    #[default]
    Order,
    /// The exchange closed the position, or part of it, for want of margin.
    Liquidation,
    /// The exchange closed a position in profit against an insolvent account's
    /// (auto-deleveraging).
    AutoDeleveraging,
}

/// One execution.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LiveFill {
    /// The broker's id for this execution; unique per fill.
    pub id: String,
    pub order_id: OrderId,
    pub product: ProductId,
    pub side: Side,
    pub price: Decimal,
    /// Base amount.
    pub size: Decimal,
    pub fee: Decimal,
    pub liquidity: Option<Liquidity>,
    pub time_ms: i64,
    /// Whether an order of the account's made it or the exchange did.
    #[serde(default)]
    pub cause: FillCause,
}

/// A holding. `available + held` is the total; held is committed to open orders.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Balance {
    pub account: AccountId,
    /// The asset's ticker as the broker spells it (`BTC`, `USD`).
    pub asset: String,
    pub available: Decimal,
    pub held: Decimal,
}

impl Balance {
    pub fn total(&self) -> Decimal {
        self.available + self.held
    }
}

/// What kind of account this is. Only `Spot` is implemented; margin and derivatives will bring
/// their own position and margin models rather than reuse spot balances.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AccountKind {
    Spot,
    Margin,
    Derivatives,
}

/// One account at a broker: a portfolio, a sub-account, or the account itself.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AccountRef {
    pub id: AccountId,
    pub label: String,
    pub kind: AccountKind,
}

/// What a credential may do, as far as the broker will say.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Permissions {
    pub can_view: bool,
    pub can_trade: bool,
    /// The venue does not say what a credential may trade, so `can_trade` only means that nothing
    /// is known to forbid it: the venue refuses an order from a key that may not place one. An
    /// application must not tell the user that such a key is allowed to.
    pub trade_unstated: bool,
    /// Whether the credential could move funds. DegenView never does, so a `true` here is a
    /// warning to the user, not a feature.
    pub can_transfer: bool,
}

/// Rules a product can carry that limit what may be placed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Restrictions {
    pub trading_disabled: bool,
    pub cancel_only: bool,
    pub limit_only: bool,
    pub post_only: bool,
    pub auction_mode: bool,
    /// Visible but not tradable by this account (region, eligibility).
    pub view_only: bool,
    pub offline: bool,
}

impl Restrictions {
    /// Why nothing can be placed, or `None` when something can.
    pub fn blocked_reason(&self) -> Option<&'static str> {
        if self.offline {
            Some("This market is offline.")
        } else if self.trading_disabled {
            Some("Trading is disabled for this market.")
        } else if self.view_only {
            Some("This account can view this market but not trade it.")
        } else if self.cancel_only {
            Some("This market only accepts cancellations right now.")
        } else if self.auction_mode {
            Some("This market is in an auction; orders are not accepted until it ends.")
        } else {
            None
        }
    }
}

/// A price rule stated in significant digits: a venue whose price step grows with the price. A
/// whole number is always a valid price, however many digits it has.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PriceFigures {
    /// The most significant digits a price with decimals may have.
    pub digits: u32,
    /// The smallest step there is, whatever the price.
    pub finest: Decimal,
}

impl PriceFigures {
    /// The step between valid prices at `price`.
    pub fn step_at(&self, price: Decimal) -> Decimal {
        if price <= Decimal::ZERO {
            return self.finest;
        }
        // The power of ten of the first digit: 0 for 1 to 9.99, -1 for 0.1 to 0.99.
        let mut power: i64 = 0;
        let mut head = price;
        while head >= Decimal::TEN {
            head /= Decimal::TEN;
            power += 1;
        }
        while head < Decimal::ONE {
            head *= Decimal::TEN;
            power -= 1;
        }
        let decimals = i64::from(self.digits) - 1 - power;
        match u32::try_from(decimals) {
            Ok(decimals) if decimals > 0 => {
                Decimal::new(1, decimals.min(Decimal::MAX_SCALE)).max(self.finest)
            }
            _ => Decimal::ONE.max(self.finest),
        }
    }
}

/// Everything needed to validate an order for one market, from the broker.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProductSpec {
    pub id: ProductId,
    pub base: String,
    pub quote: String,
    pub display_name: String,
    /// The step between valid prices. Where the step depends on the price (`price_figures`), the
    /// step near the market's own price or, when the list of markets does not say that price, the
    /// finest there is. It says how finely prices are written; what a price is checked against is
    /// [`Self::price_step_at`].
    pub price_increment: Decimal,
    /// The rule behind a step that depends on the price. `None` when every price is a multiple of
    /// `price_increment`.
    #[serde(default)]
    pub price_figures: Option<PriceFigures>,
    pub base_increment: Decimal,
    pub quote_increment: Decimal,
    pub base_min: Decimal,
    pub base_max: Option<Decimal>,
    pub quote_min: Decimal,
    pub quote_max: Option<Decimal>,
    pub restrictions: Restrictions,
    /// When this was read from the broker (milliseconds since the Unix epoch). A spec older than
    /// [`ProductSpec::STALE_AFTER_MS`] is not trusted for submission.
    pub fetched_ms: i64,
}

impl ProductSpec {
    /// How long a spec stays trustworthy for placing an order.
    pub const STALE_AFTER_MS: i64 = 10 * 60 * 1000;

    pub fn is_stale(&self, now_ms: i64) -> bool {
        now_ms.saturating_sub(self.fetched_ms) > Self::STALE_AFTER_MS
    }

    /// The step between valid prices at `price`: what a price is checked against.
    pub fn price_step_at(&self, price: Decimal) -> Decimal {
        self.price_figures
            .map_or(self.price_increment, |figures| figures.step_at(price))
    }
}

/// The best prices the broker would trade at right now.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Quote {
    pub bid: Option<Decimal>,
    pub ask: Option<Decimal>,
    pub last: Option<Decimal>,
    pub time_ms: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::test_support::d;

    #[test]
    fn terminal_statuses_outrank_working_ones() {
        assert!(OrderStatus::Filled.rank() > OrderStatus::CancelQueued.rank());
        assert!(OrderStatus::CancelQueued.rank() > OrderStatus::Open.rank());
        assert!(OrderStatus::Open.rank() > OrderStatus::Pending.rank());
        assert!(OrderStatus::Cancelled.is_terminal());
        assert!(!OrderStatus::CancelQueued.is_terminal());
        assert!(OrderStatus::CancelQueued.is_working());
    }

    /// Records of orders sent by an earlier version are still read after an update.
    #[test]
    fn a_draft_recorded_by_an_earlier_version_is_read() {
        let old = r#"{"product":"BTC-USD","side":"Buy","kind":{"Limit":{"base_size":"1",
            "price":"100","tif":"GoodTilCancelled","post_only":false}}}"#;
        let draft: OrderDraft = serde_json::from_str(old).unwrap();
        assert!(!draft.reduce_only);
        assert_eq!(draft.approved, Approved::default());
        let approved: Approved = serde_json::from_str(r#"{"worst_price":"5"}"#).unwrap();
        assert_eq!(
            (approved.worst_price, approved.effect),
            (Some(d("5")), None)
        );
    }

    #[test]
    fn an_orders_side_and_whether_it_only_reduces_name_the_leg() {
        for (side, reduce_only, leg) in [
            (Side::Buy, false, PositionSide::Long),
            (Side::Sell, true, PositionSide::Long),
            (Side::Sell, false, PositionSide::Short),
            (Side::Buy, true, PositionSide::Short),
        ] {
            let draft = OrderDraft {
                product: ProductId::new("X"),
                side,
                kind: OrderKind::Market {
                    size: OrderSize::Base(d("1")),
                },
                reduce_only,
                approved: Approved::default(),
            };
            assert_eq!(draft.leg(), leg, "{side:?} {reduce_only}");
        }
    }

    #[test]
    fn a_protection_waits_on_the_right_side_of_the_price() {
        use TriggerRole::{StopLoss, TakeProfit};
        // Closing a long is a sell, closing a short a buy.
        assert_eq!(StopLoss.direction(Side::Sell), StopDirection::Down);
        assert_eq!(TakeProfit.direction(Side::Sell), StopDirection::Up);
        assert_eq!(StopLoss.direction(Side::Buy), StopDirection::Up);
        assert_eq!(TakeProfit.direction(Side::Buy), StopDirection::Down);
    }

    #[test]
    fn a_price_step_in_significant_digits_grows_with_the_price() {
        let figures = PriceFigures {
            digits: 5,
            finest: d("0.000001"),
        };
        for (price, step) in [
            ("123456", "1"),
            ("99999.5", "1"),
            ("10000", "1"),
            ("9999.9", "0.1"),
            ("63.611", "0.001"),
            ("10", "0.001"),
            ("9.9999", "0.0001"),
            ("1", "0.0001"),
            ("0.070498", "0.000001"),
            // Below here the smallest step decides.
            ("0.001234", "0.000001"),
            ("0.0000000001", "0.000001"),
            ("0", "0.000001"),
            ("-3", "0.000001"),
        ] {
            assert_eq!(figures.step_at(d(price)), d(step), "{price}");
        }
        // A market of whole prices only.
        let whole = PriceFigures {
            digits: 5,
            finest: Decimal::ONE,
        };
        assert_eq!(whole.step_at(d("3.5")), Decimal::ONE);
        // The extremes of the type end.
        assert_eq!(figures.step_at(Decimal::MAX), Decimal::ONE);
        assert_eq!(figures.step_at(Decimal::new(1, 28)), d("0.000001"));
    }

    #[test]
    fn stop_direction_follows_side_and_reference() {
        let reference = d("100");
        assert_eq!(
            StopDirection::for_stop(Side::Sell, d("95"), reference),
            StopDirection::Down
        );
        assert_eq!(
            StopDirection::for_stop(Side::Sell, d("105"), reference),
            StopDirection::Up
        );
        assert_eq!(
            StopDirection::for_stop(Side::Buy, d("105"), reference),
            StopDirection::Up
        );
        assert_eq!(
            StopDirection::for_stop(Side::Buy, d("95"), reference),
            StopDirection::Down
        );
    }

    #[test]
    fn remaining_base_never_goes_negative_and_skips_quote_sized_orders() {
        let mut order = sample_order();
        order.size = Some(OrderSize::Base(d("1.0")));
        order.filled_size = d("0.25");
        assert_eq!(order.remaining_base(), Some(d("0.75")));
        order.filled_size = d("1.5");
        assert_eq!(order.remaining_base(), Some(Decimal::ZERO));
        order.size = Some(OrderSize::Quote(d("50")));
        assert_eq!(order.remaining_base(), None);
    }

    #[test]
    fn a_stop_limit_rests_at_its_stop_until_it_triggers() {
        let mut order = sample_order();
        order.order_type = OrderType::StopLimit;
        order.stop_price = Some(d("90"));
        order.limit_price = Some(d("89"));
        assert_eq!(order.marker_price(), Some(d("90")));
        order.stop_triggered = true;
        assert_eq!(order.marker_price(), Some(d("89")));
    }

    #[test]
    fn restrictions_explain_what_blocks_a_market() {
        assert_eq!(Restrictions::default().blocked_reason(), None);
        let cancel_only = Restrictions {
            cancel_only: true,
            ..Restrictions::default()
        };
        assert!(
            cancel_only
                .blocked_reason()
                .unwrap()
                .contains("cancellations")
        );
        // A market that only accepts limit orders is still tradable.
        let limit_only = Restrictions {
            limit_only: true,
            ..Restrictions::default()
        };
        assert_eq!(limit_only.blocked_reason(), None);
    }

    #[test]
    fn broker_ids_that_are_not_registered_do_not_deserialize() {
        let parsed: Result<BrokerId, _> = serde_json::from_str("\"no-such-broker\"");
        assert!(parsed.is_err());
    }

    fn sample_order() -> LiveOrder {
        LiveOrder {
            id: OrderId::new("o1"),
            client_id: None,
            product: ProductId::new("BTC-USD"),
            side: Side::Buy,
            order_type: OrderType::Limit,
            status: OrderStatus::Open,
            tif: Some(TimeInForce::GoodTilCancelled),
            size: Some(OrderSize::Base(d("1"))),
            limit_price: Some(d("100")),
            stop_price: None,
            stop_direction: None,
            post_only: false,
            filled_size: Decimal::ZERO,
            filled_value: Decimal::ZERO,
            average_price: None,
            fees: Decimal::ZERO,
            created_ms: None,
            updated_ms: None,
            reason: None,
            acts_on: Default::default(),
            stop_triggered: false,
        }
    }
}
