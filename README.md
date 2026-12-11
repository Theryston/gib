# Gib

Gib preserves file history for backup, recovery and synchronization. `gib-core` is the Rust library. `gib-cli` provides the `gib` executable and uses the library's public interface.

## Development

Use stable Rust with Cargo and run from the workspace root.

```sh
cargo run -p gib-cli -- --help
cargo test --workspace
```

Repository initialization belongs to the core. The backup flow will call `Repository::init` with the selected destination storage to open or create a repository. The metadata format is versioned independently of the Cargo packages.

`Repository` uses the storage adapter for bounded reads and conditional object creation. The local adapter supplies filesystem behavior. Future adapters can supply the same operations for other destinations.

The standalone Rust consumer opens the repository through `gib-core` and prints its ID. Its manifest depends on the library directly, outside the Gib workspace.

```sh
cargo run --manifest-path tests/fixtures/repository-consumer/Cargo.toml -- path/to/existing-repository
```
