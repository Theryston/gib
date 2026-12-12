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

WebDAV backup supports rclone v1.76.1 running as a single WebDAV server over a local filesystem with VFS caching off. Keep staging and repositories on the same filesystem and preserve the provider's `Server` header and WebDAV requests through any proxy. Gib checks atomic publication with disposable staged objects before writing repository data. The credentials need to create collections, read, upload, move, and delete staged objects under `.gib-staging/` within the registered collection. Abruptly interrupted uploads can leave unreferenced staging objects.

WebDAV restore verifies ranged responses and can fall back to streaming whole packs into the system temporary directory. A restore downloads each fallback pack at most once, then verifies the requested records before installing files.

## Backup and restore

Backup seals and sends packs in bounded windows while reading the source. With
the default memory budget and chunk size, file data is staged in memory. Tighter
memory budgets use bounded scratch files, which are recycled between windows.
Local repositories still need free space for the packs they store. Wide directory
scans may spill the pending directory queue to temporary storage.

When creating a backup, enter an optional comment at the terminal prompt or
use `gib backup --comment "Before reorganizing Downloads"`. Press Enter on an
empty prompt to skip it. Set `[backup].comment` in `gib.toml` for a default.
The restore snapshot picker is searchable by comment and shows the first
eight characters of each snapshot ID.

`gib restore --storage local --backup latest` restores a whole snapshot into the
working directory. Choose another destination with `--target-path <PATH>`. The
repository key comes from `--key`, `[repository].key` in `gib.toml`, or the
lowercase working-directory name, in that order. Use a full snapshot ID or
unique prefix to choose an older snapshot.
Repeat `--only <PATH>` for literal snapshot-relative files or directory subtrees.

In a terminal, `--only` without a path opens the selector. Use the arrow keys to
navigate, Space to select, `/` to search, Enter to review, and Esc to cancel. The
review lists conflicting destination paths before anything is written. Outside a
terminal, supply `--backup`. Pass `--overwrite` to approve replacement
of conflicting regular files and updates to selected directory metadata.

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

The WebDAV CLI integration suite can start a pinned rclone server on loopback, make two backups and restore from both after restarting the server. Set `GIB_TEST_RCLONE_BIN` to the path to rclone v1.76.1.

```sh
cargo test -p gib-cli --test webdav_registration backs_up_and_restores_retained_webdav_snapshots_after_provider_restart -- --ignored
```

A new backup repository is clear by default. Start the first backup with
`gib backup --storage local --key work --encrypt --password-file ./repository-password`
to create an encrypted repository. Interactive mode prompts for a hidden password and
its confirmation when no file is supplied. Use `--password-file -` to read from stdin.
Supply the password when opening the repository for later backups, pending operations,
continuation and restore. Existing clear repositories reject a password or an encryption
request.

Encrypted repositories keep their snapshot contents and metadata protected in storage.
Their historical catalog runs in memory, and their backup skips the persistent source
cache. Repository passwords are independent of credentials used to reach S3 or WebDAV.

`Repository` uses the storage adapter for bounded reads and conditional object creation. The Local adapter is always available. Rust consumers can enable the `s3` and `webdav` features independently. The CLI enables both.

The standalone Rust consumer opens the repository through `gib-core` and prints its ID. Its manifest depends on the library directly, outside the Gib workspace.

```sh
cargo run --manifest-path tests/fixtures/repository-consumer/Cargo.toml -- path/to/existing-repository
```
