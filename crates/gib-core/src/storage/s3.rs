use std::io;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    PayloadChecksumKind, PercentEncodingMode, SignableBody, SignableRequest, SigningSettings,
    UriPathNormalizationMode, sign,
};
use aws_sigv4::sign::v4;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, percent_encode};
use reqwest::header::{AUTHORIZATION, CONTENT_RANGE, HeaderMap, HeaderValue, IF_NONE_MATCH, RANGE};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use super::http::read_prefix;
use super::{
    CreateOutcome, Storage, StorageBackend, StorageRegistrationError, StorageSettings,
    ValidatedStorage,
};

const LIST_QUERY: &str = "encoding-type=url&list-type=2&max-keys=1";
const LIST_BODY_LIMIT: usize = 64 * 1024;
const S3_XML: &str = "http://s3.amazonaws.com/doc/2006-03-01/";
const AWS_ENCODE: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Settings for a general-purpose S3 bucket or S3-compatible endpoint.
pub struct S3Settings {
    region: String,
    bucket: String,
    access_key: String,
    secret_key: String,
    endpoint: Option<Url>,
}

impl S3Settings {
    /// Checks the supplied settings without contacting the destination.
    pub fn new(
        region: &str,
        bucket: &str,
        access_key: &str,
        secret_key: &str,
        endpoint: Option<&str>,
    ) -> Result<Self, StorageRegistrationError> {
        Self::validate_region(region)?;
        Self::validate_bucket(bucket)?;
        Self::validate_access_key(access_key)?;
        Self::validate_secret_key(secret_key)?;
        Ok(Self {
            region: region.to_owned(),
            bucket: bucket.to_owned(),
            access_key: access_key.to_owned(),
            secret_key: secret_key.to_owned(),
            endpoint: endpoint.map(Self::parse_endpoint).transpose()?,
        })
    }

    /// Returns the configured signing region.
    pub fn region(&self) -> &str {
        &self.region
    }

    /// Returns the bucket name.
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// Returns the custom endpoint, if supplied.
    pub fn endpoint(&self) -> Option<&str> {
        self.endpoint.as_ref().map(Url::as_str)
    }

    /// Checks that the region can be used for addressing and signing.
    pub fn validate_region(region: &str) -> Result<(), StorageRegistrationError> {
        if region.len() <= 63
            && region
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && region
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
            && region
                .bytes()
                .all(|byte| dns_character(byte) || byte == b'-')
        {
            Ok(())
        } else {
            Err(invalid(
                "expected an S3 region made of lowercase letters, digits and hyphens",
            ))
        }
    }

    /// Checks the syntax of a general-purpose bucket name.
    pub fn validate_bucket(bucket: &str) -> Result<(), StorageRegistrationError> {
        if (3..=63).contains(&bucket.len())
            && bucket.split('.').all(|label| {
                label
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                    && label
                        .as_bytes()
                        .last()
                        .is_some_and(u8::is_ascii_alphanumeric)
                    && label
                        .bytes()
                        .all(|byte| dns_character(byte) || byte == b'-')
            })
            && bucket.parse::<std::net::Ipv4Addr>().is_err()
        {
            Ok(())
        } else {
            Err(invalid(
                "expected an S3 bucket name with 3 to 63 lowercase letters, digits, dots or hyphens",
            ))
        }
    }

