use gib_core::{Repository, Storage};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("Expected a repository path")?;
    let storage = Storage::local(path)?;
    let repository = Repository::open(storage).await?;
    println!("{}", repository.id());
    Ok(())
}
