//! Open positions and margin, for venues that trade derivatives.
//!
//! Every number here is the venue's own. A value it did not send is `None` and is shown as
//! unknown: a liquidation price, a margin or a profit is never worked out here, because each
//! venue's formula differs and a wrong liquidation price is worse than none.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::types::{AccountId, ProductId};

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
/// long and a short in one market at the same time. A venue that keeps every trade open on its own
/// lists one per trade, told apart by id.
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
