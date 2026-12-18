//! What the interface needs to know about Robinhood without naming it anywhere else.

use crate::adapter::{AccountModel, ClientIdRules, CredentialField, Descriptor, FieldKind};
use crate::model::types::BrokerId;

pub const ID: BrokerId = BrokerId::new("robinhood");

pub const FIELD_API_KEY: &str = "api_key";
pub const FIELD_PRIVATE_KEY: &str = "private_key";

const FIELDS: &[CredentialField] = &[
    CredentialField {
        key: FIELD_API_KEY,
        label: "API key",
        hint: "rh-api-…, shown by Robinhood after you add a key",
        secret: true,
        kind: FieldKind::Text,
    },
    CredentialField {
        key: FIELD_PRIVATE_KEY,
        label: "Private key",
        hint: "The base64 private key of the pair you generated",
        secret: true,
        kind: FieldKind::Base64,
    },
];

/// Robinhood allows 100 requests a minute per account, 300 in bursts. A gap of 200 ms keeps a
/// burst of reads inside that; the reads made all the time are few (see `docs/robinhood.md`).
const REQUEST_GAP_MS: u64 = 200;

pub static DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    display_name: "Robinhood",
    credential_fields: FIELDS,
    setup_steps: &[
        "Robinhood asks you for a public key and keeps only that. Generate an Ed25519 key pair with the script in Robinhood's API documentation (docs.robinhood.com/crypto/trading, \"Creating a key pair\").",
        "Sign in to robinhood.com in a web browser, open your crypto account settings (robinhood.com/account/crypto) and select Add key.",
        "Paste the public key, and enable the actions to read accounts, holdings, orders, products and quotes. Enable placing and cancelling orders only if you want to trade from DegenView.",
        "Copy the API key Robinhood shows you.",
        "Paste the API key and your private key into the fields below. The private key never leaves this computer.",
    ],
    permission_note: "Reading lets DegenView read balances and orders. Placing and cancelling orders lets it trade. The Crypto Trading API cannot move money or crypto out of the account.",
    docs_url: "https://docs.robinhood.com/crypto/trading/",
    client_id: ClientIdRules {
        // `client_order_id` is a UUID, which is what the shared layer's ids are.
        max_len: 36,
        // Robinhood documents it as "for idempotency validation" without saying whether a reused
        // id returns the earlier order, so a retry looks the order up first.
        idempotent: false,
    },
    market_source: "robinhood",
    account_model: AccountModel::Flat,
    real_money: true,
    // Built from the published specification; never run with a key.
    experimental: true,
    min_request_gap_ms: REQUEST_GAP_MS,
};
