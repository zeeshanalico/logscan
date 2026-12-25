// Starts the packed server through npx, as an MCP client does, and asks it for a summary.
//
//   node npm/test.js <logscan-mcp-x.y.z.tgz>
"use strict";

const { spawn } = require("node:child_process");
const { mkdtempSync, writeFileSync } = require("node:fs");
const { tmpdir } = require("node:os");
const path = require("node:path");

const pack = path.resolve(process.argv[2]);
const dir = mkdtempSync(path.join(tmpdir(), "logscan npm "));
const log = path.join(dir, "app.log");
writeFileSync(log, "INFO started\n".repeat(500) + "FATAL worker panic\n" + "INFO started\n".repeat(500));

// npx is a .cmd file on Windows, which only a shell can start.
const windows = process.platform === "win32";
const from = `--package=${pack}`;
const server = spawn("npx", ["-y", windows ? `"${from}"` : from, "logscan-mcp"], { cwd: dir, shell: windows, stdio: ["pipe", "pipe", "inherit"] });

const send = (message) => server.stdin.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
const fail = (reason) => {
  console.error(reason);
  process.exit(1);
};
const timer = setTimeout(() => fail("no answer after 2 minutes"), 120_000);

let summary = "";
let older = "";
let received = "";
server.stdout.setEncoding("utf8");
server.stdout.on("data", (chunk) => {
  received += chunk;
  const lines = received.split("\n");
  received = lines.pop();
  for (const line of lines) {
    const { id, result } = JSON.parse(line);
    if (id === 1) {
      send({ method: "notifications/initialized" });
      send({ id: 2, method: "tools/call", params: { name: "summarize", arguments: { files: [log] } } });
    } else if (id === 2) {
      summary = result.content[0].text;
      // `file` with one path is the older name of `files`, which agents still send.
      send({ id: 3, method: "tools/call", params: { name: "summarize", arguments: { file: log } } });
    } else if (id === 3) {
      older = result.content[0].text;
      server.stdin.end(); // the server has to stop when its client goes away
    }
  }
});
server.on("close", (code) => {
  clearTimeout(timer);
  console.log(summary);
  if (code !== 0) fail(`the server ended with code ${code}`);
  if (!summary.includes("FATAL worker panic")) fail("the summary has no panic");
  if (older !== summary) fail("`file` and `files` gave different summaries");
});

send({
  id: 1,
  method: "initialize",
  params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "test", version: "0" } },
});
