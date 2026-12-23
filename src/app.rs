//! The add-on's state and what it does: the library in the citation menu,
//! bibliographies linked to Zotero, notes and highlights for a
//! source, and its PDF.

use std::{
    collections::{HashMap, HashSet},
    io::{self, Write},
    path::PathBuf,
    time::{Duration, Instant, SystemTime},
};

use addon_api::{
    AddonMessage, CitationEntry, CitationHit, DropdownOption, EventKind, FileBanner, HostMessage, InfoAction, InfoMark, InfoSection, ManagedEntry, Node, Reply,
    Request, SyncReport, Tone,
};

use crate::{
    item::Item,
    links::{self, Link},
    local::{self, Unavailable},
    sqlite::{Collection, Details},
};

#[derive(Default)]
enum Source {
    #[default]
    Starting,
    /// Zotero on this computer, through its local API while it runs.
    Local { version: u64 },
    /// Zotero's database, read directly: Zotero is closed, or runs without
    /// its API, which `api` tells.
    Offline { stamp: Vec<Option<(SystemTime, u64)>>, api: Unavailable },
    Unavailable(Unavailable),
    /// The editor lacks what this add-on needs.
    OldEditor,
}

/// What a request to the editor was for.
enum Pending {
    Sync(String),
    Declare(String),
    /// Only a failure matters.
    Quiet,
}

/// How a linked bibliography stands.
#[derive(Default)]
struct LinkState {
    report: Option<SyncReport>,
    synced: Option<SystemTime>,
    error: Option<String>,
}

/// The "From Zotero" dialog while it is open.
struct Dialog {
    /// What the source list offers: library, collection.
    choices: Vec<(String, Option<String>)>,
    choice: usize,
    subcollections: bool,
    declare: bool,
    error: Option<String>,
}

/// While links exist, Zotero is asked this often whether something changed:
/// one small request or a look at file times.
pub const LINKED_POLL: Duration = Duration::from_secs(3);
pub const IDLE_POLL: Duration = Duration::from_secs(60);
/// How often a link that could not sync tries again without a save.
const RETRY: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct App {
    source: Source,
    items: Vec<Item>,
    collections: Vec<Collection>,
    project: Option<PathBuf>,
    features: Vec<String>,
    /// What the user last picked, for the panel.
    last_cited: Option<String>,
    /// The key each work has in the citation menu, by item id; every copy
    /// of a work leads to the one row of its work.
    offered: HashMap<String, String>,
    /// Zotero's data folder, when it is on this computer.
    data_dir: Option<PathBuf>,
    /// The indexed text of attachments, by attachment key, for snippets.
    full_texts: HashMap<String, String>,
    links: Vec<Link>,
    link_states: HashMap<String, LinkState>,
    dialog: Option<Dialog>,
    next_id: u64,
    pending: HashMap<u64, Pending>,
    /// The PDF of each source the user looked at, by the key they looked at.
    pdfs: HashMap<String, PathBuf>,
    /// Where Zotero shows each source the user looked at, by that key.
    selects: HashMap<String, String>,
    /// The names of group libraries, by `group:<id>`.
    library_names: HashMap<String, String>,
    /// The line the editor shows above each linked bibliography, as last sent.
    banners: HashMap<String, FileBanner>,
    last_poll: Option<Instant>,
    /// When links that could not sync last tried again.
    last_retry: Option<Instant>,
    /// Notes and other items the local API lists but nobody cites, by version.
    skipped: HashMap<String, u64>,
}

/// How many full-text hits a query gets, and how many of them a snippet.
const HITS: usize = 50;
const SNIPPETS: usize = 8;
const SNIPPET_CHARS: usize = 70;
/// How much of notes and highlights the editor shows.
const INFO_CHARS: usize = 1200;
const ANNOTATIONS: usize = 12;

/// `… the effect of noise on …` around the first place `query` occurs.
fn snippet(text: &str, query: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let wanted = query.to_lowercase();
    let at = lower.find(&wanted).or_else(|| wanted.split_whitespace().find_map(|word| lower.find(word)))?;
    // Byte positions of the lowercase text match the original for most text;
    // step to char boundaries to be safe.
    let at = (0..=at.min(text.len())).rev().find(|index| text.is_char_boundary(*index))?;
    let start = text[..at].char_indices().rev().nth(SNIPPET_CHARS / 2).map_or(0, |(index, _)| index);
    let end = text[at..].char_indices().nth(SNIPPET_CHARS).map_or(text.len(), |(index, _)| at + index);
    let middle: String = text[start..end].split_whitespace().collect::<Vec<_>>().join(" ");
    Some(format!("{}{middle}{}", if start > 0 { "… " } else { "" }, if end < text.len() { " …" } else { "" }))
}

fn shorten(text: &str, chars: usize) -> String {
    match text.char_indices().nth(chars) {
        Some((at, _)) => format!("{} …", text[..at].trim_end()),
        None => text.to_string(),
    }
}

fn send(message: &AddonMessage) {
    let mut out = io::stdout().lock();
    if let Ok(line) = serde_json::to_string(message) {
        writeln!(out, "{line}").ok();
        out.flush().ok();
    }
}

fn text(text: impl Into<String>, muted: bool) -> Node {
    Node::Text { id: None, text: text.into(), muted }
}

fn button(id: &str, label: &str, primary: bool) -> Node {
    Node::Button { id: id.to_string(), label: label.to_string(), primary, enabled: true, submits: None }
}

