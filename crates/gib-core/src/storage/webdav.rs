use std::borrow::Cow;
use std::io;
use std::time::Duration;

use async_trait::async_trait;
use percent_encoding::percent_decode_str;
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url, header, redirect};
use roxmltree::{Document, Node};
use toml_edit::{Item, Table, TableLike, value};

use super::{CreateOutcome, Storage, StorageBackend, StorageRegistrationError, StorageSettings};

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

impl StorageSettings {
    /// Verifies read access to the collection without modifying it.
    pub async fn webdav(settings: WebDavSettings) -> Result<Self, StorageRegistrationError> {
        settings
            .validate_access()
            .await
            .map_err(StorageRegistrationError::WebDavAccess)?;
        Ok(Self::WebDav(settings))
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

    pub(super) fn from_table(table: &dyn TableLike) -> Result<Self, StorageRegistrationError> {
        let field = |name| {
            table
                .get(name)
                .and_then(Item::as_str)
                .ok_or(StorageRegistrationError::InvalidConfig(
                    "WebDAV storage needs a URL, username and password",
                ))
        };
        Self::new(field("url")?, field("username")?, field("password")?)
    }

    pub(super) fn into_table(self, table: &mut Table) {
        table["type"] = value("webdav");
        table["url"] = value(self.root.as_str());
        table["username"] = value(self.username);
        table["password"] = value(self.password);
    }

    pub(super) fn repository_storage(
        &self,
        child: &str,
    ) -> Result<Storage, StorageRegistrationError> {
        if child.contains('\\') || child.contains(char::is_control) {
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
        Ok(Storage::new(
            WebDavStorage::new(settings).map_err(StorageRegistrationError::WebDavAccess)?,
        ))
    }

    async fn validate_access(&self) -> io::Result<()> {
        let server = WebDavStorage::new(self.clone())?;
        let method = Method::from_bytes(b"PROPFIND").expect("valid WebDAV method");
        let mut response = send(
            server
                .request(method, self.root.clone())
                .header("Depth", "0")
                .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
                .body(PROPFIND_BODY),
        )
        .await?;
        if response.status() != StatusCode::MULTI_STATUS {
            return Err(status_error("collection verification", response.status()));
        }

        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(request_error)? {
            if chunk.len() > MAX_PROPFIND_BYTES - body.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "WebDAV collection response exceeded the size limit",
                ));
            }
            body.extend_from_slice(&chunk);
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
        if root.has_tag_name((DAV, "multistatus"))
            && root
                .children()
                .filter(|node| node.has_tag_name((DAV, "response")))
                .any(|node| self.confirms_collection(node))
        {
            return Ok(());
        }

        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "WebDAV response did not confirm read access to the configured collection",
        ))
    }

    fn confirms_collection(&self, response: Node<'_, '_>) -> bool {
        child_text(response, "href").is_some_and(|href| is_collection_href(&self.root, href.trim()))
            && response
                .children()
                .filter(|node| node.has_tag_name((DAV, "propstat")))
                .any(is_collection_property)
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

fn is_collection_property(propstat: Node<'_, '_>) -> bool {
    let successful = child_text(propstat, "status").is_some_and(|status| {
        let mut fields = status.split_ascii_whitespace();
        fields
            .next()
            .is_some_and(|version| version.starts_with("HTTP/"))
            && fields
                .next()
                .and_then(|code| StatusCode::from_bytes(code.as_bytes()).ok())
                .is_some_and(|code| code.is_success())
    });
    successful
        && child(propstat, "prop")
            .and_then(|prop| child(prop, "resourcetype"))
            .and_then(|resource| child(resource, "collection"))
            .is_some()
}

struct WebDavStorage {
    settings: WebDavSettings,
    client: Client,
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
        Ok(Self { settings, client })
    }

    fn object_url(&self, key: &str) -> Url {
        let mut url = self.settings.root.clone();
        url.path_segments_mut()
            .expect("HTTP URL is hierarchical")
            .pop_if_empty()
            .push(key);
        url
    }

    fn request(&self, method: Method, url: Url) -> RequestBuilder {
        self.client
            .request(method, url)
            .basic_auth(&self.settings.username, Some(&self.settings.password))
    }

    async fn put_if_absent(&self, url: Url, bytes: &[u8]) -> io::Result<StatusCode> {
        let response = send(
            self.request(Method::PUT, url)
                .header(header::IF_NONE_MATCH, "*")
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(bytes.to_vec()),
        )
        .await?;
        Ok(response.status())
    }
}

#[async_trait]
impl StorageBackend for WebDavStorage {
    fn location(&self) -> &str {
        self.settings.url()
    }

    async fn read_prefix(&self, key: &str, limit: usize) -> io::Result<Option<Vec<u8>>> {
        let mut response = send(self.request(Method::GET, self.object_url(key))).await?;
        match response.status() {
            StatusCode::NOT_FOUND => return Ok(None),
            StatusCode::OK => {}
            status => return Err(status_error("metadata read", status)),
        }

        let mut prefix = Vec::new();
        while prefix.len() < limit {
            let Some(chunk) = response.chunk().await.map_err(request_error)? else {
                break;
            };
            prefix.extend_from_slice(&chunk[..chunk.len().min(limit - prefix.len())]);
        }
        Ok(Some(prefix))
    }

    async fn create_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<CreateOutcome> {
        let url = self.object_url(key);
        let mut status = self.put_if_absent(url.clone(), bytes).await?;
        if status == StatusCode::CONFLICT {
            // A PUT with a missing parent returns 409. Concurrent initializers
            // can both discover this before one of them creates the collection.
            let mkcol = Method::from_bytes(b"MKCOL").expect("valid WebDAV method");
            let response = send(self.request(mkcol, self.settings.root.clone())).await?;
            match response.status() {
                StatusCode::CREATED | StatusCode::METHOD_NOT_ALLOWED => {}
                status => return Err(status_error("collection creation", status)),
            }
            status = self.put_if_absent(url, bytes).await?;
        }

        match status {
            StatusCode::CREATED | StatusCode::OK | StatusCode::NO_CONTENT => {
                Ok(CreateOutcome::Created)
            }
            StatusCode::PRECONDITION_FAILED => Ok(CreateOutcome::AlreadyExists),
            status => Err(status_error("metadata creation", status)),
        }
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
