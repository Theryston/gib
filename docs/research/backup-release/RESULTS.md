# Gib 0.1.0 backup release evidence

## Backup pipeline comparison on the 0.1.0 development branch

The optimized release binary was built from the working tree on top of `e7082a5` and had SHA-256 `f9cd5ea02cc5c3ec32b1a1df1bccafbc0cf21c26d892502037a373e87d7bd8a7`. For 5,000 small files the first Local backup took 4.131 s → 1.085 s and the unchanged backup took 2.353 s → 144 ms, comparing 0.0.47 to the optimized writer. Each invocation published a restore point and path-change record. Every unchanged candidate sample read zero source payload bytes and uploaded zero new data-pack bytes. [Paired process timings and binary hashes](samples/backup-optimization.jsonl)

The table gives median elapsed CLI time from launch to exit, in legacy → optimized order. Engine order alternated across repetitions and each first backup had a new repository. Incrementals used `--parent latest` on 0.0.47. The 250.5 MiB profile reused the same source directory on disk across repetitions. Local sources and repositories were on the same Btrfs SATA SSD and each process used an isolated user cache on tmpfs. The 5,000-file profile collected the candidate repository object inventory outside the timed interval, which can warm filesystem metadata. The providers used Versity S3 and rclone WebDAV in loopback with 10 ms of added latency per request.

| Source and storage | Pairs per phase | First backup | Unchanged | One changed file |
| --- | ---: | ---: | ---: | ---: |
| Local, 5,000 files of 4 KiB | 30 | 4.131 s → 1.085 s | 2.353 s → 144 ms | 2.377 s → 225 ms |
| Local, 30 pseudorandom files totaling 250.5 MiB | 30 | 466 ms → 2.681 s | 79 ms → 64 ms | 91 ms → 381 ms |
| Local, 8 compressible files totaling 32 MiB | 30 | 22 ms → 282 ms | 16 ms → 62 ms | 18 ms → 119 ms |
| Local, encrypted repository, 3 files totaling 1.5 MiB | 30 | 249 ms → 313 ms | 175 ms → 202 ms | 261 ms → 258 ms |
| S3, 12 files totaling 3 MiB | 30 | 262 ms → 186 ms | 154 ms → 114 ms | 211 ms → 193 ms |
| WebDAV, 12 files totaling 3 MiB | 30 | 595 ms → 518 ms | 360 ms → 298 ms | 567 ms → 412 ms |

The p95 below is the 29th fastest observation in each 30-run sample.

| Source and storage | First backup p95 | Unchanged p95 | One changed file p95 |
| --- | ---: | ---: | ---: |
| Local, 5,000 files of 4 KiB | 4.840 s → 1.642 s | 2.762 s → 237 ms | 2.836 s → 301 ms |
| Local, 30 pseudorandom files totaling 250.5 MiB | 608 ms → 9.729 s | 121 ms → 153 ms | 118 ms → 1.264 s |
| Local, 8 compressible files totaling 32 MiB | 25 ms → 351 ms | 17 ms → 67 ms | 19 ms → 157 ms |
| Local, encrypted repository, 3 files totaling 1.5 MiB | 257 ms → 387 ms | 180 ms → 257 ms | 271 ms → 296 ms |
| S3, 12 files totaling 3 MiB | 265 ms → 188 ms | 157 ms → 117 ms | 212 ms → 194 ms |
| WebDAV, 12 files totaling 3 MiB | 699 ms → 523 ms | 1.262 s → 300 ms | 1.428 s → 416 ms |

Median time through persistence includes the CLI and the subsequent explicit flush in each individual run. Compression and encryption settings were the defaults for the selected policy. The compressible edit inserted 64 KiB near the start of a 4 MiB file.

| Steady Local source | First backup including flush | Unchanged including flush | One changed file including flush |
| --- | ---: | ---: | ---: |
| Local, 30 pseudorandom files totaling 250.5 MiB | 2.441 s → 2.840 s | 167 ms → 100 ms | 299 ms → 491 ms |
| Local, 8 compressible files totaling 32 MiB | 413 ms → 353 ms | 182 ms → 94 ms | 227 ms → 178 ms |
| Local, encrypted repository, 3 files totaling 1.5 MiB | 460 ms → 382 ms | 315 ms → 238 ms | 374 ms → 316 ms |

