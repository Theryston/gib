use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

pub const ACCESS_KEY: &str = "fixture-access-key";
pub const SECRET_KEY: &str = "fixture-secret-key";
pub const REGION: &str = "us-east-1";
pub const BUCKET: &str = "gib-backups";
const BUCKET_PATH: &str = "/s3/gib-backups";
const LIST_QUERY: &str = "?encoding-type=url&list-type=2&max-keys=1";
const SEEDED_PATH: &str = "/s3/gib-backups/unrelated";

#[derive(Default)]
pub struct Bucket {
    pub objects: BTreeMap<String, Vec<u8>>,
    pub requests: Vec<(String, String)>,
    pub deny_read: bool,
    pub conflict_once: bool,
    pub ordinary_http: bool,
    pub write_conditions: WriteConditions,
    pub pack_fault: PackFault,
    pub deny_pack_write: bool,
    pub ignore_probe_ranges: bool,
    pub pack_ranges: Vec<(usize, usize, usize)>,
    held_generation: Option<HeldRequest>,
    held_directory: Option<HeldRequest>,
    held_pack_read: Option<HeldRequest>,
    held_pack_write: Option<HeldRequest>,
    held_pending_removal: Option<HeldRequest>,
    pub generation_fault: GenerationFault,
    pub deny_pending_removal: bool,
    late_generation: Option<(String, Vec<u8>)>,
}

#[derive(Clone, Copy, Debug, Default)]
#[allow(dead_code)]
pub enum WriteConditions {
    #[default]
    Enforced,
    Ignored,
    Rejected,
}

#[derive(Clone, Copy, Debug, Default)]
#[allow(dead_code)]
pub enum PackFault {
    #[default]
    None,
    IgnoredRange,
    MissingRange,
    WrongStart,
    WrongEnd,
    InvalidTotal,
    Truncated,
    Overlong,
    Corrupt,
    Missing,
}

#[derive(Default)]
#[allow(dead_code)]
pub enum GenerationFault {
    #[default]
    None,
    LoseAcknowledgement,
    DeliverLate,
}

pub struct S3Fixture {
    pub endpoint: String,
    pub bucket: Arc<Mutex<Bucket>>,
    address: std::net::SocketAddr,
    worker: Option<JoinHandle<()>>,
}

impl S3Fixture {
    pub fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let mut bucket = Bucket::default();
        bucket
            .objects
            .insert(SEEDED_PATH.to_owned(), b"keep me".to_vec());
        let bucket = Arc::new(Mutex::new(bucket));
        let state = Arc::clone(&bucket);
        let worker = thread::spawn(move || {
            thread::scope(|scope| {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let Some(request) = Request::read(&mut stream).unwrap() else {
                        break;
                    };
                    let state = &state;
                    scope.spawn(move || serve(stream, state, request));
                }
            });
        });
        Self {
            endpoint: format!("http://{address}/s3"),
            bucket,
            address,
            worker: Some(worker),
        }
    }

    #[allow(dead_code)]
    pub fn hold_next_generation(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, observed) = mpsc::channel();
        let (resume, held) = mpsc::channel();
        let previous = self
            .bucket
            .lock()
            .unwrap()
            .held_generation
            .replace(HeldRequest { entered, held });
        assert!(previous.is_none());
        (observed, resume)
    }
    #[allow(dead_code)]
    pub fn hold_next_directory_read(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, observed) = mpsc::channel();
        let (resume, held) = mpsc::channel();
        let previous = self
            .bucket
            .lock()
            .unwrap()
            .held_directory
            .replace(HeldRequest { entered, held });
        assert!(previous.is_none());
        (observed, resume)
    }

    #[allow(dead_code)]
    pub fn hold_next_pack_read(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, observed) = mpsc::channel();
        let (resume, held) = mpsc::channel();
        let previous = self
            .bucket
            .lock()
            .unwrap()
            .held_pack_read
            .replace(HeldRequest { entered, held });
        assert!(previous.is_none());
        (observed, resume)
    }

    #[allow(dead_code)]
    pub fn hold_next_pack_write(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, observed) = mpsc::channel();
        let (resume, held) = mpsc::channel();
        let previous = self
            .bucket
            .lock()
            .unwrap()
            .held_pack_write
            .replace(HeldRequest { entered, held });
        assert!(previous.is_none());
        (observed, resume)
    }

    #[allow(dead_code)]
    pub fn hold_next_pending_removal(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, observed) = mpsc::channel();
        let (resume, held) = mpsc::channel();
        let previous = self
            .bucket
            .lock()
            .unwrap()
            .held_pending_removal
            .replace(HeldRequest { entered, held });
        assert!(previous.is_none());
        (observed, resume)
    }

    #[allow(dead_code)]
    pub fn deliver_late_generation(&self) -> bool {
        let mut bucket = self.bucket.lock().unwrap();
        let (path, bytes) = bucket.late_generation.take().expect("deferred write");
        match bucket.objects.entry(path) {
            std::collections::btree_map::Entry::Occupied(_) => false,
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(bytes);
                true
            }
        }
    }

    pub fn stop(&mut self) {
        if let Some(worker) = self.worker.take() {
            drop(TcpStream::connect(self.address).unwrap());
            worker.join().unwrap();
        }
    }
}

