//! Best prices, read for every market on screen at once. The runtime asks for each market's price
//! every couple of seconds, and Robinhood allows 100 requests a minute: one request per market
//! would spend that on three charts. `best_bid_ask` takes many markets, so one request names all
//! the ones asked for lately and serves them until the next round.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::{BrokerError, Result};
use crate::model::types::Quote;

/// How long one request serves: a little under the runtime's two seconds between reads.
const SERVES_FOR_MS: i64 = 1_500;
/// A market not asked for in this long is no longer named.
const NAMED_FOR_MS: i64 = 6_000;

/// One request: when it was made, the markets it named, and what it answered.
struct Round {
    at_ms: i64,
    named: BTreeSet<String>,
    answer: Result<BTreeMap<String, Quote>>,
}

#[derive(Default)]
pub(super) struct Prices {
    /// The markets asked for lately, with when.
    asked: BTreeMap<String, i64>,
    last: Option<Round>,
}

impl Prices {
    /// The price of `symbol` as of `now_ms`, calling `read` with every wanted market when the last
    /// answer no longer serves. A failure serves as long as an answer does, so an outage is not
    /// asked about once per market.
    pub(super) fn get(
        &mut self,
        symbol: &str,
        now_ms: i64,
        read: impl FnOnce(&[&str]) -> Result<BTreeMap<String, Quote>>,
    ) -> Result<Quote> {
        self.asked.insert(symbol.to_owned(), now_ms);
        self.asked.retain(|_, at| now_ms - *at < NAMED_FOR_MS);
        let serves = self.last.as_ref().is_some_and(|round| {
            now_ms - round.at_ms < SERVES_FOR_MS && round.named.contains(symbol)
        });
        if !serves {
            let names: Vec<&str> = self.asked.keys().map(String::as_str).collect();
            let answer = read(&names);
            self.last = Some(Round {
                at_ms: now_ms,
                named: self.asked.keys().cloned().collect(),
                answer,
            });
        }
        match self.last.as_ref().map(|round| &round.answer) {
            Some(Ok(quotes)) => quotes.get(symbol).cloned().ok_or_else(unread),
            Some(Err(error)) => Err(error.clone()),
            None => Err(unread()),
        }
    }
}

fn unread() -> BrokerError {
    super::connection::unreadable("a price")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn price(at: i64) -> Quote {
        Quote {
            bid: None,
            ask: None,
            last: None,
            time_ms: at,
        }
    }

    /// The markets each request named, when `markets` were asked about at the times given.
    fn requests(asked: &[(&str, i64)]) -> Vec<String> {
        let mut prices = Prices::default();
        let mut requests = Vec::new();
        for (market, at) in asked {
            prices
                .get(market, *at, |names| {
                    requests.push(names.join(","));
                    Ok(names
                        .iter()
                        .map(|n| ((*n).to_owned(), price(*at)))
                        .collect())
                })
                .expect("a price");
        }
        requests
    }

    #[test]
    fn one_request_serves_every_market_wanted() {
        let asked = [
            ("A", 0),
            ("B", 10),
            ("A", 2_000),
            ("B", 2_010),
            ("A", 4_000),
            ("B", 4_010),
        ];
        // B is new once; from then on a round is one request.
        assert_eq!(requests(&asked), ["A", "A,B", "A,B", "A,B"]);
    }

    #[test]
    fn a_market_no_longer_asked_for_is_left_out() {
        let asked = [("A", 0), ("B", 10), ("A", 2_000), ("A", 8_000)];
        assert_eq!(requests(&asked), ["A", "A,B", "A,B", "A"]);
    }

    #[test]
    fn a_failure_serves_the_round_like_an_answer() {
        let mut prices = Prices::default();
        let mut calls = 0;
        let mut ask = |market: &str, at: i64| {
            prices.get(market, at, |_| {
                calls += 1;
                Err(unread())
            })
        };
        assert!(ask("A", 0).is_err());
        assert!(ask("A", 100).is_err());
        assert!(ask("A", 2_000).is_err());
        assert_eq!(calls, 2);
    }
}
