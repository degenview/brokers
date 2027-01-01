//! Who an account is, and the API wallet that may trade for it.

use std::sync::{Arc, Mutex};

use serde_json::json;

use super::Environment;
use super::account::{Account, lock};
use super::api::{Api, Signer, unreadable};
use super::descriptor::{FIELD_ACCOUNT, FIELD_API_WALLET_KEY};
use super::mapping::Kind;
use super::wallet::{Address, ApiWallet};
use super::wire::{AgentDto, PerpStateDto, RoleDto};
use crate::adapter::Env;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::secret::Credentials;

/// How many request gaps lie between two checks that the API wallet is still approved: 30 seconds at
/// the production pace. The runtime's full read, once a minute while nothing happens, thus checks every
/// time. A check weighs 60 of the 1,200 a minute an address may use.
const KEY_CHECK_GAPS: u32 = 600;

fn role(api: &Api, address: &Address) -> Result<RoleDto> {
    api.info(
        &json!({"type": "userRole", "user": address.to_string()}),
        "what kind of account that is",
    )
}

/// Reads the exchange's time. It states that only with some answers; this is the cheapest of an
/// account's.
fn read_clock(account: &Account) -> Result<()> {
    let asked = account.api.uptime_ms();
    let state: PerpStateDto = account
        .api
        .info(&account.request("clearinghouseState"), "the account")?;
    if state.time <= 0 {
        return Err(BrokerError::new(
            ErrorKind::Transient,
            "Hyperliquid did not say what time it is there, and without that no order can be dated. Try again.",
        ));
    }
    account.api.set_server_time(state.time, asked);
    Ok(())
}

/// Reads the account's address from what was entered, before anything is asked about it.
fn read_address(credentials: &Credentials) -> Result<Address> {
    let text = credentials.get(FIELD_ACCOUNT).unwrap_or_default().trim();
    if text.is_empty() {
        return Err(BrokerError::invalid("Enter your account's address."));
    }
    let digits = text.strip_prefix("0x").unwrap_or(text);
    if digits.len() == 64 && digits.chars().all(|c| c.is_ascii_hexdigit()) {
        // Not repeated, and said plainly: this field is shown on screen.
        return Err(BrokerError::invalid(
            "That is a private key, not an address. The address is 0x followed by 40 letters and digits. If it is your wallet's own key, do not enter it anywhere.",
        ));
    }
    Address::parse(text).ok_or_else(|| {
        BrokerError::invalid(
            "That is not a complete address. It is 0x followed by 40 letters (a to f) and digits; copy it whole from your wallet.",
        )
    })
}

/// Finds out whose account `address` is: the address that approves API wallets for it, which is a
/// sub-account's master. `Err` for an address nothing can be read or traded with.
fn owner_of(api: &Api, address: &Address) -> Result<Address> {
    let answer = role(api, address)?;
    match answer.role.as_str() {
        "user" => Ok(*address),
        "vault" => Err(BrokerError::unsupported(
            "That is the address of a vault. Trading for a vault is not supported here.",
        )),
        "subAccount" => {
            Address::parse(&answer.data.master).ok_or_else(|| unreadable("the account"))
        }
        "agent" => Err(BrokerError::invalid(
            "That is the address of an API wallet. Enter the address of the account it trades for: the one your wallet shows.",
        )),
        "missing" => Err(BrokerError::invalid(
            "Hyperliquid knows no account with that address. Check the address, and that you have deposited there.",
        )),
        _ => Err(unreadable("the account")),
    }
}

/// The API wallet that signs, and whether the account still approves of it. Every read is public, so
/// nothing but this would say that the approval is gone before an order is refused.
pub(super) struct Approval {
    pub signer: Signer,
    api: Arc<Api>,
    account: Arc<Account>,
    /// The account that approved the API wallet.
    master: Address,
    /// When the approval ends, where Hyperliquid said.
    ends_ms: Option<i64>,
    check_ms: i64,
    /// The uptime at the last check: this computer's clock can be set back, and no check would come
    /// for as long.
    checked_ms: Mutex<i64>,
}

/// What a session that trades starts with.
pub(super) struct Opened {
    pub api: Arc<Api>,
    pub account: Arc<Account>,
    pub approval: Arc<Approval>,
    /// Whether the account is a sub-account.
    pub is_sub_account: bool,
}