    /// Checks that the access key can be included in a SigV4 credential scope.
    pub fn validate_access_key(key: &str) -> Result<(), StorageRegistrationError> {
        if !key.is_empty()
            && key
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b',' | b'/'))
        {
            Ok(())
        } else {
            Err(invalid(
                "expected a nonempty S3 access key without spaces, commas or slashes",
            ))
        }
    }

    /// Checks that a secret key has been supplied.
    pub fn validate_secret_key(key: &str) -> Result<(), StorageRegistrationError> {
        if !key.trim().is_empty() && !key.chars().any(char::is_control) {
            Ok(())
        } else {
            Err(invalid(
                "expected a nonempty S3 secret key without control characters",
            ))
        }
    }

    /// Checks that the endpoint can be used as a safe destination address.
    pub fn validate_endpoint(endpoint: &str) -> Result<(), StorageRegistrationError> {
        Self::parse_endpoint(endpoint).map(|_| ())
    }

    fn parse_endpoint(endpoint: &str) -> Result<Url, StorageRegistrationError> {
        let error = || {
            invalid("expected an HTTP or HTTPS S3 endpoint without credentials, query or fragment")
        };
        if endpoint.chars().any(char::is_control) {
            return Err(error());
        }
        let url = Url::parse(endpoint).map_err(|_| error())?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(error());
        }
        Ok(url)
    }

    /// Returns the access key and secret key for use by a host's credential store.
    pub fn credentials(&self) -> (&str, &str) {
        (&self.access_key, &self.secret_key)
    }

    fn bucket_url(&self) -> Url {
        if let Some(mut endpoint) = self.endpoint.clone() {
            let base = endpoint.path().trim_end_matches('/');
            let base = base
                .split('/')
                .map(|segment| {
                    percent_encode(&percent_decode_str(segment).collect::<Vec<_>>(), AWS_ENCODE)
                        .to_string()
                })
                .collect::<Vec<_>>()
                .join("/");
            endpoint.set_path(&format!("{base}/{}", self.bucket));
            return endpoint;
        }
        let domain = match self.region.as_str() {
            region if region.starts_with("cn-") => "amazonaws.com.cn",
            region if region.starts_with("eusc-") => "amazonaws.eu",
            _ => "amazonaws.com",
        };
        let base = format!("s3.{}.{domain}", self.region);
        // A virtual-hosted bucket with dots would not match the TLS wildcard.
        let url = if self.bucket.contains('.') {
            format!("https://{base}/{}", self.bucket)
        } else {
            format!("https://{}.{base}/", self.bucket)
        };
        Url::parse(&url).expect("region and bucket syntax already checked")
    }
}

impl ValidatedStorage {
    /// Validates signed read access to the bucket without writing any objects.
    /// Runs on the caller's Tokio runtime.
    pub async fn s3(settings: S3Settings) -> Result<Self, StorageRegistrationError> {
        S3Client::new(&settings)
            .map_err(StorageRegistrationError::S3Access)?
            .validate(&settings.bucket)
            .await
            .map_err(StorageRegistrationError::S3Access)?;
        Ok(Self(StorageSettings::S3(settings)))
    }
}

fn invalid(message: &'static str) -> StorageRegistrationError {
    StorageRegistrationError::InvalidS3Settings(message)
}

