---
title: How to analyze a large log file from the command line
order: 2
description: "Turn a log file that is too big to read into a one-page summary with logscan summarize, and learn how to read it. Works on files larger than your RAM."
---
# How to analyze a large log file

To analyze a log file that is too big to read, run `logscan summarize app.log`. It groups every line into patterns, counts them, and prints the common ones and the rare ones on one screen.

## Try it on a sample log

logscan can write a realistic test log with an incident hidden in it, so you can try it before using your own. This one has a million lines and takes about 65 MB:

```console
$ logscan generate app.log
wrote 1000000 lines to app.log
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

## How to read the summary

The first line says that 1,000,000 lines became 9 patterns, that all 9 are shown, and that the summary is about 511 tokens long.

Each pattern line has the same parts:

| Part | Example | Meaning |
|---|---|---|
| Id | `[31d6dd9b]` | Pass this to `logscan show` to see the real lines |
| Count | `6,659x` | How many lines match |
| Share | `0.7%` | Share of all lines. Rare patterns show the first line number instead |
| `!!` | `!!` | The pattern looks like an error. [Which lines are marked](#which-lines-are-marked-as-errors) |
| Pattern | `ERROR db query timeout after <NUM>` | The line, with the parts that change replaced. A rare pattern with a single line shows that line as it is |

The replaced parts are:

| Placeholder | Stands for | Example |
|---|---|---|
| `<NUM>` | A number, with or without a short unit | `42`, `12ms`, `1,204` |
| `<IP>` | An IPv4 address | `10.0.4.17` |
| `<HEX>` | A hex value or UUID, or a date such as `2026-12-04` | `0x7ffee4a1` |
| `<ID>` | Any other text with a digit in it | `replica-3` |
| `<DAY>`, `<MONTH>` | The name of a day or month in a date | `Sun`, `Dec` |
| `<*>` | A word that differs between the lines in the group | `root`, `admin` |
| `…` | The rest of a long header, or of a very long line. `show` prints lines in full | |

So the `<ID>:<NUM>:<NUM>` at the start of each pattern above is the timestamp, such as `2026-12-04T15:11:08.845Z`.

**Most frequent** is what the system normally does. **Rare** lists patterns that make up less than 0.1% of the log, and single lines, those marked `!!` first, each with a real example line. Start there when you investigate a problem.

## Which lines are marked as errors

A pattern gets `!!` if it has one of these:

- **An error word:** error, fatal, panic, exception, fail, timeout, refused, denied, critical or abort, in any case. It must start a word, so `failed` and `IOException` count, and `nonfatal` and `failover` don't.
- **An error level** in capitals and on its own: `ERR`, `CRIT`, `SEVERE`, `EMERG` or `ALERT`.
- **An Android error:** `E/` or `F/` before the tag of the line.

A count of none is not an error: `0 errors`, `errors=0` and `no error found` stay unmarked. So does a setting such as `timeout=30s`.

logscan doesn't know what the words mean, so a line such as `retry after error was fine` is still marked, and a failure that is worded without any of these is not. Read the rare patterns without `!!` too.

## See the lines behind a pattern

Copy an id from the summary:

```console
$ logscan show app.log fd02fdbe
[fd02fdbe] 3x  <ID>:<NUM>:<NUM> FATAL worker panic: index out of range at src/handler.rs:<NUM>
first seen at line 609836

  2026-12-04T15:11:08.845Z FATAL worker panic: index out of range at src/handler.rs:88
  2026-12-04T15:49:46.083Z FATAL worker panic: index out of range at src/handler.rs:88
  2026-12-04T15:50:33.515Z FATAL worker panic: index out of range at src/handler.rs:88
```

`show` prints the first 5 matching lines. Use `-n` for more:

```console
$ logscan show app.log 31d6dd9b -n 3
[31d6dd9b] 6659x  <ID>:<NUM>:<NUM> ERROR db query timeout after <NUM> on pool <ID>
first seen at line 600001

  2026-12-04T15:10:00.000Z ERROR db query timeout after 5042ms on pool replica-3
  2026-12-04T15:10:00.014Z ERROR db query timeout after 5246ms on pool replica-2
  2026-12-04T15:10:00.049Z ERROR db query timeout after 5120ms on pool replica-1
```

If the pattern has more lines, `show` ends with the command that prints the next ones. It goes to stderr, so that only the lines are piped to another program:

```console
More lines: logscan show app.log 31d6dd9b -n 3 --after 600008
```

`--after` takes the line number of the last line that was printed. With several files it is `file:line`, for example `logs/api.log:600008`.

The database timeouts begin at line 600,001. To read what happened just before, print that part of the file:

```console
$ sed -n '599998,600002p' app.log
2026-12-04T15:09:59.979Z INFO  db pool stats active=31 idle=15
2026-12-04T15:09:59.986Z INFO  http GET /api/users/88009 200 60ms
2026-12-04T15:09:59.993Z INFO  http GET /api/users/37517 200 15ms
2026-12-04T15:10:00.000Z ERROR db query timeout after 5042ms on pool replica-3
2026-12-04T15:10:00.007Z INFO  http GET /api/users/90388 200 16ms
```

## Read logs from a pipe

Use `-` as the file name to read from another command:

```bash
journalctl -u nginx --since today | logscan summarize -
docker logs my-app 2>&1 | logscan summarize -
kubectl logs deploy/my-app | logscan summarize -
tail -n 100000 app.log | logscan summarize -
```

logscan doesn't keep what it read, so `show` needs the same input again. It is easier to save the log to a file first:

```bash
docker logs my-app > my-app.log 2>&1
logscan summarize my-app.log
```

A `.gz` file doesn't need a pipe. Since version 0.3.0, logscan reads it directly, and [several files or a whole folder](analyze-several-log-files.md) too:

```bash
logscan summarize app.log.gz
logscan summarize /var/log/nginx
```

`summarize` also waits for piped input to end, so it can't follow a live log such as `tail -f`. Use [`logscan watch`](watch-a-live-log.md) for that.

## How big a file can it handle?

The file can be much larger than your RAM, because logscan keeps only a small part of it in memory at a time. On a cloud machine with 4 virtual CPUs:

| Log | Command | Time | Memory |
|---|---|---|---|
| 1 million lines, 65 MB | `summarize` | 0.4 seconds | 0.1 GB |
| 160 million lines, 10.8 GB | `summarize` | 54 seconds | 0.4 GB |
| 160 million lines, 10.8 GB | `diff` | 67 seconds | 0.4 GB |

Memory use grows with the number of CPU cores and of different patterns, and with very long lines. Add `--stats` to see the time for your log.

logscan reads files larger than 128 MB twice, and three times for `diff` and `--times`, so a slow disk makes a difference. The times above are for a file that was read shortly before, so that part of it was still in the system's cache. The first `summarize` of the 10.8 GB log took 99 seconds. Lines that are added to the log in the meantime are left out. Piped input can't be read twice, so logscan writes it to a temporary file if it is larger than 64 MB, and deletes the file when it is done. Set `TMPDIR` (`TMP` on Windows) if your usual temporary folder is too small for it.

Versions before 0.2.0 load the whole file, so it has to fit in your free RAM.

Next: [analyze several log files at once](analyze-several-log-files.md).
