# logscan-cli

The `logscan` command. It groups every line of a huge log into a few patterns, then prints a summary
that fits a token budget, with rare lines that look like errors first.

```bash
cargo install logscan-cli

logscan generate app.log --lines 1000000   # synthetic log with a hidden incident
logscan summarize app.log --max-tokens 600
logscan summarize app.log --json           # structured output for tools and agents
logscan show app.log <id> -n 10            # example lines for one pattern
logscan diff app.log --since 15:10         # what is new or more common since 15:10
logscan summarize /var/log/nginx           # all logs in a folder, also .gz, as one summary
logscan trace logs/ <request id>           # what happened to one request, across files
logscan watch app.log                      # new kinds of errors, while the log is written
```

Part of the summary of that log:

```text
1,000,000 lines -> 9 patterns (showing 9, ~511 tokens)

Rare (possible anomalies):
  [fd02fdbe]           3x  first at line 609,836  !! <ID>:<NUM>:<NUM> FATAL worker panic: index out of range at src/handler.rs:<NUM>
      e.g. 2026-12-04T15:11:08.845Z FATAL worker panic: index out of range at src/handler.rs:88
```

The [user guide](https://github.com/zeeshanalico/logscan/blob/main/docs/guide/README.md) explains the output and every option, with a walkthrough on a real log,
[Windows help](https://github.com/zeeshanalico/logscan/blob/main/docs/guide/windows.md) and [troubleshooting](https://github.com/zeeshanalico/logscan/blob/main/docs/guide/troubleshooting.md).

To let an AI agent call it directly, see [`logscan-mcp`](https://crates.io/crates/logscan-mcp).

More in the [logscan repository](https://github.com/zeeshanalico/logscan). License: MIT.
