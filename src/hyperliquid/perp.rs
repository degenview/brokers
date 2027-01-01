//! One session on an account's perpetuals: Hyperliquid's own markets and those of the builders'
//! exchanges (HIP-3).
//!
//! Each of those exchanges keeps a state of its own and is asked separately. There were eleven on
//! 2026-12-29, and asking all of them for orders and positions weighs 242 of the 1,200 a minute an
//! address may use. So one where the account holds nothing is asked again only once a minute, or
//! when the stream names one of its markets.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rust_decimal::Decimal;
use serde_json::json;

use super::account::{Account, Assets, lock};
use super::api::{Api, unreadable};
use super::approval;
use super::connection::{NO_EDIT, Rates, TRADES, quote_of};
use super::mapping::{
    Kind, Listing, MIN_VALUE, dex_of, order_terms, perp_asset, perp_spec, position_from,
};
use super::orders::{BELOW_MINIMUM, Desk, estimate, is_too_small, problem};
use super::stream::{self, OnChange};
use super::wire::{
    AssetMarginDto, PerpDexDto, PerpMetaDto, PerpStateDto, SpotMetaDto, SpotStateDto,
};
use super::{Environment, account_label};
use crate::adapter::{Clock, Connection, Env, Prepared, Session, StreamHandle, StreamTiming};
use crate::error::{BrokerError, Result};
use crate::model::capabilities::{Capabilities, MarginCaps, Tradability};
use crate::model::events::EventSink;
use crate::model::orders::{
    CancelResult, EditOutcome, EditPreview, FeeSummary, FillFilter, HistoryFilter, OrderChange,
    OrderPreview, Page, PlacedOrder,
};
use crate::model::pending::PendingSubmission;
use crate::model::position::{
    MarginMode, MarginSummary, MarginTerms, MarketMargin, NOT_REDUCE_ONLY, Position,
    PositionPreview, effect_of, lacks_reduce_only, position_of, reduce_problem,
};
use crate::model::types::{
    AccountId, AccountKind, AccountRef, Balance, BrokerId, ClientOrderId, LiveFill, LiveOrder,
    OrderDraft, OrderId, OrderKind, OrderType, PositionEffect, ProductId, ProductSpec, Quote, Side,
    StopDirection, TifKind, TimeInForce,
};
use crate::net::Network;
use crate::secret::Credentials;
use crate::submit::nothing_sent;

/// How long the account's fee rates are used before they are asked for again.
const RATES_FRESH_MS: i64 = 10 * 60 * 1000;
/// How long an exchange where the account holds nothing is believed to stay that way. Shorter than
/// the minute between two full reads, so each of those asks everywhere.
const EMPTY_FRESH_MS: i64 = 55_000;
/// How long the list of markets just read is used for another question about it.
const MARKETS_FRESH_MS: i64 = 30_000;

const NO_NUMBER: &str = "Hyperliquid's list does not say for sure which number this market has, so no order can be made for it.";

fn not_a_market(id: &ProductId) -> BrokerError {
    BrokerError::unsupported(format!("{id} is not a perpetual on Hyperliquid."))
}

/// One perpetuals exchange and what was last read of it.
#[derive(Default)]
struct Dex {
    /// Empty for Hyperliquid's own.
    name: String,
    /// The asset its markets settle in.
    settles_in: String,
    /// What was read, and when.
    orders: Option<(i64, Vec<LiveOrder>)>,
    state: Option<(i64, PerpStateDto)>,
    /// How often something was said to have changed here. A read that began before the last change
    /// may not show it.
    changes: u64,
}

/// The time of a read that no longer counts.
const OUTDATED: i64 = i64::MIN;

impl Dex {
    /// Something changed: what was read is shown until the next read, and that comes soon.
    fn outdate(&mut self) {
        self.changes += 1;
        if let Some((at, _)) = &mut self.orders {
            *at = OUTDATED;
        }
        if let Some((at, _)) = &mut self.state {
            *at = OUTDATED;
        }
    }

    /// When a read that began at `began` with `changes` counted then is worth as.
    fn read_at(&self, began: i64, changes: u64) -> i64 {
        if self.changes == changes {
            began
        } else {
            OUTDATED
        }
    }

    /// Whether the account has nothing here.
    fn is_idle(state: &PerpStateDto) -> bool {
        state.asset_positions.is_empty()
            && state.margin_summary.account_value.is_zero()
            && state.margin_summary.total_margin_used.is_zero()
    }
}

