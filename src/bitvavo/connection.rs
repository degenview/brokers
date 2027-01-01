//! One authenticated Bitvavo session.

use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::api::Api;
use super::descriptor::{FIELD_API_KEY, FIELD_API_SECRET};
use super::mapping::{spec_from, symbol_of};
use super::signer::BitvavoSigner;
use super::stream;
use super::wire::{BalanceDto, FeesDto, MarketDto, opt_decimal, parse_decimal};
use super::{BASE_URL, WS_URL};
use crate::adapter::{Clock, Connection, Env, Session, StreamHandle, StreamTiming};
use crate::auth::RequestSigner;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;
use crate::model::capabilities::{Capabilities, Tradability};
use crate::model::events::{EventSink, StreamEvent};
use crate::model::orders::{
    CancelResult, EditOutcome, EditPreview, FeeSummary, FillFilter, HistoryFilter, OrderChange,
    OrderPreview, Page, PlacedOrder,
};
use crate::model::types::{
    AccountId, AccountKind, AccountRef, Balance, BrokerId, ClientOrderId, LiveFill, LiveOrder,
    OrderDraft, OrderId, OrderType, Permissions, ProductId, ProductSpec, Quote, Side, TifKind,
};
use crate::net::Network;
use crate::scrub::Scrubber;
use crate::secret::Credentials;

/// The market the key's permission to trade is probed with: Bitvavo's largest, so it is there.
const PROBE_MARKET: &str = "BTC-EUR";
/// How long the list of markets is kept before it is read again.
const CATALOGUE_FRESH_MS: i64 = 10 * 60 * 1000;
/// How many order sides are remembered (see [`Memory::sides`]).
const SIDES_KEPT: usize = 2000;

/// What this connection has learned of the account, which Bitvavo's per-market lists need.
///
/// Bitvavo lists orders and trades one market at a time, so a list of "everything" asks the
/// markets the account is known to use: those of orders seen (open ones, placed ones, found ones)
/// and the euro markets of the assets it holds. A market traded in the past and since emptied, in a
/// session that has seen none of its orders, is not asked.
#[derive(Default)]
pub(super) struct Memory {
    /// Markets an order was seen in, and when.
    pub markets: BTreeMap<String, i64>,
    /// The assets held (never the quote assets).
    pub assets: BTreeSet<String>,
    /// The side of orders seen, by order id: a trade carries only the taker's side, which is ours
    /// only when we were the taker.
    pub sides: HashMap<String, Side>,
    /// The markets Bitvavo lists as trading, and when they were read.
    pub catalogue: Option<(i64, Vec<String>)>,
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct BitvavoConnection {
    pub(super) api: Arc<Api>,
    signer: Arc<BitvavoSigner>,
    session: Session,
    pub(super) clock: Arc<dyn Clock>,
    ws_url: String,
    timing: StreamTiming,
    network: Arc<dyn Network>,
    secrets: Vec<String>,
    pub(super) memory: Arc<Mutex<Memory>>,
}

/// Records that `order` exists in `memory`: its market is one the account uses, and its side is
/// known.
fn note_order(memory: &Mutex<Memory>, now_ms: i64, order: &LiveOrder) {
    let mut memory = lock(memory);
    memory
        .markets
        .insert(order.product.as_str().to_owned(), now_ms);
    if memory.sides.len() >= SIDES_KEPT {
        memory.sides.clear();
    }
    memory
        .sides
        .insert(order.id.as_str().to_owned(), order.side);
}

/// The sink of the account stream: it records the markets of the orders it carries *before* it
/// passes them on. The runtime reads the fills of an order's market when the order changes, and
/// that read asks the connection for the markets the account uses: an order that arrives by the
/// stream first (placed in Bitvavo's own app, in a market this connection never read) must
/// already be in that list when the read happens.
struct RememberingSink {
    inner: Arc<dyn EventSink>,
    memory: Arc<Mutex<Memory>>,
    clock: Arc<dyn Clock>,
}

impl EventSink for RememberingSink {
    fn event(&self, event: StreamEvent) {
        if let StreamEvent::Orders { orders, .. } = &event {
            let now = self.clock.now_ms();
            for order in orders {
                note_order(&self.memory, now, order);
            }
        }
        self.inner.event(event);
    }
}

pub(super) fn unreadable(what: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        format!("Bitvavo sent {what} that could not be read."),
    )
}