For 250.5 MiB, the first backup took 2.441 s → 2.840 s when both timings included flushing the destination. For the same operation, median summed CPU time was 3.984 s → 913 ms. The median peak RSS fell from 264 MiB to 116 MiB. The updated writer waits for data and publication metadata to reach disk. In a separate seven-pair trace the original CLI issued zero `fsync`/`fdatasync` calls during its initial backup, compared with 75 at the median for the optimized writer. In a five-pair test during sustained disk pressure the medians including flush were 21.413 s for the legacy writer and 15.256 s for an earlier optimization build. Both time to exit and time after flush are recorded per sample. [Source data](samples/backup-optimization.jsonl)

A permissions-only edit in the 5,000-file fixture took 2.450 s → 166 ms. In a direct comparison before and after compacting small directory pages, the number of tree objects written during the first backup fell from 551 to 51. Changing one file produced two tree objects totaling 39,010 bytes, compared with three totaling 12,151 bytes beforehand. Both 0.1.0 readers restored four snapshots as the writers alternated between old and compact page layouts. Eight complete restores verified 806 file hashes. The earlier public Rust consumer rebuilt the history through generation four and retrieved the revision of a deleted path. Across the final CLI benchmark fixtures, the restore checks compared 306,060 file entries to their expected SHA-256 values.

A separate Local test compared source and pack extent ranges with FIEMAP on Btrfs. The 12 MiB source and the two packs shared zero physical bytes. After overwriting and deleting the original, its snapshot restored its original SHA-256.

## Earlier release measurements

On the 5,000-file clear reference, the candidate's median unchanged backup was 0.239 s and its median one-file replacement was 0.332 s. Both passed the relative release gate against ordinary and parent-based Gib 0.0.47. On the separate 16-file encrypted reference, parent-based Gib 0.0.47 retained its incremental lead.

The measured candidate is `8fe17e30bfd3f9d8e7d71433e4931177c243b87d`. The Linux release CLI SHA-256 is `b628466e7dde92defeb9326ec4a961abd0fec3933c8ff647a5f0e404aefbb73a` and the standalone Rust consumer SHA-256 is `42d86aec5185806281e56317f9b7ba81542d9c4768077949672a444ca5d590c4`. See the [reproduction commands](README.md) and [machine-readable samples](samples/).

## Conditions

Measurements ran serially on an AMD Ryzen 7 5700X under Linux, with the reference source and repository on the same disk-backed Btrfs filesystem using `noatime`, `compress=zstd:1` and SSD mode. Every Local repetition starts fresh and rotates engine order. The cache stays available for the next backup in the same repetition. Command wall time includes process startup and exit. Fixture creation, byte verification and command setup occur outside the reported command intervals. Peak RSS comes from Linux `wait4`. The primary comparison leaves on-disk layout sampling to the separate wide profile.

The primary Local fixture is 50 × 100 distinct deterministic 4 KiB files and a 4,097-byte replacement. Legacy ordinary and legacy parent-based Gib use 0.0.47 with concurrency 8 and default compression. Parent-based trials pass `--parent latest` for incremental backups. Restic 0.20.0 uses default compression and encryption in every trial. The separate encrypted cohort holds the 0.0.47 password policy and 16-file fixture constant across the two Gib releases. Figures are sample medians and nearest-rank p95. With fewer than 20 samples the reported p95 is the maximum.

## Correctness and bounded work

A trusted clear backup still scans source metadata and validates reused references against the committed tree. It commits a new generation even on an unchanged source. Clear and encrypted operations share partitioned deduplication. The revision measured in this report reread encrypted sources on unchanged backups. The current writer can persist the source cache encrypted and authenticate it against the committed inventory.

The byte-budget counter covers the measured source, transform and pack-transfer reservations. Commit metadata writes run in a separate stage, with up to eight concurrent immutable writes and a 512 KiB cap on their estimated shared serialized-body workspace. Objects whose reservation exceeds that cap use the serial object-write path. Linux RSS independently includes metadata, allocator and runtime memory and encryption unlock work.

Restore applies and verifies the candidate file and its metadata before atomic installation per path. Destination durability follows filesystem writeback. Repository publication retains its durability barriers.

## Twenty-trial Local comparison

Wall time in seconds, shown as p50 / p95.

