//! One authenticated Binance session.

use rust_decimal::Decimal;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use super::BASE_URL;
use super::descriptor::{DESCRIPTOR, FIELD_API_KEY, FIELD_SECRET_KEY, ID};
use super::mapping::{Listing, TypeSet, spec_from, translate};
use super::signer::BinanceSigner;
use super::stream::{self, WS_URL};
use super::wire::{
    AccountDto, ApiRestrictions, BookTicker, ExchangeInfo, Rates, ServerTime, parse_decimal,
};
use crate::adapter::{Clock, Connection, Env, Session, StreamHandle, StreamTiming};
use crate::auth::RequestSigner;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;
use crate::model::capabilities::{Capabilities, Tradability};
use crate::model::events::EventSink;
use crate::model::orders::{
    CancelResult, EditOutcome, EditPreview, Executions, FeeSummary, FillFilter, HistoryFilter,
    OrderChange, OrderPreview, Page, PlacedOrder,
};
use crate::model::types::{
    AccountId, AccountKind, AccountRef, Balance, BrokerId, ClientOrderId, LiveFill, LiveOrder,
    OrderDraft, OrderId, OrderType, Permissions, ProductId, ProductSpec, Quote, TifKind,
};
use crate::net::Network;
use crate::scrub::Scrubber;
use crate::secret::Credentials;

/// How many markets are remembered as ones the account has traded in this session.
const ACTIVE_MARKETS: usize = 10;
/// Binance's code for a market it does not have.
const INVALID_SYMBOL: &str = "-1121";

/// The account's commission rates, as fractions.
#[derive(Clone, Copy, Debug)]
pub struct CommissionRates {
    pub maker: Decimal,
    pub taker: Decimal,
    pub buyer: Decimal,
    pub seller: Decimal,
}

impl CommissionRates {
    fn from_wire(rates: &Rates) -> Option<Self> {
        Some(Self {
            maker: parse_decimal(&rates.maker)?,
            taker: parse_decimal(&rates.taker)?,
            buyer: parse_decimal(&rates.buyer).unwrap_or(Decimal::ZERO),
            seller: parse_decimal(&rates.seller).unwrap_or(Decimal::ZERO),
        })
    }
}

pub struct BinanceConnection {
    pub(super) http: HttpClient,
    session: Session,
    pub(super) clock: Arc<dyn Clock>,
    signer: Arc<BinanceSigner>,
    ws_url: String,
    timing: StreamTiming,
    network: Arc<dyn Network>,
    /// Binance lists orders and trades one market at a time. These are the markets the account has
    /// been seen to use during this session (an open order, a placed order, a lookup), oldest first.
    active: Mutex<Vec<String>>,
    /// Per market: its assets and the kinds of order it takes, as the market list said.
    listings: Mutex<HashMap<String, Listing>>,
    rates: Mutex<Option<CommissionRates>>,
}

pub(super) fn unreadable(what: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        format!("Binance sent {what} that could not be read."),
    )
}

