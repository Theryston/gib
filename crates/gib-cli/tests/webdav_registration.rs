use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

#[path = "../../gib-core/tests/support/webdav.rs"]
mod webdav;
use webdav::{BASIC_AUTH, PASSWORD, Reply, Server, USERNAME, collection_xml};

#[path = "../../gib-core/tests/support/webdav_snapshots.rs"]
mod webdav_snapshots;
use webdav_snapshots::SnapshotEndpoint;

#[test]
fn registers_a_webdav_collection_read_only_then_lists_and_removes_it_offline() {
    let home = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let existing = destination.path().join("previous-backup");
    fs::write(&existing, "existing content").unwrap();

    let existing_on_server = existing.clone();
    let server = Server::start(move |request| {
        if request.header("Authorization") != Some(BASIC_AUTH) {
            return Reply::new("401 Unauthorized", []);
        }
        match (request.method.as_str(), request.path.as_str()) {
            ("PROPFIND", "/backup%20files/") => {
                Reply::new("207 Multi-Status", collection_xml("/backup%20files/"))
            }
            ("GET", "/backup%20files/previous-backup") => {
                Reply::new("200 OK", fs::read(&existing_on_server).unwrap())
            }
            _ => Reply::new("405 Method Not Allowed", []),
        }
    });
    let url = server.url("/backup%20files");
    let add = add_webdav(home.path(), &url, PASSWORD);

    let entry = json!({
        "name": "casa",
        "storage_type": "webdav",
        "url": format!("{url}/"),
    });
    assert_eq!(success(add), entry);

    let requests = server.stop();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "PROPFIND");
    assert_eq!(request.path, "/backup%20files/");
    assert_eq!(request.header("Depth"), Some("0"));
    assert_eq!(request.header("Authorization"), Some(BASIC_AUTH));
    assert!(
        std::str::from_utf8(&request.body)
            .unwrap()
            .contains("resourcetype")
    );

    let config_path = home.path().join(".gib/config.toml");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = fs::metadata(&config_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let saved = fs::read_to_string(&config_path).unwrap();
    let config = saved.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(
        config["storage"]["casa"]["username"].as_str(),
        Some(USERNAME)
    );
    assert_eq!(
        config["storage"]["casa"]["password"].as_str(),
        Some(PASSWORD)
    );

    let list = gib(home.path()).args(["storage", "list"]).output().unwrap();
    assert_eq!(success(list), json!([entry]));
    let remove = gib(home.path())
        .args(["storage", "remove", "--name", "CASA"])
        .output()
        .unwrap();
    assert_eq!(success(remove), json!({"name": "casa", "removed": true}));
    assert!(!fs::read_to_string(config_path).unwrap().contains(PASSWORD));
    assert_eq!(fs::read_to_string(existing).unwrap(), "existing content");
}

#[test]
fn creates_missing_webdav_collections_from_the_existing_parent() {
    use std::collections::BTreeSet;

    let home = tempfile::tempdir().unwrap();
    let mut collections = BTreeSet::from(["/vault/".to_owned()]);
    let server = Server::start(move |request| {
        assert_eq!(request.header("Authorization"), Some(BASIC_AUTH));
        match request.method.as_str() {
            "PROPFIND" if collections.contains(&request.path) => {
                Reply::new("207 Multi-Status", collection_xml(&request.path))
            }
            "PROPFIND" if request.path.ends_with("/r%C3%A9visions/") => Reply::new(
                "207 Multi-Status",
                format!(
                    r#"<multistatus xmlns="DAV:"><response><href>{}</href><status>HTTP/1.1 404 Not Found</status></response></multistatus>"#,
                    request.path
                ),
            ),
            "PROPFIND" => Reply::new("404 Not Found", []),
            "MKCOL" => {
                let (parent, _) = request.path.trim_end_matches('/').rsplit_once('/').unwrap();
                assert!(collections.contains(&format!("{parent}/")));
                assert!(collections.insert(request.path.clone()));
                Reply::new("201 Created", [])
            }
            method => panic!("unexpected registration request: {method}"),
        }
    });
    let collection = "/vault/night%20backups/r%C3%A9visions/";
    let url = server.url(collection);
    assert_eq!(success(add_webdav(home.path(), &url, PASSWORD))["url"], url);
    let replacement = add_webdav(home.path(), &url, PASSWORD);
    assert!(replacement.status.success(), "{replacement:?}");
    let result: Value = serde_json::from_slice(&replacement.stdout).unwrap();
    assert_eq!(result["data"]["url"], url);
    let warning: Value = serde_json::from_slice(&replacement.stderr).unwrap();
    assert_eq!(warning["data"]["code"], "storage_replaced");
    let requests = server.stop();
    assert_eq!(
        requests
            .iter()
            .map(|request| (request.method.as_str(), request.path.as_str()))
            .collect::<Vec<_>>(),
        [
            ("PROPFIND", collection),
            ("PROPFIND", "/vault/night%20backups/"),
            ("PROPFIND", "/vault/"),
            ("MKCOL", "/vault/night%20backups/"),
            ("MKCOL", collection),
            ("PROPFIND", collection),
            ("PROPFIND", collection),
        ]
    );
}

