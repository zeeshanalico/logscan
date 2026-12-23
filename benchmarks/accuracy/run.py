"""Measure how accurate logscan 0.3.0 is on 16 real, hand-labelled logs.

    cargo build --release
    python run.py                # downloads the logs to data/, writes results/*.csv

It needs Python 3.9 or later and nothing else. README.md explains the method and the results.
"""

import csv
import json
import os
import random
import subprocess
import tempfile
import urllib.request
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).parent
DATA = HERE / "data"
RESULTS = HERE / "results"
PROBE = HERE / "target" / "release" / "logscan-probe"

LOGHUB = "https://raw.githubusercontent.com/logpai/loghub/dd61d0952749ee7963bde24220d1be5ede023033"
LOGS = (
    "Android Apache BGL HDFS HPC Hadoop HealthApp Linux Mac OpenSSH OpenStack Proxifier Spark "
    "Thunderbird Windows Zookeeper"
).split()

# logscan's default, a smaller one and a larger one. The other two give summaries as long as 500 and
# 8,000 did in 0.1.1, which counted 4 characters per token.
BUDGETS = [3400, 800, 12800]
CHARS_PER_TOKEN = 2.5  # as logscan estimates it
SEEDS = range(5)
REPEATS = [1, 5]  # how many times a hidden error is written to the log

# Messages in the first file were also used to improve logscan after 0.1.1. The second was written
# afterwards, so that it can't have been tuned for.
MESSAGE_FILES = {"original": "messages.csv", "new": "messages-new.csv"}

# Copied from logscan-core 0.3.0: a pattern with one of these gets `!!` and goes first.
ERROR_WORDS = (
    "error fatal panic exception fail timeout refused denied critical abort"
).split()


def has_error_word(text):
    return any(word in text.lower() for word in ERROR_WORDS)


# --- Data -----------------------------------------------------------------------------------


def download(log):
    for suffix in ("", "_structured.csv"):
        path = DATA / f"{log}_2k.log{suffix}"
        if not path.exists():
            path.parent.mkdir(exist_ok=True)
            with urllib.request.urlopen(f"{LOGHUB}/{log}/{path.name}") as response:
                path.write_bytes(response.read())


def load(log):
    """The raw lines of a log, and the message and hand-made label of each."""
    text = (DATA / f"{log}_2k.log").read_bytes().decode()
    lines = [line.rstrip("\r") for line in text.removesuffix("\n").split("\n")]
    with open(DATA / f"{log}_2k.log_structured.csv", encoding="utf-8", newline="") as f:
        rows = list(csv.DictReader(f))
    assert len(lines) == len(rows)
    for line, row in zip(lines, rows):
        assert line.rstrip().endswith(row["Content"].rstrip())
    return lines, rows


def probe(lines):
    """Run logscan on some lines. See src/main.rs for what comes back."""
    with tempfile.NamedTemporaryFile("w", suffix=".log", encoding="utf-8", newline="", delete=False) as f:
        f.write("\n".join(lines) + "\n")
    try:
        out = subprocess.run([PROBE, f.name, *map(str, BUDGETS)], capture_output=True, check=True)
    finally:
        os.unlink(f.name)
    return json.loads(out.stdout)


# --- 1. Grouping ----------------------------------------------------------------------------


def grouping_scores(predicted, truth):
    """Grouping accuracy and F1 score of group accuracy, as log parsers report them.

    A group is right only if it holds all the lines of one labelled type and no others.
    Grouping accuracy is the share of lines in right groups, so it favours frequent types. The
    F1 score counts every group once.
    """
    groups = defaultdict(set)
    types = defaultdict(set)
    for i, (p, t) in enumerate(zip(predicted, truth)):
        groups[p].add(i)
        types[t].add(i)
    type_sets = {frozenset(lines) for lines in types.values()}
    right = [lines for lines in groups.values() if frozenset(lines) in type_sets]
    accuracy = sum(map(len, right)) / len(truth)
    return accuracy, 2 * len(right) / (len(groups) + len(types))


def measure_grouping(log, whole, rows):
    truth = [row["EventId"] for row in rows]
    # Published parsers are told each log's format and see only the message.
    messages = probe([row["Content"] for row in rows])
    accuracy, f1 = grouping_scores(whole["line_patterns"], truth)
    message_accuracy, message_f1 = grouping_scores(messages["line_patterns"], truth)
    return {
        "log": log,
        "labelled_types": len(set(truth)),
        "logscan_patterns": len(whole["patterns"]),
        "accuracy": round(accuracy, 4),
        "f1": round(f1, 4),
        "message_only_accuracy": round(message_accuracy, 4),
        "message_only_f1": round(message_f1, 4),
    }


# --- 2. Finding errors ----------------------------------------------------------------------


def visibility(result, summary, targets):
    """What a reader of the summary sees of the lines numbered `targets` (from 0).

    shown     one of them is printed as an example, or a pattern made only of them is listed
    mixed     their pattern is listed, but it also holds other lines and none of them is printed
    left out  none of their patterns fits in the summary
    """
    counts = Counter(result["line_patterns"][i] for i in targets)
    listed = [p for p in counts if p in summary["frequent"] or p in summary["rare"]]
    for p in listed:
        pattern = result["patterns"][p]
        # Only rare patterns come with an example, which is their first line.
        example_is_target = p in summary["rare"] and pattern["first_line"] - 1 in targets
        if example_is_target or pattern["lines"] == counts[p]:
            return "shown"
    return "mixed" if listed else "left out"


