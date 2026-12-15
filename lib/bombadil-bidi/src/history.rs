//! BiDi has no command for reading the session history, and the page only
//! sees the entries of its own origin. This model fills in the rest from
//! what we observe: the history's length, the keys of the entries the page
//! can see, the URLs of navigation events and our own traversals.

use bombadil_browser::browser::state::{NavigationEntry, NavigationHistory};
use serde::Deserialize;
use url::Url;

const BLANK: &str = "about:blank";

/// Browsers keep at most this many entries, dropping the oldest.
const LENGTH_MAX: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PageEntry {
    pub key: String,
    pub url: String,
}

/// The session history as the current document sees it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PageHistory {
    /// `history.length`, which counts entries of all origins.
    pub length: usize,
    /// `navigation.entries()`: the entries around the current one that share
    /// its origin.
    pub entries: Vec<PageEntry>,
    /// The current entry's position in `entries`, when there is one.
    pub index: Option<usize>,
    pub url: String,
    pub title: String,
    /// How the document was reached: `navigate`, `reload` or
    /// `back_forward`.
    pub navigation_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    url: String,
    title: String,
    key: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct HistoryModel {
    entries: Vec<Entry>,
    observed_length: usize,
    index: usize,
    /// A traversal of ours that the next update should account for.
    traversal_pending: i32,
    /// Where navigations since the last update went.
    urls_pending: Vec<String>,
}

impl HistoryModel {
    /// A navigation event was seen.
    pub fn navigated(&mut self, url: String) {
        self.urls_pending.push(url);
    }

    /// We asked the browser to traverse the history.
    pub fn traversing(&mut self, delta: i32) {
        self.traversal_pending = delta;
    }

    /// The history as of the last update, which is what the page shows unless
    /// something happened since that we have not been told about. `None`
    /// before the first update, and while a navigation or traversal is
    /// pending.
    pub(crate) fn expected(&self) -> Option<NavigationHistory> {
        if self.entries.is_empty()
            || !self.urls_pending.is_empty()
            || self.traversal_pending != 0
        {
            return None;
        }
        Some(self.navigation_history())
    }

    pub fn traversal_failed(&mut self) {
        self.traversal_pending = 0;
    }

