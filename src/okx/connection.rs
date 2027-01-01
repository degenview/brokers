//! One authenticated OKX session.

use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::amends::Amends;
use super::api::Api;
use super::descriptor::{DESCRIPTOR, FIELD_API_KEY, FIELD_PASSPHRASE, FIELD_SECRET_KEY, ID};
use super::mapping::{spec_from, split_id};
use super::region::Region;
use super::signer::OkxSigner;
use super::stream;
use super::wire::{
    BalanceDto, ConfigDto, FeeDto, InstrumentDto, ServerTime, TickerDto, parse_decimal, parse_ms,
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

/// The fee rates of one market, as fractions (a rebate is negative).
#[derive(Clone, Copy, Debug)]
pub struct Rates {
    pub maker: Decimal,
    pub taker: Decimal,
}

impl Rates {
    /// OKX states a commission as a negative number and a rebate as a positive one.
    fn new(maker: &str, taker: &str) -> Option<Self> {
        Some(Self {
            maker: -parse_decimal(maker)?,
            taker: -parse_decimal(taker)?,
        })
    }

    /// The rates of the market in fee group `group` (its `groupId`), whose quote asset is
    /// `quote`. The answer's own top-level rates are OKX's for USDT and USDⓈ pairs and are used
    /// only for those, and only when the answer lists no groups at all. A group that is not
    /// listed has no rates here: another group's would be a guess.
    fn of_market(dto: &FeeDto, group: &str, quote: &str) -> Option<Self> {
        if !dto.fee_group.is_empty() {
            let found = dto
                .fee_group
                .iter()
                .find(|g| !group.is_empty() && g.group_id == group)?;
            return Self::new(&found.maker, &found.taker);
        }
        matches!(quote, "USDT" | "USDC" | "USDG").then(|| Self::new(&dto.maker, &dto.taker))?
    }
}

/// Why a credential cannot place orders, when it cannot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TradeBlock {
    /// The key has no Trade permission.
    ReadOnly,
    /// The account mode lets a spot order borrow (multi-currency and portfolio margin).
    BorrowingAccount,
}

pub struct OkxConnection {
    pub(super) api: Arc<Api>,
    signer: Arc<OkxSigner>,
    pub(super) amends: Arc<Amends>,
    session: Session,
    pub(super) clock: Arc<dyn Clock>,
    ws_url: String,
    timing: StreamTiming,
    network: Arc<dyn Network>,
    secrets: Vec<String>,
    block: Option<TradeBlock>,
    rates: Mutex<HashMap<String, (i64, Rates)>>,
}

pub(super) fn unreadable(what: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        format!("OKX sent {what} that could not be read."),
    )
}

