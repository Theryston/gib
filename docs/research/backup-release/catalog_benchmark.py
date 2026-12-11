#!/usr/bin/env python3
"""Benchmark the public read-only catalog and exact retained revision restore."""

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import stat
import subprocess
import tempfile
from time import perf_counter

from local_benchmark import digest

COLUMNS = (
    "indexed", "committed", "open_ns", "catch_up_ns", "first_path_page_ns",
    "first_revision_page_ns", "first_directory_page_ns", "paths", "revisions", "directory",
)


def run(args, root, home):
    env = {**os.environ, "HOME": str(home), "XDG_CACHE_HOME": str(home / "cache"), "TMPDIR": str(root)}
    with tempfile.TemporaryFile(dir=root) as out, tempfile.TemporaryFile(dir=root) as err:
        start = perf_counter()
        process = subprocess.Popen(args, cwd=root, env=env, stdout=out, stderr=err)
        _, status, usage = os.wait4(process.pid, 0)
        elapsed = perf_counter() - start
        process.returncode = os.waitstatus_to_exitcode(status)
        if process.returncode:
            err.seek(0)
            raise RuntimeError(f"{args}: {err.read().decode(errors='replace')}")
        out.seek(0)
        return out.read().decode(), elapsed, usage.ru_maxrss


def repo_state(repo):
    return {key.name: (key.stat().st_size, key.stat().st_mtime_ns) for key in repo.iterdir() if key.is_file()}


@contextmanager
def read_only(repo):
    paths = [repo, *repo.rglob("*")]
    modes = [stat.S_IMODE(path.stat().st_mode) for path in paths]
    try:
        for path, mode in zip(paths, modes, strict=True):
            path.chmod(mode & ~0o222)
        yield
    finally:
        for path, mode in zip(paths, modes, strict=True):
            path.chmod(mode)


def profile(binary, root, width, generations, repetitions):
    source = root / "source"
    source.mkdir(parents=True)
    repo = root / "repository"
    home = root / "home"
    home.mkdir()
    for index in range(width):
        (source / f"file-{index:05}").write_text(f"initial contents {index:05}\n")
    gone = source / "lost-from-latest"
    original = b"historical path bytes\n"
    gone.write_bytes(original)
    original_id, _, _ = run([binary, "backup", repo, source], root, home)
    original_id = original_id.split()[0]
    edited = source / "file-00000"
    for revision in range(1, generations):
        edited.write_text(f"revised contents {revision:05}\n")
        run([binary, "backup", repo, source], root, home)

    # A fresh process restores the old payload before any catalog query or cache.
    early = root / "early-restore"
    run([binary, "restore", repo, original_id, early, gone.name], root, home)
    assert (early / gone.name).read_bytes() == original
    base = repo_state(repo)

    def catalog(cache, phase, repetition):
        result, elapsed, peak = run([binary, "catalog", repo, cache, "10000"], root, home)
        row = dict(zip(COLUMNS, map(int, result.split()), strict=True))
        assert row["indexed"] == row["committed"]
        print(json.dumps({
            "workload": root.name, "width": width, "retained": row["committed"],
            "phase": phase, "repetition": repetition, "wall_seconds": elapsed,
            "peak_rss_kib": peak, **row,
        }), flush=True)

    caches = [root / f"projection-{run_id}" for run_id in range(repetitions)]
    with read_only(repo):
        for run_id, cache in enumerate(caches, 1):
            catalog(cache, "rebuild", run_id)
    assert repo_state(repo) == base, "catalog writes were observed in the repository"

    gone.unlink()
    run([binary, "backup", repo, source], root, home)
    base = repo_state(repo)
    with read_only(repo):
        for run_id, cache in enumerate(caches, 1):
            catalog(cache, "one_commit", run_id)
            catalog(cache, "warm", run_id)
        result, elapsed, peak = run([binary, "history", repo, gone.name], root, home)
    recovered, name = result.strip().split(" ", 1)
    assert name == f'"{gone.name}"'
    target = root / "historical-restore"
    run([binary, "restore", repo, recovered, target, gone.name], root, home)
    assert (target / gone.name).read_bytes() == original
    assert repo_state(repo) == base
    print(json.dumps({
        "workload": root.name, "phase": "recover_deleted_path", "snapshot": recovered,
        "verified_bytes": len(original), "no_repository_writes": True,
        "wall_seconds": elapsed, "peak_rss_kib": peak,
    }), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--consumer", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path, required=True)
    parser.add_argument("--repetitions", type=int, default=5)
    options = parser.parse_args()
    consumer = options.consumer.resolve()
    print(json.dumps({"consumer_sha256": digest(consumer), "repetitions": options.repetitions}), flush=True)
    with tempfile.TemporaryDirectory(prefix="gib-catalog-", dir=options.work_dir) as directory:
        root = Path(directory)
        profile(consumer, root / "wide", 5000, 1, options.repetitions)
        profile(consumer, root / "long", 8, 128, options.repetitions)


if __name__ == "__main__":
    main()