/// Keys that `% source:` lines in a bibliography name, by the key below them.
fn sources_in(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut id: Option<String> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("% source: zotero:") {
            id = rest.split_whitespace().next().map(str::to_string);
        } else if let Some(rest) = line.trim_start().strip_prefix('@')
            && let (Some(id), Some(key)) = (id.take(), rest.split_once(['{', '(']).map(|(_, rest)| rest.split(',').next().unwrap_or("").trim().to_string()))
        {
            out.insert(key, id);
        }
    }
    out
}

impl App {
    /// How long the main loop may wait before `poll`.
    pub fn poll_interval(&self) -> Duration {
        // Without a library, looking for one each minute is enough.
        if self.links.is_empty() || matches!(self.source, Source::Unavailable(_)) { IDLE_POLL } else { LINKED_POLL }
    }

    fn has(&self, feature: &str) -> bool {
        self.features.iter().any(|known| known == feature)
    }

    pub fn handle(&mut self, message: HostMessage) {
        match message {
            HostMessage::Init { project, features, .. } => {
                self.project = project.map(PathBuf::from);
                self.features = features;
                if !self.has("bib_write") {
                    self.source = Source::OldEditor;
                    return self.show();
                }
                let mut events = vec![EventKind::Saved, EventKind::Project];
                if self.has("cite_query") {
                    events.push(EventKind::CitationQuery);
                }
                if self.has("cite_info") {
                    events.push(EventKind::CitationFocus);
                }
                send(&AddonMessage::Subscribe { events });
                self.links = self.project.as_deref().map(links::load).unwrap_or_default();
                self.connect();
            }
            HostMessage::Reply { id, result } => self.replied(id, result),
            HostMessage::Command { id, .. } if id == "from-zotero" => self.open_dialog(),
            HostMessage::Click { id } => self.clicked(&id),
            HostMessage::Select { id, selected } if id == "source" => {
                if let Some(dialog) = &mut self.dialog {
                    dialog.choice = selected;
                }
                // The host draws the choice it is sent, so send it back.
                self.show_dialog();
            }
            HostMessage::Submit { id, text } if id == "create" => self.create(text.trim()),
            HostMessage::DialogClosed => self.dialog = None,
            HostMessage::CitationPicked { key, cited } => {
                self.last_cited = Some(cited.unwrap_or(key));
                self.show();
            }
            HostMessage::CitationQuery { query } => self.search(&query),
            HostMessage::CitationFocus { key, doi, title } => self.focus(&key, &doi, &title),
            HostMessage::CitationAction { key, id } if id == "open_pdf" => {
                if let Some(path) = self.pdfs.get(&key).cloned() {
                    self.request(Request::OpenPdf { path: path.to_string_lossy().into_owned(), page: None }, Pending::Quiet);
                }
            }
            HostMessage::CitationAction { key, id } if id == "show" => {
                if let Some(url) = self.selects.get(&key).cloned() {
                    self.request(Request::OpenUrl { url }, Pending::Quiet);
                }
            }
            HostMessage::BannerAction { path, id } => match id.as_str() {
                "sync" => self.clicked(&format!("sync:{path}")),
                "unlink" => self.clicked(&format!("unlink:{path}")),
                "show" => {
                    if let Some(link) = self.links.iter().find(|link| link.path == path) {
                        let url = links::select_url(&link.library, link.collection.as_deref());
                        self.request(Request::OpenUrl { url }, Pending::Quiet);
                    }
                }
                _ => {}
            },
            // A key the user's own bibliography takes or gives back moves
            // between it and the linked ones, so each link syncs again.
            // Windows paths come with `\`; links keep `/`.
            HostMessage::Saved { path } if path.ends_with(".bib") && !self.links.iter().any(|link| link.path == path.replace('\\', "/")) => {
                for link in self.links.clone() {
                    self.sync(&link);
                }
                self.poll();
            }
            HostMessage::Saved { .. } | HostMessage::ProjectOpened { .. } => {
                // A save can be what a waiting link needed.
                self.last_retry = None;
                self.poll();
            }
            _ => {}
        }
    }

    fn request(&mut self, request: Request, pending: Pending) {
        self.next_id += 1;
        self.pending.insert(self.next_id, pending);
        send(&AddonMessage::Request { id: self.next_id, request });
    }

    fn replied(&mut self, id: u64, result: Result<Reply, String>) {
        match (self.pending.remove(&id), result) {
            (Some(Pending::Sync(path)), result) => {
                let state = self.link_states.entry(path.clone()).or_default();
                match result {
                    Ok(Reply::Synced { report }) => {
                        state.report = Some(report);
                        state.synced = Some(SystemTime::now());
                        state.error = None;
                    }
                    Ok(_) => {}
                    Err(error) => state.error = Some(error),
                }
                self.banner(&path);
                self.show();
            }
            (Some(Pending::Declare(path)), Err(error)) => {
                self.link_states.entry(path).or_default().error = Some(error);
                self.show();
            }
            (Some(Pending::Quiet), Err(error)) => send(&AddonMessage::Notify { text: error, tone: Tone::Warning }),
            _ => {}
        }
    }

