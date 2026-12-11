# Initialize repository encryption explicitly

Gib `0.0.47` chose encryption for each write based on whether a password was supplied. In `0.1.0`, repository initialization establishes one protection policy for the entire repository. Opt-in encryption ships with the complete backup and restore flow. [Legacy mixed-encryption behavior](https://github.com/Theryston/gib/blob/e393cf6/src/commands/backup.rs#L240-L259) · [Encrypted repository design](0001-complete-snapshots-with-incremental-storage.md)

## Choose the policy and supply the password

- A new repository is clear by default. `gib backup --encrypt` requests encrypted initialization and must obtain credentials before writing repository data. Establish the policy once through the same protected initialization used for the repository identity. A compatible marker-only repository can complete its first initialization under its existing ID. Concurrent initializers observe the winning policy. A conflicting request fails explicitly.
- For an existing encrypted repository, supply credentials to unlock it. For an existing clear repository, a supplied password or request to switch its policy is a usage error. Converting an existing repository belongs to an explicit migration or conversion operation. [Repository selection](0003-select-backup-repositories-by-storage-and-key.md)
- In an interactive terminal, prompt without echo when credentials are required and confirm a new password during creation. `--password-file <path>` supplies the password from a file, and `--password-file -` reads it from stdin. Use explicit credential input in JSON or when the terminal cannot prompt. Both backup recovery and restore use the same unlock contract. Pass secrets to `gib-core` through its authorized operation context. Keep password values out of CLI arguments, project files, diagnostics and progress.

## Protect repository data and derived state

Unlock a random repository key once per session with a bounded, versioned Argon2id password derivation and an authenticated key envelope. Use vetted cryptographic libraries and authenticated records for both data and metadata. Validate the format, encryption policy and unlock result before accepting a write. An inaccessible or unauthenticatable repository fails explicitly. [Argon2 specification](https://www.rfc-editor.org/rfc/rfc9106.html)

Apply the policy to snapshot paths, inventory metadata and checkpoints. Protect any local cache that would reveal encrypted repository metadata, or work without that cache when protection is unavailable. Keep the policy independent of backend transport credentials and user authorship. Verify clear and encrypted round trips, missing or wrong credentials, integrity failures, concurrent initialization, and resume after opening an encrypted repository from a fresh process. [Key and metadata research](../research/0.1.0-performance.md#repository-and-publication)
