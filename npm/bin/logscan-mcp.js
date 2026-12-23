#!/usr/bin/env node
// Starts the logscan-mcp build for this machine. Stdout carries the protocol, so messages go to stderr.
"use strict";

const { spawn } = require("node:child_process");
const { existsSync } = require("node:fs");
const { constants } = require("node:os");
const path = require("node:path");

const targets = {
  "darwin-arm64": "aarch64-apple-darwin",
  "darwin-x64": "x86_64-apple-darwin",
  "linux-arm64": "aarch64-unknown-linux-musl",
  "linux-x64": "x86_64-unknown-linux-musl",
  // Windows on ARM runs x64 programs.
  "win32-arm64": "x86_64-pc-windows-msvc",
  "win32-x64": "x86_64-pc-windows-msvc",
};

const machine = `${process.platform}-${process.arch}`;
const exe = process.platform === "win32" ? "logscan-mcp.exe" : "logscan-mcp";
const server = path.join(__dirname, "..", "server", targets[machine] ?? "none", exe);

if (!existsSync(server)) {
  console.error(`logscan has no ready-made build for ${machine}.`);
  console.error("With Rust installed, 'cargo install logscan-mcp' builds one.");
  process.exit(1);
}

const child = spawn(server, process.argv.slice(2), { stdio: "inherit", windowsHide: true });
for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
  process.on(signal, () => child.kill(signal));
}
child.on("error", (error) => {
  console.error(`logscan-mcp could not start: ${error.message}`);
  process.exit(1);
});
child.on("exit", (code, signal) => process.exit(code ?? 128 + constants.signals[signal]));
