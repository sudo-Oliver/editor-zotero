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

/// When and to what size any of Zotero's files last changed, to read again only then.
pub fn stamp(dir: &Path) -> Vec<Option<(SystemTime, u64)>> {
    ["zotero.sqlite", "zotero.sqlite-wal", "fulltext.sqlite", "fulltext.sqlite-wal"]
        .iter()
        .map(|name| std::fs::metadata(dir.join(name)).ok().and_then(|meta| Some((meta.modified().ok()?, meta.len()))))
        .collect()
}

/// `file:///…` for SQLite: `?`, `#` and `%` in a folder name would end or
/// change the path, Windows paths need `/` and lose `\\?\`, a network share
/// keeps its two slashes.
fn file_uri(path: &Path) -> String {
    let mut text = path.to_string_lossy().replace('\\', "/");
    if let Some(rest) = text.strip_prefix("//?/UNC/") {
        text = format!("//{rest}");
    } else if let Some(rest) = text.strip_prefix("//?/") {
        text = rest.to_string();
    }
    let mut out = String::from("file://");
    if text.as_bytes().get(1) == Some(&b':') {
        out.push('/');
    }
    for ch in text.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3F"),
            '#' => out.push_str("%23"),
            _ => out.push(ch),
        }
    }
    out
}

/// Opens without ever writing or blocking Zotero. A normal read-only
/// connection sees Zotero's latest writes, and a read in one transaction is
/// one consistent snapshot. Zotero by default keeps its database to itself
/// while it runs; then the file is read as it is (`immutable`), which
/// `read` checks against changes.
fn open(path: &Path) -> Result<(Connection, bool), String> {
    let uri = |immutable: bool| format!("{}?mode=ro{}", file_uri(path), if immutable { "&immutable=1" } else { "" });
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if let Ok(connection) = Connection::open_with_flags(uri(false), flags)
        // Readers of a write-ahead log never wait for writers; only Zotero's
        // exclusive lock stops them, for as long as it runs: do not wait.
        && connection.busy_timeout(std::time::Duration::ZERO).is_ok()
        && connection.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(())).is_ok()
    {
        return Ok((connection, false));
    }
    Connection::open_with_flags(uri(true), flags).map(|connection| (connection, true)).map_err(|error| format!("{}: {error}", path.display()))
}

/// Opens Zotero's database in `dir` and runs `read` on one consistent state
/// of it. When the file is read as it is while Zotero writes to it, a read
/// that saw the file change comes again, up to a few times.
pub fn read<T>(dir: &Path, read: impl Fn(&Database) -> Result<T, String>) -> Result<T, String> {
    let mut last = Err("Zotero's database keeps changing.".to_string());
    for attempt in 0..5 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(40 * attempt));
        }
        // Read as it is, only the file itself counts: its log stays unread.
        let main = || stamp(dir).into_iter().next().flatten();
        let before = main();
        let database = Database::open(dir)?;
        if !database.immutable {
            database.main.execute_batch("BEGIN").map_err(|error| error.to_string())?;
            let result = read(&database);
            database.main.execute_batch("COMMIT").ok();
            return result;
        }
        last = read(&database);
        if last.is_ok() && main() == before {
            return last;
        }
    }
    last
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
    /// Read as the file is, without Zotero's latest writes and unchecked.
    immutable: bool,
}

