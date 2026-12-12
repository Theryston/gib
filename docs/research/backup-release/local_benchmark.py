#!/usr/bin/env python3
"""Isolated Local reference for Gib issue #120. Emits JSON Lines."""

import argparse
from contextlib import ExitStack
from datetime import datetime, timezone
import fcntl
import hashlib
import json
import math
from collections import Counter
import os
from pathlib import Path
import platform
import statistics
import subprocess
import sys
import tempfile
from threading import Timer
from time import perf_counter

AUTHOR = "Fixture <fixture@example.com>"
FIXTURE_PASSWORD = "gib-benchmark-fixture-password"


def positive(value):
    number = int(value)
    if number < 1:
        raise argparse.ArgumentTypeError("expected a positive integer")
    return number


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--legacy", type=Path, help="Gib 0.0.47 executable")
    parser.add_argument("--restic", type=Path, help="Restic 0.20.0 executable")
    parser.add_argument("--candidate", type=Path, help="add a Gib 0.1.0 binary to the same run")
    parser.add_argument("--work-dir", type=Path, required=True, help="parent directory for ephemeral fixtures")
    parser.add_argument("--output", type=Path, help="new JSON Lines file (default stdout)")
    parser.add_argument("--dirs", type=positive, default=50)
    parser.add_argument("--files-per-dir", type=positive, default=100)
    parser.add_argument("--bytes-per-file", type=positive, default=4096)
    parser.add_argument("--changed-files", type=positive, default=1)
    parser.add_argument("--repetitions", type=positive, default=3)
    parser.add_argument("--seed", type=int, default=106)
    parser.add_argument("--legacy-concurrency", type=lambda value: None if value == "default" else positive(value), default=8,
                        help="worker ceiling for the legacy CLI, or 'default' to use its own default")
    parser.add_argument("--encrypt-legacy", action="store_true", help="benchmark legacy with a disposable fixture password")
    parser.add_argument("--encrypt-candidate", action="store_true")
    parser.add_argument("--candidate-arg", action="append", default=[], help="backup-only argument, use --candidate-arg=--flag")
    parser.add_argument("--engine", action="append", choices=("legacy-ordinary", "legacy-parent", "restic", "candidate"))
    parser.add_argument("--metadata-only", action="store_true", help="add chmod-only backup after the edit")
    parser.add_argument("--candidate-revision", help="source Git revision of the candidate")
    parser.add_argument("--insert-bytes", type=positive, help="insert these many random bytes at byte 17")
    parser.add_argument("--profile-phases", action="store_true", help="timestamp JSON progress in a separate run")
    parser.add_argument("--capture-layout", action="store_true", help="inspect candidate objects outside the timed operation")
    parser.add_argument("--compressible", action="store_true", help="use unique repeated blocks instead of random full payloads")
    parser.add_argument("--steady-source", action="store_true",
                        help="reuse one source tree across runs and measure the time to flush each backup after CLI exit")
    args = parser.parse_args()
    selected = args.engine or ["legacy-ordinary", "legacy-parent", "restic"]
    if any(engine.startswith("legacy-") for engine in selected) and not args.legacy:
        parser.error("the legacy engines require --legacy")
    if "restic" in selected and not args.restic:
        parser.error("the Restic reference requires --restic")
    if (args.encrypt_candidate or args.candidate_arg or (args.engine and "candidate" in args.engine)) and not args.candidate:
        parser.error("candidate options require --candidate")
    if args.metadata_only and sys.platform != "linux":
        parser.error("the chmod fixture is scoped to Linux")
    if args.changed_files > args.dirs * args.files_per_dir:
        parser.error("--changed-files exceeds the fixture file count")
    return args


def write_payload(source, relative, seed, revision, length, compressible):
    size = min(4096, length) if compressible else length
    block = hashlib.shake_256(f"{seed}/{revision}/{relative.as_posix()}".encode()).digest(size)
    data = (block * math.ceil(length / size))[:length]
    (source / relative).write_bytes(data)
    return hashlib.sha256(data).hexdigest(), len(data)


def make_fixture(source, options):
    source.mkdir()
    files = {}
    for directory in range(options.dirs):
        base = Path(f"d{directory:06d}")
        (source / base).mkdir()
        for number in range(options.files_per_dir):
            path = base / f"f{number:06d}.bin"
            files[path] = write_payload(source, path, options.seed, 0, options.bytes_per_file, options.compressible)
    return files


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def verify_restore(target, files):
    start = perf_counter()
    actual = {
        path.relative_to(target): (digest(path), path.stat().st_size)
        for path in target.rglob("*")
        if path.is_file()
    }
    if actual != files:
        differing = sorted(path for path in actual.keys() | files.keys() if actual.get(path) != files.get(path))
        raise ValueError(f"{len(differing)} paths differ in {target}: {differing[:3]}")
    return {
        "verification_seconds": perf_counter() - start,
        "verified_files": len(actual),
        "verified_bytes": sum(size for _, size in actual.values()),
    }


