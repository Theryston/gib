#!/usr/bin/env python3
"""Measure both installed Gib versions on identical disposable loopback providers."""
import argparse
from collections import Counter
from contextlib import ExitStack
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from time import sleep

from local_benchmark import AUTHOR, capture, digest, positive, verify_restore, write_payload
from provider_benchmark import (
    ACCESS, BUCKET, HOST, PASSWORD, SECRET, USER, http_recorder,
    provider_process, unused_port,
)

ENGINES = ("legacy-parent", "candidate")


def run_round(options, folder, home, backend, engine, repetition, emit):
    old = engine.startswith("legacy")
    binary = options.legacy if old else options.candidate
    source = folder / "source"
    source.mkdir()
    backing = folder / "storage"
    backing.mkdir()
    scratch = folder / "scratch"
    scratch.mkdir()
    env = dict(os.environ, HOME=str(home), USERPROFILE=str(home), NO_COLOR="1", TMPDIR=str(scratch))
    env.update({name: str(home / name.lower()) for name in ("XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME")})
    command = [binary, "--mode", "json"]
    reference_key = "backup" if old else "snapshot_id"

    with ExitStack() as stack:
        port = unused_port()
        if backend == "s3":
            arguments = [
                options.versity, "--quiet", "--port", f"{HOST}:{port}", "--access",
                ACCESS, "--secret", SECRET, "posix", backing,
            ]
        else:
            (backing / "vault").mkdir()
            arguments = [
                options.rclone, "--config", folder / "rclone.conf", "--cache-dir",
                folder / "vfs-cache", "serve", "webdav", backing, "--addr",
                f"{HOST}:{port}", "--user", USER, "--pass", PASSWORD, "--vfs-cache-mode", "off",
            ]
        stack.enter_context(provider_process(arguments, port, folder / "provider.log"))
        if backend == "s3":
            subprocess.run(
                ["curl", "--silent", "--show-error", "--fail", "--noproxy", "*",
                 "--aws-sigv4", "aws:amz:us-east-1:s3", "--user", f"{ACCESS}:{SECRET}",
                 "-X", "PUT", f"http://{HOST}:{port}/{BUCKET}"],
                check=True, stdout=subprocess.DEVNULL,
            )
        proxy_port, requests, _ = stack.enter_context(http_recorder(
            port, options.delay_ms / 1000, 0, False,
        ))
        endpoint = f"http://{HOST}:{proxy_port}"
        if backend == "s3":
            parameters = [
                "--region", "us-east-1", "--access-key", ACCESS, "--secret-key", SECRET,
                "--bucket", BUCKET, "--endpoint", endpoint,
            ]
        else:
            parameters = ["--url", f"{endpoint}/vault/", "--username", USER, "--password", PASSWORD]
        if old:
            capture([*command, "config", "--author", AUTHOR], cwd=source, env=env, timeout=60)
        capture([*command, "storage", "add", "-n", "bench", "-t", backend, *parameters],
                cwd=source, env=env, timeout=60)
        selection = ["--storage", "bench", "--key", "fixture", "--no-config"]
        files = {
            Path(f"item-{index:05}"): write_payload(source, Path(f"item-{index:05}"), 106, 0, options.bytes_per_file, False)
            for index in range(options.files)
        }
        first = next(iter(files))
        prior = {first: files[first]}

        def measure(phase, args, expected=None):
            requests.clear()
            lines, sample = capture([*command, *args], cwd=source, env=env, timeout=120)
            sample.pop("argv")
            sleep(0.01)
            result = next(row["data"] for row in reversed(lines) if row["type"] == "output")
            sample.update(
                kind="sample", engine=engine, repetition=repetition, phase=phase, provider=backend,
                reported=result,
                http_requests=len(requests),
                methods=dict(Counter(item["method"] for item in requests)),
                http_body_sent_bytes=sum(item["sent"] for item in requests),
                http_body_received_bytes=sum(item["received"] for item in requests),
            )
            if expected is not None:
                sample.update(verify_restore(args[args.index("--target-path") + 1], expected))
            emit(sample)
            return result

        snapshots = []
        for phase in ("initial", "unchanged", "small-change"):
            if phase == "small-change":
                files[first] = write_payload(source, first, 106, 1, options.bytes_per_file + 1, False)
            extra = ["--message", phase] if old else []
            if engine == "legacy-parent" and phase != "initial":
                extra += ["--parent", "latest"]
            output = measure(phase, ["backup", *selection, "--root-path", source, *extra])
            snapshots.append(output[reference_key])
            if not old and phase == "unchanged":
                assert output["source_bytes_read"] == output["data_pack_bytes_uploaded"] == 0
        for phase, snapshot, expected, only in (
            ("restore-full", snapshots[-1], files, None),
            ("restore-selective", snapshots[-1], {first: files[first]}, first),
            ("restore-prior-selective", snapshots[0], prior, first),
        ):
            target = folder / phase
            args = ["restore", *selection, "--backup", snapshot, "--target-path", target]
            if only:
                args += ["--only", only]
            measure(phase, args, expected)
            if phase == "restore-full":
                measure("restore-repeat", args + ([] if old else ["--overwrite"]), expected)


def main():
    parser = argparse.ArgumentParser()
    for flag in ("legacy", "candidate", "versity", "rclone", "work-dir", "output"):
        parser.add_argument("--" + flag, type=Path, required=True)
    parser.add_argument("--backend", choices=("s3", "webdav"), required=True)
    parser.add_argument("--repetitions", type=positive, default=5)
    parser.add_argument("--files", type=positive, default=12)
    parser.add_argument("--bytes-per-file", type=positive, default=262144)
    parser.add_argument("--delay-ms", type=int, default=10)
    options = parser.parse_args()
    if options.delay_ms < 0:
        parser.error("--delay-ms must be nonnegative")
    for name in ("legacy", "candidate", "versity", "rclone", "work_dir"):
        setattr(options, name, getattr(options, name).resolve())
    versions = {engine: {"path": str(binary), "sha256": digest(binary)}
                for engine, binary in zip(ENGINES, (options.legacy, options.candidate))}

    with options.output.open("x") as stream:
        def emit(data):
            print(json.dumps(data), file=stream, flush=True)
        emit({"kind": "environment", "backend": options.backend, "repetitions": options.repetitions,
              "versions": versions, "delay_ms": options.delay_ms, "files": options.files, "bytes_per_file": options.bytes_per_file})
        for repetition in range(1, options.repetitions + 1):
            offset = (repetition - 1) % len(ENGINES)
            for engine in ENGINES[offset:] + ENGINES[:offset]:
                with tempfile.TemporaryDirectory(prefix="gib-pair-", dir=options.work_dir) as work, tempfile.TemporaryDirectory(prefix="gib-pair-home-", dir="/tmp") as home:
                    run_round(options, Path(work), Path(home), options.backend, engine, repetition, emit)
                print(f"completed {options.backend} / {engine} / {repetition}", file=sys.stderr)


if __name__ == "__main__":
    main()
