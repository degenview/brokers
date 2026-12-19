//! What the interface needs to know about Alpaca without naming it anywhere else. Two descriptors
//! share one adapter: the live account and the paper-trading account, which are separate
//! environments with separate keys.

use crate::adapter::{AccountModel, ClientIdRules, CredentialField, Descriptor, FieldKind};
use crate::model::types::BrokerId;

pub const ID: BrokerId = BrokerId::new("alpaca");
pub const PAPER_ID: BrokerId = BrokerId::new("alpaca-paper");

pub const FIELD_KEY_ID: &str = "key_id";
pub const FIELD_SECRET_KEY: &str = "secret_key";

const FIELDS: &[CredentialField] = &[
    CredentialField {
        key: FIELD_KEY_ID,
        label: "API key ID",
        hint: "Starts with AK for a live account, PK for a paper account",
        secret: true,
        kind: FieldKind::Text,
    },
    CredentialField {
        key: FIELD_SECRET_KEY,
        label: "Secret key",
        hint: "Shown once, when the key is generated",
        secret: true,
        kind: FieldKind::Text,
    },
];

/// Alpaca trades US stocks and ETFs here; the minimum gap keeps one sync far below Alpaca's limit
/// of 200 requests a minute per key (about 3 a second), counting the price reads.
const REQUEST_GAP_MS: u64 = 350;

pub static DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    display_name: "Alpaca",
    credential_fields: FIELDS,
    setup_steps: &[
        "Sign in to app.alpaca.markets and switch to your live account (Alpaca's trading API for a funded brokerage account; US stocks and ETFs only).",
        "On the home page, open API Keys and generate a new key.",
        "Alpaca keys cannot be limited to reading: anyone who holds this key and its secret can place and cancel orders in the account. Keep them private, and if they ever leak, regenerate the key at once.",
        "Copy the key ID and the secret now. Alpaca shows the secret only once.",
        "Paste both into the fields below.",
    ],
    permission_note: "Alpaca's keys all read and trade; none can be restricted, and none can move funds. DegenView only places orders you review and confirm.",
    docs_url: "https://docs.alpaca.markets/docs/trading-api",
    client_id: ClientIdRules {
        // `client_order_id` is up to 128 characters. The shared layer's ids are 36-character UUIDs.
        max_len: 36,
        // Alpaca refuses a reused id (422) and never returns the earlier order, so a retry looks
        // the order up first.
        idempotent: false,
    },
    market_source: "alpaca",
    account_model: AccountModel::Flat,
    real_money: true,
    // Verified against the published specification, not yet against a real key.
    experimental: true,
    us_only: false,
    min_request_gap_ms: REQUEST_GAP_MS,
};

pub static PAPER_DESCRIPTOR: Descriptor = Descriptor {
    id: PAPER_ID,
    display_name: "Alpaca Paper",
    credential_fields: FIELDS,
    setup_steps: &[
        "Sign in to app.alpaca.markets (a free account is enough) and switch to your paper account.",
        "On the home page, open API Keys and generate a new key. A paper key works only for the paper account; a live key is refused here.",
        "Copy the key ID and the secret now. Alpaca shows the secret only once.",
        "Paste both into the fields below. Orders placed here use simulated money: nothing real is bought or sold.",
    ],
    permission_note: "Paper keys read and trade the paper account only. No real money is involved.",
    docs_url: "https://docs.alpaca.markets/docs/paper-trading",
    client_id: ClientIdRules {
        max_len: 36,
        idempotent: false,
    },
    market_source: "alpaca",
    account_model: AccountModel::Flat,
    // Simulated money: the interface does not call it live.
    real_money: false,
    experimental: true,
    us_only: false,
    min_request_gap_ms: REQUEST_GAP_MS,
};
