use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::webdav::{BASIC_AUTH, Reply, Request, Server, collection_xml_with_objects};

pub struct SnapshotEndpoint {
    pub server: Server,
    pub state: Arc<Mutex<SnapshotEndpointState>>,
}

pub struct SnapshotEndpointState {
    pub collections: BTreeSet<String>,
    pub objects: BTreeMap<String, Vec<u8>>,
    pub overwrite: bool,
    pub forbid_existing_mkcol: bool,
    pub consume_rejected_move_source: bool,
    pub ignore_ranges: bool,
    pub corrupt_pack: bool,
    pub lose_generation_ack: bool,
    pub lock_generation_once: bool,
    pub slow_packs: bool,
    pub pack_requests: Vec<Option<String>>,
    pub write_requests: usize,
}

impl SnapshotEndpoint {
    pub fn start(root: &str) -> Self {
        let root = root.to_owned();
        let state = Arc::new(Mutex::new(SnapshotEndpointState {
            collections: BTreeSet::from([root]),
            objects: BTreeMap::new(),
            overwrite: false,
            forbid_existing_mkcol: false,
            consume_rejected_move_source: false,
            ignore_ranges: false,
            corrupt_pack: false,
            lose_generation_ack: false,
            lock_generation_once: false,
            slow_packs: false,
            pack_requests: Vec::new(),
            write_requests: 0,
        }));
        let inner = Arc::clone(&state);
        let server = Server::start(move |request| inner.lock().unwrap().respond(request));
        Self { server, state }
    }
}

impl SnapshotEndpointState {
    fn respond(&mut self, request: &Request) -> Reply {
        assert_eq!(request.header("Authorization"), Some(BASIC_AUTH));
        let path = &request.path;
        if matches!(request.method.as_str(), "PUT" | "MOVE" | "DELETE" | "MKCOL") {
            self.write_requests += 1;
        }
        match request.method.as_str() {
            "OPTIONS" => Reply {
                headers: "Server: rclone/v1.76.1\r\n".to_owned(),
                ..Reply::new("200 OK", [])
            },
            "PROPFIND" if self.collections.contains(path) => {
                let objects = self.objects.keys().filter_map(|key| {
                    let name = key.strip_prefix(path)?;
                    (request.header("Depth") == Some("1") && !name.contains('/'))
                        .then_some(key.as_str())
                });
                Reply::new(
                    "207 Multi-Status",
                    collection_xml_with_objects(path, objects),
                )
            }
            "PROPFIND" => Reply::new("404 Not Found", []),
            "MKCOL" if self.forbid_existing_mkcol && self.collections.contains(path) => {
                Reply::new("403 Forbidden", [])
            }
            "MKCOL" if self.collections.contains(path) => Reply::new("405 Method Not Allowed", []),
            "MKCOL"
                if path
                    .trim_end_matches('/')
                    .rsplit_once('/')
                    .is_some_and(|(parent, _)| {
                        !self.collections.contains(&format!("{parent}/"))
                    }) =>
            {
                Reply::new("409 Conflict", [])
            }
            "MKCOL" if self.collections.insert(path.clone()) => Reply::new("201 Created", []),
            "MKCOL" => Reply::new("405 Method Not Allowed", []),
            "GET" => self.read(request),
            "PUT" => {
                assert!(path.contains("/.gib-staging/"), "canonical PUT: {path}");
                self.objects.insert(path.clone(), request.body.clone());
                Reply::new("201 Created", [])
            }
            "MOVE" => {
                assert!(
                    path.contains("/.gib-staging/"),
                    "canonical MOVE source: {path}"
                );
                assert_eq!(request.header("Overwrite"), Some("F"));
                assert!(request.header("If").is_none());
                assert!(request.body.is_empty());
                let url = request.header("Destination").unwrap();
                let (host, destination) = url
                    .strip_prefix("http://")
                    .and_then(|absolute| absolute.split_once('/'))
                    .unwrap();
                assert_eq!(request.header("Host"), Some(host));
                let destination = format!("/{destination}");
                let (parent, _) = destination.rsplit_once('/').unwrap();
                if !self.collections.contains(&format!("{parent}/")) {
                    return Reply::new("409 Conflict", []);
                }
                if destination.contains("/generation-") && self.lock_generation_once {
                    self.lock_generation_once = false;
                    return Reply::new("423 Locked", []);
                }
                if !self.overwrite && self.objects.contains_key(&destination) {
                    if self.consume_rejected_move_source {
                        self.objects.remove(path);
                    }
                    return Reply::new("412 Precondition Failed", []);
                }
                let Some(bytes) = self.objects.remove(path) else {
                    return Reply::new("404 Not Found", []);
                };
                self.objects.insert(destination.clone(), bytes);
                Reply {
                    disconnect: self.lose_generation_ack && destination.contains("/generation-"),
                    ..Reply::new("201 Created", [])
                }
            }
            "DELETE" => {
                assert!(
                    path.contains("/.gib-staging/")
                        || path.contains("/pending/")
                        || path.contains("/pending-work/"),
                    "canonical DELETE: {path}"
                );
                if self.objects.remove(path).is_some() {
                    Reply::new("204 No Content", [])
                } else {
                    Reply::new("404 Not Found", [])
                }
            }
            _ => panic!("unexpected request {request:?}"),
        }
    }

    fn read(&mut self, request: &Request) -> Reply {
        let Some(bytes) = self.objects.get(&request.path) else {
            return Reply::new("404 Not Found", []);
        };
        let mut bytes = bytes.clone();
        if request.path.contains("/pack-") {
            let range = request.header("Range");
            self.pack_requests.push(range.map(str::to_owned));
            if self.corrupt_pack {
                *bytes.last_mut().unwrap() ^= 1;
            }
            if !self.ignore_ranges
                && let Some(range) = range
            {
                let (first, last) = range
                    .strip_prefix("bytes=")
                    .unwrap()
                    .split_once('-')
                    .unwrap();
                let first: usize = first.parse().unwrap();
                let last: usize = last.parse().unwrap();
                let length = bytes.len();
                return Reply {
                    headers: format!("Content-Range: bytes {first}-{last}/{length}\r\n"),
                    ..Reply::new("206 Partial Content", bytes[first..=last].to_vec())
                };
            }
            if self.slow_packs {
                return Reply {
                    chunk_delay: Some(Duration::from_millis(2)),
                    ..Reply::new("200 OK", bytes)
                };
            }
        }
        Reply::new("200 OK", bytes)
    }
}
