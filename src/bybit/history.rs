//! Order history as one list, read from several of Bybit's.
//!
//! A unified account's order history leaves out `Cancelled`, `Rejected` and `Deactivated` orders
//! unless the request names the status, so a complete history is up to four requests (the plain
//! one, which keeps `Filled` and `PartiallyFilledCanceled`, and one for each of those three). Each
//! has its own cursor. This module merges their pages into one list, newest first, and keeps the
//! state of all of them in one cursor that [`Cursor::encode`] writes and [`Cursor::decode`] reads.
//!
//! The merge is stateless between calls: the cursor names, for every list, the cursor of the page
//! it is on, and the position of the last order handed out. The next call reads those pages again
//! and drops what was already handed out. Nothing is emitted that an unread page of another list
//! could still precede, so the order is exact (see [`merge`]).

use serde::{Deserialize, Serialize};

use super::wire::{OrderDto, parse_ms};
use crate::error::{BrokerError, Result};

/// Where one list stands: the cursor of the page it is on (`None` for the first), or finished.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Position {
    pub at: Option<String>,
    pub done: bool,
}

/// The last order handed out: its creation time and number, the order's key.
pub(super) type Mark = (i64, String);

/// Everything a later call needs to go on.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Cursor {
    pub mark: Option<Mark>,
    pub lists: Vec<Position>,
}

impl Cursor {
    pub fn start(lists: usize) -> Self {
        Self {
            mark: None,
            lists: vec![Position::default(); lists],
        }
    }

    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// A cursor this module wrote for `lists` lists. Anything else is the caller's mistake (a
    /// cursor from another request), said so.
    pub fn decode(text: &str, lists: usize) -> Result<Self> {
        serde_json::from_str::<Self>(text)
            .ok()
            .filter(|cursor| cursor.lists.len() == lists)
            .ok_or_else(|| {
                BrokerError::invalid("That page marker does not belong to this list of orders.")
            })
    }

    pub fn is_done(&self) -> bool {
        self.lists.iter().all(|list| list.done)
    }
}

/// An order's place in the merged list: newest first, the larger number first among equals.
pub(super) fn key_of(dto: &OrderDto) -> Mark {
    (parse_ms(&dto.created_time), dto.order_id.clone())
}

/// Whether the order at `key` was handed out before `mark`'s call (it sorts at or before it).
pub(super) fn handed_out(key: &Mark, mark: Option<&Mark>) -> bool {
    mark.is_some_and(|mark| key.0 > mark.0 || (key.0 == mark.0 && key.1 >= mark.1))
}

/// The page one list is on, its already handed out rows removed.
#[derive(Clone, Debug, Default)]
pub(super) struct Fetched {
    /// The cursor of the page read (it may be later than the one the cursor named: empty pages are
    /// stepped over).
    pub at: Option<String>,
    pub rows: Vec<OrderDto>,
    /// Where the page after this one starts; `None` for the last page.
    pub next: Option<String>,
}

/// What a merge hands out and where each list goes next.
#[derive(Debug, Default)]
pub(super) struct Merged {
    pub rows: Vec<OrderDto>,
    pub cursor: Cursor,
}

