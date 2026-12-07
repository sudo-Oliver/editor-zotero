//! A Zotero item as its API writes it, and the BibLaTeX entry made from it.
//! The entry is data only: the project's style decides how it looks, and the
//! editor turns BibLaTeX field names into BibTeX ones when the project uses
//! BibTeX.

use serde::Deserialize;
use serde_json::Value;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Item {
    pub key: String,
    pub version: u64,
    pub library: Library,
    pub data: Value,
    pub meta: Value,
    pub links: Value,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Library {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: u64,
    pub name: String,
}

impl Item {
    /// `user`, or `group:<id>` for a group library.
    pub fn library_id(&self) -> String {
        if self.library.kind == "group" { format!("group:{}", self.library.id) } else { "user".to_string() }
    }

    /// Stable across syncs and sources: `user:ABCD1234`, `group:42:ABCD1234`.
    pub fn id(&self) -> String {
        format!("{}:{}", self.library_id(), self.key)
    }

    /// The keys of the collections the item is in.
    pub fn collections(&self) -> Vec<&str> {
        self.data.get("collections").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect()
    }

    pub fn field(&self, name: &str) -> &str {
        self.data.get(name).and_then(Value::as_str).unwrap_or("")
    }

    pub fn kind(&self) -> &str {
        self.field("itemType")
    }

    /// The key of the item's best attachment, its PDF most often. For opening it, next.
    #[allow(dead_code)]
    pub fn attachment_key(&self) -> Option<String> {
        let href = self.links.get("attachment")?.get("href")?.as_str()?;
        Some(href.rsplit('/').next()?.to_string()).filter(|key| !key.is_empty())
    }

    /// Notes and attachments are no sources to cite.
    pub fn citable(&self) -> bool {
        !matches!(self.kind(), "note" | "attachment" | "annotation" | "")
    }

    /// The key Zotero keeps for citing, from its own field or from
    /// `Citation Key: …` in Extra, as Better BibTeX and older setups write it.
    /// A key BibTeX cannot read (space, comma, brace, `%`, `#`, quote) is
    /// none: the editor makes one instead.
    pub fn citation_key(&self) -> Option<String> {
        let valid = |key: &str| !key.is_empty() && !key.contains(|ch: char| ch.is_whitespace() || matches!(ch, ',' | '{' | '}' | '%' | '#' | '"' | '\\' | '~' | '(' | ')' | '='));
        let own = self.field("citationKey").trim();
        if !own.is_empty() {
            return valid(own).then(|| own.to_string());
        }
        self.field("extra").lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            (name.trim().eq_ignore_ascii_case("citation key")).then(|| value.trim().to_string()).filter(|key| valid(key))
        })
    }

    pub fn creators(&self, role: &str) -> Vec<String> {
        self.data
            .get("creators")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|creator| creator.get("creatorType").and_then(Value::as_str) == Some(role))
            .filter_map(|creator| {
                let text = |name: &str| creator.get(name).and_then(Value::as_str).unwrap_or("").trim().to_string();
                let (last, first, single) = (text("lastName"), text("firstName"), text("name"));
                match (last.is_empty(), single.is_empty()) {
                    // An institution: braces keep it one name.
                    (true, false) => Some(format!("{{{}}}", escape(&single))),
                    (false, _) if first.is_empty() => Some(escape(&last)),
                    (false, _) => Some(format!("{}, {}", escape(&last), escape(&first))),
                    _ => None,
                }
            })
            .collect()
    }

    /// The DOI without `https://doi.org/`, from its field or from Extra.
    pub fn doi(&self) -> String {
        let own = doi(self.field("DOI"));
        if own.is_empty() { extra_doi(self.field("extra")) } else { own.to_string() }
    }

    /// `Müller`, `Müller and Kim` or `Müller et al.`, the same from every
    /// source (Zotero's own summary follows its language).
    pub fn creator_summary(&self) -> String {
        let names = |role: &str| -> Vec<String> {
            self.data
                .get("creators")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|creator| creator.get("creatorType").and_then(Value::as_str) == Some(role))
                .map(|creator| creator.get("lastName").or_else(|| creator.get("name")).and_then(Value::as_str).unwrap_or("").trim().to_string())
                .filter(|name| !name.is_empty())
                .collect()
        };
        let mut people = names("author");
        if people.is_empty() {
            people = names("editor");
        }
        match people.as_slice() {
            [] => String::new(),
            [one] => one.clone(),
            [one, two] => format!("{one} and {two}"),
            [one, ..] => format!("{one} et al."),
        }
    }

    /// The year as four digits, from `parsedDate` or the date itself.
    pub fn year(&self) -> String {
        let parsed = self.meta.get("parsedDate").and_then(Value::as_str).unwrap_or("");
        let source = if parsed.is_empty() { self.field("date") } else { parsed };
        let year: String = source.chars().skip_while(|ch| !ch.is_ascii_digit()).take_while(char::is_ascii_digit).collect();
        // Zotero writes `0000` for a date without a year.
        if year.len() == 4 && year != "0000" { year } else { String::new() }
    }

    /// `Kim 2020. Data and Its Discontents. Journal`, beside the key in the picker.
    pub fn detail(&self) -> String {
        let mut detail = self.creator_summary();
        let year = self.year();
        if !year.is_empty() {
            if !detail.is_empty() {
                detail.push(' ');
            }
            detail.push_str(&year);
        }
        for part in [self.field("title"), self.field("publicationTitle")] {
            let part = plain(part);
            let part = part.trim().trim_end_matches('.');
            if !part.is_empty() {
                if !detail.is_empty() {
                    detail.push_str(if detail.ends_with('.') { " " } else { ". " });
                }
                detail.push_str(part);
            }
        }
        detail
    }

    /// The entry as BibLaTeX, under `key`.
    pub fn biblatex(&self, key: &str) -> String {
        let kind = entry_type(self.kind(), self.field("thesisType"));
        let mut fields: Vec<(&str, String)> = Vec::new();
        let mut push = |name: &'static str, value: String| {
            if !value.trim().is_empty() {
                fields.push((name, value));
            }
        };
        let authors = self.creators("author");
        let editors = self.creators("editor");
        let (authors, editors) = match (authors.is_empty(), self.kind()) {
            // A book without author but with editors is a collection.
            (true, _) => (self.creators("artist").into_iter().chain(self.creators("presenter")).chain(self.creators("programmer")).collect(), editors),
            _ => (authors, editors),
        };
        push("author", authors.join(" and "));
        push("editor", editors.join(" and "));
        push("translator", self.creators("translator").join(" and "));
        push("title", protect(&escape(self.field("title"))));
        push("shorttitle", protect(&escape(self.field("shortTitle"))));
        match self.kind() {
            "journalArticle" | "magazineArticle" | "newspaperArticle" => push("journaltitle", escape(self.field("publicationTitle"))),
            "bookSection" | "encyclopediaArticle" | "dictionaryEntry" => push("booktitle", escape(self.field("bookTitle").or_else(self.field("encyclopediaTitle")).or_else(self.field("dictionaryTitle")))),
            "conferencePaper" => {
                push("booktitle", escape(self.field("proceedingsTitle")));
                push("eventtitle", escape(self.field("conferenceName")));
            }
            "webpage" | "blogPost" | "forumPost" => push("organization", escape(self.field("websiteTitle").or_else(self.field("blogTitle")).or_else(self.field("forumTitle")))),
            _ => {}
        }
        push("date", date(self.meta.get("parsedDate").and_then(Value::as_str).unwrap_or(self.field("date"))));
        push("volume", escape(self.field("volume")));
        push("number", escape(self.field("issue").or_else(self.field("reportNumber")).or_else(self.field("number"))));
        push("pages", self.field("pages").replace(['–', '—'], "--").replace('-', "--").replace("----", "--"));
        push("edition", escape(self.field("edition")));
        push("series", escape(self.field("series")));
        push("publisher", escape(self.field("publisher")));
        push("location", escape(self.field("place")));
        if matches!(kind, "thesis" | "report") {
            push("institution", escape(self.field("university").or_else(self.field("institution"))));
            push("type", escape(self.field("thesisType").or_else(self.field("reportType"))));
        }
        push("isbn", first_number(self.field("ISBN")));
        push("issn", first_number(self.field("ISSN")));
        push("doi", self.doi());
        push("url", self.field("url").to_string());
        push("urldate", self.field("accessDate").chars().take(10).collect());
        push("langid", langid(self.field("language")));
        let width = fields.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
        let mut out = format!("@{kind}{{{key},\n");
        for (name, value) in &fields {
            out.push_str(&format!("  {name:width$} = {{{value}}},\n"));
        }
        out.push_str("}\n");
        out
    }
}

