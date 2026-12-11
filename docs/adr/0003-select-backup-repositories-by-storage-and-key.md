# Select backup repositories by storage and key

Gib `0.1.0` selects a backup repository by resolving a named storage to its destination root and a repository key to a child of that root. The pair locates the repository, and the repository's persisted `RepositoryId` identifies it. This keeps history addressable from any machine that can reach the same destination, with the backup source supplied independently. [Named storage registration](https://github.com/Theryston/gib/issues/101) · [Core and CLI boundaries](0002-public-rust-core-and-cli.md)

## Resolve the backup destination

| Input | Precedence |
| --- | --- |
| Storage | `--storage`, then `[repository].storage` in `gib.toml`, then a terminal selection. Ask the user to select even when a single storage is registered. |
| Repository key | `--key`, then `[repository].key` in `gib.toml`, then the name of the current working directory. A valid default applies automatically in every output mode. |

The CLI discovers the closest `gib.toml` by walking up from the working directory. `--config` selects a file explicitly and `--no-config` disables discovery. The same precedence applies in JSON mode and when running without a terminal. Both cases return an error for a missing storage and use the working directory default for an omitted key.

A key is a single portable path segment made of lowercase ASCII letters, digits, underscores and hyphens. Validate flag and configuration values as supplied. For the directory name default, lowercase its ASCII letters before validating. If the directory has no usable name, prompt for a valid key in an interactive terminal and return a validation error in JSON mode or without a terminal.

The `0.0.47` backup used the basename of the resolved source root. This matched the working directory for the common case. In `0.1.0` the default follows the working directory even when `--root-path` or the project configuration selects a different source. That keeps changing the files to back up independent of changing the destination. [Legacy backup resolution](https://github.com/Theryston/gib/blob/e393cf6/src/commands/backup.rs#L1215-L1242)

## Open or initialize during backup

- A Local storage rooted at `xxx` with key `yyy` places the repository data in `xxx/yyy`. S3 and WebDAV scope repository data to the equivalent child of their registered root. The backup reads the source tree and writes repository data under the selected child.
- The first backup initializes the selected repository when its metadata is absent. It opens a compatible repository when one is present, including when it has yet to receive a snapshot. Conditional metadata creation preserves existing data and makes concurrent initializers converge on one repository ID.
- Backups that resolve to the same destination share its history, including when the source or machine differs. Two working directories named `fotos` that use the same storage and default key both select `fotos`. Choose distinct keys to keep separate histories. A backup publishes a snapshot of its current source and preserves earlier snapshots in the repository.
- If the selected location contains invalid or incompatible Gib metadata, report the error and preserve the existing data. Import legacy history into a separate destination through `gib migrate`. [Snapshot and migration design](0001-complete-snapshots-with-incremental-storage.md)
- For Local storage, refuse equal or nested source and repository roots in either direction, including overlap through a symbolic link. Check before initialization or repository writes so a backup cannot capture its own repository data.

`gib-core` owns key validation, destination scoping, overlap checks and repository lifecycle. The CLI discovers configuration, gathers flags and terminal input, passes the working directory and source as separate inputs, and renders the result. Wire these rules into the first end-to-end backup so the CLI and public Rust interface exercise the same repository operations.
