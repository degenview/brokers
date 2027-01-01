//! Paging through lists that an exchange keeps per market, newest first, without dropping a row or
//! repeating one.
//!
//! Some exchanges list orders and trades one market at a time, each list newest first, cut at a
//! limit, and filtered by a start and an end time. A list of the whole account therefore reads
//! several markets and merges them, and "the next page" must continue every one of them from the
//! same place. Two things go wrong with a cursor that is only a time:
//!
//! * Markets that filled their page stop at different times. A cursor taken from the oldest
//!   of them skips what a busier market has between its own stop and that time.
//! * Rows share a millisecond. A cursor at a boundary either repeats the boundary row (if the
//!   service's `end` includes it) or skips its neighbours (if it does not), and a page made only
//!   of repeats never moves on.
//!
//! The rule used here is the usual merge of sorted streams:
//!
//! 1. Each market says how far down it is *complete*: a market that filled its page is complete
//!    down to its oldest row; one that did not is complete down to the start of the time it was
//!    asked about (or entirely, when nothing older exists).
//! 2. The page holds only rows *after* the highest of those marks, [`merge`]'s `low`: at it and
//!    below it some market has rows we have not seen (a market that filled its page was cut
//!    somewhere in the millisecond of its oldest row), so they are left for the next page.
//! 3. The cursor is that boundary, a time, and the keys of the rows already shown at exactly that
//!    time. The next page asks every market again from one millisecond past the boundary, so it
//!    makes no difference whether the service's `end` includes its limit or not, and drops what
//!    the keys say was shown.
//!
//! A page with no row to show, that starts where the last did, is read again at the largest page
//! size: that is what a page of rows that all share one millisecond (the fills of one big market
//! order) needs. More rows than the largest page at one millisecond in one market end the list
//! there, since asking again would return the same rows for ever.

use std::collections::BTreeSet;

use crate::error::Result;

/// One row of a list, whatever it is.
#[derive(Clone, Debug)]
pub(crate) struct Listed<T> {
    pub ts: i64,
    /// Unique across markets (`MARKET:id`).
    pub key: String,
    pub item: T,
}

/// What one market's list answered.
#[derive(Debug)]
pub(crate) struct MarketRead<T> {
    /// The rows that can be shown (readable, and wanted).
    pub rows: Vec<Listed<T>>,
    /// Below this time there may be more rows in this market; `None` when there is nothing older.
    pub more_below: Option<i64>,
}

/// Where the next page starts: the rows shown at exactly `ts` are not shown again, and nothing
/// newer is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Frontier {
    pub ts: i64,
    pub seen: BTreeSet<String>,
}

const PREFIX: &str = "t:";

impl Frontier {
    pub fn parse(cursor: &str) -> Option<Self> {
        let rest = cursor.strip_prefix(PREFIX)?;
        let (ms, keys) = rest.split_once(':').unwrap_or((rest, ""));
        Some(Self {
            ts: ms.parse().ok()?,
            seen: keys
                .split(',')
                .filter(|key| !key.is_empty())
                .map(str::to_owned)
                .collect(),
        })
    }

    pub fn cursor(&self) -> String {
        if self.seen.is_empty() {
            return format!("{PREFIX}{}", self.ts);
        }
        let keys: Vec<&str> = self.seen.iter().map(String::as_str).collect();
        format!("{PREFIX}{}:{}", self.ts, keys.join(","))
    }

    /// Whether a row at `ts` with `key` was shown on an earlier page.
    pub fn has_shown(&self, ts: i64, key: &str) -> bool {
        ts > self.ts || (ts == self.ts && self.seen.contains(key))
    }

    /// The `end` to ask every market for: one past the boundary, so that a service that excludes
    /// its `end` still returns the boundary's own millisecond.
    pub fn end_param(&self) -> i64 {
        self.ts.saturating_add(1)
    }
}