trait OrElse<'a> {
    fn or_else(self, other: &'a str) -> &'a str;
}

impl<'a> OrElse<'a> for &'a str {
    fn or_else(self, other: &'a str) -> &'a str {
        if self.trim().is_empty() { other } else { self }
    }
}

fn entry_type(kind: &str, thesis: &str) -> &'static str {
    match kind {
        "journalArticle" | "magazineArticle" | "newspaperArticle" => "article",
        "book" => "book",
        "bookSection" => "incollection",
        "conferencePaper" => "inproceedings",
        "thesis" if thesis.to_lowercase().contains("master") => "thesis",
        "thesis" => "thesis",
        "report" => "report",
        "webpage" | "blogPost" | "forumPost" => "online",
        "patent" => "patent",
        "encyclopediaArticle" | "dictionaryEntry" => "inreference",
        "manuscript" => "unpublished",
        "computerProgram" => "software",
        "dataset" => "dataset",
        "preprint" => "online",
        _ => "misc",
    }
}

/// `2024-03-05`, `2024-03` or `2024` from Zotero's `parsedDate`.
fn date(text: &str) -> String {
    let parts: Vec<&str> = text.split('-').filter(|part| part.chars().all(|ch| ch.is_ascii_digit()) && !part.is_empty() && *part != "00").collect();
    match parts.as_slice() {
        [year, ..] if *year == "0000" => String::new(),
        [year, rest @ ..] if year.len() == 4 => std::iter::once(*year).chain(rest.iter().take(2).copied()).collect::<Vec<_>>().join("-"),
        _ => {
            let year: String = text.chars().skip_while(|ch| !ch.is_ascii_digit()).take_while(char::is_ascii_digit).collect();
            if year.len() == 4 && year != "0000" { year } else { String::new() }
        }
    }
}