def measure_rare_types(log, whole, rows):
    """Every labelled type that has a single line in the log."""
    counts = Counter(row["EventId"] for row in rows)
    for i, row in enumerate(rows):
        if counts[row["EventId"]] == 1:
            yield {
                "log": log,
                "line": i + 1,
                "error_word": has_error_word(row["Content"]),
                **{s["max_tokens"]: visibility(whole, s, {i}) for s in whole["summaries"]},
            }


def measure_alerts(log, whole, rows):
    """Every type of line that the operators of the BGL supercomputer marked as an alert."""
    alerts = defaultdict(set)
    for i, row in enumerate(rows):
        if row.get("Label", "-") != "-":
            alerts[row["EventId"]].add(i)
    for event, lines in alerts.items():
        yield {
            "log": log,
            "event": event,
            "lines": len(lines),
            "error_word": has_error_word(rows[min(lines)]["Content"]),
            **{s["max_tokens"]: visibility(whole, s, lines) for s in whole["summaries"]},
        }


def hide(lines, rows, message, repeats, rng):
    """Write `message` to random places of a log, each after the header of a line nearby."""
    headers = [line[: line.rstrip().rindex(row["Content"].rstrip())] for line, row in zip(lines, rows)]
    places = sorted(rng.sample(range(len(lines)), repeats))
    out, targets, start = [], set(), 0
    for at in places:
        # A header like `[error]` would give the hidden line away.
        header = next(h for h in headers[at:] + headers if not has_error_word(h))
        out += lines[start:at]
        targets.add(len(out))
        out.append(header + message)
        start = at
    out += lines[start:]
    return out, targets


def measure_hidden(job):
    log, lines, rows, message_set, source, message, repeats, seed = job
    rng = random.Random(f"{log} {message} {repeats} {seed}")
    hidden, targets = hide(lines, rows, message, repeats, rng)
    result = probe(hidden)
    return {
        "log": log,
        "set": message_set,
        "source": source,
        "message": message,
        "error_word": has_error_word(message),
        "repeats": repeats,
        "seed": seed,
        **{s["max_tokens"]: visibility(result, s, targets) for s in result["summaries"]},
    }


# --- 3. Compression -------------------------------------------------------------------------


def measure_compression(log, whole, lines):
    chars = len("\n".join(lines)) + 1
    for summary in whole["summaries"]:
        listed = len(summary["frequent"]) + len(summary["rare"])
        yield {
            "log": log,
            "max_tokens": summary["max_tokens"],
            "log_tokens": round(chars / CHARS_PER_TOKEN),
            "summary_tokens": round(len(summary["text"]) / CHARS_PER_TOKEN),
            "times_smaller": round(chars / len(summary["text"]), 1),
            "patterns": len(whole["patterns"]),
            "patterns_left_out": len(whole["patterns"]) - listed,
        }


# --- Output ---------------------------------------------------------------------------------


def write(name, rows):
    RESULTS.mkdir(exist_ok=True)
    with open(RESULTS / f"{name}.csv", "w", encoding="utf-8", newline="") as f:
        writer = csv.DictWriter(f, rows[0], lineterminator="\n")
        writer.writeheader()
        writer.writerows(rows)


def print_visibility(title, rows):
    print(f"\n{title}")
    for budget in BUDGETS:
        for label, wanted in (("with an error word", True), ("without one", False)):
            seen = Counter(row[budget] for row in rows if row["error_word"] == wanted)
            total = sum(seen.values())
            shares = "  ".join(f"{k} {seen[k]} ({seen[k] / total:.0%})" for k in ("shown", "mixed", "left out"))
            print(f"  {budget:>5} tokens, {label:<19} {total:>5}: {shares}")


def main():
    with ThreadPoolExecutor(os.cpu_count()) as pool:
        list(pool.map(download, LOGS))
        logs = {log: load(log) for log in LOGS}
        whole = dict(zip(LOGS, pool.map(probe, (lines for lines, _ in logs.values()))))

        messages = []
        for message_set, name in MESSAGE_FILES.items():
            with open(HERE / name, encoding="utf-8", newline="") as f:
                messages += [(message_set, *row.values()) for row in csv.DictReader(f)]
        jobs = [
            (log, *logs[log], *message, repeats, seed)
            for log in LOGS
            for message in messages
            for repeats in REPEATS
            for seed in SEEDS
        ]
        hidden = list(pool.map(measure_hidden, jobs))

    grouping, rare, alerts, compression = [], [], [], []
    for log, (lines, rows) in logs.items():
        grouping.append(measure_grouping(log, whole[log], rows))
        rare += measure_rare_types(log, whole[log], rows)
        alerts += measure_alerts(log, whole[log], rows)
        compression += measure_compression(log, whole[log], lines)

    write("grouping", grouping)
    write("rare_types", rare)
    write("alerts", alerts)
    write("hidden_errors", hidden)
    write("compression", compression)

    print("Grouping")
    for row in grouping:
        print("  " + "  ".join(f"{v:>11}" for v in row.values()))
    for key in ("accuracy", "f1", "message_only_accuracy", "message_only_f1"):
        print(f"  mean {key}: {sum(row[key] for row in grouping) / len(grouping):.3f}")
    print_visibility("Labelled types with a single line", rare)
    print_visibility("Types that BGL's operators marked as alerts", alerts)
    for message_set in MESSAGE_FILES:
        for repeats in REPEATS:
            print_visibility(
                f"Hidden errors, {message_set} messages, written {repeats}x",
                [r for r in hidden if (r["set"], r["repeats"]) == (message_set, repeats)],
            )
    print("\nCompression")
    for row in compression:
        print("  " + "  ".join(f"{v:>11}" for v in row.values()))


if __name__ == "__main__":
    main()
