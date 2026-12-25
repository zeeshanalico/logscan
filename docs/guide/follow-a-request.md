---
title: How to follow one request through several log files
order: 3.7
description: "Follow a request id or trace id through the logs of all your services. logscan trace prints its lines in order of time, across files."
---
# How to follow one request through several log files

To see everything that happened to one request, run `logscan trace logs/ <id>` with its request id or trace id. logscan searches all files and prints the lines of that request in order of time, whichever service wrote them. This needs version 0.4.0 or newer.

A customer couldn't place an order, and the error page showed the request id `7f3a9c21e04b5d68`. This folder has the logs of the three services that an order goes through:

```console
$ logscan trace logs 7f3a9c21e04b5d68
7f3a9c21e04b5d68: 6 entries in 3 of 3 files, 3 look like errors (showing 6, ~625 tokens)
From 2026-12-04 15:20:04Z to 2026-12-04 15:20:06Z (2.050s)
Includes entries with: trace_id=4bf92f3577b34da6a3ce929d0e0e4736
Note: No time zone stated, so taken as Z: logs/api.log

    +0.000s  gateway.log:40035   2026-12-04T15:20:04.181Z INFO gateway: POST /orders request_id=7f3a9c21e04b5d68
    +0.012s  api.log:40035       2026-12-04 15:20:04,193 INFO api: [7f3a9c21e04b5d68] creating order 30017 trace_id=4bf92f3577b34da6a3ce929d0e0e4736
    +0.031s  payments.log:40035  {"time":"2026-12-04T15:20:04.212Z","level":"info","msg":"charging card","order":30017,"trace_id":"4bf92f3577b34da6a3ce929d0e0e4736"}
    +2.036s  payments.log:40052  !! {"time":"2026-12-04T15:20:06.217Z","level":"error","msg":"card service did not answer: timeout after 2000 ms","order":30017,"trace_id":"4bf92f3577b34da6a3ce929d0e0e4736"}
    +2.041s  api.log:40052       !! 2026-12-04 15:20:06,222 ERROR api: [7f3a9c21e04b5d68] could not create order 30017 com.acme.PaymentException: payment service returned 504
      caused at com.acme.pay.PaymentClient.charge(PaymentClient.java:88)
    +2.050s  gateway.log:40052   !! 2026-12-04T15:20:06.231Z ERROR gateway: 502 for POST /orders request_id=7f3a9c21e04b5d68 in 2050 ms
```

The gateway answered with a 502 after 2 seconds. Read from the top, the cause is clear: the payment service waited 2 seconds for the card service and gave up.

## How to read it

- The first column is the time since the first line. A jump shows where the time went.
- `api.log:40052` is the file and the line number. For a single file, only the line number is shown.
- `!!` marks lines that look like errors.
- A stack trace is one entry, with the line of your code that caused it after `caused at`. Indented lines below a log line belong to it too.

If a request has more lines than fit, logscan keeps the first, the last and those that look like errors, and says how many it left out in between. Raise `--max-tokens` to see more.

## Requests with more than one id

In the example, the payment service never logs the request id, only the trace id. logscan found that trace id in a line of `api.log` that has both, and included the lines that have only the trace id. The line `Includes entries with:` says which ids it added.

logscan recognizes names that end in `request_id`, `req_id`, `trace_id` or `correlation_id`, written in any style, such as `traceId` or `X-Request-ID`. It does this once: ids that appear only in the added lines are listed under `Other ids in these entries:`, but not followed. Neither is an id that is in more than 1,000 entries, unless the request itself has as many, because it may belong to a whole batch.

Use `--only` to see just the lines with the id that you gave.

## Find the id of a request

If you only know that something failed, start with a summary. `show` prints the real lines of a pattern, with their ids:

```bash
logscan summarize logs
logscan show logs <pattern id>
logscan trace logs <request id>
```

Any text that only the lines of one request have works as an id, such as an order number.

## Which lines are found

- **The whole id:** `42` doesn't match `1042` or `0.42`, and `a716` doesn't match inside `e29b-41d4-a716-4466`, `a716.2` or `a716@example.com`. If the id is only part of longer ones, the error message shows an example, so you can copy the rest. An id of 16 characters or more is also found between hyphens, because a `traceparent` header writes a trace id that way.
- **The name of the id** may be copied with it: `request_id=7f3a9c21` finds `7f3a9c21`, whatever name the other services use.
- **Upper and lower case** are the same. So is a UUID with and without hyphens.
- **Short numbers** also match other numbers that stand alone, such as a duration of `42 ms`. Use a longer id if there is one.
- **More than 100,000 entries** with the same id is an error, because that isn't one request.

## Times

- Files in different time zones are put on one timeline, [like for `diff`](analyze-several-log-files.md#what-changed-across-all-files). The output says when it had to assume a zone.
- Lines from a file without times are listed last, under `Without times:`.
- Servers' clocks differ a little, so a reply can seem to come before its request. A log that shows only whole seconds has the same effect.

## Speed

On a cloud machine with 4 virtual CPUs, 10 million lines (650 MB) in 8 files take 1 to 2 seconds, and 4 to 5 seconds as `.gz`. Memory stays under 0.3 GB.

Next: [options reference](options.md#logscan-trace).
