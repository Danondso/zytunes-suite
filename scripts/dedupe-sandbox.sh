#!/usr/bin/env bash
# Try the deduplicator on copies of real albums.
#
#   scripts/dedupe-sandbox.sh <album folder>...   copy albums in, open the TUI
#   scripts/dedupe-sandbox.sh                     reopen the sandbox as it is
#   scripts/dedupe-sandbox.sh --report [flags]    run `zytunes dedupe` there
#   scripts/dedupe-sandbox.sh --reset             delete the sandbox
#
# The albums are only read. HOME and the XDG dirs point into the sandbox, so
# it has its own playlists, play counts, track IDs, config and trash: setting
# music_dir alone would still share the real ones.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
sandbox="$repo/.dedupe-sandbox"

if [[ "${1:-}" == "--reset" ]]; then
    rm -rf -- "$sandbox"
    echo "Deleted $sandbox"
    exit 0
fi

report=false
if [[ "${1:-}" == "--report" ]]; then
    report=true
    shift
else
    for album in "$@"; do
        [[ -d "$album" ]] || { echo "Not a folder: $album" >&2; exit 1; }
        album="$(cd "$album" && pwd)"
        dest="$sandbox/Music/$(basename "$(dirname "$album")")/$(basename "$album")"
        if [[ -e "$dest" ]]; then
            echo "Already in the sandbox (--reset starts over): $dest" >&2
            exit 1
        fi
        mkdir -p "$(dirname "$dest")"
        # Copies, never links: the deduplicator treats a link as one file,
        # and a tag edit through it would reach the original.
        cp -Rp -- "$album" "$dest"
    done
fi
[[ -d "$sandbox/Music" ]] || { echo "Usage: $0 <album folder>..." >&2; exit 1; }

# Build first: cargo and rustup live under the real HOME.
cargo build --release --manifest-path "$repo/Cargo.toml" -p zytunes

run=(env
    -u ZYTUNES_CACHE_DIR
    HOME="$sandbox/home"
    XDG_DATA_HOME="$sandbox/home/.local/share"
    XDG_CONFIG_HOME="$sandbox/home/.config"
    XDG_CACHE_HOME="$sandbox/home/.cache"
    ZYTUNES_MUSIC_DIR="$sandbox/Music")
mkdir -p "$sandbox/home"
target="${CARGO_TARGET_DIR:-$repo/target}/release"
if $report; then
    exec "${run[@]}" "$target/zytunes" dedupe "$@"
fi
if ! [[ -t 0 && -t 1 ]]; then
    echo "The albums are in $sandbox/Music. The TUI needs a terminal:" >&2
    echo "run $0 in one (no arguments reopens the sandbox)." >&2
    exit 1
fi
exec "${run[@]}" "$target/zytunes-tui"