impl Database {
    pub fn open(dir: &Path) -> Result<Self, String> {
        let (main, immutable) = open(&dir.join("zotero.sqlite"))?;
        let full_text = dir.join("fulltext.sqlite").is_file().then(|| open(&dir.join("fulltext.sqlite")).ok()).flatten().map(|(connection, _)| connection);
        Ok(Self { main, full_text, immutable })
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
                data.insert("dateAdded".into(), json!(row.get::<_, Option<String>>(6)?.unwrap_or_default()));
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
            // Names can be NULL in an old or repaired database.
            let name = |at: usize| row.get::<_, Option<String>>(at).map(Option::unwrap_or_default);
            let (kind, first, last, single): (String, String, String, i64) = (name(1).map_err(error)?, name(2).map_err(error)?, name(3).map_err(error)?, row.get::<_, Option<i64>>(4).map_err(error)?.unwrap_or(0));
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

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn database_paths_become_sqlite_uris() {
        assert_eq!(file_uri(Path::new("/Users/me/Zotero #1/a?b%/zotero.sqlite")), "file:///Users/me/Zotero %231/a%3Fb%25/zotero.sqlite");
        assert_eq!(file_uri(Path::new(r"C:\Users\me\Zotero\zotero.sqlite")), "file:///C:/Users/me/Zotero/zotero.sqlite");
        assert_eq!(file_uri(Path::new(r"\\?\C:\Users\me\zotero.sqlite")), "file:///C:/Users/me/zotero.sqlite");
        assert_eq!(file_uri(Path::new(r"\\server\share\zotero.sqlite")), "file:////server/share/zotero.sqlite");
        assert_eq!(file_uri(Path::new(r"\\?\UNC\server\share\zotero.sqlite")), "file:////server/share/zotero.sqlite");
    }

    /// A small database in Zotero's layout, with only the tables and
    /// columns this add-on reads: My Library and the group "Lab Group".
    pub fn fixture(dir: &Path) -> Connection {
        std::fs::create_dir_all(dir).unwrap();
        let _ = std::fs::remove_file(dir.join("zotero.sqlite"));
        let db = Connection::open(dir.join("zotero.sqlite")).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE libraries (libraryID INTEGER PRIMARY KEY, type TEXT NOT NULL);
             CREATE TABLE groups (groupID INTEGER PRIMARY KEY, libraryID INT NOT NULL UNIQUE, name TEXT NOT NULL);
             CREATE TABLE itemTypesCombined (itemTypeID INT PRIMARY KEY, typeName TEXT NOT NULL);
             CREATE TABLE fieldsCombined (fieldID INT PRIMARY KEY, fieldName TEXT NOT NULL);
             CREATE TABLE creatorTypes (creatorTypeID INTEGER PRIMARY KEY, creatorType TEXT);
             CREATE TABLE items (itemID INTEGER PRIMARY KEY, itemTypeID INT NOT NULL, dateAdded TEXT NOT NULL DEFAULT '2024-01-01 00:00:00', libraryID INT NOT NULL, key TEXT NOT NULL, version INT NOT NULL DEFAULT 0, UNIQUE (libraryID, key));
             CREATE TABLE itemDataValues (valueID INTEGER PRIMARY KEY, value UNIQUE);
             CREATE TABLE itemData (itemID INT, fieldID INT, valueID, PRIMARY KEY (itemID, fieldID));
             CREATE TABLE creators (creatorID INTEGER PRIMARY KEY, firstName TEXT, lastName TEXT, fieldMode INT, UNIQUE (lastName, firstName, fieldMode));
             CREATE TABLE itemCreators (itemID INT NOT NULL, creatorID INT NOT NULL, creatorTypeID INT NOT NULL DEFAULT 1, orderIndex INT NOT NULL DEFAULT 0);
             CREATE TABLE collections (collectionID INTEGER PRIMARY KEY, collectionName TEXT NOT NULL, parentCollectionID INT, libraryID INT NOT NULL, key TEXT NOT NULL);
             CREATE TABLE collectionItems (collectionID INT NOT NULL, itemID INT NOT NULL, PRIMARY KEY (collectionID, itemID));
             CREATE TABLE deletedItems (itemID INTEGER PRIMARY KEY);
             CREATE TABLE deletedCollections (collectionID INTEGER PRIMARY KEY);
             CREATE TABLE feedItems (itemID INTEGER PRIMARY KEY);
             CREATE TABLE itemAttachments (itemID INTEGER PRIMARY KEY, parentItemID INT, linkMode INT, contentType TEXT, path TEXT);
             CREATE TABLE itemNotes (itemID INTEGER PRIMARY KEY, parentItemID INT, note TEXT);
             CREATE TABLE itemAnnotations (itemID INTEGER PRIMARY KEY, parentItemID INT NOT NULL, text TEXT, comment TEXT, color TEXT, pageLabel TEXT, sortIndex TEXT NOT NULL);
             INSERT INTO libraries VALUES (1, 'user'), (2, 'group');
             INSERT INTO groups VALUES (4711, 2, 'Lab Group');
             INSERT INTO itemTypesCombined VALUES (1, 'journalArticle'), (2, 'book'), (3, 'note'), (4, 'attachment'), (5, 'annotation');
             INSERT INTO fieldsCombined VALUES (1, 'title'), (2, 'date'), (3, 'DOI');
             INSERT INTO creatorTypes VALUES (1, 'author');
             INSERT INTO collections VALUES (1, 'Diss', NULL, 1, 'DISS0001'), (2, 'Kap 3', 1, 1, 'KAP30001'), (3, 'Shared', NULL, 2, 'SHARED01');",
        )
        .unwrap();
        add_item(&db, 1, "MINE0001", "My own article", "Muster", Some(2));
        add_item(&db, 2, "LAB00001", "A group's book", "Gruppe", Some(3));
        db
    }

