# logscan-core

Log template mining and token-budgeted summaries: the library behind
[`logscan-cli`](https://crates.io/crates/logscan-cli) and
[`logscan-mcp`](https://crates.io/crates/logscan-mcp).

It masks the variable parts of each line (numbers, IPs, ids), groups the lines into patterns with
the [Drain](https://jiemingzhu.github.io/pub/pjhe_icws2017.pdf) algorithm, in parallel, and renders
a summary that fits a token budget and puts rare, error-like lines first.

```rust
use logscan_core::{parse_parallel, render_text, summarize, Config, SummaryOptions};

let log = "GET /api/users/1 200\nGET /api/users/2 200\nFATAL worker panic\n";

let clusters = parse_parallel(log, &Config::default());
assert_eq!(clusters.len(), 2);

let summary = summarize(&clusters, &SummaryOptions::default());
println!("{}", render_text(&summary));
```

`parse_reader` does the same for a file of any size, without loading it into memory.
`summarize_logs` summarizes several files or folders together, including gzip files.

More in the [logscan repository](https://github.com/zeeshanalico/logscan). License: MIT.
