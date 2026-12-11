#!/usr/bin/env python3
"""Build a single-purpose comparison binary in an exported scratch checkout."""

import argparse
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile

from local_benchmark import digest


def replace_once(path, original, edited):
    text = path.read_text()
    if text.count(original) != 1:
        raise ValueError(f"expected one tuning site in {path}")
    path.write_text(text.replace(original, edited, 1))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--checkout", type=Path, required=True)
    parser.add_argument("--revision", required=True)
    parser.add_argument("--target-dir", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("variant", choices=("fixed-chunks", "pack-4", "pack-16", "locator-16"))
    options = parser.parse_args()
    if options.output.exists():
        parser.error("--output must be a new file")
    archive = subprocess.check_output(["git", "-C", options.checkout, "archive", options.revision])
    with tempfile.TemporaryDirectory(prefix="gib-benchmark-source-") as directory:
        source = Path(directory)
        with tarfile.open(fileobj=io.BytesIO(archive)) as stored:
            stored.extractall(source, filter="data")
        snapshot = source / "crates/gib-core/src/snapshot"
        match options.variant:
            case "fixed-chunks":
                path = snapshot / "pack.rs"
                replace_once(path, "        let mut rolling = 0u64;\n", "")
                import re
                text = path.read_text()
                text, count = re.subn(r"                rolling = .*?\n.*?                    self.stage_chunk",
                                     "                if chunk.len() == self.limits.max_chunk / 2 {\n                    self.stage_chunk",
                                     text, count=1, flags=re.DOTALL)
                if count != 1:
                    raise ValueError("expected rolling boundary")
                path.write_text(text)
                replace_once(path, "                    rolling = 0;\n", "")
            case "pack-4" | "pack-16":
                mib = options.variant.split("-")[1]
                replace_once(snapshot / "pack.rs", "const PACK_TARGET: u64 = 8 * 1024 * 1024;",
                             f"const PACK_TARGET: u64 = {mib} * 1024 * 1024;")
            case "locator-16":
                replace_once(snapshot / "locator.rs", "    chunk.as_bytes()[0]\n", "    chunk.as_bytes()[0] >> 4\n")
        env = {**os.environ, "CARGO_TARGET_DIR": str(options.target_dir.resolve()), "TMPDIR": "/tmp"}
        subprocess.run(["cargo", "build", "--offline", "--locked", "--release", "-j", "2",
                        "-p", "gib-cli", "--bin", "gib"], env=env, cwd=source, check=True)
        shutil.copy2(options.target_dir / "release/gib", options.output)
    print(json.dumps({"variant": options.variant, "source_revision": options.revision, "binary_sha256": digest(options.output)}))


if __name__ == "__main__":
    main()
