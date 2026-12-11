use std::num::NonZeroUsize;
use std::time::Instant;

use gib_core::{
    BackupRequest, HistoricalCatalog, Repository, RepositoryAccess, RestoreRequest, Storage,
    backup, list_directory, list_directory_page, restore,
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [path] => {
            let repository = Repository::open(Storage::local(path)?).await?;
            println!("{}", repository.id());
        }
        [command, path, source] if command == "backup" => {
            let outcome = backup(BackupRequest::new(Storage::local(path)?, source)).await?;
            println!("{} {}", outcome.snapshot_id, outcome.repository_id);
        }
        [command, path, reference, directory] if command == "list" => {
            let reference = reference.to_str().ok_or("Expected a UTF-8 snapshot reference")?;
            let listing = list_directory(Storage::local(path)?, reference, directory).await?;
            for entry in listing.entries {
                println!("{} {:?} {:?}", listing.snapshot_id, entry.entry_type, entry.path);
            }
        }
        [command, path, entry] if command == "history" => {
            let catalog = HistoricalCatalog::rebuild(Storage::local(path)?).await?;
            for revision in catalog.revisions(entry)? {
                println!("{} {:?}", revision.restore.snapshot_id, revision.restore.path);
            }
        }

        [command, path, source, credentials] if command == "encrypted-backup" => {
            let access = RepositoryAccess::default()
                .encrypt_on_creation()
                .with_password(std::fs::read(credentials)?);
            let outcome = backup(BackupRequest::new(Storage::local(path)?, source).with_access(access)).await?;
            println!("{} {}", outcome.snapshot_id, outcome.repository_id);
        }
        [command, path, reference, target, credentials] if command == "encrypted-restore" => {
            let reference = reference.to_str().ok_or("Expected a UTF-8 snapshot reference")?;
            let access = RepositoryAccess::default().with_password(std::fs::read(credentials)?);
            let request = RestoreRequest::new(Storage::local(path)?, reference, target).with_access(access);
            let outcome = restore(request).await?;
            println!("{} {}", outcome.snapshot_id, outcome.repository_id);
        }
        [command, path, entry, credentials] if command == "encrypted-history" => {
            let access = RepositoryAccess::default().with_password(std::fs::read(credentials)?);
            let repository = Repository::open_with_access(Storage::local(path)?, &access).await?;
            let catalog = HistoricalCatalog::rebuild_with_repository(repository).await?;
            for revision in catalog.revisions(entry)? {
                println!("{} {:?}", revision.restore.snapshot_id, revision.restore.path);
            }
        }
        [command, path, cache, limit] if command == "catalog" => {
            let batches: NonZeroUsize = limit.to_str().ok_or("Expected a batch count")?.parse()?;
            let page_size = NonZeroUsize::new(64).unwrap();
            let storage = Storage::local(path)?;
            let started = Instant::now();
            let mut catalog = HistoricalCatalog::open(storage.clone(), cache).await?;
            let open_ns = started.elapsed().as_nanos();
            let started = Instant::now();
            let coverage = catalog.catch_up(batches).await?;
            let catch_up_ns = started.elapsed().as_nanos();
            let started = Instant::now();
            let paths = catalog.paths_page("", None, page_size)?;
            let first_path_page_ns = started.elapsed().as_nanos();
            let started = Instant::now();
            let revisions = match paths.entries.first() {
                Some(path) => catalog.revisions_page(path, None, page_size)?.entries.len(),
                None => 0,
            };
            let first_revision_page_ns = started.elapsed().as_nanos();
            let started = Instant::now();
            let directory = list_directory_page(storage, "latest", "", None, page_size).await?;
            let first_directory_page_ns = started.elapsed().as_nanos();
            println!(
                "{} {} {open_ns} {catch_up_ns} {first_path_page_ns} {first_revision_page_ns} {first_directory_page_ns} {} {revisions} {}",
                coverage.indexed_generation, coverage.committed_generation, paths.entries.len(), directory.entries.len(),
            );
        }
        [command, path, reference, target, selection @ ..] if command == "restore" => {
            let reference = reference.to_str().ok_or("Expected a UTF-8 snapshot reference")?;
            let mut request = RestoreRequest::new(Storage::local(path)?, reference, target);
            match selection {
                [] => {}
                [path] => request = request.only(path),
                _ => return Err("Expected at most one snapshot-relative path".into()),
            }
            let outcome = restore(request).await?;
            println!("{} {}", outcome.snapshot_id, outcome.repository_id);
        }
        _ => return Err("Usage: repository-consumer <repo> | backup <repo> <source> | list <repo> <snapshot> <directory> | history <repo> <path> | encrypted-backup <repo> <source> <password-file> | encrypted-history <repo> <path> <password-file> | encrypted-restore <repo> <snapshot> <target> <password-file> | catalog <repo> <cache> <batches> | restore <repo> <snapshot> <target> [path]".into()),
    }
    Ok(())
}
