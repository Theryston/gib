#!/usr/bin/env python3
"""Summarize measured JSON Lines with nearest-rank p95 and paired legacy ratios."""

import argparse
from collections import defaultdict
import json
from math import ceil
from pathlib import Path
from statistics import median

METRIC_UNITS = {
    "wall_seconds": "s",
    "publishing_to_outcome_seconds": "s",
    "index_first_write_to_commit_ack_seconds": "s",
    "legacy_catalog_to_head_seconds": "s",
    "open_ns": "ns",
    "catch_up_ns": "ns",
    "first_path_page_ns": "ns",
    "first_revision_page_ns": "ns",
    "first_directory_page_ns": "ns",
    "cpu_user_seconds": "s",
    "cpu_system_seconds": "s",
    "peak_rss_kib": "KiB",
    "uploaded_bytes": "B",
    "data_pack_bytes_uploaded": "B",
    "source_bytes_read": "B",
    "peak_reserved_bytes": "B",
    "peak_processing_workers": "workers",
    "requests": "requests",
    "request_p50_seconds": "s",
    "request_p95_seconds": "s",
}


def metrics(group, field):
    observed = []
    for row in group:
        value = row.get(field)
        if value is None:
            for section in ("reported", "outcome", "trace"):
                value = row.get(section, {}).get(field)
                if value is not None:
                    break
        if value is not None:
            observed.append(value)
    if not observed:
        return None
    observed.sort()
    return (len(observed), median(observed), observed[ceil(0.95 * len(observed)) - 1])


def report(samples):
    groups = defaultdict(list)
    repetitions = defaultdict(dict)
    for row in samples:
        phase = row.get("phase")
        if not phase or row.get("kind") == "summary":
            continue
        if "engine" in row:
            label = row["engine"]
            repetitions[(label, phase)][row["repetition"]] = row["wall_seconds"]
        elif "provider" in row:
            label = f'{row["provider"]}-{"encrypted" if row["encrypted"] else "clear"}'
        else:
            label = row["workload"]
        groups[label, phase].append(row)
    for (label, phase), rows in groups.items():
        print(f"\n{label} / {phase}")
        for field, unit in METRIC_UNITS.items():
            result = metrics(rows, field)
            if result is not None:
                count, middle, upper = result
                print(f"  {field}  n={count}  p50={middle:.6g}  p95={upper:.6g} {unit}")

    for phase in ("unchanged", "small-change"):
        candidate = repetitions["candidate", phase]
        for engine in ("legacy-ordinary", "legacy-parent", "restic"):
            reference = repetitions[engine, phase]
            paired = [candidate[run] / reference[run] for run in sorted(candidate.keys() & reference.keys())]
            if paired:
                print(f"\n{phase} candidate/{engine}, n={len(paired)} "
                      f"p50={median(paired):.3f} p95={sorted(paired)[ceil(0.95 * len(paired)) - 1]:.3f}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("jsonl", nargs="+", type=Path)
    options = parser.parse_args()
    for path in options.jsonl:
        with path.open() as stream:
            samples = [json.loads(line) for line in stream if line.strip()]
        print(f"\n{path.name}")
        report(samples)


if __name__ == "__main__":
    main()