| CLI and policy | Initial | Unchanged | One replacement | Full restore | One path | One retained path |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Gib 0.0.47 ordinary, clear | 2.947 / 3.513 | 1.960 / 2.922 | 2.026 / 2.438 | 0.250 / 1.141 | 0.007 / 0.008 | 0.006 / 0.008 |
| Gib 0.0.47 parent, clear | 2.831 / 3.649 | 0.804 / 1.559 | 0.959 / 1.580 | 0.237 / 1.265 | 0.007 / 0.007 | 0.006 / 0.040 |
| Restic 0.20.0, encrypted | 1.297 / 3.743 | 0.879 / 1.019 | 0.998 / 1.106 | 1.101 / 1.233 | 0.776 / 0.881 | 0.749 / 0.854 |
| Gib 0.1.0, clear | 3.816 / 4.613 | 0.239 / 0.282 | 0.332 / 0.496 | 0.920 / 0.992 | 0.004 / 0.004 | 0.003 / 0.004 |

Every candidate full restore verified 5,000 paths and 20,480,001 bytes. Every trusted unchanged backup read zero source bytes, uploaded zero data-pack bytes and reported 722 bytes uploaded in total. Each replacement read 4,097 bytes, uploaded a 4,105-byte pack and reported 39,756 uploaded bytes in total. The initial backup uploaded 20,480,024 pack bytes across three packs. Candidate peak RSS p95 was 32.5 MiB. The largest measured initial pipeline reservation was 9,416,832 bytes, with a peak of four processing workers.

| Candidate / baseline | Unchanged p50 / p95 ratio | One replacement p50 / p95 ratio |
| --- | ---: | ---: |
| Ordinary Gib 0.0.47 | 0.110 / 0.165 | 0.160 / 0.314 |
| Parent-based Gib 0.0.47 | 0.244 / 0.397 | 0.357 / 0.559 |

The candidate's initial backup median exceeded both Gib 0.0.47 medians. Its full restore median was 3.7–3.9× both legacy Gib modes and 16% lower than Restic's. Its selective and retained-path restore medians were below all three references.

The evaluation before the performance fixes observed 12.062 seconds for the initial backup and 2,115,732 uploaded metadata bytes on unchanged. In separate instrumentation of the 5,000-file restore, the original binary spent 35.403 of 37.276 seconds in 5,000 destination sync calls. The restore fix took 0.943 seconds in that instrumentation with every file verified. The comparison table uses the final release builds without instrumentation.

## Provider qualification

The exact candidate passed initial, unchanged and one-file edit backups in all six backend/policy cells. Each cell verified current and retained snapshots, canceled after writing a durable operation checkpoint, listed it from a new process, resumed with the current source, and restored both the resumed snapshot and an older retained file. On both remote providers and for both policies, the recorder dropped one real successful generation response. The CLI reconciled the result and a fresh `--continue` returned the same snapshot with the generation count unchanged.

The fixture contains 24 files of 128 KiB each. Each row is one timed pass in seconds. HTTP requests count all provider exchanges, including publication probes and pending operations. A dash marks Local storage, which uses filesystem operations.

| Provider and policy | Initial | Unchanged | Edit | HTTP requests initial / unchanged / edit | Locator partition GET / PUT for edit |
| --- | ---: | ---: | ---: | ---: | ---: |
| Local clear | 0.270 | 0.123 | 0.175 | — | — |
| Local encrypted | 0.409 | 0.242 | 0.317 | — | — |
| Versity clear | 0.058 | 0.021 | 0.032 | 50 / 25 / 36 | 0 / 1 |
| Versity encrypted | 0.198 | 0.179 | 0.170 | 50 / 47 / 55 | 21 / 1 |
| rclone clear | 0.181 | 0.077 | 0.107 | 252 / 99 / 134 | 1 / 1 |
| rclone encrypted | 1.313 | 0.222 | 0.246 | 252 / 125 / 153 | 22 / 1 |

All clear unchanged commands reused 3,145,728 logical bytes and generated zero pack or locator partition requests on either real remote. The encrypted unchanged commands read 3,145,728 source bytes and uploaded zero data packs and zero locator partitions. Varying stored-record framing explains the policy-specific pack sizes. The clear one-file change added one partition on each remote. Versity's current full restore returned 24 exact nonzero-start 206 ranges and verified 3,145,729 logical bytes. Each selective restore used one 206 range. rclone's staged PUT and final MOVE count as independent requests.