/// Every row of `rows` as a `T`; a row that cannot be read is skipped, so one odd row never fails
/// a whole page.
pub(super) fn rows_of<T: serde::de::DeserializeOwned>(rows: Vec<Value>) -> Vec<T> {
    rows.into_iter()
        .filter_map(|row| serde_json::from_value(row).ok())
        .collect()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl OkxConnection {
    /// Checks the key and reads what it may do. Reads only.
    pub fn open(credentials: &Credentials, env: &Env) -> Result<Self> {
        if !DESCRIPTOR.missing_fields(credentials).is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Enter the API key, the secret key and the passphrase.",
            ));
        }
        let region = Region::of(credentials)?;
        let key = credentials.get(FIELD_API_KEY).unwrap_or_default();
        let secret = credentials.get(FIELD_SECRET_KEY).unwrap_or_default();
        let passphrase = credentials.get(FIELD_PASSPHRASE).unwrap_or_default();
        let signer = Arc::new(OkxSigner::new(
            key,
            secret,
            passphrase,
            Arc::clone(&env.clock),
        ));
        // The region is not a secret: scrubbing "global" would garble every message that says it.
        let secrets: Vec<String> = [key, secret, passphrase]
            .into_iter()
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .collect();
        let http = HttpClient::new(
            env.base_url().unwrap_or(region.base_url()),
            Arc::clone(&signer) as Arc<dyn RequestSigner>,
            Scrubber::new(secrets.iter().map(String::as_str)),
            env.request_gap(DESCRIPTOR.min_request_gap_ms),
            Arc::clone(env.network()),
        );
        let api = Arc::new(Api::new(http));

        // A signed request is refused when its time is more than 30 seconds from OKX's own, so the
        // difference is measured first and every timestamp is corrected by it.
        let before = env.clock.now_ms();
        let time: ServerTime = rows_of(api.read("/api/v5/public/time", &[])?)
            .into_iter()
            .next()
            .ok_or_else(|| unreadable("the exchange's time"))?;
        let after = env.clock.now_ms();
        let server_ms = parse_ms(&time.ts);
        if server_ms <= 0 {
            return Err(unreadable("the exchange's time"));
        }
        signer.set_offset(server_ms - (before + after) / 2);

        let config: ConfigDto = rows_of(api.read("/api/v5/account/config", &[])?)
            .into_iter()
            .next()
            .ok_or_else(|| unreadable("the key's permissions"))?;
        let permissions: Vec<&str> = config
            .perm
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if permissions.is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "OKX did not say what this API key may do, so it is not used.",
            ));
        }
        // The account id scopes the record of unconfirmed orders: a stand-in shared by two
        // accounts would let one show the other's.
        let id = config.uid.trim();
        if id.is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "OKX did not say which account this key belongs to.",
            ));
        }
        // The balances are read once here, so a key that cannot read them is refused now and not
        // on the first sync.
        api.read("/api/v5/account/balance", &[])?;

        let granted = |name: &str| permissions.contains(&name);
        // In spot and futures mode a spot order is paid for from the balance. In multi-currency
        // and portfolio-margin mode OKX can borrow to fill it, and its spot orders are placed
        // with another trade mode: neither is done from here.
        let block = if !granted("trade") {
            Some(TradeBlock::ReadOnly)
        } else if !matches!(config.acct_lv.as_str(), "1" | "2") {
            Some(TradeBlock::BorrowingAccount)
        } else {
            None
        };
        let session = Session {
            permissions: Permissions {
                can_view: true,
                can_trade: block.is_none(),
                trade_unstated: false,
                can_transfer: granted("withdraw"),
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
            amends: Arc::new(Amends::default()),
            session,
            clock: Arc::clone(&env.clock),
            ws_url: env.ws_url().unwrap_or(region.ws_url()).to_owned(),
            timing: env.stream_timing,
            network: Arc::clone(env.network()),
            secrets,
            block,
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

    /// The fee rates of a market, from OKX's schedule: those of the fee group the market is in.
    /// Estimates only: the order's own fee is what is charged.
    pub(super) fn rates_for(&self, product: &ProductId) -> Option<Rates> {
        let now = self.clock.now_ms();
        if let Some((fetched, rates)) = lock(&self.rates).get(product.as_str())
            && now - fetched < RATES_FRESH_MS
        {
            return Some(*rates);
        }
        let rates = self.read_rates(product)?;
        lock(&self.rates).insert(product.as_str().to_owned(), (now, rates));
        Some(rates)
    }

    fn read_rates(&self, product: &ProductId) -> Option<Rates> {
        let (group, quote) = self.group_of(product)?;
        let rows = self
            .api
            .read("/api/v5/account/trade-fee", &[("instType", "SPOT")])
            .ok()?;
        let dto: FeeDto = rows_of(rows).into_iter().next()?;
        Rates::of_market(&dto, &group, &quote)
    }

    /// The fee group and quote asset of a market, as OKX lists it.
    fn group_of(&self, product: &ProductId) -> Option<(String, String)> {
        let rows = self
            .api
            .read(
                "/api/v5/public/instruments",
                &[("instType", "SPOT"), ("instId", product.as_str())],
            )
            .ok()?;
        let dto: InstrumentDto = rows_of(rows).into_iter().next()?;
        Some((dto.group_id, dto.quote_ccy))
    }

    fn specs(&self, rows: Vec<Value>) -> Vec<ProductSpec> {
        let now = self.clock.now_ms();
        rows_of::<InstrumentDto>(rows)
            .iter()
            .filter_map(|dto| spec_from(dto, now))
            .collect()
    }

    pub(super) fn block_reason(&self) -> Option<&'static str> {
        self.block.map(|block| match block {
            TradeBlock::ReadOnly => {
                "This API key can read but not trade. Create a key with Trade ticked."
            }
            TradeBlock::BorrowingAccount => {
                "This OKX account is in multi-currency or portfolio-margin mode, where a spot order can borrow money. DegenView trades only accounts in spot or futures mode."
            }
        })
    }
}