    fn clicked(&mut self, id: &str) {
        match id {
            "reload" => self.connect(),
            "new-bib" => self.open_dialog(),
            "cancel" => {
                self.dialog = None;
                send(&AddonMessage::SetDialog { view: None });
            }
            "subcollections" | "declare" => {
                if let Some(dialog) = &mut self.dialog {
                    if id == "subcollections" {
                        dialog.subcollections = !dialog.subcollections;
                    } else {
                        dialog.declare = !dialog.declare;
                    }
                }
                self.show_dialog();
            }
            _ => {
                if let Some(path) = id.strip_prefix("sync:") {
                    let path = path.to_string();
                    if let Some(link) = self.links.iter().find(|link| link.path == path).cloned() {
                        self.sync(&link);
                    }
                } else if let Some(path) = id.strip_prefix("unlink:") {
                    self.links.retain(|link| link.path != path);
                    self.link_states.remove(path);
                    self.banners.remove(path);
                    if self.has("file_banner") {
                        send(&AddonMessage::SetFileBanner { path: path.to_string(), banner: None });
                    }
                    self.save_links();
                    self.show();
                }
            }
        }
    }

    /// Reads the whole library again and offers it: through Zotero while it
    /// runs with its API, else straight from its database. Linked
    /// bibliographies follow.
    fn connect(&mut self) {
        if matches!(self.source, Source::Unavailable(_) | Source::Starting) {
            self.source = Source::Starting;
            self.show();
        }
        self.data_dir = crate::sqlite::data_dir();
        let api = local::check();
        // Read through Zotero before: only what changed since, a few small
        // requests instead of the whole library.
        let known = matches!(self.source, Source::Local { .. }) && !self.items.is_empty();
        let through_api = api.clone().and_then(|()| {
            let (items, version) = if known {
                let mut items = std::mem::take(&mut self.items);
                let result = local::update(&mut items, &mut self.skipped);
                match result {
                    Ok(version) => (items, version),
                    Err(_) => local::all_items().map_err(Unavailable::Failed)?,
                }
            } else {
                local::all_items().map_err(Unavailable::Failed)?
            };
            let collections = local::collections().map_err(Unavailable::Failed)?;
            Ok((items, collections, version))
        });
        self.source = match through_api {
            Ok((items, collections, version)) => {
                self.items = items;
                self.collections = collections;
                Source::Local { version }
            }
            Err(why) => {
                let read = self.data_dir.clone().map(|dir| {
                    // Taken before reading, so that a change while reading is read again.
                    let stamp = crate::sqlite::stamp(&dir);
                    crate::sqlite::read(&dir, |database| Ok((database.items()?, database.collections()?))).map(|read| (stamp, read))
                });
                match read {
                    Some(Ok((stamp, (items, collections)))) => {
                        self.items = items;
                        self.collections = collections;
                        Source::Offline { stamp, api: api.clone().err().unwrap_or(Unavailable::NotRunning) }
                    }
                    // A read that failed while Zotero writes keeps what was
                    // read before; the next poll tries again.
                    Some(Err(_)) if matches!(self.source, Source::Offline { .. }) && !self.items.is_empty() => {
                        if let Source::Offline { stamp, .. } = &mut self.source {
                            stamp.clear();
                        }
                        return;
                    }
                    Some(Err(error)) => {
                        self.items.clear();
                        Source::Unavailable(Unavailable::Failed(error))
                    }
                    None => {
                        self.items.clear();
                        Source::Unavailable(why)
                    }
                }
            }
        };
        self.library_names = self.items.iter().filter(|item| item.library_id() != "user" && !item.library.name.is_empty()).map(|item| (item.library_id(), item.library.name.clone())).collect();
        self.offer();
        self.pdfs.clear();
        self.selects.clear();
        if matches!(self.source, Source::Local { .. } | Source::Offline { .. }) {
            for link in self.links.clone() {
                self.sync(&link);
            }
        }
        for path in self.links.iter().map(|link| link.path.clone()).collect::<Vec<_>>() {
            self.banner(&path);
        }
        self.show();
    }

    /// Reads the library again when Zotero changed it since. One small
    /// request, or a look at the database's file times, and nothing more.
    pub fn poll(&mut self) {
        self.last_poll = Some(Instant::now());
        for link in self.links.clone() {
            self.deleted(&link);
        }
        // A sync the editor could not do yet, such as while it still reads
        // the bibliography or the file has unsaved changes, comes again.
        // Not every 3 s: after a save, else twice a minute.
        let retry = self.last_retry.is_none_or(|last| last.elapsed() >= RETRY);
        let waiting: Vec<Link> = if retry { self.links.iter().filter(|link| self.link_states.get(&link.path).is_some_and(|state| state.error.is_some())).cloned().collect() } else { Vec::new() };
        if !waiting.is_empty() {
            self.last_retry = Some(Instant::now());
        }
        if matches!(self.source, Source::Local { .. } | Source::Offline { .. }) {
            for link in &waiting {
                self.sync(link);
            }
        }
        match &self.source {
            Source::Local { version } => match local::version_after(*version) {
                Ok(None) => {}
                Ok(Some(_)) | Err(_) => self.connect(),
            },
            Source::Offline { stamp, .. } => {
                let changed = self.data_dir.as_deref().is_some_and(|dir| crate::sqlite::stamp(dir) != *stamp);
                // Zotero started with its API: that sees changes at once.
                if changed || local::check().is_ok() {
                    self.connect();
                }
            }
            Source::Unavailable(_) if local::check().is_ok() || crate::sqlite::data_dir().is_some() => self.connect(),
            _ => {}
        }
    }

