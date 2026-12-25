---
title: How to analyze several log files at once
order: 2.5
description: "Summarize a whole folder of logs at once, including rotated .gz files, and see which file each error is in."
---
# How to analyze several log files at once

To analyze a whole folder of logs, run `logscan summarize logs/`. logscan reads every log in it, also rotated ones that are compressed as `.gz`, and prints one summary that says which file each pattern is in. This needs version 0.3.0 or newer.

This folder has yesterday's and today's log of a web service, and the log of the worker it depends on:

```console
$ logscan summarize logs
91,770 lines in 3 files -> 6 patterns (showing 6, ~430 tokens)

Files in logs/:
       41,212 lines  api.log.1.gz
        9,001 lines  worker.log
       41,557 lines  api.log

Most frequent:
  [b7adbb54]      64,075x  69.8%  in 2 files  <HEX> <NUM>:<NUM>:<NUM> INFO api: GET /orders/<NUM> <NUM> in <NUM> ms
  [92cb6c4a]      15,925x  17.4%  in 2 files  <HEX> <NUM>:<NUM>:<NUM> INFO api: POST /orders <NUM> in <NUM> ms
  [4f293df6]       9,000x   9.8%  in worker.log  info job <NUM> done
  [ec53e4ba]       2,401x   2.6%  in 2 files  <HEX> <NUM>:<NUM>:<NUM> WARN api: slow query took <NUM> ms
  [939abf42]         368x   0.4%  in api.log  !! <HEX> <NUM>:<NUM>:<NUM> ERROR api: payment service refused the connection from <IP>

Rare (possible anomalies):
  [b42de291]           1x  first at line 5,688 of worker.log  !! fatal payment worker stopped: out of memory
      e.g. {"time":"2026-12-04T15:09:45Z","level":"fatal","msg":"payment worker stopped: out of memory"}

Drill down: logscan show logs <id>
```

The API reports 368 refused connections. The cause is a single line in another file: the payment worker ran out of memory just before.

## Choose what to read

You can give any mix of files and folders:

```bash
logscan summarize /var/log/nginx
logscan summarize app.log app.log.1 app.log.2.gz
logscan summarize api/*.log worker/
```

`*.log` works in shells that turn it into names, such as Bash and Zsh. In PowerShell and `cmd`, give the folder instead.

In a folder, logscan reads all text files, whatever their names, and the folders inside it. It leaves out hidden files, empty files, and files that aren't text or are compressed with something other than gzip. A note in the output names the ones it left out, except hidden and empty ones. A folder with more than 10,000 files is an error.

Each file is read once, even if you name it twice or a link leads to it. Nothing is unpacked to disk.

If a `.gz` file is damaged or still being written, logscan reads the part before the damage and says so.

## See the lines behind a pattern

Give `show` the same files or folders as `summarize`. With other files, a pattern can have another id.

```console
$ logscan show logs 939abf42 -n 2
[939abf42] 368x  <HEX> <NUM>:<NUM>:<NUM> ERROR api: payment service refused the connection from <IP>
first seen at line 26044 of logs/api.log
only in logs/api.log

logs/api.log:
  2026-12-04 15:10:04,280 ERROR api: payment service refused the connection from 10.0.4.2
  2026-12-04 15:11:31,320 ERROR api: payment service refused the connection from 10.0.4.8
```

If a pattern is in several files, `show` also says how often it is in each, for up to 5 files. That tells you, for example, which server has the problem.

## What changed, across all files

[`diff`](what-changed-since-a-deploy.md) and `--times` put all files on one timeline:

```bash
logscan diff logs --since "2026-12-04 15:00"
```

- **Different time zones:** if the files state more than one zone, all times are in UTC, and so is a time that you give without a zone.
- **No zone or no year:** a file that doesn't state it is taken to use the same as a file that does. The output says when a zone was filled in. Check that it is right, because an app may log local time next to a server that logs UTC.
- **No times at all:** `--times` still lists the patterns of such a file, without times. `diff` can't compare them. The same goes for a file that shows only the time of day, if others show dates.
- **Files that start later:** a pattern is compared only with the time that its own files cover, so a log that began yesterday doesn't look like a sudden increase. The patterns of a file that starts at the time you gave or later are listed apart, as ones with no history, and not as new.

## How files are combined

- Files with the same kind of line start, such as a timestamp, a level and a name, share their patterns, so rotated logs give the same result as one big file. A different host or app name in that part doesn't matter.
- Files with different formats keep their own patterns. [JSON logs](json-logs.md) can share patterns with any file.
- If the logs have dates, the oldest file is read first, so "first at" is the earliest place. Otherwise the files are read in the order you gave, and folders alphabetically.
- For many files, the list shows only the ones with the most lines, to stay within the token budget.

## Speed

This is how long 10 million lines (650 MB) take on a cloud machine with 4 virtual CPUs:

| Input | Time | Memory |
|---|---|---|
| One file | 3 to 4 seconds | 0.2 GB |
| A folder with 8 files | 3 to 4 seconds | 0.3 GB |
| The same 8 files as `.gz` | 5 seconds | 0.2 GB |
| A folder with 2,000 files | 4 to 6 seconds | 0.4 GB |

To see what happened to a single request in all of these files, [follow it by its id](follow-a-request.md).

Next: [find errors in a real log](find-errors-in-a-log.md).
