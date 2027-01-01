//! One authenticated Alpaca session.

use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use super::api::Api;
use super::descriptor::{FIELD_KEY_ID, FIELD_SECRET_KEY};
use super::mapping::{self, spec_from, symbol_of};
use super::signer::AlpacaSigner;
use super::stream;
use super::wire::{AccountDto, AssetDto, PositionDto, number_decimal, opt_decimal, parse_time_ms};
use super::{DATA_URL, Environment};
use crate::adapter::{Clock, Connection, Env, Session, StreamHandle, StreamTiming};
use crate::auth::RequestSigner;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;
use crate::model::capabilities::{Capabilities, Tradability};
use crate::model::events::EventSink;
use crate::model::orders::{
    CancelResult, EditOutcome, EditPreview, FeeSummary, FillFilter, HistoryFilter, OrderChange,
    OrderPreview, Page, PlacedOrder,
};
use crate::model::types::{
    AccountId, AccountKind, AccountRef, Balance, BrokerId, ClientOrderId, LiveFill, LiveOrder,
    OrderDraft, OrderId, OrderType, Permissions, ProductId, ProductSpec, Quote, TifKind,
};
use crate::net::Network;
use crate::scrub::Scrubber;
use crate::secret::Credentials;

/// Why an account cannot place orders, when it cannot. A key that reads is always usable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum TradeBlock {
    /// Alpaca has blocked the account itself.
    Blocked,
    /// Alpaca has blocked trading in the account.
    TradingBlocked,
    /// The account's own settings suspend trading.
    Suspended,
    /// The account is not active (its status, in Alpaca's word).
    Inactive(String),
    /// The account is held in a currency other than the US dollar.
    Currency(String),
}

pub struct AlpacaConnection {
    pub(super) env: &'static Environment,
    pub(super) api: Arc<Api>,
    /// The market-data API, which answers prices.
    data: Arc<Api>,
    signer: Arc<AlpacaSigner>,
    session: Session,
    pub(super) clock: Arc<dyn Clock>,
    ws_url: String,
    timing: StreamTiming,
    network: Arc<dyn Network>,
    secrets: Vec<String>,
    block: Option<TradeBlock>,
    /// Tickers this connection has read from Alpaca as stocks or ETFs it lists: an order for one
    /// of them does not ask again.
    pub(super) listed: Mutex<HashSet<String>>,
}