/// One page of the merged lists, and where the next starts (`None` when nothing is left).
pub(crate) fn merge<T>(
    reads: Vec<MarketRead<T>>,
    frontier: Option<&Frontier>,
    limit: usize,
) -> (Vec<Listed<T>>, Option<Frontier>) {
    let low = reads.iter().filter_map(|read| read.more_below).max();
    let mut rows: Vec<Listed<T>> = reads
        .into_iter()
        .flat_map(|read| read.rows)
        .filter(|row| frontier.is_none_or(|f| !f.has_shown(row.ts, &row.key)))
        .filter(|row| low.is_none_or(|low| row.ts > low))
        .collect();
    rows.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| b.key.cmp(&a.key)));
    rows.dedup_by(|a, b| a.key == b.key);
    let cut = rows.len() > limit;
    rows.truncate(limit);
    // Where the next page starts: below the rows kept, and no lower than `low`.
    let boundary = if cut {
        rows.last().map(|row| row.ts)
    } else {
        low
    };
    let next = boundary.map(|ts| {
        let mut seen: BTreeSet<String> = rows
            .iter()
            .filter(|row| row.ts == ts)
            .map(|row| row.key.clone())
            .collect();
        // Rows already shown at this very time stay shown.
        if let Some(frontier) = frontier.filter(|f| f.ts == ts) {
            seen.extend(frontier.seen.iter().cloned());
        }
        Frontier { ts, seen }
    });
    (rows, next)
}