impl Drop for S3Fixture {
    fn drop(&mut self) {
        self.stop();
    }
}

struct HeldRequest {
    entered: mpsc::Sender<()>,
    held: mpsc::Receiver<()>,
}

fn serve(mut stream: TcpStream, state: &Mutex<Bucket>, request: Request) {
    let reply = respond(state, request);
    if reply.status.is_empty() {
        return; // Close the connection without acknowledging the write.
    }
    let mut header = format!(
        "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reply.body.len(),
    );
    if let Some(range) = reply.content_range {
        header.push_str(&format!("Content-Range: {range}\r\n"));
    }
    header.push_str("\r\n");
    if stream.write_all(header.as_bytes()).is_ok() {
        let _ = stream.write_all(&reply.body);
    }
}

struct Request {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Request {
    fn read(stream: &mut TcpStream) -> io::Result<Option<Self>> {
        let mut input = BufReader::new(stream);
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap().to_owned();
        let target = parts.next().unwrap().to_owned();
        let mut headers = BTreeMap::new();
        loop {
            line.clear();
            input.read_line(&mut line)?;
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let mut body = vec![
            0;
            headers
                .get("content-length")
                .map_or(0, |n| n.parse().unwrap())
        ];
        input.read_exact(&mut body)?;
        Ok(Some(Self {
            method,
            target,
            headers,
            body,
        }))
    }

    fn authenticated(&self) -> bool {
        let Some(authorization) = self.headers.get("authorization") else {
            return false;
        };
        let Some(credential) = authorization.strip_prefix("AWS4-HMAC-SHA256 Credential=") else {
            return false;
        };
        let (credential, signature) = credential.split_once(", SignedHeaders=").unwrap();
        let (signed_headers, signature) = signature.split_once(", Signature=").unwrap();
        if ["range", "if-none-match"].into_iter().any(|header| {
            self.headers.contains_key(header)
                && !signed_headers.split(';').any(|name| name == header)
        }) {
            return false;
        }
        let (access_key, scope) = credential.split_once('/').unwrap();
        let date = &self.headers["x-amz-date"];
        let day = &date[..8];
        if access_key != ACCESS_KEY || scope != format!("{day}/{REGION}/s3/aws4_request") {
            return false;
        }

        let (path, query) = self.target.split_once('?').unwrap_or((&self.target, ""));
        let canonical_headers = signed_headers
            .split(';')
            .map(|key| format!("{key}:{}\n", self.headers[key]))
            .collect::<String>();
        let payload = hex(&Sha256::digest(&self.body));
        if self.headers.get("x-amz-content-sha256") != Some(&payload) {
            return false;
        }
        let canonical_request = format!(
            "{}\n{path}\n{query}\n{canonical_headers}\n{signed_headers}\n{payload}",
            self.method,
        );
        let digest = hex(&Sha256::digest(canonical_request));
        let to_sign = format!("AWS4-HMAC-SHA256\n{date}\n{scope}\n{digest}");
        let mut key = format!("AWS4{SECRET_KEY}").into_bytes();
        for component in [day, REGION, "s3", "aws4_request"] {
            key = hmac(&key, component);
        }
        let actual = hex(&hmac(&key, &to_sign));
        signature == actual
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

struct Reply {
    status: &'static str,
    body: Vec<u8>,
    content_range: Option<String>,
}

fn reply(status: &'static str, body: Vec<u8>) -> Reply {
    Reply {
        status,
        body,
        content_range: None,
    }
}

fn respond(state: &Mutex<Bucket>, request: Request) -> Reply {
    let mut bucket = state.lock().unwrap();
    bucket
        .requests
        .push((request.method.clone(), request.target.clone()));
    if !request.authenticated() || bucket.deny_read {
        return reply(
            "403 Forbidden",
            format!("{ACCESS_KEY} {SECRET_KEY}").into_bytes(),
        );
    }
    if request.method == "GET" && request.target == format!("{BUCKET_PATH}{LIST_QUERY}") {
        let body = if bucket.ordinary_http {
            "<html>Welcome</html>"
        } else {
            r#"<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>gib-backups</Name><KeyCount>0</KeyCount></ListBucketResult>"#
        };
        return reply("200 OK", body.as_bytes().to_vec());
    }
    if request.method == "GET"
        && let Some(prefix) = request.target.strip_prefix(&format!(
            "{BUCKET_PATH}?encoding-type=url&list-type=2&max-keys=100&prefix="
        ))
    {
        // The client URL-encodes slash separators. This fixture only uses
        // alphanumeric repository and object names with dashes and slashes.
        let prefix = prefix.replace("%2F", "/");
        let keys = bucket
            .objects
            .keys()
            .filter_map(|key| key.strip_prefix(&format!("{BUCKET_PATH}/")))
            .filter(|key| key.starts_with(&prefix))
            .map(|key| format!("<Contents><Key>{key}</Key></Contents>"))
            .collect::<String>();
        let response =
            format!("<ListBucketResult><IsTruncated>false</IsTruncated>{keys}</ListBucketResult>");
        return reply("200 OK", response.into_bytes());
    }
    if !request.target.starts_with(&format!("{BUCKET_PATH}/")) {
        return reply("404 Not Found", Vec::new());
    }
    if request.method == "DELETE"
        && (request.target.contains("/pending/") || request.target.contains("/pending-work/"))
        && let Some(held) = bucket.held_pending_removal.take()
    {
        drop(bucket);
        let _ = held.entered.send(());
        let _ = held.held.recv_timeout(Duration::from_secs(10));
        bucket = state.lock().unwrap();
    }
    match request.method.as_str() {
        "GET" => {
            let Some(bytes) = bucket.objects.get(&request.target) else {
                return reply("404 Not Found", Vec::new());
            };
            if bucket.ignore_probe_ranges && request.target.contains("/.gib-probes/") {
                return reply("200 OK", bytes.clone());
            }
            let range = request.headers.get("range").expect("expected ranged read");
            let (start, end) = range
                .strip_prefix("bytes=")
                .unwrap()
                .split_once('-')
                .unwrap();
            let start = start.parse::<usize>().unwrap();
            let end = end
                .parse::<usize>()
                .unwrap()
                .min(bytes.len().saturating_sub(1));
            if start >= bytes.len() || end < start {
                return reply("416 Range Not Satisfiable", Vec::new());
            }
            let total = bytes.len();
            let mut reply = Reply {
                status: "206 Partial Content",
                content_range: Some(format!("bytes {start}-{end}/{total}")),
                body: bytes[start..=end].to_vec(),
            };
            if request.target.contains("/pack-") {
                match bucket.pack_fault {
                    PackFault::None => {}
                    PackFault::IgnoredRange => return self::reply("200 OK", bytes.clone()),
                    PackFault::MissingRange => reply.content_range = None,
                    PackFault::WrongStart => {
                        reply.content_range = Some(format!("bytes {}-{end}/{total}", start - 1));
                    }
                    PackFault::WrongEnd => {
                        reply.content_range = Some(format!("bytes {start}-{}/{total}", end - 1));
                    }
                    PackFault::InvalidTotal => {
                        reply.content_range = Some(format!("bytes {start}-{end}/{end}"));
                    }
                    PackFault::Truncated => {
                        reply.body.pop();
                    }
                    PackFault::Overlong => reply.body.push(0),
                    PackFault::Corrupt => reply.body[0] ^= 1,
                    PackFault::Missing => return self::reply("404 Not Found", Vec::new()),
                }
                bucket.pack_ranges.push((start, end, total));
            }
            let held = if request.target.contains("/pack-") {
                bucket.held_pack_read.take()
            } else if request.target.contains("/tree-") {
                bucket.held_directory.take()
            } else {
                None
            };
            if let Some(held) = held {
                drop(bucket);
                let _ = held.entered.send(());
                let _ = held.held.recv_timeout(Duration::from_secs(10));
            }
            reply
        }
        "PUT" => {
            assert_eq!(
                request.headers.get("if-none-match").map(String::as_str),
                Some("*")
            );
            let generation = request
                .target
                .rsplit('/')
                .next()
                .is_some_and(|key| key.starts_with("generation-"));
            if generation && let Some(held) = bucket.held_generation.take() {
                drop(bucket);
                let _ = held.entered.send(());
                let _ = held.held.recv_timeout(Duration::from_secs(10));
                bucket = state.lock().unwrap();
            }
            if request.target.contains("/pack-")
                && let Some(held) = bucket.held_pack_write.take()
            {
                drop(bucket);
                let _ = held.entered.send(());
                let _ = held.held.recv_timeout(Duration::from_secs(10));
                bucket = state.lock().unwrap();
            }
            if bucket.deny_pack_write && request.target.contains("/pack-") {
                return reply("403 Forbidden", Vec::new());
            }
            if bucket.conflict_once {
                bucket.conflict_once = false;
                return reply("409 Conflict", Vec::new());
            }
            match bucket.write_conditions {
                WriteConditions::Enforced => {}
                WriteConditions::Ignored => {
                    bucket.objects.insert(request.target, request.body);
                    return reply("200 OK", Vec::new());
                }
                WriteConditions::Rejected => return reply("501 Not Implemented", Vec::new()),
            }
            let fault = if generation {
                std::mem::take(&mut bucket.generation_fault)
            } else {
                GenerationFault::None
            };
            if matches!(fault, GenerationFault::DeliverLate) {
                assert!(
                    bucket
                        .late_generation
                        .replace((request.target, request.body))
                        .is_none()
                );
                return reply("", Vec::new());
            }
            match bucket.objects.entry(request.target) {
                std::collections::btree_map::Entry::Occupied(_) => {
                    reply("412 Precondition Failed", Vec::new())
                }
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(request.body);
                    if matches!(fault, GenerationFault::LoseAcknowledgement) {
                        reply("", Vec::new())
                    } else {
                        reply("200 OK", Vec::new())
                    }
                }
            }
        }
        "DELETE"
            if bucket.deny_pending_removal
                && (request.target.contains("/pending/")
                    || request.target.contains("/pending-work/")) =>
        {
            reply("403 Forbidden", Vec::new())
        }
        "DELETE"
            if request
                .target
                .starts_with(&format!("{BUCKET_PATH}/.gib-probes/"))
                || request.target.contains("/pending/")
                || request.target.contains("/pending-work/") =>
        {
            bucket.objects.remove(&request.target);
            reply("204 No Content", Vec::new())
        }
        _ => reply("405 Method Not Allowed", Vec::new()),
    }
}