fn still_fresh(read_ms: i64, now: i64) -> bool {
    (0..EMPTY_FRESH_MS).contains(&now.saturating_sub(read_ms))
}

#[derive(Default)]
struct Markets {
    fetched_ms: Option<i64>,
    specs: Vec<ProductSpec>,
    listed: HashMap<String, Listed>,
}

/// What a perpetual's list says about it beyond what every market has.
#[derive(Clone, Debug)]
struct Listed {
    size_decimals: u32,
    max_leverage: Option<u32>,
    isolated_only: bool,
    /// What an order needs. `None` where the number of the market is not certain.
    listing: Option<Listing>,
}

pub struct PerpConnection {
    environment: &'static Environment,
    api: Arc<Api>,
    account: Arc<Account>,
    desk: Desk,
    /// With the uptime when they were read.
    rates: Mutex<Option<(i64, Rates)>>,
    session: Session,
    clock: Arc<dyn Clock>,
    markets: Mutex<Markets>,
    dexes: Arc<Mutex<Vec<Dex>>>,
    /// Whether the account has one balance for everything, and when that was read.
    one_balance: Mutex<Option<(i64, bool)>>,
    ws_url: String,
    timing: StreamTiming,
    network: Arc<dyn Network>,
}

impl PerpConnection {
    pub(super) fn open(
        environment: &'static Environment,
        credentials: &Credentials,
        env: &Env,
    ) -> Result<Self> {
        let opened = approval::open(environment, Kind::Perp, credentials, env)?;
        let address = opened.account.address;
        let connection = Self {
            environment,
            desk: Desk::new(&opened),
            session: Session {
                permissions: TRADES,
                accounts: vec![AccountRef {
                    id: AccountId::new(address.to_string()),
                    label: account_label(&address, opened.is_sub_account),
                    kind: AccountKind::Derivatives,
                }],
            },
            api: opened.api,
            account: opened.account,
            rates: Mutex::default(),
            clock: Arc::clone(&env.clock),
            markets: Mutex::default(),
            dexes: Arc::default(),
            one_balance: Mutex::default(),
            ws_url: env.ws_url().unwrap_or(environment.ws_url).to_owned(),
            timing: env.stream_timing,
            network: Arc::clone(env.network()),
        };
        connection.read_markets()?;
        Ok(connection)
    }

    fn account_id(&self) -> AccountId {
        AccountId::new(self.account.address.to_string())
    }

    fn read_markets(&self) -> Result<()> {
        let now = self.clock.now_ms();
        let tokens: SpotMetaDto = self
            .api
            .info(&json!({"type": "spotMeta"}), "the list of assets")?;
        let names: HashMap<u64, String> = tokens
            .tokens
            .into_iter()
            .map(|t| (t.index, t.name))
            .collect();
        let metas: Vec<PerpMetaDto> = if self.environment.builders {
            self.api
                .info(&json!({"type": "allPerpMetas"}), "the market list")?
        } else {
            vec![self.api.info(&json!({"type": "meta"}), "the market list")?]
        };
        let numbered = self.numbered_dexes()?;
        let mut markets = Markets {
            fetched_ms: Some(now),
            ..Markets::default()
        };
        let mut assets = Vec::new();
        let mut listed = Vec::new();
        for (index, meta) in metas.iter().enumerate() {
            // The first is Hyperliquid's own; the others give their name to their markets. One
            // without markets has no name here, and nothing can be held on it.
            let name = match meta.universe.first() {
                _ if index == 0 => "",
                Some(first) => dex_of(&first.name),
                None => continue,
            };
            let settles_in = names
                .get(&meta.collateral_token)
                .cloned()
                .ok_or_else(|| unreadable("the asset a market settles in"))?;
            // The first needs no list to be counted in.
            let is_numbered = index == 0
                || numbered
                    .get(index)
                    .is_some_and(|n| n.as_deref() == Some(name));
            for (place, dto) in meta.universe.iter().enumerate() {
                let Some(spec) = perp_spec(dto, &settles_in, now) else {
                    continue;
                };
                let asset = perp_asset(index, place).filter(|_| is_numbered);
                let listed = Listed {
                    size_decimals: dto.sz_decimals,
                    max_leverage: dto.max_leverage.filter(|max| *max > 0),
                    isolated_only: dto.only_isolated || dto.margin_mode.is_some(),
                    listing: asset
                        .zip(spec.price_figures)
                        .map(|(asset, figures)| Listing {
                            asset,
                            base: spec.base.clone(),
                            quote: settles_in.clone(),
                            size_step: spec.base_increment,
                            figures,
                        }),
                };
                markets.listed.insert(dto.name.clone(), listed);
                assets.push((
                    dto.name.clone(),
                    Assets {
                        base: spec.base.clone(),
                        quote: settles_in.clone(),
                    },
                ));
                markets.specs.push(spec);
            }
            listed.push((name.to_owned(), settles_in));
        }
        if listed.is_empty() {
            return Err(unreadable("the market list"));
        }
        self.account.set_assets(assets);
        *lock(&self.markets) = markets;
        // What is known of each exchange stays; a new one starts with nothing read.
        let mut dexes = lock(&self.dexes);
        for (name, settles_in) in listed {
            match dexes.iter_mut().find(|dex| dex.name == name) {
                Some(known) => known.settles_in = settles_in,
                None => dexes.push(Dex {
                    name,
                    settles_in,
                    ..Dex::default()
                }),
            }
        }
        Ok(())
    }

