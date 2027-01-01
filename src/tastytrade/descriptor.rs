//! What the interface needs to know about tastytrade without naming it anywhere else. Two
//! descriptors share one adapter: the live account and the sandbox, which are separate
//! environments with separate sign-ins.

use crate::adapter::{AccountModel, ClientIdRules, CredentialField, Descriptor, FieldKind};
use crate::model::types::BrokerId;

pub const ID: BrokerId = BrokerId::new("tastytrade");
pub const SANDBOX_ID: BrokerId = BrokerId::new("tastytrade-sandbox");

pub const FIELD_CLIENT_SECRET: &str = "client_secret";
pub const FIELD_REFRESH_TOKEN: &str = "refresh_token";
pub const FIELD_ACCOUNT: &str = "account_number";

const FIELDS: &[CredentialField] = &[
    CredentialField {
        key: FIELD_CLIENT_SECRET,
        label: "Client secret",
        hint: "Shown once, when the OAuth app is created",
        secret: true,
        kind: FieldKind::Text,
    },
    CredentialField {
        key: FIELD_REFRESH_TOKEN,
        label: "Refresh token",
        hint: "Made by Create Grant on the OAuth app",
        secret: true,
        kind: FieldKind::Text,
    },
    CredentialField {
        key: FIELD_ACCOUNT,
        label: "Account number (optional)",
        hint: "Needed only when your login has more than one account",
        secret: false,
        kind: FieldKind::OptionalText,
    },
];

/// Gentle on a sign-in that is shared with the user's other tools. Some account endpoints are said
/// to take one request a second; a request answered 429 waits and, if it only reads, is repeated.
const REQUEST_GAP_MS: u64 = 250;

pub static DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    display_name: "tastytrade",
    credential_fields: FIELDS,
    setup_steps: &[
        "At my.tastytrade.com open Manage > My Profile > API > OAuth Applications and create a client with the scopes read, trade and openid and any redirect address, such as https://localhost. tastytrade asks for two-factor authentication to be on.",
        "Copy the client secret. tastytrade shows it only once.",
        "On the application, choose Create Grant and copy the refresh token.",
        "Paste both into the fields below. With more than one account, also enter the number of the one to trade in.",
    ],
    permission_note: "The read and trade scopes can read the account and place orders; they cannot move money. To only look, grant read alone. DegenView only places orders you review and confirm. US stocks and ETFs, whole shares.",
    docs_url: "https://developer.tastytrade.com/docs/authentication/oauth2",
    client_id: ClientIdRules {
        // `external-identifier` is free text. The shared layer's ids are 36-character UUIDs.
        max_len: 36,
        // tastytrade does not deduplicate: a retry must look the order up first.
        idempotent: false,
    },
    // tastytrade's own market data is dxFeed, and so are its symbols.
    market_source: "dxfeed",
    account_model: AccountModel::Flat,
    real_money: true,
    // Written from the published documentation, not yet run against a real account.
    experimental: true,
    us_only: false,
    positions: false,
    read_only: false,
    min_request_gap_ms: REQUEST_GAP_MS,
};

pub static SANDBOX_DESCRIPTOR: Descriptor = Descriptor {
    id: SANDBOX_ID,
    display_name: "tastytrade Sandbox",
    credential_fields: FIELDS,
    setup_steps: &[
        "Create a sandbox user and account at developer.tastytrade.com (free; separate from your real login).",
        "Create an OAuth application for the sandbox user, then Create Grant for a refresh token.",
        "Paste the client secret and the refresh token below. Orders placed here are simulated, and the sandbox resets every day.",
    ],
    permission_note: "Sandbox sign-ins reach only the simulation. No real money is involved. The sandbox serves no prices, so DegenView shows none from it.",
    docs_url: "https://developer.tastytrade.com/docs/getting-started/sandbox",
    client_id: ClientIdRules {
        max_len: 36,
        idempotent: false,
    },
    market_source: "dxfeed",
    account_model: AccountModel::Flat,
    real_money: false,
    experimental: true,
    us_only: false,
    positions: false,
    read_only: false,
    min_request_gap_ms: REQUEST_GAP_MS,
};
