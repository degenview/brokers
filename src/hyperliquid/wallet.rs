//! Addresses, the API wallet's key, and Hyperliquid's signature of an action.
//!
//! An action that trades ("L1 action") is signed in two steps. The action's MessagePack bytes, the
//! nonce, the sub-account it is for and the time it expires are hashed with Keccak-256. That hash
//! becomes the `connectionId` of an EIP-712 message `Agent { source, connectionId }`, whose
//! `source` says which network it is for (`a` for mainnet, `b` for testnet), so an action signed
//! for one is worth nothing on the other. The exchange recovers the signer's address from the
//! signature and looks for the account that approved it.

use k256::ecdsa::SigningKey;
use sha3::{Digest, Keccak256};
use std::fmt;

use super::action::Node;
use crate::error::{BrokerError, ErrorKind, Result};

pub fn keccak(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Keccak256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// `0x` and lower-case hex digits.
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("0x");
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Exactly `N` bytes written as hex, with or without `0x`. The digits are not copied anywhere else.
fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text)
        .as_bytes();
    if digits.len() != N * 2 {
        return None;
    }
    let mut out = [0_u8; N];
    for (byte, pair) in out.iter_mut().zip(digits.as_chunks::<2>().0) {
        let high = char::from(pair[0]).to_digit(16)?;
        let low = char::from(pair[1]).to_digit(16)?;
        *byte = u8::try_from(high * 16 + low).ok()?;
    }
    Some(out)
}

/// An account's public address. Shown and sent in lower case.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct Address([u8; 20]);

impl Address {
    /// Reads `0x` and 40 hex digits. Mixed case is a checksum (EIP-55) and must be right: a
    /// mistyped address is somebody else's or nobody's.
    pub fn parse(text: &str) -> Option<Self> {
        let digits = text
            .strip_prefix("0x")
            .or_else(|| text.strip_prefix("0X"))?;
        let address = Self(unhex(digits)?);
        let mixed = digits.bytes().any(|b| b.is_ascii_uppercase())
            && digits.bytes().any(|b| b.is_ascii_lowercase());
        (!mixed || address.checksummed()[2..] == *digits).then_some(address)
    }

    /// The address with its checksum in the case of its letters.
    fn checksummed(&self) -> String {
        let plain = hex(&self.0);
        let hash = keccak(&[&plain.as_bytes()[2..]]);
        plain
            .char_indices()
            .map(|(index, c)| {
                let Some(digit) = index.checked_sub(2) else {
                    return c;
                };
                let nibble = hash[digit / 2] >> (if digit % 2 == 0 { 4 } else { 0 }) & 0x0f;
                if nibble >= 8 {
                    c.to_ascii_uppercase()
                } else {
                    c
                }
            })
            .collect()
    }

    fn of(key: &k256::ecdsa::VerifyingKey) -> Self {
        let point = key.to_sec1_point(false);
        // The first byte says "uncompressed"; the address is the end of the hash of the rest.
        let hash = keccak(&[&point.as_bytes()[1..]]);
        let mut out = [0_u8; 20];
        out.copy_from_slice(&hash[12..]);
        Self(out)
    }

    /// `0x1234…cdef`, to tell accounts apart on screen.
    pub fn short(&self) -> String {
        let text = self.to_string();
        format!("{}…{}", &text[..6], &text[38..])
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex(&self.0))
    }
}

impl fmt::Debug for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Which network an action is signed for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Chain {
    Mainnet,
    Testnet,
}

/// What an action is signed together with.
#[derive(Clone, Copy, Debug)]
pub struct Envelope {
    pub nonce: u64,
    /// The sub-account the action is for, when it is not the account that approved the wallet.
    pub sub_account: Option<Address>,
    /// The time after which the exchange must refuse the action, in milliseconds.
    pub expires_after: Option<u64>,
}

/// A signature in the form the exchange endpoint takes.
#[derive(Clone, Eq, PartialEq)]
pub struct Signature {
    pub r: String,
    pub s: String,
    pub v: u8,
}

impl fmt::Debug for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Signature(<redacted>)")
    }
}

