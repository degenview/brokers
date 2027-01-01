//! One authenticated Bybit session.

use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::BASE_URL;
use super::api::Api;
use super::descriptor::{DESCRIPTOR, FIELD_API_KEY, FIELD_SECRET_KEY, ID};
use super::mapping::{Listing, spec_from};
use super::signer::BybitSigner;
use super::stream::{self, WS_URL};
use super::wire::{
    ApiKeyInfo, CoinDto, FeeList, InstrumentList, TickerList, WalletList, id_text, parse_decimal,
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
use crate::scrub::Scrubber;
use crate::secret::Credentials;

/// How long a market's fee rates are trusted before they are asked for again.
const RATES_FRESH_MS: i64 = 10 * 60 * 1000;
/// The market whose fee rates stand for the account in [`Connection::fee_summary`].
const REFERENCE_MARKET: &str = "BTCUSDT";
/// How many pages of the market list are read at most (Bybit lists every spot market in one).
const MAX_INSTRUMENT_PAGES: usize = 10;

/// The fee rates of one market, as fractions (a rebate is negative).
#[derive(Clone, Copy, Debug)]
pub struct Rates {
    pub maker: Decimal,
    pub taker: Decimal,
}

/// Why a credential cannot place orders, when it cannot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TradeBlock {
    /// The key has no Spot Trade permission (or is read only).
    ReadOnly,
}

pub struct BybitConnection {
    pub(super) api: Arc<Api>,
    signer: Arc<BybitSigner>,
    session: Session,
    pub(super) clock: Arc<dyn Clock>,
    ws_url: String,
    timing: StreamTiming,
    network: Arc<dyn Network>,
    secrets: Vec<String>,
    block: Option<TradeBlock>,
    /// Whether the account is a unified trading account (otherwise a classic one): where its
    /// balances are, and whether a market order can say which coin its size is in.
    pub(super) unified: bool,
    vip_level: String,
    listings: Mutex<HashMap<String, Listing>>,
    rates: Mutex<HashMap<String, (i64, Rates)>>,
}

pub(super) fn unreadable(what: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        format!("Bybit sent {what} that could not be read."),
    )
}

