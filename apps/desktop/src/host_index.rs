//! What the Hosts page and the palette keep per store revision, so neither walks, clones or sorts the whole
//! inventory per frame (10,000 saved sessions is the design size):
//!
//! - [`HomeOrder`]: the Hosts page's rows as indices, in page order (folder, then name without case), for one
//!   filter. Sorted once per store change, filtered once per filter change; a frame only reads the indices.
//! - [`PaletteHosts`]: each host's lower-cased palette texts, built once per store change, and the scored hosts
//!   of the last query, so one keystroke scores the hosts once and arrow keys and frames read the stored result.
//!
//! Hosts are numbered saved sessions first (store order), then the `~/.ssh/config` imports.
//!
//! Pure data: no GPUI, so the 10k-session benchmark (`benchmarks/host-index`) compiles this file as is.

use myxterm_sessions::{Entry, search_text_matches};

/// (store revision, imported generation): equal keys mean the same hosts.
pub type HostsKey = (u64, u64);

/// A row of the Hosts page: an index into the saved sessions or into the imports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HomeRow {
    Saved(u32),
    Imported(u32),
}

/// The Hosts page's rows for one filter (see the module text).
#[derive(Default)]
pub struct HomeOrder {
    key: Option<HostsKey>,
    /// Every saved session in page order: folder path, then lower-cased name; equal ones keep store order.
    sorted: Vec<u32>,
    /// `Entry::search_text` per saved session (store order) and per import.
    saved_text: Vec<String>,
    imported_text: Vec<String>,
    /// The filter (trimmed) the two lists below are for.
    filter: Option<String>,
    saved: Vec<u32>,
    imported: Vec<u32>,
}

impl HomeOrder {
    /// Brings the rows up to date; does nothing when neither the hosts (`key`) nor the filter changed.
    pub fn refresh(&mut self, key: HostsKey, filter: &str, saved: &[Entry], imported: &[Entry]) {
        let filter = filter.trim();
        let rebuilt = self.key != Some(key);
        if rebuilt {
            let lower: Vec<String> = saved.iter().map(|e| e.name.to_lowercase()).collect();
            self.sorted = (0..saved.len() as u32).collect();
            // Stable, like the sort it replaces: equal (folder, name) keep store order.
            self.sorted.sort_by(|&a, &b| {
                let (a, b) = (a as usize, b as usize);
                saved[a]
                    .folder
                    .cmp(&saved[b].folder)
                    .then_with(|| lower[a].cmp(&lower[b]))
            });
            self.saved_text = saved.iter().map(Entry::search_text).collect();
            self.imported_text = imported.iter().map(Entry::search_text).collect();
            self.key = Some(key);
        }
        if rebuilt || self.filter.as_deref() != Some(filter) {
            let q = filter.to_lowercase();
            self.saved.clear();
            self.imported.clear();
            if q.is_empty() {
                self.saved.extend_from_slice(&self.sorted);
                self.imported.extend(0..imported.len() as u32);
            } else {
                let text = &self.saved_text;
                self.saved.extend(
                    self.sorted
                        .iter()
                        .filter(|&&i| search_text_matches(&text[i as usize], &q)),
                );
                self.imported.extend(
                    (0..imported.len() as u32)
                        .filter(|&i| search_text_matches(&self.imported_text[i as usize], &q)),
                );
            }
            self.filter = Some(filter.to_string());
        }
    }

    /// Saved sessions that match, in page order (indices into the store's entries).
    pub fn saved(&self) -> &[u32] {
        &self.saved
    }

    /// Imports that match, in their own order (indices into the imports).
    pub fn imported(&self) -> &[u32] {
        &self.imported
    }

    /// Rows of the flat list: the saved sessions, then the imports.
    pub fn len(&self) -> usize {
        self.saved.len() + self.imported.len()
    }

    /// Row `i` of the flat list.
    pub fn row(&self, i: usize) -> Option<HomeRow> {
        match self.saved.get(i) {
            Some(&s) => Some(HomeRow::Saved(s)),
            None => self
                .imported
                .get(i - self.saved.len())
                .map(|&m| HomeRow::Imported(m)),
        }
    }
}