    #[hotpath::measure]
    pub fn update(&mut self, page: &PageHistory) -> NavigationHistory {
        let index = page.index.filter(|&i| i < page.entries.len());
        let length = page.length.clamp(1, LENGTH_MAX);
        let key = index.map(|index| page.entries[index].key.as_str());
        let current = Entry {
            url: page.url.clone(),
            title: page.title.clone(),
            key: key.map(str::to_string),
        };
        let delta = std::mem::take(&mut self.traversal_pending);
        let length_before =
            std::mem::replace(&mut self.observed_length, length);
        // Any entry the page sees whose key we know tells us exactly where
        // the current entry is.
        let anchored = index.and_then(|index_in_page| {
            page.entries.iter().enumerate().find_map(|(offset, entry)| {
                let position = self.entries.iter().position(|known| {
                    known.key.as_deref() == Some(entry.key.as_str())
                })?;
                (position + index_in_page).checked_sub(offset)
            })
        });
        let unseen = || {
            (0..self.entries.len())
                .filter(|&position| {
                    let entry = &self.entries[position];
                    entry.key.is_none() && entry.url == current.url
                })
                .min_by_key(|position| position.abs_diff(self.index))
        };
        let pushed = length.saturating_sub(self.index + 1);
        let moved = self
            .entries
            .get(self.index)
            .is_some_and(|entry| entry.url != current.url);

        if let Some(position) = anchored {
            // The overlay below fills in the entries we skipped over.
            while self.entries.len() <= position {
                self.entries.push(Entry {
                    key: None,
                    ..current.clone()
                });
            }
            self.index = position;
        } else if self.entries.is_empty() {
            // The tab can have entries from before we looked, like the blank
            // page it opened with.
            let after = index.map_or(0, |index| page.entries.len() - 1 - index);
            self.index = length.saturating_sub(after + 1);
            self.entries.resize(
                self.index,
                Entry {
                    url: BLANK.to_string(),
                    title: String::new(),
                    key: None,
                },
            );
            self.entries.push(current.clone());
        } else if delta != 0 {
            let last = self.entries.len() as i64 - 1;
            self.index =
                (self.index as i64 + delta as i64).clamp(0, last) as usize;
        } else if length == length_before
            && page.navigation_type == "back_forward"
            && self.urls_pending.is_empty()
        {
            // The page went to an entry whose key we never saw.
            if let Some(unseen) = unseen() {
                self.index = unseen;
            }
        } else if pushed > 0
            && (length != length_before
                || (page.navigation_type == "navigate"
                    && (moved || key.is_some())
                    && !self.urls_pending.is_empty()))
        {
            // Entries were pushed. The last one is the current entry, any
            // before it were skipped over since the last update.
            self.entries.truncate(self.index + 1);
            let needed = pushed - 1;
            let intermediate = match self.urls_pending.last() {
                Some(last) if last == &current.url => {
                    &self.urls_pending[..self.urls_pending.len() - 1]
                }
                _ => &self.urls_pending[..],
            };
            let take = intermediate.len().min(needed);
            for _ in 0..(needed - take) {
                self.entries.push(Entry {
                    url: BLANK.to_string(),
                    title: String::new(),
                    key: None,
                });
            }
            for url in &intermediate[intermediate.len() - take..] {
                self.entries.push(Entry {
                    url: url.clone(),
                    title: String::new(),
                    key: None,
                });
            }
            self.entries.push(current.clone());
            self.index = self.entries.len() - 1;
        } else if page.navigation_type == "navigate"
            && length == LENGTH_MAX
            && self.index + 1 == LENGTH_MAX
            && moved
        {
            // A push to a full history drops the oldest entry.
            self.entries.remove(0);
            self.entries.push(current.clone());
        }
        // Otherwise the current entry was replaced or reloaded.
        self.entries[self.index] = current;
        self.urls_pending.clear();

        // When the browser drops oldest entries at `LENGTH_MAX`, shift our
        // entries left before applying the page's same-origin window.
        let after = index.map_or(0, |i| page.entries.len() - 1 - i);
        let end = self.index + after + 1;
        if end > length {
            let evicted = (end - length).min(self.index);
            self.entries.drain(..evicted);
            self.index -= evicted;
        }

        // The page knows its origin's neighbouring entries exactly.
        if let Some(index_in_page) = index {
            for (offset, entry) in page.entries.iter().enumerate() {
                let Some(position) =
                    (self.index + offset).checked_sub(index_in_page)
                else {
                    continue;
                };
                if position == self.index {
                    continue;
                }
                if position == self.entries.len() {
                    self.entries.push(Entry {
                        url: if entry.url.is_empty() {
                            BLANK.to_string()
                        } else {
                            entry.url.clone()
                        },
                        title: String::new(),
                        key: Some(entry.key.clone()),
                    });
                } else if let Some(known) = self.entries.get_mut(position) {
                    if !entry.url.is_empty() {
                        known.url.clone_from(&entry.url);
                    }
                    known.key = Some(entry.key.clone());
                }
            }
        }
        self.entries.truncate(length.max(self.index + 1));
        let evicted = (self.index + 1).saturating_sub(LENGTH_MAX);
        self.entries.drain(..evicted);
        self.index -= evicted;
        self.entries.truncate(LENGTH_MAX);

        self.navigation_history()
    }

    fn navigation_history(&self) -> NavigationHistory {
        let mut entries =
            self.entries.iter().enumerate().filter_map(|(id, entry)| {
                Some((
                    id,
                    NavigationEntry {
                        id: id as u32,
                        title: entry.title.clone(),
                        url: Url::parse(&entry.url).ok()?,
                    },
                ))
            });
        let is_real = |entry: &NavigationEntry| entry.url.as_str() != BLANK;
        let mut back = Vec::new();
        let mut current = None;
        let mut forward = Vec::new();
        for (id, entry) in entries.by_ref() {
            if id == self.index {
                current = Some(entry);
            } else if !is_real(&entry) {
                continue;
            } else if id < self.index {
                back.push(entry);
            } else {
                forward.push(entry);
            }
        }
        NavigationHistory {
            back,
            // A URL we cannot parse can only be the page's own, which the
            // caller has already parsed.
            current: current.unwrap_or_else(|| NavigationEntry {
                id: self.index as u32,
                title: String::new(),
                url: Url::parse("about:blank").expect("valid URL"),
            }),
            forward,
        }
    }
}

