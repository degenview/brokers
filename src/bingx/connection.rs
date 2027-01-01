//! One authenticated BingX session.

use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::BASE_URL;
use super::api::Api;
use super::descriptor::{DESCRIPTOR, FIELD_API_KEY, FIELD_SECRET_KEY, ID};
use super::mapping::{Listing, spec_from};
use super::signer::BingxSigner;
use super::stream::{self, WS_URL};
use super::wire::{
    ApiPermissions, ApiRestrictions, BalanceList, RateDto, SymbolDto, TickerDto, id_text,
    parse_decimal,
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
const REFERENCE_MARKET: &str = "BTC-USDT";
/// How many markets the account is remembered to have used (BingX lists trades per market).
const ACTIVE_MARKETS: usize = 12;
/// How many times the market list's own pace is the connection's request gap: BingX allows that
/// list once a second per address and everything else several times a second.
const SYMBOLS_GAP_FACTOR: u32 = 4;

const SYMBOLS: &str = "/openApi/spot/v1/common/symbols";
const TICKER: &str = "/openApi/spot/v1/ticker/24hr";
const BALANCE: &str = "/openApi/spot/v1/account/balance";
const COMMISSION: &str = "/openApi/spot/v1/user/commissionRate";
const SERVER_TIME: &str = "/openApi/swap/v2/server/time";
const UID: &str = "/openApi/account/v1/uid";
const PERMISSIONS: &str = "/openApi/v1/account/apiPermissions";
const RESTRICTIONS: &str = "/openApi/v1/account/apiRestrictions";

const NO_EDIT: &str = "BingX cannot change an open order. Cancel it and place a new one.";

/// The fee rates of one market, as fractions.
#[derive(Clone, Copy, Debug)]
pub struct Rates {
    pub maker: Decimal,
    pub taker: Decimal,
}

/// Why a credential cannot place orders, when it cannot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TradeBlock {
    /// The key has no spot trading permission (or is read only).
    ReadOnly,
}

pub struct BingxConnection {
    pub(super) api: Arc<Api>,
    session: Session,
    pub(super) clock: Arc<dyn Clock>,
    ws_url: String,
    timing: StreamTiming,
    network: Arc<dyn Network>,
    block: Option<TradeBlock>,
    /// The markets the account is known to have used, the newest last.
    active: Mutex<Vec<String>>,
    listings: Mutex<HashMap<String, Listing>>,
    rates: Mutex<HashMap<String, (i64, Rates)>>,
    symbols_gap: Duration,
    symbols_last: Mutex<Option<Instant>>,
}

pub(super) fn unreadable(what: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        format!("BingX sent {what} that could not be read."),
    )
}

