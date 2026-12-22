"""Generate or verify a dedicated synthetic LiteToken release fixture."""

import argparse
import json
import sqlite3
from contextlib import closing
from datetime import datetime, timedelta
from pathlib import Path


ROWS = 50_000
SIZE = 1 << 29  # Each source contributes half of the 1 GiB fixture.


def generate(root):
    settings = root / "LiteToken" / "settings.json"
    root.mkdir(parents=True, exist_ok=False)
    settings.parent.mkdir()
    paths = {name: str(root / name) for name in ("opencode", "gemini", "antigravity")}
    now = datetime.now().astimezone().replace(microsecond=0)
    dates = [(now - timedelta(days=d)).isoformat() for d in range(7)]
    width, remainder = divmod(SIZE, ROWS)
    for tool in ("claude", "codex"):
        path = root / f"{tool} 合成用量.jsonl"
        paths[tool] = str(path)
        with path.open("xb") as output:
            for index in range(ROWS):
                row = {"timestamp": dates[index % 7]}
                if tool == "claude":
                    row["type"] = "assistant"
                    row["message"] = {
                        "id": f"message-{index}",
                        "model": "claude-sonnet-4-6",
                        "usage": {
                            "input_tokens": 100,
                            "cache_read_input_tokens": 10,
                            "cache_creation_input_tokens": 2,
                            "output_tokens": 8,
                        },
                    }
                else:
                    row["type"] = "token_usage_record"
                    row["payload"] = {
                        "thread_id": "synthetic",
                        "response_id": f"response-{index}",
                        "model": "gpt-5.4",
                        "usage": {
                            "input_tokens": 200,
                            "cached_input_tokens": 30,
                            "output_tokens": 20,
                        },
                    }
                header = json.dumps(row).encode("ascii")[:-1] + b',"padding":"'
                fill = width + (index < remainder) - len(header) - 3
                output.write(header + b"x" * fill + b'"}\n')
        if path.stat().st_size != SIZE:
            raise ValueError(f"Incorrect sample size for {tool}")
    settings.write_text(json.dumps({"paths": paths}), encoding="utf-8")
    print(f"Created {ROWS * 2:,} events in {root}")


def verify(root):
    database = root / "LiteToken" / "litetoken.sqlite3"
    with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as db:
        # Reverse the sign-bit shift for the small unsigned fixture values.
        results = db.execute(
            "SELECT source, count(*), sum(total_tokens - (-9223372036854775808)) "
            "FROM usage_events GROUP BY source ORDER BY source"
        ).fetchall()
        expected = [("claude", ROWS, ROWS * 120), ("codex", ROWS, ROWS * 220)]
        if results != expected:
            raise ValueError(f"Expected {expected}, got {results}")
        cursors = db.execute(
            "SELECT substr(cursor_key, 1, instr(cursor_key, ':') - 1), byte_offset "
            "FROM sync_cursors ORDER BY cursor_key"
        ).fetchall()
        if cursors != [("claude", SIZE), ("codex", SIZE)]:
            raise ValueError(f"Incorrect committed cursors: {cursors}")
        if db.execute("PRAGMA quick_check").fetchall() != [("ok",)]:
            raise ValueError("SQLite integrity check failed")
        version = db.execute("PRAGMA user_version").fetchone()[0]
        app_id = db.execute("PRAGMA application_id").fetchone()[0]
        if version != 1 or app_id != int.from_bytes(b"LTKN", "big"):
            raise ValueError(f"Unexpected usage database format {version}, ID {app_id}")
        if db.execute("SELECT 1 FROM report_dirty LIMIT 1").fetchone():
            raise ValueError("Incomplete hourly maintenance")
        # Both fixture models use reference pricing, with one policy
        # per row. Verify the summaries independently of the events.
        hourly = db.execute(
            "SELECT source, sum(records), sum(total_tokens - (-9223372036854775808)) "
            "FROM report_hourly GROUP BY source ORDER BY source"
        ).fetchall()
        if hourly != expected:
            raise ValueError(f"Incorrect hourly totals: {hourly}")
        # Per event, in 10^-12 USD. Both inputs include their cache
        # portions after normalization. GPT's 200 includes 30 reads.
        expected_costs = {
            "claude": ROWS * (100 * 3_000_000 + 8 * 15_000_000 + 10 * 300_000 + 2 * 3_750_000),
            "codex": ROWS * (170 * 2_500_000 + 20 * 15_000_000 + 30 * 250_000),
        }
        costs = dict(db.execute(
            "SELECT source, sum(CAST(cost_units AS INTEGER)) FROM report_hourly "
            "GROUP BY source"
        ))
        if costs != expected_costs:
            raise ValueError(f"Expected costs {expected_costs}, got {costs}")
        overview = db.execute(
            "SELECT source, sum(records), sum(total_tokens - (-9223372036854775808)), "
            "sum(CAST(cost_units AS INTEGER)) FROM report_overview GROUP BY source ORDER BY source"
        ).fetchall()
        if overview != [(*row, expected_costs[row[0]]) for row in expected]:
            raise ValueError(f"Incorrect overview totals: {overview}")
        if not db.execute("SELECT 1 FROM report_policy WHERE policy LIKE '1:%'").fetchone():
            raise ValueError("Unexpected hourly policy")
        ownership = db.execute(
            "SELECT source, sum(events), sum(linked) FROM report_owners "
            "GROUP BY source ORDER BY source"
        ).fetchall()
        if ownership != [("claude", ROWS, 0), ("codex", ROWS, ROWS)]:
            raise ValueError(f"Incorrect ownership partitions: {ownership}")
        # Both tools emit at the same seven instants, with one exact
        # reference price per event. Neither uses Codex auto-review.
        bounds = [
            (amount // ROWS).to_bytes(16, "big")
            for amount in sorted(expected_costs.values())
        ]
        hours = db.execute(
            "SELECT DISTINCT timestamp / 3600 FROM usage_events ORDER BY 1"
        ).fetchall()
        ranges = db.execute(
            "SELECT hour, low, high, luna_low, luna_high "
            "FROM report_price_ranges ORDER BY hour"
        ).fetchall()
        if ranges != [(hour, *bounds, *bounds) for (hour,) in hours]:
            raise ValueError("Incorrect per-event hourly price bounds")
    print(results)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("operation", choices=["generate", "verify"])
    parser.add_argument("root", type=Path)
    args = parser.parse_args()
    (generate if args.operation == "generate" else verify)(args.root.resolve())