#[test]
fn refuses_a_webdav_file_without_trying_to_replace_it() {
    let home = tempfile::tempdir().unwrap();
    let server = Server::start(|request| {
        assert_eq!(request.method, "PROPFIND");
        let file = collection_xml(&request.path).replace("<collection/>", "");
        Reply::new("207 Multi-Status", file)
    });
    let output = add_webdav(home.path(), &server.url("/vault/file"), PASSWORD);
    assert!(
        diagnostic(&output)["message"]
            .as_str()
            .unwrap()
            .contains("not a collection")
    );
    assert!(!home.path().join(".gib").exists());
    assert_eq!(server.stop().len(), 1);
}

#[cfg(unix)]
#[test]
fn removing_an_offline_registration_updates_a_symlinked_preferences_file() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let home = tempfile::tempdir().unwrap();
    let shared = tempfile::tempdir().unwrap();
    let contents = format!(
        "author = 'Former Author <author@example.com>'\n[storage.Casa]\ntype = 'webdav'\nurl = 'http://127.0.0.1:9/vault/'\nusername = '{USERNAME}'\npassword = '{PASSWORD}'\n"
    );
    let target = shared.path().join("shared-config.toml");
    fs::write(&target, contents).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    let link = home.path().join(".gib/config.toml");
    fs::create_dir(link.parent().unwrap()).unwrap();
    symlink(&target, &link).unwrap();

    let output = gib(home.path())
        .args(["storage", "remove", "--name", "casa"])
        .output()
        .unwrap();
    assert_eq!(success(output), json!({"name": "casa", "removed": true}));
    assert_eq!(fs::read_link(&link).unwrap(), target);
    let remaining = fs::read_to_string(target).unwrap();
    assert!(!remaining.contains(PASSWORD));
    assert!(remaining.contains("Former Author"));
}

#[cfg(unix)]
#[test]
fn refuses_to_use_an_exposed_manual_registration_and_leaves_the_file_untouched() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let contents = format!(
        "[storage.casa]\ntype = 'webdav'\nurl = 'http://127.0.0.1:9/vault/'\nusername = '{USERNAME}'\npassword = '{PASSWORD}'\n"
    );
    let config = write_config(home.path(), &contents);
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();

    let output = gib(home.path()).args(["storage", "list"]).output().unwrap();
    let error = diagnostic(&output);
    assert_eq!(error["code"], "preferences_error");
    assert!(error["message"].as_str().unwrap().contains("chmod 600"));
    assert_eq!(fs::read_to_string(&config).unwrap(), contents);
    assert_eq!(
        fs::metadata(&config).unwrap().permissions().mode() & 0o777,
        0o644
    );

    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let output = gib(home.path()).args(["storage", "list"]).output().unwrap();
    assert_eq!(
        success(output),
        json!([{"name": "casa", "storage_type": "webdav", "url": "http://127.0.0.1:9/vault/"}]),
    );
}