/// A value of the shape the documentation gives, or the error that says BingX's answer was not.
pub(super) fn decode<T: DeserializeOwned>(value: Value, what: &str) -> Result<T> {
    serde_json::from_value(value).map_err(|_| unreadable(what))
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a key may do, as far as BingX says.
pub(super) struct KeyRights {
    pub can_trade: bool,
    /// Whether the key may trade perpetual futures.
    pub can_trade_futures: bool,
    pub can_transfer: bool,
    pub stated: bool,
}

/// The key's permissions: `apiPermissions`, else `apiRestrictions`. An answer that cannot be read
/// by either leaves the rights unstated; a refusal of the key itself is an error.
pub(super) fn read_rights(api: &Api) -> Result<KeyRights> {
    let attempt = |path: &str| -> Result<KeyRights> {
        let root = api.read_root(path, &[])?;
        if path == PERMISSIONS {
            let rights: ApiPermissions = decode(root, "the key's permissions")?;
            if rights.permissions.is_empty() {
                return Err(unreadable("the key's permissions"));
            }
            Ok(KeyRights {
                can_trade: rights.has(1),
                can_trade_futures: rights.has(3),
                can_transfer: [4, 5, 7].into_iter().any(|code| rights.has(code)),
                stated: true,
            })
        } else {
            let rights: ApiRestrictions = decode(root, "the key's permissions")?;
            Ok(KeyRights {
                can_trade: rights.can_trade(),
                can_trade_futures: rights.can_trade_futures(),
                can_transfer: rights.can_transfer(),
                stated: true,
            })
        }
    };
    for path in [PERMISSIONS, RESTRICTIONS] {
        match attempt(path) {
            Ok(rights) => return Ok(rights),
            Err(error)
                if matches!(
                    error.kind,
                    ErrorKind::Auth | ErrorKind::RateLimited { .. } | ErrorKind::Transient
                ) =>
            {
                return Err(error);
            }
            // Not an answer about this key (a shape or an endpoint this account does not have): the
            // next way of asking, and then nothing stated.
            Err(_) => {}
        }
    }
    Ok(KeyRights {
        can_trade: true,
        can_trade_futures: true,
        can_transfer: false,
        stated: false,
    })
}

/// The request layer for a key: signed, scrubbed, and with its timestamps set by BingX's clock.
pub(super) fn open_api(
    credentials: &Credentials,
    env: &Env,
    base_url: &str,
    gap: Duration,
) -> Arc<Api> {
    let key = credentials.get(FIELD_API_KEY).unwrap_or_default();
    let secret = credentials.get(FIELD_SECRET_KEY).unwrap_or_default();
    let signer = Arc::new(BingxSigner::new(key, secret));
    let secrets: Vec<String> = credentials.secret_values().map(str::to_owned).collect();
    let http = HttpClient::new(
        base_url,
        Arc::clone(&signer) as Arc<dyn RequestSigner>,
        crate::scrub::Scrubber::new(secrets.iter().map(String::as_str)),
        gap,
        Arc::clone(env.network()),
    );
    let api = Arc::new(Api::new(http, Arc::clone(&env.clock)));

    // A signed request is refused when its time is outside BingX's window, so the difference
    // is measured first and every timestamp is corrected by it. The time is public; a failure
    // to read it leaves the clock as it is, and the first signed request says if that was wrong.
    let before = env.clock.now_ms();
    if let Ok(data) = api.read(SERVER_TIME, &[]) {
        let after = env.clock.now_ms();
        let server_ms = data
            .get("serverTime")
            .map(id_text)
            .and_then(|text| text.parse::<i64>().ok())
            .unwrap_or(0);
        if server_ms > 0 {
            api.set_offset(server_ms - (before + after) / 2);
        }
    }
    api
}

/// The account id scopes the record of unconfirmed orders: a stand-in shared by two accounts
/// would let one show the other's.
pub(super) fn read_account_id(api: &Api) -> Result<String> {
    let uid = api.read(UID, &[])?;
    let id = uid.get("uid").map(id_text).unwrap_or_default();
    if id.is_empty() {
        return Err(BrokerError::new(
            ErrorKind::Invalid,
            "BingX did not say which account this key belongs to.",
        ));
    }
    Ok(id)
}

impl BingxConnection {
    /// Checks the key and reads what it may do. Reads only.
    pub fn open(credentials: &Credentials, env: &Env) -> Result<Self> {
        Self::open_at(
            credentials,
            env,
            env.base_url().unwrap_or(BASE_URL),
            env.ws_url().unwrap_or(WS_URL),
        )
    }

    pub(super) fn open_at(
        credentials: &Credentials,
        env: &Env,
        base_url: &str,
        ws_url: &str,
    ) -> Result<Self> {
        if !DESCRIPTOR.missing_fields(credentials).is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Enter the API key and the secret key.",
            ));
        }
        let gap = env.request_gap(DESCRIPTOR.min_request_gap_ms);
        let api = open_api(credentials, env, base_url, gap);
        let id = read_account_id(&api)?;
        // The balances are read once here, so a key that cannot read them is refused now and not
        // on the first sync.
        decode::<BalanceList>(api.read(BALANCE, &[])?, "the balances")?;

        let rights = read_rights(&api)?;
        let block = (!rights.can_trade).then_some(TradeBlock::ReadOnly);
        let session = Session {
            permissions: Permissions {
                can_view: true,
                can_trade: rights.can_trade,
                trade_unstated: !rights.stated,
                can_transfer: rights.can_transfer,
            },
            accounts: vec![AccountRef {
                id: AccountId::new(id),
                label: "Spot account".to_owned(),
                kind: AccountKind::Spot,
            }],
        };
        Ok(Self {
            api,
            session,
            clock: Arc::clone(&env.clock),
            ws_url: ws_url.to_owned(),
            timing: env.stream_timing,
            network: Arc::clone(env.network()),
            block,
            active: Mutex::new(Vec::new()),
            listings: Mutex::new(HashMap::new()),
            rates: Mutex::new(HashMap::new()),
            symbols_gap: gap * SYMBOLS_GAP_FACTOR,
            symbols_last: Mutex::new(None),
        })
    }

    pub(super) fn account_id(&self) -> AccountId {
        self.session
            .accounts
            .first()
            .map(|a| a.id.clone())
            .unwrap_or_default()
    }

    pub(super) fn block_reason(&self) -> Option<&'static str> {
        self.block.map(|block| match block {
            TradeBlock::ReadOnly => {
                "This API key can read but not trade. Enable spot trading for the key in BingX's API settings."
            }
        })
    }

    /// Notes that the account uses `symbol`, so that its trades are listed.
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

    /// The markets the account is known to have used, the newest first.
    pub(super) fn active_markets(&self) -> Vec<String> {
        lock(&self.active).iter().rev().cloned().collect()
    }

    /// The assets of a market, as the market list gave them (asked for if it has not yet).
    pub(super) fn listing_of(&self, symbol: &str) -> Option<Listing> {
        if let Some(found) = lock(&self.listings).get(symbol) {
            return Some(found.clone());
        }
        self.read_specs(Some(symbol)).ok()?;
        lock(&self.listings).get(symbol).cloned()
    }

    /// The fee rates of a market, from BingX's schedule. Estimates only: the order's own fee is
    /// what is charged.
    pub(super) fn rates_for(&self, product: &ProductId) -> Option<Rates> {
        let now = self.clock.now_ms();
        if let Some((fetched, rates)) = lock(&self.rates).get(product.as_str())
            && now - fetched < RATES_FRESH_MS
        {
            return Some(*rates);
        }
        let data = self
            .api
            .read(COMMISSION, &[("symbol", product.as_str())])
            .ok()?;
        let dto: RateDto = serde_json::from_value(data).ok()?;
        let rates = Rates {
            maker: parse_decimal(&dto.maker_commission_rate)?,
            taker: parse_decimal(&dto.taker_commission_rate)?,
        };
        lock(&self.rates).insert(product.as_str().to_owned(), (now, rates));
        Some(rates)
    }

    /// Waits until the market list may be read again: BingX allows it once a second per address.
    fn pace_symbols(&self) {
        let mut last = lock(&self.symbols_last);
        if let Some(at) = *last {
            let since = at.elapsed();
            if since < self.symbols_gap {
                std::thread::sleep(self.symbols_gap - since);
            }
        }
        *last = Some(Instant::now());
    }

    /// The markets BingX lists (or one of them), with their rules. Every market's assets are
    /// remembered. A symbol BingX does not have is an empty list (`"symbols": null`, read live).
    fn read_specs(&self, symbol: Option<&str>) -> Result<Vec<ProductSpec>> {
        let now = self.clock.now_ms();
        let query: Vec<(&str, &str)> = symbol.map(|s| ("symbol", s)).into_iter().collect();
        self.pace_symbols();
        let data = self.api.read(SYMBOLS, &query)?;
        let rows = match data.get("symbols") {
            Some(Value::Null) => Vec::new(),
            Some(rows @ Value::Array(_)) => {
                decode::<Vec<SymbolDto>>(rows.clone(), "the market list")?
            }
            _ => return Err(unreadable("the market list")),
        };
        let mut specs = Vec::new();
        for dto in &rows {
            if let Some((spec, listing)) = spec_from(dto, now) {
                lock(&self.listings).insert(dto.symbol.clone(), listing);
                specs.push(spec);
            }
        }
        Ok(specs)
    }

    /// Splits an order id, or says it is not one of BingX's.
    pub(super) fn parse_id(id: &OrderId) -> Option<(String, String)> {
        super::mapping::split_id(id.as_str())
            .map(|(symbol, number)| (symbol.to_owned(), number.to_owned()))
    }
}

