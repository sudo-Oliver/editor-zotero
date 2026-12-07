//! The same work saved twice in Zotero, as happens after two imports: one
//! row in the citation menu, not two that would put it into the
//! bibliography under two keys.

use std::collections::HashMap;

use crate::item::Item;

/// What makes two items the same work: the DOI, else the ISBN, else the
/// title with year and first author. Lowercase letters and digits only.
fn identities(item: &Item) -> Vec<String> {
    let plain = |text: &str| -> String { text.chars().flat_map(char::to_lowercase).filter(|ch| ch.is_alphanumeric()).collect() };
    let mut out = Vec::new();
    let doi = item.field("DOI").trim().to_lowercase();
    let doi = ["https://doi.org/", "http://doi.org/", "https://dx.doi.org/", "doi:"].iter().fold(doi.as_str(), |doi, prefix| doi.strip_prefix(prefix).unwrap_or(doi)).to_string();
    if !doi.is_empty() {
        out.push(format!("doi:{doi}"));
    }
    // A chapter carries the ISBN of its book: only a whole book is its ISBN.
    let isbn: String = crate::item::first_number(item.field("ISBN")).chars().filter(|ch| ch.is_ascii_digit() || *ch == 'X').take(13).collect();
    if isbn.len() >= 10 && item.kind() == "book" {
        out.push(format!("isbn:{isbn}"));
    }
    let title = plain(item.field("title"));
    // Only with authors, and not Zotero's `[No title found]` and the like.
    // "Introduction" by the same editors in two books is two works: the
    // kind, the book or journal and the pages must match too.
    let placeholder = item.field("title").trim_start().starts_with('[');
    if title.len() >= 8 && !placeholder && !item.creator_summary().is_empty() {
        let container = plain(&[item.field("publicationTitle"), item.field("bookTitle"), item.field("proceedingsTitle")].concat());
        out.push(format!("work:{}|{title}|{}|{}|{container}|{}", item.kind(), item.year(), plain(&item.creator_summary()), plain(item.field("pages"))));
    }
    out
}

/// How good an item is as the one row of its work: one with a PDF, then the
/// fuller one, then the older one.
/// The key last, so that the choice never hangs on the order items came in.
fn rank(item: &Item) -> (bool, usize, std::cmp::Reverse<String>, std::cmp::Reverse<String>) {
    let fields = item.data.as_object().map_or(0, |data| data.values().filter(|value| value.as_str().is_some_and(|text| !text.is_empty())).count());
    (item.links.get("attachment").is_some(), fields, std::cmp::Reverse(item.field("dateAdded").to_string()), std::cmp::Reverse(item.id()))
}

fn doi_of(item: &Item) -> String {
    item.doi().to_lowercase()
}

