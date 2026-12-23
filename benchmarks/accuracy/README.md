# How accurate is logscan?

Three measurements of logscan **0.3.0**, as published on crates.io, with its default settings:

1. **Grouping:** does it group lines the way a person would?
2. **Finding errors:** when an error is hidden in a real log, does it show up in the summary?
3. **Compression:** how much smaller is the summary than the log?

The logs are the 16 samples of [Loghub](https://github.com/logpai/loghub), 2,000 lines each, from
real servers, supercomputers, phones and desktop programs. People have labelled every line with
its type.

**These logs are no longer unseen.** Version 0.1.1 was measured before anyone had tuned logscan on
them. The results showed what to improve, and some of the changes since then were tried out on these
same logs. So the gains over 0.1.1 may be smaller on other logs. To check the error finding, we wrote
a second list of messages after those changes. It gives the same picture.

## Results in short

- **Grouping: 0.72 on whole lines (0.44 in 0.1.1), 0.80 on messages alone (0.78).** This is the share
  of lines put in exactly the right group. Published parsers are measured on messages alone, after
  being told each log's format. There, Drain scores 0.70 with one setting for all logs and 0.87 when
  tuned for each.
- **Finding errors, default budget: 99% of hidden errors were shown if they contain a word such as
  "error" or "failed" (90% in 0.1.1), and 74% if they don't (64%).** With a budget of 800 tokens it is
  83% and 17%.
- **Rare lines are not always kept.** Of the 602 types that occur only once in these logs, the
  default summary showed 231 (38%, was 22%). 61 were mixed into a pattern with other lines, and 310
  were left out because they didn't fit. A budget of 12,800 tokens showed 437 (73%).
- **Compression: 22 to 192 times smaller, typically 38,** for these 2,000-line logs. Because the
  budget caps the size of a summary, this grows with the size of the log.

## 1. Grouping

The metric is *grouping accuracy*, which papers on log parsing report ([Zhu et al.,
2019](https://arxiv.org/abs/1811.03509)). A line counts as right only if its group holds all the
lines of its labelled type and no others. One stray line makes the whole group wrong.

| Log | Labelled types | logscan patterns | logscan, whole lines | in 0.1.1 | logscan, message only | in 0.1.1 | Drain, untuned | Drain, tuned |
|---|---|---|---|---|---|---|---|---|
| Android | 166 | 151 | 0.845 | 0.491 | 0.814 | 0.807 | 0.570 | 0.911 |
| Apache | 6 | 6 | 1.000 | 0.000 | 1.000 | 1.000 | 1.000 | 1.000 |
| BGL | 120 | 121 | 0.845 | 0.811 | 0.868 | 0.857 | 0.963 | 0.963 |
| HDFS | 14 | 16 | 0.998 | 0.998 | 0.998 | 0.998 | 0.998 | 0.998 |
| HPC | 46 | 39 | 0.425 | 0.204 | 0.905 | 0.900 | 0.741 | 0.887 |
| Hadoop | 114 | 102 | 0.963 | 0.030 | 0.965 | 0.964 | 0.948 | 0.948 |
| HealthApp | 75 | 75 | 1.000 | 0.983 | 1.000 | 0.983 | 0.576 | 0.780 |
| Linux | 118 | 89 | 0.614 | 0.058 | 0.693 | 0.693 | 0.232 | 0.690 |
| Mac | 341 | 301 | 0.668 | 0.204 | 0.766 | 0.727 | 0.735 | 0.786 |
| OpenSSH | 27 | 24 | 0.787 | 0.787 | 0.787 | 0.787 | 0.718 | 0.787 |
| OpenStack | 43 | 33 | 0.242 | 0.242 | 0.427 | 0.321 | 0.331 | 0.733 |
| Proxifier | 8 | 102 | 0.000 | 0.000 | 0.000 | 0.000 | 0.025 | 0.526 |
| Spark | 36 | 33 | 0.922 | 0.922 | 0.924 | 0.924 | 0.922 | 0.920 |
| Thunderbird | 149 | 150 | 0.655 | 0.654 | 0.961 | 0.953 | 0.955 | 0.955 |
| Windows | 50 | 47 | 0.574 | 0.571 | 0.696 | 0.571 | 0.568 | 0.997 |
| Zookeeper | 50 | 51 | 0.967 | 0.035 | 0.967 | 0.967 | 0.967 | 0.967 |
| **Mean** | | | **0.719** | 0.437 | **0.798** | 0.778 | **0.703** | **0.865** |

- **Whole lines** is what users get: the log goes in as it is.
- **Message only** is the fair comparison with published parsers, because they are told each log's
  format and never see the date, host or level.
- **Drain** is the parser whose method logscan uses, in its authors' version. *Tuned* uses their
  settings and regular expressions for each log, and reproduces
  [their published results](https://github.com/logpai/logparser/tree/main/logparser/Drain#benchmark)
  exactly. *Untuned* uses the same settings for every log.

Most of the gain on whole lines is from the start of the line: in 0.1.1, times such as
`18:01:47,978` and names of days and months split one message over several patterns. What still goes
wrong:

- **Names that take many values** split a message. Proxifier's lines start with a program name such as
  `chrome.exe`, so its 8 types become 102 patterns and it scores 0.
- **Messages that differ in one word** are merged. In OpenStack, `VM Started`, `VM Paused` and
  `VM Resumed` share the pattern `VM <*>`. In HPC, so do the states of a partition.

`results/grouping.csv` also has the F1 score of group accuracy, which counts every group once
however many lines it has. Its means are 0.762 for whole lines and 0.831 for messages only (0.572 and
0.803 in 0.1.1), against 0.730 and 0.749 for untuned and tuned Drain.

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

The changes after 0.1.1 were tried out with these messages. So [`messages-new.csv`](messages-new.csv)
has 24 others, twelve of each kind, written after the changes and also before running anything.

Each message was written into each log at 5 random places, one per run, after the date, host and level
of a line nearby. That is 960 runs for each number below.

| Error | Written | Budget | Shown | in 0.1.1 | Shown, new messages | in 0.1.1 |
|---|---|---|---|---|---|---|
| With an error word | once | 3,400 (default) | **99%** | 90% | **99%** | 91% |
| | | 800 | **83%** | 75% | **84%** | 77% |
| | | 12,800 | **100%** | 94% | **100%** | 96% |
| Without one | once | 3,400 (default) | **74%** | 64% | **72%** | 62% |
| | | 800 | **17%** | 18% | **16%** | 16% |
| | | 12,800 | **96%** | 90% | **96%** | 90% |
| With an error word | 5 times | 3,400 (default) | **94%** | 90% | **94%** | 89% |
| | | 800 | **72%** | 69% | **72%** | 69% |
| | | 12,800 | **100%** | 99% | **100%** | 100% |
| Without one | 5 times | 3,400 (default) | **76%** | 69% | **75%** | 69% |
| | | 800 | **20%** | 18% | **18%** | 17% |
| | | 12,800 | **99%** | 94% | **99%** | 94% |

Almost all the others were left out because they didn't fit. At most 1.5% were mixed with other lines.

Budgets are not directly comparable by number, because logscan now counts 2.5 characters per token
instead of 4. For 0.1.1 the budgets were 2,000, 500 and 8,000, which give summaries of about the same
length: 6% shorter for the default, equal for the others.

The result depends mostly on how varied the log is. These are the errors written once that were
shown at the default budget:

| Log | With an error word | Without one | New messages, with an error word | New messages, without one |
|---|---|---|---|---|
| Apache, HDFS, HPC, OpenSSH, Spark, Windows, Zookeeper | 100% | 100% | 100% | 100% |
| HealthApp | 100% | 98% | 100% | 100% |
| Linux | 100% | 100% | 100% | 98% |
| OpenStack | 100% | 97% | 100% | 85% |
| Android | 100% | 73% | 100% | 63% |
| Thunderbird | 100% | 60% | 100% | 65% |
| Proxifier | 100% | 53% | 100% | 42% |
| Hadoop | 100% | 0% | 100% | 0% |
| BGL | 97% | 0% | 100% | 0% |
| Mac | 80% | 0% | 87% | 0% |

**An error without an error word is easily lost in a log with many rare lines.** In BGL, Hadoop and
Mac, not one was shown at the default budget. For BGL that is worse than in 0.1.1, which showed 10%.
If the header says that lines are left out, raise `--max-tokens`.

### Lines that are rare in the logs themselves

602 labelled types occur exactly once in their log. Most are not errors, but they are the "rare
lines" that logscan says it keeps, and nobody chose them for this test.

| Budget | Shown | in 0.1.1 | Mixed | Left out |
|---|---|---|---|---|
| 3,400 (default) | 231 (38%) | 132 (22%) | 61 (10%) | 310 (51%) |
| 800 | 48 (8%) | 37 (6%) | 22 (4%) | 532 (88%) |
| 12,800 | 437 (73%) | 326 (54%) | 109 (18%) | 56 (9%) |

Of the 76 with an error word, the default budget showed 50 (66%, was 42%).

A larger budget helps with what is left out, but not with what is mixed.

### Alerts marked by operators

The operators of the BGL supercomputer marked 143 of the 2,000 lines as alerts, of 15 types. The
default summary showed 9 types (6 in 0.1.1), a budget of 800 showed 1 (was 2), and one of 12,800
showed all 15.

## 3. Compression

| Log | Log, tokens | Default summary | Smaller by | Patterns left out | 800-token summary | Patterns left out |
|---|---|---|---|---|---|---|
| Android | 110,831 | 3,278 | 34x | 91 of 151 | 145x | 140 of 151 |
| Apache | 67,696 | 353 | 192x | 0 of 6 | 192x | 0 of 6 |
| BGL | 126,061 | 3,336 | 38x | 61 of 121 | 163x | 106 of 121 |
| HDFS | 114,339 | 1,011 | 113x | 0 of 16 | 152x | 5 of 16 |
| HPC | 59,671 | 2,019 | 30x | 0 of 39 | 77x | 23 of 39 |
| Hadoop | 153,180 | 3,335 | 46x | 57 of 102 | 198x | 93 of 102 |
| HealthApp | 74,183 | 3,311 | 22x | 13 of 75 | 95x | 61 of 75 |
| Linux | 85,795 | 3,347 | 26x | 24 of 89 | 112x | 77 of 89 |
| Mac | 126,966 | 3,325 | 38x | 252 of 301 | 164x | 290 of 301 |
| OpenSSH | 89,287 | 1,510 | 59x | 0 of 24 | 117x | 13 of 24 |
| OpenStack | 237,248 | 2,129 | 111x | 0 of 33 | 310x | 23 of 33 |
| Proxifier | 94,785 | 3,342 | 28x | 56 of 102 | 121x | 92 of 102 |
| Spark | 77,707 | 2,032 | 38x | 0 of 33 | 106x | 22 of 33 |
| Thunderbird | 129,278 | 3,274 | 40x | 86 of 150 | 168x | 136 of 150 |
| Windows | 113,374 | 2,695 | 42x | 0 of 47 | 146x | 34 of 47 |
| Zookeeper | 111,157 | 3,297 | 34x | 3 of 51 | 144x | 39 of 51 |

The median is 38 times at the default budget, about the same as in 0.1.1. A summary never grows far
past its budget, so a log ten times longer is compressed about ten times more once the budget is full.
That says little about quality: always read the number next to the patterns left out.

Tokens are estimated as characters / 2.5, as logscan does.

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
