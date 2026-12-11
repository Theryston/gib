use std::io::{self, SeekFrom};
use std::path::Path;

use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use reqwest::{Method, Response, StatusCode, header};

use super::{WebDavStorage, request_error, send, status_error};
use crate::storage::http::{matches_content_range, read_prefix};
use crate::storage::{PackCache, TRANSFER_BUFFER};

impl WebDavStorage {
    pub(super) async fn read_cached_pack_range(
        &self,
        key: &str,
        checksum: &[u8; 32],
        offset: u64,
        length: usize,
        cache: &mut PackCache,
    ) -> io::Result<Vec<u8>> {
        if let Some((kind, message)) = cache.failures.get(checksum) {
            return Err(io::Error::new(*kind, message.clone()));
        }
        let end = range_end(offset, length)?;
        let name = hex::encode(checksum);
        if let Some(directory) = &cache.directory {
            match File::open(directory.path().join(&name)).await {
                Ok(file) => return read_file_range(file, offset, length).await,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }

        let response = send(
            self.request(Method::GET, self.object_url(key))
                .header(header::RANGE, format!("bytes={offset}-{end}")),
        )
        .await?;
        let response = match response.status() {
            StatusCode::PARTIAL_CONTENT
                if matches_content_range(response.headers(), offset, end) =>
            {
                return read_exact_range(response, length).await;
            }
            StatusCode::OK if !response.headers().contains_key(header::CONTENT_RANGE) => {
                Ok(response)
            }
            StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE => {
                drop(response);
                send(self.request(Method::GET, self.object_url(key))).await
            }
            status => return Err(status_error("pack range read", status)),
        };

        let result = async {
            let response = response?;
            if cache.directory.is_none() {
                cache.directory = Some(
                    tempfile::Builder::new()
                        .prefix("gib-restore-packs-")
                        .tempdir()?,
                );
            }
            let directory = cache.directory.as_ref().expect("pack scratch exists");
            spool_pack(
                response,
                &directory.path().join(name),
                cache.max_pack_length,
                checksum,
            )
            .await
        }
        .await;
        if let Err(error) = &result {
            // Restores may continue to other entries. A failed transfer must
            // not become a cached pack or be downloaded again for another file.
            cache
                .failures
                .insert(*checksum, (error.kind(), error.to_string()));
        }
        read_file_range(result?, offset, length).await
    }
}

fn range_end(offset: u64, length: usize) -> io::Result<u64> {
    (length as u64)
        .checked_sub(1)
        .and_then(|last| offset.checked_add(last))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid WebDAV pack range"))
}

async fn read_exact_range(response: Response, length: usize) -> io::Result<Vec<u8>> {
    let bytes = read_prefix(response, length.saturating_add(1), request_error).await?;
    if bytes.len() != length {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "WebDAV range body length differs from the requested byte count",
        ));
    }
    Ok(bytes)
}

async fn spool_pack(
    mut response: Response,
    path: &Path,
    max_length: u64,
    checksum: &[u8; 32],
) -> io::Result<File> {
    if response.status() != StatusCode::OK {
        return Err(status_error("full pack read", response.status()));
    }
    if response.headers().contains_key(header::CONTENT_RANGE) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "WebDAV full pack response carried a Content-Range",
        ));
    }
    if response
        .content_length()
        .is_some_and(|length| length > max_length)
    {
        return Err(oversize_pack());
    }

    let mut file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .await?;
    file.set_max_buf_size(TRANSFER_BUFFER);
    let mut length = 0;
    let mut hash = Sha256::new();
    while let Some(bytes) = response.chunk().await.map_err(request_error)? {
        length += bytes.len() as u64;
        if length > max_length {
            return Err(oversize_pack());
        }
        hash.update(&bytes);
        for chunk in bytes.chunks(TRANSFER_BUFFER) {
            file.write_all(chunk).await?;
        }
    }
    file.flush().await?;
    if hash.finalize().as_slice() != checksum {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "WebDAV full pack checksum mismatch",
        ));
    }
    Ok(file)
}

async fn read_file_range(mut file: File, offset: u64, length: usize) -> io::Result<Vec<u8>> {
    file.set_max_buf_size(TRANSFER_BUFFER);
    file.seek(SeekFrom::Start(offset)).await?;
    let mut bytes = vec![0; length];
    file.read_exact(&mut bytes).await?;
    Ok(bytes)
}

fn oversize_pack() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "WebDAV full pack exceeds the size limit",
    )
}