Publishing-to-outcome and request p95 samples are recorded separately. The provider's first observed index write through the acknowledged generation took 2.9 ms for Versity's clear unchanged backup and 14.3 ms for rclone's clear unchanged backup. This HTTP interval covers observed tree, locator and change writes through the generation acknowledgment. The CLI publishing interval also covers local cache save, cleanup and any time before its first network write.

## Five-trial encrypted Local comparison

This fixture contains 16 distinct files of 4 KiB and a one-file replacement. Each CLI opens the encrypted repository in a fresh process. Values are wall seconds, p50 / p95.

| CLI | Initial | Unchanged | One replacement | Full restore | One path |
| --- | ---: | ---: | ---: | ---: | ---: |
| Gib 0.0.47 ordinary | 0.739 / 0.748 | 1.281 / 1.292 | 1.280 / 1.310 | 0.239 / 0.264 | 0.056 / 0.060 |
| Gib 0.0.47 parent | 0.746 / 0.754 | 0.204 / 0.214 | 0.306 / 0.319 | 0.247 / 0.309 | 0.056 / 0.099 |
| Restic 0.20.0 | 0.928 / 1.004 | 0.961 / 1.043 | 0.921 / 1.052 | 0.772 / 1.032 | 0.778 / 1.119 |
| Gib 0.1.0 | 0.449 / 0.485 | 0.254 / 0.288 | 0.339 / 0.560 | 0.125 / 0.127 | 0.122 / 0.126 |

Gib 0.0.47 parent mode was faster at the median for unchanged, edited and selective commands on this small encrypted fixture. The relative incremental release gate uses the 5,000-file clear fixture above. The encrypted candidate passes the structural zero-data-pack requirement for unchanged backups while rereading the source bytes.

## Wide tree and commit-time indexing

Three trials used one directory containing 5,000 distinct files. The last backup changed one Unix mode to 0640 and a selective restore verified it. The packed data stayed unchanged in that commit.

| Wide case | Candidate command p50 / p95, ms | Candidate publishing p50 / p95, ms | Ordinary legacy catalog p50 / p95, ms | Parent legacy catalog p50 / p95, ms |
| --- | ---: | ---: | ---: | ---: |
| Initial | 4,017 / 4,216 | 3,035 / 3,229 | 1,144 / 1,170 | 1,195 / 1,359 |
| Unchanged | 369 / 380 | 70 / 72 | 1,677 / 1,679 | 9 / 10 |
| One replacement | 335 / 340 | 131 / 132 | 1,693 / 1,701 | 20 / 21 |
| Mode only | 404 / 455 | 99 / 103 | 1,683 / 1,973 | 9 / 10 |

Legacy intervals run from the historical catalog update event to the HEAD preparation event. The candidate interval begins at publishing and includes path change calculation and tree, locator and generation writes. New historical catalog projection work is measured in its own commands below.

The initial run wrote three packs, 256 locator partitions and 557 tree pages. An unchanged commit added only its generation, snapshot and empty change record. No existing repository object changed. The content edit added five tree pages, one data pack, one locator partition and its locator root, plus the generation, snapshot and change record. The chmod case added five tree pages and its generation, snapshot and change record. It added zero data packs and zero locator partitions. The persisted object inventories are independent of the CLI upload counters and include file modification times.

## Read-only catalog and process interoperability

The standalone public Rust consumer ran five measurements per case with an empty projection, then indexed one new commit into each projection, then queried each warm projection. The repository was read-only during each catalog phase. The wide source has 5,001 entries. The long source has nine entries at the start and 128 retained generations before the incremental commit. A fresh process restored a file before creating any catalog. After the final deletion, a catalog query returned an exact retained snapshot and relative path and another process restored the 22 verified bytes in both workloads. Indexed and committed generation counts matched in every measurement.

Values are milliseconds, p50 / p95, except RSS.

