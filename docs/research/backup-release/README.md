# Backup release verification

These Linux harnesses exercise the release CLI, the bundled standalone Rust consumer, Gib 0.0.47 and Restic. They use disposable homes, repositories and loopback services. Keep the work directory on the filesystem you want to measure. Run serially on a quiet host after building every binary. Keep candidate SHA-256 and the exact source revision with the samples. The documented timing limits apply to the recorded hardware, filesystem and fixtures.

Build the candidate and consumer using the current checkout. Set `CARGO_TARGET_DIR` to the same absolute disk-backed target directory for both builds.

```bash
cargo build --locked --release -p gib-cli --bin gib
cargo build --release --manifest-path tests/fixtures/repository-consumer/Cargo.toml
```

Set `candidate`, `consumer`, `legacy`, `restic`, `versity`, and `rclone` to absolute paths to the binaries. Set `out` to an existing private output directory and `work` to an existing disk-backed scratch directory. Run the commands from this directory.

Use the pinned Linux amd64 releases of Restic, Versity Gateway and rclone. Verify the downloaded archives against the release manifests. The provider fixture uses Versity's POSIX backend and a single rclone process serving a local directory with VFS cache disabled. It exposes no ports beyond IPv4 loopback. [Restic 0.20.0](https://github.com/restic/restic/releases/tag/v0.20.0) · [Versity Gateway 1.11.0](https://github.com/versity/versitygw/releases/tag/v1.11.0) · [rclone 1.76.1](https://downloads.rclone.org/v1.76.1/)

| Archive | SHA-256 |
| --- | --- |
| `restic_0.20.0_linux_amd64.bz2` | `0ccd9fa7885074a24603b051e01bf9bd8b5e45d6a1791e9d9887e9e9372107f7` |
| `versitygw_v1.11.0_Linux_x86_64.tar.gz` | `1f075c9dc92fef232f5b3c7465711ddc5e1b062b2b6df4a3bd246a4be5b35b52` |
| `rclone-v1.76.1-linux-amd64.zip` | `76e009a1d5d9325eeec3f9e0f6140c48f7b06a8cc66cec4d8ce8f1024ffa6c31` |

## Local comparison

Roll the order of the four engines each repetition. Their source, repository and cache start fresh. Keep each cache between its trial's initial, unchanged and one-file change backups. The comparison includes CLI startup and fresh-process restores. Restic always encrypts its repository. A separate small encrypted fixture keeps the legacy release's independent per-object key derivations in scope. Interpret a nearest-rank p95 with fewer than 20 runs as the sample maximum.

```bash
revision=$(git rev-parse HEAD)
common=(--candidate "$candidate" --candidate-revision "$revision" --legacy "$legacy" --restic "$restic" --work-dir "$work")
python3 local_benchmark.py "${common[@]}" --repetitions 20 --output "$out/nested-clear.jsonl"
python3 local_benchmark.py "${common[@]}" --dirs 1 --files-per-dir 16 --repetitions 5 \
  --encrypt-legacy --encrypt-candidate --output "$out/nested-encrypted.jsonl"
python3 local_benchmark.py "${common[@]}" --dirs 1 --files-per-dir 5000 --repetitions 3 \
  --metadata-only --capture-layout --profile-phases --output "$out/wide-clear.jsonl"
python3 local_benchmark.py "${common[@]}" --engine legacy-parent --engine candidate \
  --steady-source --legacy-concurrency default --dirs 3 --files-per-dir 10 --bytes-per-file 8755610 \
  --repetitions 30 --output "$out/steady-250mib.jsonl"
```

The steady-source profile holds the source directory on disk across repetitions, resets edited files and gives each engine a fresh repository. Each backup sample records the time to return to the caller and the additional time to synchronize the fixture. Add `wall_seconds` and `fixture_flush_seconds` within each sample to compare persistence. Restores verify the latest and historical contents by SHA-256.

Compare before/after object inventories independently of measured CLI wall time. Layout inventory runs can warm the candidate's filesystem metadata and are reported separately. The additional phase profile measures the legacy catalog-to-HEAD interval and the candidate's publishing-to-outcome interval. The candidate interval includes tree and locator work, generation publication, local cache save and cleanup. The provider profile reports an independent span between its first observed metadata write and generation acknowledgement.

## Provider, compatibility and catalog profiles

Use the paired comparison to time both Gib releases on the same provider with the same delay, source data and cache policy. Run it once per backend. It checks the SHA-256 of restored files from the latest and previous snapshots.

