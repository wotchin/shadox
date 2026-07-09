#!/usr/bin/env python3
import csv
import json
import sys
from collections import defaultdict
from pathlib import Path


def main() -> int:
    raw_path = Path("raw/orders.csv")
    if not raw_path.exists():
        print("run this script from the data demo workspace root", file=sys.stderr)
        return 64

    rows = []
    with raw_path.open(newline="") as handle:
        for row in csv.DictReader(handle):
            row["amount"] = float(row["amount"])
            rows.append(row)

    Path("features").mkdir(exist_ok=True)
    Path("reports").mkdir(exist_ok=True)
    Path("charts").mkdir(exist_ok=True)
    Path("tmp").mkdir(exist_ok=True)

    totals = defaultdict(float)
    for row in rows:
        totals[row["customer"]] += row["amount"]

    with Path("features/customer_totals.csv").open("w", newline="") as handle:
        writer = csv.writer(handle)
        writer.writerow(["customer", "total_amount"])
        for customer, amount in sorted(totals.items()):
            writer.writerow([customer, f"{amount:.2f}"])

    Path("reports/quality.md").write_text(
        "# Data Quality Report\n\n"
        f"- rows: {len(rows)}\n"
        f"- customers: {len(totals)}\n"
        f"- min_amount: {min(row['amount'] for row in rows):.2f}\n"
    )

    Path("charts/revenue.svg").write_text(render_tiny_chart(totals))
    with Path("tmp/partial-export.jsonl").open("w") as handle:
        for row in rows:
            handle.write(json.dumps(row, sort_keys=True) + "\n")

    bad_rows = [row for row in rows if row["amount"] < 0]
    if bad_rows:
        print("validation failed after writing derived artifacts", file=sys.stderr)
        print(f"negative amount rows: {[row['order_id'] for row in bad_rows]}", file=sys.stderr)
        return 2

    return 0


def render_tiny_chart(totals: dict[str, float]) -> str:
    bars = []
    x = 24
    for customer, amount in sorted(totals.items()):
        height = max(8, int(abs(amount)))
        y = 120 - height
        bars.append(f'<rect x="{x}" y="{y}" width="34" height="{height}" fill="#4FA7FF"/>')
        bars.append(f'<text x="{x}" y="142" font-size="10" fill="#334155">{customer}</text>')
        x += 62
    return (
        '<svg width="260" height="160" viewBox="0 0 260 160" '
        'xmlns="http://www.w3.org/2000/svg">\n'
        '<rect width="260" height="160" fill="#F8FBFF"/>\n'
        + "\n".join(bars)
        + "\n</svg>\n"
    )


if __name__ == "__main__":
    raise SystemExit(main())