#[test]
fn failed_authentication_leaves_the_old_registration_and_credentials_in_place() {
    let home = tempfile::tempdir().unwrap();
    let old_password = "existing-password";
    let previous = format!(
        "author = 'Former Author <author@example.com>'\n[storage.Casa]\ntype = 'webdav'\nurl = 'http://127.0.0.1:9/vault/'\nusername = 'former'\npassword = '{old_password}'\n"
    );
    let config = write_config(home.path(), &previous);
    let server = Server::start(move |request| {
        assert_eq!(request.header("Authorization"), Some(BASIC_AUTH));
        Reply::new(
            "401 Unauthorized",
            format!("ignored {PASSWORD} {old_password}"),
        )
    });
    let output = add_webdav(home.path(), &server.url("/root"), PASSWORD);
    let error = diagnostic(&output);
    assert_eq!(error["code"], "storage_error");
    assert!(error["message"].as_str().unwrap().contains("401"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(old_password));
    assert_eq!(fs::read_to_string(&config).unwrap(), previous);
    assert_eq!(server.stop().len(), 1);

    let output = gib(home.path()).args(["storage", "list"]).output().unwrap();
    assert_eq!(
        success(output),
        json!([{"name": "casa", "storage_type": "webdav", "url": "http://127.0.0.1:9/vault/"}]),
    );

    fs::create_dir(home.path().join("local")).unwrap();
    let output = gib(home.path())
        .args([
            "storage", "add", "--name", "casa", "--type", "local", "--path",
        ])
        .arg(home.path().join("local"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let warning: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(warning["type"], "warning");
    assert_eq!(warning["data"]["name"], "casa");
    for channel in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(channel).contains(old_password));
    }
    let updated = fs::read_to_string(config).unwrap();
    assert!(!updated.contains(old_password));
    assert!(updated.contains("author = 'Former Author <author@example.com>'"));
}

#[cfg(unix)]
#[test]
fn failed_publication_preserves_existing_webdav_credentials_after_validation() {
    let home = tempfile::tempdir().unwrap();
    let old_password = "previous-webdav-password";
    let previous = format!(
        "[storage.Casa]\ntype = 'webdav'\nurl = 'http://127.0.0.1:9/old/'\nusername = 'former'\npassword = '{old_password}'\n"
    );
    let config = write_config(home.path(), &previous);
    let server = Server::start(|request| {
        assert_eq!(request.header("Authorization"), Some(BASIC_AUTH));
        Reply::new("207 Multi-Status", collection_xml(&request.path))
    });

    let output = Command::new("sh")
        .env("HOME", home.path())
        .args([
            "-c",
            "ulimit -f 0 && trap '' XFSZ && exec \"$@\"",
            "sh",
            env!("CARGO_BIN_EXE_gib"),
            "--mode=json",
            "storage",
            "add",
            "--name",
            "casa",
            "--type",
            "webdav",
            "--url",
            &server.url("/vault/"),
            "--username",
            USERNAME,
            "--password",
            PASSWORD,
        ])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    assert!(!stderr.contains(PASSWORD));
    assert!(!stderr.contains(old_password));
    let diagnostics: Vec<Value> = stderr
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(diagnostics[0]["type"], "warning");
    assert_eq!(diagnostics[1]["data"]["code"], "preferences_error");
    assert_eq!(fs::read_to_string(config).unwrap(), previous);
    assert_eq!(server.stop().len(), 1);
}

#[test]
fn requires_the_requested_href_and_a_successful_dav_collection_property() {
    let home = tempfile::tempdir().unwrap();
    let collection = collection_xml("/vault/");
    let responses = [
        collection.replace("<collection/>", ""),
        collection.replace("200 OK", "403 Forbidden"),
        collection_xml("/sibling/"),
        collection_xml("https://other-origin.invalid/vault/"),
        collection.replace("DAV:", "urn:unrelated"),
        collection.replace("/vault/", "/vault/<extra/>rest"),
        format!("{collection}{}", " ".repeat(64 * 1024)),
        format!("<broken {PASSWORD}"),
    ];
    for response in responses {
        let server = Server::start(move |_| Reply::new("207 Multi-Status", response.clone()));
        let output = add_webdav(home.path(), &server.url("/vault"), PASSWORD);
        assert_eq!(diagnostic(&output)["code"], "storage_error");
        assert!(!home.path().join(".gib").exists());
        assert_eq!(server.stop().len(), 1);
    }

    let server = Server::start(|request| {
        // A successful property for the same resource can use a different DAV
        // prefix, an absolute href and different escaping for unreserved bytes.
        let host = request.header("Host").unwrap();
        Reply::new(
            "207 Multi-Status",
            format!(
                r#"<d:multistatus xmlns:d="DAV:">
              <d:response><d:href>http://{host}/%76ault</d:href>
                <d:propstat><d:prop><d:resourcetype/></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat>
                <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
              </d:response>
            </d:multistatus>"#
            ),
        )
    });
    let url = server.url("/vault/");
    assert_eq!(success(add_webdav(home.path(), &url, PASSWORD))["url"], url);
    assert_eq!(server.stop().len(), 1);
}

#[test]
fn refuses_a_redirect_without_sending_credentials_to_the_redirect_target() {
    let home = tempfile::tempdir().unwrap();
    let target = Server::start(|_| Reply::new("207 Multi-Status", collection_xml("/vault/")));
    let location = target.url("/vault/");
    let server = Server::start(move |_| {
        let mut reply = Reply::new("302 Found", PASSWORD);
        reply.headers = format!("Location: {location}\r\n");
        reply
    });

    let output = add_webdav(home.path(), &server.url("/vault/"), PASSWORD);
    let error = diagnostic(&output);
    assert!(error["message"].as_str().unwrap().contains("302"));
    assert!(!home.path().join(".gib").exists());
    assert_eq!(server.stop().len(), 1);
    assert!(target.stop().is_empty());
}

#[test]
fn malformed_inputs_and_config_do_not_disclose_webdav_credentials() {
    let home = tempfile::tempdir().unwrap();
    let url = format!("http://alice:{PASSWORD}@example.com/vault/");
    for url in [
        url,
        format!("http://example.com/vault/?key={PASSWORD}"),
        format!("http://example.com/vault/#{PASSWORD}"),
        "https:example.com/vault/".into(),
    ] {
        let output = add_webdav(home.path(), &url, PASSWORD);
        let error = diagnostic(&output);
        assert_eq!(error["code"], "cli_error");
        assert!(error["message"].as_str().unwrap().contains("--url"));
    }

    let output = gib(home.path())
        .args([
            "storage",
            "add",
            "--name",
            "casa",
            "--type",
            "webdav",
            "--url",
            "http://example.com",
            "--username",
            USERNAME,
        ])
        .output()
        .unwrap();
    let error = diagnostic(&output);
    assert!(error["message"].as_str().unwrap().contains("--password"));

    let password = format!("{PASSWORD}\r");
    let output = add_webdav(home.path(), "http://example.com", &password);
    assert_eq!(diagnostic(&output)["code"], "cli_error");
    assert!(!home.path().join(".gib").exists());

    write_config(
        home.path(),
        &format!(
            "[storage.casa]\ntype = 'webdav'\nurl = 'http://alice:{PASSWORD}@example.com/vault/'\nusername = '{USERNAME}'\npassword = '{PASSWORD}'\n"
        ),
    );
    let output = gib(home.path()).args(["storage", "list"]).output().unwrap();
    assert_eq!(diagnostic(&output)["code"], "storage_error");
}

#[test]
fn parser_diagnostics_omit_rejected_webdav_password_arguments() {
    let home = tempfile::tempdir().unwrap();
    let attempted_value = format!("--{PASSWORD}");
    let output = add_webdav(home.path(), "http://example.com", &attempted_value);
    let data = diagnostic(&output);
    assert_eq!(data["code"], "cli_error");
    assert!(!home.path().join(".gib").exists());
}

fn add_webdav(home: &Path, url: &str, password: &str) -> Output {
    gib(home)
        .args([
            "storage",
            "add",
            "--name",
            "Casa",
            "--type",
            "webdav",
            "--url",
            url,
            "--username",
            USERNAME,
            "--password",
            password,
        ])
        .output()
        .unwrap()
}

fn write_config(home: &Path, contents: &str) -> std::path::PathBuf {
    fs::create_dir_all(home.join(".gib")).unwrap();
    let config = home.join(".gib/config.toml");
    fs::write(&config, contents).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    }
    config
}

