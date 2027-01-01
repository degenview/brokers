//! Between Hyperliquid's words and the crate's model. Pure: no request is made here.

use rust_decimal::Decimal;

use super::action::{OrderTerms, Tif, Working};
use super::wallet::Address;
use super::wire::{FillDto, OrderDto, PairDto, PerpDto, PositionDto, TokenDto};
use crate::error::{BrokerError, Result};
use crate::model::position::{MarginMode, Position, PositionSide};
use crate::model::types::{
    AccountId, ActsOn, ClientOrderId, FillCause, Liquidity, LiveFill, LiveOrder, OrderDraft,
    OrderId, OrderKind, OrderSize, OrderStatus, OrderType, PriceFigures, ProductId, ProductSpec,
    Restrictions, Side, StopDirection, TimeInForce,
};
use crate::model::validate::{floor_to_increment, is_multiple};

/// A price has at most this many significant digits, unless it is a whole number.
const PRICE_DIGITS: u32 = 5;
/// A spot price has at most this many decimals, less the decimals of the size.
const SPOT_DECIMALS: u32 = 8;
/// The same for a perpetual.
const PERP_DECIMALS: u32 = 6;
/// Added to a spot pair's number to make the number orders are sent under.
const SPOT_ASSET: u64 = 10_000;
/// The least an order may be worth, in the quote asset.
pub const MIN_VALUE: Decimal = Decimal::TEN;

/// Which of an account's markets a venue shows. Hyperliquid lists all of them together.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Spot,
    Perp,
}

impl Kind {
    /// Whether a market of this name is of this kind. An outcome market (`#10`) is of neither.
    pub fn owns(self, coin: &str) -> bool {
        let spot = coin.starts_with('@') || coin.contains('/');
        match self {
            Self::Spot => spot,
            Self::Perp => !spot && !coin.starts_with(['#', '+']) && !coin.is_empty(),
        }
    }
}

/// A spot market's name, if `symbol` is one: `PURR/USDC` or `@107`. Case matters and nothing is
/// completed, as Hyperliquid itself reads names.
pub fn spot_symbol(symbol: &str) -> Option<&str> {
    let word = |text: &str| !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric());
    let known = match (symbol.strip_prefix('@'), symbol.split_once('/')) {
        (Some(number), _) => {
            !number.is_empty()
                && number.chars().all(|c| c.is_ascii_digit())
                && (number == "0" || !number.starts_with('0'))
        }
        (None, Some((base, quote))) => word(base) && word(quote),
        (None, None) => false,
    };
    known.then_some(symbol)
}

/// A perpetual's name, if `symbol` is one: `BTC`, `kPEPE`, or `xyz:TSLA` on a builder's exchange.
pub fn perp_symbol(symbol: &str) -> Option<&str> {
    let word = |text: &str| {
        !text.is_empty()
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    let known = match symbol.split_once(':') {
        Some((dex, coin)) => word(dex) && word(coin),
        None => word(symbol),
    };
    known.then_some(symbol)
}

/// The builder's exchange a perpetual is listed on: empty for Hyperliquid's own.
pub fn dex_of(coin: &str) -> &str {
    coin.split_once(':').map_or("", |(dex, _)| dex)
}

/// What is needed to trade a market.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Listing {
    /// The number orders are sent under.
    pub asset: u64,
    pub base: String,
    pub quote: String,
    pub size_step: Decimal,
    pub figures: PriceFigures,
}

impl Listing {
    /// Refuses a price or size that is off its step: nothing is rounded.
    pub fn check(&self, price: Option<Decimal>, size: Decimal) -> Result<()> {
        if size <= Decimal::ZERO || price.is_some_and(|p| p <= Decimal::ZERO) {
            return Err(BrokerError::invalid(
                "The price and size must be greater than zero. Nothing was sent.",
            ));
        }
        if !is_multiple(size, self.size_step) {
            return Err(BrokerError::invalid(format!(
                "The size must be a multiple of {}. Nothing was sent.",
                self.size_step
            )));
        }
        if let Some(price) = price {
            let step = self.figures.step_at(price);
            if !is_multiple(price, step) {
                return Err(BrokerError::invalid(format!(
                    "The price must be a multiple of {step}. Nothing was sent."
                )));
            }
        }
        Ok(())
    }
}