/// Every row of `value` (an array) as a `T`; a row that cannot be read is skipped, so one odd row
/// never fails a whole list.
pub(super) fn rows_of<T: DeserializeOwned>(value: Value) -> Vec<T> {
    match value {
        Value::Array(rows) => rows
            .into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .collect(),
        _ => Vec::new(),
    }
}

/// An object as a `T`.
pub(super) fn object_of<T: DeserializeOwned>(value: Value) -> Option<T> {
    serde_json::from_value(value).ok()
}

/// A name for the account that is the same for the same key every time and shows nothing of it:
/// Bitvavo has no call that names the account, and the journal of unconfirmed orders is scoped to
/// whatever this is.
pub(super) fn account_fingerprint(api_key: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, api_key.as_bytes());
    let hex: String = digest.as_ref()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("key-{hex}")
}

impl BitvavoConnection {
    /// Checks the key and reads what it may do. Reads only.
    pub(super) fn open(credentials: &Credentials, env: &Env) -> Result<Self> {
        if !super::descriptor::DESCRIPTOR
            .missing_fields(credentials)
            .is_empty()
        {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Enter the API key and the API secret.",
            ));
        }
        let key = credentials.get(FIELD_API_KEY).unwrap_or_default();
        let secret = credentials.get(FIELD_API_SECRET).unwrap_or_default();
        let signer = Arc::new(BitvavoSigner::new(key, secret, Arc::clone(&env.clock)));
        let secrets: Vec<String> = credentials.secret_values().map(str::to_owned).collect();
        let gap = env.request_gap(super::descriptor::DESCRIPTOR.min_request_gap_ms);
        let api = Arc::new(Api::new(
            Api::client(
                HttpClient::new(
                    env.base_url().unwrap_or(BASE_URL),
                    Arc::clone(&signer) as Arc<dyn RequestSigner>,
                    Scrubber::new(secrets.iter().map(String::as_str)),
                    gap,
                    Arc::clone(env.network()),
                ),
                &signer,
            ),
            Arc::clone(&signer),
        ));

        // Bitvavo refuses a request whose time is outside its window, so the first thing is how
        // far this computer's clock is from Bitvavo's. It is measured again whenever it is old
        // (see `Api`), so a clock stepped later is absorbed.
        api.sync_clock()?;

        // The balance needs View; the open orders of one market need Trade (Bitvavo shows orders
        // and trades only to a key that can trade). A key that cannot do both is no use here, and
        // is told which it lacks.
        let balances: Vec<BalanceDto> = rows_of(api.read("/v2/balance", &[])?);
        match api.read("/v2/ordersOpen", &[("market", PROBE_MARKET)]) {
            Ok(_) => {}
            Err(error) if matches!(error.kind, ErrorKind::Permission | ErrorKind::Auth) => {
                return Err(error);
            }
            // The market being gone, or a hiccup, says nothing about the key.
            Err(_) => {}
        }

        let mut memory = Memory::default();
        for row in &balances {
            Self::note_asset(&mut memory, row);
        }
        let session = Session {
            permissions: Permissions {
                can_view: true,
                can_trade: true,
                trade_unstated: true,
                // This crate never asks for, and never uses, the right to withdraw.
                can_transfer: false,
            },
            accounts: vec![AccountRef {
                id: AccountId::new(account_fingerprint(signer.api_key())),
                label: "Bitvavo account".to_owned(),
                kind: AccountKind::Spot,
            }],
        };
        Ok(Self {
            api,
            signer,
            session,
            clock: Arc::clone(&env.clock),
            ws_url: env.ws_url().unwrap_or(WS_URL).to_owned(),
            timing: env.stream_timing,
            network: Arc::clone(env.network()),
            secrets,
            memory: Arc::new(Mutex::new(memory)),
        })
    }

    /// Bitvavo's clock now, as far as it is known.
    pub(super) fn server_now_ms(&self) -> i64 {
        self.signer.server_now_ms()
    }

    /// A time kept on this computer's clock, as Bitvavo's clock reads it.
    pub(super) fn server_time_of(&self, local_ms: i64) -> i64 {
        self.signer.to_server_ms(local_ms)
    }

    fn note_asset(memory: &mut Memory, row: &BalanceDto) {
        let symbol = row.symbol.trim().to_ascii_uppercase();
        let total = opt_decimal(&row.available).unwrap_or(Decimal::ZERO)
            + opt_decimal(&row.in_order).unwrap_or(Decimal::ZERO);
        if !symbol.is_empty() && !matches!(symbol.as_str(), "EUR" | "USDC") {
            if total > Decimal::ZERO {
                memory.assets.insert(symbol);
            } else {
                memory.assets.remove(&symbol);
            }
        }
    }

    fn api_scrubber(&self) -> Scrubber {
        Scrubber::new(self.secrets.iter().map(String::as_str))
    }

    /// Records that `order` exists: its market is one the account uses, and its side is known.
    pub(super) fn remember(&self, order: &LiveOrder) {
        note_order(&self.memory, self.clock.now_ms(), order);
    }

    /// Records the market and side of an order this crate just placed.
    pub(super) fn remember_placed(&self, id: &OrderId, product: &ProductId, side: Side) {
        let mut memory = lock(&self.memory);
        memory
            .markets
            .insert(product.as_str().to_owned(), self.clock.now_ms());
        memory.sides.insert(id.as_str().to_owned(), side);
    }

    pub(super) fn known_side(&self, id: &OrderId) -> Option<Side> {
        lock(&self.memory).sides.get(id.as_str()).copied()
    }

    /// The markets Bitvavo lists as trading, kept for a few minutes.
    fn trading_markets(&self) -> Vec<String> {
        let now = self.clock.now_ms();
        if let Some((at, markets)) = &lock(&self.memory).catalogue
            && now - at < CATALOGUE_FRESH_MS
        {
            return markets.clone();
        }
        // Not read: the list is a help in choosing markets, and failing here is no failure of the
        // call it helps.
        let _ = self.products();
        lock(&self.memory)
            .catalogue
            .as_ref()
            .map(|(_, markets)| markets.clone())
            .unwrap_or_default()
    }

    /// Up to `cap` markets the account is known to use, the most recently seen first, then the
    /// euro markets of what it holds.
    pub(super) fn candidate_markets(&self, cap: usize) -> Vec<String> {
        let (mut markets, assets) = {
            let memory = lock(&self.memory);
            let mut seen: Vec<(&String, &i64)> = memory.markets.iter().collect();
            seen.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
            (
                seen.into_iter()
                    .map(|(market, _)| market.clone())
                    .collect::<Vec<_>>(),
                memory.assets.clone(),
            )
        };
        if markets.len() < cap && !assets.is_empty() {
            let listed = self.trading_markets();
            for asset in assets {
                let market = format!("{asset}-EUR");
                if !markets.contains(&market) && listed.contains(&market) {
                    markets.push(market);
                }
            }
        }
        markets.truncate(cap);
        markets
    }

    fn market_specs(&self, rows: Vec<MarketDto>) -> Vec<ProductSpec> {
        let now = self.clock.now_ms();
        let mut specs: Vec<ProductSpec> =
            rows.iter().filter_map(|dto| spec_from(dto, now)).collect();
        specs.sort_by(|a, b| a.id.cmp(&b.id));
        specs
    }
}

