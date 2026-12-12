# Configure backup tuning and resource limits

Gib `0.0.47` exposed compression, fixed chunk sizes and file concurrency. Gib `0.1.0` keeps those controls with a chunk target and adds a separate byte budget for the backup pipeline. The engine groups independently decodable records into immutable packs and chooses pack sizing and upload parallelism internally. [Legacy settings](https://github.com/Theryston/gib/blob/e393cf6/src/commands/backup.rs#L1319-L1399) · [Snapshot and pack design](0001-complete-snapshots-with-incremental-storage.md) · [Bounded backup pipeline](https://github.com/Theryston/gib/issues/48)

## Public controls

| Flag | `gib.toml` field | Meaning |
| --- | --- | --- |
| `--compress` | `backup.compress` | Integer from `0` through `22`. Use `0` to store new file-data chunks as raw records and `1` through `22` to try the requested Zstandard level. |
| `--chunk-size` | `backup.chunk_size` | Positive target size in bytes. The engine chooses content-defined boundaries and uses an effective target of at least 1 KiB to limit the number of chunk references in each file manifest. |
| `--concurrency` | `backup.concurrency` | Positive integer ceiling for simultaneous processing of source data. Reading, hashing and compression share this ceiling. |
| `--memory-budget` | `backup.memory_budget` | Positive byte budget for the source and backup processing buffers held in memory by the operation. |

When successful Zstandard encoding yields a record as large as or larger than its raw representation, store the raw record. Record the actual codec for each record and report an encoding failure as an error. Repository encryption policy applies to either representation. Reuse already stored chunks with their existing encoding. [Transform scope](https://github.com/Theryston/gib/issues/42)

A new operation can use a different chunk target in the same repository. The new target applies when the operation performs chunking. A file with valid content references can retain them, and prior snapshots retain their stored boundaries. Pack sizing, minimum and maximum chunk boundaries, file handle limits and network request limits stay with the engine. [Scanner and content reuse](0005-scan-backup-sources-incrementally.md#reuse-content-and-verify-changes) · [Pack scope](https://github.com/Theryston/gib/issues/43)

## Units, precedence and validation

For byte sizes, accept integer bytes and integer sizes with decimal or binary suffixes. `5 MB` is 5,000,000 bytes and `5 MiB` is 5,242,880 bytes. Accept compact forms such as `5MiB`. TOML accepts a bare integer for bytes or a string for a size with a suffix. Reject zero byte sizes, negative values, fractions, unknown units and overflow. Check conversions and values against the supported ranges in `gib-core` and identify the offending flag or field.

For a new backup, use explicit flags, then `gib.toml`, then engine defaults. Validate the entire selected file before resolving precedence and validate combinations against the effective settings. CLI discovery and diagnostics follow the project configuration ADR. The API can accept typed values directly. [Project configuration](0004-resolve-backup-options-from-project-configuration.md)

When implementing `--continue`, retain the saved chunking strategy and parameters and the compression level for the pending operation. A conflicting explicit change to those settings is an error. Resolve concurrency and memory budget again by flag, then file, then default. Revalidate the pending work and the effective resource limits before resuming. [Resumable backup scope](https://github.com/Theryston/gib/issues/52)

## Enforce the byte budget

Reserve bytes for buffers that coexist during reading, transformation, pack assembly and upload. Count each allocation while the operation owns it and release the reservation when ownership ends. Apply backpressure to reduce effective concurrency when the next work item would exceed the budget. Track total process memory separately in benchmarks.

Reserve descriptor space as records enter the staging window. The same reservation follows each record into the active pack, and queued packs also reserve the additional segment descriptors used by the backend. Process RSS also includes the source inventory, indexes, checkpoint metadata and runtime allocations.

Pass each bounded window of source chunks to the pack writer. When the budget
covers two windows, reading can overlap encoding and storage. With less memory
the scanner waits while the writer consumes its window and seals smaller packs.
At the one-record minimum, reading and encoding use separate reservations. A
single chunk and any prefetched suffix share the same payload reservation.
Each record transfers its buffer to the pack. Local copies new records into repository-owned files, including when the source
and storage share a copy-on-write filesystem. Deduplication reuses records
already in the repository. Remote backends stream the buffers to the provider. The operation
can resume from durable pack checkpoints. Publication makes the snapshot visible.

During the first Local backup, a large file can compute its whole-file SHA-256 in parallel with chunking. This requires a reservation for one additional chunk and separate processing slots for the scanner and the hash worker. A single-chunk file can reuse the chunk's SHA-256 as its file digest.

If the engine cannot fit even one supported work unit for the selected chunking and compression settings, fail before repository writes. Report the conflicting settings and the minimum budget needed for that configuration. Keep the requested chunk target, compression level and budget fixed throughout the operation. Pack size and memory budget are independent because packs can be assembled and transferred in bounded pieces.

## Choose release defaults from benchmarks

Use provisional values for the initial end-to-end backup and select release defaults from measurements. Benchmark chunking strategies and boundary sizes, pack targets and limits, compression and raw encoding, worker ceilings and byte budgets. Compare initial and unchanged backups, incremental backups with insertions, and selective and full restores on Local and remote storage. Measure elapsed time, CPU, peak process memory, peak bytes in transit, deduplication, stored bytes and requests. Check that slow uploads respect the byte budget without stalling a valid operation. [Benchmark candidates and release gates](../research/0.1.0-performance.md#defaults-to-measure-before-freezing-the-format)
