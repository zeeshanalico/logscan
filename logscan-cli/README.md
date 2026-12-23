# logscan-cli

The `logscan` command. It groups every line of a huge log into a few patterns, then prints a summary
that fits a token budget and keeps the rare lines where incidents hide.

```bash
cargo install logscan-cli

logscan generate app.log --lines 1000000   # synthetic log with a hidden incident
logscan summarize app.log --max-tokens 600
logscan summarize app.log --json           # structured output for tools and agents
logscan show app.log <id> -n 10            # example lines for one pattern
```

To let an AI agent call it directly, see [`logscan-mcp`](https://crates.io/crates/logscan-mcp).

More in the [logscan repository](https://github.com/zeeshanalico/logscan). License: MIT.
