mod pack;
mod publication;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use percent_encoding::percent_decode_str;
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url, header, redirect};
use roxmltree::{Document, Node};
use tokio::sync::OnceCell;

use super::http::read_prefix;
use super::{
    CreateOutcome, PackCache, Storage, StorageBackend, StorageRegistrationError, StorageSettings,
    ValidatedStorage,
};

const DAV: &str = "DAV:";
const PROPFIND_BODY: &str =
    r#"<D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/></D:prop></D:propfind>"#;
const MAX_PROPFIND_BYTES: usize = 64 * 1024;

/// Connection settings for a WebDAV collection.
#[derive(Clone)]
pub struct WebDavSettings {
    root: Url,
    username: String,
    password: String,
}

impl ValidatedStorage {
    /// Checks read access to an existing collection without modifying it.
    pub async fn webdav(settings: WebDavSettings) -> Result<Self, StorageRegistrationError> {
        Self::webdav_collection(settings, false).await
    }

    /// Creates any missing collections and verifies read access to the destination.
    pub async fn prepare_webdav(
        settings: WebDavSettings,
    ) -> Result<Self, StorageRegistrationError> {
        Self::webdav_collection(settings, true).await
    }

    async fn webdav_collection(
        settings: WebDavSettings,
        create_missing: bool,
    ) -> Result<Self, StorageRegistrationError> {
        let server =
            WebDavStorage::new(settings).map_err(StorageRegistrationError::WebDavAccess)?;
        if create_missing {
            server.ensure_collection(&server.settings.root).await
        } else {
            server.verify_collection(&server.settings.root).await
        }
        .map_err(StorageRegistrationError::WebDavAccess)?;
        Ok(Self(StorageSettings::WebDav(server.settings)))
    }
}

impl WebDavSettings {
    /// Checks the settings' syntax without contacting the server.
    pub fn new(
        url: &str,
        username: &str,
        password: &str,
    ) -> Result<Self, StorageRegistrationError> {
        let root = collection_url(url)?;
        Self::validate_username(username)?;
        Self::validate_password(password)?;
        Ok(Self {
            root,
            username: username.to_owned(),
            password: password.to_owned(),
        })
    }

    /// Validates a URL supplied for a WebDAV collection.
    pub fn validate_url(url: &str) -> Result<(), StorageRegistrationError> {
        collection_url(url).map(|_| ())
    }

    /// Validates a username for HTTP Basic authentication.
    pub fn validate_username(username: &str) -> Result<(), StorageRegistrationError> {
        if username.is_empty() || username.contains(':') || username.contains(char::is_control) {
            return Err(StorageRegistrationError::InvalidWebDav(
                "expected a nonempty WebDAV username without colons or control characters",
            ));
        }
        Ok(())
    }

    /// Validates a password for HTTP Basic authentication.
    pub fn validate_password(password: &str) -> Result<(), StorageRegistrationError> {
        if password.is_empty() || password.contains(char::is_control) {
            return Err(StorageRegistrationError::InvalidWebDav(
                "expected a nonempty WebDAV password without control characters",
            ));
        }
        Ok(())
    }

    /// Returns the normalized collection URL, which excludes credentials.
    pub fn url(&self) -> &str {
        self.root.as_str()
    }

    /// Returns the username and password for use by a host's credential store.
    pub fn credentials(&self) -> (&str, &str) {
        (&self.username, &self.password)
    }

    pub(super) fn repository_storage(
        &self,
        child: &str,
    ) -> Result<Storage, StorageRegistrationError> {
        if child.contains('\\') || child.contains(char::is_control) || child == publication::STAGING
        {
            return Err(StorageRegistrationError::InvalidRepositoryName);
        }
        let mut settings = self.clone();
        settings
            .root
            .path_segments_mut()
            .expect("HTTP URL is hierarchical")
            .pop_if_empty()
            .push(child)
            .push("");
        let mut server =
            WebDavStorage::new(settings).map_err(StorageRegistrationError::WebDavAccess)?;
        server.registered_root = self.root.clone();
        Ok(Storage::new(server))
    }
}

