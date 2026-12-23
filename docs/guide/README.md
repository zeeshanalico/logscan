---
title: "logscan user guide: analyze large log files"
description: "Learn to analyze large log files from the command line: summaries, crashes, what changed since a deploy, one request across files, and AI agents."
---
# logscan user guide: analyze large log files from the command line

logscan is a free command-line tool that analyzes large log files by grouping similar lines into patterns. It turns a log of a million lines into a short summary that you, or an AI agent such as Claude, can read in one go. Rare lines are listed separately, those that look like errors first, and the summary says how many patterns it left out.

This is the whole summary of a 1,000,000-line, 65 MB log:

```console
$ logscan summarize app.log
1,000,000 lines -> 9 patterns (showing 9, ~511 tokens)

Most frequent:
  [0f488a6d]     694,832x  69.5%  <ID>:<NUM>:<NUM> INFO http GET /api/users/<NUM> <NUM> <NUM>
  [fac50b21]      99,799x  10.0%  <ID>:<NUM>:<NUM> INFO http POST /api/orders <NUM> <NUM> user_id=<NUM>
  [8acb9af1]      79,152x   7.9%  <ID>:<NUM>:<NUM> DEBUG cache hit key=session:<HEX>
  [dd2ca0fc]      49,659x   5.0%  <ID>:<NUM>:<NUM> INFO worker job <NUM> completed in <NUM>
  [2c7dacec]      39,913x   4.0%  <ID>:<NUM>:<NUM> WARN http GET /api/search <NUM> rate limited ip=<IP>
  [1523cc92]      29,982x   3.0%  <ID>:<NUM>:<NUM> INFO db pool stats active=<NUM> idle=<NUM>
  [31d6dd9b]       6,659x   0.7%  !! <ID>:<NUM>:<NUM> ERROR db query timeout after <NUM> on pool <ID>

Rare (possible anomalies):
  [6edb4516]           1x  first at line 333,334  !! 2026-12-04T14:38:53.331Z ERROR auth failed to refresh token: connection refused (upstream=10.0.4.17:8443)
  [fd02fdbe]           3x  first at line 609,836  !! <ID>:<NUM>:<NUM> FATAL worker panic: index out of range at src/handler.rs:<NUM>
      e.g. 2026-12-04T15:11:08.845Z FATAL worker panic: index out of range at src/handler.rs:88

Drill down: logscan show app.log <id>
```

A database timeout, a failed login token and three crashes stand out, and nobody had to guess what to search for.

## Pages

1. [Install logscan](install.md) on Linux, macOS or Windows
2. [Analyze a large log file](analyze-large-log-files.md): your first summary, and how to read it
3. [Analyze several log files at once](analyze-several-log-files.md): folders, rotated logs and `.gz`
4. [Find errors in a real log](find-errors-in-a-log.md): a walkthrough on an SSH server under attack
5. [Find out why an app crashed](find-why-an-app-crashed.md), from the stack traces in its log
6. [See what changed after a deploy](what-changed-since-a-deploy.md)
7. [Follow one request through several files](follow-a-request.md)
8. [Watch a live log for new errors](watch-a-live-log.md)
9. [Reduce log tokens for Claude, ChatGPT and other AI tools](reduce-log-tokens.md)
10. [Use logscan with Claude Code and other MCP clients](claude-code-mcp.md)
11. [Analyze JSON logs](json-logs.md)
12. [Options reference](options.md)
13. [logscan on Windows](windows.md)
14. [Troubleshooting](troubleshooting.md)

## When to use something else

- **You know the exact text you want.** `grep` or `ripgrep` is faster and shows every match, unless it is the [id of a request](follow-a-request.md). logscan helps when you don't know what to look for.
- **You need charts, alerts for a team or months of history.** Use a log platform. logscan reads the files you give it and stores nothing.

The output in this guide comes from logscan 0.4.0 on Linux. Older versions group some logs differently, so [update it](install.md#update-or-remove-it) if your results don't match.