    /// The names of the exchanges in the order their markets are numbered by.
    fn numbered_dexes(&self) -> Result<Vec<Option<String>>> {
        if !self.environment.builders {
            return Ok(Vec::new());
        }
        let list: Vec<Option<PerpDexDto>> = self
            .api
            .info(&json!({"type": "perpDexs"}), "the list of exchanges")?;
        Ok(list.into_iter().map(|dex| dex.map(|d| d.name)).collect())
    }

    /// What is known of a market. Its number never changes, so a list read once is enough; a market
    /// it does not have is looked for again.
    fn listed(&self, id: &ProductId) -> Result<Listed> {
        let held = || lock(&self.markets).listed.get(id.as_str()).cloned();
        if let Some(listed) = held() {
            return Ok(listed);
        }
        self.fresh_markets()?;
        held().ok_or_else(|| not_a_market(id))
    }

    /// What an order in this market needs.
    fn listing(&self, id: &ProductId) -> Result<Listing> {
        self.listed(id)?
            .listing
            .ok_or_else(|| BrokerError::unsupported(NO_NUMBER))
    }

    /// Says what an order that waits against a position can come to, and what else waits there.
    fn warn_of_turning_round(&self, draft: &OrderDraft) -> String {
        let text = "This order waits and is not limited to your position. If the position is closed first, by another order, a stop loss or a liquidation, this one opens a position the other way. Reduce only prevents that.";
        let others = self
            .account
            .open_orders(dex_of(draft.product.as_str()))
            .map_or(0, |orders| {
                orders
                    .iter()
                    .filter(|o| o.product == draft.product && o.side == draft.side)
                    .count()
            });
        match others {
            0 => text.to_owned(),
            1 => format!("{text} Another order on this side is already waiting here."),
            _ => format!("{text} {others} other orders on this side are already waiting here."),
        }
    }

    /// The account's fee rates on Hyperliquid's own perpetuals. For estimates only, so a failure to
    /// read them is no error.
    fn rates(&self) -> Option<Rates> {
        let now = self.clock.uptime_ms();
        if let Some((at, rates)) = *lock(&self.rates)
            && now.saturating_sub(at) < RATES_FRESH_MS
        {
            return Some(rates);
        }
        let dto = self.account.fees().ok()?;
        let rates = Rates {
            maker: dto.user_add_rate?,
            taker: dto.user_cross_rate?,
        };
        *lock(&self.rates) = Some((now, rates));
        Some(rates)
    }

    fn fresh_markets(&self) -> Result<()> {
        let now = self.clock.now_ms();
        let fresh = lock(&self.markets)
            .fetched_ms
            .is_some_and(|at| (0..MARKETS_FRESH_MS).contains(&now.saturating_sub(at)));
        if fresh { Ok(()) } else { self.read_markets() }
    }

    /// The exchanges for which `due` says that what was read no longer holds.
    fn due(&self, due: impl Fn(&Dex) -> bool) -> Vec<(String, u64)> {
        lock(&self.dexes)
            .iter()
            .filter(|dex| due(dex))
            .map(|dex| (dex.name.clone(), dex.changes))
            .collect()
    }

