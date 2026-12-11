# Public Rust core and a separate CLI

Build Gib `0.1.0` as a Cargo workspace with a public Rust library and a separate Rust CLI package that produces the `gib` executable. Backup, restore, history, Live, migration and repository rules belong to the library. The CLI calls its public interface and owns terminal interaction, local settings discovery and process lifecycle. This establishes a single implementation for future Rust consumers such as a desktop application or a hosted worker.

The library operates on explicit repository, source and destination handles. The caller supplies operation settings and an authorized storage context. It can observe typed progress and request cancellation for each operation. Repository identity and optional snapshot provenance are file-history concepts. Account identity, access policy, job scheduling and billing belong to the application embedding the library.

The first implementation proves the interface with a CLI caller and a separate headless Rust caller against the same local repository. Validate Local and S3 behavior before stabilizing the storage extension interface. Publish the library with a small Rust interface and version the repository format independently. [Implementation research and release checks](../research/0.1.0-core-cli.md) · [Snapshot and storage design](0001-complete-snapshots-with-incremental-storage.md)
