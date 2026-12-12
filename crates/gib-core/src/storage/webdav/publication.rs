use std::io;
use std::sync::atomic::Ordering;
use std::time::Duration;

use reqwest::{Body, Method, RequestBuilder, StatusCode, Url, header};
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;

use super::{WebDavStorage, request_error, send, status_error};
use crate::storage::CreateOutcome;

pub(super) const STAGING: &str = ".gib-staging";
const SUPPORTED_SERVER: &str = "rclone/v1.76.1";
const PROBE_WRITERS: usize = 8;

enum Publication {
    Moved,
    Reconciled,
    AlreadyExists,
}

impl WebDavStorage {
    pub(super) async fn verify_publication(&self) -> io::Result<()> {
        let result = self.probe().await;
        self.verified_publication
            .store(result.is_ok(), Ordering::Release);
        result
    }

    async fn probe(&self) -> io::Result<()> {
        let staging = self.staging_url("");
        let (response, collection) = tokio::join!(
            send(self.request(Method::OPTIONS, self.registered_root.clone())),
            self.verify_collection(&staging),
        );
        let response = response?;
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
        match collection {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.ensure_write_collection(&staging).await?;
            }
            Err(error) => return Err(error),
        }
        let nonce = new_nonce()?;
        let destination = self.staging_url(&format!("probe-{nonce}-final"));
        let contenders: Vec<_> = (0..PROBE_WRITERS)
            .map(|index| {
                let name = format!("probe-{nonce}-{index}");
                let url = self.staging_url(&name);
                (url, name)
            })
            .collect();
        let result = self.probe_move(&contenders, &destination).await;
        let mut cleanup = JoinSet::new();
        for url in contenders
            .into_iter()
            .enumerate()
            .filter_map(|(index, (url, _))| (result.as_ref().ok() != Some(&index)).then_some(url))
            .chain([destination])
        {
            let request = self.request(Method::DELETE, url);
            cleanup.spawn(send(request));
        }
        while cleanup.join_next().await.is_some() {}
        result.map(|_| ())
    }

    async fn probe_move(
        &self,
        contenders: &[(Url, String)],
        destination: &Url,
    ) -> io::Result<usize> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "WebDAV did not preserve exactly one winning staged MOVE",
            )
        };
        let (staged, occupied) = tokio::join!(
            async {
                let mut staging = JoinSet::new();
                for (url, payload) in contenders {
                    staging.spawn(self.stage_bytes(url, payload.as_bytes()));
                }
                let mut stage_result = Ok(());
                while let Some(result) = staging.join_next().await {
                    if let Err(error) = result.map_err(io::Error::other).and_then(|result| result) {
                        stage_result = Err(error);
                    }
                }
                stage_result
            },
            self.object_exists(destination),
        );
        staged?;
        if occupied? {
            return Err(invalid());
        }

        let mut pending: JoinSet<io::Result<(usize, StatusCode)>> = JoinSet::new();
        for (index, (url, _)) in contenders.iter().enumerate() {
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
        let &[winner] = winners.as_slice() else {
            return Err(invalid());
        };
        if rejected != PROBE_WRITERS - 1 {
            return Err(invalid());
        }
        let (winner_url, payload) = &contenders[winner];
        let winner_bytes = payload.as_bytes();
        // A losing source already carries a different payload. Verify it still
        // exists intact so its retry tests a delayed writer with actual data.
        let (stale, stale_payload) = &contenders[(winner + 1) % PROBE_WRITERS];
        let (_, source_exists, _) = tokio::try_join!(
            self.verify_bytes(destination, winner_bytes),
            self.object_exists(winner_url),
            self.verify_bytes(stale, stale_payload.as_bytes()),
        )?;
        if source_exists {
            return Err(invalid());
        }
        if send(self.move_request(stale, destination)).await?.status()
            != StatusCode::PRECONDITION_FAILED
        {
            return Err(invalid());
        }
        self.verify_bytes(destination, winner_bytes).await?;
        Ok(winner)
    }

    pub(super) async fn publish_bytes(&self, key: &str, bytes: &[u8]) -> io::Result<CreateOutcome> {
        self.publish_body(
            key,
            Body::from(bytes.to_vec()),
            bytes.len() as u64,
            &sha256(bytes),
        )
        .await
    }

    pub(super) async fn publish_pack(
        &self,
        key: &str,
        parts: Vec<bytes::Bytes>,
        length: u64,
        checksum: &str,
    ) -> io::Result<CreateOutcome> {
        let stream = futures_util::stream::iter(parts.into_iter().map(Ok::<_, io::Error>));
        self.publish_body(key, Body::wrap_stream(stream), length, checksum)
            .await
    }

    pub(super) async fn verify_pack_object(
        &self,
        key: &str,
        length: u64,
        checksum: &str,
    ) -> io::Result<bool> {
        object_matches(
            self.request(Method::GET, self.object_url(key)),
            length,
            checksum,
        )
        .await
    }

    async fn publish_body(
        &self,
        key: &str,
        body: Body,
        length: u64,
        checksum: &str,
    ) -> io::Result<CreateOutcome> {
        if !self.verified_publication.load(Ordering::Acquire) {
            self.verify_publication().await?;
        }
        let destination = self.object_url(key);
        let mut parent = destination.clone();
        parent
            .path_segments_mut()
            .expect("HTTP URL is hierarchical")
            .pop()
            .push("");
        let stage = self.staging_url(&new_nonce()?);
        let result = async {
            let (collection, staged) = tokio::join!(
                self.prepare_write_collection(&parent),
                stage_body(
                    self.put_stage_request(&stage, body, length),
                    self.request(Method::GET, stage.clone()),
                    length,
                    checksum,
                ),
            );
            collection?;
            staged?;
            self.publish_stage(&stage, &destination, &parent, length, checksum)
                .await
        }
        .await;
        self.finish_stage(stage, result).await
    }

    async fn finish_stage(
        &self,
        stage: Url,
        result: io::Result<Publication>,
    ) -> io::Result<CreateOutcome> {
        if !matches!(result, Ok(Publication::Moved)) {
            let _ = send(self.request(Method::DELETE, stage)).await;
        }
        result.map(|status| match status {
            Publication::Moved | Publication::Reconciled => CreateOutcome::Created,
            Publication::AlreadyExists => CreateOutcome::AlreadyExists,
        })
    }

    async fn prepare_write_collection(&self, parent: &Url) -> io::Result<()> {
        let checked = {
            const MAX_CHECKED_COLLECTIONS: usize = 512;
            let mut collections = self
                .write_collections
                .lock()
                .map_err(|_| io::Error::other("WebDAV collection cache is unavailable"))?;
            if collections.len() == MAX_CHECKED_COLLECTIONS && !collections.contains_key(parent) {
                collections.clear();
            }
            collections.entry(parent.clone()).or_default().clone()
        };
        checked
            .get_or_try_init(|| self.ensure_write_collection(parent))
            .await?;
        Ok(())
    }

    // All writes here target a Gib collection below the registered root on a
    // server that passed the version check. MKCOL can create the common case
    // (an operation-specific directory under an existing parent) in one trip.
    // A 405 can also mean the path is a regular file, so verify its type.
    async fn ensure_write_collection(&self, target: &Url) -> io::Result<()> {
        if target == &self.registered_root {
            return self.ensure_collection(target).await;
        }
        let mut location = target.clone();
        let mut missing = Vec::new();
        loop {
            match self.create_collection(location.clone()).await? {
                StatusCode::CREATED => break,
                status @ (StatusCode::METHOD_NOT_ALLOWED
                | StatusCode::FORBIDDEN
                | StatusCode::UNAUTHORIZED) => {
                    // Servers can allow writes in an existing collection
                    // while denying permission to create it in its parent.
                    if let Err(error) = self.verify_collection(&location).await {
                        return Err(if status == StatusCode::METHOD_NOT_ALLOWED {
                            error
                        } else {
                            status_error("collection creation", status)
                        });
                    }
                    if missing.is_empty() {
                        return Ok(());
                    }
                    break;
                }
                StatusCode::CONFLICT | StatusCode::NOT_FOUND => {
                    missing.push(location.clone());
                    location
                        .path_segments_mut()
                        .expect("HTTP URL is hierarchical")
                        .pop_if_empty()
                        .pop()
                        .push("");
                    if location == self.registered_root || location.path() == "/" {
                        self.ensure_collection(&location).await?;
                        break;
                    }
                }
                status => return Err(status_error("collection creation", status)),
            }
        }
        self.create_missing_collections(missing, target).await
    }

    fn stage_bytes(
        &self,
        stage: &Url,
        bytes: &[u8],
    ) -> impl Future<Output = io::Result<()>> + use<> {
        let length = bytes.len() as u64;
        let checksum = sha256(bytes);
        let put = self.put_stage_request(stage, Body::from(bytes.to_vec()), length);
        let get = self.request(Method::GET, stage.clone());
        async move { stage_body(put, get, length, &checksum).await }
    }

    async fn verify_bytes(&self, url: &Url, bytes: &[u8]) -> io::Result<()> {
        if !object_matches(
            self.request(Method::GET, url.clone()),
            bytes.len() as u64,
            &sha256(bytes),
        )
        .await?
        {
            return Err(invalid_staging());
        }
        Ok(())
    }

    fn put_stage_request(&self, stage: &Url, body: Body, length: u64) -> RequestBuilder {
        self.request(Method::PUT, stage.clone())
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, length)
            .body(body)
    }

    async fn publish_stage(
        &self,
        stage: &Url,
        destination: &Url,
        parent: &Url,
        length: u64,
        checksum: &str,
    ) -> io::Result<Publication> {
        let mut checked_parent = false;
        for attempt in 0..5 {
            match send(self.move_request(stage, destination)).await {
                Ok(response) => match response.status() {
                    StatusCode::CREATED => return Ok(Publication::Moved),
                    StatusCode::CONFLICT | StatusCode::NOT_FOUND
                        if !checked_parent && attempt < 4 =>
                    {
                        self.ensure_collection(parent).await?;
                        checked_parent = true;
                    }
                    status @ (StatusCode::PRECONDITION_FAILED | StatusCode::LOCKED) => {
                        if self.object_exists(destination).await? {
                            return Ok(Publication::AlreadyExists);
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
                                object_matches(
                                    self.request(Method::GET, destination.clone()),
                                    length,
                                    checksum
                                )
                                .await,
                                Ok(true)
                            )
                        {
                            return Ok(Publication::Reconciled);
                        }
                        return Err(status_error("publication MOVE", status));
                    }
                },
                Err(error) => {
                    if matches!(
                        object_matches(
                            self.request(Method::GET, destination.clone()),
                            length,
                            checksum
                        )
                        .await,
                        Ok(true)
                    ) {
                        return Ok(Publication::Reconciled);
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

async fn send_stage(request: RequestBuilder) -> io::Result<()> {
    match send(request).await?.status() {
        StatusCode::CREATED | StatusCode::NO_CONTENT | StatusCode::OK => Ok(()),
        status => Err(status_error("staging upload", status)),
    }
}

async fn stage_body(
    put: RequestBuilder,
    get: RequestBuilder,
    length: u64,
    checksum: &str,
) -> io::Result<()> {
    send_stage(put).await?;
    if !object_matches(get, length, checksum).await? {
        return Err(invalid_staging());
    }
    Ok(())
}

async fn object_matches(
    request: RequestBuilder,
    expected_len: u64,
    expected: &str,
) -> io::Result<bool> {
    let mut response = send(request).await?;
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