fn diagnostic(output: &Output) -> Value {
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stderr).contains(PASSWORD));
    let response: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(response["type"], "error");
    response["data"].clone()
}

fn gib(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gib"));
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .arg("--mode=json");
    command
}

fn success(output: Output) -> Value {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains(PASSWORD));
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["type"], "output");
    response["data"].clone()
}

#[test]
fn refuses_cli_backup_on_a_registered_webdav_provider_without_atomic_moves() {
    let endpoint = SnapshotEndpoint::start("/vault/");
    let home = tempfile::tempdir().unwrap();
    success(add_webdav(
        home.path(),
        &endpoint.server.url("/vault/"),
        PASSWORD,
    ));
    fs::create_dir(home.path().join("source")).unwrap();
    fs::write(home.path().join("source/report"), b"private source data").unwrap();
    endpoint.state.lock().unwrap().overwrite = true;

    let output = webdav_backup(home.path());
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        diagnostic(&output)["code"],
        "storage_publication_unverified"
    );
    assert!(endpoint.state.lock().unwrap().objects.is_empty());
}

#[test]
fn logs_clear_and_encrypted_webdav_snapshots_without_repository_writes() {
    let endpoint = SnapshotEndpoint::start("/vault/");
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    success(add_webdav(root, &endpoint.server.url("/vault/"), PASSWORD));
    fs::create_dir(root.join("source")).unwrap();
    fs::write(root.join("source/report"), b"remote contents").unwrap();
    fs::write(
        root.join("repository-password"),
        b"webdav repository test password",
    )
    .unwrap();

    for (key, protection) in [("clear", &[][..]), ("encrypted", &["--encrypt"][..])] {
        let password = if protection.is_empty() {
            &[][..]
        } else {
            &["--password-file", "repository-password"][..]
        };
        let backup = success(
            gib(root)
                .current_dir(root)
                .args([
                    "backup",
                    "--no-config",
                    "-s",
                    "casa",
                    "-k",
                    key,
                    "-r",
                    "source",
                ])
                .args(protection)
                .args(password)
                .output()
                .unwrap(),
        );
        let (writes, pack_reads) = {
            let state = endpoint.state.lock().unwrap();
            (state.write_requests, state.pack_requests.len())
        };
        let inventory = success(
            gib(root)
                .current_dir(root)
                .args(["log", "--no-config", "-s", "casa", "-k", key])
                .args(password)
                .output()
                .unwrap(),
        );
        assert_eq!(inventory.as_array().unwrap().len(), 1);
        assert_eq!(inventory[0]["snapshot_id"], backup["snapshot_id"]);
        assert_eq!(inventory[0]["logical_bytes"], 15);
        assert!(inventory[0]["created_at"].as_str().unwrap().ends_with('Z'));
        let state = endpoint.state.lock().unwrap();
        assert_eq!(state.write_requests, writes);
        assert_eq!(state.pack_requests.len(), pack_reads);
    }
}