    fn update(&self, name: &str, change: impl FnOnce(&mut Dex)) {
        if let Some(dex) = lock(&self.dexes).iter_mut().find(|dex| dex.name == name) {
            change(dex);
        }
    }

    /// Reads the positions and margin of every exchange that needs it.
    fn read_states(&self) -> Result<()> {
        let now = self.clock.now_ms();
        let names = self.due(|dex| {
            dex.state
                .as_ref()
                .is_none_or(|(at, state)| !Dex::is_idle(state) || !still_fresh(*at, now))
        });
        for (name, changes) in names {
            self.read_state(&name, changes, now)?;
        }
        Ok(())
    }

    /// Reads the positions and margin on one exchange.
    fn read_state(&self, name: &str, changes: u64, now: i64) -> Result<()> {
        let mut request = self.account.request("clearinghouseState");
        if !name.is_empty() {
            request["dex"] = json!(name);
        }
        let state: PerpStateDto = self.api.info(&request, "the positions")?;
        self.update(name, |dex| {
            dex.state = Some((dex.read_at(now, changes), state));
        });
        Ok(())
    }

    /// The positions last read on the exchanges `wanted` picks.
    fn held_positions(&self, wanted: impl Fn(&Dex) -> bool) -> Result<Vec<Position>> {
        let account = self.account_id();
        let markets = lock(&self.markets);
        let mut positions = Vec::new();
        for dex in lock(&self.dexes).iter().filter(|dex| wanted(dex)) {
            for row in dex.state.iter().flat_map(|(_, s)| &s.asset_positions) {
                let position = position_from(
                    &row.position,
                    &account,
                    &dex.settles_in,
                    markets
                        .listed
                        .get(&row.position.coin)
                        .map(|l| l.size_decimals),
                )
                .map_err(|_| unreadable("a position"))?;
                positions.extend(position);
            }
        }
        // Rows that trade places between reads would be hard to follow.
        positions.sort_by(|a, b| a.product.cmp(&b.product));
        Ok(positions)
    }

    /// Whether the account keeps one balance for spot and perpetuals. The states of the exchanges
    /// then say nothing about its money.
    fn has_one_balance(&self) -> Result<bool> {
        let now = self.clock.now_ms();
        if let Some((at, known)) = *lock(&self.one_balance)
            && still_fresh(at, now)
        {
            return Ok(known);
        }
        let mode: String = self
            .api
            .info(&self.account.request("userAbstraction"), "the account mode")?;
        let one = matches!(mode.as_str(), "unifiedAccount" | "portfolioMargin");
        *lock(&self.one_balance) = Some((now, one));
        Ok(one)
    }
}

/// What `activeAssetData` says. `None` for an answer about another market, or one without the
/// leverage in force or the most this market allows.
fn market_margin(
    dto: &AssetMarginDto,
    product: &ProductId,
    listed: &Listed,
    settle_asset: String,
) -> Option<MarketMargin> {
    if dto.coin != product.as_str() {
        return None;
    }
    let terms = MarginTerms {
        leverage: dto.leverage.value?,
        mode: match dto.leverage.kind.as_str() {
            "cross" => MarginMode::Cross,
            "isolated" => MarginMode::Isolated,
            _ => return None,
        },
    };
    Some(MarketMargin {
        product: product.clone(),
        terms,
        max_leverage: listed.max_leverage?,
        modes: if listed.isolated_only {
            vec![MarginMode::Isolated]
        } else {
            vec![MarginMode::Cross, MarginMode::Isolated]
        },
        mark_price: dto.mark_px,
        max_order: match dto.max_trade_szs.as_slice() {
            [a, b] => Some((*a.min(b), *a.max(b))),
            _ => None,
        },
        settle_asset,
    })
}

/// How much of an order opens a position. The exchange asks margin for that part alone.
fn opening_size(draft: &OrderDraft, before: Option<&Position>) -> Decimal {
    let size = draft.base_size().unwrap_or_default();
    match effect_of(before, draft.side, size) {
        PositionEffect::Opens | PositionEffect::Increases => size,
        PositionEffect::Flips => size - before.map_or(Decimal::ZERO, |p| p.size),
        PositionEffect::Reduces | PositionEffect::Closes => Decimal::ZERO,
    }
}

/// Whether an order waits against a position without being limited to it: if the position goes
/// first, the order opens one the other way.
fn can_turn_round(draft: &OrderDraft, before: Option<&Position>) -> bool {
    let rests = matches!(
        draft.kind,
        OrderKind::Limit {
            tif: TimeInForce::GoodTilCancelled,
            ..
        }
    );
    rests && !draft.reduce_only && before.is_some_and(|p| p.side.closing_side() == draft.side)
}

