use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub const USERNAME: &str = "alice";
pub const PASSWORD: &str = "private-test-value";
pub const BASIC_AUTH: &str = "Basic YWxpY2U6cHJpdmF0ZS10ZXN0LXZhbHVl";

pub struct Server {
    address: SocketAddr,
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<Vec<Request>>>,
}

impl Server {
    pub fn start(mut respond: impl FnMut(&Request) -> Reply + Send + 'static) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let stopped = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&stopped);
        let worker = thread::spawn(move || {
            let mut requests = Vec::new();
            while !cancel.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("test server failed: {error}"),
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let request = Request::read(&stream);
                let reply = respond(&request);
                if reply.disconnect {
                    requests.push(request);
                    continue;
                }
                write!(
                    stream,
                    "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n",
                    reply.status,
                    reply.body.len(),
                    reply.headers,
                )
                .unwrap();
                // A client can close the connection upon reaching a read limit.
                for chunk in reply.body.chunks(16 * 1024) {
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                    if let Some(delay) = reply.chunk_delay {
                        thread::sleep(delay);
                    }
                }
                requests.push(request);
            }
            requests
        });

        Self {
            address,
            stopped,
            worker: Some(worker),
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    pub fn stop(mut self) -> Vec<Request> {
        self.stopped.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub body: Vec<u8>,
    headers: Vec<(String, String)>,
}

impl Request {
    fn read(stream: &TcpStream) -> Self {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        let mut request_line = line.split_ascii_whitespace();
        let method = request_line.next().unwrap().to_owned();
        let path = request_line.next().unwrap().to_owned();
        let mut headers = Vec::new();
        let mut length = 0;
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
            headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        Self {
            method,
            path,
            body,
            headers,
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

pub struct Reply {
    pub(super) status: &'static str,
    pub headers: String,
    pub(super) body: Vec<u8>,
    pub(super) disconnect: bool,
    pub(super) chunk_delay: Option<Duration>,
}

impl Reply {
    pub fn new(status: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: String::new(),
            body: body.into(),
            disconnect: false,
            chunk_delay: None,
        }
    }
}

pub fn collection_xml(href: &str) -> String {
    collection_xml_with_objects(href, std::iter::empty())
}

pub fn collection_xml_with_objects<'a>(
    href: &str,
    objects: impl Iterator<Item = &'a str>,
) -> String {
    let objects: String = objects
        .map(|object| {
            format!(
                "<response><href>{object}</href><propstat>\
            <prop><resourcetype/></prop><status>HTTP/1.1 200 OK</status>\
            </propstat></response>"
            )
        })
        .collect();
    format!(
        r#"<multistatus xmlns="DAV:">
            <response>
                <href>{href}</href>
                <propstat>
                    <prop><resourcetype><collection/></resourcetype></prop>
                    <status>HTTP/1.1 200 OK</status>
                </propstat>
            </response>
            {objects}
        </multistatus>"#,
    )
}