/// A value of the shape the documentation gives, or the error that says Bybit's answer was not.
pub(super) fn decode<T: DeserializeOwned>(value: Value, what: &str) -> Result<T> {
    serde_json::from_value(value).map_err(|_| unreadable(what))
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl BybitConnection {
    /// Checks the key and reads what it may do. Reads only.
    pub fn open(credentials: &Credentials, env: &Env) -> Result<Self> {
        Self::open_at(
            credentials,
            env,
            env.base_url().unwrap_or(BASE_URL),
            env.ws_url().unwrap_or(WS_URL),
        )
    }

    /// [`BybitConnection::open`] on the hosts given: the service's own, a loopback test double
    /// (through [`Env`]), or, in tests, the testnet (`testnet.rs`).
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
        let key = credentials.get(FIELD_API_KEY).unwrap_or_default();
        let secret = credentials.get(FIELD_SECRET_KEY).unwrap_or_default();
        let signer = Arc::new(BybitSigner::new(key, secret, Arc::clone(&env.clock)));
        let secrets: Vec<String> = credentials.secret_values().map(str::to_owned).collect();
        let http = HttpClient::new(
            base_url,
            Arc::clone(&signer) as Arc<dyn RequestSigner>,
            Scrubber::new(secrets.iter().map(String::as_str)),
            env.request_gap(DESCRIPTOR.min_request_gap_ms),
            Arc::clone(env.network()),
        );
        let api = Arc::new(Api::new(http));

        // A signed request is refused when its time is outside the window of Bybit's own, so the
        // difference is measured first and every timestamp is corrected by it.
        let before = env.clock.now_ms();
        let (_, server_ms) = api.read_stamped("/v5/market/time", &[])?;
        let after = env.clock.now_ms();
        if server_ms <= 0 {
            return Err(unreadable("the exchange's time"));
        }
        signer.set_offset(server_ms - (before + after) / 2);

        let info: ApiKeyInfo = decode(
            api.read("/v5/user/query-api", &[])?,
            "the key's permissions",
        )?;
        // The account id scopes the record of unconfirmed orders: a stand-in shared by two
        // accounts would let one show the other's.
        let id = id_text(&info.user_id);
        if id.is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Bybit did not say which account this key belongs to.",
            ));
        }
        // The balances are read once here, so a key that cannot read them is refused now and not
        // on the first sync. Which wallet holds spot depends on the account type.
        let unified = match info.uta {
            Some(flag) => {
                read_wallet(&api, wallet_type(flag == 1))?;
                flag == 1
            }
            // An answer that does not say: try the unified wallet, then the classic one.
            None => match read_wallet(&api, wallet_type(true)) {
                Ok(_) => true,
                Err(error) if matches!(error.kind, ErrorKind::Invalid | ErrorKind::Rejected) => {
                    read_wallet(&api, wallet_type(false))?;
                    false
                }
                Err(error) => return Err(error),
            },
        };

        let (can_trade, trade_unstated) = match &info.permissions {
            Some(permissions) => (
                info.read_only == 0
                    && permissions
                        .spot
                        .as_ref()
                        .is_some_and(|spot| spot.iter().any(|name| name == "SpotTrade")),
                false,
            ),
            None => (info.read_only == 0, true),
        };
        let block = (!can_trade).then_some(TradeBlock::ReadOnly);
        let can_transfer = info
            .permissions
            .as_ref()
            .is_some_and(|permissions| !permissions.wallet.is_empty());
        let session = Session {
            permissions: Permissions {
                can_view: true,
                can_trade,
                trade_unstated,
                can_transfer,
            },
            accounts: vec![AccountRef {
                id: AccountId::new(id),
                label: "Spot account".to_owned(),
                kind: AccountKind::Spot,
            }],
        };
        Ok(Self {
            api,
            signer,
            session,
            clock: Arc::clone(&env.clock),
            ws_url: ws_url.to_owned(),
            timing: env.stream_timing,
            network: Arc::clone(env.network()),
            secrets,
            block,
            unified,
            vip_level: info.vip_level,
            listings: Mutex::new(HashMap::new()),
            rates: Mutex::new(HashMap::new()),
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
                "This API key can read but not trade. Create a key with Spot Trade ticked (Read-Write)."
            }
        })
    }

    /// The assets of a market, as the market list gave them (asked for if it has not yet).
    pub(super) fn listing_of(&self, symbol: &str) -> Option<Listing> {
        if let Some(found) = lock(&self.listings).get(symbol) {
            return Some(found.clone());
        }
        self.read_specs(Some(symbol))
            .ok()?
            .into_iter()
            .find(|spec| spec.id.as_str() == symbol)?;
        lock(&self.listings).get(symbol).cloned()
    }

    /// The fee rates of a market, from Bybit's schedule. Estimates only: the order's own fee is
    /// what is charged.
    pub(super) fn rates_for(&self, product: &ProductId) -> Option<Rates> {
        let now = self.clock.now_ms();
        if let Some((fetched, rates)) = lock(&self.rates).get(product.as_str())
            && now - fetched < RATES_FRESH_MS
        {
            return Some(*rates);
        }
        let result = self
            .api
            .read(
                "/v5/account/fee-rate",
                &[("category", "spot"), ("symbol", product.as_str())],
            )
            .ok()?;
        let list: FeeList = serde_json::from_value(result).ok()?;
        let dto = list
            .list
            .iter()
            .find(|dto| dto.symbol.is_empty() || dto.symbol == product.as_str())?;
        let rates = Rates {
            maker: parse_decimal(&dto.maker_fee_rate)?,
            taker: parse_decimal(&dto.taker_fee_rate)?,
        };
        lock(&self.rates).insert(product.as_str().to_owned(), (now, rates));
        Some(rates)
    }

    /// The markets Bybit lists (or one of them), with their rules. Every market's assets are
    /// remembered.
    fn read_specs(&self, symbol: Option<&str>) -> Result<Vec<ProductSpec>> {
        let now = self.clock.now_ms();
        let mut specs = Vec::new();
        let mut cursor = String::new();
        for _ in 0..MAX_INSTRUMENT_PAGES {
            let mut query = vec![("category", "spot")];
            if let Some(symbol) = symbol {
                query.push(("symbol", symbol));
            }
            if !cursor.is_empty() {
                query.push(("cursor", cursor.as_str()));
            }
            let list: InstrumentList = decode(
                self.api.read("/v5/market/instruments-info", &query)?,
                "the market list",
            )?;
            for dto in &list.list {
                if let Some((spec, listing)) = spec_from(dto, now) {
                    lock(&self.listings).insert(dto.symbol.clone(), listing);
                    specs.push(spec);
                }
            }
            if list.next_page_cursor.is_empty() {
                return Ok(specs);
            }
            cursor = list.next_page_cursor;
        }
        Ok(specs)
    }

    fn api_scrubber(&self) -> Scrubber {
        Scrubber::new(self.secrets.iter().map(String::as_str))
    }

    /// Splits an order id, or says it is not one of Bybit's.
    pub(super) fn parse_id(id: &OrderId) -> Option<(String, String)> {
        super::mapping::split_id(id.as_str())
            .map(|(symbol, number)| (symbol.to_owned(), number.to_owned()))
    }
}