/// For each item, the index of the item that stands for its work.
pub fn representatives(items: &[Item]) -> Vec<usize> {
    // Union-find over items that share any identity. Two groups with
    // different DOIs never join: those are two publications, such as an
    // article printed again in another journal.
    let mut parent: Vec<usize> = (0..items.len()).collect();
    let mut dois: Vec<Option<String>> = items.iter().map(|item| Some(doi_of(item)).filter(|doi| !doi.is_empty())).collect();
    fn root(parent: &mut [usize], mut at: usize) -> usize {
        while parent[at] != at {
            parent[at] = parent[parent[at]];
            at = parent[at];
        }
        at
    }
    // DOIs first, so that a title never ties two DOIs together through a third item.
    let mut order: Vec<(usize, String)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        for identity in identities(item) {
            order.push((index, identity));
        }
    }
    order.sort_by_key(|(_, identity)| !identity.starts_with("doi:"));
    let mut first: HashMap<String, usize> = HashMap::new();
    for (index, identity) in order {
        match first.get(&identity) {
            Some(&other) => {
                let (a, b) = (root(&mut parent, index), root(&mut parent, other));
                if a == b {
                    continue;
                }
                match (&dois[a], &dois[b]) {
                    (Some(left), Some(right)) if left != right => continue,
                    _ => {}
                }
                let doi = dois[a].take().or_else(|| dois[b].take());
                parent[a] = b;
                dois[b] = doi;
            }
            None => {
                first.insert(identity, index);
            }
        }
    }
    let mut best: HashMap<usize, usize> = HashMap::new();
    for index in 0..items.len() {
        let group = root(&mut parent, index);
        let entry = best.entry(group).or_insert(index);
        if rank(&items[index]) > rank(&items[*entry]) {
            *entry = index;
        }
    }
    (0..items.len()).map(|index| best[&root(&mut parent, index)]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(json: &str) -> Item {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn the_same_work_is_one_row_and_the_fuller_one_stands_for_it() {
        let items = vec![
            item(r#"{"key":"A","data":{"itemType":"journalArticle","title":"LLM experimentation","DOI":"10.1/X","dateAdded":"2025-01-01"}}"#),
            item(r#"{"key":"B","links":{"attachment":{"href":"local/P"}},"data":{"itemType":"journalArticle","title":"LLM Experimentation","DOI":"https://doi.org/10.1/x","dateAdded":"2025-02-01"}}"#),
            item(r#"{"key":"C","data":{"itemType":"book","title":"Another book entirely","ISBN":"978-3-16-148410-0"}}"#),
            item(r#"{"key":"D","data":{"itemType":"book","title":"Another Book, Entirely","ISBN":"9783161484100"}}"#),
            item(r#"{"key":"E","data":{"itemType":"book","title":"Short"}}"#),
            item(r#"{"key":"F","data":{"itemType":"book","title":"Short"}}"#),
        ];
        let chosen: Vec<&str> = representatives(&items).into_iter().map(|index| items[index].key.as_str()).collect();
        assert_eq!(chosen, ["B", "B", "C", "C", "E", "F"]);
    }

    #[test]
    fn same_title_but_other_year_or_author_stays_apart() {
        let items = vec![
            item(r#"{"key":"A","meta":{"parsedDate":"2020"},"data":{"itemType":"book","title":"Introduction to Statistics","creators":[{"creatorType":"author","lastName":"Kim"}]}}"#),
            item(r#"{"key":"B","meta":{"parsedDate":"2021"},"data":{"itemType":"book","title":"Introduction to Statistics","creators":[{"creatorType":"author","lastName":"Kim"}]}}"#),
            item(r#"{"key":"C","meta":{"parsedDate":"2020"},"data":{"itemType":"book","title":"Introduction to Statistics","creators":[{"creatorType":"author","lastName":"Lee"}]}}"#),
        ];
        assert_eq!(representatives(&items), [0, 1, 2]);
    }

    #[test]
    fn two_dois_are_two_publications_even_with_one_title() {
        let items = vec![
            item(r#"{"key":"A","meta":{"parsedDate":"2019"},"data":{"itemType":"journalArticle","title":"Industry-scale knowledge graphs","DOI":"10.1145/1","creators":[{"creatorType":"author","lastName":"Noy"}]}}"#),
            item(r#"{"key":"B","meta":{"parsedDate":"2019"},"data":{"itemType":"journalArticle","title":"Industry-scale Knowledge Graphs","DOI":"10.1145/2","creators":[{"creatorType":"author","lastName":"Noy"}]}}"#),
            item(r#"{"key":"C","meta":{"parsedDate":"2019"},"data":{"itemType":"journalArticle","title":"Industry-scale knowledge graphs","creators":[{"creatorType":"author","lastName":"Noy"}]}}"#),
            item(r#"{"key":"D","data":{"itemType":"journalArticle","title":"[No title found]","publicationTitle":"VINE"}}"#),
            item(r#"{"key":"E","data":{"itemType":"journalArticle","title":"[No title found]","publicationTitle":"VINE"}}"#),
        ];
        let chosen = representatives(&items);
        assert_ne!(chosen[0], chosen[1]);
        assert!(chosen[2] == chosen[0] || chosen[2] == chosen[1]);
        assert_eq!((chosen[3], chosen[4]), (3, 4));
    }

    #[test]
    fn chapters_of_one_book_stay_apart() {
        let items = vec![
            item(r#"{"key":"A","meta":{"parsedDate":"2020"},"data":{"itemType":"bookSection","title":"Introduction to the volume","bookTitle":"Handbook A","pages":"1-10","ISBN":"9783161484100","creators":[{"creatorType":"editor","lastName":"Kim"}]}}"#),
            item(r#"{"key":"B","meta":{"parsedDate":"2020"},"data":{"itemType":"bookSection","title":"Methods in practice","bookTitle":"Handbook A","pages":"11-30","ISBN":"9783161484100","creators":[{"creatorType":"author","lastName":"Lee"}]}}"#),
            item(r#"{"key":"C","meta":{"parsedDate":"2020"},"data":{"itemType":"bookSection","title":"Introduction to the volume","bookTitle":"Handbook B","pages":"1-8","creators":[{"creatorType":"editor","lastName":"Kim"}]}}"#),
            item(r#"{"key":"D","meta":{"parsedDate":"2020"},"data":{"itemType":"book","title":"Handbook A","ISBN":"9783161484100","creators":[{"creatorType":"editor","lastName":"Kim"}]}}"#),
        ];
        assert_eq!(representatives(&items), [0, 1, 2, 3]);
    }
}