/// Checks the address and the API wallet's key. Reads only, and signs nothing.
pub(super) fn open(
    environment: &'static Environment,
    kind: Kind,
    credentials: &Credentials,
    env: &Env,
) -> Result<Opened> {
    let address = read_address(credentials)?;
    let key = credentials
        .get(FIELD_API_WALLET_KEY)
        .unwrap_or_default()
        .trim();
    if key.is_empty() {
        return Err(BrokerError::invalid("Enter the API wallet's private key."));
    }
    let wallet = ApiWallet::parse(key)?;
    // The one thing that must not be kept here: the key that owns the money.
    let main_key = || {
        BrokerError::new(
            ErrorKind::Invalid,
            "That is a wallet's own private key, which can withdraw everything. It was not kept. Create an API wallet at app.hyperliquid.xyz/API and enter that wallet's key: it can trade but not withdraw.",
        )
    };
    if wallet.address() == address {
        return Err(main_key());
    }

    let gap = env.request_gap(environment.descriptor.min_request_gap_ms);
    let bare = key.strip_prefix("0x").unwrap_or(key);
    let api = Arc::new(Api::new(
        env.base_url().unwrap_or(environment.base_url),
        env,
        gap,
        [key, bare],
    ));
    let master = owner_of(&api, &address)?;
    let signer = role(&api, &wallet.address())?;
    match signer.role.as_str() {
        "agent" if Address::parse(&signer.data.user) == Some(master) => {}
        "agent" => {
            return Err(BrokerError::new(
                ErrorKind::Auth,
                "That API wallet was approved by another account. Enter the address of the account you created it with.",
            ));
        }
        "missing" => return Err(not_approved()),
        "user" | "subAccount" | "vault" => return Err(main_key()),
        _ => return Err(unreadable("what that key belongs to")),
    }
    let ends_ms = approval_end(&api, &master, &wallet.address());
    let account = Arc::new(Account::new(Arc::clone(&api), address, kind));
    read_clock(&account)?;
    let approval = Approval {
        signer: Signer {
            wallet,
            chain: environment.chain,
            sub_account: (master != address).then_some(address),
        },
        api: Arc::clone(&api),
        account: Arc::clone(&account),
        master,
        ends_ms,
        check_ms: i64::try_from((gap * KEY_CHECK_GAPS).as_millis()).unwrap_or(i64::MAX),
        checked_ms: Mutex::new(env.clock.uptime_ms()),
    };
    approval.check_end()?;
    Ok(Opened {
        api,
        account,
        approval: Arc::new(approval),
        is_sub_account: master != address,
    })
}

impl Approval {
    fn check_end(&self) -> Result<()> {
        match self.ends_ms {
            Some(end) if end <= self.api.server_now_ms()? => Err(not_approved()),
            _ => Ok(()),
        }
    }

    /// Notices, now and then, that the API wallet was removed or has expired. A check that gets no
    /// answer says nothing and is made again.
    pub fn check(&self) -> Result<()> {
        self.check_end()?;
        let now = self.api.uptime_ms();
        if now.saturating_sub(*lock(&self.checked_ms)) < self.check_ms {
            return Ok(());
        }
        let Ok(answer) = role(&self.api, &self.signer.wallet.address()) else {
            return Ok(());
        };
        if answer.role != "agent" || Address::parse(&answer.data.user) != Some(self.master) {
            return Err(not_approved());
        }
        *lock(&self.checked_ms) = now;
        // Two clocks drift apart. Without an answer the last measure stands.
        let _ = read_clock(&self.account);
        self.check_end()
    }

    /// Has the next check ask, whatever the time.
    pub fn doubt(&self) {
        *lock(&self.checked_ms) = i64::MIN / 2;
    }
}

fn not_approved() -> BrokerError {
    BrokerError::new(
        ErrorKind::Auth,
        "Hyperliquid does not know this API wallet (any more): it was never approved, was removed, or has expired. Create a new one at app.hyperliquid.xyz/API and connect again.",
    )
}

/// When the approval of a named API wallet ends. `None` when it is not said: the request is not in
/// Hyperliquid's reference, and an API wallet without a name is not in its answer.
fn approval_end(api: &Api, master: &Address, wallet: &Address) -> Option<i64> {
    let request = json!({"type": "extraAgents", "user": master.to_string()});
    let agents: Vec<AgentDto> = api.info(&request, "the API wallets").ok()?;
    agents
        .iter()
        .find(|agent| Address::parse(&agent.address) == Some(*wallet))
        .and_then(|agent| agent.valid_until)
}