def capture(command, *, cwd, env, timestamp=False, timeout=None):
    recorded_command = [str(item) for item in command]
    for flag in ("--password", "--secret-key"):
        if flag in recorded_command:
            recorded_command[recorded_command.index(flag) + 1] = "<fixture credential>"
    with tempfile.TemporaryFile(dir=cwd.parent) as stderr:
        start = perf_counter()
        process = subprocess.Popen(command, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=stderr)
        assert process.stdout is not None
        timer = Timer(timeout, process.kill) if timeout is not None else None
        if timer is not None:
            timer.start()
        lines = []
        try:
            with process.stdout:
                for line in process.stdout:
                    if line.strip():
                        elapsed = perf_counter() - start if timestamp else None
                        lines.append((line, elapsed))
            _, status, usage = os.wait4(process.pid, 0)
            process.returncode = os.waitstatus_to_exitcode(status)
        finally:
            if timer is not None:
                timer.cancel()
                timer.join()
        seconds = perf_counter() - start
        if process.returncode:
            stderr.seek(0)
            detail = (stderr.read(4000) or b"".join(line for line, _ in lines)[:4000]).decode(errors="replace")
            raise RuntimeError(f"command exited {process.returncode} after {seconds:.3f}s: {recorded_command!r}\n{detail}")
        records = []
        for line, elapsed in lines:
            record = json.loads(line)
            if timestamp:
                record["received_seconds"] = elapsed
            records.append(record)
    return records, {
        "argv": recorded_command,
        "wall_seconds": seconds,
        "cpu_user_seconds": usage.ru_utime,
        "cpu_system_seconds": usage.ru_stime,
        "peak_rss_kib": usage.ru_maxrss,
    }


def replace_payload(source, relative, options):
    if options.insert_bytes is None:
        return write_payload(source, relative, options.seed, 1, options.bytes_per_file + 1, options.compressible)
    path = source / relative
    original = path.read_bytes()
    added = hashlib.shake_256(f"insert/{options.seed}/{relative.as_posix()}".encode()).digest(options.insert_bytes)
    edited = original[:17] + added + original[17:]
    path.write_bytes(edited)
    return hashlib.sha256(edited).hexdigest(), len(edited)


def inventory(repository):
    if not repository.is_dir():
        return {}
    result = {}
    for obj in repository.iterdir():
        if obj.is_file():
            stat = obj.stat()
            result[obj.name] = (stat.st_size, stat.st_mtime_ns)
    return result


def bucket(name):
    for key in ("locator-partition", "locator", "tree", "changes", "snapshot", "generation", "pack"):
        if name.startswith(key + "-"):
            return key
    return "other"


def delta(before, after):
    added = set(after) - set(before)
    removed = set(before) - set(after)
    counts = Counter(bucket(key) for key in added)
    sizes = Counter()
    for key in added:
        sizes[bucket(key)] += after[key][0]
    rewritten = Counter(bucket(key) for key in set(before) & set(after) if before[key] != after[key])
    return {
        "added_objects": counts, "added_bytes": sizes, "removed_objects": len(removed),
        "rewritten_objects": rewritten,
    }


def flush_fixture(root):
    start = perf_counter()
    for directory, _, filenames in os.walk(root, topdown=False):
        for filename in filenames:
            path = Path(directory) / filename
            if not path.is_symlink() and path.is_file():
                with path.open("rb") as stream:
                    os.fsync(stream.fileno())
        directory_fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory_fd)
        finally:
            os.close(directory_fd)
    return perf_counter() - start


