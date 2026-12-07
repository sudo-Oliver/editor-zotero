//! Zotero on this computer, through the local API that Zotero 7 and later
//! serve while they run. Nothing leaves the computer and no account is needed.

use std::time::Duration;

use crate::{
    http::{self, encode},
    item::Item,
};

const PORT: u16 = 23119;
const PAGE: usize = 100;
const TIMEOUT: Duration = Duration::from_secs(10);
const QUICK: Duration = Duration::from_millis(800);

/// Why the local API cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unavailable {
    /// Nothing listens: Zotero is closed, or not installed.
    NotRunning,
    /// Zotero runs, but "Allow other applications on this computer to
    /// communicate with Zotero" is off.
    Disabled,
    /// Zotero 6, which has no local API: its database is read instead.
    Old,
    Failed(String),
}

/// Whether Zotero runs with its local API on.
pub fn check() -> Result<(), Unavailable> {
    match http::get(PORT, "/api/", &[("Zotero-API-Version", "3")], QUICK) {
        Err(_) => Err(Unavailable::NotRunning),
        Ok(response) if response.status == 200 => Ok(()),
        // Zotero 7 with the setting off says 403; Zotero 6 knows no `/api/`.
        Ok(response) if response.status == 403 => Err(Unavailable::Disabled),
        Ok(response) if response.status == 404 => Err(Unavailable::Old),
        Ok(response) => Err(Unavailable::Failed(format!("Zotero answered {}: {}", response.status, response.text().trim()))),
    }
}

fn get_json(path: &str) -> Result<http::Response, String> {
    let response = http::get(PORT, path, &[("Zotero-API-Version", "3")], TIMEOUT)?;
    if response.status != 200 {
        return Err(format!("Zotero answered {}: {}", response.status, response.text().trim()));
    }
    Ok(response)
}

/// Every page of a listing, as JSON values.
fn pages(path: &str) -> Result<(Vec<serde_json::Value>, u64), String> {
    let mut all = Vec::new();
    let mut version = 0;
    loop {
        let separator = if path.contains('?') { '&' } else { '?' };
        let response = get_json(&format!("{path}{separator}format=json&limit={PAGE}&start={}", all.len()))?;
        version = response.header("Last-Modified-Version").and_then(|value| value.parse().ok()).unwrap_or(version);
        let page: Vec<serde_json::Value> = serde_json::from_slice(&response.body).map_err(|error| format!("Zotero sent what this add-on cannot read: {error}"))?;
        let count = page.len();
        all.extend(page);
        // Without a total, pages come until one is short.
        let total: Option<usize> = response.header("Total-Results").and_then(|value| value.parse().ok());
        if count < PAGE || total.is_some_and(|total| all.len() >= total) {
            return Ok((all, version));
        }
    }
}

/// The user's library and each group: the API path and the id `Item::library_id` gives.
pub fn libraries() -> Result<Vec<(String, String)>, String> {
    let (groups, _) = pages("/api/users/0/groups")?;
    let mut out = vec![("/api/users/0".to_string(), "user".to_string())];
    out.extend(groups.iter().filter_map(|group| group.get("id").and_then(serde_json::Value::as_u64)).map(|id| (format!("/api/groups/{id}"), format!("group:{id}"))));
    Ok(out)
}

/// One number that changes with any change in any library: the sum of their versions.
pub fn version_after(known: u64) -> Result<Option<u64>, String> {
    let mut sum = 0;
    for (path, _) in libraries()? {
        let response = http::get(PORT, &format!("{path}/items/top?limit=1&format=versions"), &[("Zotero-API-Version", "3")], TIMEOUT)?;
        if response.status != 200 {
            return Err(format!("Zotero answered {}", response.status));
        }
        sum += response.header("Last-Modified-Version").and_then(|version| version.parse::<u64>().ok()).unwrap_or(0);
    }
    Ok((sum != known).then_some(sum))
}

