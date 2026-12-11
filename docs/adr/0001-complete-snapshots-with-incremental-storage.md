# Complete snapshots with incremental storage

Gib `0.1.0` will rebuild the backup engine around complete logical snapshots with incremental reads and writes. Every snapshot has an immutable tree root that can be traversed directly, and unchanged files and subtrees share storage across snapshots. This addresses the legacy cost of rereading unchanged content and rewriting repository-wide metadata while keeping any retained snapshot independently restorable. [Research and legacy measurements](../research/0.1.0-performance.md)

## Backup, restore and indexing

- Manual backup and Live share the same engine. A validated source cache supplies content references for unchanged files. Live processes observed changes in batches and reconciles the source when event coverage is uncertain.
- New chunks go into immutable packs. Each record can be decoded and verified independently. A partitioned index locates a record by pack and byte range. Publish the snapshot only after its data and metadata are durable. Run reclamation and pack compaction separately from backup publication.
- The backup publishes a path change record with each snapshot. Search and Explore use the historical catalog, a rebuildable local view of committed path changes. Restore reads the snapshot tree and pack index directly, including when the catalog is absent or catching up. [Backup indexing and history](0012-publish-path-changes-and-rebuild-history.md)
- Selective restore reads the relevant tree pages and pack ranges. Full restore groups reads by pack and reuses decoded chunks across destinations. Verify a temporary file before replacing the destination.
- An encrypted repository unlocks its key once per session and authenticates individual records. Protect historical paths in the local catalog as well as in the repository.

## Migration and interaction

`gib migrate` imports legacy snapshots into a separate destination and can resume an interrupted import. It verifies each unique legacy chunk, preserves recorded history and metadata, and retains legacy snapshot IDs as aliases. The new format can differ from the legacy format.

Explore opens on a timeline with revisions shown under the focused path. A restore selection persists across dates and directories. The review screen shows the selected revisions, destination, and collisions before writing. Explore, CLI restores and incoming Live changes share the restore engine. [Interaction design sketch](../research/0.1.0-performance.md#interaction-design)

## Implementation order

Start with a Rust slice that can back up and restore a local repository. Test initial and repeated backup, file-level and full restore, and interrupted operations. Exercise S3 early to test byte ranges and conditional publication before freezing the format. Benchmark a minimal Gib engine against `rustic_core`. Pack and chunk sizes, chunking strategy, compression defaults and numerical performance targets remain benchmark decisions. [Benchmark plan](../research/0.1.0-performance.md#first-cut-and-release-gates)

The [first complete backup contract](0008-deliver-the-first-complete-backup.md) sets the delivery and performance gates. [Publication and recovery](0009-publish-and-resume-backup-operations.md), [repository encryption](0010-initialize-repository-encryption-explicitly.md) and [single-snapshot restore](0011-select-and-restore-one-snapshot.md) define the accompanying operation contracts.