    /// A linked file that was written once and is gone now, as after a git
    /// branch switch or with a cloud folder offline. The link stays and the
    /// file is not made again: it fills once the file is back. Only Unlink
    /// ends a link.
    fn deleted(&mut self, link: &Link) -> bool {
        let Some(project) = &self.project else {
            return false;
        };
        let state = project.join(".editor/managed").join(format!("{}.json", link.path.replace(['/', '\\'], "_")));
        let missing = !project.join(&link.path).exists() && state.exists();
        let entry = self.link_states.entry(link.path.clone()).or_default();
        let note = format!("{} is missing. The link stays, and the file fills again when it is back.", link.path);
        if missing && entry.error.as_deref() != Some(note.as_str()) {
            entry.error = Some(note);
            self.show();
        } else if !missing && entry.error.as_deref() == Some(note.as_str()) {
            // Back, as after switching the git branch back: fill it now.
            self.last_retry = None;
        }
        missing
    }

    /// Whether the main loop should poll now, also while messages keep coming.
    pub fn poll_due(&self) -> bool {
        self.last_poll.is_none_or(|last| last.elapsed() >= self.poll_interval())
    }

    /// Sources whose PDF text or notes hold `query`, best first, with where
    /// it is in the PDF for the best ones.
    fn search(&mut self, query: &str) {
        let found = match &self.source {
            Source::Local { .. } => local::search_everything(query, HITS),
            Source::Offline { .. } => match self.data_dir.as_deref().map(crate::sqlite::Database::open) {
                Some(Ok(database)) => database.search(query, HITS),
                _ => return,
            },
            _ => return,
        };
        let Ok(found) = found else {
            return;
        };
        let mut hits = Vec::new();
        for (rank, (item_id, attachment)) in found.iter().enumerate() {
            let Some(key) = self.offered.get(item_id).cloned() else {
                continue;
            };
            if hits.iter().any(|hit: &CitationHit| hit.key == key) {
                continue;
            }
            let snippet = match attachment {
                Some(attachment) if rank < SNIPPETS => self.pdf_snippet(attachment, query),
                _ => None,
            };
            // A newer editor marks a hit in a PDF with an icon of its own.
            let prefix = if self.has("cite_marks") { "" } else { "PDF: " };
            hits.push(CitationHit { key, snippet: snippet.map(|text| format!("{prefix}{text}")).unwrap_or_default() });
        }
        send(&AddonMessage::CitationHits { query: query.to_string(), hits });
    }

    /// From the text Zotero keeps beside the file, else through its API.
    fn pdf_snippet(&mut self, attachment: &str, query: &str) -> Option<String> {
        if !self.full_texts.contains_key(attachment) {
            let cached = self.data_dir.as_deref().and_then(|dir| std::fs::read_to_string(dir.join("storage").join(attachment).join(".zotero-ft-cache")).ok());
            let text = cached.or_else(|| local::full_text(attachment).ok().flatten()).unwrap_or_default();
            // Books are megabytes of text: drop all past 32 MB.
            if self.full_texts.values().map(String::len).sum::<usize>() + text.len() > 32 << 20 {
                self.full_texts.clear();
            }
            self.full_texts.insert(attachment.to_string(), text);
        }
        snippet(self.full_texts.get(attachment)?, query)
    }

    /// The item behind a key the user looks at: one this add-on offers, one
    /// a linked bibliography holds, else the work with that DOI or title.
    fn item_for(&self, key: &str, doi: &str, title: &str) -> Option<&Item> {
        let by_id = |id: &str| self.items.iter().find(|item| item.id() == id);
        if let Some(item) = key.strip_prefix("zotero:").and_then(|id| by_id(id).or_else(|| self.offered.iter().find(|(_, offered)| *offered == key).and_then(|(id, _)| by_id(id)))) {
            return Some(item);
        }
        if let Some(item) = self.offered.iter().find(|(_, offered)| offered.as_str() == key).and_then(|(id, _)| by_id(id)) {
            return Some(item);
        }
        if let Some(project) = &self.project {
            for link in &self.links {
                if let Ok(text) = std::fs::read_to_string(project.join(&link.path))
                    && let Some(id) = sources_in(&text).get(key)
                    && let Some(item) = by_id(id)
                {
                    return Some(item);
                }
            }
        }
        let doi = doi.trim().to_lowercase();
        let doi = doi.trim_start_matches("https://doi.org/");
        if !doi.is_empty()
            && let Some(item) = self.items.iter().find(|item| item.doi().to_lowercase() == doi)
        {
            return Some(item);
        }
        let plain = |text: &str| -> String { text.chars().flat_map(char::to_lowercase).filter(|ch| ch.is_alphanumeric()).collect() };
        let title = plain(title);
        (title.len() >= 12).then(|| self.items.iter().find(|item| plain(item.field("title")) == title)).flatten()
    }