/// Every top-level item of every library, and the sum of their versions.
pub fn all_items() -> Result<(Vec<Item>, u64), String> {
    let mut items = Vec::new();
    let mut versions = 0;
    for (path, _) in libraries()? {
        let (page, version) = pages(&format!("{path}/items/top"))?;
        versions += version;
        // One odd item never hides the library.
        items.extend(page.into_iter().filter_map(|value| serde_json::from_value::<Item>(value).ok()));
    }
    items.retain(Item::citable);
    Ok((items, versions))
}

/// Brings `items` up to date with only what changed: one small request per
/// library for every item's version, then the changed items, 50 at a time.
/// `skipped` remembers notes and the like by version, so they are not
/// fetched again. Gives the sum of the libraries' versions.
pub fn update(items: &mut Vec<Item>, skipped: &mut std::collections::HashMap<String, u64>) -> Result<u64, String> {
    use std::collections::{HashMap, HashSet};
    let mut versions = 0;
    let mut wanted_ids: HashSet<String> = HashSet::new();
    let mut fetched = Vec::new();
    for (path, library) in libraries()? {
        let response = get_json(&format!("{path}/items/top?format=versions"))?;
        versions += response.header("Last-Modified-Version").and_then(|value| value.parse::<u64>().ok()).unwrap_or(0);
        let wanted: HashMap<String, u64> = serde_json::from_slice(&response.body).map_err(|error| format!("Zotero sent what this add-on cannot read: {error}"))?;
        let have: HashMap<String, u64> = items.iter().filter(|item| item.library_id() == library).map(|item| (item.key.clone(), item.version)).collect();
        let changed: Vec<&String> = wanted
            .iter()
            .filter(|(key, version)| have.get(*key) != Some(*version) && skipped.get(&format!("{library}:{key}")) != Some(*version))
            .map(|(key, _)| key)
            .collect();
        for chunk in changed.chunks(50) {
            let keys = chunk.iter().map(|key| key.as_str()).collect::<Vec<_>>().join(",");
            let (page, _) = pages(&format!("{path}/items?itemKey={keys}"))?;
            for value in page {
                let Ok(item) = serde_json::from_value::<Item>(value) else { continue };
                if item.citable() {
                    fetched.push(item);
                } else {
                    skipped.insert(item.id(), item.version);
                }
            }
        }
        wanted_ids.extend(wanted.keys().map(|key| format!("{library}:{key}")));
    }
    let replaced: HashSet<String> = fetched.iter().map(Item::id).collect();
    // Gone from Zotero or the trash, or fetched anew.
    items.retain(|item| wanted_ids.contains(&item.id()) && !replaced.contains(&item.id()));
    skipped.retain(|id, _| wanted_ids.contains(id));
    items.extend(fetched);
    Ok(versions)
}

pub fn collections() -> Result<Vec<crate::sqlite::Collection>, String> {
    let mut out = Vec::new();
    for (path, library) in libraries()? {
        let (list, _) = pages(&format!("{path}/collections"))?;
        for collection in list {
            let data = &collection["data"];
            let text = |name: &str| data.get(name).and_then(serde_json::Value::as_str).map(str::to_string);
            out.push(crate::sqlite::Collection {
                key: text("key").unwrap_or_default(),
                name: text("name").unwrap_or_default(),
                // `false` when it has none.
                parent: text("parentCollection"),
                library: library.clone(),
            });
        }
    }
    Ok(out)
}