pub(super) fn unreadable(what: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        format!("Alpaca sent {what} that could not be read."),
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

/// A page of a listing as Alpaca sent it, and what could be read of it.
///
/// Whether a page is the last is a fact about what Alpaca sent, not about how many rows could be
/// read: a full page with one odd row is still a full page, and the next one starts after the odd
/// row too. So the length and the last id are taken from the raw rows.
pub(super) struct RawPage<T> {
    /// The rows that could be read, in order.
    pub rows: Vec<T>,
    /// How many rows Alpaca sent, readable or not.
    pub sent: usize,
    /// The `key` of the last row Alpaca sent, readable or not.
    pub last_key: Option<String>,
}

/// Splits `value` (an array) into [`RawPage::rows`], skipping those that cannot be read, and the
/// raw count and last `key` (`id`) that paging follows.
pub(super) fn page_of<T: DeserializeOwned>(value: Value, key: &str) -> RawPage<T> {
    let raw = match value {
        Value::Array(rows) => rows,
        _ => Vec::new(),
    };
    let sent = raw.len();
    let last_key = raw
        .last()
        .and_then(|row| row.get(key))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let rows = raw
        .into_iter()
        .filter_map(|row| serde_json::from_value(row).ok())
        .collect();
    RawPage {
        rows,
        sent,
        last_key,
    }
}

/// An object as a `T`.
pub(super) fn object_of<T: DeserializeOwned>(value: Value) -> Option<T> {
    serde_json::from_value(value).ok()
}

impl AlpacaConnection {
    /// Checks the key and reads what the account may do. Reads only.
    pub(super) fn open(
        environment: &'static Environment,
        credentials: &Credentials,
        env: &Env,
    ) -> Result<Self> {
        if !environment
            .descriptor
            .missing_fields(credentials)
            .is_empty()
        {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Enter the API key ID and the secret key.",
            ));
        }
        let key = credentials.get(FIELD_KEY_ID).unwrap_or_default();
        let secret = credentials.get(FIELD_SECRET_KEY).unwrap_or_default();
        let signer = Arc::new(AlpacaSigner::new(key, secret));
        let secrets: Vec<String> = credentials.secret_values().map(str::to_owned).collect();
        let gap = env.request_gap(environment.descriptor.min_request_gap_ms);
        let client = |base: &str| {
            HttpClient::new(
                base,
                Arc::clone(&signer) as Arc<dyn RequestSigner>,
                Scrubber::new(secrets.iter().map(String::as_str)),
                gap,
                Arc::clone(env.network()),
            )
        };
        // A test points both APIs at one local exchange; the real ones are two hosts.
        let trading_base = env.base_url().unwrap_or(environment.base_url);
        let data_base = env.base_url().unwrap_or(DATA_URL);
        let api = Arc::new(Api::new(
            client(trading_base),
            environment.label,
            environment.live,
        ));
        let data = Arc::new(Api::new(
            client(data_base),
            environment.label,
            environment.live,
        ));

        let account: AccountDto =
            object_of(api.read("/v2/account", &[])?).ok_or_else(|| unreadable("the account"))?;
        // The account id scopes the record of unconfirmed orders: a stand-in shared by two
        // accounts would let one show the other's.
        let id = account.id.trim();
        if id.is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Alpaca did not say which account this key belongs to.",
            ));
        }
        if opt_decimal(&account.cash).is_none() {
            return Err(unreadable("the account's cash"));
        }
        // The positions are read once here, so a key that cannot read them is refused now and not
        // on the first sync.
        api.read("/v2/positions", &[])?;

        let block = if account.account_blocked {
            Some(TradeBlock::Blocked)
        } else if account.trading_blocked {
            Some(TradeBlock::TradingBlocked)
        } else if account.trade_suspended_by_user {
            Some(TradeBlock::Suspended)
        } else if account.status != "ACTIVE" {
            Some(TradeBlock::Inactive(account.status.clone()))
        } else if !account.currency.is_empty() && account.currency != "USD" {
            Some(TradeBlock::Currency(account.currency.clone()))
        } else {
            None
        };
        let session = Session {
            permissions: Permissions {
                can_view: true,
                can_trade: block.is_none(),
                trade_unstated: false,
                // The Trading API has no endpoint that moves funds, so a key cannot.
                can_transfer: false,
            },
            accounts: vec![AccountRef {
                id: AccountId::new(id),
                label: if environment.live {
                    "Brokerage account".to_owned()
                } else {
                    "Paper account".to_owned()
                },
                kind: AccountKind::Spot,
            }],
        };
        Ok(Self {
            env: environment,
            api,
            data,
            signer,
            session,
            clock: Arc::clone(&env.clock),
            ws_url: env.ws_url().unwrap_or(environment.ws_url).to_owned(),
            timing: env.stream_timing,
            network: Arc::clone(env.network()),
            secrets,
            block,
            listed: Mutex::new(HashSet::new()),
        })
    }

    pub(super) fn account_id(&self) -> AccountId {
        self.session
            .accounts
            .first()
            .map(|a| a.id.clone())
            .unwrap_or_default()
    }

    pub(super) fn account(&self) -> Result<AccountDto> {
        object_of(self.api.read("/v2/account", &[])?).ok_or_else(|| unreadable("the account"))
    }

    pub(super) fn positions(&self) -> Result<Vec<PositionDto>> {
        Ok(rows_of::<PositionDto>(self.api.read("/v2/positions", &[])?)
            .into_iter()
            .filter(|p| p.asset_class.is_empty() || p.asset_class == "us_equity")
            .collect())
    }

    /// A word of Alpaca's, made safe to put in a sentence.
    fn safe(&self, text: &str) -> String {
        self.api
            .clean(BrokerError::new(ErrorKind::Invalid, text))
            .user_text
    }

    pub(super) fn block_reason(&self) -> Option<String> {
        let label = self.env.label;
        self.block.as_ref().map(|block| match block {
            TradeBlock::Blocked => format!("{label} has blocked this account."),
            TradeBlock::TradingBlocked => format!("{label} has blocked trading in this account."),
            TradeBlock::Suspended => {
                format!("Trading is suspended in this account's settings at {label}.")
            }
            TradeBlock::Inactive(status) => format!(
                "This account is not active at {label} (its status is {}).",
                self.safe(status)
            ),
            TradeBlock::Currency(currency) => format!(
                "This account is held in {}, not US dollars. DegenView trades only dollar accounts.",
                self.safe(currency)
            ),
        })
    }

    fn specs(&self, value: Value) -> Vec<ProductSpec> {
        let now = self.clock.now_ms();
        let mut specs: Vec<ProductSpec> = rows_of::<AssetDto>(value)
            .iter()
            .filter_map(|dto| spec_from(dto, now))
            .collect();
        specs.sort_by(|a, b| a.id.cmp(&b.id));
        specs
    }

    fn api_scrubber(&self) -> Scrubber {
        Scrubber::new(self.secrets.iter().map(String::as_str))
    }

    /// Whether `id` may go into a request path, and the path of that order.
    pub(super) fn order_path(id: &OrderId) -> Option<String> {
        mapping::is_order_id(id.as_str()).then(|| format!("/v2/orders/{}", id.as_str()))
    }
}

