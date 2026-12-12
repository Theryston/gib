#!/usr/bin/env python3
"""Measure Gib with pinned loopback Versity POSIX and single-process local rclone."""

import argparse
from collections import Counter
from contextlib import ExitStack, contextmanager
import http.client
import http.server
import json
from math import ceil
import os
from pathlib import Path
import re
import signal
import socket
from statistics import median
import subprocess
import tempfile
from threading import Lock, Thread
from time import perf_counter, sleep
from urllib.parse import urlsplit

from local_benchmark import capture, digest, verify_restore, write_payload

HOST = "127.0.0.1"
ACCESS = "fixture-access-key"
SECRET = "fixture-secret-key"
BUCKET = "gib-backups"
USER = "fixture-webdav-user"
PASSWORD = "fixture-webdav-password"


def unused_port():
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        return sock.getsockname()[1]


@contextmanager
def provider_process(command, port, log):
    with log.open("w+b") as stream:
        process = subprocess.Popen(command, stdout=stream, stderr=stream)
        try:
            for _ in range(1200):
                if process.poll() is not None:
                    break
                try:
                    with socket.create_connection((HOST, port), timeout=0.1):
                        break
                except OSError:
                    sleep(0.025)
            else:
                raise RuntimeError("provider never opened its loopback listener")
            if process.poll() is not None:
                stream.seek(0)
                raise RuntimeError(stream.read().decode(errors="replace"))
            yield
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def object_class(path):
    key = urlsplit(path).path.rstrip("/").split("/")[-1]
    for kind in ("locator-partition", "locator", "tree", "changes", "snapshot", "generation", "pack"):
        if key.startswith(kind + "-"):
            return kind
    if "pending" in urlsplit(path).path or key.startswith("pending-"):
        return "pending"
    return "other"


