//! One authenticated Bitget session.

use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::BASE_URL;
use super::Environment;
use super::api::Api;
use super::descriptor::{FIELD_API_KEY, FIELD_PASSPHRASE, FIELD_SECRET_KEY};
use super::mapping::{CATEGORY, Listing, spec_from};
use super::signer::BitgetSigner;
use super::stream;
use super::wire::{
    AccountInfo, Assets, InstrumentDto, RateDto, Settings, TickerDto, parse_decimal, parse_ms,
};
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
use crate::secret::Credentials;

/// How long a market's fee rates are trusted before they are asked for again.
const RATES_FRESH_MS: i64 = 10 * 60 * 1000;
/// The market whose fee rates stand for the account in [`Connection::fee_summary`].
const REFERENCE_MARKET: &str = "BTCUSDT";

const SERVER_TIME: &str = "/api/v2/public/time";
const ACCOUNT_INFO: &str = "/api/v3/account/info";
const SETTINGS: &str = "/api/v3/account/settings";
const ASSETS: &str = "/api/v3/account/assets";
const FEE_RATE: &str = "/api/v3/account/fee-rate";
const INSTRUMENTS: &str = "/api/v3/market/instruments";
const TICKERS: &str = "/api/v3/market/tickers";

/// The fee rates of one market, as fractions.
#[derive(Clone, Copy, Debug)]
pub struct Rates {
    pub maker: Decimal,
    pub taker: Decimal,
}

pub struct BitgetConnection {
    pub(super) api: Arc<Api>,
    session: Session,
    pub(super) clock: Arc<dyn Clock>,
    ws_url: String,
    /// Which of the two accounts this is.
    broker: BrokerId,
    timing: StreamTiming,
    network: Arc<dyn Network>,
    listings: Mutex<HashMap<String, Listing>>,
    rates: Mutex<HashMap<String, (i64, Rates)>>,
}

pub(super) fn unreadable(what: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        format!("Bitget sent {what} that could not be read."),
    )
}

