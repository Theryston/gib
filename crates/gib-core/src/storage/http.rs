use std::io;

use reqwest::{Error, Response};

pub(super) async fn read_prefix(
    mut response: Response,
    limit: usize,
    map_error: fn(Error) -> io::Error,
) -> io::Result<Vec<u8>> {
    let mut prefix = Vec::new();
    while prefix.len() < limit {
        let Some(chunk) = response.chunk().await.map_err(map_error)? else {
            break;
        };
        let count = chunk.len().min(limit - prefix.len());
        prefix.extend_from_slice(&chunk[..count]);
    }
    Ok(prefix)
}
