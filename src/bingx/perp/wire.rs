//! The JSON shapes of BingX's perpetual futures endpoints, from the swap pages of BingX's
//! `api-ai-skills` repository (read 2026-12-27). The public ones were also read from the
//! service on 2026-12-28. **None was read with a key**, so they are
//! tolerant about what may be missing and strict about what must not be guessed.

use serde::Deserialize;

use crate::bingx::wire::text;

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PositionDto {
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(deserialize_with = "text")]
    pub position_id: String,
    /// `LONG`, `SHORT`, or `BOTH` in one-way mode, where the amount's sign says which.
    #[serde(deserialize_with = "text")]
    pub position_side: String,
    #[serde(deserialize_with = "text")]
    pub isolated: String,
    #[serde(deserialize_with = "text")]
    pub position_amt: String,
    #[serde(deserialize_with = "text")]
    pub available_amt: String,
    #[serde(deserialize_with = "text")]
    pub unrealized_profit: String,
    #[serde(deserialize_with = "text", rename = "realisedProfit")]
    pub realised_profit: String,
    #[serde(deserialize_with = "text")]
    pub initial_margin: String,
    /// A JSON number.
    #[serde(deserialize_with = "text")]
    pub liquidation_price: String,
    #[serde(deserialize_with = "text")]
    pub avg_price: String,
    #[serde(deserialize_with = "text")]
    pub leverage: String,
    #[serde(deserialize_with = "text")]
    pub mark_price: String,
    #[serde(deserialize_with = "text")]
    pub currency: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MarginDto {
    #[serde(deserialize_with = "text")]
    pub asset: String,
    #[serde(deserialize_with = "text")]
    pub balance: String,
    #[serde(deserialize_with = "text")]
    pub equity: String,
    #[serde(deserialize_with = "text")]
    pub unrealized_profit: String,
    #[serde(deserialize_with = "text")]
    pub available_margin: String,
    #[serde(deserialize_with = "text")]
    pub used_margin: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContractDto {
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(deserialize_with = "text")]
    pub quantity_precision: String,
    #[serde(deserialize_with = "text")]
    pub price_precision: String,
    #[serde(deserialize_with = "text")]
    pub trade_min_quantity: String,
    #[serde(deserialize_with = "text", rename = "tradeMinUSDT")]
    pub trade_min_usdt: String,
    /// `1` active, `0` offline.
    #[serde(deserialize_with = "text")]
    pub status: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MarkDto {
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(deserialize_with = "text")]
    pub mark_price: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BookDto {
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    /// The one list here that writes its names with underscores, as read from the public
    /// service on 2026-12-28.
    #[serde(deserialize_with = "text", rename = "bid_price")]
    pub bid_price: String,
    #[serde(deserialize_with = "text", rename = "ask_price")]
    pub ask_price: String,
    #[serde(deserialize_with = "text")]
    pub time: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SwapOrderDto {
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(deserialize_with = "text")]
    pub order_id: String,
    #[serde(deserialize_with = "text", rename = "clientOrderId")]
    pub client_order_id: String,
    #[serde(deserialize_with = "text")]
    pub side: String,
    /// `LONG` or `SHORT` in hedge mode, `BOTH` in one-way mode.
    #[serde(deserialize_with = "text")]
    pub position_side: String,
    /// In one-way mode. The reference's list of an order's fields leaves it out, and says elsewhere
    /// that the endpoints may disagree about it: without it an order says nothing of the kind.
    #[serde(deserialize_with = "text")]
    pub reduce_only: String,
    #[serde(rename = "type", deserialize_with = "text")]
    pub kind: String,
    #[serde(deserialize_with = "text")]
    pub status: String,
    #[serde(deserialize_with = "text")]
    pub price: String,
    #[serde(deserialize_with = "text")]
    pub stop_price: String,
    #[serde(deserialize_with = "text")]
    pub orig_qty: String,
    #[serde(deserialize_with = "text")]
    pub executed_qty: String,
    #[serde(deserialize_with = "text")]
    pub avg_price: String,
    #[serde(deserialize_with = "text")]
    pub cum_quote: String,
    #[serde(deserialize_with = "text")]
    pub commission: String,
    #[serde(deserialize_with = "text")]
    pub time: String,
    #[serde(deserialize_with = "text")]
    pub update_time: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SwapFillDto {
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(deserialize_with = "text")]
    pub trade_id: String,
    #[serde(deserialize_with = "text")]
    pub order_id: String,
    #[serde(deserialize_with = "text")]
    pub side: String,
    #[serde(deserialize_with = "text")]
    pub price: String,
    #[serde(deserialize_with = "text")]
    pub qty: String,
    #[serde(deserialize_with = "text")]
    pub volume: String,
    #[serde(deserialize_with = "text")]
    pub commission: String,
    #[serde(deserialize_with = "text")]
    pub role: String,
    #[serde(deserialize_with = "text")]
    pub filled_time: String,
    #[serde(deserialize_with = "text")]
    pub filled_tm: String,
}
