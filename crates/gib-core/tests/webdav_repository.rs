#![cfg(feature = "webdav")]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use gib_core::storage::{StorageRegistration, StorageSettings, ValidatedStorage, WebDavSettings};
use gib_core::{Repository, RepositoryError};

#[path = "support/webdav.rs"]
mod webdav;
use webdav::{BASIC_AUTH, PASSWORD, Reply, Server, USERNAME, collection_xml};

#[tokio::test]
async fn read_only_validation_leaves_a_missing_collection_untouched() {
    let server = Server::start(|request| {
        assert_eq!(request.method, "PROPFIND");
        Reply::new("404 Not Found", [])
    });
    let settings = WebDavSettings::new(&server.url("/missing/"), USERNAME, PASSWORD).unwrap();
    assert!(ValidatedStorage::webdav(settings).await.is_err());
    assert_eq!(server.stop().len(), 1);
}

#[tokio::test]
async fn initializes_and_reopens_independent_repositories_under_a_webdav_collection() {
    let source = tempfile::tempdir().unwrap();
    let source_file = source.path().join("source.txt");
    fs::write(&source_file, "original source").unwrap();

    let mut collections = BTreeSet::from(["/vault/".to_owned()]);
    let mut files = BTreeMap::new();
    let server = Server::start(move |request| {
        assert_eq!(request.header("Authorization"), Some(BASIC_AUTH));
        let path = request.path.as_str();
        match request.method.as_str() {
            "PROPFIND" => Reply::new("207 Multi-Status", collection_xml(path)),
            "GET" => match files.get(path) {
                Some(bytes) => Reply::new("200 OK", Vec::<u8>::clone(bytes)),
                None => Reply::new("404 Not Found", []),
            },
            "MKCOL" if collections.insert(path.to_owned()) => Reply::new("201 Created", []),
            "MKCOL" => Reply::new("405 Method Not Allowed", []),
            "PUT" => {
                assert_eq!(request.header("If-None-Match"), Some("*"));
                let (parent, _) = path.rsplit_once('/').unwrap();
                if !collections.contains(&format!("{parent}/")) {
                    return Reply::new("409 Conflict", []);
                }
                if files.contains_key(path) {
                    return Reply::new("412 Precondition Failed", []);
                }
                files.insert(path.to_owned(), request.body.clone());
                Reply::new("201 Created", [])
            }
            _ => panic!("unexpected request {request:?}"),
        }
    });
    let root = server.url("/vault/");
    let settings = WebDavSettings::new(&root, USERNAME, PASSWORD).unwrap();
    let registration =
        StorageRegistration::from_config("Casa", StorageSettings::WebDav(settings)).unwrap();
    let reports = registration.repository_storage("reports #1").unwrap();
    let photos = registration.repository_storage("photos").unwrap();

    assert_eq!(reports.location(), server.url("/vault/reports%20%231/"));
    assert!(matches!(
        Repository::open(reports.clone()).await,
        Err(RepositoryError::NotInitialized { .. })
    ));
    let (first, second) = tokio::join!(
        Repository::init(reports.clone()),
        Repository::init(reports.clone()),
    );
    let reports_id = first.unwrap().id();
    assert_eq!(second.unwrap().id(), reports_id);
    let photos_id = Repository::init(photos.clone()).await.unwrap().id();

    assert_ne!(reports_id, photos_id);
    assert_eq!(Repository::open(reports).await.unwrap().id(), reports_id);
    assert_eq!(Repository::open(photos).await.unwrap().id(), photos_id);
    assert_eq!(fs::read_to_string(source_file).unwrap(), "original source");
    let requests = server.stop();
    assert!(requests.iter().all(|request| {
        request.path.starts_with("/vault/reports%20%231/")
            || request.path.starts_with("/vault/photos/")
    }));
}
