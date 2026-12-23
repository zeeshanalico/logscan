"""Score the original Drain parser on the same logs, for comparison with logscan.

    python run.py                # downloads the logs
    python -m venv venv && venv/bin/pip install --no-deps -r drain-requirements.txt
    venv/bin/python drain_baseline.py

"tuned" uses the per-log settings that the Drain authors published, and must reproduce the
accuracies in https://github.com/logpai/logparser/tree/main/logparser/Drain#benchmark.
"untuned" uses the same settings for every log and no per-log regular expressions. Both see
only the messages, because the parser is told each log's format.
"""

import contextlib
import csv
import io
import tempfile
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

from logparser import Drain

from run import DATA, LOGS, grouping_scores, load, write

UNTUNED = {"rex": [], "depth": 4, "st": 0.5}


def tuned_settings():
    # The package keeps them in a script that runs the whole benchmark when imported.
    source = (Path(Drain.__file__).parent / "benchmark.py").read_text(encoding="utf-8")
    start = source.index("benchmark_settings = {")
    scope = {}
    exec(source[start : source.index("\n}\n", start) + 2], scope)
    return scope["benchmark_settings"]


def score(log, settings):
    _, rows = load(log)
    name = f"{log}_2k.log"
    with tempfile.TemporaryDirectory() as out, contextlib.redirect_stdout(io.StringIO()):
        if settings is None:
            source = Path(out) / "messages"
            source.mkdir()
            (source / name).write_text("\n".join(r["Content"] for r in rows) + "\n", encoding="utf-8", newline="")
            parser = Drain.LogParser(log_format="<Content>", indir=str(source), outdir=out, **UNTUNED)
        else:
            parser = Drain.LogParser(
                log_format=settings["log_format"],
                indir=str(DATA),
                outdir=out,
                rex=settings["regex"],
                depth=settings["depth"],
                st=settings["st"],
            )
        parser.parse(name)
        with open(Path(out) / f"{name}_structured.csv", encoding="utf-8", newline="") as f:
            predicted = [row["EventId"] for row in csv.DictReader(f)]
    assert len(predicted) == len(rows)
    return grouping_scores(predicted, [row["EventId"] for row in rows])


def main():
    settings = tuned_settings()
    with ProcessPoolExecutor() as pool:
        tuned = pool.map(score, LOGS, [settings[log] for log in LOGS])
        untuned = pool.map(score, LOGS, [None] * len(LOGS))
        rows = [
            {
                "log": log,
                "tuned_accuracy": round(t[0], 4),
                "tuned_f1": round(t[1], 4),
                "untuned_accuracy": round(u[0], 4),
                "untuned_f1": round(u[1], 4),
            }
            for log, t, u in zip(LOGS, tuned, untuned)
        ]
    write("drain", rows)
    for row in rows:
        print("  ".join(f"{v:>11}" for v in row.values()))
    for key in list(rows[0])[1:]:
        print(f"mean {key}: {sum(row[key] for row in rows) / len(rows):.3f}")


if __name__ == "__main__":
    main()
