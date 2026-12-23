# How accurate is logscan?

Three measurements of logscan **0.1.1**, as published on crates.io, with its default settings:

1. **Grouping:** does it group lines the way a person would?
2. **Finding errors:** when an error is hidden in a real log, does it show up in the summary?
3. **Compression:** how much smaller is the summary than the log?

The logs are the 16 samples of [Loghub](https://github.com/logpai/loghub), 2,000 lines each, from
real servers, supercomputers, phones and desktop programs. People have labelled every line with
its type. logscan was not changed or tuned for this.

## Results in short

- **Grouping: 0.44 on whole lines, 0.78 on messages alone.** This is the share of lines put in
  exactly the right group. Published parsers are measured on messages alone, after being told each
  log's format. There, Drain scores 0.70 with one setting for all logs and 0.87 when tuned for each.
- **Finding errors, default budget: 90% of hidden errors were shown if they contain a word such as
  "error" or "failed", and 64% if they don't.** With a budget of 500 tokens it is 75% and 18%.
- **Rare lines are not always kept.** Of the 602 types that occur only once in these logs, the
  default summary showed 132 (22%). 95 were mixed into a pattern with other lines, and 375 were
  left out because they didn't fit. A budget of 8,000 tokens showed 326 (54%).
- **Compression: 22 to 104 times smaller, typically 37,** for these 2,000-line logs. Because the
  budget caps the size of a summary, this grows with the size of the log.

## 1. Grouping

The metric is *grouping accuracy*, which papers on log parsing report ([Zhu et al.,
2019](https://arxiv.org/abs/1811.03509)). A line counts as right only if its group holds all the
lines of its labelled type and no others. One stray line makes the whole group wrong.

| Log | Labelled types | logscan patterns | logscan, whole lines | logscan, message only | Drain, untuned | Drain, tuned |
|---|---|---|---|---|---|---|
| Android | 166 | 106 | 0.491 | 0.807 | 0.570 | 0.911 |
| Apache | 6 | 12 | 0.000 | 1.000 | 1.000 | 1.000 |
| BGL | 120 | 84 | 0.811 | 0.857 | 0.963 | 0.963 |
| HDFS | 14 | 16 | 0.998 | 0.998 | 0.998 | 0.998 |
| HPC | 46 | 35 | 0.204 | 0.900 | 0.741 | 0.887 |
| Hadoop | 114 | 98 | 0.030 | 0.964 | 0.948 | 0.948 |
| HealthApp | 75 | 74 | 0.983 | 0.983 | 0.576 | 0.780 |
| Linux | 118 | 94 | 0.058 | 0.693 | 0.232 | 0.690 |
| Mac | 341 | 377 | 0.204 | 0.727 | 0.735 | 0.786 |
| OpenSSH | 27 | 24 | 0.787 | 0.787 | 0.718 | 0.787 |
| OpenStack | 43 | 33 | 0.242 | 0.321 | 0.331 | 0.733 |
| Proxifier | 8 | 102 | 0.000 | 0.000 | 0.025 | 0.526 |
| Spark | 36 | 33 | 0.922 | 0.924 | 0.922 | 0.920 |
| Thunderbird | 149 | 149 | 0.654 | 0.953 | 0.955 | 0.955 |
| Windows | 50 | 45 | 0.571 | 0.571 | 0.568 | 0.997 |
| Zookeeper | 50 | 62 | 0.035 | 0.967 | 0.967 | 0.967 |
| **Mean** | | | **0.437** | **0.778** | **0.703** | **0.865** |

- **Whole lines** is what users get: the log goes in as it is.
- **Message only** is the fair comparison with published parsers, because they are told each log's
  format and never see the date, host or level.
- **Drain** is the parser whose method logscan uses, in its authors' version. *Tuned* uses their
  settings and regular expressions for each log, and reproduces
  [their published results](https://github.com/logpai/logparser/tree/main/logparser/Drain#benchmark)
  exactly. *Untuned* uses the same settings for every log.

The gap between the two logscan columns comes from the start of the line. Usually the same message
is split over several patterns:

- **Times such as `18:01:47,978`** (Hadoop, Zookeeper, and the default of Python's `logging`):
  `47,978` is read as one number, but `07,978` as two. So the same message gets two patterns.
- **Names of days and months** (Apache, Linux): `Sun` and `Mon`, or `Jun` and `Jul`, give two patterns.
- **Hosts, threads and program names** (Mac, Hadoop, Proxifier) do the same.

`results/grouping.csv` also has the F1 score of group accuracy, which counts every group once
however many lines it has. Its means are 0.572 for whole lines and 0.803 for messages only, against
0.730 and 0.749 for untuned and tuned Drain.

## 2. Finding errors

Each error or rare line gets one of three results:

- **Shown:** the line is printed as an example, or a pattern made only of such lines is listed.
- **Mixed:** its pattern is listed, but it also holds other lines, and the error isn't printed.
- **Left out:** its pattern didn't fit in the summary.

### Errors hidden in real logs

[`messages.csv`](messages.csv) has 24 error messages of well-known software, such as PostgreSQL,
nginx, Java and the Linux kernel. We wrote the list from memory, in the form these programs print,
before running anything, and dropped none. Twelve contain one of the words that logscan looks for (`error`,
`fatal`, `panic`, `exception`, `fail`, `timeout`, `refused`, `denied`, `critical`, `abort`). The
other twelve don't, for example `No space left on device` and `deadlock detected`.

Each message was written into each log at 5 random places, one per run, after the date, host and level
of a line nearby. That is 960 runs for each row below.

| Error | Written | Budget | Shown | Mixed | Left out |
|---|---|---|---|---|---|
| With an error word | once | 2,000 (default) | **90%** | 4% | 7% |
| | | 500 | **75%** | 2% | 23% |
| | | 8,000 | **94%** | 5% | 1% |
| Without one | once | 2,000 (default) | **64%** | 4% | 33% |
| | | 500 | **18%** | 2% | 80% |
| | | 8,000 | **90%** | 4% | 5% |
| With an error word | 5 times | 2,000 (default) | **90%** | 1% | 9% |
| | | 500 | **69%** | 1% | 30% |
| | | 8,000 | **99%** | 0% | 1% |
| Without one | 5 times | 2,000 (default) | **69%** | 6% | 25% |
| | | 500 | **18%** | 5% | 77% |
| | | 8,000 | **94%** | 1% | 5% |

The result depends mostly on how varied the log is. These are the errors written once, at the
default budget:

| Log | Shown, with an error word | Shown, without one |
|---|---|---|
| Apache, HDFS, HPC, OpenSSH, Spark, Windows | 100% | 100% |
| HealthApp | 100% | 87% |
| Thunderbird | 100% | 57% |
| BGL | 97% | 10% |
| Zookeeper | 97% | 23% |
| Proxifier | 92% | 38% |
| Linux | 90% | 82% |
| Android | 85% | 27% |
| Hadoop | 85% | 0% |
| OpenStack | 82% | 97% |
| Mac | 12% | 0% |

### Lines that are rare in the logs themselves

602 labelled types occur exactly once in their log. Most are not errors, but they are the "rare
lines" that logscan says it keeps, and nobody chose them for this test.

| Budget | Shown | Mixed | Left out |
|---|---|---|---|
| 2,000 (default) | 132 (22%) | 95 (16%) | 375 (62%) |
| 500 | 37 (6%) | 15 (2%) | 550 (91%) |
| 8,000 | 326 (54%) | 166 (28%) | 110 (18%) |

Of the 76 with an error word, the default budget showed 32 (42%).

A larger budget helps with what is left out, but not with what is mixed. In the HPC log, for example,
temperature reports that end in `normal`, `warning` and `critical` share one pattern.

### Alerts marked by operators

The operators of the BGL supercomputer marked 143 of the 2,000 lines as alerts, of 15 types. The
default summary showed 6 types, a budget of 500 showed 2, and one of 8,000 showed all 15.

## 3. Compression

| Log | Log, tokens | Default summary | Smaller by | Patterns left out | 500-token summary | Patterns left out |
|---|---|---|---|---|---|---|
| Android | 69,270 | 2,062 | 34x | 66 of 106 | 134x | 99 of 106 |
| Apache | 42,310 | 407 | 104x | 0 of 12 | 104x | 0 of 12 |
| BGL | 78,788 | 2,089 | 38x | 47 of 84 | 149x | 73 of 84 |
| HDFS | 71,462 | 814 | 88x | 0 of 16 | 136x | 6 of 16 |
| HPC | 37,294 | 1,470 | 25x | 0 of 35 | 70x | 22 of 35 |
| Hadoop | 95,738 | 2,072 | 46x | 65 of 98 | 187x | 90 of 98 |
| HealthApp | 46,364 | 2,115 | 22x | 25 of 74 | 88x | 62 of 74 |
| Linux | 53,622 | 2,126 | 25x | 44 of 94 | 101x | 84 of 94 |
| Mac | 79,354 | 2,054 | 39x | 346 of 377 | 155x | 369 of 377 |
| OpenSSH | 55,804 | 1,039 | 54x | 0 of 24 | 109x | 13 of 24 |
| OpenStack | 148,280 | 1,825 | 81x | 0 of 33 | 290x | 26 of 33 |
| Proxifier | 59,241 | 2,054 | 29x | 66 of 102 | 113x | 93 of 102 |
| Spark | 48,567 | 1,803 | 27x | 0 of 33 | 95x | 23 of 33 |
| Thunderbird | 80,798 | 2,097 | 38x | 113 of 149 | 153x | 139 of 149 |
| Windows | 70,859 | 1,960 | 36x | 0 of 45 | 135x | 34 of 45 |
| Zookeeper | 69,473 | 2,086 | 33x | 23 of 62 | 134x | 53 of 62 |

The median is 37 times at the default budget. A summary never grows far past its budget, so a log
ten times longer is compressed about ten times more once the budget is full. That says little about
quality: always read the number next to the patterns left out.

Tokens are estimated as characters / 4, as logscan does.

## What this doesn't measure

- **Large logs.** The labelled samples have 2,000 lines. A longer log usually has more patterns, so
  more would be left out at the same budget.
- **JSON logs.** Loghub has none.
- **Whether an AI or a person reaches the right conclusion** from a summary.
- **Every error.** The 24 messages are our choice. Real error lines often have a level such as `ERROR`,
  which logscan looks for. Here they follow a header without one, which is the harder case.

## Run it again

You need Rust, Python 3.10 or later, and a network connection. It takes about a minute.

```bash
cd benchmarks/accuracy
cargo build --release
python run.py
```

This downloads the logs to `data/` and writes `results/`. The random places are seeded, so the
results are the same every time. To repeat the Drain columns, see the top of
[`drain_baseline.py`](drain_baseline.py).

## The logs

The logs are not in this repository. Their
[licence](https://github.com/logpai/loghub/blob/master/LICENSE) makes them freely available for
research or academic work, and asks users to refer to Loghub and cite its paper:

Jieming Zhu, Shilin He, Pinjia He, Jinyang Liu, Michael R. Lyu. [Loghub: A Large Collection of
System Log Datasets for AI-driven Log Analytics](https://arxiv.org/abs/2008.06448). ISSRE, 2023.
