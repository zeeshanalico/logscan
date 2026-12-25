#!/bin/sh
# Starts the logscan-mcp build for this machine. Windows doesn't use this file.
# Stdout carries the protocol, so messages go to stderr.
dir=$(dirname "$0")

case $(uname -m) in
  x86_64 | amd64) arch=x86_64 ;;
  arm64 | aarch64) arch=aarch64 ;;
  *) arch=unknown ;;
esac
case $(uname -s) in
  Darwin) bin=$dir/$arch-apple-darwin/logscan-mcp ;;
  Linux) bin=$dir/$arch-unknown-linux-musl/logscan-mcp ;;
  # No build for other systems, so the message below is shown.
  *) bin= ;;
esac

if [ ! -f "$bin" ]; then
  echo "logscan has no ready-made build for $(uname -s) $(uname -m)." >&2
  echo "Install it with 'cargo install logscan-mcp' and add it with 'claude mcp add logscan -- logscan-mcp'." >&2
  exit 1
fi

# Some unzip tools drop the executable bit.
[ -x "$bin" ] || chmod +x "$bin"
exec "$bin" "$@"
