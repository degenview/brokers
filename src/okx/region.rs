//! The OKX entity an account was registered with, and the hosts that serve it.
//!
//! OKX runs separate services with separate accounts and keys. A key made on one entity is known
//! only to that entity's hosts, so the host is chosen from the account, never guessed: a key sent
//! to another entity's host is refused, and the entity's name is the only way to tell the user
//! which one to pick. Signing is the same for all of them (`docs/okx.md`, "Regions").

use super::descriptor::FIELD_REGION;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::secret::Credentials;

/// An OKX service. [`Region::Global`] is the default: a credential saved before the choice existed
/// has no value for it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Region {
    /// Sign-in at `okx.com`: accounts registered outside the US, Australia and the EEA.
    #[default]
    Global,
    /// Sign-in at `app.okx.com`: accounts registered in the US and Australia. API host `us.okx.com`.
    Us,
    /// Sign-in at `my.okx.com`: accounts registered in the European Economic Area. API host
    /// `eea.okx.com`.
    Eea,
}

pub const GLOBAL: &str = "global";
pub const US: &str = "us";
pub const EEA: &str = "eea";

impl Region {
    /// The value stored in the credential.
    pub const fn value(self) -> &'static str {
        match self {
            Self::Global => GLOBAL,
            Self::Us => US,
            Self::Eea => EEA,
        }
    }

    /// The region a credential names. No value, or a blank one, is the default; a value this
    /// version does not know is an error, never the default, so a credential from a newer version
    /// cannot quietly go to the wrong host.
    pub fn of(credentials: &Credentials) -> Result<Self> {
        let value = credentials.get(FIELD_REGION).map_or("", str::trim);
        match value {
            "" | GLOBAL => Ok(Self::Global),
            US => Ok(Self::Us),
            EEA => Ok(Self::Eea),
            _ => Err(BrokerError::new(
                ErrorKind::Invalid,
                "Choose where your OKX account was registered.",
            )),
        }
    }

    /// The REST host (requests are under `/api/v5`).
    pub(crate) const fn base_url(self) -> &'static str {
        match self {
            Self::Global => "https://www.okx.com",
            Self::Us => "https://us.okx.com",
            Self::Eea => "https://eea.okx.com",
        }
    }

    /// The private account stream.
    pub(crate) const fn ws_url(self) -> &'static str {
        match self {
            Self::Global => "wss://ws.okx.com/ws/v5/private",
            Self::Us => "wss://wsus.okx.com/ws/v5/private",
            Self::Eea => "wss://wseea.okx.com/ws/v5/private",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(value: Option<&str>) -> Result<Region> {
        let mut credentials = Credentials::new();
        if let Some(value) = value {
            credentials.set(FIELD_REGION, value);
        }
        Region::of(&credentials)
    }

    #[test]
    fn a_credential_without_a_region_is_global() {
        assert_eq!(of(None).unwrap(), Region::Global);
        assert_eq!(of(Some("")).unwrap(), Region::Global);
        assert_eq!(of(Some("  ")).unwrap(), Region::Global);
    }

    #[test]
    fn every_region_reads_back_from_its_own_value() {
        for region in [Region::Global, Region::Us, Region::Eea] {
            assert_eq!(of(Some(region.value())).unwrap(), region);
        }
    }

    #[test]
    fn an_unknown_region_is_refused_and_never_the_default() {
        let error = of(Some("tr")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert!(of(Some("GLOBAL")).is_err());
    }

    /// The hosts as five independent projects write them (ccxt `okx`/`okxus`/`myokx`, Nautilus
    /// Trader's OKX adapter, OKX.Net, `okx-api` and OKX's own documentation, read 2026-12-15): REST
    /// on the entity's host, the private stream on `ws`, `wsus` or `wseea` at the default port.
    /// A change here is a change of where a signed request goes, so it has to be deliberate.
    #[test]
    fn the_hosts_are_the_ones_okx_and_other_clients_use() {
        for (region, rest, stream) in [
            (
                Region::Global,
                "https://www.okx.com",
                "wss://ws.okx.com/ws/v5/private",
            ),
            (
                Region::Us,
                "https://us.okx.com",
                "wss://wsus.okx.com/ws/v5/private",
            ),
            (
                Region::Eea,
                "https://eea.okx.com",
                "wss://wseea.okx.com/ws/v5/private",
            ),
        ] {
            assert_eq!(region.base_url(), rest, "{region:?}");
            assert_eq!(region.ws_url(), stream, "{region:?}");
        }
    }

    /// Each entity has its own REST and stream host, and a key is known to one entity only: two
    /// regions sharing a host would send one's key to the other.
    #[test]
    fn regions_do_not_share_a_host() {
        let regions = [Region::Global, Region::Us, Region::Eea];
        for (i, a) in regions.iter().enumerate() {
            for b in &regions[i + 1..] {
                assert_ne!(a.base_url(), b.base_url());
                assert_ne!(a.ws_url(), b.ws_url());
            }
            assert!(a.base_url().starts_with("https://"));
            assert!(a.ws_url().starts_with("wss://"));
            assert!(a.ws_url().ends_with("/ws/v5/private"));
        }
    }
}
