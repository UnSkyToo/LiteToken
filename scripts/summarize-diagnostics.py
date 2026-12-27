"""Read a local LiteToken trial folder. Emit aggregate measurements to stdout only."""

import argparse
import json
import math
from collections import Counter, defaultdict
from pathlib import Path


def distribution(values):
    values = sorted(values)
    n = len(values)
    return {
        "n": n,
        "p50": round(values[(n - 1) // 2], 3),
        "p95": round(values[math.ceil(n * 0.95) - 1], 3),
        "max": round(values[-1], 3),
    }


def summarize(folder):
    counts = Counter()
    samples = defaultdict(list)
    # Do not echo arbitrary strings or individual timestamps from a log.
    def label(value, allowed):
        return value if value in allowed.split() else "other"

    def observe(name, value, divisor=1):
        if type(value) in (int, float) and math.isfinite(value) and value >= 0:
            samples[name].append(value / divisor)

    for path in sorted(folder.glob("????-??-??.jsonl")):
        if path.is_symlink() or not path.is_file():
            continue
        counts["files"] += 1
        with path.open("rb") as lines:
            for line in lines:
                try:
                    row = json.loads(line)
                    event = row["event"]
                    if event == "start":
                        counts["sessions"] += 1
                        counts["previous_unclosed"] += int(row["previous_unclosed"])
                    elif event == "exit":
                        counts["exits"] += 1
                        counts["dropped"] += int(row["dropped"])
                    elif event == "resource":
                        sample = row["sample"]
                        mode = "window" if sample["main_open"] or sample["tray_open"] else "windows_closed"
                        for field in ("working_bytes", "private_bytes"):
                            observe(f"{mode}.{field[:-6]}_mib", sample[field], 2**20)
                        for field in ("threads", "handles", "cpu_percent"):
                            observe(f"{mode}.{field}", sample[field])
                    elif event == "sync_start":
                        mode = label(row["mode"], "manual automatic settings")
                        counts[f"sync.{mode}"] += 1
                    elif event == "usage_ready":
                        observe("sync.usage_ready.ms", row["elapsed_us"], 1000)
                    elif event == "sync_end":
                        outcome = label(row["outcome"], "ok partial no_sources error config_error store_error superseded")
                        counts[f"sync.{outcome}"] += 1
                        observe("sync.ms", row["elapsed_us"], 1000)
                        if type(row.get("full")) is bool:
                            kind = "full" if row["full"] else "incremental"
                            observe(f"sync.{kind}.ms", row["elapsed_us"], 1000)
                    elif event == "source":
                        tool = label(row["source"], "codex claude opencode agy gemini")
                        observe(f"{tool}.ms", row["elapsed_us"], 1000)
                        for key in ("skipped", "io_errors", "conflicts"):
                            # The same unresolved problem can be observed on successive scans.
                            if row[key] > 0:
                                counts[f"{tool}.checks_with_{key}"] += 1
                    elif event == "maintenance":
                        observe("rollup.ms", row["elapsed_us"], 1000)
                    elif event == "query":
                        read = row["read"]
                        kind = label(read["kind"], "overview tray refresh coverage ranking labels sessions directories session_events review details summary")
                        outcome = label(read["outcome"], "ok stale error cancelled retry")
                        counts[f"query.{outcome}"] += 1
                        if outcome == "ok":
                            observe(f"{kind}.query_ms", read["elapsed_us"], 1000)
                            observe(f"{kind}.queue_ms", read["wait_us"], 1000)
                            if read["cache"] is not None:
                                counts["analysis.cache_reused"] += 1
                    elif event == "ui":
                        action = label(row["activity"], "overview analysis details composition comparison settings main_open tray_open main_results tray_results tray_fresh manual_main manual_tray")
                        observe(f"{action}.redraw_ms", row["us"], 1000)
                    elif event == "fault":
                        area = label(row["area"], "settings_save label_save directory_review file_operation schema sync_state_save source_totals")
                        counts[f"fault.{area}"] += 1
                    elif event in ("idle_trim", "cache_released", "totals"):
                        counts[event] += 1
                except (ValueError, KeyError, UnicodeError, TypeError, OverflowError):
                    counts["invalid_lines"] += 1
    return {"counts": counts, "distributions": {k: distribution(v) for k, v in samples.items()}}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path, help="local diagnostics directory")
    args = parser.parse_args()
    if not args.folder.is_dir() or args.folder.is_symlink():
        parser.error("expected a local diagnostic directory")
    print(json.dumps(summarize(args.folder), indent=2, sort_keys=True))