/// Pages with `fetch` (which reads every market from a frontier at a page size) until the page
/// moves on, never returning one that is only a repeat of the last.
pub(crate) fn page<T>(
    frontier: Option<&Frontier>,
    limit: usize,
    max_limit: usize,
    mut fetch: impl FnMut(Option<&Frontier>, usize) -> Result<Vec<MarketRead<T>>>,
) -> Result<(Vec<Listed<T>>, Option<Frontier>)> {
    let mut size = limit;
    loop {
        let reads = fetch(frontier, size)?;
        let (rows, next) = merge(reads, frontier, limit);
        let stuck = rows.is_empty() && next.is_some() && next.as_ref() == frontier;
        if !stuck {
            return Ok((rows, next));
        }
        if size < max_limit {
            // Every row asked for was one already shown: ask for more of the same millisecond.
            size = max_limit;
            continue;
        }
        // More rows than the largest page share one millisecond: asking again returns the same
        // rows, so the list ends here.
        return Ok((rows, None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Rows = Vec<(u32, i64)>;

    fn row(market: &str, id: u32, ts: i64) -> Listed<String> {
        Listed {
            ts,
            key: format!("{market}:{id}"),
            item: format!("{market}{id}"),
        }
    }

    /// A market holding `rows`, read at `limit` from `frontier`, as such an exchange answers: newest
    /// first, at or before `end` (or before it, for a service that excludes it), cut at the limit.
    fn read(
        market: &str,
        rows: &Rows,
        frontier: Option<&Frontier>,
        limit: usize,
        inclusive: bool,
    ) -> MarketRead<String> {
        let mut all = rows.clone();
        all.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));
        let end = frontier.map(Frontier::end_param);
        let listed: Rows = all
            .into_iter()
            .filter(|(_, ts)| end.is_none_or(|e| if inclusive { *ts <= e } else { *ts < e }))
            .take(limit)
            .collect();
        let full = listed.len() >= limit;
        MarketRead {
            more_below: if full {
                listed.iter().map(|(_, ts)| *ts).min()
            } else {
                None
            },
            rows: listed
                .iter()
                .map(|(id, ts)| row(market, *id, *ts))
                .collect(),
        }
    }

    /// Reads every page and returns the keys in order.
    fn walk(markets: &[(&str, Rows)], limit: usize, max: usize, inclusive: bool) -> Vec<String> {
        let mut shown = Vec::new();
        let mut frontier: Option<Frontier> = None;
        for _ in 0..200 {
            let (rows, next) = page(frontier.as_ref(), limit, max, |f, size| {
                Ok(markets
                    .iter()
                    .map(|(name, rows)| read(name, rows, f, size, inclusive))
                    .collect())
            })
            .unwrap();
            shown.extend(rows.into_iter().map(|row| row.key));
            match next {
                Some(next) => frontier = Some(next),
                None => return shown,
            }
        }
        panic!("the pages never ended: {shown:?}");
    }

    fn expected(markets: &[(&str, Rows)]) -> Vec<String> {
        let mut all: Vec<(i64, String)> = markets
            .iter()
            .flat_map(|(name, rows)| {
                rows.iter()
                    .map(move |(id, ts)| (*ts, format!("{name}:{id}")))
            })
            .collect();
        all.sort_by(|a, b| b.cmp(a));
        all.into_iter().map(|(_, key)| key).collect()
    }

    #[test]
    fn a_busy_market_is_not_skipped_by_the_stopping_point_of_a_quieter_one() {
        // The case of one cursor taken from the oldest of all full markets: with a limit of two,
        // A answers 100 and 90 and B answers 70 and 60; the next page used to begin at 60 and
        // lose A's fill at 80.
        let markets = [
            ("A", vec![(1, 100), (2, 90), (3, 80), (4, 50)]),
            ("B", vec![(5, 70), (6, 60), (7, 40)]),
        ];
        for inclusive in [true, false] {
            assert_eq!(
                walk(&markets, 2, 1000, inclusive),
                expected(&markets),
                "{inclusive}"
            );
        }
    }

    #[test]
    fn rows_sharing_a_millisecond_are_neither_dropped_nor_repeated_and_the_walk_ends() {
        // Five rows at one time, the page one row: a cursor of a time alone repeats the
        // boundary row for ever (an inclusive `end`) or drops its neighbours (an exclusive one).
        let markets = [
            ("A", vec![(1, 100), (2, 100), (3, 100), (4, 90)]),
            ("B", vec![(5, 100), (6, 100)]),
        ];
        for limit in [1, 2, 3] {
            for inclusive in [true, false] {
                assert_eq!(
                    walk(&markets, limit, 1000, inclusive),
                    expected(&markets),
                    "limit {limit}, inclusive {inclusive}"
                );
            }
        }
    }

    #[test]
    fn a_page_of_repeats_is_read_again_larger_and_then_moved_past() {
        // More rows at one millisecond than the page size: the page of two rows is all repeats
        // until the size is raised.
        let same: Rows = (0..5).map(|n| (n, 100)).collect();
        let markets = [("A", same)];
        assert_eq!(walk(&markets, 2, 1000, true), expected(&markets));
        // More than the largest page: the walk still ends (it used to ask for the same rows for
        // ever), and what it showed before is not repeated.
        let many: Rows = (0..8)
            .map(|n| (n, 100))
            .chain([(98, 120), (99, 50)])
            .collect();
        let shown = walk(&[("A", many)], 2, 3, true);
        assert_eq!(
            shown,
            ["A:98"],
            "the rows above the crowded millisecond, once"
        );
    }

    #[test]
    fn a_market_that_has_nothing_is_a_page_that_ends() {
        let markets: [(&str, Rows); 1] = [("A", vec![])];
        assert!(walk(&markets, 5, 1000, true).is_empty());
        let (rows, next) = page::<String>(None, 5, 1000, |_, _| Ok(Vec::new())).unwrap();
        assert!(rows.is_empty() && next.is_none());
    }

    #[test]
    fn a_cursor_names_its_time_and_the_rows_shown_at_it_and_nothing_else_is_one() {
        let frontier = Frontier {
            ts: 1_706_100_650_751,
            seen: ["BTC-EUR:a-1".to_owned(), "ETH-EUR:b-2".to_owned()].into(),
        };
        assert_eq!(Frontier::parse(&frontier.cursor()), Some(frontier));
        assert_eq!(
            Frontier::parse("t:5"),
            Some(Frontier {
                ts: 5,
                seen: BTreeSet::new()
            }),
            "the older cursor of a time alone still reads"
        );
        for bad in ["", "1", "t:", "t:x", "h:1", "t:x:a"] {
            assert_eq!(Frontier::parse(bad), None, "{bad:?}");
        }
    }
}