/// Fuzzy score of the lower-cased `words` against the lower-cased `hay` (`hay_chars` = its length in chars):
/// higher is better, `None` when some word does not match. Each word must appear as an ordered subsequence;
/// contiguous runs and word starts score higher. Allocates nothing.
pub fn score_lowered<'a>(
    words: impl IntoIterator<Item = &'a str>,
    hay: &str,
    hay_chars: usize,
) -> Option<i32> {
    let mut total = 0;
    for word in words {
        let mut score = 0;
        let mut rest = hay.chars();
        // `next` is the index of the char `rest` yields next; `before` is the char in front of it.
        let mut next = 0usize;
        let mut before: Option<char> = None;
        let mut prev: Option<usize> = None;
        for qc in word.chars() {
            let (i, in_front) = loop {
                let ch = rest.next()?;
                let at = (next, before);
                next += 1;
                before = Some(ch);
                if ch == qc {
                    break at;
                }
            };
            score += 1;
            if i > 0 && prev == Some(i - 1) {
                score += 3; // contiguous
            }
            if in_front.is_none_or(|c| !c.is_alphanumeric()) {
                score += 5; // start of a word
            }
            prev = Some(i);
        }
        total += score;
    }
    Some(total - (hay_chars as i32 / 8))
}

/// The hosts a palette query matched: the best ones and how many matched in all.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostHits {
    /// (score, host number), best first; equal scores keep host order. At most the limit asked for.
    pub top: Vec<(i32, u32)>,
    pub matched: usize,
}

/// Lower-cased palette texts of every host and the hits of the last query (see the module text).
#[derive(Default)]
pub struct PaletteHosts {
    key: Option<HostsKey>,
    /// All texts, back to back: three per host (name, label, "folders environment").
    text: String,
    /// Per text: where it ends in `text`, and its length in chars.
    ends: Vec<u32>,
    chars: Vec<u32>,
    last: Option<(String, usize, HostHits)>,
}

/// Score bonus per text, in the order they are stored: a name outranks a label, a label the folder and environment.
const BONUS: [i32; 3] = [2, 0, -3];

