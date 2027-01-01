//! One session on an account's spot markets, signed with an API wallet. The perpetuals are in
//! `perp.rs`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rust_decimal::Decimal;
use serde_json::json;

use super::account::{Account, Assets, lock};
use super::api::Api;
use super::approval;
use super::mapping::{Kind, Listing, order_terms, spot_spec};
use super::orders::{Desk, estimate};
use super::stream;
use super::wire::{BookDto, SpotContextDto, SpotMetaDto, SpotStateDto};
use super::{Environment, account_label};
use crate::adapter::{Clock, Connection, Env, Prepared, Session, StreamHandle, StreamTiming};
use crate::error::{BrokerError, ErrorKind, Result};
use crate::model::capabilities::{Capabilities, Tradability};
use crate::model::events::EventSink;
use crate::model::orders::{
    CancelResult, EditOutcome, EditPreview, FeeSummary, FillFilter, HistoryFilter, OrderChange,
    OrderPreview, Page, PlacedOrder,
};
use crate::model::pending::PendingSubmission;
use crate::model::types::{
    AccountId, AccountKind, AccountRef, Balance, BrokerId, ClientOrderId, LiveFill, LiveOrder,
    OrderDraft, OrderId, OrderKind, OrderType, Permissions, ProductId, ProductSpec, Quote, TifKind,
};
use crate::net::Network;
use crate::secret::Credentials;
use crate::submit::nothing_sent;

/// How long the list of markets just read is used for another question about it.
const MARKETS_FRESH_MS: i64 = 30_000;
/// How long the account's fee rates are used before they are asked for again.
const RATES_FRESH_MS: i64 = 10 * 60 * 1000;
/// What an API wallet may do. It can move money between the account's own balances and no further;
/// the wallet's own key, which can withdraw, is refused.
pub(super) const TRADES: Permissions = Permissions {
    can_view: true,
    can_trade: true,
    trade_unstated: false,
    can_transfer: false,
};

pub(super) const NO_EDIT: &str = "Orders on Hyperliquid are not changed in place from here: its own change is a cancel and a new order, and the new one can be refused after the old one is gone. Cancel this order and place a new one.";

/// The account's spot fee rates, as fractions. A maker's can be negative: a rebate.
#[derive(Clone, Copy, Debug)]
pub struct Rates {
    pub maker: Decimal,
    pub taker: Decimal,
}

#[derive(Default)]
struct Markets {
    fetched_ms: Option<i64>,
    specs: Vec<ProductSpec>,
    listings: HashMap<String, Listing>,
}

pub struct SpotConnection {
    api: Arc<Api>,
    account: Arc<Account>,
    desk: Desk,
    broker: BrokerId,
    session: Session,
    clock: Arc<dyn Clock>,
    markets: Mutex<Markets>,
    /// With the uptime when they were read.
    rates: Mutex<Option<(i64, Rates)>>,
    ws_url: String,
    timing: StreamTiming,
    network: Arc<dyn Network>,
}

impl SpotConnection {
    /// Checks the address and the API wallet's key. Reads only, and signs nothing.
    pub(super) fn open(
        environment: &'static Environment,
        credentials: &Credentials,
        env: &Env,
    ) -> Result<Self> {
        let opened = approval::open(environment, Kind::Spot, credentials, env)?;
        let address = opened.account.address;
        let connection = Self {
            desk: Desk::new(&opened),
            api: opened.api,
            account: opened.account,
            broker: environment.descriptor.id,
            session: Session {
                permissions: TRADES,
                accounts: vec![AccountRef {
                    id: AccountId::new(address.to_string()),
                    label: account_label(&address, opened.is_sub_account),
                    kind: AccountKind::Spot,
                }],
            },
            clock: Arc::clone(&env.clock),
            markets: Mutex::default(),
            rates: Mutex::default(),
            ws_url: env.ws_url().unwrap_or(environment.ws_url).to_owned(),
            timing: env.stream_timing,
            network: Arc::clone(env.network()),
        };
        // The markets are read now: a trade's fee is read with the market's assets.
        connection.read_markets()?;
        Ok(connection)
    }