/// Up to `limit` of the newest orders among `pages`, `None` standing for a finished list.
///
/// An order is held back while a list that has more pages could still hold something newer than
/// it: that list's page ends at its oldest row, and only rows newer than that are certain to come
/// before everything unread. (Rows at exactly that time are held back too, since the next page may
/// start with the same millisecond; they go out only when nothing newer is left, which keeps the
/// merge moving.)
pub(super) fn merge(before: &Cursor, pages: Vec<Option<Fetched>>, limit: usize) -> Merged {
    let floor = pages
        .iter()
        .flatten()
        .filter(|page| page.next.is_some())
        .filter_map(|page| page.rows.iter().map(|dto| key_of(dto).0).min())
        .max();
    let mut candidates: Vec<(Mark, usize, &OrderDto)> = pages
        .iter()
        .enumerate()
        .filter_map(|(index, page)| page.as_ref().map(|page| (index, page)))
        .flat_map(|(index, page)| page.rows.iter().map(move |dto| (key_of(dto), index, dto)))
        .collect();
    if let Some(floor) = floor {
        let newer = candidates.iter().filter(|(key, ..)| key.0 > floor).count();
        candidates.retain(|(key, ..)| {
            if newer > 0 {
                key.0 > floor
            } else {
                key.0 >= floor
            }
        });
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.truncate(limit);
    let mark = candidates
        .last()
        .map(|(key, ..)| key.clone())
        .or_else(|| before.mark.clone());
    let mut taken = vec![0usize; pages.len()];
    for (_, index, _) in &candidates {
        taken[*index] += 1;
    }
    let lists = pages
        .iter()
        .zip(&before.lists)
        .zip(&taken)
        .map(|((page, was), taken)| match page {
            None => was.clone(),
            // Everything the page had is out: on to the next one (or finished).
            Some(page) if *taken == page.rows.len() => Position {
                at: page.next.clone(),
                done: page.next.is_none(),
            },
            Some(page) => Position {
                at: page.at.clone(),
                done: false,
            },
        })
        .collect();
    Merged {
        rows: candidates
            .into_iter()
            .map(|(_, _, dto)| dto.clone())
            .collect(),
        cursor: Cursor { mark, lists },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: u32, time: i64) -> OrderDto {
        OrderDto {
            order_id: format!("{id:04}"),
            created_time: time.to_string(),
            ..OrderDto::default()
        }
    }

    fn page(at: Option<&str>, rows: Vec<OrderDto>, next: Option<&str>) -> Option<Fetched> {
        Some(Fetched {
            at: at.map(str::to_owned),
            rows,
            next: next.map(str::to_owned),
        })
    }

    fn ids(rows: &[OrderDto]) -> Vec<&str> {
        rows.iter().map(|dto| dto.order_id.as_str()).collect()
    }

    #[test]
    fn rows_of_several_lists_come_out_newest_first() {
        let merged = merge(
            &Cursor::start(2),
            vec![
                page(None, vec![row(1, 100), row(2, 60)], None),
                page(None, vec![row(3, 90), row(4, 80)], None),
            ],
            10,
        );
        assert_eq!(ids(&merged.rows), ["0001", "0003", "0004", "0002"]);
        assert!(merged.cursor.is_done());
    }

    #[test]
    fn nothing_goes_out_before_a_list_with_more_pages_could_hold_something_newer() {
        // List B's first page ends at 80 and it has more: its next page may hold a 70, which must
        // go out before A's 50.
        let merged = merge(
            &Cursor::start(2),
            vec![
                page(None, vec![row(1, 100), row(2, 50)], None),
                page(None, vec![row(3, 90), row(4, 80)], Some("b2")),
            ],
            10,
        );
        assert_eq!(ids(&merged.rows), ["0001", "0003"]);
        assert!(!merged.cursor.is_done());
        assert_eq!(merged.cursor.mark, Some((90, "0003".to_owned())));
        // The 80 is held back too (the page after B's may start at 80 as well), so both lists stay
        // on their page.
        assert!(
            merged
                .cursor
                .lists
                .iter()
                .all(|list| list.at.is_none() && !list.done)
        );

        // The next call finds nothing newer than 80, which goes out and moves B on to its next page.
        let again = merge(
            &merged.cursor,
            vec![
                page(None, vec![row(2, 50)], None),
                page(None, vec![row(4, 80)], Some("b2")),
            ],
            10,
        );
        assert_eq!(ids(&again.rows), ["0004"]);
        assert_eq!(again.cursor.lists[1].at.as_deref(), Some("b2"));
        assert_eq!(again.cursor.lists[0].at, None);
    }

    #[test]
    fn the_limit_cuts_the_merged_list_and_the_lists_stay_where_their_rows_are_left() {
        let merged = merge(
            &Cursor::start(2),
            vec![
                page(None, vec![row(1, 100), row(2, 60)], None),
                page(None, vec![row(3, 90), row(4, 80)], None),
            ],
            2,
        );
        assert_eq!(ids(&merged.rows), ["0001", "0003"]);
        assert!(!merged.cursor.is_done());
        // Both lists have rows left, so both stay on their page.
        assert!(merged.cursor.lists.iter().all(|list| !list.done));
    }

    #[test]
    fn rows_all_of_one_millisecond_still_move_a_list_with_more_pages() {
        let merged = merge(
            &Cursor::start(1),
            vec![page(None, vec![row(1, 50), row(2, 50)], Some("next"))],
            10,
        );
        assert_eq!(ids(&merged.rows), ["0002", "0001"]);
        assert_eq!(merged.cursor.lists[0].at.as_deref(), Some("next"));
    }

    #[test]
    fn what_was_handed_out_is_recognised_by_its_key() {
        let mark = Some((90, "0003".to_owned()));
        assert!(handed_out(&(100, "0001".to_owned()), mark.as_ref()));
        assert!(handed_out(&(90, "0003".to_owned()), mark.as_ref()));
        assert!(!handed_out(&(90, "0002".to_owned()), mark.as_ref()));
        assert!(!handed_out(&(80, "0004".to_owned()), mark.as_ref()));
        assert!(!handed_out(&(80, "0004".to_owned()), None));
    }

    #[test]
    fn a_cursor_survives_its_text_and_one_of_another_shape_is_refused() {
        let cursor = Cursor {
            mark: Some((5, "7".to_owned())),
            lists: vec![
                Position {
                    at: Some("a%3Db&c".to_owned()),
                    done: false,
                },
                Position {
                    at: None,
                    done: true,
                },
            ],
        };
        assert_eq!(Cursor::decode(&cursor.encode(), 2).unwrap(), cursor);
        assert!(Cursor::decode(&cursor.encode(), 3).is_err());
        assert!(Cursor::decode("page:1", 2).is_err());
    }
}
