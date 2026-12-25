---
title: How to see what changed in a log after a deploy
order: 3.5
description: "Compare a log before and after a deploy with logscan diff. It lists only the patterns that are new or more common since then, errors first."
---
# How to see what changed in a log after a deploy

When something breaks after a deploy, run `logscan diff app.log --since 15:10` with the time of the deploy. It compares the log before and after that time, and lists the patterns that are new or clearly more common since then, errors first.

`diff`, `summarize --times` and `show --since` need version 0.2.0 or newer.

## Compare before and after

The [sample log](analyze-large-log-files.md#try-it-on-a-sample-log) has an incident at 15:10:

```console
$ logscan diff app.log --since 15:10
Before: 2026-12-04 14:00:00Z to 2026-12-04 15:10:00Z (1h 10m), 600,000 lines, 8,571 per minute
Since:  2026-12-04 15:10:00Z to 2026-12-04 15:56:39Z (46m 40s), 400,000 lines, 8,571 per minute
2 of 9 patterns are new or more common (showing 2, ~352 tokens)

New:
  [31d6dd9b]       6,659x  first at 2026-12-04 15:10:00Z, line 600,001  !! <ID>:<NUM>:<NUM> ERROR db query timeout after <NUM> on pool <ID>
      e.g. 2026-12-04T15:10:00.000Z ERROR db query timeout after 5042ms on pool replica-3
  [fd02fdbe]           3x  first at 2026-12-04 15:11:08Z, line 609,836  !! <ID>:<NUM>:<NUM> FATAL worker panic: index out of range at src/handler.rs:<NUM>
      e.g. 2026-12-04T15:11:08.845Z FATAL worker panic: index out of range at src/handler.rs:88

Drill down: logscan show app.log <id> --since 15:10
```

The database timeouts and the crashes started after 15:10. The seven other patterns are as common as before, so they are left out.

- **New** patterns have no line at all before the time you gave.
- **More common** patterns appear at least twice as often per minute as before, and the increase is too big to be chance. One line before and three after is not reported.

Two things that look like an increase are not reported as more common:

- **More traffic.** If the whole log is written more often, a pattern must have grown twice as much as the other lines did. The `per minute` numbers in the first two lines show how much traffic changed.
- **A job that runs now and then.** The time before is divided into windows as long as the time since, and a pattern must have more lines now than in the busiest of them. So a backup that writes 50 lines every night is not more common on the night after the deploy. An incident that comes back no bigger than it was before is left out for the same reason.

A pattern counts as new only if the log goes back far enough to have shown it. Give logscan a log that covers normal operation before the deploy, a day if you have it.

With [several files](analyze-several-log-files.md#what-changed-across-all-files), a file may start only at the time you gave or later, for example the log of a service that was just started. Nothing is known about its patterns before that time, so they are not called new. They are listed apart, under `No history before <time>, because their files start later`.

## Give the time as the log shows it

All of these work:

| You write | It means |
|---|---|
| `"2026-12-04 15:10"` | That time, on the log's own clock |
| `"Dec 4 15:10"` | The last December 4 in the log |
| `15:10` | The last time the log's clock showed 15:10 |
| `2026-12-04` | The start of that day |
| `2026-12-04T15:10:00+05:00` | That exact time, converted to the time zone of the log |

You can also paste a timestamp from the log.

**Check the time zone.** Without a zone, logscan uses the log's own clock and not your computer's. Many servers log in UTC, so a deploy at 15:10 your time can be a different hour in the log. The `Since:` line shows the time that was used. A `Z` there means UTC.

If the log doesn't say which time zone it is in, logscan can't convert a time that has one. It tells you so instead of guessing.

## See when each pattern was written

`summarize --times` adds a line under each pattern. This is part of the output:

```console
$ logscan summarize app.log --times
1,000,000 lines -> 9 patterns (showing 9, ~1032 tokens)
Written from 2026-12-04 14:00:00Z to 2026-12-04 15:56:39Z. After each |: lines per 10m, from 14:00:00
...
  [31d6dd9b]       6,659x   0.7%  !! <ID>:<NUM>:<NUM> ERROR db query timeout after <NUM> on pool <ID>
      15:10:00 to 15:12:19 | 0 0 0 0 0 0 0 6659 0 0 0 0
```

The timeouts lasted from 15:10:00 to 15:12:19. The numbers count the lines in each 10 minutes of the log, so all 6,659 fall between 15:10 and 15:20. Use this when you don't know yet when the problem started, then pass that time to `diff`.

## Which timestamps are read

The timestamp must be near the start of the line, or in a time field of a [JSON line](json-logs.md). If Docker or Kubernetes put a time with a zone in front of the JSON, that one is used.

| Format | Example |
|---|---|
| ISO 8601 and similar | `2026-12-04T14:02:11.123Z`, `2026-12-04 14:02:11,123`, `2026/12/04 14:02:11` |
| Web server access logs | `04/Dec/2026:14:02:11 +0000` |
| Apache error log | `Fri Dec 04 14:02:11 2026` |
| syslog | `Dec  4 14:02:11` |
| Android, klog | `12-04 14:02:11.123`, `I1204 14:02:11.123` |
| Spark | `26/12/04 14:02:11` |
| With AM or PM | `2026-12-04 2:02:11 PM`, `2026-12-04 2:02:11 pm` |
| Day first, with a short year | `04/12/26 14:02:11` |
| Java's own logging | `Dec 04, 2026 2:02:11 PM` |
| Time only | `14:02:11.123` |
| Seconds or milliseconds since 1970 | `1796392931` |

- `12/04/2026` is not read, because it can mean April or December.
- A date such as `04/12/26` can start with the year, as in Spark, or with the day. logscan looks at a sample of the file: the end that changes least is the year, and the whole file is read the same way. It is never read with the month first.
- A line without a timestamp, such as part of a stack trace, gets the time of the line above it.
- So does a line from a wrong clock, for example `1970-01-01` in the middle of today's log. A note in the output says how many there are. This needs times with a year, and at most 1 in 20 may be wrong.
- syslog leaves out the year, and some logs leave out the date. logscan works out where a new year or day starts from the order of the lines. In a log that has only times, a quiet period of a day or longer can't be noticed.
