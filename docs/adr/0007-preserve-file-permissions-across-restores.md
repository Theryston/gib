# Preserve file permissions across restores

Gib `0.0.47` stored a nine-bit mode for each file, using a synthesized Unix mode for Windows files. Gib `0.1.0` keeps those behaviors and records how new permission values were captured. The shared restore engine applies the destination's supported permissions even when it can reuse the existing content. [Legacy permission helper](https://github.com/Theryston/gib/blob/e393cf6/src/core/permissions.rs#L5-L46) · [Legacy restore](https://github.com/Theryston/gib/blob/e393cf6/src/core/restore.rs#L89-L135) · [Shared restore engine](0001-complete-snapshots-with-incremental-storage.md)

## Record permissions with the file

- For Unix files capture `mode & 0o777`, keeping read, write and execute bits for owner, group and others. The regular-file permission record is limited to these nine bits. Ownership, ACLs and privileged mode bits are outside this permission contract.
- For Windows files capture the read-only attribute and the legacy executable hint. Set the hint when the source filename has one of the extensions `.exe`, `.bat`, `.cmd`, `.com`, `.msi` or `.ps1`, matching case-insensitively. Store it at capture time so it remains available when restoring under a different name. [Windows file attributes](https://learn.microsoft.com/en-us/windows/win32/fileio/file-attribute-constants)
- Migrate the recorded `0.0.47` mode as a legacy mode with unknown provenance. Its original `u32` field cannot distinguish a Unix mode from a synthesized Windows mode. Preserve its nine permission bits and validate stored modes against that range. [Legacy file metadata](https://github.com/Theryston/gib/blob/e393cf6/src/core/metadata.rs#L33-L40)
- Include permissions in the snapshot file entry and its identity. A permission-only change updates the file entry and can reuse the same data chunks. Capture permissions from the validated regular file through its file handle. [Source scanner](0005-scan-backup-sources-incrementally.md#traverse-and-classify-entries)

## Project the recorded permissions to the target

| Recorded permissions | Restore to Unix | Restore to Windows |
| --- | --- | --- |
| Unix mode | Apply the recorded nine bits exactly. | Set read-only when none of the `0o222` write bits are set. Clear it otherwise. |
| Windows read-only and executable hint | Use `0644` for writable files and `0444` for read-only files. With the executable hint, use `0755` and `0555` respectively. | Apply the recorded read-only attribute. |
| Legacy mode | Apply the recorded nine bits exactly. | Use the same write-bit projection as for a recorded Unix mode. |

When restoring a recorded mode to Windows, report that only its read-only projection was applied. This expected loss of detail is a structured compatibility warning. A successfully applied projection counts as a successful restore. Windows permissions here concern the read-only attribute and remain subject to the destination's access controls. [Rust permission semantics by platform](https://doc.rust-lang.org/std/fs/struct.Permissions.html#method.set_readonly)

## Verify permissions before installing the file

- Compare the destination both by verified content and by the permissions it can represent. If the bytes already match and permissions differ, prepare the replacement from those verified local bytes. If the destination has hard links, change only the selected path by replacing it with its own file. Other names retain their previous permissions.
- Apply the projected permissions to the verified sibling temporary file and read them back before the atomic install. A rejected permission change or a resulting value that differs from the projection fails the entry, including when the destination filesystem reports success but does not retain the permissions. Use an install operation that retains the verified permissions. [Atomic restore scope](https://github.com/Theryston/gib/issues/56)
- If an existing read-only target is authorized for overwrite, install only when the filesystem supports an atomic replacement that preserves the original on failure. Otherwise fail the entry and keep the existing file and attribute intact. Reject a change to the validated target path or identity before installation. [Windows rename options](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/4217551b-d2c0-42cb-9dc1-69a716cf6d0c)
- Report each failed entry with its path and reason, and clean up its temporary file. Continue restoring other independent entries. Return a nonzero result when any entry fails and report which entries were restored and which failed. The core supplies typed results and warnings to CLI restore, Explore and incoming Live operations. The CLI presents the same outcomes in terminal and JSON modes. [Core and CLI boundaries](0002-public-rust-core-and-cli.md)

Exercise the contract with Unix and Windows round trips, both cross-platform mappings, a migrated legacy mode, a permission-only change with identical bytes, and failures during permission application and verification. Verify that an existing target survives a failed install and that correcting a hard-linked path leaves its aliases intact.