    /// Notes, highlights and the PDF of what the user looks at.
    fn focus(&mut self, key: &str, doi: &str, title: &str) {
        let Some(item) = self.item_for(key, doi, title).cloned() else {
            send(&AddonMessage::CitationInfo { key: key.to_string(), sections: Vec::new(), actions: Vec::new() });
            return;
        };
        let local = matches!(self.source, Source::Local { .. });
        let details: Details = match &self.data_dir {
            // A running Zotero may hold its database locked; its local API
            // knows the same then.
            Some(dir) => crate::sqlite::read(dir, |database| database.details(dir, &item.library_id(), &item.key))
                .or_else(|error| if local { local::details(&item.library_id(), &item.key) } else { Err(error) }),
            None if local => local::details(&item.library_id(), &item.key),
            None => Ok(Details::default()),
        }
        .unwrap_or_default();
        let mut sections = Vec::new();
        if !details.notes.is_empty() {
            sections.push(InfoSection { title: "Notes".to_string(), text: shorten(&details.notes.join("\n\n"), INFO_CHARS), marks: Vec::new() });
        }
        if !details.annotations.is_empty() && self.has("cite_marks") {
            // As Zotero's annotation sidebar: each with its color, page and comment.
            let marks = details
                .annotations
                .iter()
                .take(ANNOTATIONS)
                .map(|annotation| InfoMark {
                    text: shorten(annotation.text.trim(), 240),
                    comment: shorten(annotation.comment.trim(), 160),
                    page: annotation.page.clone(),
                    color: annotation.color.clone(),
                })
                .collect::<Vec<_>>();
            let more = details.annotations.len().saturating_sub(ANNOTATIONS);
            let title = if more > 0 { format!("Annotations ({})", details.annotations.len()) } else { "Annotations".to_string() };
            sections.push(InfoSection { title, text: String::new(), marks });
        } else if !details.annotations.is_empty() {
            let lines: Vec<String> = details
                .annotations
                .iter()
                .take(ANNOTATIONS)
                .map(|annotation| {
                    let mut line = String::new();
                    if !annotation.page.is_empty() {
                        line.push_str(&format!("p. {}: ", annotation.page));
                    }
                    if !annotation.text.trim().is_empty() {
                        line.push_str(&format!("\u{201c}{}\u{201d}", shorten(annotation.text.trim(), 240)));
                    }
                    if !annotation.comment.trim().is_empty() {
                        line.push_str(&format!(" ({})", shorten(annotation.comment.trim(), 160)));
                    }
                    line
                })
                .collect();
            let more = details.annotations.len().saturating_sub(ANNOTATIONS);
            let title = if more > 0 { format!("Annotations ({})", details.annotations.len()) } else { "Annotations".to_string() };
            sections.push(InfoSection { title, text: lines.join("\n"), marks: Vec::new() });
        }
        let mut actions = Vec::new();
        if let Some(pdf) = details.pdf {
            if self.has("open_pdf") {
                actions.push(InfoAction { id: "open_pdf".to_string(), label: "Open PDF".to_string(), icon: "item-article".to_string() });
            }
            self.pdfs.insert(key.to_string(), pdf);
        }
        if self.has("open_url") {
            actions.push(InfoAction { id: "show".to_string(), label: "Show in Zotero".to_string(), icon: "link".to_string() });
            let base = match item.library_id().strip_prefix("group:") {
                Some(id) => format!("zotero://select/groups/{id}"),
                None => "zotero://select/library".to_string(),
            };
            self.selects.insert(key.to_string(), format!("{base}/items/{}", item.key));
        }
        send(&AddonMessage::CitationInfo { key: key.to_string(), sections, actions });
    }

    /// The library in the citation menu: each work once, with its entry and
    /// what it is, so that the editor shows a work the project has already
    /// as the project's entry, and the key a new one will get.
    fn offer(&mut self) {
        let representatives = crate::dedupe::representatives(&self.items);
        let mut taken: HashSet<String> = HashSet::new();
        let mut offered: HashMap<String, String> = HashMap::new();
        let mut entries = Vec::new();
        for (index, item) in self.items.iter().enumerate() {
            if representatives[index] != index {
                continue;
            }
            // Zotero's own citation key is kept; else the editor makes one.
            let (key, keep_key) = match item.citation_key() {
                Some(key) => (key, true),
                None => (format!("zotero:{}", item.id()), false),
            };
            let mut unique = key.clone();
            let mut number = 2;
            while !taken.insert(unique.clone()) {
                unique = format!("{key}-{number}");
                number += 1;
            }
            offered.insert(item.id(), unique.clone());
            let mut authors = item.creators("author");
            if authors.is_empty() {
                authors = item.creators("editor");
            }
            entries.push(CitationEntry {
                bibtex: Some(item.biblatex(&unique)),
                detail: item.detail(),
                keep_key,
                doi: item.doi(),
                title: item.field("title").to_string(),
                year: item.year(),
                authors: authors.join(" and "),
                item_type: item.kind().to_string(),
                key: unique,
            });
        }
        // Every copy of a work leads to the row of its work, also from the full text.
        for (index, item) in self.items.iter().enumerate() {
            if let Some(key) = offered.get(&self.items[representatives[index]].id()).cloned() {
                offered.insert(item.id(), key);
            }
        }
        self.offered = offered;
        self.full_texts.clear();
        send(&AddonMessage::SetCitations { entries });
    }