impl WebDavStorage {
    async fn ensure_collection(&self, root: &Url) -> io::Result<()> {
        let mut location = root.clone();
        let mut missing = Vec::new();
        loop {
            match self.verify_collection(&location).await {
                Ok(()) => break,
                Err(error) if error.kind() == io::ErrorKind::NotFound && location.path() != "/" => {
                    missing.push(location.clone());
                    location
                        .path_segments_mut()
                        .expect("HTTP URL is hierarchical")
                        .pop_if_empty()
                        .pop()
                        .push("");
                }
                Err(error) => return Err(error),
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        self.create_missing_collections(missing, root).await
    }

    async fn create_missing_collections(&self, missing: Vec<Url>, root: &Url) -> io::Result<()> {
        for location in missing.into_iter().rev() {
            match self.create_collection(location.clone()).await? {
                StatusCode::CREATED => {}
                // A concurrent request can create the collection after the probe.
                StatusCode::METHOD_NOT_ALLOWED => self.verify_collection(&location).await?,
                status => return Err(status_error("collection creation", status)),
            }
        }
        self.verify_collection(root).await
    }

    async fn verify_collection(&self, location: &Url) -> io::Result<()> {
        let method = Method::from_bytes(b"PROPFIND").expect("valid WebDAV method");
        let response = send(
            self.request(method, location.clone())
                .header("Depth", "0")
                .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
                .body(PROPFIND_BODY),
        )
        .await?;
        if response.status() != StatusCode::MULTI_STATUS {
            return Err(status_error("collection verification", response.status()));
        }

        let body = read_prefix(response, MAX_PROPFIND_BYTES + 1, request_error).await?;
        if body.len() > MAX_PROPFIND_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "WebDAV collection response exceeded the size limit",
            ));
        }
        let xml = std::str::from_utf8(&body)
            .ok()
            .and_then(|text| Document::parse(text).ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid WebDAV collection response",
                )
            })?;
        let root = xml.root_element();
        let mut found_file = false;
        let mut resource_status = None;
        if root.has_tag_name((DAV, "multistatus")) {
            let responses = root
                .children()
                .filter(|node| node.has_tag_name((DAV, "response")))
                .filter(|node| {
                    child_text(*node, "href")
                        .is_some_and(|href| is_collection_href(location, href.trim()))
                });
            for response in responses {
                for resource in response
                    .children()
                    .filter(|node| node.has_tag_name((DAV, "propstat")))
                    .filter_map(successful_resource_type)
                {
                    if child(resource, "collection").is_some() {
                        return Ok(());
                    }
                    found_file = true;
                }
                if let Some(status) = dav_status(response).filter(|status| !status.is_success()) {
                    resource_status = Some(status);
                }
            }
        }
        if found_file {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "the WebDAV destination is not a collection",
            ));
        }
        if let Some(status) = resource_status {
            return Err(status_error("collection verification", status));
        }

        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "WebDAV response did not confirm read access to the configured collection",
        ))
    }

    async fn create_collection(&self, location: Url) -> io::Result<StatusCode> {
        let method = Method::from_bytes(b"MKCOL").expect("valid WebDAV method");
        let response = send(self.request(method, location)).await?;
        Ok(response.status())
    }
}

fn collection_url(value: &str) -> Result<Url, StorageRegistrationError> {
    let mut url = absolute_http_url(value.trim()).ok_or(StorageRegistrationError::InvalidWebDav(
        "expected an absolute HTTP(S) WebDAV collection URL without credentials, a query or a fragment",
    ))?;
    if !url.path().ends_with('/') {
        url.path_segments_mut()
            .expect("HTTP URL is hierarchical")
            .push("");
    }
    Ok(url)
}

fn absolute_http_url(value: &str) -> Option<Url> {
    let (_, authority_and_path) = value.split_once("://")?;
    let authority = authority_and_path.split(['/', '?', '#']).next()?;
    if authority.is_empty()
        || authority.contains('@')
        || value.contains('\\')
        || value.contains(char::is_control)
    {
        return None;
    }
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https") && safe_http_url(&url)).then_some(url)
}