fn step(decimals: u32) -> Decimal {
    Decimal::new(1, decimals)
}

fn figures(most: u32, size_decimals: u32) -> PriceFigures {
    PriceFigures {
        digits: PRICE_DIGITS,
        finest: step(most.saturating_sub(size_decimals)),
    }
}

/// The rules of a spot pair. `price` is what it trades at, which decides the step near it. `None`
/// for a pair whose tokens are not listed.
pub fn spot_spec(
    pair: &PairDto,
    base: &TokenDto,
    quote: &TokenDto,
    price: Option<Decimal>,
    now_ms: i64,
) -> Option<(ProductSpec, Listing)> {
    // More size decimals than a price may have leaves no rule for the price.
    if base.sz_decimals > SPOT_DECIMALS || pair.name.is_empty() {
        return None;
    }
    let listing = Listing {
        asset: SPOT_ASSET + pair.index,
        base: base.name.clone(),
        quote: quote.name.clone(),
        size_step: step(base.sz_decimals),
        figures: figures(SPOT_DECIMALS, base.sz_decimals),
    };
    let spec = ProductSpec {
        id: ProductId::new(&pair.name),
        base: base.name.clone(),
        quote: quote.name.clone(),
        display_name: format!("{}/{}", base.name, quote.name),
        price_increment: listing
            .figures
            .step_at(price.filter(|p| *p > Decimal::ZERO).unwrap_or_default()),
        price_figures: Some(listing.figures),
        base_increment: listing.size_step,
        quote_increment: step(quote.sz_decimals.min(SPOT_DECIMALS)),
        base_min: listing.size_step,
        base_max: None,
        quote_min: MIN_VALUE,
        quote_max: None,
        restrictions: Restrictions::default(),
        fetched_ms: now_ms,
    };
    Some((spec, listing))
}

/// The rules of a perpetual. Its list says no price, so the increment is the finest step there is and
/// not the one near the price: that would drop digits from a mark or liquidation price, which are
/// written with more than an order's price may have.
pub fn perp_spec(dto: &PerpDto, settles_in: &str, now_ms: i64) -> Option<ProductSpec> {
    if dto.name.is_empty() {
        return None;
    }
    let figures = figures(PERP_DECIMALS, dto.sz_decimals);
    let size_step = step(dto.sz_decimals.min(Decimal::MAX_SCALE));
    Some(ProductSpec {
        id: ProductId::new(&dto.name),
        base: dto
            .name
            .split_once(':')
            .map_or(dto.name.as_str(), |(_, coin)| coin)
            .to_owned(),
        quote: settles_in.to_owned(),
        display_name: dto.name.clone(),
        price_increment: figures.finest,
        price_figures: Some(figures),
        base_increment: size_step,
        quote_increment: step(PERP_DECIMALS),
        base_min: size_step,
        base_max: None,
        quote_min: MIN_VALUE,
        quote_max: None,
        restrictions: Restrictions {
            trading_disabled: dto.is_delisted,
            ..Restrictions::default()
        },
        fetched_ms: now_ms,
    })
}

/// Our client order id (a UUID) as Hyperliquid takes it: `0x` and its 32 hex digits. `None` for an
/// id that is not one.
pub fn wire_client_id(id: &str) -> Option<String> {
    let digits: String = id.chars().filter(|c| *c != '-').collect();
    (digits.len() == 32 && digits.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| format!("0x{}", digits.to_ascii_lowercase()))
}

/// The same id read back, in the form it was given to us.
fn own_client_id(cloid: &str) -> ClientOrderId {
    match cloid.strip_prefix("0x") {
        Some(hex) if hex.len() == 32 && hex.is_ascii() => ClientOrderId::new(format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        )),
        _ => ClientOrderId::new(cloid),
    }
}