@contextmanager
def http_recorder(upstream_port, delay, transfer_rate, ignore_pack_ranges):
    requests = []
    fault = {"drop_generation_ack": False, "dropped": 0}
    fault_lock = Lock()

    class Recorder(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def request_body(self):
            if self.headers.get("Transfer-Encoding", "").lower() != "chunked":
                return self.rfile.read(int(self.headers.get("Content-Length", "0")))
            data = bytearray()
            while length := int(self.rfile.readline().partition(b";")[0], 16):
                data.extend(self.rfile.read(length))
                assert self.rfile.read(2) == b"\r\n"
            while self.rfile.readline() != b"\r\n":
                pass
            return bytes(data)

        def forward(self):
            start = perf_counter()
            body = self.request_body()
            destination = self.headers.get("Destination")
            headers = {
                key: value for key, value in self.headers.items()
                if key.lower() not in ("connection", "transfer-encoding")
            }
            if ignore_pack_ranges and self.command == "GET" and object_class(self.path) == "pack":
                headers = {key: value for key, value in headers.items() if key.lower() != "range"}
            sleep(delay)
            conn = http.client.HTTPConnection(HOST, upstream_port, timeout=15)
            try:
                if transfer_rate and body:
                    sleep(len(body) / transfer_rate)
                conn.request(self.command, self.path, body=body, headers=headers)
                result = conn.getresponse()
                commit_key = destination or self.path
                is_generation_commit = self.command in ("MOVE", "PUT") and object_class(commit_key) == "generation"
                drop_ack = False
                if is_generation_commit and result.status in (200, 201):
                    with fault_lock:
                        drop_ack = fault["drop_generation_ack"]
                        if drop_ack:
                            fault["drop_generation_ack"] = False
                            fault["dropped"] += 1

                returned = 0
                if drop_ack:
                    result.read()
                else:
                    self.send_response_only(result.status)
                    for key, value in result.getheaders():
                        if key.lower() not in ("connection", "transfer-encoding"):
                            self.send_header(key, value)
                    self.send_header("Connection", "close")
                    self.end_headers()
                    while chunk := result.read(64 * 1024):
                        if transfer_rate:
                            sleep(len(chunk) / transfer_rate)
                        try:
                            self.wfile.write(chunk)
                        except (BrokenPipeError, ConnectionResetError):
                            break
                        returned += len(chunk)
                requests.append({
                    "method": self.command,
                    "class": object_class(self.path),
                    "key": self.path.split("?", 1)[0],
                    "destination": urlsplit(destination).path if destination else None,
                    "status": result.status,
                    "range": self.headers.get("Range"),
                    "content_range": result.getheader("Content-Range"),
                    "sent": len(body),
                    "received": returned,
                    "started": start,
                    "seconds": perf_counter() - start,
                    "ack_dropped": drop_ack,
                })
            finally:
                conn.close()

        do_GET = do_HEAD = do_PUT = do_DELETE = do_PROPFIND = do_MKCOL = do_MOVE = do_OPTIONS = forward

    class RecordingServer(http.server.ThreadingHTTPServer):
        # Admit all simultaneous publication probes without kernel SYN retries.
        request_queue_size = 128

    with RecordingServer((HOST, 0), Recorder) as server:
        worker = Thread(target=server.serve_forever)
        worker.start()
        try:
            yield server.server_port, requests, fault
        finally:
            server.shutdown()
            worker.join()


def summarize_trace(requests):
    moves = {row["key"]: object_class(row["destination"]) for row in requests if row["destination"]}
    by_class = {}
    for row in requests:
        kind = moves.get(row["key"], row["class"])
        if row["destination"]:
            kind = object_class(row["destination"])
        counts = by_class.setdefault(kind, Counter())
        counts[row["method"]] += 1
        counts["request_bytes"] += row["sent"]
        counts["response_bytes"] += row["received"]
    ranges = [
        (row["range"], row["content_range"], row["received"])
        for row in requests
        if row["class"] == "pack" and row["range"] and row["status"] == 206
    ]
    for requested, returned, size in ranges:
        match = re.fullmatch(r"bytes=(\d+)-(\d+)", requested)
        assert match and returned.startswith(f"bytes {match[1]}-{match[2]}/")
        assert int(match[2]) - int(match[1]) + 1 == size
    index_start = [
        row["started"] for row in requests
        if (object_class(row["destination"]) if row["destination"] else moves.get(row["key"], row["class"]))
        in ("tree", "locator-partition", "locator", "changes")
        and row["method"] in ("PUT", "MOVE")
    ]
    committed = [
        row["started"] + row["seconds"] for row in requests
        if row["status"] in (200, 201) and not row["ack_dropped"]
        and (object_class(row["destination"]) if row["destination"] else row["class"]) == "generation"
        and row["method"] in ("PUT", "MOVE")
    ]
    latencies = sorted(row["seconds"] for row in requests)
    return {
        "request_p50_seconds": median(latencies) if latencies else None,
        "request_p95_seconds": latencies[ceil(len(latencies) * 0.95) - 1] if latencies else None,
        "index_first_write_to_commit_ack_seconds": max(committed) - min(index_start) if index_start and committed else None,
        "by_class": by_class,
        "requests": len(requests),
        "lost_acknowledgments": sum(row["ack_dropped"] for row in requests),
        "full_pack_reads": len({
            row["key"] for row in requests if row["class"] == "pack" and row["method"] == "GET" and row["status"] == 200
        }),
        "full_pack_responses": sum(
            row["class"] == "pack" and row["method"] == "GET" and row["status"] == 200 for row in requests
        ),
        "range_206": len(ranges),
        "nonzero_start_ranges": sum(not requested.startswith("bytes=0-") for requested, _, _ in ranges),
    }


def trial(options, root, backend, encrypted, emit, stack):
    source = root / "source"
    backing = root / "storage"
    home = root / "home"
    for path in (source, backing, home):
        path.mkdir(parents=True)
    cache = home / "cache"
    credential = home / "credential"
    credential.touch(mode=0o600)
    credential.write_bytes(b"disposable benchmark repository credential\n")
    env = {**os.environ, "HOME": str(home), "XDG_CACHE_HOME": str(cache), "TMPDIR": str(root)}
    command = [options.candidate, "--mode", "json"]
    storage = ["--storage", backend, "--key", "work", "--no-config"]
    if encrypted:
        storage += ["--password-file", credential]
    registration = ["storage", "add", "--name", backend, "--type", backend]
    requests = []
    if backend == "local":
        registration += ["--path", backing]
    else:
        port = unused_port()
        if backend == "s3":
            upstream = [options.versity, "--quiet", "--port", f"{HOST}:{port}",
                        "--access", ACCESS, "--secret", SECRET, "posix", backing]
        else:
            upstream = [options.rclone, "--config", root / "rclone.conf", "--cache-dir", root / "vfs-cache",
                        "serve", "webdav", backing, "--addr", f"{HOST}:{port}",
                        "--user", USER, "--pass", PASSWORD, "--vfs-cache-mode", "off"]
        stack.enter_context(provider_process(upstream, port, root / "provider.log"))
        proxy_port, requests, fault = stack.enter_context(http_recorder(
            port, options.delay_ms / 1000, options.mib_per_second * 1024**2,
            options.ignore_webdav_pack_ranges and backend == "webdav",
        ))
        endpoint = f"http://{HOST}:{proxy_port}"
        if backend == "s3":
            subprocess.run(
                ["curl", "--silent", "--show-error", "--fail", "--noproxy", "*", "--aws-sigv4",
                 "aws:amz:us-east-1:s3", "--user", f"{ACCESS}:{SECRET}", "-X", "PUT",
                 f"http://{HOST}:{port}/{BUCKET}"],
                check=True, stdout=subprocess.DEVNULL,
            )
            registration += ["--region", "us-east-1", "--access-key", ACCESS, "--secret-key", SECRET,
                             "--bucket", BUCKET, "--endpoint", endpoint]
        else:
            registration += ["--url", f"{endpoint}/vault/", "--username", USER, "--password", PASSWORD]
    capture([*command, *registration], cwd=home, env=env)
    requests.clear()
    files = {
        Path(f"item-{number:05}"): write_payload(source, Path(f"item-{number:05}"), 120, 0, options.bytes_per_file, False)
        for number in range(options.files)
    }
    selected = next(iter(files))
    retained = {selected: files[selected]}
    backup = [*command, "backup", *storage, "--root-path", source,
              "--memory-budget", f"{options.budget_mib}MiB", "--progress", *options.backup_arg]
    catalog_before = {path.relative_to(home) for path in home.rglob("*") if path.suffix in (".db", ".sqlite", ".sqlite3")}
    def measure(phase, args, expected_files=None):
        requests.clear()
        records, sample = capture(args, cwd=home, env=env, timestamp=True, timeout=120)
        sample.pop("argv")
        result = next(record for record in records if record["type"] == "output")
        trace = summarize_trace(requests)
        sample.update(provider=backend, encrypted=encrypted, phase=phase, outcome=result["data"], trace=trace)
        if expected_files is not None:
            sample.update(verify_restore(args[args.index("--target-path") + 1], expected_files))
        else:
            publish = next(record for record in records if record["data"].get("phase") == "publishing")
            sample["publishing_to_outcome_seconds"] = result["received_seconds"] - publish["received_seconds"]
            assert result["data"]["peak_reserved_bytes"] <= options.budget_mib * 1024**2
        emit(sample)
        return sample["outcome"], trace
    initial, _ = measure("initial", [*backup, *(["--encrypt"] if encrypted else [])])
    unchanged, trace = measure("unchanged", backup)
    assert unchanged["snapshot_id"] != initial["snapshot_id"] and not unchanged["data_pack_bytes_uploaded"]
    trusted = "--no-cache" not in options.backup_arg
    if trusted:
        assert unchanged["source_bytes_read"] == 0
        assert not trace["by_class"].get("locator-partition")
    elif backend != "local":
        assert trace["by_class"].get("locator-partition", {}).get("GET", 0) <= 256
    assert not trace["by_class"].get("pack")
    for kind in ("pack", "locator-partition", "tree"):
        assert not any(trace["by_class"].get(kind, {}).get(method) for method in ("PUT", "MOVE"))
    files[selected] = write_payload(source, selected, 120, 1, options.bytes_per_file + 1, False)
    changed, trace = measure("small-change", backup)
    partitions = trace["by_class"].get("locator-partition", {})
    committed_records = (options.bytes_per_file + 1 + 128 * 1024 - 1) // (128 * 1024)
    if backend != "local" and trusted and "--chunk-size" not in options.backup_arg:
        assert partitions.get("PUT", 0) <= committed_records, trace
        locator = trace["by_class"].get("locator", {})
        assert locator.get("PUT", 0) or locator.get("MOVE", 0), trace
        assert partitions.get("GET", 0) <= 3 * committed_records, trace
    catalog_after = {path.relative_to(home) for path in home.rglob("*") if path.suffix in (".db", ".sqlite", ".sqlite3")}
    assert catalog_after == catalog_before
    restore = [*command, "restore", *storage]
    for phase, snapshot, expected in (
        ("restore-full", changed, files),
        ("restore-selective", changed, {selected: files[selected]}),
        ("restore-prior-selective", initial, retained),
    ):
        target = root / phase
        args = [*restore, "--backup", snapshot["snapshot_id"], "--target-path", target]
        if phase != "restore-full":
            args += ["--only", selected]
        _, trace = measure(phase, args, expected)
        if backend == "webdav" and options.ignore_webdav_pack_ranges:
            assert trace["full_pack_responses"] == trace["full_pack_reads"] > 0
            assert trace["range_206"] == 0
        if backend == "s3":
            assert trace["range_206"] > 0
            if phase == "restore-full" and options.files > 1:
                assert trace["nonzero_start_ranges"] > 0
    if options.cancel:
        sparse = source / "cancel-fixture"
        with sparse.open("wb") as stream:
            stream.truncate(256 * 1024**2)
        with subprocess.Popen(backup, cwd=home, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
            assert child.stdout is not None
            for line in child.stdout:
                progress = json.loads(line)["data"]
                if progress.get("phase") == "scanning":
                    operation = progress["operation_id"]
                    child.send_signal(signal.SIGINT)
                    break
            else:
                raise ValueError("cancellation did not reach a durable scanning checkpoint")
            out, err = child.communicate(timeout=30)
            assert child.returncode == 130, (out, err)
        pending = [*command, "backup", "pending", *storage]
        rows, _ = capture(pending, cwd=home, env=env)
        entry, = rows[-1]["data"]["entries"]
        assert entry["operation_id"] == operation and entry["status"] == "resumable"
        sparse.unlink()
        (source / selected).unlink()
        del files[selected]
        rows, _ = capture([*command, "backup", *storage, "--continue", operation], cwd=home, env=env)
        resumed = rows[-1]["data"]
        assert resumed["operation_id"] == operation
        target = root / "restore-resumed"
        measure("restore-resumed", [*restore, "--backup", resumed["snapshot_id"], "--target-path", target], files)
        rows, _ = capture(pending, cwd=home, env=env)
        assert rows[-1]["data"]["entries"] == []
        prior = root / "restore-after-cancellation"
        measure("restore-retained-after-cancel", [*restore, "--backup", initial["snapshot_id"],
                "--target-path", prior, "--only", selected], retained)
        emit({"provider": backend, "encrypted": encrypted, "phase": "cancellation", "resumed": True})
    if backend != "local" and options.lose_acknowledgment:
        fault["drop_generation_ack"] = True
        recovered, trace = measure("lost-acknowledgment", backup)
        assert trace["lost_acknowledgments"] == fault["dropped"] == 1
        generations = {path.name for path in backing.rglob("generation-*")}
        assert len(generations) == 4 + int(options.cancel)
        rows, _ = capture([*command, "backup", *storage, "--continue", recovered["operation_id"]],
                          cwd=home, env=env)
        assert rows[-1]["data"]["snapshot_id"] == recovered["snapshot_id"]
        assert {path.name for path in backing.rglob("generation-*")} == generations
        target = root / "restore-reconciled-commit"
        measure("restore-reconciled-commit", [*restore, "--backup", recovered["snapshot_id"],
                "--target-path", target], files)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--versity", type=Path, required=True)
    parser.add_argument("--rclone", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path, required=True)
    parser.add_argument("--backend", action="append", choices=("local", "s3", "webdav"))
    parser.add_argument("--policy", action="append", choices=("clear", "encrypted"))
    parser.add_argument("--files", type=int, default=24)
    parser.add_argument("--bytes-per-file", type=int, default=128 * 1024)
    parser.add_argument("--delay-ms", type=int, default=0)
    parser.add_argument("--mib-per-second", type=int, default=0)
    parser.add_argument("--budget-mib", type=int, default=8)
    parser.add_argument("--backup-arg", action="append", default=[])
    parser.add_argument("--ignore-webdav-pack-ranges", action="store_true", help="simulate a WebDAV server ignoring only pack Range headers")
    parser.add_argument("--cancel", action="store_true")
    parser.add_argument("--lose-acknowledgment", action="store_true")
    options = parser.parse_args()

    def emit(record):
        print(json.dumps(record), flush=True)

    emit({
        "environment": {key: str(value) if isinstance(value, Path) else value for key, value in vars(options).items()},
        "binary_sha256": {key: digest(getattr(options, key)) for key in ("candidate", "versity", "rclone")},
    })
    for backend in options.backend or ("local", "s3", "webdav"):
        for policy in options.policy or ("clear", "encrypted"):
            with tempfile.TemporaryDirectory(prefix="gib-provider-", dir=options.work_dir) as path, ExitStack() as stack:
                trial(options, Path(path), backend, policy == "encrypted", emit, stack)


if __name__ == "__main__":
    main()