fn safe_http_url(url: &Url) -> bool {
    url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

fn is_collection_href(root: &Url, href: &str) -> bool {
    if href.contains('\\') || href.contains(char::is_control) {
        return false;
    }
    let candidate = if href.starts_with('/') && !href.starts_with("//") {
        root.join(href).ok()
    } else {
        absolute_http_url(href)
    };
    let Some(candidate) = candidate else {
        return false;
    };
    if !safe_http_url(&candidate) || candidate.origin() != root.origin() {
        return false;
    }
    // An encoded slash stays in its path segment during comparison.
    path_segments(candidate.path()).eq(path_segments(root.path()))
}

fn path_segments(path: &str) -> impl Iterator<Item = Cow<'_, [u8]>> {
    path.strip_suffix('/')
        .unwrap_or(path)
        .split('/')
        .map(|segment| percent_decode_str(segment).into())
}

fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children()
        .find(|child| child.has_tag_name((DAV, name)))
}

fn child_text(node: Node<'_, '_>, name: &str) -> Option<String> {
    let node = child(node, name)?;
    if node.children().any(|child| child.is_element()) {
        return None;
    }
    Some(
        node.children()
            .filter(|child| child.is_text())
            .filter_map(|child| child.text())
            .collect(),
    )
}

fn successful_resource_type<'a, 'input>(propstat: Node<'a, 'input>) -> Option<Node<'a, 'input>> {
    if !dav_status(propstat).is_some_and(|status| status.is_success()) {
        return None;
    }
    child(propstat, "prop").and_then(|prop| child(prop, "resourcetype"))
}

fn dav_status(node: Node<'_, '_>) -> Option<StatusCode> {
    let status = child_text(node, "status")?;
    let mut fields = status.split_ascii_whitespace();
    if !fields.next()?.starts_with("HTTP/") {
        return None;
    }
    StatusCode::from_bytes(fields.next()?.as_bytes()).ok()
}

struct WebDavStorage {
    settings: WebDavSettings,
    client: Client,
    registered_root: Url,
    verified_publication: AtomicBool,
    write_collections: Mutex<BTreeMap<Url, Arc<OnceCell<()>>>>,
}

impl WebDavStorage {
    fn new(settings: WebDavSettings) -> io::Result<Self> {
        let client = Client::builder()
            .redirect(redirect::Policy::none())
            .referer(false)
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| io::Error::other("could not initialize the WebDAV client"))?;
        Ok(Self {
            registered_root: settings.root.clone(),
            settings,
            client,
            verified_publication: AtomicBool::new(false),
            write_collections: Mutex::new(BTreeMap::new()),
        })
    }

    fn object_url(&self, key: &str) -> Url {
        let mut url = self.settings.root.clone();
        url.path_segments_mut()
            .expect("HTTP URL is hierarchical")
            .pop_if_empty()
            .extend(key.split('/'));
        url
    }

    fn request(&self, method: Method, url: Url) -> RequestBuilder {
        self.client
            .request(method, url)
            .basic_auth(&self.settings.username, Some(&self.settings.password))
    }
}

#[async_trait]
impl StorageBackend for WebDavStorage {
    fn location(&self) -> &str {
        self.settings.url()
    }