| Source | Phase | Generation | Open | Catch-up | Path page | Revision page | Directory page | RSS MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| wide | rebuild | 1 | 23.013 / 32.582 | 1136.608 / 1260.622 | 0.181 / 0.273 | 0.133 / 0.189 | 0.520 / 0.544 | 22.418 / 22.418 |
| wide | one_commit | 2 | 0.493 / 0.637 | 24.158 / 158.977 | 0.204 / 0.214 | 0.138 / 0.196 | 0.525 / 0.589 | 22.543 / 22.543 |
| wide | warm | 2 | 0.519 / 0.559 | 0.106 / 0.107 | 0.148 / 0.149 | 0.107 / 0.112 | 0.417 / 0.508 | 22.543 / 22.543 |
| long | rebuild | 128 | 28.455 / 153.048 | 3399.851 / 4388.932 | 0.146 / 0.166 | 0.193 / 0.210 | 0.336 / 0.383 | 22.668 / 22.668 |
| long | one_commit | 129 | 0.679 / 1.676 | 27.403 / 182.766 | 0.160 / 0.192 | 0.190 / 0.199 | 0.351 / 0.429 | 22.668 / 22.668 |
| long | warm | 129 | 0.676 / 0.708 | 0.234 / 0.241 | 0.105 / 0.106 | 0.151 / 0.165 | 0.238 / 0.298 | 22.668 / 22.668 |

The measured Local projection can open a warm query in under 1 ms at the median and rebuild the 128-generation fixture in 3.4 seconds at the median. Keep the disposable local projection and committed change records for this release. The timings cover Local projection only. Shared checkpoint evaluation belongs with larger or remote histories.

For each repository policy, the standalone consumer queried history and restored bytes from a CLI-created Local repository. The CLI restored a separately Rust-created Local repository. Both directions used fresh processes and verified restored bytes against the original.

## Measured tuning choices

The Local screen used eight distinct 4 MiB files and inserted 64 KiB near byte 17 of one file. The compressible variant used a distinct repeated block per file. Each row has three independent trials. Values are p50 / p95 for wall seconds and RSS, with sample medians for bytes and workers. The default line uses a 256 KiB gear-hash content-defined target, Zstandard level 3, four workers and a 128 MiB payload-buffer budget.

| Case | n | Initial s | Change s | Initial pack B | Change pack B | Peak B | Workers | Full s | Selective s | Full RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| budget-32 | 3 | 1.331 / 1.398 | 0.290 / 0.293 | 33554472 | 400894 | 9416832 | 4 | 0.052 / 0.054 | 0.010 / 0.010 | 34.484 / 34.508 |
| budget-8 | 3 | 1.280 / 1.485 | 0.295 / 0.298 | 33554472 | 400894 | 7062624 | 3 | 0.052 / 0.052 | 0.010 / 0.036 | 34.590 / 34.617 |
| cdc-128 | 3 | 1.643 / 1.872 | 0.299 / 0.323 | 33554472 | 303933 | 6267008 | 4 | 0.059 / 0.061 | 0.010 / 0.012 | 34.836 / 34.895 |
| cdc-512 | 3 | 1.389 / 1.424 | 0.318 / 0.321 | 33554472 | 632664 | 13619328 | 4 | 0.050 / 0.051 | 0.013 / 0.013 | 34.734 / 34.734 |
| cdc-default | 3 | 1.546 / 1.580 | 0.314 / 0.326 | 33554472 | 400894 | 9416832 | 4 | 0.055 / 0.055 | 0.010 / 0.012 | 34.871 / 34.938 |
| codec-0-compressible | 3 | 0.368 / 0.388 | 0.337 / 0.370 | 4194312 | 589832 | 2097152 | 4 | 0.047 / 0.050 | 0.010 / 0.010 | 34.805 / 34.805 |
| codec-0-random | 3 | 1.104 / 1.231 | 0.237 / 0.324 | 33554472 | 400894 | 2097152 | 4 | 0.051 / 0.053 | 0.010 / 0.011 | 35.000 / 35.047 |
| codec-1-compressible | 3 | 0.351 / 0.737 | 0.224 / 0.244 | 33240 | 86121 | 6533248 | 4 | 0.045 / 0.046 | 0.010 / 0.011 | 35.066 / 35.129 |
| codec-1-random | 3 | 1.040 / 1.169 | 0.202 / 0.234 | 33554472 | 400894 | 6533248 | 4 | 0.053 / 0.054 | 0.010 / 0.011 | 34.441 / 34.523 |
| codec-3-compressible | 3 | 0.319 / 0.339 | 0.219 / 0.262 | 33240 | 106588 | 9416832 | 4 | 0.045 / 0.046 | 0.010 / 0.010 | 34.777 / 34.832 |
| fixed-chunks | 3 | 1.420 / 1.498 | 0.281 / 0.324 | 33554472 | 4259848 | 9416832 | 4 | 0.053 / 0.057 | 0.010 / 0.011 | 34.656 / 34.809 |
| workers-1 | 3 | 0.978 / 1.511 | 0.257 / 0.264 | 33554472 | 400894 | 2354208 | 1 | 0.052 / 0.053 | 0.009 / 0.009 | 35.039 / 35.086 |
| workers-8 | 3 | 1.468 / 1.854 | 0.291 / 0.291 | 33554472 | 400894 | 18833664 | 8 | 0.063 / 0.071 | 0.019 / 0.055 | 34.574 / 34.574 |