/// Added to the numbers of a builder's exchange, and how far apart two of those are.
const BUILDER_ASSET: u64 = 100_000;
const BUILDER_STRIDE: u64 = 10_000;

/// The number orders on a perpetual are sent under: its place in its exchange's list, and for a
/// builder's exchange the exchange's place in the list of those. `None` for places that do not fit
/// the rule, which would name some other market.
pub fn perp_asset(dex: usize, place: usize) -> Option<u64> {
    let place = u64::try_from(place).ok().filter(|p| *p < BUILDER_STRIDE)?;
    match u64::try_from(dex).ok()? {
        0 => Some(place),
        dex => dex
            .checked_mul(BUILDER_STRIDE)?
            .checked_add(BUILDER_ASSET + place),
    }
}

/// What a draft becomes. A market order needs `bound`, the worst price it may trade at. `Err`,
/// before anything is sent, for what Hyperliquid cannot do.
pub fn order_terms(
    draft: &OrderDraft,
    listing: &Listing,
    bound: Option<Decimal>,
    cloid: &str,
) -> Result<OrderTerms> {
    let (price, size, working) = match &draft.kind {
        OrderKind::Trigger {
            base_size,
            trigger_price,
            role,
        } => {
            if !draft.reduce_only {
                return Err(BrokerError::unsupported(
                    "A stop loss or take profit only reduces a position. Nothing was sent.",
                ));
            }
            listing.check(Some(*trigger_price), *base_size)?;
            let bound =
                trigger_bound(draft.side, *trigger_price, &listing.figures).ok_or_else(|| {
                    BrokerError::invalid("That price is too large. Nothing was sent.")
                })?;
            let working = Working::Trigger {
                price: *trigger_price,
                role: *role,
            };
            (bound, *base_size, working)
        }
        OrderKind::Market {
            size: OrderSize::Base(size),
        } => {
            listing.check(None, *size)?;
            let bound = bound.ok_or_else(|| {
                BrokerError::invalid(
                    "There is no price on the other side of the book to trade at. Nothing was sent.",
                )
            })?;
            (bound, *size, Working::Limit(Tif::Ioc))
        }
        OrderKind::Market {
            size: OrderSize::Quote(_),
        } => {
            return Err(BrokerError::unsupported(
                "Hyperliquid sizes an order in the asset that is traded, not by amount to spend.",
            ));
        }
        OrderKind::Limit {
            base_size,
            price,
            tif,
            post_only,
        } => {
            listing.check(Some(*price), *base_size)?;
            let tif = match (tif, post_only) {
                (TimeInForce::GoodTilCancelled, true) => Tif::Alo,
                (TimeInForce::GoodTilCancelled, false) => Tif::Gtc,
                (TimeInForce::ImmediateOrCancel, false) => Tif::Ioc,
                _ => {
                    return Err(BrokerError::unsupported(
                        "Hyperliquid takes limit orders that are good til cancelled, post only, or immediate or cancel.",
                    ));
                }
            };
            (*price, *base_size, Working::Limit(tif))
        }
        OrderKind::StopLimit { .. } => {
            return Err(BrokerError::unsupported(
                "Stop-limit orders are not placed on Hyperliquid from here.",
            ));
        }
    };
    Ok(OrderTerms {
        asset: listing.asset,
        side: draft.side,
        price,
        size,
        reduce_only: draft.reduce_only,
        working,
        cloid: cloid.to_owned(),
    })
}

/// How far from the middle of the book a market order may trade, as the official SDK allows.
const MARKET_BOUND: Decimal = Decimal::from_parts(5, 0, 0, false, 2);

/// How far past its trigger a stop loss or take profit may trade: what Hyperliquid itself allows
/// the ones placed on its own pages.
const TRIGGER_BOUND: Decimal = Decimal::from_parts(10, 0, 0, false, 2);