def run_round(root, home, engine, binary, round_number, options, emit, shared_source=None):
    root.mkdir()
    if shared_source is None:
        source = root / "source"
        files = make_fixture(source, options)
    else:
        source, original_files, original_mode = shared_source
        files = dict(original_files)
        for relative in list(files)[:options.changed_files]:
            write_payload(source, relative, options.seed, 0, options.bytes_per_file, options.compressible)
        if options.metadata_only:
            (source / next(iter(files))).chmod(original_mode)
        flush_fixture(source)
    selected = next(iter(files))
    scratch = root / "scratch"
    scratch.mkdir()
    env = {
        **os.environ, "HOME": str(home), "NO_COLOR": "1", "TMPDIR": str(scratch),
        **{name: str(home / name.lower()) for name in ("XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME")},
    }
    for name in ("RESTIC_PASSWORD", "RESTIC_PASSWORD_COMMAND", "RESTIC_PASSWORD_FILE"):
        env.pop(name, None)

    def measure(phase, args, *, repo_operation=True):
        profile = options.profile_phases and phase in ("initial", "unchanged", "small-change", "metadata-only") and engine != "restic"
        if profile and engine == "candidate":
            args = [*args, "--progress"]
        measure_flush = options.steady_source and phase in ("initial", "unchanged", "small-change", "metadata-only")
        if measure_flush:
            if phase in ("small-change", "metadata-only"):
                flush_fixture(source)
            flush_fixture(root)
        records, sample = capture(args, cwd=source, env=env, timestamp=profile)
        if measure_flush:
            sample["fixture_flush_seconds"] = flush_fixture(root)
        if profile:
            times = {
                record["data"].get("phase", record["data"].get("message")): record["received_seconds"]
                for record in records if record.get("type") == "progress"
            }
            if engine == "candidate":
                sample["publishing_to_outcome_seconds"] = records[-1]["received_seconds"] - times["publishing"]
            else:
                sample["legacy_catalog_to_head_seconds"] = (
                    times["Publishing repository HEAD..."] - times["Updating historical catalog..."]
                )
        sample.update(kind="sample", engine=engine, repetition=round_number, phase=phase)
        if repo_operation:
            kind = "message_type" if engine == "restic" else "type"
            result_type = "summary" if engine == "restic" else "output"
            result = next((record for record in reversed(records) if record.get(kind) == result_type), None)
            if result is None:
                raise ValueError(f"{engine} {phase} returned no definitive JSON outcome")
            sample["reported"] = result if engine == "restic" else result["data"]
        return sample

    if engine == "restic":
        password = root / "password"
        password.write_text(FIXTURE_PASSWORD + "\n")
        password.chmod(0o600)
        command = [binary, "--repo", root / "repo", "--cache-dir", root / "cache", "--password-file", password]
        emit(measure("init", [*command, "init", "--json"], repo_operation=False))
        backup = [*command, "backup", "--json", "."]
        restore = [*command, "restore", "--json"]
    else:
        command = [binary, "--mode", "json"]
        storage = root / "storage"
        storage.mkdir()
        legacy = engine.startswith("legacy-")
        if legacy:
            emit(measure("configure", [*command, "config", "--author", AUTHOR], repo_operation=False))
        emit(measure("register", [*command, "storage", "add", "--name", "bench", "--type", "local", "--path", storage], repo_operation=False))
        repo = ["--storage", "bench", "--key", "fixture", "--no-config"]
        if legacy:
            if options.encrypt_legacy:
                repo += ["--password", FIXTURE_PASSWORD]
        backup = [*command, "backup", *repo, "--root-path", source]
        if legacy and options.legacy_concurrency is not None:
            backup += ["--concurrency", str(options.legacy_concurrency)]
        restore = [*command, "restore", *repo, "--backup"]
    if engine == "candidate":
        backup += options.candidate_arg
        if options.encrypt_candidate:
            password = home / "password"
            password.touch(mode=0o600)
            password.write_text(FIXTURE_PASSWORD + "\n")
            backup += ["--password-file", password]
            restore[-1:-1] = ["--password-file", password]
    layouts = engine == "candidate" and options.capture_layout
    historical_files = {selected: files[selected]}
    reference_key = {"restic": "snapshot_id", "candidate": "snapshot_id"}.get(engine, "backup")
    phases = ["initial", "unchanged", "small-change"]
    if options.metadata_only:
        phases.append("metadata-only")
    for phase in phases:
        if phase == "small-change":
            for relative in list(files)[:options.changed_files]:
                files[relative] = replace_payload(source, relative, options)
        if phase == "metadata-only":
            (source / selected).chmod(0o640)
        phase_args = ["--message", phase] if engine.startswith("legacy-") else []
        if engine == "legacy-parent" and phase != "initial":
            phase_args += ["--parent", "latest"]
        if engine == "candidate" and options.encrypt_candidate and phase == "initial":
            phase_args += ["--encrypt"]
        if layouts:
            before = inventory(storage / "fixture")
        sample = measure(phase, [*backup, *phase_args])
        if layouts:
            sample["persisted_delta"] = delta(before, inventory(storage / "fixture"))
        emit(sample)
        if phase == "initial":
            historical = sample["reported"][reference_key]
        if engine == "candidate" and phase == "unchanged":
            if "--no-cache" not in options.candidate_arg:
                assert sample["reported"]["source_bytes_read"] == 0, sample
            assert sample["reported"]["data_pack_bytes_uploaded"] == 0, sample
            if layouts:
                added = sample["persisted_delta"]["added_objects"]
                assert all(added.get(key, 0) == 0 for key in ("pack", "tree", "locator", "locator-partition")), sample
                assert not sample["persisted_delta"]["rewritten_objects"], sample
    reference = sample["reported"][reference_key]
    restores = [
        ("restore-full", reference, files),
        ("restore-selective", reference, {selected: files[selected]}),
        ("restore-prior-selective", historical, historical_files),
    ]
    for phase, snapshot, expected in restores:
        target = root / phase
        args = [*restore, snapshot, "--target" if engine == "restic" else "--target-path", target]
        if phase != "restore-full":
            args.extend(["--include", f"/{selected}"] if engine == "restic" else ["--only", selected])
        restored = measure(phase, args)
        restored.update(verify_restore(target, expected))
        if options.metadata_only and engine == "candidate" and phase == "restore-selective":
            assert (target / selected).stat().st_mode & 0o777 == 0o640
        emit(restored)