impl Connection for AlpacaConnection {
    fn broker(&self) -> BrokerId {
        self.env.descriptor.id
    }

    fn session(&self) -> &Session {
        &self.session
    }

    fn balances(&self) -> Result<Vec<Balance>> {
        let id = self.account_id();
        let account = self.account()?;
        let cash = opt_decimal(&account.cash).ok_or_else(|| unreadable("the account's cash"))?;
        // Cash is the dollars in the account, as Alpaca states them. Buying power is not a
        // balance: it can be several times the cash on a margin account.
        let mut balances = vec![Balance {
            account: id.clone(),
            asset: "USD".to_owned(),
            available: cash,
            held: Decimal::ZERO,
        }];
        for position in self.positions()? {
            // Only a long position is a holding; a short one is not shown or traded here.
            if !(position.side.is_empty() || position.side == "long") {
                continue;
            }
            let Some(quantity) = opt_decimal(&position.qty).filter(|q| *q > Decimal::ZERO) else {
                continue;
            };
            let available = opt_decimal(&position.qty_available)
                .unwrap_or(quantity)
                .clamp(Decimal::ZERO, quantity);
            let Some(symbol) = symbol_of(&position.symbol) else {
                continue;
            };
            balances.push(Balance {
                account: id.clone(),
                asset: symbol,
                available,
                held: quantity - available,
            });
        }
        Ok(balances)
    }

    fn products(&self) -> Result<Vec<ProductSpec>> {
        let rows = self.api.read(
            "/v2/assets",
            &[("status", "active"), ("asset_class", "us_equity")],
        )?;
        Ok(self.specs(rows))
    }

