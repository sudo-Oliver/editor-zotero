# editor-zotero

A Zotero add-on for the Editor. It offers your Zotero library in the editor's
citation menu and puts a source you pick into the project's own bibliography,
without touching your citation style, your cite commands or the entries you
have.

- **Zotero need not run.** With Zotero closed it reads Zotero's database
  read-only and without locks; while Zotero runs with "Allow other
  applications on this computer to communicate with Zotero", it uses Zotero's
  local API and sees changes at once.
- **Full text.** A word that is only in a PDF finds the source, with the place
  it was found (Zotero's own full-text index).
- **Each work once.** The same work saved twice in Zotero is one row; a work
  the project has already shows as the project's entry. Two publications with
  different DOIs stay apart.
- **Keys never change.** The menu shows the key a source will get, from the
  project's `citation_key` schema in `.editor.toml`, or Zotero's own citation
  key.

## Build and install for development

```sh
./scripts/dev-install.sh
```

Then run the editor with add-ons: `cargo run -p app --features addons` in the
editor's repo, which must sit beside this one (`../Editor`).

## Checks

```sh
cargo test --release
# Against the Zotero library of this computer (Zotero running with its API):
cargo test --release -- --ignored --nocapture
# Timings on a big library folder:
ZOTERO_FIXTURE=<folder with zotero.sqlite> cargo test --release timings -- --ignored --nocapture
```
