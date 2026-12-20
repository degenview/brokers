//! What the interface needs to know about Bitpanda without naming it anywhere else.

use crate::adapter::{AccountModel, ClientIdRules, CredentialField, Descriptor, FieldKind};
use crate::model::types::BrokerId;

pub const ID: BrokerId = BrokerId::new("bitpanda");

pub const FIELD_API_KEY: &str = "api_key";

const FIELDS: &[CredentialField] = &[CredentialField {
    key: FIELD_API_KEY,
    label: "API key",
    hint: "A key created on the Fusion tab; shown once",
    secret: true,
    kind: FieldKind::Text,
}];

/// Fusion allows 1,000 requests a minute per user, 240 of them for market data, shared by every
/// key the user has. A gap of 100 ms keeps a burst of reads inside that.
const REQUEST_GAP_MS: u64 = 100;

pub static DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    display_name: "Bitpanda Fusion",
    credential_fields: FIELDS,
    setup_steps: &[
        "Sign in to Bitpanda in a web browser and open API Keys in your account settings (app.bitpanda.com/my-account/apikey).",
        "Switch to the Fusion tab. A key made for the Bitpanda Public API does not work here.",
        "Create a key with the Read scope. Add the Trade scope only if you want to trade from DegenView. Leave Transfer off.",
        "Copy the key Bitpanda shows you, once, and paste it below.",
    ],
    permission_note: "Read lets DegenView read balances, orders and prices. Trade lets it place and cancel orders. Leave Transfer off: DegenView never moves money. A key lasts a year at most.",
    docs_url: "https://docs.fusion.bitpanda.com/create-an-api-key",
    client_id: ClientIdRules {
        // Fusion keeps no id of ours: these ids only name the local record of an order.
        max_len: 36,
        idempotent: false,
    },
    market_source: "bitpanda",
    account_model: AccountModel::Flat,
    real_money: true,
    // Built from the published specification; never run with a key.
    experimental: true,
    us_only: false,
    min_request_gap_ms: REQUEST_GAP_MS,
};