impl Connection for BitvavoConnection {
    fn broker(&self) -> BrokerId {
        super::descriptor::ID
    }

    fn session(&self) -> &Session {
        &self.session
    }

    fn balances(&self) -> Result<Vec<Balance>> {
        let id = self
            .session
            .accounts
            .first()
            .map(|account| account.id.clone())
            .unwrap_or_default();
        let rows: Vec<BalanceDto> = rows_of(self.api.read("/v2/balance", &[])?);
        let mut balances = Vec::with_capacity(rows.len());
        {
            let mut memory = lock(&self.memory);
            // What is held now replaces what was held before.
            memory.assets.clear();
            for row in &rows {
                Self::note_asset(&mut memory, row);
            }
        }
        for row in rows {
            let asset = row.symbol.trim().to_ascii_uppercase();
            let (Some(available), held) = (
                opt_decimal(&row.available),
                opt_decimal(&row.in_order).unwrap_or(Decimal::ZERO),
            ) else {
                continue;
            };
            if asset.is_empty() || (available <= Decimal::ZERO && held <= Decimal::ZERO) {
                continue;
            }
            balances.push(Balance {
                account: id.clone(),
                asset,
                available,
                held,
            });
        }
        Ok(balances)
    }

    fn products(&self) -> Result<Vec<ProductSpec>> {
        let rows: Vec<MarketDto> = rows_of(self.api.read("/v2/markets", &[])?);
        if rows.is_empty() {
            return Err(unreadable("the list of markets"));
        }
        let specs = self.market_specs(rows);
        let trading: Vec<String> = specs
            .iter()
            .filter(|spec| spec.restrictions.blocked_reason().is_none())
            .map(|spec| spec.id.as_str().to_owned())
            .collect();
        lock(&self.memory).catalogue = Some((self.clock.now_ms(), trading));
        Ok(specs)
    }