/// A value of the shape the documentation gives, or the error that says Bitget's answer was not.
pub(super) fn decode<T: DeserializeOwned>(value: Value, what: &str) -> Result<T> {
    serde_json::from_value(value).map_err(|_| unreadable(what))
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl BitgetConnection {
    /// Checks the key, that the account is a Unified Trading Account, and what the key may do.
    /// Reads only.
    pub(super) fn open(
        environment: &'static Environment,
        credentials: &Credentials,
        env: &Env,
    ) -> Result<Self> {
        let descriptor = environment.descriptor;
        if !descriptor.missing_fields(credentials).is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Enter the API key, the secret key and the passphrase.",
            ));
        }
        let field = |key| credentials.get(key).unwrap_or_default();
        let signer = Arc::new(
            BitgetSigner::new(
                field(FIELD_API_KEY),
                field(FIELD_SECRET_KEY),
                field(FIELD_PASSPHRASE),
                Arc::clone(&env.clock),
            )
            .demo(environment.demo),
        );
        let secrets: Vec<String> = credentials.secret_values().map(str::to_owned).collect();
        let http = HttpClient::new(
            env.base_url().unwrap_or(BASE_URL),
            Arc::clone(&signer) as Arc<dyn RequestSigner>,
            crate::scrub::Scrubber::new(secrets.iter().map(String::as_str)),
            env.request_gap(descriptor.min_request_gap_ms),
            Arc::clone(env.network()),
        );
        let api = Arc::new(Api::new(http, Arc::clone(&signer)));

        // A signed request is refused when its time is outside Bitget's window, so the difference
        // is measured first. The time is public; a failure to read it leaves the clock as it is.
        let before = env.clock.now_ms();
        if let Ok(data) = api.read(SERVER_TIME, &[]) {
            let after = env.clock.now_ms();
            let server_ms = data
                .get("serverTime")
                .and_then(Value::as_str)
                .map_or(0, parse_ms);
            if server_ms > 0 {
                signer.set_offset(server_ms - (before + after) / 2);
            }
        }

        // The account id scopes the record of unconfirmed orders: a stand-in shared by two
        // accounts would let one show the other's.
        let info: AccountInfo = decode(api.read(ACCOUNT_INFO, &[])?, "the account")?;
        if info.user_id.is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Bitget did not say which account this key belongs to.",
            ));
        }
        // A Classic account is refused here (code 25245).
        let settings: Settings = decode(api.read(SETTINGS, &[])?, "the account's settings")?;
        if matches!(settings.account_mode.as_str(), "upgrading" | "switching") {
            return Err(BrokerError::new(
                ErrorKind::Transient,
                "Bitget is still switching this account's mode. Try again in a few minutes.",
            ));
        }
        // The balances are read once here, so a key that cannot read them is refused now.
        decode::<Assets>(api.read(ASSETS, &[])?, "the balances")?;

        let has = |name: &str| info.permissions.iter().any(|p| p == name);
        let stated = !info.permissions.is_empty();
        let read_only = info.perm_type.eq_ignore_ascii_case("read-only");
        let session = Session {
            permissions: Permissions {
                can_view: true,
                can_trade: !read_only && (!stated || has("uta_trade")),
                trade_unstated: !read_only && !stated,
                can_transfer: info
                    .permissions
                    .iter()
                    .any(|p| p.contains("withdraw") || p.contains("transfer")),
            },
            accounts: vec![AccountRef {
                id: AccountId::new(info.user_id),
                label: environment.label.to_owned(),
                kind: AccountKind::Spot,
            }],
        };
        Ok(Self {
            api,
            session,
            clock: Arc::clone(&env.clock),
            ws_url: env.ws_url().unwrap_or(environment.ws_url).to_owned(),
            broker: descriptor.id,
            timing: env.stream_timing,
            network: Arc::clone(env.network()),
            listings: Mutex::new(HashMap::new()),
            rates: Mutex::new(HashMap::new()),
        })
    }

    fn account_id(&self) -> AccountId {
        self.session
            .accounts
            .first()
            .map(|a| a.id.clone())
            .unwrap_or_default()
    }

    pub(super) fn block_reason(&self) -> Option<&'static str> {
        (!self.session.permissions.can_trade).then_some(
            "This API key can read but not trade. Give it read and write access to Unified account trade in Bitget's API settings.",
        )
    }

    /// The assets of a market, as the market list gave them (asked for if it has not yet).
    pub(super) fn listing_of(&self, symbol: &str) -> Option<Listing> {
        if let Some(found) = lock(&self.listings).get(symbol) {
            return Some(found.clone());
        }
        self.read_specs(Some(symbol)).ok()?;
        lock(&self.listings).get(symbol).cloned()
    }

    /// The fee rates of a market. Estimates only: the order's own fee is what is charged.
    pub(super) fn rates_for(&self, product: &ProductId) -> Option<Rates> {
        let now = self.clock.now_ms();
        if let Some((fetched, rates)) = lock(&self.rates).get(product.as_str())
            && now - fetched < RATES_FRESH_MS
        {
            return Some(*rates);
        }
        let dto = self.read_rates(product.as_str()).ok()?;
        let rates = Rates {
            maker: parse_decimal(&dto.maker_fee_rate)?,
            taker: parse_decimal(&dto.taker_fee_rate)?,
        };
        lock(&self.rates).insert(product.as_str().to_owned(), (now, rates));
        Some(rates)
    }

    fn read_rates(&self, symbol: &str) -> Result<RateDto> {
        let data = self
            .api
            .read(FEE_RATE, &[("category", CATEGORY), ("symbol", symbol)])?;
        decode(data, "the fee schedule")
    }

    /// The markets Bitget lists (or one of them), with their rules. Every market's assets are
    /// remembered.
    fn read_specs(&self, symbol: Option<&str>) -> Result<Vec<ProductSpec>> {
        let now = self.clock.now_ms();
        let mut query = vec![("category", CATEGORY)];
        query.extend(symbol.map(|s| ("symbol", s)));
        let data = self.api.read(INSTRUMENTS, &query)?;
        let rows: Vec<InstrumentDto> = decode(data, "the market list")?;
        let mut specs = Vec::new();
        for dto in &rows {
            if let Some((spec, listing)) = spec_from(dto, now) {
                lock(&self.listings).insert(dto.symbol.clone(), listing);
                specs.push(spec);
            }
        }
        Ok(specs)
    }
}