    /// One item with its title, a date, an author and maybe a collection,
    /// in one transaction as Zotero writes it.
    pub fn add_item(db: &Connection, library: i64, key: &str, title: &str, author: &str, collection: Option<i64>) -> i64 {
        db.execute_batch("BEGIN").unwrap();
        db.execute("INSERT INTO items (itemTypeID, libraryID, key) VALUES (1, ?1, ?2)", params![library, key]).unwrap();
        let item = db.last_insert_rowid();
        for (field, value) in [(1, title.to_string()), (2, "2024-03-00 March 2024".to_string())] {
            db.execute("INSERT OR IGNORE INTO itemDataValues (value) VALUES (?1)", [&value]).unwrap();
            db.execute("INSERT INTO itemData VALUES (?1, ?2, (SELECT valueID FROM itemDataValues WHERE value = ?3))", params![item, field, value]).unwrap();
        }
        db.execute("INSERT OR IGNORE INTO creators (firstName, lastName, fieldMode) VALUES ('Erika', ?1, 0)", [author]).unwrap();
        db.execute("INSERT INTO itemCreators VALUES (?1, (SELECT creatorID FROM creators WHERE lastName = ?2), 1, 0)", params![item, author]).unwrap();
        if let Some(collection) = collection {
            db.execute("INSERT INTO collectionItems VALUES (?1, ?2)", params![collection, item]).unwrap();
        }
        db.execute_batch("COMMIT").unwrap();
        item
    }

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("editor-zotero-{name}-{}", std::process::id()))
    }

    #[test]
    fn group_libraries_carry_their_id_and_name() {
        let dir = scratch("groups");
        let _db = fixture(&dir);
        let database = Database::open(&dir).unwrap();
        let items = database.items().unwrap();
        let lab = items.iter().find(|item| item.key == "LAB00001").unwrap();
        assert_eq!(lab.library_id(), "group:4711");
        assert_eq!(lab.library.name, "Lab Group");
        assert_eq!(lab.collections(), vec!["SHARED01"]);
        let mine = items.iter().find(|item| item.key == "MINE0001").unwrap();
        assert_eq!(mine.library_id(), "user");
        assert_eq!(mine.field("title"), "My own article");
        assert_eq!(mine.year(), "2024");

        let collections = database.collections().unwrap();
        let shared = collections.iter().find(|collection| collection.key == "SHARED01").unwrap();
        assert_eq!(shared.library, "group:4711");
        let names: HashMap<String, String> = [("group:4711".to_string(), "Lab Group".to_string())].into();
        assert_eq!(crate::links::library_name("group:4711", &names), "Lab Group");
        assert_eq!(crate::links::library_name("group:9", &HashMap::new()), "Group Library");
        assert_eq!(crate::links::select_url("group:4711", Some("SHARED01")), "zotero://select/groups/4711/collections/SHARED01");
        assert_eq!(database.details(&dir, "group:4711", "LAB00001").map(|details| details.notes.len()), Ok(0));
        // A key that exists in another library is not this one.
        assert!(database.details(&dir, "user", "LAB00001").is_err());

        // A .bib linked to the group's collection holds the group's work
        // only, and My Library's link never takes it.
        let group = crate::links::Link { path: "lab.bib".into(), library: "group:4711".into(), collection: Some("SHARED01".into()), subcollections: true };
        let covered: Vec<String> = group.covers(&items, &collections).iter().map(|item| item.id()).collect();
        assert_eq!(covered, ["group:4711:LAB00001"]);
        assert_eq!(group.describe(&collections, &names), "Lab Group / Shared, with subcollections");
        assert_eq!(group.name(&collections, &names), "Shared");
        let mine = crate::links::Link { path: "mine.bib".into(), library: "user".into(), collection: None, subcollections: false };
        assert!(mine.covers(&items, &collections).iter().all(|item| item.library_id() == "user"));
        // The link survives a save and a load, as in a clone of the project.
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        crate::links::save(&project, &[group.clone()]).unwrap();
        assert_eq!(crate::links::load(&project), [group]);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Zotero writes while the add-on reads: every read sees whole items,
    /// never one without its title or author, and never fails.
    #[test]
    fn reads_while_zotero_writes_see_whole_items() {
        for exclusive in [false, true] {
            let dir = scratch(if exclusive { "busy-exclusive" } else { "busy" });
            let db = fixture(&dir);
            if exclusive {
                // As Zotero runs by default: it keeps the database to itself.
                db.execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;").unwrap();
            }
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let writer = {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut written = 0;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        add_item(&db, 1, &format!("NEW{written:05}"), &format!("Title {written}"), &format!("Author{written}"), Some(1));
                        db.execute("UPDATE itemDataValues SET value = value WHERE valueID = 1", []).unwrap();
                        if written % 20 == 0 {
                            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").ok();
                        }
                        written += 1;
                        // Zotero writes when the user does something, not nonstop.
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    written
                })
            };
            let (mut reads, mut failed) = (0, 0);
            let started = Instant::now();
            while started.elapsed() < Duration::from_millis(1500) {
                let items = match read(&dir, Database::items) {
                    Ok(items) => items,
                    // While Zotero holds the file, a read may give up; the app
                    // keeps what it read before and tries again. It may never
                    // return half a write.
                    Err(_) if exclusive => {
                        failed += 1;
                        continue;
                    }
                    Err(error) => panic!("read failed: {error}"),
                };
                for item in &items {
                    assert!(!item.field("title").is_empty(), "{} without its title (exclusive: {exclusive})", item.key);
                    assert!(!item.creators("author").is_empty(), "{} without its author (exclusive: {exclusive})", item.key);
                }
                reads += 1;
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let written = writer.join().unwrap();
            assert!(reads > 10 && written > 10 && failed <= reads, "reads {reads}, failed {failed}, writes {written}");
            std::fs::remove_dir_all(&dir).ok();
        }
    }
}
