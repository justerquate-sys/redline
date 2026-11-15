#!/bin/zsh
# Double-click on macOS, or run from a terminal. Builds the helper with cargo if needed. Its settings (.env) and data
# (.data) live in the checkout's top folder, next to extension/, and git ignores them.
set -eu
cd -- "${0:A:h}"
root="${PWD:h}"
# A helper already installed elsewhere keeps its folder: its settings and transcripts live there.
installed="$(/usr/libexec/PlistBuddy -c 'Print :ProgramArguments:2' "$HOME/Library/LaunchAgents/com.fulltranscript.helper.plist" 2>/dev/null || true)"
if [[ -n "$installed" && -f "$installed/.env" ]]; then
  root="$installed"
fi
# Always build: an earlier build left in target/ would otherwise be installed instead of this checkout's helper.
# (cargo only rebuilds what changed.) A Finder double-click doesn't read the shell profile, so add rustup's folder.
export PATH="$HOME/.cargo/bin:$PATH"
if command -v cargo >/dev/null 2>&1; then
  cargo build --locked --release -p scribe-helper
elif [[ ! -x target/release/scribe-helper ]]; then
  echo "Building the helper needs Rust. Install it from https://rustup.rs, then run this again." >&2
  exit 1
fi
helper="$PWD/target/release/scribe-helper"
exec "$helper" --root "$root" install