    /// Writes what Zotero holds for a link into its bibliography, through the
    /// editor, which keeps the user's edits.
    fn sync(&mut self, link: &Link) {
        if !self.has("bib_sync") {
            return;
        }
        if self.deleted(link) {
            return;
        }
        let covered = link.covers(&self.items, &self.collections);
        let owned: Vec<Item> = covered.into_iter().cloned().collect();
        let representatives = crate::dedupe::representatives(&owned);
        let entries = owned
            .iter()
            .enumerate()
            .filter(|(index, _)| representatives[*index] == *index)
            .map(|(_, item)| {
                let (key, keep_key) = match item.citation_key() {
                    Some(key) => (key, true),
                    None => (item.key.clone(), false),
                };
                ManagedEntry { id: format!("zotero:{}", item.id()), bibtex: item.biblatex(&key), keep_key, doi: item.doi(), title: item.field("title").to_string(), year: item.year() }
            })
            .collect();
        let note = format!("Linked to Zotero ({}). Edit entries here as you like: an entry you change is never overwritten.", link.describe(&self.collections, &self.library_names));
        self.request(Request::SyncManagedBib { path: link.path.clone(), note, entries }, Pending::Sync(link.path.clone()));
    }

    /// Tells the editor what to show above a linked bibliography, when that changed.
    fn banner(&mut self, path: &str) {
        if !self.has("file_banner") {
            return;
        }
        let Some(link) = self.links.iter().find(|link| link.path == path) else {
            return;
        };
        let place = link.name(&self.collections, &self.library_names);
        let available = matches!(self.source, Source::Local { .. } | Source::Offline { .. });
        let (text, tone) = match self.link_states.get(path) {
            _ if !available => (format!("{place}: the Zotero library is not available on this computer."), Tone::Warning),
            Some(LinkState { error: Some(error), .. }) => (format!("{place}: {error}"), Tone::Warning),
            // A clone of the project on a computer whose Zotero lacks some
            // sources yet: the file keeps them, and the user learns why.
            Some(LinkState { report: Some(report), .. }) if !report.not_here.is_empty() => (
                format!("{place} \u{b7} {} not in Zotero on this computer yet: let Zotero sync", match report.not_here.len() {
                    1 => "1 source".to_string(),
                    count => format!("{count} sources"),
                }),
                Tone::Warning,
            ),
            Some(LinkState { report: Some(report), .. }) if !report.changed_since_edit.is_empty() => (
                format!("{place} \u{b7} {} entries \u{b7} changed in Zotero after your edit: {}", report.entries, report.changed_since_edit.join(", ")),
                Tone::Warning,
            ),
            Some(LinkState { report: Some(report), .. }) if !report.elsewhere.is_empty() && !report.elsewhere_in.is_empty() => (
                format!("{place} \u{b7} {} entries \u{b7} {} more in {}", report.entries, report.elsewhere.len(), report.elsewhere_in.join(", ")),
                Tone::Info,
            ),
            Some(LinkState { report: Some(report), .. }) => (format!("{place} \u{b7} {} entries", report.entries), Tone::Info),
            _ => (format!("{place} \u{b7} syncing\u{2026}"), Tone::Info),
        };
        let action = |id: &str, label: &str, icon: &str| InfoAction { id: id.to_string(), label: label.to_string(), icon: icon.to_string() };
        let mut actions = vec![action("sync", "Sync now", "refresh")];
        if self.has("open_url") {
            actions.push(action("show", "Show in Zotero", "link"));
        }
        actions.push(action("unlink", "Unlink", ""));
        let banner = FileBanner { text, tone, actions };
        if self.banners.get(path) != Some(&banner) {
            self.banners.insert(path.to_string(), banner.clone());
            send(&AddonMessage::SetFileBanner { path: path.to_string(), banner: Some(banner) });
        }
    }

    fn save_links(&self) {
        if let Some(project) = &self.project
            && let Err(error) = links::save(project, &self.links)
        {
            send(&AddonMessage::Notify { text: format!("Cannot keep the links to Zotero: {error}"), tone: Tone::Warning });
        }
    }

    fn open_dialog(&mut self) {
        if !matches!(self.source, Source::Local { .. } | Source::Offline { .. }) {
            send(&AddonMessage::Notify { text: "Zotero's library is not available on this computer.".to_string(), tone: Tone::Warning });
            return;
        }
        let mut libraries: Vec<String> = vec!["user".to_string()];
        for item in &self.items {
            let library = item.library_id();
            if !libraries.contains(&library) {
                libraries.push(library);
            }
        }
        let mut choices = Vec::new();
        for library in libraries {
            choices.push((library.clone(), None));
            let mut keys: Vec<(String, String)> = self.collections.iter().filter(|collection| collection.library == library).map(|collection| (links::collection_path(&collection.key, &library, &self.collections), collection.key.clone())).collect();
            keys.sort();
            choices.extend(keys.into_iter().map(|(_, key)| (library.clone(), Some(key))));
        }
        self.dialog = Some(Dialog { choices, choice: 0, subcollections: true, declare: true, error: None });
        self.show_dialog();
    }