/// The worst price a market order may trade at: 5% from the middle of the book, on the market's
/// step and never further. The middle, not the best price it would meet: on a wide book that one
/// can itself be far from what the asset is worth. `None` for a figure too large to work with.
pub fn market_bound(side: Side, middle: Decimal, figures: &PriceFigures) -> Option<Decimal> {
    bound(side, middle, MARKET_BOUND, figures)
}

/// The worst price a stop loss or take profit may trade at once its trigger is reached.
pub fn trigger_bound(side: Side, trigger: Decimal, figures: &PriceFigures) -> Option<Decimal> {
    bound(side, trigger, TRIGGER_BOUND, figures)
}

fn bound(side: Side, from: Decimal, by: Decimal, figures: &PriceFigures) -> Option<Decimal> {
    let share = match side {
        Side::Buy => Decimal::ONE + by,
        Side::Sell => Decimal::ONE - by,
    };
    let raw = from.checked_mul(share)?;
    let step = figures.step_at(raw);
    let floor = floor_to_increment(raw, step);
    let bound = match side {
        Side::Sell if floor < raw => floor + step,
        _ => floor,
    };
    Some(bound.normalize())
}

/// What one of Hyperliquid's order states means, with the reason where the state is one.
fn status(text: &str) -> (OrderStatus, Option<&'static str>) {
    let (status, reason) = match text {
        // A trigger order that fired goes on to trade: its next state says how it ended.
        "open" | "triggered" => return (OrderStatus::Open, None),
        // Said of any order that is done trading: `live_order` looks at whether all of it did.
        "filled" => return (OrderStatus::Filled, None),
        "canceled" => return (OrderStatus::Cancelled, None),
        "marginCanceled" => (
            OrderStatus::Cancelled,
            "There was not enough margin to fill it.",
        ),
        "vaultWithdrawalCanceled" => (
            OrderStatus::Cancelled,
            "A withdrawal from the vault cancelled it.",
        ),
        "openInterestCapCanceled" => (
            OrderStatus::Cancelled,
            "The market is at its open interest cap.",
        ),
        "selfTradeCanceled" => (
            OrderStatus::Cancelled,
            "It would have traded with another order of this account.",
        ),
        "reduceOnlyCanceled" => (
            OrderStatus::Cancelled,
            "It was reduce only and there was no position left to reduce.",
        ),
        "siblingFilledCanceled" => (
            OrderStatus::Cancelled,
            "The other order of the pair was filled.",
        ),
        "delistedCanceled" => (OrderStatus::Cancelled, "The market was delisted."),
        "liquidatedCanceled" => (OrderStatus::Cancelled, "The account was liquidated."),
        "scheduledCancel" => (
            OrderStatus::Cancelled,
            "A scheduled cancel of every order was due.",
        ),
        "tickRejected" => (OrderStatus::Failed, "The price is off the market's step."),
        "minTradeNtlRejected" => (OrderStatus::Failed, "It is worth less than the minimum."),
        "perpMarginRejected" => (OrderStatus::Failed, "There is not enough margin."),
        "insufficientSpotBalanceRejected" => (OrderStatus::Failed, "There is not enough balance."),
        "reduceOnlyRejected" => (
            OrderStatus::Failed,
            "It was reduce only and there was no position it could reduce.",
        ),
        "badTriggerPxRejected" => (
            OrderStatus::Failed,
            "The price is already past its trigger.",
        ),
        "badAloPxRejected" => (
            OrderStatus::Failed,
            "It was post only and would have traded at once.",
        ),
        "iocCancelRejected" => (
            OrderStatus::Failed,
            "Nothing on the book could fill it at that price.",
        ),
        "marketOrderNoLiquidityRejected" => {
            (OrderStatus::Failed, "There was nothing to trade against.")
        }
        "oracleRejected" => (
            OrderStatus::Failed,
            "The price is too far from the reference price.",
        ),
        // The states of these two endings follow a pattern, and new ones appear.
        other if other.ends_with("Rejected") || other == "rejected" => {
            (OrderStatus::Failed, "Hyperliquid refused it.")
        }
        other if other.ends_with("Canceled") => {
            (OrderStatus::Cancelled, "Hyperliquid cancelled it.")
        }
        _ => return (OrderStatus::Unknown, None),
    };
    (status, Some(reason))
}