    fn read_markets(&self) -> Result<()> {
        let now = self.clock.now_ms();
        let (meta, contexts): (SpotMetaDto, Vec<SpotContextDto>) = self
            .api
            .info(&json!({"type": "spotMetaAndAssetCtxs"}), "the market list")?;
        let tokens: HashMap<u64, _> = meta.tokens.iter().map(|t| (t.index, t)).collect();
        let prices: HashMap<&str, Decimal> = contexts
            .iter()
            .filter_map(|row| Some((row.coin.as_str(), row.mid_px.or(row.mark_px)?)))
            .collect();
        let mut specs = Vec::with_capacity(meta.universe.len());
        let mut listings = HashMap::with_capacity(meta.universe.len());
        for pair in &meta.universe {
            let [base, quote] = pair.tokens.as_slice() else {
                continue;
            };
            let (Some(base), Some(quote)) = (tokens.get(base), tokens.get(quote)) else {
                continue;
            };
            let price = prices.get(pair.name.as_str()).copied();
            if let Some((spec, listing)) = spot_spec(pair, base, quote, price, now) {
                specs.push(spec);
                listings.insert(pair.name.clone(), listing);
            }
        }
        self.account.set_assets(listings.iter().map(|(name, l)| {
            let assets = Assets {
                base: l.base.clone(),
                quote: l.quote.clone(),
            };
            (name.clone(), assets)
        }));
        *lock(&self.markets) = Markets {
            fetched_ms: Some(now),
            specs,
            listings,
        };
        Ok(())
    }

    /// Reads the markets again unless that was done just now.
    fn fresh_markets(&self) -> Result<()> {
        let now = self.clock.now_ms();
        let fresh = lock(&self.markets)
            .fetched_ms
            .is_some_and(|at| (0..MARKETS_FRESH_MS).contains(&now.saturating_sub(at)));
        if fresh { Ok(()) } else { self.read_markets() }
    }

    /// What it takes to trade a market. Its number and its price rule never change, so a list read once
    /// is enough; a market it does not have is looked for again.
    fn listing(&self, id: &ProductId) -> Result<Listing> {
        let held = |this: &Self| lock(&this.markets).listings.get(id.as_str()).cloned();
        if let Some(listing) = held(self) {
            return Ok(listing);
        }
        self.fresh_markets()?;
        held(self).ok_or_else(|| {
            BrokerError::unsupported(format!(
                "{id} is not a spot market of Hyperliquid's that can be traded here."
            ))
        })
    }

    fn book(&self, id: &ProductId) -> Result<BookDto> {
        // A name that is not listed is answered with a server fault, so it is not asked.
        self.listing(id)?;
        self.account.book(id)
    }

    /// The account's fee rates. For estimates only, so a failure to read them is no error.
    fn rates(&self) -> Option<Rates> {
        let now = self.clock.uptime_ms();
        if let Some((at, rates)) = *lock(&self.rates)
            && now.saturating_sub(at) < RATES_FRESH_MS
        {
            return Some(rates);
        }
        let dto = self.account.fees().ok()?;
        let rates = Rates {
            maker: dto.user_spot_add_rate?,
            taker: dto.user_spot_cross_rate?,
        };
        *lock(&self.rates) = Some((now, rates));
        Some(rates)
    }
}

/// The best prices of a book.
pub(super) fn quote_of(book: &BookDto) -> Result<Quote> {
    let best = |side: usize| book.levels[side].first().map(|level| level.px);
    let (bid, ask) = (best(0), best(1));
    if bid.is_none() && ask.is_none() {
        return Err(BrokerError::new(
            ErrorKind::NotFound,
            "There are no prices for that market.",
        ));
    }
    Ok(Quote {
        bid,
        ask,
        last: None,
        time_ms: book.time,
    })
}

