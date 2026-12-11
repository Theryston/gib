use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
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
                let (status, body) = respond(&mut state.lock().unwrap(), request);
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len(),
                )
                .unwrap();
                let _ = stream.write_all(&body);
            }
        });
        Self {
            endpoint: format!("http://{address}/s3"),
            bucket,
            address,
            worker: Some(worker),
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

fn respond(bucket: &mut Bucket, request: Request) -> (&'static str, Vec<u8>) {
    bucket
        .requests
        .push((request.method.clone(), request.target.clone()));
    if !request.authenticated() || bucket.deny_read {
        return (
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
        return ("200 OK", body.as_bytes().to_vec());
    }
    if !request.target.starts_with(&format!("{BUCKET_PATH}/")) {
        return ("404 Not Found", Vec::new());
    }
    match request.method.as_str() {
        "GET" => match bucket.objects.get(&request.target) {
            Some(bytes) if !bytes.is_empty() => {
                let range = request.headers.get("range").expect("expected ranged read");
                let end = range
                    .strip_prefix("bytes=0-")
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
                (
                    "206 Partial Content",
                    bytes[..bytes.len().min(end + 1)].to_vec(),
                )
            }
            Some(_) => ("416 Range Not Satisfiable", Vec::new()),
            None => ("404 Not Found", Vec::new()),
        },
        "PUT" => {
            assert_eq!(
                request.headers.get("if-none-match").map(String::as_str),
                Some("*")
            );
            if bucket.conflict_once {
                bucket.conflict_once = false;
                return ("409 Conflict", Vec::new());
            }
            match bucket.objects.entry(request.target) {
                std::collections::btree_map::Entry::Occupied(_) => {
                    ("412 Precondition Failed", Vec::new())
                }
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(request.body);
                    ("200 OK", Vec::new())
                }
            }
        }
        _ => ("405 Method Not Allowed", Vec::new()),
    }
}