/// Why an order that traded in part is over.
const REST_CANCELLED: &str = "Only part of it could trade at that price. The rest was cancelled.";

fn side_from(text: &str) -> Option<Side> {
    match text {
        "B" => Some(Side::Buy),
        "A" => Some(Side::Sell),
        _ => None,
    }
}

/// An order in the state Hyperliquid gives it. Its average price, value and fees are not in there:
/// they come from its trades (see [`super::ledger`]).
pub fn live_order(dto: &OrderDto, state: &str, updated_ms: i64) -> Option<LiveOrder> {
    let side = side_from(&dto.side)?;
    let (status, reason) = status(state);
    let order_type = match dto.order_type.as_deref() {
        Some("Limit") => OrderType::Limit,
        Some("Market") => OrderType::Market,
        Some("Stop Limit") => OrderType::StopLimit,
        Some("Stop Market") => OrderType::StopMarket,
        Some("Take Profit Limit") => OrderType::TakeProfit,
        Some("Take Profit Market") => OrderType::TakeProfitMarket,
        _ => OrderType::Other,
    };
    let at_market = matches!(
        order_type,
        OrderType::Market | OrderType::StopMarket | OrderType::TakeProfitMarket
    );
    let traded = (dto.orig_sz - dto.sz).max(Decimal::ZERO);
    let filled_size = match state {
        // What is left (`sz`) is what did not trade. Checked against the trades of live accounts.
        "open" | "triggered" | "filled" | "canceled" => traded,
        // Other endings lower `sz` for their own reasons (a reduce only order shrinks with its
        // position), so it proves no trade: only the trades do (see `Ledger::complete`).
        _ => Decimal::ZERO,
    };
    // An order that may not wait is "filled" once it is done, however little of it traded.
    let (status, reason) = if status == OrderStatus::Filled && traded < dto.orig_sz {
        (OrderStatus::Cancelled, Some(REST_CANCELLED))
    } else {
        (status, reason)
    };
    let stop_direction = dto.trigger_condition.as_deref().and_then(|text| {
        if text.contains("above") {
            Some(StopDirection::Up)
        } else if text.contains("below") {
            Some(StopDirection::Down)
        } else {
            None
        }
    });
    Some(LiveOrder {
        id: OrderId::new(dto.oid.to_string()),
        client_id: dto.cloid.as_deref().map(own_client_id),
        product: ProductId::new(&dto.coin),
        side,
        order_type,
        status,
        tif: match dto.tif.as_deref() {
            Some("Gtc" | "Alo") => Some(TimeInForce::GoodTilCancelled),
            Some("Ioc" | "FrontendMarket") => Some(TimeInForce::ImmediateOrCancel),
            _ => None,
        },
        // A stop on a whole position has no size of its own.
        size: (dto.orig_sz > Decimal::ZERO).then_some(OrderSize::Base(dto.orig_sz)),
        // The price of a market order is only the bound it was sent with.
        limit_price: (!at_market).then_some(dto.limit_px),
        stop_price: dto
            .trigger_px
            .filter(|price| dto.is_trigger && *price > Decimal::ZERO),
        stop_direction: stop_direction.filter(|_| dto.is_trigger),
        post_only: dto.tif.as_deref() == Some("Alo"),
        filled_size: filled_size.normalize(),
        filled_value: Decimal::ZERO,
        average_price: None,
        fees: Decimal::ZERO,
        created_ms: Some(dto.timestamp),
        updated_ms: Some(updated_ms),
        reason: reason.map(str::to_owned),
        // One position in a market. A spot market has none, though its orders carry the field too.
        acts_on: match dto.reduce_only {
            Some(reduce_only) if Kind::Perp.owns(&dto.coin) => ActsOn::Market { reduce_only },
            _ => ActsOn::NotStated,
        },
        stop_triggered: state == "triggered",
    })
}

