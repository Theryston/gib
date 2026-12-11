use std::io;
use std::sync::atomic::Ordering;
use std::time::Duration;

use reqwest::{Body, Method, StatusCode, Url, header};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::task::JoinSet;
use tokio_util::io::ReaderStream;

use super::{WebDavStorage, request_error, send, status_error};
use crate::storage::{CreateOutcome, TRANSFER_BUFFER};

pub(super) const STAGING: &str = ".gib-staging";
const SUPPORTED_SERVER: &str = "rclone/v1.76.1";
const PROBE_WRITERS: usize = 8;

impl WebDavStorage {
    pub(super) async fn verify_publication(&self) -> io::Result<()> {
        let result = self.probe().await;
        self.verified_publication
            .store(result.is_ok(), Ordering::Release);
        result
    }

    async fn probe(&self) -> io::Result<()> {
        let response = send(self.request(Method::OPTIONS, self.registered_root.clone())).await?;
        if response.status() != StatusCode::OK {
            return Err(status_error(
                "publication capability check",
                response.status(),
            ));
        }
        let mut server = response.headers().get_all(header::SERVER).iter();
        if server.next().is_none_or(|name| name != SUPPORTED_SERVER) || server.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "WebDAV publication requires rclone v1.76.1 serving a local filesystem",
            ));
        }
        self.ensure_collection(&self.staging_url("")).await?;
        let nonce = new_nonce()?;
        let destination = self.staging_url(&format!("probe-{nonce}-final"));
        let contenders: Vec<_> = (0..=PROBE_WRITERS)
            .map(|index| {
                let name = format!("probe-{nonce}-{index}");
                let url = self.staging_url(&name);
                (url, name)
            })
            .collect();
        let result = self.probe_move(&contenders, &destination).await;
        for (url, _) in &contenders {
            self.delete_staging(url.clone()).await;
        }
        self.delete_staging(destination).await;
        result
    }

    async fn probe_move(&self, contenders: &[(Url, String)], destination: &Url) -> io::Result<()> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "WebDAV did not preserve exactly one winning staged MOVE",
            )
        };
        for (url, payload) in contenders {
            self.stage_bytes(url, payload.as_bytes()).await?;
        }
        if self.object_exists(destination).await? {
            return Err(invalid());
        }

        let mut pending: JoinSet<io::Result<(usize, StatusCode)>> = JoinSet::new();
        for (index, (url, _)) in contenders[..PROBE_WRITERS].iter().enumerate() {
            let request = self.move_request(url, destination);
            pending.spawn(async move { Ok((index, send(request).await?.status())) });
        }
        let mut winners = Vec::new();
        let mut rejected = 0;
        while let Some(result) = pending.join_next().await {
            match result.map_err(io::Error::other)?? {
                (index, StatusCode::CREATED) => winners.push(index),
                (_, StatusCode::LOCKED | StatusCode::PRECONDITION_FAILED) => rejected += 1,
                (_, status) => return Err(status_error("publication probe MOVE", status)),
            }
        }
        let [winner] = winners.as_slice() else {
            return Err(invalid());
        };
        if rejected != PROBE_WRITERS - 1 {
            return Err(invalid());
        }
        let winner_bytes = contenders[*winner].1.as_bytes();
        self.verify_bytes(destination, winner_bytes).await?;
        let (stale, _) = &contenders[PROBE_WRITERS];
        if send(self.move_request(stale, destination)).await?.status()
            != StatusCode::PRECONDITION_FAILED
        {
            return Err(invalid());
        }
        self.verify_bytes(destination, winner_bytes).await
    }

    pub(super) async fn publish_bytes(&self, key: &str, bytes: &[u8]) -> io::Result<CreateOutcome> {
        self.prepare_publication(key).await?;
        let stage = self.staging_url(&new_nonce()?);
        let result = async {
            self.stage_bytes(&stage, bytes).await?;
            self.publish_stage(
                &stage,
                &self.object_url(key),
                bytes.len() as u64,
                &sha256(bytes),
            )
            .await
        }
        .await;
        self.delete_staging(stage).await;
        result
    }

    pub(super) async fn publish_file(
        &self,
        key: &str,
        file: &std::fs::File,
        length: u64,
        checksum: &str,
    ) -> io::Result<CreateOutcome> {
        self.prepare_publication(key).await?;
        let stage = self.staging_url(&new_nonce()?);
        let result = async {
            let mut file = tokio::fs::File::from_std(file.try_clone()?);
            file.rewind().await?;
            file.set_max_buf_size(TRANSFER_BUFFER);
            let stream = ReaderStream::with_capacity(file.take(length), TRANSFER_BUFFER);
            self.put_stage(&stage, Body::wrap_stream(stream), length)
                .await?;
            if !self.object_matches(&stage, length, checksum).await? {
                return Err(invalid_staging());
            }
            self.publish_stage(&stage, &self.object_url(key), length, checksum)
                .await
        }
        .await;
        self.delete_staging(stage).await;
        result
    }

    async fn prepare_publication(&self, key: &str) -> io::Result<()> {
        if !self.verified_publication.load(Ordering::Acquire) {
            self.verify_publication().await?;
        }
        let mut parent = self.object_url(key);
        parent
            .path_segments_mut()
            .expect("HTTP URL is hierarchical")
            .pop()
            .push("");
        self.ensure_collection(&parent).await
    }

    async fn stage_bytes(&self, stage: &Url, bytes: &[u8]) -> io::Result<()> {
        self.put_stage(stage, Body::from(bytes.to_vec()), bytes.len() as u64)
            .await?;
        self.verify_bytes(stage, bytes).await
    }

    async fn verify_bytes(&self, url: &Url, bytes: &[u8]) -> io::Result<()> {
        if !self
            .object_matches(url, bytes.len() as u64, &sha256(bytes))
            .await?
        {
            return Err(invalid_staging());
        }
        Ok(())
    }

    async fn put_stage(&self, stage: &Url, body: Body, length: u64) -> io::Result<()> {
        let response = send(
            self.request(Method::PUT, stage.clone())
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::CONTENT_LENGTH, length)
                .body(body),
        )
        .await?;
        match response.status() {
            StatusCode::CREATED | StatusCode::NO_CONTENT | StatusCode::OK => Ok(()),
            status => Err(status_error("staging upload", status)),
        }
    }

    async fn publish_stage(
        &self,
        stage: &Url,
        destination: &Url,
        length: u64,
        checksum: &str,
    ) -> io::Result<CreateOutcome> {
        for attempt in 0..5 {
            match send(self.move_request(stage, destination)).await {
                Ok(response) => match response.status() {
                    StatusCode::CREATED => return Ok(CreateOutcome::Created),
                    status @ (StatusCode::PRECONDITION_FAILED | StatusCode::LOCKED) => {
                        if self.object_exists(destination).await? {
                            return Ok(CreateOutcome::AlreadyExists);
                        }
                        if status == StatusCode::LOCKED && attempt < 4 {
                            tokio::time::sleep(Duration::from_millis(10 << attempt)).await;
                            continue;
                        }
                        return Err(status_error("publication MOVE", status));
                    }
                    status => {
                        if status.is_server_error()
                            && matches!(
                                self.object_matches(destination, length, checksum).await,
                                Ok(true)
                            )
                        {
                            return Ok(CreateOutcome::Created);
                        }
                        return Err(status_error("publication MOVE", status));
                    }
                },
                Err(error) => {
                    if matches!(
                        self.object_matches(destination, length, checksum).await,
                        Ok(true)
                    ) {
                        return Ok(CreateOutcome::Created);
                    }
                    return Err(error);
                }
            }
        }
        unreachable!("final MOVE attempt always returns")
    }

    fn move_request(&self, stage: &Url, destination: &Url) -> reqwest::RequestBuilder {
        self.request(
            Method::from_bytes(b"MOVE").expect("valid WebDAV method"),
            stage.clone(),
        )
        .header("Destination", destination.as_str())
        .header("Overwrite", "F")
    }

    async fn object_exists(&self, url: &Url) -> io::Result<bool> {
        let response = send(self.request(Method::GET, url.clone())).await?;
        match response.status() {
            StatusCode::OK => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            status => Err(status_error("publication read-back", status)),
        }
    }

    async fn object_matches(
        &self,
        url: &Url,
        expected_len: u64,
        expected: &str,
    ) -> io::Result<bool> {
        let mut response = send(self.request(Method::GET, url.clone())).await?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Ok(false),
            status => return Err(status_error("publication read-back", status)),
        }
        let mut hash = Sha256::new();
        let mut length = 0;
        while let Some(bytes) = response.chunk().await.map_err(request_error)? {
            length += bytes.len() as u64;
            if length > expected_len {
                return Ok(false);
            }
            hash.update(&bytes);
        }
        Ok(length == expected_len && hex::encode(hash.finalize()) == expected)
    }

    async fn delete_staging(&self, url: Url) {
        let _ = send(self.request(Method::DELETE, url)).await;
    }

    fn staging_url(&self, name: &str) -> Url {
        let mut url = self.registered_root.clone();
        url.path_segments_mut()
            .expect("HTTP URL is hierarchical")
            .pop_if_empty()
            .push(STAGING)
            .push(name);
        url
    }
}

fn invalid_staging() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "WebDAV staged object did not match the uploaded bytes",
    )
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn new_nonce() -> io::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(hex::encode(bytes))
}