/// Says so where an order closes a part of a position worth less than the exchange takes. One that
/// closes the whole of it may be worth less. Neither is documented; both were seen (`docs/hyperliquid.md`).
fn check_minimum(
    preview: &mut OrderPreview,
    draft: &OrderDraft,
    before: Option<&Position>,
    size: Decimal,
    quote: &str,
) {
    let is_part = before.is_some_and(|position| size < position.size);
    let is_trigger = matches!(draft.kind, OrderKind::Trigger { .. });
    let price = match draft.kind {
        OrderKind::Trigger { trigger_price, .. } => Some(trigger_price),
        _ => draft.working_price().or(match draft.side {
            Side::Buy => preview.best_ask,
            Side::Sell => preview.best_bid,
        }),
    };
    if !draft.reduce_only || !is_part || !is_too_small(price, size) {
        return;
    }
    if is_trigger {
        preview.warnings.push(format!(
            "This closes only a part of the position and is worth less than {MIN_VALUE} {quote}. Hyperliquid refuses such orders, so it may not be taken, or not trade when it triggers. Protect the whole position instead."
        ));
    } else {
        preview.problems.push(problem(
            BELOW_MINIMUM,
            format!(
                "Closing a part of a position takes an order worth at least {MIN_VALUE} {quote}. The whole position can be closed whatever it is worth."
            ),
        ));
    }
}

/// Adds to a preview what the order does to the position `before` it. `margin` is `None` where it
/// could not be read and is not needed.
fn add_position(
    preview: &mut OrderPreview,
    draft: &OrderDraft,
    before: Option<&Position>,
    margin: Option<&MarketMargin>,
    settle_asset: &str,
) {
    let Some(size) = draft.base_size() else {
        return;
    };
    let effect = effect_of(before, draft.side, size);
    if draft.reduce_only
        && let Some(reason) = reduce_problem(before, draft.side, size)
    {
        preview
            .problems
            .push(problem("REDUCE_ONLY", reason.to_string()));
    }
    if lacks_reduce_only(draft, effect) {
        preview
            .problems
            .push(problem("NOT_REDUCE_ONLY", NOT_REDUCE_ONLY.to_owned()));
    }
    check_minimum(preview, draft, before, size, settle_asset);
    let opens = opening_size(draft, before);
    let terms = margin.map(|margin| margin.terms);
    let mark = margin
        .and_then(|margin| margin.mark_price)
        .or(before.and_then(|p| p.mark_price));
    let trigger = match draft.kind {
        OrderKind::Trigger {
            trigger_price,
            role,
            ..
        } => Some((trigger_price, role.direction(draft.side))),
        _ => None,
    };
    let price = trigger
        .map(|(price, _)| price)
        .or(preview.estimated_average_price)
        .or(draft.working_price())
        .or(mark);
    preview.position = Some(PositionPreview {
        before: before.map(|p| (p.side, p.size)),
        effect,
        notional: price
            .and_then(|price| price.checked_mul(size))
            .map(|value| value.normalize()),
        terms,
        // "position_size * mark_price / leverage", in the words of the reference.
        margin: margin
            .and_then(|margin| margin.mark_price)
            .zip(terms)
            .filter(|_| opens > Decimal::ZERO && !draft.reduce_only)
            .and_then(|(mark, terms)| {
                mark.checked_mul(opens)?
                    .checked_div(Decimal::from(terms.leverage))
            })
            .map(|margin| margin.round_dp(6).normalize()),
        settle_asset: settle_asset.to_owned(),
    });
    if let Some((price, direction)) = trigger
        && let Some(mark) = mark
    {
        let passed = match direction {
            StopDirection::Down => mark <= price,
            StopDirection::Up => mark >= price,
        };
        if passed {
            preview.problems.push(problem(
                "TRIGGER_PASSED",
                format!(
                    "The mark price is {} and already past this trigger.",
                    mark.normalize()
                ),
            ));
        }
    }
    let Some(margin) = margin.filter(|_| !draft.reduce_only && !opens.is_zero()) else {
        return;
    };
    let leverage = margin.terms.leverage;
    // Which figure is for which side is not documented, and for an order that turns a position
    // round it is not said what they count. So an order is refused here only when neither allows it.
    let grows = effect != PositionEffect::Flips;
    match margin.max_order {
        Some((_, most)) if size > most && grows && draft.working_price().is_none() => {
            preview.problems.push(problem(
                "INSUFFICIENT_MARGIN",
                format!(
                    "Your margin allows at most {} here at {leverage}x.",
                    most.normalize()
                ),
            ));
        }
        Some((least, _)) if size > least => preview.warnings.push(format!(
            "Hyperliquid states {} as the most your margin allows here at {leverage}x for one of the two sides. It may refuse this order.",
            least.normalize()
        )),
        Some(_) => {}
        None => preview.warnings.push(
            "Hyperliquid did not say how much your margin allows here. It may refuse this order."
                .to_owned(),
        ),
    }
}

