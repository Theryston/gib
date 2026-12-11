#!/usr/bin/env python3
"""Exercise the bundled CLI and standalone public Rust consumer in fresh processes."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--consumer", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path, required=True)
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="gib-interop-", dir=options.work_dir) as directory:
        root = Path(directory)
        env = {**os.environ, "HOME": str(root), "TMPDIR": str(root), "XDG_CACHE_HOME": str(root / "cache")}
        storage = root / "storage"
        source = root / "source"
        source.mkdir()
        storage.mkdir()
        credentials = root / "credential"
        credentials.touch(mode=0o600)
        credentials.write_bytes(b"throwaway interoperability credential")
        source_path = source / "document"
        source_path.write_bytes(b"fixture payload from another process\n")
        original = source_path.read_bytes()

        def run(binary, args):
            return subprocess.check_output([binary, *args], text=True, cwd=root, env=env)

        def cli(*args):
            output = run(options.candidate, ["--mode", "json", *args])
            return json.loads(output.splitlines()[-1])["data"]

        cli("storage", "add", "--name", "local", "--type", "local", "--path", storage)
        for encrypted in (False, True):
            profile = "encrypted" if encrypted else "clear"
            selected = ["--storage", "local", "--no-config"]
            credential_flag = ["--password-file", credentials] if encrypted else []
            cli_key = f"{profile}-cli"
            core_key = f"{profile}-core"
            result = cli("backup", *selected, "--key", cli_key, "--root-path", source,
                         *credential_flag, *(["--encrypt"] if encrypted else []))
            reference = result["snapshot_id"]
            rust_target = root / f"{profile}-rust"
            cli_target = root / f"{profile}-gib"
            if encrypted:
                history = run(options.consumer, ["encrypted-history", storage / cli_key, source_path.name, credentials])
                assert reference in history and source_path.name in history
                run(options.consumer, ["encrypted-restore", storage / cli_key, reference, rust_target, credentials])
                new = run(options.consumer, ["encrypted-backup", storage / core_key, source, credentials])
            else:
                history = run(options.consumer, ["history", storage / cli_key, source_path.name])
                assert reference in history and source_path.name in history
                run(options.consumer, ["restore", storage / cli_key, reference, rust_target, source_path.name])
                new = run(options.consumer, ["backup", storage / core_key, source])
            reply = cli("restore", *selected, "--key", core_key, "--backup", new.split()[0],
                        "--target-path", cli_target, "--only", source_path.name, *credential_flag)
            assert reply["snapshot_id"] == new.split()[0]
            assert (rust_target / source_path.name).read_bytes() == original
            assert (cli_target / source_path.name).read_bytes() == original
            print(json.dumps({"policy": profile, "cli_to_rust": reference, "rust_to_cli": reply["snapshot_id"],
                              "verified_bytes_each_direction": len(original)}), flush=True)


if __name__ == "__main__":
    main()