impl Connection for OkxConnection {
    fn broker(&self) -> BrokerId {
        ID
    }

    fn session(&self) -> &Session {
        &self.session
    }

    fn balances(&self) -> Result<Vec<Balance>> {
        let rows = self.api.read("/api/v5/account/balance", &[])?;
        let id = self.account_id();
        let account: BalanceDto = rows_of(rows).into_iter().next().unwrap_or_default();
        Ok(account
            .details
            .into_iter()
            .filter(|detail| !detail.ccy.is_empty())
            .filter_map(|detail| {
                let available = parse_decimal(&detail.avail_bal)?;
                let held = parse_decimal(&detail.frozen_bal).unwrap_or(Decimal::ZERO);
                Some(Balance {
                    account: id.clone(),
                    asset: detail.ccy,
                    available,
                    held,
                })
            })
            .collect())
    }

    fn products(&self) -> Result<Vec<ProductSpec>> {
        let rows = self
            .api
            .read("/api/v5/public/instruments", &[("instType", "SPOT")])?;
        Ok(self.specs(rows))
    }

    fn product(&self, id: &ProductId) -> Result<ProductSpec> {
        let rows = self.api.read(
            "/api/v5/public/instruments",
            &[("instType", "SPOT"), ("instId", id.as_str())],
        );
        let rows = match rows {
            Ok(rows) => rows,
            // OKX answers an unknown market with `51001`.
            Err(error) if error.code.as_deref() == Some("51001") => Vec::new(),
            Err(error) => return Err(error),
        };
        self.specs(rows)
            .into_iter()
            .find(|spec| &spec.id == id)
            .ok_or_else(|| {
                BrokerError::new(
                    ErrorKind::Unsupported,
                    format!(
                        "{id} is not a market that can be traded here, or OKX did not state all of \
                         its trading rules, so it is not offered."
                    ),
                )
            })
    }

