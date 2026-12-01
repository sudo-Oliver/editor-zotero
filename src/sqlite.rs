//! Zotero's own database, read while Zotero is closed, so that nobody has to
//! keep Zotero running for the editor. Read-only and without locks: Zotero is
//! never blocked and nothing is ever written.
//!
//! - `zotero.sqlite`: items, fields, creators, attachments, the trash.
//! - `fulltext.sqlite` (Zotero 10): an FTS5 index of the attachments' text,
//!   without the text itself. Older Zotero keeps a word list in `zotero.sqlite`.
//! - `storage/<KEY>/.zotero-ft-cache`: the text of each indexed attachment,
//!   for showing where a word was found (read in `app.rs`).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::SystemTime,
};

use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Map, Value, json};

use crate::item::{Item, Library};

/// Zotero's data folder: from the profile's `prefs.js` when it moved, else the default.
pub fn data_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from)?;
    let profiles = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Zotero/Profiles")
    } else if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home.join("AppData/Roaming")).join("Zotero/Zotero/Profiles")
    } else {
        home.join(".zotero/zotero")
    };
    let configured = std::fs::read_dir(&profiles).ok().into_iter().flatten().flatten().find_map(|profile| {
        let prefs = std::fs::read_to_string(profile.path().join("prefs.js")).ok()?;
        let value = |name: &str| prefs.lines().find_map(|line| line.trim().strip_prefix(&format!("user_pref(\"{name}\", "))?.strip_suffix(");").map(str::to_string));
        (value("extensions.zotero.useDataDir").as_deref() == Some("true")).then(|| value("extensions.zotero.dataDir")).flatten()
    });
    let dir = configured.map(|text| PathBuf::from(text.trim_matches('"').replace("\\\\", "\\"))).unwrap_or_else(|| home.join("Zotero"));
    dir.join("zotero.sqlite").is_file().then_some(dir)
}

/// When any of Zotero's files last changed, to read again only then.
pub fn stamp(dir: &Path) -> Vec<Option<SystemTime>> {
    ["zotero.sqlite", "zotero.sqlite-wal", "fulltext.sqlite", "fulltext.sqlite-wal"].iter().map(|name| std::fs::metadata(dir.join(name)).and_then(|meta| meta.modified()).ok()).collect()
}

/// Opens without taking a lock. A write-ahead log with content means Zotero
/// runs or ended abruptly; then a normal read-only open sees it, if Zotero
/// lets one, else the file as it is.
fn open(path: &Path) -> Result<Connection, String> {
    let wal = std::fs::metadata(format!("{}-wal", path.display())).map(|meta| meta.len()).unwrap_or(0);
    let uri = |immutable: bool| format!("file:{}?mode=ro{}", path.display(), if immutable { "&immutable=1" } else { "" });
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    // Zotero running holds a lock: then do not wait for it (rusqlite waits 5 s by default).
    if wal > 0
        && let Ok(connection) = Connection::open_with_flags(uri(false), flags)
        && connection.busy_timeout(std::time::Duration::ZERO).is_ok()
        && connection.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(())).is_ok()
    {
        return Ok(connection);
    }
    Connection::open_with_flags(uri(true), flags).map_err(|error| format!("{}: {error}", path.display()))
}

/// A Zotero collection, as both sources describe it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Collection {
    pub key: String,
    pub name: String,
    pub parent: Option<String>,
    /// `user` or `group:<id>`, as `Item::library_id` says.
    pub library: String,
}

/// What the user marked in a PDF.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Annotation {
    pub text: String,
    pub comment: String,
    pub page: String,
    /// `#ffd400`, as the user marked it in Zotero.
    pub color: String,
}

/// Notes and highlights of an item, and where its PDF is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Details {
    pub notes: Vec<String>,
    pub annotations: Vec<Annotation>,
    pub pdf: Option<PathBuf>,
}

/// Plain text from a note's HTML.
pub fn note_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut tag = String::new();
    for ch in html.chars() {
        match ch {
            '<' => {
                in_tag = true;
                tag.clear();
            }
            '>' if in_tag => {
                in_tag = false;
                let name = tag.trim_start_matches('/').split_whitespace().next().unwrap_or("").to_lowercase();
                if matches!(name.as_str(), "p" | "br" | "div" | "li" | "h1" | "h2" | "h3" | "tr") && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            ch if in_tag => tag.push(ch),
            ch => out.push(ch),
        }
    }
    let out = out.replace("&nbsp;", " ").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'").replace("&amp;", "&");
    out.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join("\n")
}

pub struct Database {
    main: Connection,
    full_text: Option<Connection>,
}