fn dns_character(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

struct S3Client {
    http: Client,
    credentials: Credentials,
    region: String,
    bucket_url: Url,
}

impl S3Client {
    fn new(settings: &S3Settings) -> io::Result<Self> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .build()
            .map_err(transport_error)?;
        Ok(Self {
            http,
            credentials: Credentials::new(
                &settings.access_key,
                &settings.secret_key,
                None,
                None,
                "Gib",
            ),
            region: settings.region.clone(),
            bucket_url: settings.bucket_url(),
        })
    }

    async fn validate(&self, bucket: &str) -> io::Result<()> {
        let mut url = self.bucket_url.clone();
        url.set_query(Some(LIST_QUERY));
        let response = self.send(Method::GET, url, &[], &[]).await?;
        if response.status() != StatusCode::OK {
            return Err(status_error(response.status()));
        }

        let body = read_prefix(response, LIST_BODY_LIMIT + 1, transport_error).await?;
        let xml = (body.len() <= LIST_BODY_LIMIT)
            .then(|| std::str::from_utf8(&body).ok())
            .flatten()
            .and_then(|text| roxmltree::Document::parse(text).ok())
            .ok_or_else(invalid_bucket_response)?;
        let root = xml.root_element();
        if root.tag_name().name() != "ListBucketResult"
            || !matches!(root.tag_name().namespace(), None | Some(S3_XML))
            || !root.children().any(|node| {
                node.tag_name().name() == "Name"
                    && node.tag_name().namespace() == root.tag_name().namespace()
                    && node.text() == Some(bucket)
            })
        {
            return Err(invalid_bucket_response());
        }
        Ok(())
    }

    async fn send(
        &self,
        method: Method,
        url: Url,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> io::Result<Response> {
        let mut request = self.signed_request(method, url, headers, SignableBody::Bytes(body))?;
        if !body.is_empty() {
            request = request.body(body.to_vec());
        }
        request.send().await.map_err(transport_error)
    }

    fn signed_request(
        &self,
        method: Method,
        url: Url,
        headers: &[(&str, &str)],
        body: SignableBody<'_>,
    ) -> io::Result<RequestBuilder> {
        let identity = self.credentials.clone().into();
        let mut settings = SigningSettings::default();
        settings.percent_encoding_mode = PercentEncodingMode::Single;
        settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
        settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
        let parameters = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.region)
            .name("s3")
            .time(SystemTime::now())
            .settings(settings)
            .build()
            .map_err(|_| signing_error())?
            .into();
        let signable =
            SignableRequest::new(method.as_str(), url.as_str(), headers.iter().copied(), body)
                .map_err(|_| signing_error())?;
        let (signed, _) = sign(signable, &parameters)
            .map_err(|_| signing_error())?
            .into_parts();
        let mut request = self.http.request(method, url);
        for (name, value) in headers.iter().copied().chain(signed.headers()) {
            let mut value = HeaderValue::from_str(value).map_err(|_| signing_error())?;
            if name == AUTHORIZATION.as_str() {
                value.set_sensitive(true);
            }
            request = request.header(name, value);
        }
        Ok(request)
    }

    fn object_url(&self, encoded_key: &str) -> Url {
        let mut url = self.bucket_url.clone();
        let root = url.path().trim_end_matches('/');
        url.set_path(&format!("{root}/{encoded_key}"));
        url
    }

    async fn verify_probe(&self, url: &Url) -> io::Result<()> {
        let first_bytes = b"gib probe first";
        let second_bytes = b"gib probe second";
        let (first, second) = tokio::join!(
            self.put_if_absent(url, first_bytes),
            self.put_if_absent(url, second_bytes),
        );
        let invalid = || {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "S3 endpoint did not preserve the winning conditional write",
            )
        };
        let winner = match (first?, second?) {
            (CreateOutcome::Created, CreateOutcome::AlreadyExists) => first_bytes.as_slice(),
            (CreateOutcome::AlreadyExists, CreateOutcome::Created) => second_bytes.as_slice(),
            _ => return Err(invalid()),
        };
        if self.put_if_absent(url, b"gib probe stale").await? != CreateOutcome::AlreadyExists
            || self
                .read_object_prefix(url.clone(), winner.len() + 1)
                .await?
                .as_deref()
                != Some(winner)
        {
            return Err(invalid());
        }

        let sample = &winner[4..winner.len() - 1];
        if self.read_object_range(url.clone(), 4, sample.len()).await? != sample {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "S3 did not return the verified probe bytes for the requested range",
            ));
        }
        Ok(())
    }

    async fn read_object_range(&self, url: Url, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "Invalid S3 byte range");
        let end = u64::try_from(length)
            .ok()
            .and_then(|length| length.checked_sub(1))
            .and_then(|last| offset.checked_add(last))
            .ok_or_else(invalid)?;
        let limit = length.checked_add(1).ok_or_else(invalid)?;
        let range = format!("bytes={offset}-{end}");
        let response = self
            .send(Method::GET, url, &[(RANGE.as_str(), &range)], &[])
            .await?;
        match response.status() {
            StatusCode::PARTIAL_CONTENT => {}
            StatusCode::OK => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "S3 endpoint ignored the requested byte range",
                ));
            }
            status => return Err(status_error(status)),
        }
        if !matches_content_range(response.headers(), offset, end) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "S3 returned an invalid Content-Range for the requested bytes",
            ));
        }
        let bytes = read_prefix(response, limit, transport_error).await?;
        if bytes.len() != length {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "S3 range body length differs from the requested byte count",
            ));
        }
        Ok(bytes)
    }

    async fn read_object_prefix(&self, url: Url, limit: usize) -> io::Result<Option<Vec<u8>>> {
        let range = format!("bytes=0-{}", limit.saturating_sub(1));
        let response = self
            .send(Method::GET, url, &[(RANGE.as_str(), &range)], &[])
            .await?;
        match response.status() {
            StatusCode::OK | StatusCode::PARTIAL_CONTENT => {
                read_prefix(response, limit, transport_error)
                    .await
                    .map(Some)
            }
            StatusCode::NOT_FOUND => Ok(None),
            // A range that starts at zero is unsatisfiable on an empty object.
            StatusCode::RANGE_NOT_SATISFIABLE => Ok(Some(Vec::new())),
            status => Err(status_error(status)),
        }
    }

    async fn put_file_if_absent(
        &self,
        url: &Url,
        file: &std::fs::File,
        length: u64,
        checksum: &str,
    ) -> io::Result<CreateOutcome> {
        let content_length = length.to_string();
        let headers = [
            (IF_NONE_MATCH.as_str(), "*"),
            ("content-length", content_length.as_str()),
        ];
        for attempt in 1..=3 {
            let mut file = tokio::fs::File::from_std(file.try_clone()?);
            file.rewind().await?;
            file.set_max_buf_size(super::TRANSFER_BUFFER);
            let stream = ReaderStream::with_capacity(file.take(length), super::TRANSFER_BUFFER);
            let status = self
                .signed_request(
                    Method::PUT,
                    url.clone(),
                    &headers,
                    SignableBody::Precomputed(checksum.to_owned()),
                )?
                .body(reqwest::Body::wrap_stream(stream))
                .send()
                .await
                .map_err(transport_error)?
                .status();
            match status {
                StatusCode::OK => return Ok(CreateOutcome::Created),
                StatusCode::PRECONDITION_FAILED => return Ok(CreateOutcome::AlreadyExists),
                StatusCode::CONFLICT if attempt < 3 => {}
                status => return Err(status_error(status)),
            }
        }
        unreachable!("final conditional attempt always returns")
    }

    async fn put_if_absent(&self, url: &Url, bytes: &[u8]) -> io::Result<CreateOutcome> {
        let mut attempts = 0;
        loop {
            attempts += 1;
            let response = self
                .send(
                    Method::PUT,
                    url.clone(),
                    &[(IF_NONE_MATCH.as_str(), "*")],
                    bytes,
                )
                .await?;
            match response.status() {
                StatusCode::OK => return Ok(CreateOutcome::Created),
                StatusCode::PRECONDITION_FAILED => return Ok(CreateOutcome::AlreadyExists),
                StatusCode::CONFLICT if attempts < 3 => {}
                status => return Err(status_error(status)),
            }
        }
    }
}