/// A market Bitget does not have (`25100`) is not an error of the request.
fn unknown_market(error: &BrokerError) -> bool {
    error.code.as_deref() == Some("25100")
}

impl Connection for BitgetConnection {
    fn broker(&self) -> BrokerId {
        self.broker
    }

    fn session(&self) -> &Session {
        &self.session
    }

    fn balances(&self) -> Result<Vec<Balance>> {
        let list: Assets = decode(self.api.read(ASSETS, &[])?, "the balances")?;
        let id = self.account_id();
        Ok(list
            .assets
            .into_iter()
            .filter(|row| !row.coin.is_empty())
            .filter_map(|row| {
                Some(Balance {
                    account: id.clone(),
                    available: parse_decimal(&row.available)?.max(Decimal::ZERO),
                    held: parse_decimal(&row.locked)
                        .unwrap_or(Decimal::ZERO)
                        .max(Decimal::ZERO),
                    asset: row.coin,
                })
            })
            .collect())
    }

    fn products(&self) -> Result<Vec<ProductSpec>> {
        self.read_specs(None)
    }

    fn product(&self, id: &ProductId) -> Result<ProductSpec> {
        let specs = match self.read_specs(Some(id.as_str())) {
            Err(error) if unknown_market(&error) => Vec::new(),
            other => other?,
        };
        specs.into_iter().find(|spec| &spec.id == id).ok_or_else(|| {
            BrokerError::new(
                ErrorKind::Unsupported,
                format!(
                    "{id} is not a market that can be traded here, or Bitget did not state all of \
                     its trading rules, so it is not offered."
                ),
            )
        })
    }

    fn quote(&self, id: &ProductId) -> Result<Quote> {
        let none = || BrokerError::new(ErrorKind::NotFound, "There are no prices for that market.");
        let data = self
            .api
            .read(TICKERS, &[("category", CATEGORY), ("symbol", id.as_str())])
            .map_err(|error| {
                if unknown_market(&error) {
                    none()
                } else {
                    error
                }
            })?;
        let rows: Vec<TickerDto> = decode(data, "the prices")?;
        let ticker = rows
            .into_iter()
            .find(|row| row.symbol == id.as_str())
            .ok_or_else(none)?;
        let price = |text: &str| parse_decimal(text).filter(|v| *v > Decimal::ZERO);
        let (bid, ask, last) = (
            price(&ticker.bid_price),
            price(&ticker.ask_price),
            price(&ticker.last_price),
        );
        if bid.is_none() && ask.is_none() && last.is_none() {
            return Err(none());
        }
        let time = parse_ms(&ticker.ts);
        Ok(Quote {
            bid,
            ask,
            last,
            // A ticker that carries no time is stamped with when it was asked.
            time_ms: if time > 0 { time } else { self.clock.now_ms() },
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
        self.do_find(client_id, since_ms)
    }

    fn fee_summary(&self) -> Result<FeeSummary> {
        let dto = self.read_rates(REFERENCE_MARKET)?;
        // The schedule is per market: BTCUSDT's stands for the account. No tier is stated.
        Ok(FeeSummary {
            tier: String::new(),
            maker_rate: parse_decimal(&dto.maker_fee_rate),
            taker_rate: parse_decimal(&dto.taker_fee_rate),
        })
    }

    fn open_stream(&self, sink: Arc<dyn EventSink>) -> Result<StreamHandle> {
        Ok(stream::spawn(
            stream::Config {
                url: self.ws_url.clone(),
                api: Arc::clone(&self.api),
                timing: self.timing,
                network: Arc::clone(&self.network),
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
        }
        Capabilities {
            tradable: Tradability::Yes,
            order_types,
            tif: vec![
                TifKind::GoodTilCancelled,
                TifKind::ImmediateOrCancel,
                TifKind::FillOrKill,
            ],
            stop_limit_tif: Vec::new(),
            post_only: true,
            // A market buy is an amount to spend (see `mapping::order_body`).
            quote_sized_market: true,
            native_edit: true,
            atomic_replace: false,
            brackets: false,
        }
    }
}