impl Database {
    pub fn open(dir: &Path) -> Result<Self, String> {
        let main = open(&dir.join("zotero.sqlite"))?;
        let full_text = dir.join("fulltext.sqlite").is_file().then(|| open(&dir.join("fulltext.sqlite")).ok()).flatten();
        Ok(Self { main, full_text })
    }

    /// Every citable item of every library, without the trash and feeds.
    pub fn items(&self) -> Result<Vec<Item>, String> {
        let error = |error: rusqlite::Error| format!("Zotero's database: {error}");
        let mut statement = self
            .main
            .prepare(
                "SELECT i.itemID, i.key, i.version, t.typeName, coalesce(g.groupID, 0), l.type, i.dateAdded, coalesce(g.name, '')
                 FROM items i
                 JOIN itemTypesCombined t ON t.itemTypeID = i.itemTypeID
                 JOIN libraries l ON l.libraryID = i.libraryID
                 LEFT JOIN groups g ON g.libraryID = i.libraryID
                 WHERE t.typeName NOT IN ('note', 'attachment', 'annotation')
                   AND i.itemID NOT IN (SELECT itemID FROM deletedItems)
                   AND i.itemID NOT IN (SELECT itemID FROM feedItems)",
            )
            .map_err(error)?;
        let mut items: Vec<(i64, Item)> = statement
            .query_map([], |row| {
                let id: i64 = row.get(0)?;
                let mut data = Map::new();
                data.insert("key".into(), json!(row.get::<_, String>(1)?));
                data.insert("itemType".into(), json!(row.get::<_, String>(3)?));
                data.insert("dateAdded".into(), json!(row.get::<_, String>(6)?));
                let library = Library { kind: row.get(5)?, id: row.get::<_, i64>(4)? as u64, name: row.get(7)? };
                Ok((id, Item { key: row.get(1)?, version: row.get::<_, i64>(2)? as u64, library, data: Value::Object(data), ..Item::default() }))
            })
            .map_err(error)?
            .collect::<Result<_, _>>()
            .map_err(error)?;
        let position: HashMap<i64, usize> = items.iter().enumerate().map(|(index, (id, _))| (*id, index)).collect();

        let mut fields = self
            .main
            .prepare("SELECT d.itemID, f.fieldName, v.value FROM itemData d JOIN fieldsCombined f ON f.fieldID = d.fieldID JOIN itemDataValues v ON v.valueID = d.valueID")
            .map_err(error)?;
        let mut rows = fields.query([]).map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            let Some(&index) = position.get(&row.get::<_, i64>(0).map_err(error)?) else {
                continue;
            };
            let name: String = row.get(1).map_err(error)?;
            let value: String = row.get::<_, rusqlite::types::Value>(2).map(|value| match value {
                rusqlite::types::Value::Text(text) => text,
                rusqlite::types::Value::Integer(number) => number.to_string(),
                rusqlite::types::Value::Real(number) => number.to_string(),
                _ => String::new(),
            }).map_err(error)?;
            let item = &mut items[index].1;
            if name == "date" {
                // Stored as `2024-03-00 March 2024`: the parsed date, then as written.
                let (parsed, written) = value.split_once(' ').unwrap_or((value.as_str(), ""));
                item.meta = json!({ "parsedDate": parsed.trim_end_matches("-00").trim_end_matches("-00") });
                item.data["date"] = json!(written);
            } else {
                item.data[name.as_str()] = json!(value);
            }
        }

