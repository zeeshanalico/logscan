---
title: How to analyze JSON logs from the command line
order: 6
description: "Analyze JSON logs without any setup. logscan groups lines by level and message, whatever the field order, also behind Docker or Kubernetes prefixes."
---
# How to analyze JSON logs

logscan reads JSON logs without any setup. It finds the level and message in each line and groups by those, whatever the order of the fields. This works for JSON Lines (NDJSON) files, with one object on each line.

Take this small log, `app.jsonl`, which mixes several styles:

```json
{"time":"2026-12-04T14:02:11Z","level":"info","msg":"job 7 done","worker":"a1"}
{"time":"2026-12-04T14:02:12Z","level":"info","msg":"job 8 done","worker":"a2"}
{"msg": "job 9 done", "level": "info", "time": "2026-12-04T14:02:13Z"}
{"level":30,"time":1764856934000,"msg":"request done","status":200}
{"level":30,"time":1764856935000,"msg":"request done","status":200}
{"level":30,"time":1764856936000,"msg":"request done","error":"connection reset"}
{"level":50,"time":1764856937000,"msg":"cannot reach database","host":"10.0.4.17"}
{"log":"{\"level\":\"warn\",\"msg\":\"disk 91% full\"}\n","stream":"stdout","time":"2026-12-04T14:02:18Z"}
plain text line from a startup script
```

```console
$ logscan summarize app.jsonl
9 lines -> 6 patterns (showing 6, ~377 tokens)

Most frequent:
  [4f293df6]           3x  33.3%  info job <NUM> done
  [47d0d1f1]           2x  22.2%  info request done

Rare (possible anomalies):
  [5ebfeb94]           1x  first at line 6  !! info+error request done error=connection reset
      e.g. {"level":30,"time":1764856936000,"msg":"request done","error":"connection reset"}
  [97c149c7]           1x  first at line 7  !! error cannot reach database
      e.g. {"level":50,"time":1764856937000,"msg":"cannot reach database","host":"10.0.4.17"}
  [3864d975]           1x  first at line 8  warn disk <NUM> full
      e.g. {"log":"{\"level\":\"warn\",\"msg\":\"disk 91% full\"}\n","stream":"stdout","time":"2026-12-04T14:02:18Z"}
  [e2fa64a7]           1x  first at line 9  plain text line from a startup script

Drill down: logscan show app.jsonl <id>
```

- The three `job done` lines are one pattern, although one of them has its fields in a different order.
- pino's numeric levels are turned into names: `30` is `info` and `50` is `error`.
- `info+error` marks a line that was logged as `info` but has an error in it. It never shares a pattern with healthy lines.
- The line that Docker wrapped in a `log` field is unwrapped.
- The plain text line is handled as text, so mixed files work.

`show` prints the original JSON with all its fields:

```console
$ logscan show app.jsonl 5ebfeb94
[5ebfeb94] 1x  info+error request done error=connection reset
first seen at line 6

  {"level":30,"time":1764856936000,"msg":"request done","error":"connection reset"}
```

## Which fields it uses

- **Level:** `level`, `severity`, `lvl`, `levelname`, `loglevel`, `log.level` and similar names.
- **Message:** `message`, `msg`, `event`, `log`, `body`, `text` and similar names, including those of Serilog, loguru, Rust's `tracing` and Google Cloud.
- **Errors:** `err`, `error`, `exception`, `stack_trace` and similar fields are added to the pattern when they have a value.
- **Stack traces:** a [stack trace](find-why-an-app-crashed.md) in one of these fields is reduced to its error and the line of code that caused it. This needs version 0.3.0 or newer.

Other fields, such as a user id or duration, are left out of the pattern. A line without a message is grouped by all of its fields.

## JSON from Docker, Kubernetes and syslog

These put a prefix in front of each line. It is left out of the pattern, so the result is the same as without it:

| Written by | Example |
|---|---|
| `docker compose logs` | `web_1  \| {"level":"info","msg":"up"}` |
| `docker compose logs -t` | `web_1  \| 2026-12-04T14:02:11.123Z {"level":"info","msg":"up"}` |
| `docker logs -t` | `2026-12-04T14:02:11.123Z {"level":"info","msg":"up"}` |
| `kubectl logs --prefix` | `[pod/web-7d9f/app] {"level":"info","msg":"up"}` |
| Kubernetes, in `/var/log/containers` | `2026-12-04T14:02:11.123Z stdout F {"level":"info","msg":"up"}` |
| syslog, `journalctl` | `Dec  4 14:02:11 host app[71]: {"level":"info","msg":"up"}` |

- The same message from two containers is one pattern. `show` prints the full lines, so you can see which container wrote them.
- If there is a name in front, the JSON must have a level or a message. Otherwise the line is read as text, because the name may be what tells the lines apart, as in `order_shipped | {"id": 7}`.

## JSON that it treats as plain text

- **Objects spread over several lines.** Convert them to one per line first: `jq -c . pretty.json | logscan summarize -`
- **JSON after other text**, such as `ERROR payment failed {"order": 7}`. The words in front are usually the message, so they are kept. If they are only a prefix that isn't in the table above, remove it with `sed` or `cut`.

## Get the summary itself as JSON

That is a different feature: `--json` changes the output, for any kind of log. This lists the rare patterns that look like errors:

```console
$ logscan summarize app.log --json | jq -r '.rare[] | select(.flagged) | "\(.count) \(.template)"'
1 <ID>:<NUM>:<NUM> ERROR auth failed to refresh token: connection refused (upstream=<IP>:<NUM>)
3 <ID>:<NUM>:<NUM> FATAL worker panic: index out of range at src/handler.rs:<NUM>
```

See the [options reference](options.md#json-output) for the fields.