Keep the 256 KiB content-defined target. It wrote 400,894 packed bytes after the insertion, against 4,259,848 with fixed 256 KiB boundaries. The 128 KiB target wrote 303,933 bytes and 143 initial locator partitions. The 512 KiB target wrote 632,664 bytes and 47 initial partitions. The 256 KiB target is between them at 82 initial partitions and a 9,416,832-byte peak payload reservation.

Keep Zstandard level 3 with per-record raw fallback. On the repeated-block fixture levels 1 and 3 both reduced initial pack bytes from 4,194,312 to 33,240. Level 1 used fewer reserved bytes on random data and produced a smaller incremental pack on the compressible edit. Level 3 had the lower compressible initial wall median. Initial process CPU on the compressible runs was close for the two levels. The short trials establish the value of compression and raw fallback. The exact choice between levels 1 and 3 is workload-dependent.

Keep four workers as the default ceiling. Eight doubled the peak reservation to 18,833,664 bytes with similar initial wall time. One worker used 2,354,208 bytes and had the lowest initial wall median on this Btrfs screen. Four leaves room for parallel codec work. The measured gains of changing the ceiling varied by workload and phase. Keep the configurable 128 MiB budget as headroom for larger user-set chunk sizes, compression levels and worker ceilings. The current default workload used 9,416,832 bytes at both 32 and 128 MiB. An 8 MiB cap lowered the effective ceiling to three workers and kept the measured reservation at 7,062,624 bytes.

### Slow storage, pack sizing and locator width

The 36-file clear fixture has a 512 KiB file size and an 18 MiB initial source. The proxy added 20 ms per request and delayed each direction based on 8 MiB/s. It preserved Versity range requests and removed pack Range headers on rclone for the fallback case. The 8 MiB budget kept the initial payload reservation at 7,062,624 bytes on both providers. The largest observed process RSS was 46.0 MiB. The default target produced three initial data packs.

| Default 8 MiB target | Versity wall s | Versity requests | rclone wall s | rclone requests |
| --- | ---: | ---: | ---: | ---: |
| Initial | 4.319 | 102 | 9.089 | 504 |
| Unchanged | 0.521 | 25 | 1.990 | 99 |
| One replacement | 0.832 | 37 | 2.885 | 139 |
| Full restore | 6.024 | 162 | 4.287 | 87 |
| One current path | 0.470 | 18 | 0.434 | 17 |
| One retained path | 0.501 | 20 | 2.438 | 20 |

Versity's full restore read 18,874,369 packed bytes in 79 exact range responses. The rclone fallback read 19,398,689 bytes in four whole-pack responses. Each referenced pack produced one response. The current selective restore used only the new pack on rclone and two exact records on Versity. The retained selective restore used two whole packs on rclone and two exact records on Versity. Request-duration medians and p95 values are recorded per command in the samples.

| rclone pack target | Initial pack PUTs | Initial HTTP requests / seconds | Full restore pack reads / seconds | Retained selective pack reads / bytes / seconds |
| --- | ---: | ---: | ---: | ---: |
| 4 MiB | 5 | 526 / 9.544 | 6 / 4.322 | 2 / 8,079,253 / 1.418 |
| 8 MiB | 3 | 504 / 9.089 | 4 / 4.287 | 2 / 16,452,007 / 2.438 |
| 16 MiB | 2 | 493 / 9.894 | 3 / 4.256 | 1 / 16,451,999 / 2.419 |

