---
title: How to find out why an app crashed from its log
order: 3.2
description: "Get each crash in a log as one entry, with its root cause and the line of your code that caused it. For Java, Python, Node and Rust stack traces."
---
# How to find out why an app crashed from its log

When an app crashes, its log has the error followed by a stack trace: dozens of lines that say which code was running. `logscan summarize app.log` shows each crash as one entry, with the error message, how many times it happened, and the line of your code that caused it.

This works for Java, Python, Node and Rust, and needs version 0.3.0 or newer. Older versions show every line of a stack trace as a pattern of its own.

## An example

A small Java shop wrote this log of 1,318 lines. Most of them are stack traces:

```console
$ logscan summarize shop.log
1,318 lines -> 6 patterns (showing 6, ~499 tokens)

Most frequent:
  [91c14eac]         200x  15.2%  <HEX> <NUM>:<NUM>:<NUM> INFO [main] c.a.App - GET /orders/<NUM>
  [726d1aa0]          10x   5.3%  !! <HEX> <NUM>:<NUM>:<NUM> ERROR [main] c.a.App - Request <NUM> failed java.lang.IllegalStateException: could not process order <NUM> Caused by: java.util.NoSuchElementException: order <NUM> not found
      caused at com.acme.App$Orders.load(App.java:6)

Rare (possible anomalies):
  [685be5e6]           1x  first at line 73  !! java.lang.NumberFormatException: For input string: "x12"
      caused at com.acme.App$Orders.parse(App.java:8)
  [70772762]           1x  first at line 89  !! java.util.NoSuchElementException: order 3 not found
      caused at com.acme.App$Orders.load(App.java:6)
  [801fe3a6]           1x  first at line 290  !! Exception in thread "worker-3" java.util.NoSuchElementException: order 77 not found
      caused at com.acme.App$Orders.load(App.java:6)
  [6a4e9358]           1x  first at line 294  !! Exception in thread "main" java.lang.StackOverflowError
      caused at com.acme.App.recurse(App.java:21)

Drill down: logscan show shop.log <id>
```

Ten requests failed because `App.java` line 6 didn't find an order. The last entry stopped the app: a method that called itself without end.

To see a whole stack trace, pass its id to `show`:

```console
$ logscan show shop.log 726d1aa0 -n 1
[726d1aa0] 10x  <HEX> <NUM>:<NUM>:<NUM> ERROR [main] c.a.App - Request <NUM> failed java.lang.IllegalStateException: could not process order <NUM> Caused by: java.util.NoSuchElementException: order <NUM> not found
      caused at com.acme.App$Orders.load(App.java:6)
first seen at line 5

  2026-12-04 14:02:03,003 ERROR [main] c.a.App - Request 3 failed
  java.lang.IllegalStateException: could not process order 3
  	at com.acme.App$Orders.wrap(App.java:7)
  	at com.acme.App.main(App.java:14)
  Caused by: java.util.NoSuchElementException: order 3 not found
  	at com.acme.App$Orders.load(App.java:6)
  	... 2 more
```

`show` prints the first 60 lines of each stack trace.

## How logscan reads a stack trace

- **The message** is the error, and the log line above it if that line reports a problem. If the error was caused by another one, that one follows after `Caused by:`. For Python, `While handling:` means that the second error happened while the first was being handled.
- **`caused at`** is the line closest to the error that isn't in a library. logscan knows the languages' own code, folders such as `node_modules` and `site-packages`, and common Java libraries by their package names. If only libraries are left, it shows theirs. If nothing useful is left, there is no `caused at`.
- **The same crash** has the same types of errors, the same `caused at` and a similar message. Other crashes get an entry of their own.
- **The count** is the number of crashes. The percentage is their share of the lines in the log, stack traces included.
- **A stack trace that isn't an error**, such as one that Python adds to an `INFO` line with `stack_info=True`, belongs to the line above it and gets no `!!`.

Stack traces also work [in a field of a JSON log](json-logs.md), and behind the prefixes that Docker, Kubernetes and syslog write. If `docker compose logs` mixes the lines of several containers, logscan puts each stack trace back together.

## What it doesn't do

- Stack traces of other languages, such as Go, C#, Ruby and PHP, are not put together. Some of their lines may be.
- Lines of two programs that write to the same file at the same time, without a name in front, can't be told apart.
- In Python, the lines of an error message after its first one are separate patterns, because nothing marks its end.
- Code that was bundled or minified is shown under the name of the bundle, not the original file.

Didn't find the crash? See [what a summary can hide](find-errors-in-a-log.md#3-know-what-a-summary-can-hide).
