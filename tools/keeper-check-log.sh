#!/usr/bin/env bash
# tools/keeper-check-log.rs, against the engine the mail server is built with (its Cargo.lock says
# which: REV must follow it). An ordinary process test: no VM, no root.
#
#   tools/keeper-check-log.sh [how many logs]
set -euo pipefail
cd "$(dirname "$0")/.."
REV="${REV:-030a76916dcaa02022b41b98febe41d507e575db}"
W="$(mktemp -d "${TMPDIR:-/var/tmp}/keeper-log.XXXXXX")"
trap 'rm -rf "$W"' EXIT
mkdir "$W/src"
cp tools/keeper-check-log.rs "$W/src/main.rs"
# The function compared is private there.
sed -e 's/^fn run(/pub fn run(/' -e 's/^struct Run /pub struct Run /' -e 's/^    \(end\|unknown\): /    pub \1: /' \
    -e '/^#\[cfg(test)\]/,$d' crates/jkbase-copycheck/src/mail_log.rs >"$W/src/mail_log.rs"
cat >"$W/Cargo.toml" <<TOML
[package]
name = "keeper-log"
version = "0.0.0"
edition = "2024"
[dependencies]
rhypedb-storage = { git = "https://github.com/joeleaver/rhypedb", rev = "$REV" }
bytes = "1"
crc32fast = "1.5"
rand = "0.9"
tempfile = "3"
[workspace]
TOML
CARGO_TARGET_DIR="$W/target" "${CARGO:-cargo}" run --release --quiet --manifest-path "$W/Cargo.toml" -- "${1:-100000}"
