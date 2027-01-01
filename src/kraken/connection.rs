//! One authenticated Kraken session.

use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::BASE_URL;
use super::api::Api;
use super::descriptor::{DESCRIPTOR, FIELD_API_KEY, FIELD_PRIVATE_KEY, ID};
use super::mapping::{
    PairNames, balance_asset, common_asset, guessed_altname, spec_from, spendable, symbol_of,
};
use super::signer::KrakenSigner;
use super::stream::{self, WS_URL};
use super::wire::{
    ApiKeyInfo, AssetPairDto, BalanceExDto, ServerTime, TickerDto, TradeVolumeDto, parse_decimal,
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

/// What Kraken's key permissions are called on its API page, by the name the API reports them in.
const PERMISSION_LABELS: [(&str, &str); 3] = [
    ("query-funds", "Query Funds"),
    ("query-open-trades", "Query open orders & trades"),
    ("query-closed-trades", "Query closed orders & trades"),
];

/// The fee rates of one market, as fractions.
#[derive(Clone, Copy, Debug)]
pub struct Rates {
    pub maker: Decimal,
    pub taker: Decimal,
}

#[derive(Default)]
struct Pairs {
    /// The alternate name each product is ordered and queried with (`XBTUSD`).
    altname: HashMap<String, String>,
    /// Every name Kraken uses for a market in an answer, to the product.
    product_of: HashMap<String, ProductId>,
    /// Whether the whole market list has been read.
    loaded: bool,
}

pub struct KrakenConnection {
    pub(super) api: Arc<Api>,
    session: Session,
    pub(super) clock: Arc<dyn Clock>,
    ws_url: String,
    timing: StreamTiming,
    network: Arc<dyn Network>,
    secrets: Vec<String>,
    can_stream: bool,
    pairs: Mutex<Pairs>,
    rates: Mutex<HashMap<String, (i64, Rates)>>,
}

pub(super) fn unreadable(what: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        format!("Kraken sent {what} that could not be read."),
    )
}

pub(super) fn decode<T: serde::de::DeserializeOwned>(value: Value, what: &str) -> Result<T> {
    serde_json::from_value(value).map_err(|_| unreadable(what))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The labels of the permissions in `needed` that `granted` does not hold.
fn missing_permissions(granted: &[String]) -> Vec<&'static str> {
    PERMISSION_LABELS
        .iter()
        .filter(|(name, _)| !granted.iter().any(|g| g == name))
        .map(|(_, label)| *label)
        .collect()
}