#[test]
#[ignore = "requires the pinned rclone v1.76.1 executable"]
fn backs_up_and_restores_retained_webdav_snapshots_after_provider_restart() {
    use std::net::{SocketAddr, TcpListener};

    use gib_core::storage::{StorageRegistration, StorageSettings, WebDavSettings};

    let binary = std::env::var_os("GIB_TEST_RCLONE_BIN").expect("set GIB_TEST_RCLONE_BIN");
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("storage");
    fs::create_dir(&root).unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address: SocketAddr = listener.local_addr().unwrap();
    drop(listener);
    let run_provider = || RcloneFixture::start(Path::new(&binary), scratch.path(), &root, address);
    let provider = run_provider();

    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("gib.toml"), "").unwrap();
    let collection = format!("http://{address}/vault/archive%20files/");
    assert_eq!(
        success(add_webdav(home.path(), &collection, PASSWORD))["url"],
        collection
    );
    let source = home.path().join("source");
    fs::create_dir_all(source.join("notes")).unwrap();
    fs::write(source.join("contents"), b"another file").unwrap();
    let report = source.join("notes/report");
    fs::write(&report, b"original report\x00\xff").unwrap();
    let first = success(webdav_backup(home.path()));
    fs::write(report, b"amended report\x00\xff").unwrap();
    let storage = StorageRegistration::from_config(
        "casa",
        StorageSettings::WebDav(WebDavSettings::new(&collection, USERNAME, PASSWORD).unwrap()),
    )
    .unwrap()
    .repository_storage("work")
    .unwrap();
    let cancellation = gib_core::BackupCancellation::default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let interrupted = runtime.block_on(gib_core::backup_with_progress(
        gib_core::BackupRequest::new(storage, &source).with_cancellation(cancellation.clone()),
        |progress| {
            if matches!(progress.phase, gib_core::BackupPhase::Publishing) {
                cancellation.cancel();
            }
        },
    ));
    let Err(gib_core::SnapshotError::BackupCanceled {
        operation_id: Some(operation_id),
    }) = interrupted
    else {
        panic!("{interrupted:?}");
    };
    let pending = || {
        success(
            gib(home.path())
                .current_dir(home.path())
                .args(["backup", "pending", "-s", "casa", "-k", "work"])
                .output()
                .unwrap(),
        )
    };
    let operation_id = operation_id.to_string();
    let entries = pending();
    assert_eq!(entries["entries"][0]["operation_id"], operation_id);
    assert_eq!(entries["entries"][0]["status"], "resumable");
    let second = success(
        gib(home.path())
            .current_dir(home.path())
            .args([
                "backup",
                "-s",
                "casa",
                "-k",
                "work",
                "--continue",
                &operation_id[..12],
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(second["operation_id"], operation_id);
    assert_eq!(pending()["entries"], json!([]));
    assert_ne!(first["snapshot_id"], second["snapshot_id"]);
    assert_eq!(first["repository_id"], second["repository_id"]);

    drop(provider);
    let _provider = run_provider();
    let prior = first["snapshot_id"].as_str().unwrap();
    let restored = success(
        webdav_restore(home.path(), prior, "previous")
            .output()
            .unwrap(),
    );
    assert_eq!(restored["snapshot_id"], prior);
    assert_eq!(
        fs::read(home.path().join("previous/notes/report")).unwrap(),
        b"original report\x00\xff"
    );
    assert_eq!(
        fs::read(home.path().join("previous/contents")).unwrap(),
        b"another file"
    );

    let latest = success(
        webdav_restore(home.path(), "latest", "selected")
            .args(["--only", "notes/report"])
            .output()
            .unwrap(),
    );
    assert_eq!(latest["snapshot_id"], second["snapshot_id"]);
    assert_eq!(latest["file_count"], 1);
    assert_eq!(
        fs::read(home.path().join("selected/notes/report")).unwrap(),
        b"amended report\x00\xff"
    );
    assert!(!home.path().join("selected/contents").exists());
    assert_eq!(
        fs::read_dir(root.join("vault/archive files/.gib-staging"))
            .unwrap()
            .count(),
        0
    );
}

fn webdav_backup(home: &Path) -> Output {
    gib(home)
        .current_dir(home)
        .args([
            "backup",
            "--no-config",
            "-s",
            "casa",
            "-k",
            "work",
            "-r",
            "source",
        ])
        .output()
        .unwrap()
}

fn webdav_restore(home: &Path, reference: &str, target: &str) -> Command {
    let mut command = gib(home);
    command.current_dir(home).args([
        "restore",
        "-s",
        "casa",
        "-k",
        "work",
        "--backup",
        reference,
        "--target-path",
        target,
    ]);
    command
}

struct RcloneFixture(std::process::Child);

impl RcloneFixture {
    fn start(binary: &Path, scratch: &Path, storage: &Path, address: std::net::SocketAddr) -> Self {
        use std::net::TcpStream;
        use std::process::Stdio;
        use std::thread;
        use std::time::{Duration, Instant};

        let mut server = Self(
            Command::new(binary)
                .arg("--config")
                .arg(scratch.join("rclone.conf"))
                .arg("--cache-dir")
                .arg(scratch.join("cache"))
                .args(["serve", "webdav"])
                .arg(storage)
                .args([
                    "--addr",
                    &address.to_string(),
                    "--user",
                    USERNAME,
                    "--pass",
                    PASSWORD,
                    "--vfs-cache-mode",
                    "off",
                ])
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            assert_eq!(
                server.0.try_wait().unwrap(),
                None,
                "rclone exited during startup"
            );
            if TcpStream::connect(address).is_ok() {
                return server;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("rclone did not open its loopback endpoint");
    }
}

impl Drop for RcloneFixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
