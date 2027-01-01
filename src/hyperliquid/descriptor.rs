//! What the interface needs to know about the four Hyperliquid venues.

use crate::adapter::{AccountModel, ClientIdRules, CredentialField, Descriptor, FieldKind};
use crate::model::types::BrokerId;

pub const ID: BrokerId = BrokerId::new("hyperliquid");
pub const TESTNET_ID: BrokerId = BrokerId::new("hyperliquid-testnet");
pub const PERP_ID: BrokerId = BrokerId::new("hyperliquid-perp");
pub const PERP_TESTNET_ID: BrokerId = BrokerId::new("hyperliquid-perp-testnet");

/// The account's public address: the wallet's, or a sub-account's.
pub const FIELD_ACCOUNT: &str = "account";
/// The private key of an API wallet the account approved. Never the wallet's own.
pub const FIELD_API_WALLET_KEY: &str = "api_wallet_key";

const KEY_FIELD: CredentialField = CredentialField {
    key: FIELD_API_WALLET_KEY,
    label: "API wallet private key",
    hint: "0x…, shown once when the API wallet is created",
    secret: true,
    kind: FieldKind::Text,
};

const ACCOUNT_FIELD: CredentialField = CredentialField {
    key: FIELD_ACCOUNT,
    label: "Account address",
    hint: "0x…, the address your wallet shows",
    secret: false,
    kind: FieldKind::Text,
};

pub static DESCRIPTOR: Descriptor = SPOT;

const SPOT: Descriptor = Descriptor {
    id: ID,
    display_name: "Hyperliquid",
    credential_fields: &[ACCOUNT_FIELD, KEY_FIELD],
    setup_steps: &[
        "Open app.hyperliquid.xyz/API and connect the wallet you trade with.",
        "Enter a name for a new API wallet, choose Generate, then authorize it and sign the request in your wallet. It stays valid for the time you set, at most 180 days.",
        "Copy the API wallet's private key, which is shown once. Make one for DegenView alone. Never enter your own wallet's private key or recovery phrase.",
        "Enter your account's address (the one your wallet shows, not the API wallet's) and the API wallet's private key below.",
        "Only spot markets are traded, from your spot balance. If your account keeps spot and perpetuals balances apart, move USDC to spot on Hyperliquid first.",
    ],
    permission_note: "An API wallet can place and cancel orders but cannot withdraw. DegenView refuses your wallet's own key. To take the access back, remove the API wallet on Hyperliquid.",
    docs_url: "https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/nonces-and-api-wallets",
    client_id: ClientIdRules {
        // A client order id is 128 bits, written `0x` and 32 hex digits: the UUID this crate makes,
        // without its dashes (see `mapping::wire_client_id`).
        max_len: 36,
        // What a reused id does is not documented, so a retry looks first.
        idempotent: false,
    },
    market_source: "hyperliquid",
    account_model: AccountModel::Flat,
    real_money: true,
    // What was tried with a real account, and what was not, is in `docs/hyperliquid.md`.
    experimental: true,
    us_only: false,
    positions: false,
    read_only: false,
    // 1,200 of weight a minute for one address, most reads 20: the runtime's own pace stays well
    // under it, and this only spreads a burst.
    min_request_gap_ms: 50,
};

const TESTNET_NOTE: &str =
    "The test network uses play money. Still, never enter your wallet's own private key.";

/// Hyperliquid's test network: the same exchange with play money and accounts of its own.
pub static TESTNET_DESCRIPTOR: Descriptor = Descriptor {
    id: TESTNET_ID,
    display_name: "Hyperliquid Testnet",
    setup_steps: &[
        "Open app.hyperliquid-testnet.xyz/API and connect your wallet. The test network has accounts and API wallets of its own: one of the real network does not work here.",
        "Enter a name for a new API wallet, choose Generate, then authorize it and sign the request in your wallet.",
        "Enter your account's address and the API wallet's private key, which is shown once, below.",
        "Orders can be tried from the PURR/USDC chart. The test network numbers its other markets differently, so their charts are not matched.",
    ],
    permission_note: TESTNET_NOTE,
    real_money: false,
    ..SPOT
};

/// The perpetuals, builder-deployed markets included.
pub static PERP_DESCRIPTOR: Descriptor = PERPS;

const PERPS: Descriptor = Descriptor {
    id: PERP_ID,
    display_name: "Hyperliquid Perps",
    setup_steps: &[
        "Open app.hyperliquid.xyz/API and connect the wallet you trade with.",
        "Enter a name for a new API wallet, choose Generate, then authorize it and sign the request in your wallet. It stays valid for the time you set, at most 180 days.",
        "Copy the API wallet's private key, which is shown once. Make one for DegenView alone. Never enter your own wallet's private key or recovery phrase.",
        "Enter your account's address (the one your wallet shows, not the API wallet's) and the API wallet's private key below.",
        PERP_RISK,
    ],
    positions: true,
    ..SPOT
};

const PERP_RISK: &str = "Perpetuals are traded with leverage: a position can be liquidated and its margin lost. Check the leverage of a market before your first order there.";

/// Perpetuals on the test network: Hyperliquid's own markets only.
pub static PERP_TESTNET_DESCRIPTOR: Descriptor = Descriptor {
    id: PERP_TESTNET_ID,
    display_name: "Hyperliquid Perps Testnet",
    setup_steps: &[
        "Open app.hyperliquid-testnet.xyz/API and connect your wallet. The test network has accounts and API wallets of its own: one of the real network does not work here.",
        "Enter a name for a new API wallet, choose Generate, then authorize it and sign the request in your wallet.",
        "Enter your account's address and the API wallet's private key, which is shown once, below.",
        "Orders go to the test network, whose prices are not the real ones your charts show. Builder-deployed markets are not covered.",
    ],
    permission_note: TESTNET_NOTE,
    real_money: false,
    ..PERPS
};
