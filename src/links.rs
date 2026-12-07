//! Which bibliographies of the project are kept in step with which part of
//! Zotero, in `.editor/zotero.json`, so that a project keeps its links on
//! every computer it is cloned to.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{item::Item, sqlite::Collection};

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Link {
    /// The `.bib` file, relative to the project.
    pub path: String,
    /// `user` or `group:<id>`.
    pub library: String,
    /// A collection's key, or none for the whole library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    /// With the collections inside it.
    #[serde(default)]
    pub subcollections: bool,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct File {
    #[serde(default)]
    links: Vec<Link>,
}

fn path_of(project: &Path) -> PathBuf {
    project.join(".editor").join("zotero.json")
}

pub fn load(project: &Path) -> Vec<Link> {
    std::fs::read_to_string(path_of(project)).ok().and_then(|text| serde_json::from_str::<File>(&text).ok()).map(|file| file.links).unwrap_or_default()
}

pub fn save(project: &Path, links: &[Link]) -> Result<(), String> {
    let path = path_of(project);
    std::fs::create_dir_all(path.parent().unwrap_or(project)).map_err(|error| error.to_string())?;
    let text = serde_json::to_string_pretty(&File { links: links.to_vec() }).map_err(|error| error.to_string())? + "\n";
    // Written next to it and moved over it, so that it is never half written.
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, text).map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, &path).map_err(|error| error.to_string())
}

impl Link {
    /// The collection and the ones below it, if `subcollections`.
    fn collection_keys(&self, collections: &[Collection]) -> Vec<String> {
        let Some(root) = &self.collection else {
            return Vec::new();
        };
        let mut keys = vec![root.clone()];
        if self.subcollections {
            let mut index = 0;
            while index < keys.len() {
                let parent = keys[index].clone();
                // A broken database can hold a cycle: each collection once.
                for collection in collections.iter().filter(|collection| collection.library == self.library && collection.parent.as_deref() == Some(parent.as_str())) {
                    if !keys.contains(&collection.key) {
                        keys.push(collection.key.clone());
                    }
                }
                index += 1;
            }
        }
        keys
    }

    /// The items this link covers.
    pub fn covers<'a>(&self, items: &'a [Item], collections: &[Collection]) -> Vec<&'a Item> {
        let keys = self.collection_keys(collections);
        items.iter().filter(|item| item.library_id() == self.library && (self.collection.is_none() || item.collections().iter().any(|key| keys.iter().any(|wanted| wanted == key)))).collect()
    }

    /// `My Library`, `My Library / Diss / Kap 3, with subcollections`, or a
    /// group library by its name, as Zotero shows them.
    pub fn describe(&self, collections: &[Collection], names: &HashMap<String, String>) -> String {
        let library = library_name(&self.library, names);
        match &self.collection {
            None => library,
            Some(key) => format!("{library} / {}{}", collection_path(key, &self.library, collections), if self.subcollections { ", with subcollections" } else { "" }),
        }
    }

    /// Short, for a line with more to say: the collection's own name, or
    /// the library's. The file's first line has the whole path.
    pub fn name(&self, collections: &[Collection], names: &HashMap<String, String>) -> String {
        match &self.collection {
            None => library_name(&self.library, names),
            Some(key) => collections.iter().find(|collection| collection.key == *key && collection.library == self.library).map(|collection| collection.name.clone()).unwrap_or_else(|| library_name(&self.library, names)),
        }
    }
}

/// `My Library`, or a group library's name as Zotero shows it.
pub fn library_name(library: &str, names: &HashMap<String, String>) -> String {
    match names.get(library).filter(|name| !name.is_empty()) {
        _ if library == "user" => "My Library".to_string(),
        Some(name) => name.clone(),
        None => "Group Library".to_string(),
    }
}

/// `zotero://select/…` for a library or collection, which Zotero opens at.
pub fn select_url(library: &str, collection: Option<&str>) -> String {
    let base = match library.strip_prefix("group:") {
        Some(id) => format!("zotero://select/groups/{id}"),
        None => "zotero://select/library".to_string(),
    };
    match collection {
        Some(key) => format!("{base}/collections/{key}"),
        None => base,
    }
}

/// `Diss / Kap 3` for a collection.
pub fn collection_path(key: &str, library: &str, collections: &[Collection]) -> String {
    let mut parts = Vec::new();
    let mut current = Some(key.to_string());
    while let Some(key) = current {
        let Some(collection) = collections.iter().find(|collection| collection.key == key && collection.library == library) else {
            break;
        };
        parts.push(collection.name.clone());
        current = collection.parent.clone();
        if parts.len() > 32 {
            break;
        }
    }
    parts.reverse();
    parts.join(" / ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collection(key: &str, name: &str, parent: Option<&str>) -> Collection {
        Collection { key: key.into(), name: name.into(), parent: parent.map(str::to_string), library: "user".into() }
    }

    #[test]
    fn collections_with_and_without_the_ones_below() {
        let collections = vec![collection("D", "Diss", None), collection("K", "Kap 3", Some("D")), collection("X", "Other", None)];
        let item = |key: &str, in_collection: &str| -> Item { serde_json::from_str(&format!(r#"{{"key":"{key}","library":{{"type":"user"}},"data":{{"itemType":"book","collections":["{in_collection}"]}}}}"#)).unwrap() };
        let items = vec![item("A", "D"), item("B", "K"), item("C", "X")];
        let mut link = Link { path: "references.bib".into(), library: "user".into(), collection: Some("D".into()), subcollections: false };
        assert_eq!(link.covers(&items, &collections).iter().map(|item| item.key.as_str()).collect::<Vec<_>>(), ["A"]);
        link.subcollections = true;
        assert_eq!(link.covers(&items, &collections).iter().map(|item| item.key.as_str()).collect::<Vec<_>>(), ["A", "B"]);
        assert_eq!(collection_path("K", "user", &collections), "Diss / Kap 3");
        let everything = Link { collection: None, ..link };
        assert_eq!(everything.covers(&items, &collections).len(), 3);
    }

    #[test]
    fn a_collection_cycle_ends() {
        let collections = vec![collection("A", "A", Some("B")), collection("B", "B", Some("A"))];
        let link = Link { path: "r.bib".into(), library: "user".into(), collection: Some("A".into()), subcollections: true };
        assert_eq!(link.collection_keys(&collections), ["A", "B"]);
    }

    #[test]
    fn links_survive_a_save() {
        let dir = std::env::temp_dir().join(format!("editor-zotero-links-{}", std::process::id()));
        let links = vec![Link { path: "references.bib".into(), library: "user".into(), collection: Some("D".into()), subcollections: true }];
        save(&dir, &links).unwrap();
        assert_eq!(load(&dir), links);
        std::fs::remove_dir_all(dir).ok();
    }
}