/// A `file://` URL as a path.
fn file_path(url: &str) -> Option<std::path::PathBuf> {
    let encoded = url.strip_prefix("file://")?;
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() && let Ok(byte) = u8::from_str_radix(std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?, 16) {
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    let text = String::from_utf8(out).ok()?;
    // `file:///C:/…` on Windows.
    let text = if cfg!(windows) { text.trim_start_matches('/').to_string() } else { text };
    Some(std::path::PathBuf::from(text))
}

/// Notes, highlights and the PDF of an item, from its children.
pub fn details(library: &str, key: &str) -> Result<crate::sqlite::Details, String> {
    let base = match library.strip_prefix("group:") {
        Some(id) => format!("/api/groups/{id}"),
        None => "/api/users/0".to_string(),
    };
    let mut details = crate::sqlite::Details::default();
    let (children, _) = pages(&format!("{base}/items/{}/children", encode(key)))?;
    for child in children {
        let data = &child["data"];
        match data.get("itemType").and_then(serde_json::Value::as_str) {
            Some("note") => {
                let text = crate::sqlite::note_text(data.get("note").and_then(serde_json::Value::as_str).unwrap_or(""));
                if !text.is_empty() {
                    details.notes.push(text);
                }
            }
            Some("attachment") if data.get("contentType").and_then(serde_json::Value::as_str) == Some("application/pdf") => {
                if details.pdf.is_none() {
                    details.pdf = child["links"]["enclosure"]["href"].as_str().and_then(file_path).filter(|path| path.is_file());
                }
                let attachment = child.get("key").and_then(serde_json::Value::as_str).unwrap_or("");
                let (annotations, _) = pages(&format!("{base}/items/{}/children", encode(attachment)))?;
                for annotation in annotations {
                    let data = &annotation["data"];
                    let text = |name: &str| data.get(name).and_then(serde_json::Value::as_str).unwrap_or("").to_string();
                    let found = crate::sqlite::Annotation { text: text("annotationText"), comment: text("annotationComment"), page: text("annotationPageLabel"), color: text("annotationColor") };
                    if !found.text.trim().is_empty() || !found.comment.trim().is_empty() {
                        details.annotations.push(found);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(details)
}

/// Items whose fields, notes or PDF text hold `query`, as Zotero's own
/// search ranks them, each once: the item's key, and the key of the
/// attachment whose text matched, if one did. Zotero finds the attachment,
/// not its parent, so the parent is looked up here.
pub fn search_everything(query: &str, limit: usize) -> Result<Vec<(String, Option<String>)>, String> {
    let mut found: Vec<Item> = Vec::new();
    for (path, _) in libraries()? {
        let response = get_json(&format!("{path}/items?format=json&qmode=everything&limit={limit}&q={}", encode(query)))?;
        found.extend(serde_json::from_slice::<Vec<Item>>(&response.body).map_err(|error| error.to_string())?);
    }
    Ok(hits(&found))
}

fn hits(found: &[Item]) -> Vec<(String, Option<String>)> {
    let mut hits: Vec<(String, Option<String>)> = Vec::new();
    for item in found {
        let parent = item.field("parentItem");
        let hit = match (item.kind(), parent.is_empty()) {
            ("attachment", false) => (format!("{}:{parent}", item.library_id()), Some(item.key.clone())),
            ("note" | "annotation", false) => (format!("{}:{parent}", item.library_id()), None),
            _ => (item.id(), None),
        };
        match hits.iter_mut().find(|(key, _)| *key == hit.0) {
            Some(known) => {
                if known.1.is_none() {
                    known.1 = hit.1;
                }
            }
            None => hits.push(hit),
        }
    }
    hits
}

/// The text Zotero indexed of an attachment, `None` when it has none.
pub fn full_text(attachment: &str) -> Result<Option<String>, String> {
    let response = http::get(PORT, &format!("/api/users/0/items/{}/fulltext", encode(attachment)), &[("Zotero-API-Version", "3")], TIMEOUT)?;
    match response.status {
        200 => {
            let value: serde_json::Value = serde_json::from_slice(&response.body).map_err(|error| error.to_string())?;
            Ok(value.get("content").and_then(serde_json::Value::as_str).map(str::to_string))
        }
        404 => Ok(None),
        status => Err(format!("Zotero answered {status}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachments_count_for_their_parent_once() {
        let found: Vec<Item> = serde_json::from_str(
            r#"[{"key":"P1","library":{"type":"user"},"data":{"itemType":"attachment","parentItem":"A"}},{"key":"B","library":{"type":"user"},"data":{"itemType":"book"}},{"key":"N1","library":{"type":"user"},"data":{"itemType":"note","parentItem":"B"}},{"key":"A","library":{"type":"user"},"data":{"itemType":"journalArticle"}}]"#,
        )
        .unwrap();
        assert_eq!(hits(&found), vec![("user:A".to_string(), Some("P1".to_string())), ("user:B".to_string(), None)]);
    }
}