Keep the 8 MiB target. In this single pass it had the lowest initial wall time and fewer pack writes than 4 MiB. The 4 MiB target used about half as many transferred bytes for the retained selective fallback. The three full-restore times were within 70 ms. Versity selective GETs transferred the exact requested record lengths.

The locator comparison used 400 × 4 KiB distinct files on Versity with source-cache reuse disabled. The 256-way layout batched 400 candidate chunks into 208 reads on unchanged and wrote no locator partitions. The 16-way experiment did the same work in 16 partition reads. The no-cache unchanged commands took 0.165 and 0.045 seconds respectively. Each layout wrote one partition after a one-file edit. Its request body was 744 bytes with 256 prefixes and 4,110 bytes with 16 prefixes. Selective restore read one partition in either case, with the same 744 or 4,110-byte response.

Keep the 256-way layout to limit partition upload and selective-read bytes and preserve the finer sizing as retained chunks accumulate. A trusted clear unchanged run reads zero locator partitions. The 16-way layout materially reduced request fan-out under a forced rescan and during initialization in this fixture.

## Regression limits for this reference host

These limits apply to the fixtures, software versions and filesystem above. Use rotating comparisons for release decisions. Run the request profile separately from the Local timing cohort.

| Workload | Limit |
| --- | --- |
| 5,000-file clear incremental | Candidate paired median ratio at most 0.75 and p95 ratio below 1.00 versus each legacy Gib mode. Candidate p95 at most 0.45 s unchanged and 0.75 s after the replacement. |
| 5,000-file clear initial and restores | Candidate p95 at most 6 s initial, 1.5 s full restore and 20 ms each for current and retained selective restores. Candidate peak RSS p95 at most 48 MiB. |
| Trusted unchanged | Zero source content bytes and zero pack bytes. At most 8 KiB in the CLI's uploaded counter and no tree, locator partition or data pack writes. The repository inventory advances by one generation, snapshot and change record. |
| Wide edit and chmod | Candidate p95 at most 0.75 s per incremental command and 200 ms in publishing. The one-file edit changes one locator partition. The chmod case adds zero data packs and grants mode 0640 on the restored file. No overwrites of existing repository objects. |
| Sixteen-file encrypted reference | Candidate p95 at most 0.75 s initial, 0.45 s unchanged, 0.80 s after the edit, and 0.25 s full and selective restore. Zero new packs on unchanged. These are candidate regression limits for the distinct encrypted cohort. |
| Local catalog | Rebuild catch-up p95 at most 2 s for the wide fixture and 6 s for the 128-generation fixture. One-commit catch-up p95 at most 300 ms. Warm first page p95 at most 2 ms for path, revision and directory queries. Restore by exact reference before or after projection. |
| Provider structure and recovery | Clear trusted unchanged: zero data pack or locator partition HTTP operations. A trusted edit: partition PUTs bounded by touched partitions. Versity: exact 206 range and body for every selected record. rclone fallback: one whole-pack response per distinct referenced pack. After cancellation, restore retained and current bytes. After a lost acknowledgment, verify the recovered bytes and one publication. |
| Slow provider fixture | Source, transform and pack-transfer reservations stay within 8 MiB. Each command completes within 15 s in the reference profile. The harness enforces a separate 120 s command deadline. |

The physical measurement scope is Linux, Btrfs and isolated loopback providers with the tested configurations. Cross-platform behavior is covered by the platform-specific automated test cases that run on this host where applicable.

## Final verification

- Formatting and strict Clippy across the workspace, all targets and all features passed.
- The workspace passed 176 tests. This includes the PTY test that searches nested paths, reviews collisions and checks cancellation, the bounded checkpoint regression and the metadata write failure test that preserves the previous generation.
- Both opt-in real provider tests passed separately. Versity reopened current and retained snapshots. rclone resumed a backup canceled after durable staging and restored both generations after the server restarted.
- Additional encrypted object inspection at integration ancestor `2299877b0da1f330be160b856dc9f529800b32af` verified protected checkpoints, generations and ownership records in the real providers. The corresponding samples identify the ancestor separately.
- Sample files retain the measured counters, exact source revision, variants and binary digests. Process arguments, credentials, backend authentication headers and personal home paths are excluded.