        let mut creators = self
            .main
            .prepare(
                "SELECT ic.itemID, t.creatorType, c.firstName, c.lastName, c.fieldMode
                 FROM itemCreators ic JOIN creators c ON c.creatorID = ic.creatorID JOIN creatorTypes t ON t.creatorTypeID = ic.creatorTypeID
                 ORDER BY ic.itemID, ic.orderIndex",
            )
            .map_err(error)?;
        let mut rows = creators.query([]).map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            let Some(&index) = position.get(&row.get::<_, i64>(0).map_err(error)?) else {
                continue;
            };
            let (kind, first, last, single): (String, String, String, i64) = (row.get(1).map_err(error)?, row.get(2).map_err(error)?, row.get(3).map_err(error)?, row.get(4).map_err(error)?);
            let creator = if single == 1 { json!({ "creatorType": kind, "name": last }) } else { json!({ "creatorType": kind, "firstName": first, "lastName": last }) };
            let data = &mut items[index].1.data;
            match data.get_mut("creators").and_then(Value::as_array_mut) {
                Some(list) => list.push(creator),
                None => data["creators"] = json!([creator]),
            }
        }

        let mut member = self.main.prepare("SELECT ci.itemID, c.key FROM collectionItems ci JOIN collections c ON c.collectionID = ci.collectionID").map_err(error)?;
        let mut rows = member.query([]).map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            let Some(&index) = position.get(&row.get::<_, i64>(0).map_err(error)?) else {
                continue;
            };
            let data = &mut items[index].1.data;
            let key: String = row.get(1).map_err(error)?;
            match data.get_mut("collections").and_then(Value::as_array_mut) {
                Some(list) => list.push(json!(key)),
                None => data["collections"] = json!([key]),
            }
        }

        // The best attachment of each item: a PDF first, then the oldest.
        let mut attachments = self
            .main
            .prepare(
                "SELECT a.parentItemID, i.key FROM itemAttachments a JOIN items i ON i.itemID = a.itemID
                 WHERE a.parentItemID IS NOT NULL AND a.itemID NOT IN (SELECT itemID FROM deletedItems)
                 ORDER BY a.parentItemID, a.contentType = 'application/pdf' DESC, i.dateAdded",
            )
            .map_err(error)?;
        let mut rows = attachments.query([]).map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            let Some(&index) = position.get(&row.get::<_, i64>(0).map_err(error)?) else {
                continue;
            };
            let item = &mut items[index].1;
            if item.links.get("attachment").is_none() {
                item.links = json!({ "attachment": { "href": format!("local/{}", row.get::<_, String>(1).map_err(error)?) } });
            }
        }
        Ok(items.into_iter().map(|(_, item)| item).collect())
    }

    /// Items whose attachments' text or notes hold every word of `query`,
    /// best first: the item's key and the attachment that matched.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<(String, Option<String>)>, String> {
        let words: Vec<String> = query.split(|ch: char| !ch.is_alphanumeric()).filter(|word| !word.is_empty()).map(str::to_lowercase).collect();
        if words.is_empty() {
            return Ok(Vec::new());
        }
        let matched: Vec<i64> = match &self.full_text {
            Some(full_text) => {
                // Each word quoted, the last one also as a prefix, as people type.
                let last = words.len() - 1;
                let expression = words.iter().enumerate().map(|(index, word)| if index == last { format!("\"{word}\"*") } else { format!("\"{word}\"") }).collect::<Vec<_>>().join(" ");
                let mut ids = Vec::new();
                for table in ["fulltextContent", "fulltextNotes"] {
                    let sql = format!("SELECT rowid FROM {table} WHERE {table} MATCH ?1 ORDER BY rank LIMIT ?2");
                    if let Ok(mut statement) = full_text.prepare(&sql) {
                        let found = statement.query_map(params![expression, limit as i64], |row| row.get::<_, i64>(0)).map_err(|error| error.to_string())?;
                        ids.extend(found.flatten());
                    }
                }
                ids
            }
            // Zotero before 10: a word list with the items that have each word.
            None => {
                let mut sets: Vec<Vec<i64>> = Vec::new();
                for word in &words {
                    let mut statement = self
                        .main
                        .prepare("SELECT DISTINCT iw.itemID FROM fulltextWords w JOIN fulltextItemWords iw ON iw.wordID = w.wordID WHERE w.word LIKE ?1 || '%'")
                        .map_err(|error| error.to_string())?;
                    sets.push(statement.query_map([word], |row| row.get(0)).map_err(|error| error.to_string())?.flatten().collect());
                }
                let first = sets.pop().unwrap_or_default();
                first.into_iter().filter(|id| sets.iter().all(|set| set.contains(id))).take(limit).collect()
            }
        };
        let mut statement = self
            .main
            .prepare(
                "SELECT CASE WHEN l.type = 'group' THEN 'group:' || coalesce(g.groupID, 0) ELSE 'user' END || ':' || coalesce(p.key, i.key),
                        CASE WHEN t.typeName = 'attachment' THEN i.key END
                 FROM items i JOIN itemTypesCombined t ON t.itemTypeID = i.itemTypeID
                 LEFT JOIN itemAttachments a ON a.itemID = i.itemID
                 LEFT JOIN itemNotes n ON n.itemID = i.itemID
                 LEFT JOIN items p ON p.itemID = coalesce(a.parentItemID, n.parentItemID)
                 JOIN libraries l ON l.libraryID = i.libraryID LEFT JOIN groups g ON g.libraryID = i.libraryID
                 WHERE i.itemID = ?1 AND i.itemID NOT IN (SELECT itemID FROM deletedItems)",
            )
            .map_err(|error| error.to_string())?;
        let mut hits: Vec<(String, Option<String>)> = Vec::new();
        for id in matched {
            if let Ok((key, attachment)) = statement.query_row([id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)))
                && !hits.iter().any(|(known, _)| *known == key)
            {
                hits.push((key, attachment));
            }
        }
        Ok(hits)
    }

    pub fn collections(&self) -> Result<Vec<Collection>, String> {
        let mut statement = self
            .main
            .prepare(
                "SELECT c.key, c.collectionName, p.key, l.type, coalesce(g.groupID, 0)
                 FROM collections c JOIN libraries l ON l.libraryID = c.libraryID
                 LEFT JOIN collections p ON p.collectionID = c.parentCollectionID
                 LEFT JOIN groups g ON g.libraryID = c.libraryID
                 WHERE c.collectionID NOT IN (SELECT collectionID FROM deletedCollections)",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                let kind: String = row.get(3)?;
                let library = if kind == "group" { format!("group:{}", row.get::<_, i64>(4)?) } else { "user".to_string() };
                Ok(Collection { key: row.get(0)?, name: row.get(1)?, parent: row.get(2)?, library })
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|error| error.to_string())
    }

    /// Notes, highlights and the PDF of the item with this key in `library`.
    pub fn details(&self, dir: &Path, library: &str, key: &str) -> Result<Details, String> {
        let error = |error: rusqlite::Error| error.to_string();
        let group: i64 = library.strip_prefix("group:").and_then(|id| id.parse().ok()).unwrap_or(0);
        let item: i64 = self
            .main
            .query_row(
                "SELECT i.itemID FROM items i JOIN libraries l ON l.libraryID = i.libraryID LEFT JOIN groups g ON g.libraryID = i.libraryID
                 WHERE i.key = ?1 AND coalesce(g.groupID, 0) = ?2",
                params![key, group],
                |row| row.get(0),
            )
            .map_err(error)?;
        let mut details = Details::default();
        let mut notes = self
            .main
            .prepare("SELECT n.note FROM itemNotes n WHERE n.parentItemID = ?1 AND n.itemID NOT IN (SELECT itemID FROM deletedItems)")
            .map_err(error)?;
        details.notes = notes.query_map([item], |row| row.get::<_, String>(0)).map_err(error)?.flatten().map(|html| note_text(&html)).filter(|text| !text.is_empty()).collect();
        let mut attachments = self
            .main
            .prepare(
                "SELECT a.itemID, i.key, a.path, a.linkMode, a.contentType FROM itemAttachments a JOIN items i ON i.itemID = a.itemID
                 WHERE a.parentItemID = ?1 AND a.itemID NOT IN (SELECT itemID FROM deletedItems)
                 ORDER BY a.contentType = 'application/pdf' DESC, i.dateAdded",
            )
            .map_err(error)?;
        // Its id, key, path and content type.
        type Attachment = (i64, String, Option<String>, Option<String>);
        let found: Vec<Attachment> = attachments
            .query_map([item], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(4)?)))
            .map_err(error)?
            .flatten()
            .collect();
        let base = attachment_base(dir);
        for (attachment, attachment_key, path, content_type) in &found {
            if details.pdf.is_none() && content_type.as_deref() == Some("application/pdf")
                && let Some(path) = path.as_deref()
            {
                let file = if let Some(name) = path.strip_prefix("storage:") {
                    dir.join("storage").join(attachment_key).join(name)
                } else if let Some(relative) = path.strip_prefix("attachments:") {
                    base.clone().unwrap_or_default().join(relative)
                } else {
                    PathBuf::from(path)
                };
                if file.is_file() {
                    details.pdf = Some(file);
                }
            }
            let mut annotations = self
                .main
                .prepare(
                    "SELECT coalesce(text, ''), coalesce(comment, ''), coalesce(pageLabel, ''), coalesce(color, '') FROM itemAnnotations
                     WHERE parentItemID = ?1 AND itemID NOT IN (SELECT itemID FROM deletedItems) ORDER BY sortIndex",
                )
                .map_err(error)?;
            details.annotations.extend(
                annotations
                    .query_map([attachment], |row| Ok(Annotation { text: row.get(0)?, comment: row.get(1)?, page: row.get(2)?, color: row.get(3)? }))
                    .map_err(error)?
                    .flatten()
                    .filter(|annotation| !annotation.text.trim().is_empty() || !annotation.comment.trim().is_empty()),
            );
        }
        Ok(details)
    }
}

/// The folder that linked files are relative to, from Zotero's settings.
fn attachment_base(_dir: &Path) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from)?;
    let profiles = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Zotero/Profiles")
    } else if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home.join("AppData/Roaming")).join("Zotero/Zotero/Profiles")
    } else {
        home.join(".zotero/zotero")
    };
    std::fs::read_dir(profiles).ok()?.flatten().find_map(|profile| {
        let prefs = std::fs::read_to_string(profile.path().join("prefs.js")).ok()?;
        prefs.lines().find_map(|line| line.trim().strip_prefix("user_pref(\"extensions.zotero.baseAttachmentPath\", ")?.strip_suffix(");").map(|text| PathBuf::from(text.trim_matches('"').replace("\\\\", "\\"))))
    })
}