    async fn list_keys(&self, prefix: &str) -> io::Result<Vec<String>> {
        const MAX_LIST_BYTES: usize = 16 * 1024 * 1024;
        let collection = self.object_url(prefix);
        let method = Method::from_bytes(b"PROPFIND").expect("valid WebDAV method");
        let response = send(
            self.request(method, collection.clone())
                .header("Depth", "1")
                .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
                .body(PROPFIND_BODY),
        )
        .await?;
        match response.status() {
            StatusCode::NOT_FOUND => return Ok(Vec::new()),
            StatusCode::MULTI_STATUS => {}
            status => return Err(status_error("object listing", status)),
        }
        let body = read_prefix(response, MAX_LIST_BYTES + 1, request_error).await?;
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid WebDAV object list");
        let xml = (body.len() <= MAX_LIST_BYTES)
            .then(|| std::str::from_utf8(&body).ok())
            .flatten()
            .and_then(|text| Document::parse(text).ok())
            .ok_or_else(invalid)?;
        let root = xml.root_element();
        if !root.has_tag_name((DAV, "multistatus")) {
            return Err(invalid());
        }
        let mut keys = Vec::new();
        for entry in root
            .children()
            .filter(|entry| entry.has_tag_name((DAV, "response")))
        {
            let href = child_text(entry, "href").ok_or_else(invalid)?;
            let url = collection.join(href.trim()).map_err(|_| invalid())?;
            if url.origin() != collection.origin()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(invalid());
            }
            let name = url
                .path()
                .strip_prefix(collection.path())
                .ok_or_else(invalid)?;
            let name = percent_decode_str(name)
                .decode_utf8()
                .map_err(|_| invalid())?;
            if !name.is_empty()
                && !name.contains('/')
                && !name.contains('\\')
                && !matches!(name.as_ref(), "." | "..")
            {
                keys.push(format!("{prefix}{name}"));
            }
        }
        Ok(keys)
    }

    async fn remove_object(&self, key: &str) -> io::Result<()> {
        let response = send(self.request(Method::DELETE, self.object_url(key))).await?;
        match response.status() {
            StatusCode::NOT_FOUND => Ok(()),
            status if status.is_success() => Ok(()),
            status => Err(status_error("object removal", status)),
        }
    }

    async fn read_prefix(&self, key: &str, limit: usize) -> io::Result<Option<Vec<u8>>> {
        let response = send(self.request(Method::GET, self.object_url(key))).await?;
        match response.status() {
            StatusCode::NOT_FOUND => return Ok(None),
            StatusCode::OK => {}
            status => return Err(status_error("metadata read", status)),
        }

        Ok(Some(read_prefix(response, limit, request_error).await?))
    }

    async fn read_pack_range(
        &self,
        key: &str,
        checksum: &[u8; 32],
        offset: u64,
        length: usize,
        cache: &mut PackCache,
    ) -> io::Result<Vec<u8>> {
        self.read_cached_pack_range(key, checksum, offset, length, cache)
            .await
    }

    fn supports_snapshot_publication(&self) -> bool {
        true
    }

    async fn verify_snapshot_publication(&self) -> io::Result<()> {
        self.verify_publication().await
    }

    async fn create_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<CreateOutcome> {
        self.publish_bytes(key, bytes).await
    }

    async fn create_pack_if_absent(
        &self,
        key: &str,
        body: Vec<bytes::Bytes>,
        length: u64,
        checksum: &str,
    ) -> io::Result<CreateOutcome> {
        self.publish_pack(key, body, length, checksum).await
    }

    async fn verify_pack_body(
        &self,
        key: &str,
        length: u64,
        checksum: &str,
    ) -> io::Result<Option<bool>> {
        self.verify_pack_object(key, length, checksum)
            .await
            .map(Some)
    }
}

async fn send(request: reqwest::RequestBuilder) -> io::Result<Response> {
    request.send().await.map_err(request_error)
}

fn request_error(error: reqwest::Error) -> io::Error {
    if error.is_timeout() {
        io::Error::new(io::ErrorKind::TimedOut, "WebDAV request timed out")
    } else {
        io::Error::other("could not communicate with the WebDAV server")
    }
}

fn status_error(operation: &str, status: StatusCode) -> io::Error {
    let kind = match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => io::ErrorKind::PermissionDenied,
        StatusCode::NOT_FOUND => io::ErrorKind::NotFound,
        _ => io::ErrorKind::Other,
    };
    let message = if status.is_redirection() {
        format!(
            "WebDAV {operation} returned HTTP {}; use the final collection URL",
            status.as_u16()
        )
    } else {
        format!("WebDAV {operation} returned HTTP {}", status.as_u16())
    };
    io::Error::new(kind, message)
}