def observe(command):
    result = subprocess.run(command, text=True, capture_output=True, check=False)
    return result.stdout.strip() if not result.returncode else None


def main():
    options = parse_args()
    programs = {}
    if options.legacy:
        programs.update({"legacy-ordinary": options.legacy.resolve(), "legacy-parent": options.legacy.resolve()})
    if options.restic:
        programs["restic"] = options.restic.resolve()
    if options.candidate:
        programs["candidate"] = options.candidate.resolve()
    if options.engine:
        programs = {engine: programs[engine] for engine in options.engine}
    options.work_dir = options.work_dir.resolve()
    lock = (options.work_dir / "release-benchmark.lock").open("a")
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    versions = {
        label: {"path": str(binary), "sha256": digest(binary), "version": observe([binary, "version" if label == "restic" else "--version"])}
        for label, binary in programs.items()
    }
    metadata = {
        "kind": "environment",
        "candidate_revision": options.candidate_revision,
        "compiler": observe(["rustc", "--version"]),
        "load_average": os.getloadavg(),
        "cpu_affinity": sorted(os.sched_getaffinity(0)),
        "filesystem_options": observe(["findmnt", "-T", options.work_dir, "-no", "OPTIONS"]),
        "utc": datetime.now(timezone.utc).isoformat(),
        "platform": platform.platform(),
        "cpu": next((line.partition(":")[2].strip() for line in Path("/proc/cpuinfo").read_text().splitlines() if line.startswith("model name")), None),
        "visible_cpus": len(os.sched_getaffinity(0)),
        "filesystem": observe(["findmnt", "-T", options.work_dir, "-no", "FSTYPE,SOURCE,TARGET"]),
        "fixture": {"dirs": options.dirs, "files_per_dir": options.files_per_dir, "bytes_per_file": options.bytes_per_file, "seed": options.seed, "changed_files": options.changed_files, "repetitions": options.repetitions},
        "legacy_concurrency": options.legacy_concurrency,
        "stable_source": options.steady_source,
        "candidate_args": options.candidate_arg,
        "candidate_encrypted": options.encrypt_candidate,
        "metadata_only": options.metadata_only,
        "insert_bytes": options.insert_bytes,
        "capture_layout": options.capture_layout,
        "profile_phases": options.profile_phases,
        "compressible": options.compressible,
        "legacy_encrypted": options.encrypt_legacy,
        "restic_encrypted": True,
        "versions": versions,
    }
    samples = {}
    output = options.output.open("x") if options.output else sys.stdout

    def emit(record):
        print(json.dumps(record, default=str), file=output, flush=True)
        if record["kind"] == "sample":
            samples.setdefault((record["engine"], record["phase"]), []).append(record["wall_seconds"])

    with ExitStack() as resources:
        if options.output:
            resources.callback(output.close)
        shared = None
        if options.steady_source:
            folder = resources.enter_context(tempfile.TemporaryDirectory(prefix="gib-bench-source-", dir=options.work_dir))
            source = Path(folder) / "source"
            files = make_fixture(source, options)
            shared = (source, files, (source / next(iter(files))).stat().st_mode & 0o777)
        emit(metadata)
        engines = list(programs)
        for round_number in range(1, options.repetitions + 1):
            offset = (round_number - 1) % len(engines)
            for engine in [*engines[offset:], *engines[:offset]]:
                with (
                    tempfile.TemporaryDirectory(prefix=f"gib-benchmark-{engine}-", dir=options.work_dir) as folder,
                    tempfile.TemporaryDirectory(prefix="gib-benchmark-home-", dir="/tmp") as home,
                ):
                    run_round(Path(folder) / "run", Path(home), engine, programs[engine], round_number, options, emit, shared)
                print(f"completed {engine} repetition {round_number}/{options.repetitions}", file=sys.stderr)
        for (engine, phase), durations in samples.items():
            emit({
                "kind": "summary", "engine": engine, "phase": phase, "samples": len(durations),
                "wall_p50_seconds": statistics.median(durations),
                "wall_p95_seconds": sorted(durations)[math.ceil(0.95 * len(durations)) - 1],
            })


if __name__ == "__main__":
    main()
