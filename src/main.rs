//! The Zotero add-on for the Editor. It reads the user's Zotero library and
//! offers it in the citation menu. What the user picks goes into the
//! project's own bibliography through the editor, which keeps the citation
//! style, the cite commands and every entry already there as they are.

mod app;
mod dedupe;
mod http;
mod item;
mod links;
mod local;
mod sqlite;

use std::{
    io::{self, BufRead},
    sync::mpsc::{RecvTimeoutError, channel},
    thread,
};

use addon_api::HostMessage;

fn main() {
    let (events, incoming) = channel::<HostMessage>();
    thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if let Ok(message) = serde_json::from_str(&line)
                && events.send(message).is_err()
            {
                return;
            }
        }
    });
    let mut app = app::App::default();
    loop {
        match incoming.recv_timeout(app.poll_interval()) {
            Ok(message) => {
                // While the user types, only the last query counts: older
                // ones still waiting are dropped before they cost a search.
                let mut batch = vec![message];
                batch.extend(incoming.try_iter());
                let last_query = batch.iter().rposition(|message| matches!(message, addon_api::HostMessage::CitationQuery { .. }));
                for (index, message) in batch.into_iter().enumerate() {
                    if matches!(message, addon_api::HostMessage::CitationQuery { .. }) && Some(index) != last_query {
                        continue;
                    }
                    app.handle(message);
                }
                // Busy typing must not hold off the look at Zotero.
                if app.poll_due() {
                    app.poll();
                }
            }
            Err(RecvTimeoutError::Timeout) => app.poll(),
            // The editor closed stdin: it wants the add-on gone.
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// Checks against the Zotero library of this computer, which must run with
/// its local API: `cargo test --release -- --ignored --nocapture`.
#[cfg(test)]
mod real_library {
    use std::collections::{HashMap, HashSet};

    use crate::{item::Item, local, sqlite};

    fn by_key(items: &[Item]) -> HashMap<&str, &Item> {
        items.iter().map(|item| (item.key.as_str(), item)).collect()
    }

    #[test]
    #[ignore]
    fn api_and_database_agree_and_every_entry_reads() {
        let (api, _) = local::all_items().expect("Zotero runs with its local API");
        let dir = sqlite::data_dir().expect("a Zotero data folder");
        let database = sqlite::Database::open(&dir).unwrap().items().unwrap();
        // The user library: the API here reads only that one.
        let database: Vec<Item> = database.into_iter().filter(|item| item.library.kind == "user").collect();
        println!("API: {} items, database: {} items", api.len(), database.len());
        let (api_keys, database_keys): (HashSet<&str>, HashSet<&str>) = (by_key(&api).into_keys().collect(), by_key(&database).into_keys().collect());
        let only_api: Vec<_> = api_keys.difference(&database_keys).collect();
        let only_database: Vec<_> = database_keys.difference(&api_keys).collect();
        println!("only in the API: {only_api:?}\nonly in the database: {only_database:?}");
        let database_map = by_key(&database);
        let mut differ = 0;
        for item in &api {
            let Some(other) = database_map.get(item.key.as_str()) else {
                continue;
            };
            let (left, right) = (item.biblatex("k"), other.biblatex("k"));
            if left != right || item.detail() != other.detail() {
                differ += 1;
                println!("--- {} differs\nAPI:\n{left}{}\nDB:\n{right}{}", item.key, item.detail(), other.detail());
            }
            let parsed = citations::bib::parse(&left);
            assert_eq!(parsed.entries.len(), 1, "{left}");
            let errors: Vec<_> = parsed.diagnostics.iter().filter(|diagnostic| diagnostic.severity == citations::Severity::Error).collect();
            assert!(errors.is_empty(), "{left}\n{errors:?}");
        }
        // While Zotero runs, its newest changes wait in the write-ahead log,
        // which a lock-free read does not see: those may be missing here.
        let pending = std::fs::metadata(dir.join("zotero.sqlite-wal")).map(|meta| meta.len() > 0).unwrap_or(false);
        assert!(only_database.is_empty() && (pending || only_api.is_empty()), "the two sources list other items");
        // The same collections, and each item in the same ones.
        let mut api_collections: Vec<_> = local::collections().unwrap().into_iter().map(|collection| (collection.key, collection.name, collection.parent)).collect();
        let mut database_collections: Vec<_> = sqlite::Database::open(&dir).unwrap().collections().unwrap().into_iter().filter(|collection| collection.library == "user").map(|collection| (collection.key, collection.name, collection.parent)).collect();
        api_collections.sort();
        database_collections.sort();
        assert_eq!(api_collections, database_collections);
        for item in api.iter().filter(|item| database_map.contains_key(item.key.as_str())) {
            let mut left = item.collections();
            let mut right = database_map[item.key.as_str()].collections();
            left.sort();
            right.sort();
            assert_eq!(left, right, "collections of {}", item.key);
        }
        assert_eq!(differ, 0, "entries differ between the API and the database");
    }
}

#[cfg(test)]
mod real_duplicates {
    /// An update after dropping and aging some items reads what a full read does.
    #[test]
    #[ignore]
    fn an_update_equals_a_full_read() {
        use crate::local;
        let (full, version) = local::all_items().expect("Zotero runs with its local API");
        let mut items = full.clone();
        let dropped = items.len() / 3;
        items.truncate(items.len() - dropped);
        for item in items.iter_mut().take(5) {
            item.version = 0;
            item.data["title"] = serde_json::json!("stale");
        }
        let mut skipped = std::collections::HashMap::new();
        let start = std::time::Instant::now();
        assert_eq!(local::update(&mut items, &mut skipped).unwrap(), version);
        println!("update of {} items: {:?}", dropped + 5, start.elapsed());
        let start = std::time::Instant::now();
        local::update(&mut items, &mut skipped).unwrap();
        println!("update without change: {:?}", start.elapsed());
        let ids = |list: &[crate::item::Item]| {
            let mut out: Vec<(String, String)> = list.iter().map(|item| (item.id(), item.field("title").to_string())).collect();
            out.sort();
            out
        };
        assert_eq!(ids(&items), ids(&full));
    }

    #[test]
    #[ignore]
    fn duplicates_in_the_library() {
        let dir = crate::sqlite::data_dir().expect("a Zotero data folder");
        let items = crate::sqlite::Database::open(&dir).unwrap().items().unwrap();
        let chosen = crate::dedupe::representatives(&items);
        let mut groups = std::collections::BTreeMap::<usize, Vec<usize>>::new();
        for (index, chosen) in chosen.iter().enumerate() {
            groups.entry(*chosen).or_default().push(index);
        }
        for (chosen, members) in groups.iter().filter(|(_, members)| members.len() > 1) {
            println!("{} stands for:", items[*chosen].key);
            for member in members {
                println!("   {} {} | {}", items[*member].key, items[*member].doi(), items[*member].detail());
            }
        }
        println!("{} items, {} works", items.len(), groups.len());
    }
}

/// Timings on a big library: `ZOTERO_FIXTURE=<data folder> cargo test --release timings -- --ignored --nocapture`.
#[cfg(test)]
mod timings {
    use std::time::Instant;

    #[test]
    #[ignore]
    fn timings() {
        let Ok(dir) = std::env::var("ZOTERO_FIXTURE").map(std::path::PathBuf::from) else {
            println!("set ZOTERO_FIXTURE to a folder with zotero.sqlite");
            return;
        };
        let start = Instant::now();
        let database = crate::sqlite::Database::open(&dir).unwrap();
        let items = database.items().unwrap();
        println!("read {} items: {:?}", items.len(), start.elapsed());
        let start = Instant::now();
        let chosen = crate::dedupe::representatives(&items);
        println!("duplicates: {:?} ({} works)", start.elapsed(), chosen.iter().enumerate().filter(|(index, chosen)| index == *chosen).count());
        let start = Instant::now();
        let entries: Vec<addon_api::CitationEntry> = items
            .iter()
            .map(|item| addon_api::CitationEntry {
                bibtex: Some(item.biblatex(&item.key)),
                detail: item.detail(),
                keep_key: false,
                doi: item.doi(),
                title: item.field("title").to_string(),
                year: item.year(),
                authors: item.creators("author").join(" and "),
                item_type: item.kind().to_string(),
                key: item.key.clone(),
            })
            .collect();
        let message = serde_json::to_string(&addon_api::AddonMessage::SetCitations { entries }).unwrap();
        println!("entries and message: {:?}, {} KB", start.elapsed(), message.len() / 1024);
        let start = Instant::now();
        let parsed: addon_api::AddonMessage = serde_json::from_str(&message).unwrap();
        println!("editor reads the message: {:?}", start.elapsed());
        drop(parsed);
        for query in ["graph", "Paderborn", "knowledge management", "zzzz"] {
            let start = Instant::now();
            let hits = database.search(query, 50).unwrap();
            println!("full text {query:?}: {} hits, {:?}", hits.len(), start.elapsed());
        }
    }
}

#[cfg(test)]
mod api_timings {
    #[test]
    #[ignore]
    fn api_timings() {
        let start = std::time::Instant::now();
        println!("check: {:?} {:?}", crate::local::check(), start.elapsed());
        let start = std::time::Instant::now();
        let response = crate::http::get(23119, "/api/users/0/items/top?format=json&limit=100", &[("Zotero-API-Version", "3")], std::time::Duration::from_secs(10)).unwrap();
        println!("one page: {} bytes, headers {:?}, {:?}", response.body.len(), response.headers, start.elapsed());
    }
}

#[cfg(test)]
mod open_timings {
    #[test]
    #[ignore]
    fn opening_a_locked_library_is_quick() {
        let dir = crate::sqlite::data_dir().unwrap();
        let start = std::time::Instant::now();
        let items = crate::sqlite::Database::open(&dir).unwrap().items().unwrap();
        println!("real library while Zotero runs: {} items in {:?}", items.len(), start.elapsed());
        let start = std::time::Instant::now();
        let (items, _) = crate::local::all_items().unwrap();
        println!("through the API: {} items in {:?}", items.len(), start.elapsed());
    }
}