    fn show_dialog(&self) {
        let Some(dialog) = &self.dialog else {
            return;
        };
        let options = dialog
            .choices
            .iter()
            .map(|(library, collection)| {
                // Counted as the link would hold them, with or without the collections inside.
                let link = Link { path: String::new(), library: library.clone(), collection: collection.clone(), subcollections: dialog.subcollections };
                let count = link.covers(&self.items, &self.collections).len();
                let label = match collection {
                    None => links::library_name(library, &self.library_names),
                    Some(key) => format!("{} / {}", links::library_name(library, &self.library_names), links::collection_path(key, library, &self.collections)),
                };
                DropdownOption { label, description: format!("{count} sources") }
            })
            .collect();
        let mut children = vec![
            Node::Markdown { id: None, text: "**New bibliography from Zotero**\n\nA `.bib` file that stays in step with Zotero by itself, also while Zotero is closed. You may edit its entries: your changes stay.".to_string() },
            text("File name", true),
            Node::Input { id: "name".to_string(), placeholder: "references.bib".to_string(), value: "references.bib".to_string(), multiline: false },
            text("From", true),
            Node::Dropdown { id: "source".to_string(), options, selected: dialog.choice },
            Node::Check { id: "subcollections".to_string(), label: "Include subcollections".to_string(), checked: dialog.subcollections, indent: 0 },
            Node::Check { id: "declare".to_string(), label: "Add it to the document's bibliography".to_string(), checked: dialog.declare, indent: 0 },
        ];
        if let Some(error) = &dialog.error {
            children.push(Node::Alert { text: error.clone() });
        }
        children.push(Node::Row {
            id: None,
            children: vec![button("cancel", "Cancel", false), Node::Button { id: "create".to_string(), label: "Create".to_string(), primary: true, enabled: true, submits: Some("name".to_string()) }],
        });
        send(&AddonMessage::SetDialog { view: Some(Node::Column { id: None, children }) });
    }

    fn create(&mut self, name: &str) {
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        let name = if name.is_empty() { "references.bib".to_string() } else if name.ends_with(".bib") { name.to_string() } else { format!("{name}.bib") };
        let invalid = name.starts_with('/') || name.contains("..") || name.contains('\\');
        if invalid || self.links.iter().any(|link| link.path == name) {
            dialog.error = Some(if invalid { "Use a name inside the project, such as references.bib or bib/references.bib.".to_string() } else { format!("{name} is linked to Zotero already.") });
            return self.show_dialog();
        }
        if let Some(project) = &self.project
            && let Ok(existing) = std::fs::read_to_string(project.join(&name))
            && !existing.trim().is_empty()
            && !existing.starts_with("% editor:managed")
        {
            dialog.error = Some(format!("{name} exists and is a bibliography of your own. Choose another name."));
            return self.show_dialog();
        }
        let (library, collection) = dialog.choices.get(dialog.choice).cloned().unwrap_or(("user".to_string(), None));
        let link = Link { path: name.clone(), library, subcollections: dialog.subcollections && collection.is_some(), collection };
        let declare = dialog.declare;
        self.dialog = None;
        send(&AddonMessage::SetDialog { view: None });
        self.links.push(link.clone());
        self.save_links();
        self.banner(&name);
        self.sync(&link);
        if declare {
            self.request(Request::DeclareBibliography { path: name.clone() }, Pending::Declare(name));
        }
        self.show();
    }