fn doi(text: &str) -> &str {
    let text = text.trim();
    ["https://doi.org/", "http://doi.org/", "https://dx.doi.org/", "doi:"].iter().fold(text, |text, prefix| text.strip_prefix(prefix).unwrap_or(text))
}

fn extra_doi(extra: &str) -> String {
    extra.lines().find_map(|line| line.strip_prefix("DOI:").map(|doi| doi.trim().to_string())).unwrap_or_default()
}

fn langid(language: &str) -> String {
    let language = language.trim().to_lowercase();
    let name = match language.split(['-', '_']).next().unwrap_or("") {
        "en" | "english" => "english",
        "de" | "german" | "deutsch" => "ngerman",
        "fr" | "french" => "french",
        "es" | "spanish" => "spanish",
        "it" | "italian" => "italian",
        "nl" | "dutch" => "dutch",
        "pt" | "portuguese" => "portuguese",
        _ => "",
    };
    name.to_string()
}

/// Braces around words whose case is part of them, such as `LLM`, `GraphRAG`
/// or `iPhone`, so that styles that lowercase titles (APA, Chicago) keep it.
pub fn protect(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        let capitals_after_first = word.chars().skip(1).any(char::is_uppercase);
        if capitals_after_first && !word.starts_with('\\') {
            out.push('{');
            out.push_str(word);
            out.push('}');
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    // Inside braces or math the case is safe already.
    let (mut depth, mut math) = (0usize, false);
    for ch in text.chars() {
        if (ch.is_alphanumeric() || ch == '\\') && depth == 0 && !math {
            word.push(ch);
        } else {
            flush(&mut word, &mut out);
            match ch {
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                '$' if !out.ends_with('\\') => math = !math,
                _ => {}
            }
            out.push(ch);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// The first of several numbers in one field. Zotero keeps the ISBNs of
/// print and e-book together ("978-3-642-30514-6 978-3-642-30515-3"), and
/// biber takes only one.
pub fn first_number(text: &str) -> String {
    text.split(|ch: char| ch.is_whitespace() || ch == ',' || ch == ';').find(|part| !part.is_empty()).unwrap_or("").to_string()
}

/// Zotero's rich text without its markup (`<i>`, `<b>`, `<sub>`, `<sup>`,
/// `<span class="nocase">`) and without pictographs such as emoji, which
/// pdfLaTeX cannot typeset: a title with one would break the build.
pub fn plain(text: &str) -> String {
    const TAGS: [&str; 10] = ["<i>", "</i>", "<b>", "</b>", "<sub>", "</sub>", "<sup>", "</sup>", "<span class=\"nocase\">", "</span>"];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    'outer: while let Some(ch) = rest.chars().next() {
        if ch == '<' {
            for tag in TAGS {
                if rest.starts_with(tag) {
                    rest = &rest[tag.len()..];
                    continue 'outer;
                }
            }
        }
        rest = &rest[ch.len_utf8()..];
        let pictograph = matches!(ch as u32, 0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0xFE00..=0xFE0F | 0x200D | 0xE0020..=0xE007F);
        if !pictograph {
            out.push(ch);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Zotero's "no case change" span, kept as braces that protect its case.
const NOCASE: &str = "<span class=\"nocase\">";
const NOCASE_OPEN: char = '\u{E000}';
const NOCASE_CLOSE: char = '\u{E001}';

/// TeX's special characters made plain text, braces kept balanced. Math
/// such as `$\alpha$` stays math; Zotero's nocase spans become `{...}`.
pub fn escape(text: &str) -> String {
    // Mark nocase spans with private characters, which `plain` keeps.
    let mut marked = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(NOCASE) {
        marked.push_str(&rest[..at]);
        let inner = &rest[at + NOCASE.len()..];
        let end = inner.find("</span>").unwrap_or(inner.len());
        marked.push(NOCASE_OPEN);
        marked.push_str(&inner[..end]);
        marked.push(NOCASE_CLOSE);
        rest = inner.get(end + "</span>".len()..).unwrap_or("");
    }
    marked.push_str(rest);
    let text = plain(&marked);
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        let ch = chars[at];
        at += 1;
        match ch {
            '$' => match math_end(&chars, at) {
                Some(end) => {
                    out.push('$');
                    out.extend(&chars[at..end]);
                    out.push('$');
                    at = end + 1;
                }
                None => out.push_str("\\$"),
            },
            '&' | '%' | '#' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            '{' | '}' => {}
            // An empty span says nothing.
            NOCASE_OPEN if chars.get(at) == Some(&NOCASE_CLOSE) => at += 1,
            NOCASE_OPEN => out.push('{'),
            NOCASE_CLOSE => out.push('}'),
            '\\' => out.push_str("\\textbackslash{}"),
            '~' => out.push_str("\\textasciitilde{}"),
            '^' => out.push_str("\\textasciicircum{}"),
            '\n' | '\r' | '\t' => out.push(' '),
            ch => out.push(ch),
        }
    }
    out
}

/// Where the math that starts at `start` (after a `$`) ends: only clear
/// math with a command, `^` or `_`, braces balanced, so that "$5 and $10"
/// stays text.
fn math_end(chars: &[char], start: usize) -> Option<usize> {
    let end = start + chars[start..].iter().position(|ch| *ch == '$')?;
    let inner = &chars[start..end];
    let mut depth = 0i32;
    for &ch in inner {
        match ch {
            '{' => depth += 1,
            '}' => depth -= 1,
            '%' | NOCASE_OPEN | NOCASE_CLOSE => return None,
            _ => {}
        }
        if depth < 0 {
            return None;
        }
    }
    let clear = inner.iter().any(|ch| matches!(ch, '\\' | '^' | '_'));
    let tight = inner.first().is_some_and(|ch| !ch.is_whitespace()) && inner.last().is_some_and(|ch| !ch.is_whitespace());
    (depth == 0 && clear && tight).then_some(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(json: &str) -> Item {
        serde_json::from_str(json).unwrap()
    }

    const ARTICLE: &str = r#"{"key":"ABCD1234","version":7,"library":{"type":"user","id":0,"name":"My Library"},
        "meta":{"creatorSummary":"Müller and Kim","parsedDate":"2024-03-00"},
        "data":{"itemType":"journalArticle","title":"Data & Its Discontents: 50% of {DNA}","publicationTitle":"Journal of Things",
        "creators":[{"creatorType":"author","firstName":"Anna","lastName":"Müller"},{"creatorType":"author","lastName":"Kim","firstName":"Ji"},{"creatorType":"author","name":"World Health Organization"}],
        "date":"March 2024","volume":"12","issue":"3","pages":"10-20","DOI":"https://doi.org/10.1/abc","language":"en-US","extra":"Citation Key: mueller2024data"}}"#;

    #[test]
    fn an_article_as_biblatex() {
        let item = item(ARTICLE);
        assert_eq!(
            item.biblatex("k"),
            "@article{k,\n  author       = {Müller, Anna and Kim, Ji and {World Health Organization}},\n  title        = {Data \\& Its Discontents: 50\\% of {DNA}},\n  journaltitle = {Journal of Things},\n  date         = {2024-03},\n  volume       = {12},\n  number       = {3},\n  pages        = {10--20},\n  doi          = {10.1/abc},\n  langid       = {english},\n}\n"
        );
        assert_eq!(item.citation_key().as_deref(), Some("mueller2024data"));
        assert_eq!(item.detail(), "Müller et al. 2024. Data & Its Discontents: 50% of {DNA}. Journal of Things");
    }

    #[test]
    fn only_the_first_isbn_goes_into_the_entry() {
        assert_eq!(first_number("978-3-642-30514-6 978-3-642-30515-3"), "978-3-642-30514-6");
        assert_eq!(first_number("2059-5891, 2059-5905"), "2059-5891");
        assert_eq!(first_number(""), "");
    }

    #[test]
    fn rich_text_and_emoji_never_reach_the_bibliography() {
        assert_eq!(escape("Can Language Models Be Too Big? \u{1F99C}"), "Can Language Models Be Too Big?");
        assert_eq!(escape("<i>Review</i>: Knowledge Management"), "Review: Knowledge Management");
        assert_eq!(escape("H<sub>2</sub>O and <span class=\"nocase\">iPhone</span>"), "H2O and {iPhone}");
        assert_eq!(escape("a < b"), "a < b");
        assert_eq!(escape("Müller \u{2764}\u{FE0F} Kim"), "Müller Kim");
    }

    #[test]
    fn titles_keep_the_case_of_acronyms_and_brands() {
        assert_eq!(protect("LLM experimentation with GraphRAG on the iPhone and A Model"), "{LLM} experimentation with {GraphRAG} on the {iPhone} and A Model");
        assert_eq!(protect("50\\% of DNA"), "50\\% of {DNA}");
    }

    #[test]
    fn math_stays_math_and_nocase_keeps_its_case() {
        assert_eq!(escape("The $\\alpha$-helix and $H_2O$"), "The $\\alpha$-helix and $H_2O$");
        assert_eq!(escape("Costs $5 and $10"), "Costs \\$5 and \\$10");
        assert_eq!(escape("Odd $x^{2$ end"), "Odd \\$x\\textasciicircum{}2\\$ end");
        assert_eq!(escape("a\\b"), "a\\textbackslash{}b");
        assert_eq!(protect(&escape("A <span class=\"nocase\">pH</span> test of $\\mathrm{NaCl}$")), "A {pH} test of $\\mathrm{NaCl}$");
        assert_eq!(escape("<span class=\"nocase\"></span>x"), "x");
    }

    #[test]
    fn a_key_bibtex_cannot_read_is_no_key() {
        assert_eq!(item(r#"{"data":{"itemType":"book","citationKey":"kim 2020"}}"#).citation_key(), None);
        assert_eq!(item(r#"{"data":{"itemType":"book","citationKey":"kim,2020"}}"#).citation_key(), None);
        assert_eq!(item(r#"{"data":{"itemType":"book","extra":"Citation Key: a{b}"}}"#).citation_key(), None);
        assert_eq!(item(r#"{"data":{"itemType":"book","citationKey":"kim:2020-a_b"}}"#).citation_key().as_deref(), Some("kim:2020-a_b"));
    }

    #[test]
    fn a_year_of_zeros_is_no_year() {
        assert_eq!(item(r#"{"meta":{"parsedDate":"0000"},"data":{"itemType":"book","date":"0000-00-00 n.d."}}"#).year(), "");
        assert_eq!(date("0000"), "");
    }

    #[test]
    fn notes_are_not_cited_and_years_come_from_the_date() {
        assert!(!item(r#"{"data":{"itemType":"note"}}"#).citable());
        assert_eq!(item(r#"{"data":{"itemType":"book","date":"ca. 1810"}}"#).year(), "1810");
        assert_eq!(date("1999"), "1999");
        assert_eq!(date("2001-05-17"), "2001-05-17");
    }
}