/// One trade. The fee is in the quote asset: a fee taken from the asset bought is worth its amount
/// at the trade's price, and one in any other token is 0, as its price is not known here. `account` is
/// whose trade it is.
pub fn live_fill(
    dto: &FillDto,
    account: &Address,
    base: Option<&str>,
    quote: Option<&str>,
) -> Option<LiveFill> {
    let token = dto.fee_token.trim();
    let fee = if Some(token) == quote {
        dto.fee
    } else if Some(token) == base {
        dto.fee.checked_mul(dto.px)?
    } else {
        Decimal::ZERO
    };
    Some(LiveFill {
        // The trade number alone can repeat: a converted remainder has the number 0.
        id: format!("{}:{}:{}:{}", dto.time, dto.coin, dto.tid, dto.oid),
        order_id: OrderId::new(dto.oid.to_string()),
        product: ProductId::new(&dto.coin),
        side: side_from(&dto.side)?,
        price: dto.px,
        size: dto.sz,
        fee: fee.normalize(),
        liquidity: dto.crossed.map(|crossed| {
            if crossed {
                Liquidity::Taker
            } else {
                Liquidity::Maker
            }
        }),
        time_ms: dto.time,
        cause: cause(dto, account),
    })
}

/// Why a trade happened. The one who trades with a liquidated account sees the liquidation too, so
/// it counts only for the account that was liquidated.
fn cause(dto: &FillDto, account: &Address) -> FillCause {
    let liquidated = dto
        .liquidation
        .as_ref()
        .and_then(|l| Address::parse(l.liquidated_user.as_deref()?));
    if liquidated == Some(*account) {
        FillCause::Liquidation
    } else if dto.dir == "Auto-Deleveraging" {
        FillCause::AutoDeleveraging
    } else {
        FillCause::Order
    }
}

/// A position that says too little to be shown.
#[derive(Debug, Eq, PartialEq)]
pub struct Unreadable;

/// An open position. `None` for one of size zero.
pub fn position_from(
    dto: &PositionDto,
    account: &AccountId,
    settles_in: &str,
    size_decimals: Option<u32>,
) -> std::result::Result<Option<Position>, Unreadable> {
    if dto.szi.is_zero() {
        return Ok(None);
    }
    let size = dto.szi.abs();
    // The mark price is not in the answer, but the position's value is its size at that price.
    // The value is itself rounded, so the quotient is put on the decimals a price may have.
    let mark_price = dto
        .position_value
        .and_then(|value| value.abs().checked_div(size))
        .zip(size_decimals)
        .map(|(price, decimals)| {
            price
                .round_dp(PERP_DECIMALS.saturating_sub(decimals))
                .normalize()
        })
        .filter(|price| *price > Decimal::ZERO);
    let leverage = dto.leverage.as_ref();
    Ok(Some(Position {
        account: account.clone(),
        id: None,
        product: ProductId::new(&dto.coin),
        side: if dto.szi.is_sign_negative() {
            PositionSide::Short
        } else {
            PositionSide::Long
        },
        size,
        closable_size: None,
        entry_price: dto.entry_px.ok_or(Unreadable)?,
        mark_price,
        liquidation_price: dto.liquidation_px,
        leverage: leverage.and_then(|l| l.value).map(Decimal::from),
        margin_mode: match leverage.map(|l| l.kind.as_str()) {
            Some("cross") => Some(MarginMode::Cross),
            Some("isolated") => Some(MarginMode::Isolated),
            _ => None,
        },
        margin: dto.margin_used,
        unrealized_pnl: dto.unrealized_pnl,
        realized_pnl: None,
        settle_asset: settles_in.to_owned(),
    }))
}

#[cfg(test)]
#[path = "mapping_tests.rs"]
mod tests;
