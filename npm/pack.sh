#!/usr/bin/env bash
# Packs the logscan-mcp builds into one npm package. Runs on Linux, so that the files stay executable.
#
#   npm/pack.sh <builds> <output folder>
#
# <builds> holds one folder per Rust target, e.g. <builds>/x86_64-apple-darwin/logscan-mcp.
set -euo pipefail

if [ $# -ne 2 ]; then
  echo "usage: $0 <builds> <output folder>" >&2
  exit 2
fi
builds=$1
output=$(realpath -m "$2")
here=$(cd "$(dirname "$0")" && pwd)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$here/../Cargo.toml")

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

for file in x86_64-pc-windows-msvc/logscan-mcp.exe \
  {x86_64,aarch64}-{apple-darwin,unknown-linux-musl}/logscan-mcp; do
  # Fails when a build is missing, so a release can't leave out a platform unnoticed.
  install -D -m 755 "$builds/$file" "$stage/server/$file"
done
install -D -m 755 "$here/bin/logscan-mcp.js" "$stage/bin/logscan-mcp.js"
install -m 644 "$here/README.md" "$here/../LICENSE" "$stage/"
jq --arg version "$version" '.version = $version' "$here/package.json" > "$stage/package.json"

mkdir -p "$output"
npm pack "$stage" --pack-destination "$output"
