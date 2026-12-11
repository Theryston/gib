use gib_core::{
    BackupRequest, HistoricalCatalog, Repository, RestoreRequest, Storage, backup, list_directory,
    restore,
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
        _ => return Err("Usage: repository-consumer <repo> | backup <repo> <source> | list <repo> <snapshot> <directory> | history <repo> <path> | restore <repo> <snapshot> <target> [path]".into()),
    }
    Ok(())
}