impl KrakenConnection {
    /// Checks the key and reads what it may do. Reads only.
    pub fn open(credentials: &Credentials, env: &Env) -> Result<Self> {
        if !DESCRIPTOR.missing_fields(credentials).is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Enter the API key and the private key.",
            ));
        }
        let key = credentials.get(FIELD_API_KEY).unwrap_or_default();
        let private = credentials.get(FIELD_PRIVATE_KEY).unwrap_or_default();
        let signer = Arc::new(KrakenSigner::new(key, private, Arc::clone(&env.clock))?);
        let secrets: Vec<String> = credentials.secret_values().map(str::to_owned).collect();
        let http = HttpClient::new(
            env.base_url().unwrap_or(BASE_URL),
            Arc::clone(&signer) as Arc<dyn RequestSigner>,
            Scrubber::new(secrets.iter().map(String::as_str)),
            env.request_gap(DESCRIPTOR.min_request_gap_ms),
            Arc::clone(env.network()),
        );
        let api = Arc::new(Api::new(http, Arc::clone(&signer)));

        // A request is refused when its nonce is not above the last one, and the nonce is a time:
        // so the difference to Kraken's clock is measured first and every nonce is corrected by
        // it. Kraken states its time in whole seconds, so the correction is good to about a
        // second, and the nonces only ever grow (see the signer).
        let before = env.clock.now_ms();
        let time: ServerTime = decode(api.public("Time", &[])?, "the exchange's time")?;
        let after = env.clock.now_ms();
        if time.unixtime <= 0 {
            return Err(unreadable("the exchange's time"));
        }
        // The middle of the second Kraken named is the best guess of when, within it, it was read.
        signer.set_offset(time.unixtime * 1000 + 500 - (before + after) / 2);

        let info: ApiKeyInfo = decode(api.read("GetApiKeyInfo", &[])?, "the key's permissions")?;
        if info.permissions.is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Kraken did not say what this API key may do, so it is not used.",
            ));
        }
        let missing = missing_permissions(&info.permissions);
        if !missing.is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Permission,
                format!(
                    "This API key cannot read the account. In Kraken's API settings tick: {}.",
                    missing.join(", ")
                ),
            ));
        }
        let granted = |name: &str| info.permissions.iter().any(|p| p == name);
        // The account id scopes the record of unconfirmed orders: a stand-in shared by two
        // accounts would let one show the other's.
        let id = info.iban.trim();
        if id.is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Kraken did not say which account this key belongs to.",
            ));
        }
        // The balances are read once here, so a key that cannot read them is refused now and not
        // on the first sync.
        let _: BTreeMap<String, BalanceExDto> =
            decode(api.read("BalanceEx", &[])?, "the balances")?;

        let can_stream = granted("create-ws-token");
        // Placing needs permission to create orders; following them live needs the WebSocket
        // token. Trading blind, with the order's fate known only a minute later, is not offered.
        let can_trade = granted("modify-trades") && can_stream;
        let session = Session {
            permissions: Permissions {
                can_view: true,
                can_trade,
                trade_unstated: false,
                can_transfer: granted("withdraw-funds") || granted("earn-funds"),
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
            ws_url: env.ws_url().unwrap_or(WS_URL).to_owned(),
            timing: env.stream_timing,
            network: Arc::clone(env.network()),
            secrets,
            can_stream,
            pairs: Mutex::new(Pairs::default()),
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

    fn keep(&self, entries: Vec<(ProductSpec, PairNames)>, whole_list: bool) -> Vec<ProductSpec> {
        let mut pairs = lock(&self.pairs);
        let mut specs = Vec::with_capacity(entries.len());
        for (spec, names) in entries {
            if pairs.altname.contains_key(spec.id.as_str()) && whole_list {
                // Two of Kraken's pairs for one market: the first stays.
                continue;
            }
            pairs
                .altname
                .insert(spec.id.as_str().to_owned(), names.altname);
            for alias in names.aliases {
                pairs.product_of.insert(alias, spec.id.clone());
            }
            specs.push(spec);
        }
        if whole_list {
            pairs.loaded = true;
        }
        specs
    }

    fn specs_from(&self, map: &BTreeMap<String, Value>) -> Vec<(ProductSpec, PairNames)> {
        let now = self.clock.now_ms();
        map.iter()
            .filter_map(|(key, value)| {
                let dto: AssetPairDto = serde_json::from_value(value.clone()).ok()?;
                spec_from(key, &dto, now)
            })
            .collect()
    }

    /// The name Kraken is asked for `product` by, from the market list when it was read, else read
    /// for just that market.
    pub(super) fn pair_for(&self, product: &ProductId) -> Result<String> {
        if let Some(name) = lock(&self.pairs).altname.get(product.as_str()) {
            return Ok(name.clone());
        }
        self.product(product)?;
        lock(&self.pairs)
            .altname
            .get(product.as_str())
            .cloned()
            .ok_or_else(|| {
                BrokerError::unsupported(format!(
                    "{product} is not a market that can be traded here."
                ))
            })
    }

    /// The product Kraken's name for a market stands for. The market list is read first if it has
    /// not been, so an order is shown in the market it was placed in; a name that stays unknown is
    /// shown as it is rather than hidden.
    pub(super) fn product_named(&self, raw: &str) -> ProductId {
        if !lock(&self.pairs).loaded {
            // Best effort: orders are worth showing even when the list cannot be read just now.
            let _ = self.products();
        }
        if let Some(product) = lock(&self.pairs).product_of.get(raw) {
            return product.clone();
        }
        symbol_of(raw).map_or_else(|| ProductId::new(raw), ProductId::new)
    }

    /// The fee rates of a market, from Kraken's volume-based schedule.
    pub(super) fn rates_for(&self, product: &ProductId) -> Option<Rates> {
        let now = self.clock.now_ms();
        if let Some((fetched, rates)) = lock(&self.rates).get(product.as_str())
            && now - fetched < RATES_FRESH_MS
        {
            return Some(*rates);
        }
        let pair = self.pair_for(product).ok()?;
        let (_, rates) = self.trade_volume(&pair).ok()?;
        let rates = rates?;
        lock(&self.rates).insert(product.as_str().to_owned(), (now, rates));
        Some(rates)
    }

    /// The 30-day volume and the market's rates, from `TradeVolume`.
    fn trade_volume(&self, pair: &str) -> Result<(TradeVolumeDto, Option<Rates>)> {
        let dto: TradeVolumeDto = decode(
            self.api.read("TradeVolume", &[("pair", pair)])?,
            "the fee schedule",
        )?;
        let percent = |map: &Option<BTreeMap<String, super::wire::FeeTierDto>>| {
            map.as_ref()
                .and_then(|entries| entries.values().next())
                .and_then(|tier| parse_decimal(&tier.fee))
                .and_then(|fee| fee.checked_div(Decimal::ONE_HUNDRED))
        };
        // A market not on a maker/taker schedule has only `fees`: the one rate for both.
        let taker = percent(&dto.fees);
        let rates = taker.map(|taker| Rates {
            taker,
            maker: percent(&dto.fees_maker).unwrap_or(taker),
        });
        Ok((dto, rates))
    }
}

impl Connection for KrakenConnection {
    fn broker(&self) -> BrokerId {
        ID
    }

    fn session(&self) -> &Session {
        &self.session
    }

    fn balances(&self) -> Result<Vec<Balance>> {
        let map: BTreeMap<String, BalanceExDto> =
            decode(self.api.read("BalanceEx", &[])?, "the balances")?;
        let id = self.account_id();
        let mut by_asset: BTreeMap<String, (Decimal, Decimal)> = BTreeMap::new();
        for (key, dto) in map {
            // Variants of an asset that is earning, staked or tokenized cannot be spent as it is,
            // and are not shown as if they could (see the documentation for this adapter).
            let Some(asset) = balance_asset(&key) else {
                continue;
            };
            let Some(balance) = parse_decimal(&dto.balance) else {
                continue;
            };
            let held = parse_decimal(&dto.hold_trade).unwrap_or(Decimal::ZERO);
            let credit = parse_decimal(&dto.credit).unwrap_or(Decimal::ZERO);
            let credit_used = parse_decimal(&dto.credit_used).unwrap_or(Decimal::ZERO);
            // Kraken's own formula for what can still be spent. A figure too large to add is not
            // read as a balance (it would otherwise panic the connection's thread).
            let Some(available) = spendable(balance, credit, credit_used, held) else {
                continue;
            };
            let entry = by_asset.entry(asset).or_default();
            let (Some(total), Some(total_held)) =
                (entry.0.checked_add(available), entry.1.checked_add(held))
            else {
                continue;
            };
            *entry = (total, total_held);
        }
        Ok(by_asset
            .into_iter()
            .filter(|(_, (available, held))| !available.is_zero() || !held.is_zero())
            .map(|(asset, (available, held))| Balance {
                account: id.clone(),
                asset,
                available,
                held,
            })
            .collect())
    }

    fn products(&self) -> Result<Vec<ProductSpec>> {
        let map: BTreeMap<String, Value> =
            decode(self.api.public("AssetPairs", &[])?, "the market list")?;
        let entries = self.specs_from(&map);
        let mut specs = self.keep(entries, true);
        // In one order whatever Kraken's keys sort as.
        specs.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(specs)
    }

    fn product(&self, id: &ProductId) -> Result<ProductSpec> {
        let asked = lock(&self.pairs)
            .altname
            .get(id.as_str())
            .cloned()
            .or_else(|| guessed_altname(id.as_str()));
        // The name asked for is a guess when the market has not been listed; if Kraken does not
        // know it, the whole list says whether the market exists under another name.
        if let Some(pair) = asked {
            match self.api.public("AssetPairs", &[("pair", pair.as_str())]) {
                Ok(value) => {
                    let map: BTreeMap<String, Value> = decode(value, "the market")?;
                    let entries = self.specs_from(&map);
                    if let Some(found) = entries.iter().position(|(spec, _)| &spec.id == id) {
                        let entry = entries.into_iter().nth(found);
                        return Ok(self.keep(entry.into_iter().collect(), false).remove(0));
                    }
                }
                Err(error) if matches!(error.kind, ErrorKind::NotFound | ErrorKind::Invalid) => {}
                Err(error) => return Err(error),
            }
        }
        let listed = self.products()?;
        listed.into_iter().find(|spec| &spec.id == id).ok_or_else(|| {
            BrokerError::new(
                ErrorKind::Unsupported,
                format!(
                    "{id} is not a market that can be traded here, or Kraken did not state all of \
                     its trading rules, so it is not offered."
                ),
            )
        })
    }

    fn quote(&self, id: &ProductId) -> Result<Quote> {
        // Kraken's ticker carries no time. The price is asked for just now, so it is stamped with
        // the moment it was asked for: no later than the price is true.
        let asked = self.clock.now_ms();
        let pair = self.pair_for(id)?;
        let map: BTreeMap<String, TickerDto> = decode(
            self.api.public("Ticker", &[("pair", pair.as_str())])?,
            "the best prices",
        )?;
        let ticker = map.into_values().next().ok_or_else(|| {
            BrokerError::new(ErrorKind::NotFound, "There are no prices for that market.")
        })?;
        let price = |list: &[String]| {
            list.first()
                .and_then(|text| parse_decimal(text))
                .filter(|v| *v > Decimal::ZERO)
        };
        let (bid, ask, last) = (price(&ticker.b), price(&ticker.a), price(&ticker.c));
        if bid.is_none() && ask.is_none() {
            return Err(BrokerError::new(
                ErrorKind::NotFound,
                "There are no prices for that market.",
            ));
        }
        Ok(Quote {
            bid,
            ask,
            last,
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
        // Kraken's rates differ by market and its schedule is only given for a named one. The
        // account's tier is the same for all, so one liquid market stands for it.
        let product = ProductId::new("BTC/USD");
        let pair = match self.pair_for(&product) {
            Ok(pair) => pair,
            Err(_) => {
                let listed = self.products()?;
                let first = listed.first().ok_or_else(|| {
                    BrokerError::new(ErrorKind::NotFound, "Kraken lists no markets.")
                })?;
                self.pair_for(&first.id)?
            }
        };
        let (dto, rates) = self.trade_volume(&pair)?;
        let currency = common_asset(&dto.currency).unwrap_or_default();
        let volume = dto.volume.trim();
        Ok(FeeSummary {
            tier: if volume.is_empty() {
                String::new()
            } else {
                format!("30-day volume {volume} {currency}")
                    .trim_end()
                    .to_owned()
            },
            maker_rate: rates.map(|r| r.maker),
            taker_rate: rates.map(|r| r.taker),
        })
    }

    fn open_stream(&self, sink: Arc<dyn EventSink>) -> Result<StreamHandle> {
        if !self.can_stream {
            return Err(BrokerError::new(
                ErrorKind::Permission,
                "This key has no WebSocket permission, so orders are not followed live; they are read again every minute. Choose WebSocket interface: On in the key's settings.",
            ));
        }
        Ok(stream::spawn(
            stream::Config {
                url: self.ws_url.clone(),
                api: Arc::clone(&self.api),
                secrets: self.secrets.clone(),
                timing: self.timing,
                network: Arc::clone(&self.network),
            },
            sink,
        ))
    }

    fn capabilities(&self, spec: &ProductSpec) -> Capabilities {
        if !self.session.permissions.can_trade {
            return Capabilities::blocked(
                "This API key can read but not trade. Create a key that also has Create & modify orders, Cancel & close orders and WebSocket interface: On.",
            );
        }
        if let Some(reason) = spec.restrictions.blocked_reason() {
            return Capabilities::blocked(reason);
        }
        if spec.restrictions.post_only {
            // Only post-only limit orders are taken, and a ticket cannot be made to send only
            // those: nothing is offered.
            return Capabilities::blocked(
                "This market currently takes only post-only orders, which cannot be placed from here.",
            );
        }
        let order_types = if spec.restrictions.limit_only {
            vec![OrderType::Limit]
        } else {
            vec![OrderType::Market, OrderType::Limit, OrderType::StopLimit]
        };
        // Good-til-date is not offered: its end time is whole seconds on Kraken, and a time that
        // was rounded is not the time the user chose.
        let tif = vec![
            TifKind::GoodTilCancelled,
            TifKind::ImmediateOrCancel,
            TifKind::FillOrKill,
        ];
        Capabilities {
            tradable: Tradability::Yes,
            order_types,
            // A stop-limit rests until triggered; only good-til-cancelled is sent for it.
            stop_limit_tif: vec![TifKind::GoodTilCancelled],
            tif,
            post_only: true,
            // Sizing a market buy by an amount to spend (flag `viqc`) is not used: the flag's
            // behaviour has not been observed.
            quote_sized_market: false,
            // `AmendOrder` changes a limit order in place, keeping its id. A stop-limit is not
            // changed (see the documentation for this adapter).
            native_edit: true,
            atomic_replace: false,
            brackets: false,
            margin: None,
        }
    }
}