/// The margin of an account that keeps a balance on each exchange, added up by asset.
fn margin_by_dex(dexes: &[Dex], account: &AccountId) -> Vec<MarginSummary> {
    let mut totals: Vec<(String, Decimal, Decimal, Option<Decimal>)> = Vec::new();
    for dex in dexes {
        let Some((_, state)) = &dex.state else {
            continue;
        };
        // Hyperliquid's own is always shown, another only when the account uses it.
        if !dex.name.is_empty() && Dex::is_idle(state) {
            continue;
        }
        let margin = &state.margin_summary;
        match totals
            .iter_mut()
            .find(|(asset, ..)| *asset == dex.settles_in)
        {
            Some((_, equity, used, free)) => {
                *equity = equity.saturating_add(margin.account_value);
                *used = used.saturating_add(margin.total_margin_used);
                // One that does not say leaves the sum unknown, not smaller.
                *free = free
                    .zip(state.withdrawable)
                    .and_then(|(free, more)| free.checked_add(more));
            }
            None => totals.push((
                dex.settles_in.clone(),
                margin.account_value,
                margin.total_margin_used,
                state.withdrawable,
            )),
        }
    }
    totals
        .into_iter()
        .map(|(asset, equity, used, free)| MarginSummary {
            account: account.clone(),
            asset,
            wallet_balance: None,
            equity: Some(equity.normalize()),
            available_margin: free.map(|free| free.normalize()),
            used_margin: Some(used.normalize()),
            unrealized_pnl: None,
        })
        .collect()
}

/// The margin of an account with one balance: what it holds of each asset some exchange settles
/// in. Its equity is not stated.
fn margin_of_balances(
    state: SpotStateDto,
    dexes: &[Dex],
    account: &AccountId,
) -> Vec<MarginSummary> {
    state
        .balances
        .into_iter()
        .filter(|row| dexes.iter().any(|dex| dex.settles_in == row.coin))
        .filter(|row| !row.total.is_zero())
        .map(|row| MarginSummary {
            account: account.clone(),
            asset: row.coin,
            wallet_balance: Some(row.total.normalize()),
            equity: None,
            available_margin: Some((row.total - row.hold).normalize()),
            used_margin: Some(row.hold.normalize()),
            unrealized_pnl: None,
        })
        .collect()
}

impl Connection for PerpConnection {
    fn broker(&self) -> BrokerId {
        self.environment.descriptor.id
    }

    fn session(&self) -> &Session {
        &self.session
    }

    /// A perpetuals account holds margin, not assets: see [`Connection::margin`].
    fn balances(&self) -> Result<Vec<Balance>> {
        self.desk.approval.check()?;
        Ok(Vec::new())
    }

    fn positions(&self) -> Result<Vec<Position>> {
        self.read_states()?;
        self.held_positions(|_| true)
    }

    fn positions_in(&self, product: &ProductId) -> Result<Vec<Position>> {
        let name = dex_of(product.as_str());
        let changes = self.due(|dex| dex.name == name).pop().map(|(_, n)| n);
        let changes = changes.ok_or_else(|| not_a_market(product))?;
        self.read_state(name, changes, self.clock.now_ms())?;
        let mut positions = self.held_positions(|dex| dex.name == name)?;
        positions.retain(|position| &position.product == product);
        Ok(positions)
    }