    fn show(&self) {
        let mut children = Vec::new();
        match &self.source {
            Source::Starting => children.push(text("Reading your Zotero library…", true)),
            Source::OldEditor => children.push(Node::Alert { text: "This add-on needs a newer version of the editor.".to_string() }),
            Source::Local { .. } | Source::Offline { .. } => {
                let how = match self.source {
                    Source::Local { .. } => "Connected to Zotero.",
                    _ => "Read from Zotero's library on this computer; Zotero need not run.",
                };
                children.push(text(format!("{how} {} sources are in the citation menu.", self.offered.values().collect::<HashSet<_>>().len()), false));
                match &self.source {
                    Source::Offline { api: Unavailable::Disabled, .. } => children.push(Node::Markdown {
                        id: None,
                        text: "Changes you make in Zotero show here a few seconds after Zotero saves them. To see them at once, turn on **Allow other applications on this computer to communicate with Zotero** in Zotero under **Settings > Advanced > General**.".to_string(),
                    }),
                    Source::Offline { api: Unavailable::Old, .. } => children.push(text("Zotero 6 shows its changes here a few seconds after it saves them. Zotero 7 or later shows them at once.", true)),
                    _ => {}
                }
                children.push(Node::Markdown {
                    id: None,
                    text: "**How it works**\n\n\
                           1. Type `\\cite{` in LaTeX or `@` in Typst and search your Zotero library by author, title, year, or words inside your PDFs.\n\
                           2. Pick a source: it goes into your bibliography (`.bib`) first, then gets cited. Your citation style and your own entries stay as they are.\n\
                           3. Want a whole collection as a file? **New .bib from Zotero** links one, and it follows Zotero by itself.\n\n\
                           Hover a citation, or look at a source in the menu, to see your notes and highlights from Zotero and open its PDF. \
                           Zotero need not be running.".to_string(),
                });
                if let Some(key) = &self.last_cited {
                    children.push(text(format!("Last cited: {key}"), true));
                }
                children.push(Node::Divider);
                children.push(text("Linked to Zotero", false));
                if self.links.is_empty() {
                    children.push(text("No linked .bib yet. A linked file follows Zotero by itself and keeps the edits you make in it.", true));
                }
                for link in &self.links {
                    let state = self.link_states.get(&link.path);
                    let mut status = link.describe(&self.collections, &self.library_names);
                    match state {
                        Some(LinkState { error: Some(error), .. }) => status = format!("{status}. {error}"),
                        Some(LinkState { report: Some(report), synced: Some(synced), .. }) => {
                            let ago = synced.elapsed().map(|elapsed| elapsed.as_secs()).unwrap_or(0);
                            status = format!("{status}. {} entries, up to date ({ago} s ago).", report.entries);
                        }
                        _ => status = format!("{status}. Syncing…"),
                    }
                    let mut card = vec![text(link.path.clone(), false), text(status, true)];
                    if let Some(report) = state.and_then(|state| state.report.as_ref()) {
                        if !report.kept_edits.is_empty() {
                            card.push(text(format!("Kept your edits: {}.", report.kept_edits.join(", ")), true));
                        }
                        if !report.not_here.is_empty() {
                            card.push(Node::Alert {
                                text: format!(
                                    "Not in Zotero on this computer yet, so kept as they are: {}. Let Zotero sync on this computer (Zotero settings, Sync), and this file updates by itself. Without Zotero sync, add these sources to Zotero here.",
                                    report.not_here.join(", ")
                                ),
                            });
                        }
                        if !report.changed_since_edit.is_empty() {
                            card.push(Node::Alert { text: format!("Changed in Zotero after your edit, so not updated: {}.", report.changed_since_edit.join(", ")) });
                        }
                        if !report.kept_cited.is_empty() {
                            card.push(Node::Alert { text: format!("Gone from Zotero but cited, so kept: {}.", report.kept_cited.join(", ")) });
                        }
                        if !report.elsewhere.is_empty() {
                            card.push(text(elsewhere_note(report), true));
                        }
                    }
                    card.push(Node::Row { id: None, children: vec![button(&format!("sync:{}", link.path), "Sync now", false), button(&format!("unlink:{}", link.path), "Unlink", false)] });
                    children.push(Node::Card { id: None, tone: Tone::default(), children: card });
                }
                children.push(button("new-bib", "New .bib from Zotero…", self.links.is_empty()));
                children.push(Node::Divider);
                children.push(button("reload", "Read the library again", false));
            }
            Source::Unavailable(Unavailable::NotRunning) => {
                children.push(text("No Zotero library on this computer was found. Install Zotero and add sources, and they appear here by themselves.", false));
                children.push(button("reload", "Try again", true));
            }
            Source::Unavailable(Unavailable::Disabled) => {
                children.push(Node::Alert { text: "Zotero runs, but does not let other programs read the library yet.".to_string() });
                children.push(Node::Markdown {
                    id: None,
                    text: "In Zotero, open **Settings > Advanced > General** and turn on **Allow other applications on this computer to communicate with Zotero**.".to_string(),
                });
                children.push(button("reload", "Try again", true));
            }
            Source::Unavailable(Unavailable::Old) => {
                children.push(text("Zotero 6 runs, but its library was not found on this computer. Update to Zotero 7 or later, or close Zotero and choose Try again.", false));
                children.push(button("reload", "Try again", true));
            }
            Source::Unavailable(Unavailable::Failed(error)) => {
                children.push(Node::Alert { text: "Your Zotero library could not be read. Close Zotero and open it again, then choose Try again.".to_string() });
                children.push(button("reload", "Try again", true));
                // For a problem report; most people never need it.
                children.push(text(format!("Details: {error}"), true));
            }
        }
        send(&AddonMessage::SetView { view: Node::Column { id: None, children } });
    }
}

/// Where the sources went that another bibliography of the project holds:
/// a work lives in one file, so it is cited under the key it has there.
fn elsewhere_note(report: &SyncReport) -> String {
    let count = match report.elsewhere.len() {
        1 => "1 source is".to_string(),
        count => format!("{count} sources are"),
    };
    let place = if report.elsewhere_in.is_empty() { "another bibliography of the project".to_string() } else { report.elsewhere_in.join(", ") };
    let keys = if report.elsewhere.len() <= 5 { format!(" ({})", report.elsewhere.join(", ")) } else { String::new() };
    format!("{count} in {place} already{keys}, so not written here twice. Cite them under the keys there.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets_show_the_words_around() {
        let text = "Introduction and some words before it all. Here we measure the effect of noise on sleep in mice over many nights and days and weeks, and more after.";
        assert_eq!(snippet(text, "effect of NOISE").unwrap(), "… before it all. Here we measure the effect of noise on sleep in mice over many nights and days and weeks, …");
        assert_eq!(snippet("Kurz: Lärm stört.", "lärm").unwrap(), "Kurz: Lärm stört.");
        assert!(snippet("nothing", "else").is_none());
    }

    #[test]
    fn a_missing_linked_file_keeps_its_link() {
        let dir = std::env::temp_dir().join(format!("editor-zotero-missing-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".editor/managed")).unwrap();
        std::fs::write(dir.join(".editor/managed/refs.bib.json"), "{}").unwrap();
        let link = Link { path: "refs.bib".to_string(), library: "user".to_string(), ..Link::default() };
        let mut app = App { project: Some(dir.clone()), links: vec![link.clone()], ..App::default() };
        assert!(app.deleted(&link));
        assert_eq!(app.links, std::slice::from_ref(&link));
        assert!(dir.join(".editor/managed/refs.bib.json").exists());
        assert!(app.link_states["refs.bib"].error.as_deref().unwrap().contains("missing"));
        std::fs::write(dir.join("refs.bib"), "").unwrap();
        assert!(!app.deleted(&link));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn source_marks_lead_to_their_keys() {
        let text = "% editor:managed by Zotero.\n\n% source: zotero:user:ABCD1234 0123\n@article{kim2020data,\n  title = {X},\n}\n\n@misc{own,}\n";
        let found = sources_in(text);
        assert_eq!(found.get("kim2020data").map(String::as_str), Some("user:ABCD1234"));
        assert_eq!(found.get("own"), None);
    }
}