impl Connection for BingxConnection {
    fn broker(&self) -> BrokerId {
        ID
    }

    fn session(&self) -> &Session {
        &self.session
    }

    fn balances(&self) -> Result<Vec<Balance>> {
        let list: BalanceList = decode(self.api.read(BALANCE, &[])?, "the balances")?;
        let id = self.account_id();
        Ok(list
            .balances
            .into_iter()
            .filter(|row| !row.asset.is_empty())
            .filter_map(|row| {
                let free = parse_decimal(&row.free)?.max(Decimal::ZERO);
                let locked = parse_decimal(&row.locked)
                    .unwrap_or(Decimal::ZERO)
                    .max(Decimal::ZERO);
                Some(Balance {
                    account: id.clone(),
                    asset: row.asset,
                    available: free,
                    held: locked,
                })
            })
            .collect())
    }

    fn products(&self) -> Result<Vec<ProductSpec>> {
        self.read_specs(None)
    }

    fn product(&self, id: &ProductId) -> Result<ProductSpec> {
        // BingX answers an unknown symbol with `"symbols": null` (read live, 2026-12-22), which is
        // "not offered" below. An answer that could not be read is an error, not that.
        let specs = self.read_specs(Some(id.as_str()))?;
        specs
            .into_iter()
            .find(|spec| &spec.id == id)
            .ok_or_else(|| {
                BrokerError::new(
                    ErrorKind::Unsupported,
                    format!(
                        "{id} is not a market that can be traded here, or BingX did not state all of \
                         its trading rules, so it is not offered."
                    ),
                )
            })
    }