```bash
for backend in s3 webdav; do
  python3 provider_comparison.py --backend "$backend" --work-dir "$work" \
    --candidate "$candidate" --legacy "$legacy" --versity "$versity" --rclone "$rclone" \
    --repetitions 30 --delay-ms 10 --output "$out/paired-$backend.jsonl"
done
```

```bash
python3 provider_benchmark.py --candidate "$candidate" --versity "$versity" --rclone "$rclone" \
  --work-dir "$work" --cancel --lose-acknowledgment > "$out/provider-matrix.jsonl"
python3 provider_benchmark.py --candidate "$candidate" --versity "$versity" --rclone "$rclone" \
  --work-dir "$work" --backend s3 --backend webdav --policy clear --delay-ms 20 --mib-per-second 8 \
  --files 36 --bytes-per-file 524288 --budget-mib 8 --ignore-webdav-pack-ranges > "$out/slow-providers.jsonl"
python3 interop.py --candidate "$candidate" --consumer "$consumer" --work-dir "$work" > "$out/interop.jsonl"
python3 catalog_benchmark.py --consumer "$consumer" --work-dir "$work" > "$out/catalog.jsonl"
python3 summarize.py "$out/nested-clear.jsonl" "$out/nested-encrypted.jsonl" "$out/wide-clear.jsonl" \
  "$out/provider-matrix.jsonl" "$out/slow-providers.jsonl" "$out/catalog.jsonl"
```

The measured provider delay is per HTTP request. The proxy delays request forwarding by upload size, and delivers response chunks at the chosen rate. This represents artificial latency and transfer pressure on a loopback path. The WebDAV fault removes only the pack Range header to force whole-pack fallback. The ordinary provider matrix preserves the headers sent by the client. Pack byte counts identify direct PUTs and WebDAV's staged PUT plus MOVE. The proxy itself can buffer one complete request body. Process RSS and buffer reservations cover Gib, with the proxy excluded. The sum of concurrent request times may exceed wall time.

The catalog profile starts fresh processes for a 5,001-entry wide source and a 128-generation history. It records open, cold projection rebuild, one-commit catch-up and first-page latencies separately. The repository is made read-only during projection and lookup. It restores the absent-latest path by exact revision, and it verifies another restore before creating any projection.

The workspace tests cover lost acknowledgments, generation conflicts, repository encryption, terminal full and selective restore, and metadata and path safety. Run them alongside the measured matrix.

```bash
TMPDIR=/tmp cargo test --locked --workspace
TMPDIR=/tmp cargo clippy --locked --workspace --all-targets -- -D warnings
```

## Tuning

Use fresh repositories for each variant. The random-input profile compares insertion reuse and the number of new records. Rerun it with `--compressible` to assess compression, preserving the seed and fixture. Change one option per group. For example, compare `--chunk-size 128KiB` and `--chunk-size 512KiB` to the default 256 KiB by replacing both `--candidate-arg` values.

```bash
tuning=(--engine candidate --candidate "$candidate" --candidate-revision "$revision" --work-dir "$work" \
  --dirs 2 --files-per-dir 4 --bytes-per-file 4194304 --insert-bytes 65536 --repetitions 3 --capture-layout)
python3 local_benchmark.py "${tuning[@]}" --output "$out/cdc-default.jsonl"
python3 local_benchmark.py "${tuning[@]}" --candidate-arg=--chunk-size --candidate-arg=128KiB --output "$out/cdc-128.jsonl"
```

The internal comparisons compile one experimental edit in an exported source tree. Use a separate target directory and a new output path per variant. Compare 4, 8 and 16 MiB targets through the slow WebDAV fallback profile. Compare the 16- and 256-partition formats on the same Versity fixture using 400 × 4 KiB files and `--backup-arg=--no-cache` to exercise batched locator reads. Build the fixed-boundary binary and run it on the same Local insertion fixture.

```bash
python3 build_variant.py --checkout "$(git rev-parse --show-toplevel)" --revision "$revision" \
  --target-dir "$variant_target" --output "$out/fixed-chunks-gib" fixed-chunks
python3 local_benchmark.py "${tuning[@]}" --candidate "$out/fixed-chunks-gib" --output "$out/fixed-chunks.jsonl"
```

Alternative values are `pack-4`, `pack-16` and `locator-16`. Each build records its binary SHA-256. Compare compilation variants only within these freshly initialized fixture repositories.

See the [measured results](RESULTS.md) for release defaults, regression limits and the collected samples.