impl PaletteHosts {
    /// The texts of `hosts` (saved sessions, then imports).
    fn fill<'a>(&mut self, hosts: impl IntoIterator<Item = &'a Entry>) {
        self.text.clear();
        self.ends.clear();
        self.chars.clear();
        self.last = None;
        let push = |this: &mut Self, s: &str| {
            let low = s.to_lowercase();
            this.text.push_str(&low);
            this.ends.push(this.text.len() as u32);
            this.chars.push(low.chars().count() as u32);
        };
        for e in hosts {
            push(self, &e.name);
            push(self, &e.label());
            push(
                self,
                &format!(
                    "{} {}",
                    e.folder.join(" "),
                    e.environment.as_deref().unwrap_or("")
                ),
            );
        }
    }

    /// Rebuilds the texts if the hosts changed (`key`); otherwise does nothing and keeps the last query's hits.
    pub fn refresh<'a>(&mut self, key: HostsKey, hosts: impl IntoIterator<Item = &'a Entry>) {
        if self.key != Some(key) {
            self.fill(hosts);
            self.key = Some(key);
        }
    }

    /// The best `limit` hosts for `query` and the number that matched. Scored once per query: asking again with
    /// the same query returns the stored hits.
    pub fn hits(&mut self, query: &str, limit: usize) -> &HostHits {
        let stored = matches!(&self.last, Some((q, l, _)) if q == query && *l == limit);
        if !stored {
            let hits = self.score(query, limit);
            self.last = Some((query.to_string(), limit, hits));
        }
        &self.last.as_ref().expect("just stored").2
    }

    fn score(&self, query: &str, limit: usize) -> HostHits {
        let lowered = query.to_lowercase();
        let words: Vec<&str> = lowered.split_whitespace().collect();
        let mut hits = HostHits::default();
        let mut start = 0usize;
        for (host, (ends, chars)) in self.ends.chunks(3).zip(self.chars.chunks(3)).enumerate() {
            let mut best: Option<i32> = None;
            for k in 0..3 {
                let end = ends[k] as usize;
                let hay = &self.text[start..end];
                start = end;
                if let Some(s) = score_lowered(words.iter().copied(), hay, chars[k] as usize) {
                    best = best.max(Some(s + BONUS[k]));
                }
            }
            let Some(score) = best else { continue };
            hits.matched += 1;
            // Keep the best `limit`, best first; a later host goes after earlier ones with the same score.
            if hits.top.len() == limit && hits.top.last().is_none_or(|l| l.0 >= score) {
                continue;
            }
            let at = hits.top.partition_point(|t| t.0 >= score);
            hits.top.insert(at, (score, host as u32));
            hits.top.truncate(limit);
        }
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_index_reference as old;

    /// A small deterministic generator (no dependency, same data on every run).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as usize
        }
        fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
            xs[self.next() % xs.len()]
        }
    }

    /// Hosts with what makes ordering and matching interesting: equal names in different case, names that differ
    /// only by case, non-ASCII letters (including ones whose lower case is longer or depends on position), nested,
    /// missing and oddly named folders, favourites, ports, users and environments. Documentation addresses only.
    fn inventory(n: usize, seed: u64, prefix: &str) -> Vec<Entry> {
        let mut r = Rng(seed);
        let names = [
            "sw",
            "SW",
            "Sw",
            "fw",
            "FW-core",
            "rt",
            "srv",
            "Srv",
            "db",
            "DB",
            "Ärger",
            "ärger",
            "İstanbul",
            "ΟΔΟΣ",
            "οδος",
            "straße",
            "STRASSE",
            "edge gw",
            "api_gw",
            "k8s.node",
            "",
        ];
        let sites = [
            "Site-01",
            "site-01",
            "Site-02",
            "DC West",
            "收藏",
            "其他主机",
            "Ünït",
        ];
        let roles = ["Firewalls", "Switches", "routers", "Servers"];
        let envs = ["prod", "PROD", "staging", "lab", "dev", ""];
        (0..n)
            .map(|i| {
                let name = format!("{}-{}", r.pick(&names), r.next() % 40);
                let host = format!(
                    "{}.{}",
                    r.pick(&["192.0.2", "198.51.100", "203.0.113"]),
                    r.next() % 250 + 1
                );
                let user = [None, Some("ops"), Some("Admin")][r.next() % 3];
                let port = [None, Some(22), Some(2222)][r.next() % 3];
                let mut e = myxterm_sessions::entry(&name, &host, user, port);
                e.id = format!("{prefix}-{i}");
                e.folder = match r.next() % 4 {
                    0 => Vec::new(),
                    1 => vec![r.pick(&sites).to_string()],
                    2 => vec![r.pick(&sites).to_string(), r.pick(&roles).to_string()],
                    _ => vec![
                        r.pick(&sites).to_string(),
                        r.pick(&roles).to_string(),
                        format!("Rack {}", r.next() % 5),
                    ],
                };
                e.environment = match r.pick(&envs) {
                    "" => None,
                    env => Some(env.to_string()),
                };
                e.favorite = r.next().is_multiple_of(17);
                e
            })
            .collect()
    }

    const FILTERS: [&str; 16] = [
        "",
        "  ",
        "sw",
        "SW-1",
        " fw  site-01 ",
        "prod",
        "192.0.2.1",
        "ops",
        "rack 3",
        "site-01/switches",
        "ärger",
        "ÄRGER",
        "İ",
        "οδοσ",
        "straße",
        "no-such-host",
    ];

    fn rows(order: &HomeOrder) -> Vec<HomeRow> {
        (0..order.len()).filter_map(|i| order.row(i)).collect()
    }

    fn old_rows(filter: &str, saved: &[Entry], imported: &[Entry]) -> Vec<HomeRow> {
        let at = |list: &[Entry], e: &Entry| {
            list.iter()
                .position(|x| std::ptr::eq(x, e))
                .expect("from the list") as u32
        };
        let flat = old::home_flat(filter, saved, imported);
        let n_saved = old::home_saved(filter, saved).len();
        flat.iter()
            .enumerate()
            .map(|(i, e)| {
                if i < n_saved {
                    HomeRow::Saved(at(saved, e))
                } else {
                    HomeRow::Imported(at(imported, e))
                }
            })
            .collect()
    }

    /// P1-9: the cached order is the order the page computed per frame before, for every filter.
    #[test]
    fn hosts_page_order_is_the_old_order() {
        for seed in [1, 2, 3] {
            let saved = inventory(1500, seed, "s");
            let imported = inventory(40, seed + 100, "i");
            let mut order = HomeOrder::default();
            for filter in FILTERS {
                order.refresh((seed, 0), filter, &saved, &imported);
                assert_eq!(
                    rows(&order),
                    old_rows(filter.trim(), &saved, &imported),
                    "seed {seed}, filter {filter:?}"
                );
                // The page's own clone-and-sort gave the same saved hosts in the same order.
                let cloned = old::home_saved(filter.trim(), &saved);
                let cloned: Vec<&str> = cloned.iter().map(|e| e.id.as_str()).collect();
                let ids: Vec<&str> = order
                    .saved()
                    .iter()
                    .map(|&i| saved[i as usize].id.as_str())
                    .collect();
                assert_eq!(ids, cloned, "seed {seed}, filter {filter:?}");
            }
        }
    }

    /// The rows follow the store and the filter: a new key or filter is never answered from the old rows, and
    /// an unchanged one does no work (the lists keep their buffers).
    #[test]
    fn hosts_page_order_follows_the_store_and_the_filter() {
        let mut saved = inventory(300, 7, "s");
        let imported = inventory(10, 8, "i");
        let mut order = HomeOrder::default();
        order.refresh((1, 0), "sw", &saved, &imported);
        assert_eq!(rows(&order), old_rows("sw", &saved, &imported));
        let before = order.saved().as_ptr();
        order.refresh((1, 0), " sw ", &saved, &imported);
        assert_eq!(order.saved().as_ptr(), before, "same key and filter");

        saved[0].name = "zz-renamed".into();
        saved.swap(3, 200);
        saved.truncate(250);
        order.refresh((2, 0), "sw", &saved, &imported);
        assert_eq!(rows(&order), old_rows("sw", &saved, &imported));
        order.refresh((2, 0), "", &saved, &imported);
        assert_eq!(rows(&order), old_rows("", &saved, &imported));
        assert_eq!(order.len(), saved.len() + imported.len());
        order.refresh((2, 1), "", &saved, &[]);
        assert_eq!(rows(&order), old_rows("", &saved, &[]));
        assert_eq!(order.row(order.len()), None);
    }

    const QUERIES: [&str; 20] = [
        "s",
        "sw",
        "SW-1",
        "sw 1",
        "fw core",
        "prod",
        "site-01 fire",
        "ops@",
        "192.0.2",
        ":2222",
        "rack",
        "ärger",
        "Ä",
        "İ",
        "i\u{307}",
        "οδος",
        "ΟΔΟΣ",
        "ss",
        "k8s node",
        "zzzz-none",
    ];

    /// P1-10: one streaming pass over a lower-cased text scores exactly like the old char-vector pass.
    #[test]
    fn score_is_the_old_fuzzy_score() {
        let hosts = inventory(400, 11, "s");
        let mut texts: Vec<String> = hosts
            .iter()
            .flat_map(|e| [e.name.clone(), e.label()])
            .collect();
        texts.extend(
            [
                "",
                " ",
                "a",
                "-a",
                "Σ",
                "ΑΣ ΑΣ",
                "İİ",
                "新建会话…",
                "向右分屏",
            ]
            .map(String::from),
        );
        for q in QUERIES.iter().chain(&["", " ", "a", "new s", "σ", "ας"]) {
            let lowered = q.to_lowercase();
            for t in &texts {
                let low = t.to_lowercase();
                assert_eq!(
                    score_lowered(lowered.split_whitespace(), &low, low.chars().count()),
                    old::fuzzy_score(q, t),
                    "query {q:?}, text {t:?}"
                );
            }
        }
    }

    /// P1-10: the stored hits are the old per-host scores, cut to the best `limit` in the old (stable) order.
    #[test]
    fn palette_hits_are_the_old_scores() {
        for seed in [21, 22] {
            let saved = inventory(1500, seed, "s");
            let imported = inventory(40, seed + 100, "i");
            let hosts: Vec<&Entry> = saved.iter().chain(&imported).collect();
            let mut index = PaletteHosts::default();
            index.refresh((seed, 0), hosts.iter().copied());
            for q in QUERIES {
                let mut all = old::palette_host_scores(q, &hosts);
                let matched = all.len();
                // What the palette did next: a stable sort, best first.
                all.sort_by_key(|a| std::cmp::Reverse(a.0));
                for limit in [1, 50, 5000] {
                    let want: Vec<(i32, u32)> = all.iter().take(limit).copied().collect();
                    let hits = index.hits(q, limit);
                    assert_eq!(hits.top, want, "seed {seed}, query {q:?}, limit {limit}");
                    assert_eq!(hits.matched, matched, "seed {seed}, query {q:?}");
                }
            }
        }
    }

    /// The hits follow the store: a new revision is never answered from the old texts or the old hits.
    #[test]
    fn palette_hits_follow_the_store() {
        let mut saved = inventory(200, 31, "s");
        let mut index = PaletteHosts::default();
        index.refresh((1, 0), &saved);
        let first = index.hits("sw", 50).clone();
        index.refresh((1, 0), &saved);
        assert_eq!(index.hits("sw", 50), &first, "same revision, same query");

        saved.retain(|e| !e.name.to_lowercase().starts_with("sw"));
        saved[0].name = "sw-only".into();
        index.refresh((2, 0), &saved);
        let hosts: Vec<&Entry> = saved.iter().collect();
        let mut want = old::palette_host_scores("sw", &hosts);
        want.sort_by_key(|a| std::cmp::Reverse(a.0));
        want.truncate(50);
        assert_eq!(index.hits("sw", 50).top, want);
        assert_eq!(
            index.hits("sw", 50).top[0].1,
            0,
            "the renamed host is first"
        );
        assert_ne!(index.hits("sw", 50), &first);
    }
}