#[cfg(test)]
mod tests {
    use hegel::TestCase;
    use hegel::generators::{booleans, integers};

    use super::*;

    /// A browser's session history, as far as this model is concerned.
    #[derive(Default)]
    struct Browser {
        entries: Vec<(String, String)>,
        index: usize,
        keys: u32,
        navigation_type: &'static str,
    }

    impl Browser {
        fn origin(url: &str) -> &str {
            url.rfind('/').map_or(url, |end| &url[..end])
        }

        fn key(&mut self) -> String {
            self.keys += 1;
            format!("key-{}", self.keys)
        }

        fn push(&mut self, url: String) {
            self.entries.truncate(self.index + 1);
            let key = self.key();
            self.entries.push((url, key));
            self.index = self.entries.len() - 1;
            self.navigation_type = "navigate";
        }

        fn page(&self) -> PageHistory {
            let (url, _) = &self.entries[self.index];
            let same_origin = |(other, _): &&(String, String)| {
                Self::origin(other) == Self::origin(url)
            };
            let before = self.entries[..self.index]
                .iter()
                .rev()
                .take_while(same_origin)
                .count();
            let after = self.entries[self.index + 1..]
                .iter()
                .take_while(same_origin)
                .count();
            PageHistory {
                length: self.entries.len(),
                entries: self.entries[self.index - before..=self.index + after]
                    .iter()
                    .map(|(url, key)| PageEntry {
                        key: key.clone(),
                        url: url.clone(),
                    })
                    .collect(),
                index: Some(before),
                url: url.clone(),
                title: String::new(),
                navigation_type: self.navigation_type.to_string(),
            }
        }

        fn urls(&self) -> (Vec<&str>, &str, Vec<&str>) {
            fn urls(entries: &[(String, String)]) -> Vec<&str> {
                entries
                    .iter()
                    .map(|(url, _)| url.as_str())
                    .filter(|url| *url != BLANK)
                    .collect()
            }
            (
                urls(&self.entries[..self.index]),
                &self.entries[self.index].0,
                urls(&self.entries[self.index + 1..]),
            )
        }
    }

    #[hegel::composite]
    fn urls(tc: &TestCase) -> String {
        format!(
            "https://site-{}.test/{}",
            tc.draw(integers::<u8>().max_value(2)),
            tc.draw(integers::<u8>().max_value(3)),
        )
    }

    #[hegel::test]
    fn follows_the_browser_history(tc: TestCase) {
        let mut browser = Browser::default();
        let mut model = HistoryModel::default();
        // The tab opens with blank pages that the model never sees.
        for _ in 0..tc.draw(integers::<u8>().max_value(2)) {
            browser.push(BLANK.to_string());
        }
        browser.push(tc.draw(urls()));
        model.update(&browser.page());

        for _ in 0..tc.draw(integers::<usize>().max_value(40)) {
            match tc.draw(integers::<u8>().max_value(3)) {
                // Several navigations can happen between two captures.
                0 => {
                    for _ in
                        0..tc.draw(integers::<u8>().min_value(1).max_value(3))
                    {
                        let url = tc.draw(urls());
                        model.navigated(url.clone());
                        browser.push(url);
                    }
                }
                // A replacement that changes origin looks like a push from
                // the second to last entry, so only the path changes here.
                1 => {
                    let current = &mut browser.entries[browser.index].0;
                    let path = tc.draw(integers::<u8>().max_value(3));
                    *current = format!("{}/{path}", Browser::origin(current));
                    model.navigated(current.clone());
                    browser.navigation_type = "navigate";
                }
                kind => {
                    let back = tc.draw(booleans());
                    if back && browser.index > 0 {
                        browser.index -= 1;
                    } else if !back && browser.index + 1 < browser.entries.len()
                    {
                        browser.index += 1;
                    } else {
                        continue;
                    }
                    browser.navigation_type = "back_forward";
                    // Either we traversed, or the page did.
                    if kind == 2 {
                        model.traversing(if back { -1 } else { 1 });
                    }
                }
            }

            let history = model.update(&browser.page());
            let urls = |entries: &[NavigationEntry]| -> Vec<String> {
                entries.iter().map(|entry| entry.url.to_string()).collect()
            };
            let (back, current, forward) = browser.urls();
            assert_eq!(urls(&history.back), back);
            assert_eq!(history.current.url.as_str(), current);
            assert_eq!(urls(&history.forward), forward);
            // Captures trust the expected history when nothing happened in
            // between, so it must be what the page would show us.
            let expected = model.expected().expect("nothing is pending");
            assert_eq!(expected, history);
            assert_eq!(model.update(&browser.page()), expected);
        }
    }