pub(super) fn decode<T: serde::de::DeserializeOwned>(
    value: serde_json::Value,
    what: &str,
) -> Result<T> {
    serde_json::from_value(value).map_err(|_| unreadable(what))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl BinanceConnection {
    /// Checks the key and reads what it may do. Reads only.
    pub fn open(credentials: &Credentials, env: &Env) -> Result<Self> {
        if !DESCRIPTOR.missing_fields(credentials).is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Enter the API key and the secret key.",
            ));
        }
        let key = credentials.get(FIELD_API_KEY).unwrap_or_default();
        let secret = credentials.get(FIELD_SECRET_KEY).unwrap_or_default();
        let signer = Arc::new(BinanceSigner::new(key, secret, Arc::clone(&env.clock)));
        let http = HttpClient::new(
            env.base_url().unwrap_or(BASE_URL),
            Arc::clone(&signer) as Arc<dyn RequestSigner>,
            Scrubber::new(credentials.secret_values()),
            env.request_gap(DESCRIPTOR.min_request_gap_ms),
            Arc::clone(env.network()),
        );

        // A signed request is refused when its time is outside a few seconds of Binance's own, so
        // the difference is measured first and every timestamp is corrected by it.
        let before = env.clock.now_ms();
        let time: ServerTime = decode(
            http.get("/api/v3/time", &[]).map_err(translate)?,
            "the exchange's time",
        )?;
        let after = env.clock.now_ms();
        if time.server_time <= 0 {
            return Err(unreadable("the exchange's time"));
        }
        signer.set_offset(time.server_time - (before + after) / 2);

        let restrictions: ApiRestrictions = decode(
            http.get("/sapi/v1/account/apiRestrictions", &[])
                .map_err(translate)?,
            "the key's permissions",
        )?;
        if !restrictions.enable_reading {
            return Err(BrokerError::new(
                ErrorKind::Permission,
                "This API key cannot read account data. Tick Enable Reading on the key.",
            ));
        }
        let account: AccountDto = decode(
            http.get("/api/v3/account", &[("omitZeroBalances", "true")])
                .map_err(translate)?,
            "the account",
        )?;
        // The account id scopes the record of unconfirmed orders: a stand-in shared by two
        // accounts would let one show the other's.
        if account.uid <= 0 {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Binance did not say which account this key belongs to.",
            ));
        }
        let id = account.uid.to_string();
        let session = Session {
            permissions: Permissions {
                can_view: true,
                can_trade: restrictions.enable_spot_and_margin_trading && account.can_trade,
                trade_unstated: false,
                can_transfer: restrictions.enable_withdrawals
                    || restrictions.enable_internal_transfer
                    || restrictions.permits_universal_transfer,
            },
            accounts: vec![AccountRef {
                id: AccountId::new(id),
                label: "Spot account".to_owned(),
                kind: AccountKind::Spot,
            }],
        };
        Ok(Self {
            http,
            session,
            clock: Arc::clone(&env.clock),
            signer,
            ws_url: env.ws_url().unwrap_or(WS_URL).to_owned(),
            timing: env.stream_timing,
            network: Arc::clone(env.network()),
            active: Mutex::new(Vec::new()),
            listings: Mutex::new(HashMap::new()),
            rates: Mutex::new(CommissionRates::from_wire(&account.commission_rates)),
        })
    }

    /// A signed or public read, with Binance's credential codes put right.
    pub(super) fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<serde_json::Value> {
        self.http.get(path, query).map_err(translate)
    }

    pub(super) fn account_id(&self) -> AccountId {
        self.session
            .accounts
            .first()
            .map(|a| a.id.clone())
            .unwrap_or_default()
    }

    /// Notes that the account uses `symbol`, so that orders and trades are listed for it.
    pub(super) fn remember(&self, symbol: &str) {
        let mut active = lock(&self.active);
        if let Some(position) = active.iter().position(|s| s == symbol) {
            active.remove(position);
        }
        active.push(symbol.to_owned());
        if active.len() > ACTIVE_MARKETS {
            active.remove(0);
        }
    }

    pub(super) fn active_markets(&self) -> Vec<String> {
        lock(&self.active).clone()
    }

    pub(super) fn rates(&self) -> Option<CommissionRates> {
        *lock(&self.rates)
    }

    /// A market's assets and order types: from the market list when it was read, else asked for.
    pub(super) fn listing(&self, symbol: &str) -> Option<Listing> {
        if let Some(known) = lock(&self.listings).get(symbol) {
            return Some(known.clone());
        }
        self.product(&ProductId::new(symbol)).ok()?;
        lock(&self.listings).get(symbol).cloned()
    }

    /// As [`Self::listing`], but `None` only when Binance answered that it does not offer the market.
    /// Not being able to ask is an error: what is worked out from the assets would be wrong for good.
    pub(super) fn listing_or_unlisted(&self, symbol: &str) -> Result<Option<Listing>> {
        if let Some(known) = lock(&self.listings).get(symbol) {
            return Ok(Some(known.clone()));
        }
        match self.product(&ProductId::new(symbol)) {
            Ok(_) => Ok(lock(&self.listings).get(symbol).cloned()),
            Err(error)
                if error.kind == ErrorKind::Unsupported
                    || error.code.as_deref() == Some(INVALID_SYMBOL) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn read_account(&self) -> Result<AccountDto> {
        let account: AccountDto = decode(
            self.get("/api/v3/account", &[("omitZeroBalances", "true")])?,
            "the account",
        )?;
        *lock(&self.rates) = CommissionRates::from_wire(&account.commission_rates);
        Ok(account)
    }

    fn keep(&self, specs: Vec<(ProductSpec, Listing)>) -> Vec<ProductSpec> {
        let mut listings = lock(&self.listings);
        specs
            .into_iter()
            .map(|(spec, listing)| {
                listings.insert(spec.id.as_str().to_owned(), listing);
                spec
            })
            .collect()
    }
}

impl Connection for BinanceConnection {
    fn broker(&self) -> BrokerId {
        ID
    }

    fn session(&self) -> &Session {
        &self.session
    }

    fn balances(&self) -> Result<Vec<Balance>> {
        let account = self.read_account()?;
        let id = self.account_id();
        Ok(account
            .balances
            .into_iter()
            .filter_map(|balance| {
                let available = parse_decimal(&balance.free)?;
                let held = parse_decimal(&balance.locked).unwrap_or(Decimal::ZERO);
                Some(Balance {
                    account: id.clone(),
                    asset: balance.asset,
                    available,
                    held,
                })
            })
            .collect())
    }

    fn products(&self) -> Result<Vec<ProductSpec>> {
        let info: ExchangeInfo = decode(
            self.get(
                "/api/v3/exchangeInfo",
                &[("permissions", "SPOT"), ("showPermissionSets", "false")],
            )?,
            "the market list",
        )?;
        let now = self.clock.now_ms();
        let specs = info
            .symbols
            .iter()
            .filter_map(|dto| spec_from(dto, now))
            .collect();
        Ok(self.keep(specs))
    }

    fn product(&self, id: &ProductId) -> Result<ProductSpec> {
        let info: ExchangeInfo = decode(
            self.get("/api/v3/exchangeInfo", &[("symbol", id.as_str())])?,
            "the market",
        )?;
        let now = self.clock.now_ms();
        let found = info
            .symbols
            .iter()
            .find(|dto| dto.symbol == id.as_str())
            .and_then(|dto| spec_from(dto, now));
        match found {
            Some(entry) => Ok(self.keep(vec![entry]).remove(0)),
            None => Err(BrokerError::new(
                ErrorKind::Unsupported,
                format!(
                    "{id} is not a market that can be traded here, or Binance did not state all of \
                     its trading rules, so it is not offered."
                ),
            )),
        }
    }

    fn quote(&self, id: &ProductId) -> Result<Quote> {
        // Binance's best prices carry no time. The price is asked for just now, so it is stamped
        // with the moment it was asked for: no later than the price is true.
        let asked = self.clock.now_ms();
        let book: BookTicker = decode(
            self.get("/api/v3/ticker/bookTicker", &[("symbol", id.as_str())])?,
            "the best prices",
        )?;
        let price = |text: &str| parse_decimal(text).filter(|v| *v > Decimal::ZERO);
        let (bid, ask) = (price(&book.bid_price), price(&book.ask_price));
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
            time_ms: asked,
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

    fn preview_edit(&self, _order: &LiveOrder, _change: &OrderChange) -> Result<EditPreview> {
        Err(not_editable())
    }

    fn amend(&self, _order: &LiveOrder, _change: &OrderChange) -> Result<EditOutcome> {
        Err(not_editable())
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

    fn executions_after(
        &self,
        product: &ProductId,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Executions> {
        self.do_executions_after(product, after, limit)
    }

    fn find_by_client_id(
        &self,
        _client_id: &ClientOrderId,
        _since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        // Binance finds an order by client id only within a market. Searching the markets this
        // session happens to know would answer "no such order" for a live order in any other, and
        // after a restart in all of them; that answer lets a retry place the order twice.
        Err(BrokerError::new(
            ErrorKind::Unsupported,
            "Binance looks an order up by its client id within a market. Ask with the market.",
        ))
    }

    fn find_submission(
        &self,
        client_id: &ClientOrderId,
        product: &ProductId,
        _since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        self.do_find(product.as_str(), client_id)
    }

    fn fee_summary(&self) -> Result<FeeSummary> {
        let account = self.read_account()?;
        let rates = CommissionRates::from_wire(&account.commission_rates);
        let mut tier = account.account_type.to_lowercase();
        if let Some(first) = tier.get_mut(0..1) {
            first.make_ascii_uppercase();
        }
        Ok(FeeSummary {
            tier,
            maker_rate: rates.map(|r| r.maker),
            taker_rate: rates.map(|r| r.taker),
        })
    }

    fn open_stream(&self, sink: Arc<dyn EventSink>) -> Result<StreamHandle> {
        Ok(stream::spawn(
            stream::Config {
                url: self.ws_url.clone(),
                scrubber: self.http.scrubber().clone(),
                signer: Arc::clone(&self.signer),
                timing: self.timing,
                network: Arc::clone(&self.network),
            },
            sink,
        ))
    }

    fn capabilities(&self, spec: &ProductSpec) -> Capabilities {
        if !self.session.permissions.can_trade {
            return Capabilities::blocked(
                "This API key can read but not trade. Create a key with Enable Spot & Margin Trading ticked.",
            );
        }
        if let Some(reason) = spec.restrictions.blocked_reason() {
            return Capabilities::blocked(reason);
        }
        let types: TypeSet = lock(&self.listings)
            .get(spec.id.as_str())
            .map_or_else(TypeSet::default, |listing| listing.types);
        let mut order_types = Vec::new();
        if types.market {
            order_types.push(OrderType::Market);
        }
        if types.limit || types.limit_maker {
            order_types.push(OrderType::Limit);
        }
        if types.stop_limit {
            order_types.push(OrderType::StopLimit);
        }
        if order_types.is_empty() {
            return Capabilities::blocked(
                "This market takes no kind of order that can be placed from here.",
            );
        }
        let tif = vec![
            TifKind::GoodTilCancelled,
            TifKind::ImmediateOrCancel,
            TifKind::FillOrKill,
        ];
        Capabilities {
            tradable: Tradability::Yes,
            order_types,
            stop_limit_tif: tif.clone(),
            tif,
            post_only: types.limit_maker,
            quote_sized_market: types.quote_sized_market,
            // Binance changes an order only by replacing it, and that is not atomic: the old order
            // is cancelled first and the new one can fail. Never done here.
            native_edit: false,
            atomic_replace: false,
            brackets: false,
        }
    }
}

fn not_editable() -> BrokerError {
    BrokerError::unsupported(
        "Binance cannot change an open order in place. Cancel it and place a new one.",
    )
}