pub(super) struct S3Storage {
    client: S3Client,
    child: String,
    location: String,
}

impl S3Storage {
    pub(super) fn select(
        settings: &S3Settings,
        child: &str,
    ) -> Result<Storage, StorageRegistrationError> {
        let client = S3Client::new(settings).map_err(StorageRegistrationError::S3Access)?;
        let child = percent_encode(child.as_bytes(), AWS_ENCODE).to_string();
        let location = format!("s3://{}/{child}", settings.bucket);
        Ok(Storage::new(Self {
            client,
            child,
            location,
        }))
    }

    fn object_url(&self, key: &str) -> Url {
        const OBJECT_KEY_ENCODE: &percent_encoding::AsciiSet = &AWS_ENCODE.remove(b'/');
        let key = percent_encode(key.as_bytes(), OBJECT_KEY_ENCODE);
        self.client.object_url(&format!("{}/{key}", self.child))
    }
}

#[async_trait]
impl StorageBackend for S3Storage {
    fn location(&self) -> &str {
        &self.location
    }

    fn supports_snapshot_publication(&self) -> bool {
        true
    }

    async fn verify_snapshot_publication(&self) -> io::Result<()> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let probe = uuid::Builder::from_random_bytes(random).into_uuid();
        let url = self.client.object_url(&format!(".gib-probes/{probe}"));
        let result = self.client.verify_probe(&url).await;

