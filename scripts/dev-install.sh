#!/usr/bin/env bash
# Builds the add-on and installs it, turned on, into the editor's add-on
# folder. Run the editor with `cargo run -p app --features addons` to see it.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release
case "$(uname -s)" in
  Darwin) addons="$HOME/Library/Application Support/io.github.sudo-oliver.editor/addons" ;;
  MINGW*|MSYS*|CYGWIN*) addons="$APPDATA/Editor/addons" ;;
  *) addons="${XDG_CONFIG_HOME:-$HOME/.config}/editor/addons" ;;
esac
target="$addons/editor-zotero"
mkdir -p "$target"
program=editor-zotero
[ -f target/release/editor-zotero.exe ] && program=editor-zotero.exe
cp addon.toml icon.svg "target/release/$program" "$target/"
touch "$target/.enabled"
echo "Installed into $target"