    fn product(&self, id: &ProductId) -> Result<ProductSpec> {
        let unavailable = || {
            BrokerError::new(
                ErrorKind::Unsupported,
                format!("{id} is not a market that Bitvavo lists, so it is not offered."),
            )
        };
        let Some(market) = symbol_of(id.as_str()).filter(|market| market == id.as_str()) else {
            return Err(unavailable());
        };
        let row = match self.api.read("/v2/markets", &[("market", &market)]) {
            Ok(row) => row,
            // Bitvavo answers a market it does not list with 400 and its code 205.
            Err(error) if matches!(error.kind, ErrorKind::NotFound | ErrorKind::Invalid) => {
                return Err(unavailable());
            }
            Err(error) => return Err(error),
        };
        // One market is an object; a list of one is read the same.
        let dto: MarketDto = match row {
            Value::Array(rows) => rows.into_iter().next().and_then(object_of),
            other => object_of(other),
        }
        .ok_or_else(|| unreadable("the market's rules"))?;
        spec_from(&dto, self.clock.now_ms())
            .filter(|spec| &spec.id == id)
            .ok_or_else(unavailable)
    }

    fn quote(&self, id: &ProductId) -> Result<Quote> {
        let none = || BrokerError::new(ErrorKind::NotFound, "There are no prices for that market.");
        let Some(market) = symbol_of(id.as_str()).filter(|market| market == id.as_str()) else {
            return Err(none());
        };
        let book = match self.api.read("/v2/ticker/book", &[("market", &market)]) {
            Ok(book) => book,
            Err(error) if matches!(error.kind, ErrorKind::NotFound | ErrorKind::Invalid) => {
                return Err(none());
            }
            Err(error) => return Err(error),
        };
        let price = |value: Option<&Value>| {
            value
                .and_then(Value::as_str)
                .and_then(parse_decimal)
                .filter(|price| *price > Decimal::ZERO)
        };
        let bid = price(book.get("bid"));
        let ask = price(book.get("ask"));
        // The last price is a second request; the best prices are what an order needs, so a
        // failure of it is not one of the quote.
        let last = self
            .api
            .read("/v2/ticker/price", &[("market", &market)])
            .ok()
            .and_then(|value| price(value.get("price")));
        if bid.is_none() && ask.is_none() && last.is_none() {
            return Err(none());
        }
        // Bitvavo stamps none of these: they are stamped with when they were asked.
        Ok(Quote {
            bid,
            ask,
            last,
            time_ms: self.clock.now_ms(),
        })
    }

