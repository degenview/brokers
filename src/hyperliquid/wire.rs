//! Hyperliquid's JSON shapes, from the info endpoint's reference and from public answers read on
//! 2026-12-29 (no key is needed to read any account).
//!
//! Amounts are text and become [`Decimal`] here. The fields an order or a trade cannot be
//! understood without are required, so a row that lacks one fails its list: left out quietly, a
//! resting order would look cancelled. Everything else may be missing.

use rust_decimal::Decimal;
use serde::Deserialize;

/// `spotMeta`: every token and every pair.
#[derive(Clone, Debug, Deserialize)]
pub struct SpotMetaDto {
    pub tokens: Vec<TokenDto>,
    pub universe: Vec<PairDto>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenDto {
    pub name: String,
    pub index: u64,
    pub sz_decimals: u32,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PairDto {
    /// `PURR/USDC`, or `@107` for a pair that has a number and no name.
    pub name: String,
    /// The base token's index and the quote token's.
    pub tokens: Vec<u64>,
    /// The pair's own number. Not its place in the list: numbers are missing from it.
    pub index: u64,
}

/// One entry of the second half of `spotMetaAndAssetCtxs`. It lists more than the pairs, in another
/// order, so it is matched by `coin`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpotContextDto {
    #[serde(default)]
    pub coin: String,
    #[serde(default)]
    pub mid_px: Option<Decimal>,
    #[serde(default)]
    pub mark_px: Option<Decimal>,
}

/// One perpetuals exchange of `allPerpMetas`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerpMetaDto {
    pub universe: Vec<PerpDto>,
    /// The index of the token its markets settle in.
    #[serde(default)]
    pub collateral_token: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerpDto {
    /// `BTC`, or `xyz:TSLA` for a market of a builder's exchange.
    pub name: String,
    pub sz_decimals: u32,
    #[serde(default)]
    pub is_delisted: bool,
    #[serde(default)]
    pub max_leverage: Option<u32>,
    #[serde(default)]
    pub only_isolated: bool,
    /// `strictIsolated` or `noCross` where cross margin is not allowed; otherwise absent.
    #[serde(default)]
    pub margin_mode: Option<String>,
}

/// One entry of `perpDexs`. The first, Hyperliquid's own, is null.
#[derive(Clone, Debug, Deserialize)]
pub struct PerpDexDto {
    pub name: String,
}

/// `activeAssetData`: how one perpetual is margined on an account, in every account mode.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetMarginDto {
    pub coin: String,
    pub leverage: LeverageDto,
    /// The largest orders the margin allows, one for each side. Which is which is not documented.
    #[serde(default)]
    pub max_trade_szs: Vec<Decimal>,
    #[serde(default)]
    pub mark_px: Option<Decimal>,
}

/// `spotClearinghouseState`.
#[derive(Clone, Debug, Deserialize)]
pub struct SpotStateDto {
    pub balances: Vec<SpotBalanceDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SpotBalanceDto {
    pub coin: String,
    pub total: Decimal,
    /// The part held for open orders (and, in a unified account, for positions).
    #[serde(default)]
    pub hold: Decimal,
}

/// An order as `frontendOpenOrders`, `historicalOrders` and `orderStatus` write it. The account
/// stream sends the same without the fields that say what kind of order it is.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderDto {
    pub coin: String,
    /// `B` for a buy (bid), `A` for a sell (ask).
    pub side: String,
    pub limit_px: Decimal,
    /// What is left to fill.
    pub sz: Decimal,
    pub oid: u64,
    pub timestamp: i64,
    /// The size asked for. Zero for a stop that closes a whole position.
    pub orig_sz: Decimal,
    #[serde(default)]
    pub cloid: Option<String>,
    #[serde(default)]
    pub order_type: Option<String>,
    #[serde(default)]
    pub tif: Option<String>,
    #[serde(default)]
    pub reduce_only: Option<bool>,
    #[serde(default)]
    pub is_trigger: bool,
    #[serde(default)]
    pub trigger_px: Option<Decimal>,
    /// `Price above 27779`, or `N/A`.
    #[serde(default)]
    pub trigger_condition: Option<String>,
}