/// What of a coin's wallet balance can be used, and what cannot (`available`, `held`; they add up
/// to the balance).
///
/// Only a classic account's spot wallet says what is free (`free`). On a unified account the wallet
/// says what open spot orders lock (`locked`), but funds can also be reserved for derivatives and
/// for liabilities, so `walletBalance - locked` can be more than can be traded. The figure used is
/// then, in this order:
///
/// 1. Bybit's own `availableToWithdraw` when it gives one, never more than the balance less
///    `locked` (what can be withdrawn is what nothing at all uses);
/// 2. the balance less `locked`, when the answer itself shows nothing else uses funds: the account's
///    initial margin and the coin's borrowing are both stated and zero;
/// 3. otherwise nothing: no figure that Bybit states and no proof that none is reserved, so none of
///    the balance is called available.
///
/// What is not available is held, as the model says `available + held` is the total.
pub(super) fn split_balance(
    coin: &CoinDto,
    total: Decimal,
    account_margin: Option<Decimal>,
) -> (Decimal, Decimal) {
    let locked = parse_decimal(&coin.locked)
        .unwrap_or(Decimal::ZERO)
        .max(Decimal::ZERO);
    let total = total.max(Decimal::ZERO);
    let free_of_orders = (total - locked).max(Decimal::ZERO);
    let available = if let Some(free) = parse_decimal(&coin.free) {
        free
    } else if let Some(reported) = parse_decimal(&coin.available_to_withdraw) {
        reported.min(free_of_orders)
    } else if account_margin == Some(Decimal::ZERO)
        && parse_decimal(&coin.borrow_amount) == Some(Decimal::ZERO)
    {
        free_of_orders
    } else {
        Decimal::ZERO
    }
    .clamp(Decimal::ZERO, total);
    (available, total - available)
}

fn wallet_type(unified: bool) -> &'static str {
    if unified { "UNIFIED" } else { "SPOT" }
}

fn read_wallet(api: &Api, account_type: &str) -> Result<WalletList> {
    decode(
        api.read(
            "/v5/account/wallet-balance",
            &[("accountType", account_type)],
        )?,
        "the balances",
    )
}

impl Connection for BybitConnection {
    fn broker(&self) -> BrokerId {
        ID
    }

    fn session(&self) -> &Session {
        &self.session
    }

    fn balances(&self) -> Result<Vec<Balance>> {
        let wallet = read_wallet(&self.api, wallet_type(self.unified))?;
        let id = self.account_id();
        let account = wallet.list.into_iter().next().unwrap_or_default();
        let margin = parse_decimal(&account.total_initial_margin);
        Ok(account
            .coin
            .into_iter()
            .filter(|coin| !coin.coin.is_empty())
            .filter_map(|coin| {
                let total = parse_decimal(&coin.wallet_balance)?;
                let (available, held) = split_balance(&coin, total, margin);
                Some(Balance {
                    account: id.clone(),
                    asset: coin.coin,
                    available,
                    held,
                })
            })
            .collect())
    }

    fn products(&self) -> Result<Vec<ProductSpec>> {
        self.read_specs(None)
    }

    fn product(&self, id: &ProductId) -> Result<ProductSpec> {
        // Bybit answers an unknown symbol with an empty list (read live, 2026-12-22), which is
        // "not offered" below. An answer that could not be read is an error, not that.
        let specs = self.read_specs(Some(id.as_str()))?;
        specs
            .into_iter()
            .find(|spec| &spec.id == id)
            .ok_or_else(|| {
                BrokerError::new(
                    ErrorKind::Unsupported,
                    format!(
                        "{id} is not a market that can be traded here, or Bybit did not state all of \
                         its trading rules, so it is not offered."
                    ),
                )
            })
    }

    fn quote(&self, id: &ProductId) -> Result<Quote> {
        let none = || BrokerError::new(ErrorKind::NotFound, "There are no prices for that market.");
        let (result, time) = self
            .api
            .read_stamped(
                "/v5/market/tickers",
                &[("category", "spot"), ("symbol", id.as_str())],
            )
            .map_err(|error| {
                if error.kind == ErrorKind::Invalid {
                    none()
                } else {
                    error
                }
            })?;
        let list: TickerList = decode(result, "the prices")?;
        let ticker = list
            .list
            .into_iter()
            .find(|ticker| ticker.symbol == id.as_str())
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
            // Bybit stamps its answer; one that carries no time is stamped with when it was asked.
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
        let result = self
            .api
            .read("/v5/account/fee-rate", &[("category", "spot")])?;
        let list: FeeList = decode(result, "the fee schedule")?;
        // The schedule is per market: BTCUSDT's stands for the account. A list that does not have
        // it gives no rate, not another market's.
        let reference = list.list.iter().find(|dto| dto.symbol == REFERENCE_MARKET);
        let rate = |pick: fn(&super::wire::FeeDto) -> &str| {
            reference.and_then(|dto| parse_decimal(pick(dto)))
        };
        Ok(FeeSummary {
            tier: self.vip_level.clone(),
            maker_rate: rate(|dto| &dto.maker_fee_rate),
            taker_rate: rate(|dto| &dto.taker_fee_rate),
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
        // A classic account's market buy is an amount of the quote coin and its market sale one of
        // the base coin, so no one size can be asked for: only a unified account gets market
        // orders (see `mapping::order_body`).
        let mut order_types = vec![OrderType::Limit];
        if self.unified && !spec.restrictions.limit_only {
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
            // A unified account's market order can say it in either coin.
            quote_sized_market: self.unified,
            // Bybit changes a limit order's price and size in place and keeps its number.
            native_edit: true,
            atomic_replace: false,
            brackets: false,
            margin: None,
        }
    }
}