        // The probe contains disposable bytes. Cleanup is best effort so a
        // policy that denies object deletion can still permit backups.
        let _ = self.client.send(Method::DELETE, url, &[], &[]).await;
        result
    }

    async fn read_range(&self, key: &str, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        self.client
            .read_object_range(self.object_url(key), offset, length)
            .await
    }

    async fn list_keys(&self, prefix: &str) -> io::Result<Vec<String>> {
        let repository = format!("{}/", self.child);
        let prefix = format!("{repository}{prefix}");
        let mut keys = Vec::new();
        let mut continuation: Option<String> = None;
        loop {
            let mut url = self.client.bucket_url.clone();
            {
                let mut query = url.query_pairs_mut();
                query
                    .append_pair("encoding-type", "url")
                    .append_pair("list-type", "2")
                    .append_pair("max-keys", "100")
                    .append_pair("prefix", &prefix);
                if let Some(token) = &continuation {
                    query.append_pair("continuation-token", token);
                }
            }
            let response = self.client.send(Method::GET, url, &[], &[]).await?;
            if response.status() != StatusCode::OK {
                return Err(status_error(response.status()));
            }
            let body = read_prefix(response, LIST_BODY_LIMIT + 1, transport_error).await?;
            let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid S3 object list");
            let xml = (body.len() <= LIST_BODY_LIMIT)
                .then(|| std::str::from_utf8(&body).ok())
                .flatten()
                .and_then(|text| roxmltree::Document::parse(text).ok())
                .ok_or_else(invalid)?;
            let root = xml.root_element();
            if root.tag_name().name() != "ListBucketResult"
                || !matches!(root.tag_name().namespace(), None | Some(S3_XML))
            {
                return Err(invalid());
            }
            for item in root.children().filter(|node| node.has_tag_name("Contents")) {
                let key = item
                    .children()
                    .find(|node| node.has_tag_name("Key"))
                    .and_then(|node| node.text())
                    .ok_or_else(invalid)?;
                let key = percent_decode_str(key)
                    .decode_utf8()
                    .map_err(|_| invalid())?;
                if !key.starts_with(&prefix) {
                    return Err(invalid());
                }
                keys.push(
                    key.strip_prefix(&repository)
                        .ok_or_else(invalid)?
                        .to_owned(),
                );
            }
            let field = |name| {
                root.children()
                    .find(|node| node.has_tag_name(name))
                    .and_then(|node| node.text())
            };
            match field("IsTruncated") {
                Some("false") => return Ok(keys),
                Some("true") => {
                    let token = field("NextContinuationToken").ok_or_else(invalid)?;
                    if continuation.as_deref() == Some(token) {
                        return Err(invalid());
                    }
                    continuation = Some(String::from(token));
                }
                _ => return Err(invalid()),
            }
        }
    }

    async fn remove_object(&self, key: &str) -> io::Result<()> {
        let response = self
            .client
            .send(Method::DELETE, self.object_url(key), &[], &[])
            .await?;
        match response.status() {
            StatusCode::NO_CONTENT | StatusCode::NOT_FOUND => Ok(()),
            status if status.is_success() => Ok(()),
            status => Err(status_error(status)),
        }
    }

    async fn read_prefix(&self, key: &str, limit: usize) -> io::Result<Option<Vec<u8>>> {
        self.client
            .read_object_prefix(self.object_url(key), limit)
            .await
    }

    async fn create_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<CreateOutcome> {
        self.client
            .put_if_absent(&self.object_url(key), bytes)
            .await
    }

    async fn create_file_if_absent(
        &self,
        key: &str,
        file: &std::fs::File,
        length: u64,
        checksum: &str,
    ) -> io::Result<CreateOutcome> {
        self.client
            .put_file_if_absent(&self.object_url(key), file, length, checksum)
            .await
    }
}

fn matches_content_range(headers: &HeaderMap, first: u64, last: u64) -> bool {
    let mut values = headers.get_all(CONTENT_RANGE).iter();
    let Some(value) = values.next().and_then(|value| value.to_str().ok()) else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    let Some((unit, range)) = value.split_once(' ') else {
        return false;
    };
    let Some((bounds, complete_length)) = range.split_once('/') else {
        return false;
    };
    let Some((start, end)) = bounds.split_once('-') else {
        return false;
    };
    unit.eq_ignore_ascii_case("bytes")
        && range_number(start) == Some(first)
        && range_number(end) == Some(last)
        && (complete_length == "*"
            || range_number(complete_length).is_some_and(|length| length > last))
}

fn range_number(number: &str) -> Option<u64> {
    number
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| number.parse().ok())
        .flatten()
}

fn invalid_bucket_response() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "expected an S3 bucket listing")
}

fn signing_error() -> io::Error {
    io::Error::other("could not sign the S3 request")
}

fn transport_error(error: reqwest::Error) -> io::Error {
    if error.is_timeout() {
        io::Error::new(io::ErrorKind::TimedOut, "the S3 request timed out")
    } else {
        io::Error::other("could not complete the S3 request")
    }
}

fn status_error(status: StatusCode) -> io::Error {
    let kind = match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => io::ErrorKind::PermissionDenied,
        StatusCode::NOT_FOUND => io::ErrorKind::NotFound,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, format!("S3 returned HTTP {}", status.as_u16()))
}