/// An order with what became of it: a row of `historicalOrders` or of the stream's `orderUpdates`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderStateDto {
    pub order: OrderDto,
    pub status: String,
    pub status_timestamp: i64,
}

/// `orderStatus`: `{"status": "order", "order": {...}}` or `{"status": "unknownOid"}`.
#[derive(Clone, Debug, Deserialize)]
pub struct OrderStatusDto {
    pub status: String,
    #[serde(default)]
    pub order: Option<OrderStateDto>,
}

/// One trade of `userFills`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FillDto {
    pub coin: String,
    pub px: Decimal,
    pub sz: Decimal,
    pub side: String,
    pub time: i64,
    pub oid: u64,
    /// Whether the order took from the book.
    #[serde(default)]
    pub crossed: Option<bool>,
    /// Negative for a rebate.
    #[serde(default)]
    pub fee: Decimal,
    #[serde(default)]
    pub fee_token: String,
    #[serde(default)]
    pub tid: u64,
    /// The client id of the order.
    #[serde(default)]
    pub cloid: Option<String>,
    /// What the trade did, in words: `Open Long`, `Liquidated Isolated Short`.
    #[serde(default)]
    pub dir: String,
    /// There when the trade was part of a liquidation, on both sides of it.
    #[serde(default)]
    pub liquidation: Option<LiquidationDto>,
}

/// The liquidation a trade was part of.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiquidationDto {
    /// Whose position was closed: the other side of the trade has this field too.
    #[serde(default)]
    pub liquidated_user: Option<String>,
}

/// `l2Book`: the best prices first on each side, bids and then asks.
#[derive(Clone, Debug, Deserialize)]
pub struct BookDto {
    pub coin: String,
    pub time: i64,
    pub levels: Vec<Vec<LevelDto>>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct LevelDto {
    pub px: Decimal,
    pub sz: Decimal,
}

/// `userRole`.
#[derive(Clone, Debug, Deserialize)]
pub struct RoleDto {
    /// `user`, `agent`, `vault`, `subAccount` or `missing`.
    pub role: String,
    #[serde(default)]
    pub data: RoleData,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct RoleData {
    /// The account an agent acts for.
    pub user: String,
    /// The account a sub-account belongs to.
    pub master: String,
}

/// One row of `extraAgents`: a named API wallet of an account.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDto {
    pub address: String,
    #[serde(default)]
    pub valid_until: Option<i64>,
}

/// `userFees`: the rates the account pays.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeesDto {
    #[serde(default)]
    pub user_cross_rate: Option<Decimal>,
    #[serde(default)]
    pub user_add_rate: Option<Decimal>,
    #[serde(default)]
    pub user_spot_cross_rate: Option<Decimal>,
    #[serde(default)]
    pub user_spot_add_rate: Option<Decimal>,
}

/// `clearinghouseState`: the positions and margin of one perpetuals exchange.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerpStateDto {
    pub asset_positions: Vec<AssetPositionDto>,
    pub margin_summary: PerpMarginDto,
    /// What could be taken out of the account now.
    #[serde(default)]
    pub withdrawable: Option<Decimal>,
    #[serde(default)]
    pub time: i64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerpMarginDto {
    pub account_value: Decimal,
    pub total_margin_used: Decimal,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AssetPositionDto {
    pub position: PositionDto,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PositionDto {
    pub coin: String,
    /// Negative for a short.
    pub szi: Decimal,
    #[serde(default)]
    pub entry_px: Option<Decimal>,
    #[serde(default)]
    pub position_value: Option<Decimal>,
    #[serde(default)]
    pub unrealized_pnl: Option<Decimal>,
    #[serde(default)]
    pub liquidation_px: Option<Decimal>,
    #[serde(default)]
    pub margin_used: Option<Decimal>,
    #[serde(default)]
    pub leverage: Option<LeverageDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct LeverageDto {
    /// `cross` or `isolated`.
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub value: Option<u32>,
}

/// The answer to an order, one entry for each.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PlacedDto {
    Resting {
        oid: u64,
    },
    #[serde(rename_all = "camelCase")]
    Filled {
        oid: u64,
        total_sz: Decimal,
        avg_px: Decimal,
    },
    Error(String),
}