    fn quote(&self, id: &ProductId) -> Result<Quote> {
        let rows = self
            .api
            .read("/api/v5/market/ticker", &[("instId", id.as_str())])
            .map_err(|error| {
                if error.code.as_deref() == Some("51001") {
                    BrokerError::new(ErrorKind::NotFound, "There are no prices for that market.")
                } else {
                    error
                }
            })?;
        let ticker: TickerDto = rows_of(rows).into_iter().next().ok_or_else(|| {
            BrokerError::new(ErrorKind::NotFound, "There are no prices for that market.")
        })?;
        let price = |text: &str| parse_decimal(text).filter(|v| *v > Decimal::ZERO);
        let (bid, ask, last) = (
            price(&ticker.bid_px),
            price(&ticker.ask_px),
            price(&ticker.last),
        );
        if bid.is_none() && ask.is_none() && last.is_none() {
            return Err(BrokerError::new(
                ErrorKind::NotFound,
                "There are no prices for that market.",
            ));
        }
        let time = parse_ms(&ticker.ts);
        Ok(Quote {
            bid,
            ask,
            last,
            // OKX stamps its prices; one that carries no time is stamped with when it was asked.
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

    fn find_submission(
        &self,
        client_id: &ClientOrderId,
        product: &ProductId,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        self.do_find_in(client_id, product, since_ms)
    }

    fn fee_summary(&self) -> Result<FeeSummary> {
        let rows = self
            .api
            .read("/api/v5/account/trade-fee", &[("instType", "SPOT")])?;
        let dto: FeeDto = rows_of(rows)
            .into_iter()
            .next()
            .ok_or_else(|| unreadable("the fee schedule"))?;
        // The schedule is per fee group: BTC-USDT's stands for the account, as Kraken's BTC/USD
        // does there. A group that cannot be found is no rate, not another group's.
        let reference = ProductId::new("BTC-USDT");
        let rates = self
            .group_of(&reference)
            .and_then(|(group, quote)| Rates::of_market(&dto, &group, &quote));
        Ok(FeeSummary {
            tier: dto.level,
            maker_rate: rates.map(|r| r.maker),
            taker_rate: rates.map(|r| r.taker),
        })
    }

    fn open_stream(&self, sink: Arc<dyn EventSink>) -> Result<StreamHandle> {
        Ok(stream::spawn(
            stream::Config {
                url: self.ws_url.clone(),
                scrubber: self.api_scrubber(),
                signer: Arc::clone(&self.signer),
                amends: Arc::clone(&self.amends),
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
        let tif = vec![
            TifKind::GoodTilCancelled,
            TifKind::ImmediateOrCancel,
            TifKind::FillOrKill,
        ];
        Capabilities {
            tradable: Tradability::Yes,
            order_types,
            tif,
            stop_limit_tif: Vec::new(),
            post_only: true,
            // A market order is sized in the asset traded (see `mapping::order_body`).
            quote_sized_market: false,
            // OKX changes a limit order's price and size in place and keeps its number. The
            // answer is asynchronous: the order's own state says whether it was applied.
            native_edit: true,
            atomic_replace: false,
            brackets: false,
            margin: None,
        }
    }
}

impl OkxConnection {
    fn api_scrubber(&self) -> Scrubber {
        Scrubber::new(self.secrets.iter().map(String::as_str))
    }

    /// Splits an order id, or says it is not one of OKX's.
    pub(super) fn parse_id(id: &OrderId) -> Option<(String, String)> {
        split_id(id.as_str()).map(|(inst, number)| (inst.to_owned(), number.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dto(text: &str) -> FeeDto {
        serde_json::from_str(text).unwrap()
    }

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn rates_are_the_markets_group_and_never_another() {
        let groups = dto(r#"{"level":"Lv1","maker":"","taker":"","feeGroup":[
            {"groupId":"1","maker":"-0.0008","taker":"-0.001"},
            {"groupId":"2","maker":"-0.0003","taker":"-0.0005"}]}"#);
        let first = Rates::of_market(&groups, "1", "USDT").unwrap();
        assert_eq!((first.maker, first.taker), (d("0.0008"), d("0.001")));
        let second = Rates::of_market(&groups, "2", "EUR").unwrap();
        assert_eq!((second.maker, second.taker), (d("0.0003"), d("0.0005")));
        for group in ["3", ""] {
            assert!(
                Rates::of_market(&groups, group, "USDT").is_none(),
                "{group:?}"
            );
        }
        // Rebates are positive on the wire and negative here.
        let rebate = dto(r#"{"feeGroup":[{"groupId":"1","maker":"0.0001","taker":"-0.001"}]}"#);
        assert_eq!(
            Rates::of_market(&rebate, "1", "USDT").unwrap().maker,
            d("-0.0001")
        );
    }

    #[test]
    fn the_deprecated_top_level_rates_are_for_usdt_pairs_without_groups_only() {
        let legacy = dto(r#"{"level":"Lv1","maker":"-0.0008","taker":"-0.001"}"#);
        assert!(Rates::of_market(&legacy, "1", "USDT").is_some());
        assert!(Rates::of_market(&legacy, "", "USDC").is_some());
        assert!(Rates::of_market(&legacy, "1", "EUR").is_none());
        assert!(Rates::of_market(&legacy, "1", "BTC").is_none());
        let empty = dto(r#"{"level":"Lv1"}"#);
        assert!(Rates::of_market(&empty, "1", "USDT").is_none());
    }
}
