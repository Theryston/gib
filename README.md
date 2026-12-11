# Gib

Gib preserves file history for backup, recovery and synchronization. `gib-core` is the Rust library. `gib-cli` provides the `gib` executable and uses the library's public interface.

## Storage registrations

Run `gib storage` in a terminal to open the storage dashboard. Use the arrow keys to browse, `N` to add, `E` to edit, `Delete` to remove, `/` to filter and `?` for the full key map. Forms accept `Ctrl+S` to save. The dashboard requires interactive mode.

Click the footer actions, fields and options to work with the mouse. Right-click a destination for its actions, or a text field to select or clear its contents. Use the scroll wheel to browse the list and longer forms.

Use `gib storage add` to choose a storage type and register a destination. Gib creates missing Local directories and WebDAV collections, including their parents, and uses an existing bucket for S3. `gib storage list` shows registrations offline. Use `gib storage remove` to select a registration to remove while preserving its Repository data. For scripts, pass the storage options on `add` and `--name` on `remove`.

To configure a destination by hand, add a `[storage.NAME]` table to `~/.gib/config.toml`.

```toml
[storage.casa]
type = "webdav"
url = "https://dav.example.org/backups/"
username = "your-user"
password = "your-app-password"
```

For `type = "local"`, use an absolute `path`. For `type = "s3"`, provide `region`, `bucket`, `access_key` and `secret_key`, plus an optional `endpoint` for S3-compatible services. Remote credentials are stored as plain text. On Unix, ensure your user owns the file and run `chmod 600 ~/.gib/config.toml` before adding credentials by hand.

S3 backup verifies conditional object creation and byte-range reads using disposable objects under `.gib-probes/` before writing the repository. Give backup credentials read and write access to that prefix. Gib attempts to delete each probe after the check. A bucket policy can grant deletion only for this prefix, or a lifecycle rule can expire leftover probes.

## Development

Use stable Rust with Cargo and run from the workspace root.

```sh
cargo run -p gib-cli -- --help
cargo test --workspace
```

The S3 CLI integration suite includes an opt-in test against a real provider. Start a disposable S3-compatible provider on IPv4 loopback using region `us-east-1` and test credentials `fixture-access-key` and `fixture-secret-key`. Create an empty `gib-backups` bucket. Set `GIB_TEST_S3_ADDR` to the provider's address and port.

```sh
cargo test -p gib-cli --test s3_registration backs_up_and_reopens_snapshots_on_a_real_s3_endpoint -- --ignored
```

Repository initialization belongs to the core. The backup flow will call `Repository::init` with the selected destination storage to open or create a repository. The metadata format is versioned independently of the Cargo packages.

`Repository` uses the storage adapter for bounded reads and conditional object creation. The Local adapter is always available. Rust consumers can enable the `s3` and `webdav` features independently. The CLI enables both.

The standalone Rust consumer opens the repository through `gib-core` and prints its ID. Its manifest depends on the library directly, outside the Gib workspace.

```sh
cargo run --manifest-path tests/fixtures/repository-consumer/Cargo.toml -- path/to/existing-repository
```