    /// Read from the exchange for this account, whatever kind of account it is: one that keeps a
    /// single balance for everything is answered in the same way.
    fn market_margin(&self, product: &ProductId) -> Result<MarketMargin> {
        let listed = self.listed(product)?;
        let settle_asset = lock(&self.dexes)
            .iter()
            .find(|dex| dex.name == dex_of(product.as_str()))
            .map(|dex| dex.settles_in.clone())
            .unwrap_or_default();
        let mut request = self.account.request("activeAssetData");
        request["coin"] = json!(product.as_str());
        let dto: AssetMarginDto = self.api.info(&request, "the leverage")?;
        market_margin(&dto, product, &listed, settle_asset)
            .ok_or_else(|| unreadable("the leverage"))
    }

    fn set_leverage(&self, product: &ProductId, terms: &MarginTerms) -> Result<()> {
        let listed = self.listed(product)?;
        // The caller has checked this against what was read; a request that could only be refused
        // is not signed.
        if listed.isolated_only && terms.mode == MarginMode::Cross {
            return Err(BrokerError::invalid(
                "This market allows isolated margin only. Nothing was sent.",
            ));
        }
        let asset = self.listing(product)?.asset;
        self.desk
            .set_leverage(asset, terms.mode == MarginMode::Cross, terms.leverage)
    }

    fn margin(&self) -> Result<Vec<MarginSummary>> {
        let account = self.account_id();
        if self.has_one_balance()? {
            let state: SpotStateDto = self.api.info(
                &self.account.request("spotClearinghouseState"),
                "the balances",
            )?;
            return Ok(margin_of_balances(state, &lock(&self.dexes), &account));
        }
        if lock(&self.dexes).iter().any(|dex| dex.state.is_none()) {
            self.read_states()?;
        }
        Ok(margin_by_dex(&lock(&self.dexes), &account))
    }

    fn products(&self) -> Result<Vec<ProductSpec>> {
        self.fresh_markets()?;
        Ok(lock(&self.markets).specs.clone())
    }

    fn product(&self, id: &ProductId) -> Result<ProductSpec> {
        self.fresh_markets()?;
        lock(&self.markets)
            .specs
            .iter()
            .find(|spec| &spec.id == id)
            .cloned()
            .ok_or_else(|| not_a_market(id))
    }

    fn quote(&self, id: &ProductId) -> Result<Quote> {
        // A name that is not listed is answered with a server fault, so it is not asked.
        self.listed(id)?;
        quote_of(&self.account.book(id)?)
    }

    fn capabilities(&self, spec: &ProductSpec) -> Capabilities {
        if let Some(reason) = spec.restrictions.blocked_reason() {
            return Capabilities::blocked(reason);
        }
        let listed = lock(&self.markets).listed.get(spec.id.as_str()).cloned();
        if listed.is_none_or(|listed| listed.listing.is_none()) {
            return Capabilities::blocked(NO_NUMBER);
        }
        Capabilities {
            tradable: Tradability::Yes,
            order_types: vec![
                OrderType::Market,
                OrderType::Limit,
                OrderType::StopMarket,
                OrderType::TakeProfitMarket,
            ],
            tif: vec![TifKind::GoodTilCancelled, TifKind::ImmediateOrCancel],
            stop_limit_tif: Vec::new(),
            post_only: true,
            quote_sized_market: false,
            native_edit: false,
            atomic_replace: false,
            brackets: false,
            margin: Some(MarginCaps {
                reduce_only: true,
                leverage: true,
            }),
        }
    }