    #[hegel::test]
    fn follows_unannounced_pushes_and_evictions(tc: TestCase) {
        let mut browser = Browser::default();
        let mut model = HistoryModel::default();
        let keys = tc.draw(booleans());
        let cross_origin = tc.draw(booleans());
        for step in 0..tc.draw(integers::<usize>().min_value(55).max_value(65))
        {
            let site = if cross_origin { step % 2 } else { 0 };
            browser.push(format!("https://site-{site}.test/{step}"));
            if browser.entries.len() > 50 {
                browser.entries.remove(0);
                browser.index -= 1;
            }
            let mut page = browser.page();
            if !keys {
                page.index = Some(page.entries.len());
            }
            let history = model.update(&page);
            assert_eq!(
                history
                    .back
                    .iter()
                    .map(|entry| entry.url.as_str())
                    .collect::<Vec<_>>(),
                browser.urls().0
            );
            assert_eq!(history.current.url.as_str(), page.url);
            assert!(history.forward.is_empty());
            page.navigation_type = "reload".into();
            assert_eq!(model.update(&page), history);
        }
    }

    #[test]
    fn length_max_eviction_preserves_forward_entries() {
        let mut browser = Browser::default();
        let mut model = HistoryModel::default();
        for step in 0..LENGTH_MAX {
            let url = format!("https://site-0.test/{step}");
            model.navigated(url.clone());
            browser.push(url);
            model.update(&browser.page());
        }
        // Push one more at LENGTH_MAX (evicting 0), then go back to 49 before
        // the next capture.
        browser.push(format!("https://site-0.test/{LENGTH_MAX}"));
        browser.entries.remove(0);
        browser.index -= 1;
        browser.index -= 1;
        browser.navigation_type = "back_forward";

        let history = model.update(&browser.page());
        let (back, current, forward) = browser.urls();
        assert_eq!(model.entries.len(), LENGTH_MAX);
        assert_eq!(
            history
                .back
                .iter()
                .map(|e| e.url.as_str())
                .collect::<Vec<_>>(),
            back
        );
        assert_eq!(history.current.url.as_str(), current);
        assert_eq!(
            history
                .forward
                .iter()
                .map(|e| e.url.as_str())
                .collect::<Vec<_>>(),
            forward
        );
    }

    #[test]
    fn leaves_out_blank_entries() {
        let mut model = HistoryModel::default();
        let page = |url: &str, length| PageHistory {
            length,
            entries: vec![],
            index: None,
            url: url.to_string(),
            title: String::new(),
            navigation_type: "navigate".to_string(),
        };
        model.update(&page("about:blank", 1));
        model.navigated("https://site.test/".to_string());
        let history = model.update(&page("https://site.test/", 2));
        assert!(history.back.is_empty());
        assert_eq!(history.current.url.as_str(), "https://site.test/");
        let next = page("https://other.test/", 5);
        let history = model.update(&next);
        assert_eq!(history.back.len(), 1);
        assert_eq!(model.update(&next), history);
    }

    #[test]
    fn expects_nothing_while_changes_are_pending() {
        let mut model = HistoryModel::default();
        assert!(model.expected().is_none());

        let page = PageHistory {
            length: 1,
            entries: vec![],
            index: None,
            url: "https://site.test/".to_string(),
            title: "Home".to_string(),
            navigation_type: "navigate".to_string(),
        };
        model.update(&page);
        assert!(model.expected().is_some());

        model.navigated("https://site.test/next".to_string());
        assert!(model.expected().is_none());
        model.update(&page);
        assert!(model.expected().is_some());

        model.traversing(-1);
        assert!(model.expected().is_none());
        model.traversal_failed();
        assert!(model.expected().is_some());
    }
}