/// The hash of an action with what it is signed together with.
pub fn action_hash(action: &Node, envelope: &Envelope) -> [u8; 32] {
    let mut data = action.pack();
    data.extend(envelope.nonce.to_be_bytes());
    match &envelope.sub_account {
        None => data.push(0),
        Some(address) => {
            data.push(1);
            data.extend(address.0);
        }
    }
    if let Some(time) = envelope.expires_after {
        data.push(0);
        data.extend(time.to_be_bytes());
    }
    keccak(&[&data])
}

/// The EIP-712 hash that is signed.
pub fn signing_hash(chain: Chain, connection_id: &[u8; 32]) -> [u8; 32] {
    // Hyperliquid's own domain for trading actions: this chain id whatever the network.
    let mut chain_id = [0_u8; 32];
    chain_id[30..].copy_from_slice(&1337_u16.to_be_bytes());
    let domain = keccak(&[
        &keccak(&[
            b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)",
        ]),
        &keccak(&[b"Exchange"]),
        &keccak(&[b"1"]),
        &chain_id,
        &[0_u8; 32],
    ]);
    let source: &[u8] = match chain {
        Chain::Mainnet => b"a",
        Chain::Testnet => b"b",
    };
    let message = keccak(&[
        &keccak(&[b"Agent(string source,bytes32 connectionId)"]),
        &keccak(&[source]),
        connection_id,
    ]);
    keccak(&[b"\x19\x01", &domain, &message])
}

/// The private key of an API wallet. It is overwritten when dropped and never printed.
pub struct ApiWallet {
    key: SigningKey,
    address: Address,
}

impl fmt::Debug for ApiWallet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ApiWallet({})", self.address)
    }
}

impl ApiWallet {
    /// Reads 64 hex digits, with or without `0x`. The error never says what was given.
    pub fn parse(text: &str) -> Result<Self> {
        let invalid = || {
            BrokerError::new(
                ErrorKind::Invalid,
                "The API wallet's private key is not complete. It is 0x followed by 64 letters (a to f) and digits.",
            )
        };
        let mut bytes: [u8; 32] = unhex(text.trim()).ok_or_else(invalid)?;
        let key = SigningKey::from_slice(&bytes);
        k256::elliptic_curve::zeroize::Zeroize::zeroize(&mut bytes);
        let key = key.map_err(|_| invalid())?;
        let address = Address::of(key.verifying_key());
        Ok(Self { key, address })
    }

    /// The wallet's own address: not the account's.
    pub fn address(&self) -> Address {
        self.address
    }

    pub fn sign(&self, chain: Chain, action: &Node, envelope: &Envelope) -> Signature {
        let hash = signing_hash(chain, &action_hash(action, envelope));
        let (signature, recovery) = self.key.sign_prehash_recoverable(&hash);
        let (r, s) = signature.split_bytes();
        Signature {
            r: quantity(&r),
            s: quantity(&s),
            v: 27 + u8::from(recovery.is_y_odd()),
        }
    }
}

/// A 256-bit number as `0x` and hex digits without leading zeros, as the official SDK writes it.
fn quantity(bytes: &[u8]) -> String {
    let text = hex(bytes);
    let digits = text[2..].trim_start_matches('0');
    format!("0x{}", if digits.is_empty() { "0" } else { digits })
}

/// The address whose key made `signature` over `hash`, as the exchange works it out.
#[cfg(any(test, feature = "testing"))]
pub fn recover(hash: &[u8; 32], signature: &Signature) -> Option<Address> {
    let scalar =
        |text: &str| -> Option<[u8; 32]> { unhex(&format!("{:0>64}", text.strip_prefix("0x")?)) };
    let parsed =
        k256::ecdsa::Signature::from_scalars(scalar(&signature.r)?, scalar(&signature.s)?).ok()?;
    let recovery = k256::ecdsa::RecoveryId::from_byte(signature.v.checked_sub(27)?)?;
    k256::ecdsa::VerifyingKey::recover_from_prehash(hash, &parsed, recovery)
        .ok()
        .map(|key| Address::of(&key))
}

#[cfg(test)]
#[path = "signing_tests.rs"]
mod tests;
