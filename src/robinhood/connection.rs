//! One authenticated Robinhood session.

use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::BASE_URL;
use super::api::{self, Api, Tier};
use super::descriptor::{
    DESCRIPTOR, FIELD_API_KEY, FIELD_ORDERS, FIELD_PRIVATE_KEY, ORDERS_WITHOUT_FEE_TIERS,
};
use super::mapping::{is_sell_only, spec_from};
use super::prices::Prices;
use super::signer::RobinhoodSigner;
use super::stream;
use super::wire::{AccountDto, HoldingDto, PairDto, QuoteDto, decimal, time_ms};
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
use crate::scrub::Scrubber;
use crate::secret::Credentials;

/// Robinhood has no way to change an order.
const NO_EDIT: &str = "Robinhood cannot change an open order. Cancel it and place a new one.";

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn unreadable(what: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        format!("Robinhood sent {what} that could not be read."),
    )
}

/// Every row as a `T`; a row that cannot be read is skipped, so one odd row never fails a whole
/// list.
pub(super) fn rows_of<T: DeserializeOwned>(rows: Vec<Value>) -> Vec<T> {
    rows.into_iter()
        .filter_map(|row| serde_json::from_value(row).ok())
        .collect()
}

pub struct RobinhoodConnection {
    pub(super) api: Arc<Api>,
    session: Session,
    pub(super) tier: Tier,
    /// The account every request is about.
    pub(super) account: String,
    pub(super) clock: Arc<dyn Clock>,
    timing: StreamTiming,
    /// The markets the account may only sell in, as last listed.
    pub(super) sell_only: Mutex<BTreeSet<String>>,
    /// The markets the API may not trade, as last listed. Naming one among the prices wanted
    /// would refuse the whole request.
    not_tradable: Mutex<BTreeSet<String>>,
    prices: Mutex<Prices>,
}

impl RobinhoodConnection {
    /// Checks the key and reads the account it trades. Reads only.
    pub(super) fn open(credentials: &Credentials, env: &Env) -> Result<Self> {
        if !DESCRIPTOR.missing_fields(credentials).is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Enter the API key and the private key.",
            ));
        }
        let signer = Arc::new(RobinhoodSigner::new(
            credentials.get(FIELD_API_KEY).unwrap_or_default(),
            credentials.get(FIELD_PRIVATE_KEY).unwrap_or_default(),
            Arc::clone(&env.clock),
        )?);
        let api = Arc::new(Api::new(HttpClient::new(
            env.base_url().unwrap_or(BASE_URL),
            signer as Arc<dyn RequestSigner>,
            Scrubber::new(credentials.secret_values()),
            env.request_gap(DESCRIPTOR.min_request_gap_ms),
            Arc::clone(env.network()),
        )));
        let account = Self::account_of(&api)?;
        let without = credentials.get(FIELD_ORDERS) == Some(ORDERS_WITHOUT_FEE_TIERS);
        let tier = if account.fee_tier_status.is_object() && !without {
            Tier::Fee
        } else {
            Tier::Spread
        };
        // Robinhood states no permissions of a key. A key that may not place orders is refused
        // when it places one.
        let session = Session {
            permissions: Permissions {
                can_view: true,
                can_trade: true,
                trade_unstated: true,
                // The Crypto Trading API moves nothing out of an account.
                can_transfer: false,
            },
            accounts: vec![AccountRef {
                id: AccountId::new(&account.account_number),
                label: "Robinhood crypto account".to_owned(),
                kind: AccountKind::Spot,
            }],
        };
        Ok(Self {
            api,
            session,
            tier,
            account: account.account_number,
            clock: Arc::clone(&env.clock),
            timing: env.stream_timing,
            sell_only: Mutex::new(BTreeSet::new()),
            not_tradable: Mutex::new(BTreeSet::new()),
            prices: Mutex::new(Prices::default()),
        })
    }

    /// The first account the API may trade: the one a session is opened on.
    fn account_of(api: &Api) -> Result<AccountDto> {
        let account = rows_of::<AccountDto>(api.list(api::ACCOUNTS, &[])?)
            .into_iter()
            .find(|a| a.is_api_tradable != Some(false) && a.status != "deactivated")
            .ok_or_else(|| {
                BrokerError::new(
                    ErrorKind::Permission,
                    "Robinhood lists no active crypto account that its API may trade.",
                )
            })?;
        // It is written into a signed address, so it must be nothing but an account number.
        let plain = !account.account_number.is_empty()
            && account
                .account_number
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-');
        plain
            .then_some(account)
            .ok_or_else(|| unreadable("an account number"))
    }

    /// The session's account as it is now. Never another one, however the list is ordered.
    pub(super) fn current_account(&self) -> Result<AccountDto> {
        rows_of::<AccountDto>(self.api.list(api::ACCOUNTS, &[])?)
            .into_iter()
            .find(|a| a.account_number == self.account)
            .ok_or_else(|| {
                BrokerError::new(
                    ErrorKind::Permission,
                    "Robinhood no longer lists this crypto account.",
                )
            })
    }

    /// The buying power `account` states, and what it holds of each asset.
    pub(super) fn balances_of(&self, account: &AccountDto) -> Result<Vec<Balance>> {
        let id = AccountId::new(&account.account_number);
        let holdings: Vec<HoldingDto> = rows_of(
            self.api
                .list(api::HOLDINGS, &[("account_number", &self.account)])?,
        );
        let mut balances = Vec::new();
        // Robinhood states what can be spent, not what open orders hold back.
        if let Some(available) = decimal(&account.buying_power) {
            balances.push(Balance {
                account: id.clone(),
                asset: account.buying_power_currency.to_ascii_uppercase(),
                available,
                held: Decimal::ZERO,
            });
        }
        for holding in holdings {
            let total = decimal(&holding.total_quantity).unwrap_or(Decimal::ZERO);
            let available =
                decimal(&holding.quantity_available_for_trading).unwrap_or(Decimal::ZERO);
            balances.push(Balance {
                account: id.clone(),
                asset: holding.asset_code.to_ascii_uppercase(),
                available,
                held: (total - available).max(Decimal::ZERO),
            });
        }
        Ok(balances)
    }

    fn pairs(&self, query: &[(&str, &str)]) -> Result<Vec<ProductSpec>> {
        let now = self.clock.now_ms();
        let pairs: Vec<PairDto> = rows_of(self.api.list(self.tier.pairs(), query)?);
        let mut sell_only = lock(&self.sell_only);
        let mut not_tradable = lock(&self.not_tradable);
        for pair in &pairs {
            if pair.is_api_tradable == Some(false) {
                not_tradable.insert(pair.symbol.clone());
            } else {
                not_tradable.remove(&pair.symbol);
            }
            if is_sell_only(&pair.status) {
                sell_only.insert(pair.symbol.clone());
            } else {
                sell_only.remove(&pair.symbol);
            }
        }
        Ok(pairs
            .iter()
            .filter_map(|pair| spec_from(pair, self.tier == Tier::Fee, now))
            .collect())
    }
}