/// Refuses what is about a position: on a spot market nothing of the kind could be meant.
fn refuse_position_orders(draft: &OrderDraft) -> Result<()> {
    if draft.reduce_only || matches!(draft.kind, OrderKind::Trigger { .. }) {
        return Err(OrderDraft::needs_a_position());
    }
    Ok(())
}

impl Connection for SpotConnection {
    fn broker(&self) -> BrokerId {
        self.broker
    }

    fn session(&self) -> &Session {
        &self.session
    }

    fn balances(&self) -> Result<Vec<Balance>> {
        self.desk.approval.check()?;
        let state: SpotStateDto = self.api.info(
            &self.account.request("spotClearinghouseState"),
            "the balances",
        )?;
        let account = AccountId::new(self.account.address.to_string());
        Ok(state
            .balances
            .into_iter()
            .filter(|row| !row.total.is_zero())
            .map(|row| {
                let held = row.hold.max(Decimal::ZERO);
                Balance {
                    account: account.clone(),
                    asset: row.coin,
                    available: (row.total - held).max(Decimal::ZERO),
                    held,
                }
            })
            .collect())
    }

    fn products(&self) -> Result<Vec<ProductSpec>> {
        self.fresh_markets()?;
        Ok(lock(&self.markets).specs.clone())
    }

    fn product(&self, id: &ProductId) -> Result<ProductSpec> {
        self.listing(id)?;
        self.fresh_markets()?;
        lock(&self.markets)
            .specs
            .iter()
            .find(|spec| &spec.id == id)
            .cloned()
            .ok_or_else(|| {
                BrokerError::unsupported(format!("{id} is no longer a market on Hyperliquid."))
            })
    }

    fn quote(&self, id: &ProductId) -> Result<Quote> {
        let book = self.book(id)?;
        quote_of(&book)
    }

    fn capabilities(&self, spec: &ProductSpec) -> Capabilities {
        if let Some(reason) = spec.restrictions.blocked_reason() {
            return Capabilities::blocked(reason);
        }
        Capabilities {
            tradable: Tradability::Yes,
            order_types: vec![OrderType::Market, OrderType::Limit],
            tif: vec![TifKind::GoodTilCancelled, TifKind::ImmediateOrCancel],
            stop_limit_tif: Vec::new(),
            post_only: true,
            quote_sized_market: false,
            native_edit: false,
            atomic_replace: false,
            brackets: false,
            margin: None,
        }
    }

    fn preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        refuse_position_orders(draft)?;
        let listing = self.listing(&draft.product)?;
        let book = self.book(&draft.product)?;
        // An order that cannot be made at all is said so now, not when it is sent.
        order_terms(draft, &listing, Some(Decimal::ONE), "")?;
        Ok(estimate(draft, &book, self.rates(), &listing, Kind::Spot))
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
        refuse_position_orders(draft)?;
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
        refuse_position_orders(draft)?;
        // Known since it was prepared, so nothing is read here.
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

    fn open_orders(&self) -> Result<Vec<LiveOrder>> {
        self.account.open_orders("")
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
        self.account
            .find(client_id, &[""], None, self.account.sent_about(since_ms)?)
    }

    fn find_pending(&self, entry: &PendingSubmission, since_ms: i64) -> Result<Option<LiveOrder>> {
        let sent = self.account.sent(entry, since_ms)?;
        self.account
            .find(&entry.client_id, &[""], entry.draft.base_size(), sent)
    }

    fn fee_summary(&self) -> Result<FeeSummary> {
        let fees = self.account.fees()?;
        Ok(FeeSummary {
            tier: String::new(),
            maker_rate: fees.user_spot_add_rate,
            taker_rate: fees.user_spot_cross_rate,
        })
    }

    fn open_stream(&self, sink: Arc<dyn EventSink>) -> Result<StreamHandle> {
        Ok(stream::spawn(
            stream::Config {
                url: self.ws_url.clone(),
                account: Arc::clone(&self.account),
                timing: self.timing,
                network: Arc::clone(&self.network),
                on_change: None,
            },
            sink,
        ))
    }
}