    fn product(&self, id: &ProductId) -> Result<ProductSpec> {
        let unavailable = || {
            BrokerError::new(
                ErrorKind::Unsupported,
                format!(
                    "{id} is not a stock or ETF that {} lists, so it is not offered.",
                    self.env.label
                ),
            )
        };
        let Some(symbol) = symbol_of(id.as_str()) else {
            return Err(unavailable());
        };
        let row = match self.api.read(&format!("/v2/assets/{symbol}"), &[]) {
            Ok(row) => row,
            Err(error) if error.kind == ErrorKind::NotFound => return Err(unavailable()),
            Err(error) => return Err(error),
        };
        let dto: AssetDto = object_of(row).ok_or_else(|| unreadable("the stock's rules"))?;
        spec_from(&dto, self.clock.now_ms())
            .filter(|spec| &spec.id == id)
            .ok_or_else(unavailable)
    }

    fn quote(&self, id: &ProductId) -> Result<Quote> {
        let none = || BrokerError::new(ErrorKind::NotFound, "There are no prices for that stock.");
        let Some(symbol) = symbol_of(id.as_str()) else {
            return Err(none());
        };
        // The free IEX feed: the consolidated one needs a paid plan and is refused with a 403.
        let snapshot = match self
            .data
            .read(&format!("/v2/stocks/{symbol}/snapshot"), &[("feed", "iex")])
        {
            Ok(snapshot) => snapshot,
            Err(error) if matches!(error.kind, ErrorKind::NotFound | ErrorKind::Invalid) => {
                return Err(none());
            }
            Err(error) => return Err(error),
        };
        let price = |value: Option<&Value>| {
            value
                .and_then(number_decimal)
                .filter(|price| *price > Decimal::ZERO)
        };
        let latest_quote = snapshot.get("latestQuote");
        let latest_trade = snapshot.get("latestTrade");
        let bid = price(latest_quote.and_then(|q| q.get("bp")));
        let ask = price(latest_quote.and_then(|q| q.get("ap")));
        let last = price(latest_trade.and_then(|t| t.get("p")));
        if bid.is_none() && ask.is_none() && last.is_none() {
            return Err(none());
        }
        let stamp = |value: Option<&Value>| {
            value
                .and_then(|v| v.get("t"))
                .and_then(Value::as_str)
                .and_then(parse_time_ms)
        };
        // Alpaca stamps its prices (an old stamp is how a closed market shows); one that carries
        // no time is stamped with when it was asked.
        let time = stamp(latest_quote)
            .or_else(|| stamp(latest_trade))
            .unwrap_or_else(|| self.clock.now_ms());
        Ok(Quote {
            bid,
            ask,
            last,
            time_ms: time,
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
        _since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        self.do_find(client_id)
    }

    fn replacement_of(&self, order: &LiveOrder) -> Result<Option<OrderId>> {
        self.do_replacement_of(order)
    }

    fn fee_summary(&self) -> Result<FeeSummary> {
        Ok(FeeSummary {
            tier: "Commission-free US stocks and ETFs".to_owned(),
            maker_rate: Some(Decimal::ZERO),
            taker_rate: Some(Decimal::ZERO),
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
                name: if self.env.live {
                    "alpaca-account-stream"
                } else {
                    "alpaca-paper-account-stream"
                },
            },
            sink,
        ))
    }

    fn capabilities(&self, spec: &ProductSpec) -> Capabilities {
        if let Some(reason) = self.block_reason() {
            return Capabilities::blocked(reason);
        }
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
            // A part of a share takes a day order only; the order is checked when it is built
            // (see `mapping::order_body`), because the size is not known here.
            tif: vec![
                TifKind::Day,
                TifKind::GoodTilCancelled,
                TifKind::ImmediateOrCancel,
                TifKind::FillOrKill,
            ],
            stop_limit_tif: vec![TifKind::Day, TifKind::GoodTilCancelled],
            post_only: false,
            // An amount of money to spend is for a stock that splits into parts of a share.
            quote_sized_market: spec.base_increment < Decimal::ONE,
            // PATCH replaces the order with a new one under a new id, atomically.
            native_edit: true,
            atomic_replace: true,
            brackets: false,
            margin: None,
        }
    }
}
