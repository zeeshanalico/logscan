#!/usr/bin/env bash
# Packs the logscan-mcp builds into one MCP bundle, which the Claude Code plugin downloads. Runs on Linux.
#
#   mcpb/pack.sh <version> <builds> <output.mcpb>
#
# <builds> holds one folder per platform:
#   win32-x64/logscan-mcp.exe
#   darwin-arm64/logscan-mcp   darwin-x64/logscan-mcp
#   linux-arm64/logscan-mcp    linux-x64/logscan-mcp
set -euo pipefail

if [ $# -ne 3 ]; then
  echo "usage: $0 <version> <builds> <output.mcpb>" >&2
  exit 2
fi
version=$1
builds=$2
output=$(realpath -m "$3")
here=$(cd "$(dirname "$0")" && pwd)

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

for file in win32-x64/logscan-mcp.exe {darwin,linux}-{arm64,x64}/logscan-mcp; do
  # Fails when a build is missing, so a release can't leave out a platform unnoticed.
  install -D -m 755 "$builds/$file" "$stage/server/$file"
done
install -m 755 "$here/launch.sh" "$stage/server/launch.sh"
install -m 644 "$here/../LICENSE" "$stage/LICENSE"
jq --arg version "$version" '.version = $version' "$here/manifest.json" > "$stage/manifest.json"

mkdir -p "$(dirname "$output")"
rm -f "$output"
(cd "$stage" && zip -qr -X "$output" .)
echo "packed $output ($(du -h "$output" | cut -f1))"
