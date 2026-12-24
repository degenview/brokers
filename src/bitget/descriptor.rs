//! What the interface needs to know about Bitget without naming it anywhere else.

use crate::adapter::{AccountModel, ClientIdRules, CredentialField, Descriptor, FieldKind};
use crate::model::types::BrokerId;

pub const ID: BrokerId = BrokerId::new("bitget");
pub const DEMO_ID: BrokerId = BrokerId::new("bitget-demo");

pub const FIELD_API_KEY: &str = "api_key";
pub const FIELD_SECRET_KEY: &str = "secret_key";
pub const FIELD_PASSPHRASE: &str = "passphrase";

const FIELDS: &[CredentialField] = &[
    CredentialField {
        key: FIELD_API_KEY,
        label: "API key",
        hint: "Shown on the API key management page of your account",
        secret: true,
        kind: FieldKind::Text,
    },
    CredentialField {
        key: FIELD_SECRET_KEY,
        label: "Secret key",
        hint: "Shown once, when the key is created",
        secret: true,
        kind: FieldKind::Text,
    },
    CredentialField {
        key: FIELD_PASSPHRASE,
        label: "Passphrase",
        hint: "The one you chose when creating the key",
        secret: true,
        kind: FieldKind::Text,
    },
];

const BASE: Descriptor = Descriptor {
    id: ID,
    display_name: "Bitget",
    credential_fields: FIELDS,
    setup_steps: &[
        "Your Bitget account must be a Unified Trading Account. A Classic account can be upgraded on bitget.com.",
        "Sign in to bitget.com and open API key management. Create a system-generated API key and choose a passphrase.",
        "Give the key read-only access to Unified account management and Unified account trade. To place orders from DegenView, make Unified account trade read and write.",
        "Do not enable withdrawals or transfers. DegenView never moves funds and does not need them.",
        "Bind the key to this computer's public IP address. Bitget then refuses the key from anywhere else.",
        "Copy the API key, the secret key (shown once) and your passphrase into the fields below.",
    ],
    permission_note: "Read-only lets DegenView read balances and orders. Read and write trading lets it place, change and cancel spot orders. Withdrawal and transfer permissions are never needed.",
    docs_url: "https://www.bitget.com/api-doc/uta/intro",
    client_id: ClientIdRules {
        // `clientOid` is 1 to 32 characters, so the dashes of the 36-character id this crate makes
        // are left out and put back when it is read (see `mapping::wire_client_id`).
        max_len: 36,
        // A reused id is refused, and the order is not returned, so a retry looks first.
        idempotent: false,
    },
    market_source: "bitget",
    account_model: AccountModel::Flat,
    real_money: true,
    // Checked against the published documentation and the public endpoints, not yet against a
    // real key.
    experimental: true,
    us_only: false,
    // The tightest limit this adapter meets often is 5 requests a second (account information);
    // orders allow 10.
    min_request_gap_ms: 200,
};

pub static DESCRIPTOR: Descriptor = BASE;

/// Demo trading: real markets' rules, simulated money, keys of its own.
pub static DEMO_DESCRIPTOR: Descriptor = Descriptor {
    id: DEMO_ID,
    display_name: "Bitget Demo",
    credential_fields: FIELDS,
    setup_steps: &[
        "Sign in to bitget.com and switch to demo trading.",
        "While in demo trading, open API key management and create a Demo API key with a passphrase. A demo key works only for demo trading; a live key is refused here.",
        "Give the key read access to Unified account management, and read and write access to Unified account trade.",
        "Copy the API key, the secret key (shown once) and your passphrase into the fields below.",
    ],
    permission_note: "Demo keys read and trade the demo account only. No real money is involved.",
    real_money: false,
    ..BASE
};
