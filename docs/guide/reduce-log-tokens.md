---
title: Reduce log tokens for Claude, ChatGPT and other AI tools
order: 4
description: "Paste a few hundred tokens into Claude or ChatGPT instead of millions: summarize the log file first, and choose how long the summary may be."
---
# How to reduce log tokens for Claude, ChatGPT and other AI tools

A log file that is too long for Claude or ChatGPT can be summarized with logscan first, so you paste a few hundred tokens instead of millions. The summary covers every line, unlike pasting only the end of the file or the lines that match "error".

These are the two logs used in this guide:

| Log | Lines | Tokens if pasted whole | Tokens in the summary |
|---|---|---|---|
| Sample web service log | 1,000,000 | about 30,000,000 | about 490 |
| Real SSH server log | 2,000 | about 85,000 | about 1,500 |

These were measured with the tokenizer of GPT-4o, the first log on a part of it. The number depends on the AI model. logscan itself estimates one token for every 2.5 characters, because text full of numbers and ids takes more tokens than plain English.

## Paste a summary into a chat

1. Create a summary of the size you want:

   ```bash
   logscan summarize app.log --max-tokens 1000 > summary.txt
   ```

2. Paste it into the chat with your question, for example:

   > This is a logscan summary of my web service log. Lines marked `!!` look like errors. What most likely went wrong, and which patterns should I look at more closely?

3. When the AI asks about a pattern, run `logscan show app.log <id>` and paste the result.

Summaries contain real example lines, and patterns keep any names that don't include a digit. Check for passwords, customer data and other secrets before you paste one into an outside service.

An AI agent that can run tools doesn't need the copying. See [Use logscan with Claude Code and other MCP clients](claude-code-mcp.md).

## Choose a token budget

`--max-tokens` sets the approximate size of the summary. The default is 3,400. If not everything fits, logscan gives up to 40% of the space to the most frequent patterns, then lists errors, rare ones first, then lines that sound like trouble, such as `cannot open` or `timed out`, then other rare lines. It also cuts long lines shorter, marked with `…`, and tells you how many patterns it left out:

```console
$ logscan summarize app.log --max-tokens 350
1,000,000 lines -> 9 patterns (showing 5, ~350 tokens)

Most frequent:
  [0f488a6d]     694,832x  69.5%  <ID>:<NUM>:<NUM> INFO http GET /api/users/<NUM> <NUM> <NUM>
  [fac50b21]      99,799x  10.0%  <ID>:<NUM>:<NUM> INFO http POST /api/orders <NUM> <NUM> user_id=<NUM>
  [8acb9af1]      79,152x   7.9%  <ID>:<NUM>:<NUM> DEBUG cache hit key=session:<HEX>

Rare (possible anomalies):
  [6edb4516]           1x  first at line 333,334  !! 2026-12-04T14:38:53.331Z ERROR auth failed to refresh token: connection refused (upstream=10.0.4.17:8443)
  [fd02fdbe]           3x  first at line 609,836  !! <ID>:<NUM>:<NUM> FATAL worker panic: index out of range at src/handler.rs:<NUM>
      e.g. 2026-12-04T15:11:08.845Z FATAL worker panic: index out of range at src/handler.rs:88

(4 more patterns omitted to fit the token budget; raise --max-tokens to see them)

Drill down: logscan show app.log <id>
```

Here the budget was too small: the database timeouts are among the 4 patterns left out. If the last lines say that patterns were omitted, raise the limit before you conclude that nothing is wrong.

## Why not just grep for "error"?

`grep -i error` misses problems that don't use that word. In the sample log it would skip the `FATAL worker panic` lines, and it would return 6,660 lines, nearly all of them the same database timeout. logscan shows that timeout once, with its count, and lists the panic beside it.