    fn preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        let listing = self.listing(&draft.product)?;
        // An order that cannot be made at all is said so now, not when it is sent.
        order_terms(draft, &listing, Some(Decimal::ONE), "")?;
        let book = self.account.book(&draft.product)?;
        let is_builders = !dex_of(draft.product.as_str()).is_empty();
        let rates = if is_builders { None } else { self.rates() };
        let mut preview = estimate(draft, &book, rates, &listing, Kind::Perp);
        if is_builders {
            preview.warnings.push(
                "The builder of this market sets a fee of its own, so the fee is not shown here."
                    .to_owned(),
            );
        }
        let open = self.positions_in(&draft.product)?;
        let before = position_of(draft, &open);
        // Only what opens needs margin. Closing must not wait for figures it does not use.
        let margin = match self.market_margin(&draft.product) {
            Ok(margin) => Some(margin),
            Err(_) if draft.reduce_only || opening_size(draft, before).is_zero() => None,
            Err(error) => return Err(error),
        };
        add_position(&mut preview, draft, before, margin.as_ref(), &listing.quote);
        if can_turn_round(draft, before) {
            preview
                .warnings
                .insert(0, self.warn_of_turning_round(draft));
        }
        Ok(preview)
    }

    fn place(&self, draft: &OrderDraft, client_id: &ClientOrderId) -> Result<PlacedOrder> {
        let prepared = self.prepare(draft).map_err(nothing_sent)?;
        // Dated after everything was read.
        let prepared = Prepared {
            expires_ms: Some(self.desk.deadline_ms().map_err(nothing_sent)?),
            ..prepared
        };
        self.place_prepared(draft, client_id, &prepared)
    }

    fn prepare(&self, draft: &OrderDraft) -> Result<Prepared> {
        self.desk.prepare(draft, &self.listing(&draft.product)?)
    }

    fn order_deadline_ms(&self) -> Option<i64> {
        self.desk.deadline_ms().ok()
    }

    fn venue_now_ms(&self) -> Option<i64> {
        self.api.server_now_ms().ok()
    }

    fn place_prepared(
        &self,
        draft: &OrderDraft,
        client_id: &ClientOrderId,
        prepared: &Prepared,
    ) -> Result<PlacedOrder> {
        self.desk
            .place(draft, client_id, &self.listing(&draft.product)?, prepared)
    }

    fn cancel(&self, orders: &[OrderId]) -> Result<Vec<CancelResult>> {
        self.desk
            .cancel(orders, |coin| Ok(self.listing(&coin.into())?.asset))
    }

    fn preview_edit(&self, _order: &LiveOrder, _change: &OrderChange) -> Result<EditPreview> {
        Err(BrokerError::unsupported(NO_EDIT))
    }

    fn amend(&self, _order: &LiveOrder, _change: &OrderChange) -> Result<EditOutcome> {
        Err(BrokerError::unsupported(NO_EDIT))
    }

    fn order(&self, id: &OrderId) -> Result<LiveOrder> {
        self.account.order(id)
    }

    /// The open orders of every exchange. Where one had none and the stream has named none of its
    /// markets since, it still has none.
    fn open_orders(&self) -> Result<Vec<LiveOrder>> {
        let now = self.clock.now_ms();
        let names = self.due(|dex| {
            dex.orders
                .as_ref()
                .is_none_or(|(at, orders)| !orders.is_empty() || !still_fresh(*at, now))
        });
        for (name, changes) in names {
            let orders = self.account.open_orders(&name)?;
            self.update(&name, |dex| {
                dex.orders = Some((dex.read_at(now, changes), orders));
            });
        }
        Ok(lock(&self.dexes)
            .iter()
            .flat_map(|dex| dex.orders.iter().flat_map(|(_, orders)| orders.clone()))
            .collect())
    }

    fn order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        self.account.history(filter, cursor)
    }

    fn fills(&self, filter: &FillFilter, cursor: Option<&str>) -> Result<Page<LiveFill>> {
        self.account.fills(filter, cursor)
    }

    fn find_by_client_id(
        &self,
        client_id: &ClientOrderId,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        let names = self.due(|_| true);
        let names: Vec<&str> = names.iter().map(|(name, _)| name.as_str()).collect();
        self.account
            .find(client_id, &names, None, self.account.sent_about(since_ms)?)
    }

    fn find_pending(&self, entry: &PendingSubmission, since_ms: i64) -> Result<Option<LiveOrder>> {
        self.account.find(
            &entry.client_id,
            &[dex_of(entry.draft.product.as_str())],
            entry.draft.base_size(),
            self.account.sent(entry, since_ms)?,
        )
    }

    fn fee_summary(&self) -> Result<FeeSummary> {
        let fees = self.account.fees()?;
        Ok(FeeSummary {
            tier: String::new(),
            maker_rate: fees.user_add_rate,
            taker_rate: fees.user_cross_rate,
        })
    }

    fn open_stream(&self, sink: Arc<dyn EventSink>) -> Result<StreamHandle> {
        let dexes = Arc::clone(&self.dexes);
        let on_change: OnChange = Arc::new(move |name| {
            for dex in lock(&dexes).iter_mut() {
                if name.is_none_or(|name| name == dex.name) {
                    dex.outdate();
                }
            }
        });
        Ok(stream::spawn(
            stream::Config {
                url: self.ws_url.clone(),
                account: Arc::clone(&self.account),
                timing: self.timing,
                network: Arc::clone(&self.network),
                on_change: Some(on_change),
            },
            sink,
        ))
    }
}