    fn quote(&self, id: &ProductId) -> Result<Quote> {
        let none = || BrokerError::new(ErrorKind::NotFound, "There are no prices for that market.");
        let (data, time) = self
            .api
            .read_stamped(TICKER, &[("symbol", id.as_str())])
            .map_err(|error| {
                if matches!(error.kind, ErrorKind::Invalid | ErrorKind::NotFound) {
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
        Ok(Quote {
            bid,
            ask,
            last,
            // BingX stamps its answer; one that carries no time is stamped with when it was asked.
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

    fn preview_edit(&self, _order: &LiveOrder, _change: &OrderChange) -> Result<EditPreview> {
        Err(BrokerError::unsupported(NO_EDIT))
    }

    fn amend(&self, _order: &LiveOrder, _change: &OrderChange) -> Result<EditOutcome> {
        Err(BrokerError::unsupported(NO_EDIT))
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
        let data = self.api.read(COMMISSION, &[("symbol", REFERENCE_MARKET)])?;
        let dto: RateDto = decode(data, "the fee schedule")?;
        // The schedule is per market: BTC-USDT's stands for the account. BingX states no tier.
        Ok(FeeSummary {
            tier: String::new(),
            maker_rate: parse_decimal(&dto.maker_commission_rate),
            taker_rate: parse_decimal(&dto.taker_commission_rate),
        })
    }

    fn open_stream(&self, sink: Arc<dyn EventSink>) -> Result<StreamHandle> {
        Ok(stream::spawn(
            stream::Config {
                url: self.ws_url.clone(),
                api: Arc::clone(&self.api),
                timing: self.timing,
                network: Arc::clone(&self.network),
                keepalive: stream::keepalive_for(self.timing),
                feed: stream::Feed::Spot,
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
            // A market buy is an amount to spend (see `mapping::order_params`).
            quote_sized_market: true,
            native_edit: false,
            atomic_replace: false,
            brackets: false,
            margin: None,
        }
    }
}
