//! What the interface needs to know about Bitvavo without naming it anywhere else.

use crate::adapter::{AccountModel, ClientIdRules, CredentialField, Descriptor, FieldKind};
use crate::model::types::BrokerId;

pub const ID: BrokerId = BrokerId::new("bitvavo");

pub const FIELD_API_KEY: &str = "api_key";
pub const FIELD_API_SECRET: &str = "api_secret";

const FIELDS: &[CredentialField] = &[
    CredentialField {
        key: FIELD_API_KEY,
        label: "API key",
        hint: "64 characters, from Bitvavo's API settings",
        secret: true,
        kind: FieldKind::Text,
    },
    CredentialField {
        key: FIELD_API_SECRET,
        label: "API secret",
        hint: "Shown once, when the key is created",
        secret: true,
        kind: FieldKind::Text,
    },
];

/// Bitvavo allows 1000 weight points a minute per key and weighs a read of every open order
/// (without a market) at 100 and of the balance at 5. A gap of 150 ms keeps the plain requests
/// far below that; the heavy reads are made rarely (see `docs/bitvavo.md`).
const REQUEST_GAP_MS: u64 = 150;

pub static DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    display_name: "Bitvavo",
    credential_fields: FIELDS,
    setup_steps: &[
        "Sign in to bitvavo.com and open Settings, then API (account.bitvavo.com/user/api).",
        "Create a new API key. Tick View and Trade digital assets. Do not tick Withdraw digital assets: DegenView never moves funds, and a key that cannot withdraw cannot be used to empty the account.",
        "If you restrict the key to certain IP addresses, add the address of this computer, or Bitvavo refuses every request.",
        "Copy the API key and the API secret now. Bitvavo shows the secret only once.",
        "Paste both into the fields below.",
    ],
    permission_note: "View and Trade digital assets are needed (Bitvavo shows orders and trades only to a key that can trade). Never tick Withdraw digital assets: DegenView does not use it.",
    docs_url: "https://docs.bitvavo.com/docs/rest-api/introduction/",
    client_id: ClientIdRules {
        // `clientOrderId` is a UUID (36 characters), which is what the shared layer's ids are.
        max_len: 36,
        // Bitvavo refuses a reused id (error 220) and never returns the earlier order, so a retry
        // looks the order up first.
        idempotent: false,
    },
    market_source: "bitvavo",
    account_model: AccountModel::Flat,
    real_money: true,
    // Built from the published specification and checked against the service only without a key
    // (markets, time, prices, and how it refuses a request that is not signed correctly).
    experimental: true,
    us_only: false,
    min_request_gap_ms: REQUEST_GAP_MS,
};
