# Zotero

Cite from your Zotero library while you write LaTeX or Typst. The add-on puts
a source you pick into the project's own bibliography and never touches your
citation style, your cite commands or the entries you have.

## What it does

- **Your library in the citation menu.** Type `\cite{` (or `@` in Typst) and
  search your whole library, also the text of your PDFs. A source the project
  lacks is added to the `.bib` file before its key is cited.
- **A bibliography that keeps in step.** File > New file > From Zotero links a
  `.bib` file to your library, a group or a collection. Changes you make in
  Zotero arrive in the file within seconds. The file stays yours: entries you
  edited or deleted are left as you made them.
- **Notes, highlights and the PDF.** The details of a source show its notes
  and annotations in their Zotero colors, and open its PDF beside your own.
- **Each work once.** The same work saved twice in Zotero shows once. Keys
  never change once given.

## What it needs

Zotero 7 on this computer. Zotero need not run: when it is closed, the add-on
reads its database without changing anything. When Zotero runs with "Allow
other applications on this computer to communicate with Zotero" (Settings >
Advanced), changes show at once.

## Privacy

No account and no internet. The add-on reads your Zotero data on this
computer and nothing leaves it.

## Moving a project to another computer

The links live in the project (`.editor/zotero.json`), so a project in git
keeps them. On a computer whose Zotero has not synced yet, the file stays as
it is and says which sources are missing there.

## For developers

### Build and install for development

```sh
./scripts/dev-install.sh
```

Then run the editor with add-ons: `cargo run -p app --features addons` in the
editor's repo, which must sit beside this one (`../Editor`).

### Checks

```sh
cargo test --release
# Against the Zotero library of this computer (Zotero running with its API):
cargo test --release -- --ignored --nocapture
# Timings on a big library folder:
ZOTERO_FIXTURE=<folder with zotero.sqlite> cargo test --release timings -- --ignored --nocapture
```