    fn preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        self.do_preview(draft)
    }

    fn place(&self, draft: &OrderDraft, client_id: &ClientOrderId) -> Result<PlacedOrder> {
        self.do_place(draft, client_id)
    }

    fn cancel(&self, orders: &[OrderId]) -> Result<Vec<CancelResult>> {
        self.do_cancel(orders)
    }

    fn preview_edit(&self, order: &LiveOrder, change: &OrderChange) -> Result<EditPreview> {
        self.do_preview_edit(order, change)
    }

    fn amend(&self, order: &LiveOrder, change: &OrderChange) -> Result<EditOutcome> {
        self.do_amend(order, change)
    }

    fn order(&self, id: &OrderId) -> Result<LiveOrder> {
        self.do_order(id)
    }

    fn open_orders(&self) -> Result<Vec<LiveOrder>> {
        self.do_open_orders()
    }

    fn order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        self.do_order_history(filter, cursor)
    }

    fn fills(&self, filter: &FillFilter, cursor: Option<&str>) -> Result<Page<LiveFill>> {
        self.do_fills(filter, cursor)
    }

    fn find_by_client_id(
        &self,
        client_id: &ClientOrderId,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        self.do_find(client_id, None, since_ms)
    }

    fn find_submission(
        &self,
        client_id: &ClientOrderId,
        product: &ProductId,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        self.do_find(client_id, Some(product), since_ms)
    }

    fn fee_summary(&self) -> Result<FeeSummary> {
        let fees: FeesDto = object_of(self.api.read("/v2/account/fees", &[])?)
            .ok_or_else(|| unreadable("the fees"))?;
        let tier = match &fees.tier {
            Some(Value::String(tier)) => tier.clone(),
            Some(Value::Number(tier)) => tier.to_string(),
            _ => String::new(),
        };
        Ok(FeeSummary {
            tier: if tier.is_empty() {
                "Bitvavo fee category A".to_owned()
            } else {
                format!("Bitvavo fee tier {tier} (category A)")
            },
            maker_rate: opt_decimal(&fees.maker),
            taker_rate: opt_decimal(&fees.taker),
        })
    }

    fn open_stream(&self, sink: Arc<dyn EventSink>) -> Result<StreamHandle> {
        Ok(stream::spawn(
            stream::Config {
                url: self.ws_url.clone(),
                scrubber: self.api_scrubber(),
                signer: Arc::clone(&self.signer),
                timing: self.timing,
                network: Arc::clone(&self.network),
                name: "bitvavo-account-stream",
            },
            Arc::new(RememberingSink {
                inner: sink,
                memory: Arc::clone(&self.memory),
                clock: Arc::clone(&self.clock),
            }),
        ))
    }

    fn capabilities(&self, spec: &ProductSpec) -> Capabilities {
        if let Some(reason) = spec.restrictions.blocked_reason() {
            return Capabilities::blocked(reason);
        }
        let mut order_types = vec![OrderType::Limit];
        if !spec.restrictions.limit_only {
            order_types.insert(0, OrderType::Market);
            order_types.push(OrderType::StopLimit);
        }
        Capabilities {
            tradable: Tradability::Yes,
            order_types,
            tif: vec![
                TifKind::GoodTilCancelled,
                TifKind::ImmediateOrCancel,
                TifKind::FillOrKill,
            ],
            // A stop-limit lasts until it is cancelled.
            stop_limit_tif: vec![TifKind::GoodTilCancelled],
            post_only: true,
            // A market order may be sized in the quote asset ("spend 25 EUR").
            quote_sized_market: true,
            // PUT changes the order in place, under the same id.
            native_edit: true,
            atomic_replace: false,
            brackets: false,
            margin: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_account_is_named_by_a_fingerprint_that_shows_nothing_of_the_key() {
        let a =
            account_fingerprint("a-key-that-is-sixty-four-characters-long-0123456789abcdefghijk");
        assert_eq!(
            a,
            account_fingerprint("a-key-that-is-sixty-four-characters-long-0123456789abcdefghijk")
        );
        assert_ne!(a, account_fingerprint("another-key"));
        assert!(a.starts_with("key-") && a.len() == 4 + 16);
        assert!(!a.contains("a-key"));
    }

    #[test]
    fn one_odd_row_does_not_fail_a_list() {
        let rows: Vec<BalanceDto> = rows_of(serde_json::json!([
            {"symbol": "BTC", "available": "1", "inOrder": "0"},
            7,
            {"symbol": "ETH", "available": "2", "inOrder": "1"}
        ]));
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows_of::<BalanceDto>(serde_json::json!({"not": "a list"})).len(),
            0
        );
    }
}
