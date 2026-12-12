# Resolve backup options from project configuration

Gib `0.1.0` uses a project's `gib.toml` to share backup settings and lets an invocation override individual options. Resolve those settings before opening or initializing the repository so the terminal, JSON mode and Rust callers can use the same backup rules. [Legacy project configuration](https://github.com/Theryston/gib/blob/e393cf6/README.md#L649-L717) · [Repository selection](0003-select-backup-repositories-by-storage-and-key.md)

## Select the file and resolve paths

- Search from the invocation's working directory to the filesystem root. Use the closest `gib.toml` as the single project configuration. If the search finds no file, use explicit flags and built-in defaults. A candidate that exists but cannot be loaded ends the command with an error.
- `--config <path>` selects exactly that file. Resolve a relative flag value against the working directory and report a missing or unreadable file as an error. `--no-config` bypasses project configuration for the invocation. Using both flags is a usage error.
- Resolve paths supplied by `gib.toml` against the directory of the file itself after following symbolic links. Resolve paths supplied by flags against the working directory. Use an absolute path as supplied. For example, if `project/gib.toml` points to `settings/backup.toml`, its `root_path = "./data"` refers to `settings/data`.
- The working directory is also the default backup source. Changing `--root-path` or `[backup].root_path` leaves configuration discovery and the working-directory key default independent of the source. [Repository selection](0003-select-backup-repositories-by-storage-and-key.md#resolve-the-backup-destination)

## Validate the schema and apply precedence

Treat a missing `version` as version `1`. Every table and option is optional. Version `1` recognizes the existing project settings so one file can serve backup, Live and restore. Each command applies the settings it uses.

| Table | Recognized fields |
| --- | --- |
| `[repository]` | `storage`, `key` |
| `[backup]` | `root_path`, `comment` (legacy alias `message`), `compress`, `chunk_size`, `concurrency`, `memory_budget`, `ignore` |
| `[live]` | `message`, `debounce_ms`, `poll_ms` |
| `[restore]` | `target_path` |

The restore CLI accepts the legacy `[restore].target_path` field in the schema. It uses the working directory as its destination unless `--target-path` is supplied. [Restore destination selection](0011-select-and-restore-one-snapshot.md#select-the-snapshot-and-paths)

Reject malformed TOML, duplicate or unknown keys and tables, wrong types, unsupported versions and invalid field values throughout the selected file. For example, reject `backup.concurrency = 0` even when `--concurrency 4` is present. [Versioned configuration scope](https://github.com/Theryston/gib/issues/30) · [Backup tuning rules](0006-configure-backup-tuning-and-resource-limits.md)

For scalar options, an explicit flag takes precedence over the file, and the file takes precedence over a built-in default. Preserve omission through argument parsing so a parser default cannot override the file. After resolution, check the environment for the effective settings, including source access and storage lookup. A valid `--root-path` can replace a configured path that is absent on this machine. Discovery and precedence are the same in terminal and JSON modes.

## Combine backup exclusions

Use the deduplicated union of `[backup].ignore` and every `--ignore` value. Validate each item as a single literal name. Reject an empty entry, `.` or `..`, or a value containing a path separator, and identify the offending item. Match names exactly and case-sensitively within the selected source tree. `dist` excludes entries named `dist` at any depth, and `*.log` matches the literal name `*.log`. A matching directory prunes its subtree. Begin matching below the selected source root.

Exclude matching entries from the next snapshot even when older snapshots contain them. Retain older snapshots as recorded. Include `.git` by default and apply the same explicit exclusion rule when it appears in the file or a flag. [Complete snapshots](0001-complete-snapshots-with-incremental-storage.md)

## Keep configuration rules reusable

The CLI discovers and reads the file, gathers explicit flag values, supplies the working directory and resolved file directory, and handles prompts and output. `gib-core` decodes the schema from supplied content, validates settings, resolves precedence and paths using those supplied directories, combines exclusions and validates the resulting backup request. Its configuration resolver uses explicit inputs. Rust callers can also supply typed backup options directly.

Report configuration failures on stderr with a nonzero exit status. Include the relevant flag or file path, the field or list item when known, and the reason. Include line and column when the parser can identify them. Use the existing JSON error envelope with a stable code and structured location details for the same failure. Keep raw file contents out of diagnostics. Resolve and validate options before repository initialization or snapshot writes. Implement and exercise this contract through the first end-to-end backup. [Core and CLI boundaries](0002-public-rust-core-and-cli.md)