impl RobinhoodConnection {
    fn best_prices(&self, symbols: &[&str]) -> Result<BTreeMap<String, Quote>> {
        let query: Vec<(&str, &str)> = symbols.iter().map(|s| ("symbol", *s)).collect();
        let answer = self.api.read(self.tier.best_price(), &query)?;
        let rows = answer
            .get("results")
            .and_then(Value::as_array)
            .ok_or_else(|| unreadable("a price"))?;
        Ok(rows
            .iter()
            .filter_map(|row| serde_json::from_value::<QuoteDto>(row.clone()).ok())
            .map(|row| {
                let quote = Quote {
                    bid: decimal(&row.bid),
                    ask: decimal(&row.ask),
                    last: None,
                    // Version 2 states no time with a price: it is the price as of this answer.
                    time_ms: row
                        .timestamp
                        .as_deref()
                        .and_then(time_ms)
                        .unwrap_or_else(|| self.clock.now_ms()),
                };
                (row.symbol, quote)
            })
            .collect())
    }
}

impl Connection for RobinhoodConnection {
    fn broker(&self) -> BrokerId {
        DESCRIPTOR.id
    }

    fn session(&self) -> &Session {
        &self.session
    }

    fn balances(&self) -> Result<Vec<Balance>> {
        self.balances_of(&self.current_account()?)
    }

    fn products(&self) -> Result<Vec<ProductSpec>> {
        self.pairs(&[])
    }

    fn product(&self, id: &ProductId) -> Result<ProductSpec> {
        self.pairs(&[("symbol", id.as_str())])?
            .into_iter()
            .find(|spec| &spec.id == id)
            .ok_or_else(|| {
                BrokerError::new(ErrorKind::NotFound, "Robinhood does not list this market.")
            })
    }

    fn quote(&self, id: &ProductId) -> Result<Quote> {
        if lock(&self.not_tradable).contains(id.as_str()) {
            return Err(BrokerError::unsupported(
                "Robinhood states no price for a market its API cannot trade.",
            ));
        }
        // Held across the request, so markets asked about meanwhile wait and share it.
        lock(&self.prices).get(id.as_str(), self.clock.now_ms(), |symbols| {
            self.best_prices(symbols)
        })
    }

    fn capabilities(&self, spec: &ProductSpec) -> Capabilities {
        if let Some(reason) = spec.restrictions.blocked_reason() {
            return Capabilities::blocked(reason);
        }
        let day_or_cancelled = vec![TifKind::GoodTilCancelled, TifKind::Day];
        Capabilities {
            tradable: Tradability::Yes,
            order_types: vec![OrderType::Market, OrderType::Limit, OrderType::StopLimit],
            // Version 1 gives a limit order no time in force.
            tif: match self.tier {
                Tier::Fee => day_or_cancelled.clone(),
                Tier::Spread => vec![TifKind::GoodTilCancelled],
            },
            stop_limit_tif: day_or_cancelled,
            post_only: false,
            quote_sized_market: false,
            native_edit: false,
            atomic_replace: false,
            brackets: false,
            margin: None,
        }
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
        self.do_history(filter, cursor)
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
        if self.tier == Tier::Spread {
            return Ok(FeeSummary {
                tier: "No fee tiers: a spread is in the price".to_owned(),
                maker_rate: None,
                taker_rate: None,
            });
        }
        let account = self.current_account()?;
        let status = &account.fee_tier_status;
        let rate = status.get("fee_ratio").and_then(decimal);
        Ok(FeeSummary {
            tier: "Robinhood crypto fee tier".to_owned(),
            maker_rate: rate,
            taker_rate: rate,
        })
    }

    fn open_stream(&self, sink: Arc<dyn EventSink>) -> Result<StreamHandle> {
        Ok(stream::spawn(
            stream::Config {
                api: Arc::clone(&self.api),
                account: self.account.clone(),
                clock: Arc::clone(&self.clock),
                timing: self.timing,
            },
            sink,
        ))
    }
}
