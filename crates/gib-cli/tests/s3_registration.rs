#[path = "../../gib-core/tests/support/s3.rs"]
mod s3;

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use s3::{ACCESS_KEY, BUCKET, PackFault, REGION, S3Fixture, SECRET_KEY, WriteConditions};

#[test]
fn registers_an_s3_bucket_without_writes_and_manages_its_entry_offline() {
    let mut server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    let output = add(home.path(), &server.endpoint, SECRET_KEY);
    assert!(output.stderr.is_empty(), "{output:?}");
    let expected = json!({
        "name": "casa",
        "storage_type": "s3",
        "region": REGION,
        "bucket": BUCKET,
        "endpoint": server.endpoint,
    });
    assert_eq!(success(output), expected);

    let config = home.path().join(".gib/config.toml");
    let contents = fs::read_to_string(&config).unwrap();
    let document = contents.parse::<toml_edit::DocumentMut>().unwrap();
    let saved = &document["storage"]["casa"];
    assert_eq!(saved["access_key"].as_str(), Some(ACCESS_KEY));
    assert_eq!(saved["secret_key"].as_str(), Some(SECRET_KEY));

    server.stop();
    let output = gib(home.path(), "json")
        .args(["storage", "list"])
        .output()
        .unwrap();
    assert_eq!(success(output), json!([expected]));
    let output = gib(home.path(), "json")
        .args(["storage", "remove", "--name", "CASA"])
        .output()
        .unwrap();
    assert_eq!(success(output), json!({"name": "casa", "removed": true}));
    let saved = fs::read_to_string(config).unwrap();
    assert!(!saved.contains(ACCESS_KEY));
    assert!(!saved.contains(SECRET_KEY));

    let bucket = server.bucket.lock().unwrap();
    assert_eq!(bucket.requests.len(), 1);
    assert_eq!(bucket.requests[0].0, "GET");
    assert_eq!(bucket.objects.values().collect::<Vec<_>>(), [b"keep me"]);
}

#[test]
fn accepts_the_legacy_s3_short_flags() {
    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    let output = gib(home.path(), "json")
        .args([
            "storage", "add", "-n", "Casa", "-t", "s3", "-r", REGION, "-b", BUCKET,
        ])
        .arg(format!("-a={ACCESS_KEY}"))
        .arg(format!("-s{SECRET_KEY}"))
        .args(["-e", &server.endpoint])
        .output()
        .unwrap();
    assert_redacted(&output);
    assert_eq!(success(output)["storage_type"], "s3");
}

#[test]
fn short_credential_arguments_are_redacted_from_parser_errors() {
    let home = tempfile::tempdir().unwrap();
    for mode in ["json", "interactive"] {
        for flags in [
            &["-s", "--fake-sensitive-value"][..],
            &["-sfake-sensitive-value", "-s", "duplicate"][..],
            &["-a=fake-sensitive-value", "-a", "duplicate"][..],
            &["-e=fake-sensitive-value", "-e", "duplicate"][..],
        ] {
            let output = gib(home.path(), mode)
                .args(["storage", "add", "--type", "s3"])
                .args(flags)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            assert!(output.stdout.is_empty());
            let diagnostic = String::from_utf8(output.stderr).unwrap();
            assert!(!diagnostic.contains("fake-sensitive-value"), "{diagnostic}");
        }
    }
}

#[test]
fn clap_errors_do_not_echo_a_secret_parsed_as_an_option() {
    let home = tempfile::tempdir().unwrap();
    let flagged_secret = "--fake-sensitive-value";
    for mode in ["json", "interactive"] {
        let output = gib(home.path(), mode)
            .args([
                "storage",
                "add",
                "--type",
                "s3",
                "--secret-key",
                flagged_secret,
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty());
        let diagnostic = String::from_utf8(output.stderr).unwrap();
        assert!(!diagnostic.contains(flagged_secret), "{diagnostic}");
        if mode == "json" {
            let response: Value = serde_json::from_str(&diagnostic).unwrap();
            assert_eq!(response["type"], "error");
            assert_eq!(response["data"]["code"], "cli_error");
        }
    }
}

fn add(home: &Path, endpoint: &str, secret: &str) -> Output {
    gib(home, "json")
        .args([
            "storage",
            "add",
            "--type",
            "s3",
            "--name",
            "Casa",
            "--region",
            REGION,
            "--bucket",
            BUCKET,
            "--access-key",
            ACCESS_KEY,
            "--secret-key",
            secret,
            "--endpoint",
            endpoint,
        ])
        .output()
        .unwrap()
}

fn gib(home: &Path, mode: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gib"));
    command
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .arg(format!("--mode={mode}"));
    command
}

fn success(output: Output) -> Value {
    assert!(output.status.success(), "{output:?}");
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["type"], "output");
    response["data"].clone()
}

#[test]
fn a_failed_s3_candidate_preserves_the_saved_entry_and_omits_credentials() {
    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".gib/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "author = 'A Person <person@example.com>'\n").unwrap();
    fs::create_dir(home.path().join("backups")).unwrap();
    success(
        gib(home.path(), "json")
            .args([
                "storage", "add", "--type", "local", "--name", "CASA", "--path", "backups",
            ])
            .output()
            .unwrap(),
    );

    let output = add(home.path(), &server.endpoint, SECRET_KEY);
    let warning: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(warning["type"], "warning");
    assert_eq!(warning["data"]["name"], "casa");
    assert_redacted(&output);
    assert_eq!(success(output)["storage_type"], "s3");
    let previous = fs::read_to_string(&config).unwrap();
    assert!(previous.contains("author = 'A Person <person@example.com>'"));

    let wrong_secret = "deliberately-wrong-key";
    let rejected = add(home.path(), &server.endpoint, wrong_secret);
    assert_redacted(&rejected);
    assert!(!String::from_utf8_lossy(&rejected.stderr).contains(wrong_secret));
    assert_eq!(error(&rejected)["data"]["code"], "storage_error");
    assert_eq!(fs::read_to_string(&config).unwrap(), previous);

    server.bucket.lock().unwrap().deny_read = true;
    let rejected = add(home.path(), &server.endpoint, SECRET_KEY);
    assert_redacted(&rejected);
    assert_eq!(error(&rejected)["data"]["code"], "storage_error");
    assert_eq!(fs::read_to_string(&config).unwrap(), previous);
}

#[test]
fn validates_the_remote_bucket_response_and_accepts_an_empty_bucket() {
    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    {
        let mut bucket = server.bucket.lock().unwrap();
        bucket.objects.clear();
        bucket.ordinary_http = true;
    }
    let rejected = add(home.path(), &server.endpoint, SECRET_KEY);
    assert_eq!(error(&rejected)["data"]["code"], "storage_error");
    assert!(!home.path().join(".gib").exists());

    server.bucket.lock().unwrap().ordinary_http = false;
    assert_eq!(
        success(add(home.path(), &server.endpoint, SECRET_KEY))["storage_type"],
        "s3"
    );
    assert!(server.bucket.lock().unwrap().objects.is_empty());
}

#[test]
fn lists_a_manually_authored_s3_entry_with_no_endpoint() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".gib/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(
        &config,
        format!(
            "[storage.Casa]\ntype = 's3'\nregion = '{REGION}'\nbucket = '{BUCKET}'\n\
             access_key = '{ACCESS_KEY}'\nsecret_key = '{SECRET_KEY}'\n"
        ),
    )
    .unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let output = gib(home.path(), "json")
        .args(["storage", "list"])
        .output()
        .unwrap();
    assert_redacted(&output);
    assert_eq!(
        success(output),
        json!([{"name": "casa", "storage_type": "s3", "region": REGION, "bucket": BUCKET}]),
    );
}

#[test]
fn rejects_a_missing_secret_or_credential_bearing_endpoint_without_probing() {
    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    let output = gib(home.path(), "json")
        .args([
            "storage",
            "add",
            "--name",
            "Casa",
            "--type",
            "s3",
            "--region",
            REGION,
            "--bucket",
            BUCKET,
            "--access-key",
            ACCESS_KEY,
            "--endpoint",
            &server.endpoint,
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        error(&output)["data"]["message"]
            .as_str()
            .unwrap()
            .contains("--secret-key")
    );
    assert_redacted(&output);

    let endpoint = server
        .endpoint
        .replacen("://", &format!("://user:{SECRET_KEY}@"), 1);
    let output = add(home.path(), &endpoint, SECRET_KEY);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        error(&output)["data"]["message"]
            .as_str()
            .unwrap()
            .contains("--endpoint")
    );
    assert_redacted(&output);
    assert!(server.bucket.lock().unwrap().requests.is_empty());
    assert!(!home.path().join(".gib").exists());
}

fn assert_redacted(output: &Output) {
    for stream in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(stream);
        assert!(!text.contains(ACCESS_KEY));
        assert!(!text.contains(SECRET_KEY));
    }
}

fn error(output: &Output) -> Value {
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let diagnostic: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(diagnostic["type"], "error");
    diagnostic
}

#[test]
fn refuses_backup_when_the_s3_endpoint_ignores_or_rejects_conditional_writes() {
    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    success(add(home.path(), &server.endpoint, SECRET_KEY));
    fs::create_dir(home.path().join("source")).unwrap();
    fs::write(home.path().join("source/report"), b"private source data").unwrap();

    for (behavior, message) in [
        (WriteConditions::Ignored, "winning conditional write"),
        (WriteConditions::Rejected, "HTTP 501"),
    ] {
        server.bucket.lock().unwrap().write_conditions = behavior;
        let output = s3_backup(home.path()).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_redacted(&output);
        let diagnostic = error(&output);
        assert_eq!(diagnostic["data"]["code"], "storage_publication_unverified");
        assert!(
            diagnostic["data"]["message"]
                .as_str()
                .unwrap()
                .contains(message),
            "{diagnostic}",
        );
    }

    let bucket = server.bucket.lock().unwrap();
    assert!(
        bucket
            .requests
            .iter()
            .any(|(method, target)| { method == "PUT" && target.contains("/.gib-probes/") })
    );
    assert_eq!(bucket.objects.values().collect::<Vec<_>>(), [b"keep me"]);
    assert!(
        !bucket
            .requests
            .iter()
            .any(|(method, target)| { method == "PUT" && target.contains("/work/") })
    );
}

fn s3_backup(home: &Path) -> Command {
    s3_backup_from(home, "source")
}

fn s3_backup_from(home: &Path, source: &str) -> Command {
    let mut command = gib(home, "json");
    command.args(["backup", "-s", "casa", "-k", "work", "-r", source]);
    command
}

#[test]
fn restores_full_and_selected_s3_snapshots_in_fresh_cli_processes() {
    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    success(add(home.path(), &server.endpoint, SECRET_KEY));
    let source = home.path().join("source");
    fs::create_dir_all(source.join("notes")).unwrap();
    fs::write(source.join("contents"), b"separate file").unwrap();
    fs::write(source.join("notes/report"), b"saved report\x00\xff").unwrap();

    let backup = success(s3_backup(home.path()).output().unwrap());
    let id = backup["snapshot_id"].as_str().unwrap();
    let requests_before_log = {
        let mut bucket = server.bucket.lock().unwrap();
        bucket.write_conditions = WriteConditions::Rejected;
        bucket.requests.len()
    };
    let inventory = success(
        gib(home.path(), "json")
            .args(["log", "--no-config", "-s", "casa", "-k", "work"])
            .output()
            .unwrap(),
    );
    assert_eq!(inventory.as_array().unwrap().len(), 1);
    assert_eq!(inventory[0]["snapshot_id"], id);
    assert_eq!(inventory[0]["logical_bytes"], 27);
    assert!(
        server.bucket.lock().unwrap().requests[requests_before_log..]
            .iter()
            .all(|(method, key)| {
                matches!(method.as_str(), "GET" | "HEAD")
                    && [".gib-repository", "generation-", "snapshot-"]
                        .iter()
                        .any(|name| key.contains(name))
            })
    );

    let full = success(s3_restore(home.path(), id, "full").output().unwrap());
    assert_eq!(full["snapshot_id"], id);
    assert_eq!(full["repository_id"], backup["repository_id"]);
    assert_eq!(
        fs::read(home.path().join("full/contents")).unwrap(),
        b"separate file"
    );
    assert_eq!(
        fs::read(home.path().join("full/notes/report")).unwrap(),
        b"saved report\x00\xff",
    );

    server.bucket.lock().unwrap().pack_ranges.clear();
    let selected = success(
        s3_restore(home.path(), "latest", "selected")
            .args(["--only", "notes/report"])
            .output()
            .unwrap(),
    );
    assert_eq!(selected["snapshot_id"], id);
    assert_eq!(selected["file_count"], 1);
    assert_eq!(
        fs::read(home.path().join("selected/notes/report")).unwrap(),
        b"saved report\x00\xff",
    );
    assert!(!home.path().join("selected/contents").exists());

    let bucket = server.bucket.lock().unwrap();
    let &[(start, end, complete_length)] = bucket.pack_ranges.as_slice() else {
        panic!("expected one pack range, got {:?}", bucket.pack_ranges);
    };
    assert!(start > 0 && start <= end && end < complete_length);
    assert!(
        !bucket
            .objects
            .keys()
            .any(|key| key.contains("/.gib-probes/"))
    );
}

fn s3_restore(home: &Path, reference: &str, target: &str) -> Command {
    let mut command = gib(home, "json");
    command.args([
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

#[test]
fn a_stale_s3_publication_preserves_the_previous_snapshot_and_the_winner() {
    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    success(add(home.path(), &server.endpoint, SECRET_KEY));
    fs::create_dir(home.path().join("source")).unwrap();
    let report = home.path().join("source/report");
    fs::write(&report, b"first version").unwrap();
    let first = success(s3_backup(home.path()).output().unwrap());
    let first_id = first["snapshot_id"].as_str().unwrap();

    fs::write(&report, b"stale candidate").unwrap();
    let (entered, resume) = server.hold_next_generation();
    let stale = s3_backup(home.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();

    let during = success(
        s3_restore(home.path(), "latest", "during")
            .output()
            .unwrap(),
    );
    assert_eq!(during["snapshot_id"], first_id);
    assert_eq!(
        fs::read(home.path().join("during/report")).unwrap(),
        b"first version"
    );

    fs::create_dir(home.path().join("other")).unwrap();
    fs::write(home.path().join("other/report"), b"winning version").unwrap();
    fs::write(home.path().join("other/winner-only"), b"separate source").unwrap();
    let winner = success(s3_backup_from(home.path(), "other").output().unwrap());
    resume.send(()).unwrap();
    let failed = stale.wait_with_output().unwrap();
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(error(&failed)["data"]["code"], "publication_conflict");

    let previous = success(
        s3_restore(home.path(), first_id, "previous")
            .output()
            .unwrap(),
    );
    assert_eq!(previous["snapshot_id"], first_id);
    assert_eq!(
        fs::read(home.path().join("previous/report")).unwrap(),
        b"first version"
    );
    let latest = success(
        s3_restore(home.path(), "latest", "latest")
            .output()
            .unwrap(),
    );
    assert_eq!(latest["snapshot_id"], winner["snapshot_id"]);
    assert_eq!(
        fs::read(home.path().join("latest/report")).unwrap(),
        b"winning version"
    );

    let diagnostic = error(&failed);
    let operation = diagnostic["data"]["operation_id"].as_str().unwrap();
    fs::write(&report, b"current losing source").unwrap();
    let resumed = success(s3_continue(home.path(), operation).output().unwrap());
    assert_eq!(resumed["operation_id"], operation);
    let latest = success(
        s3_restore(home.path(), "latest", "continued")
            .output()
            .unwrap(),
    );
    assert_eq!(latest["snapshot_id"], resumed["snapshot_id"]);
    assert_eq!(
        fs::read(home.path().join("continued/report")).unwrap(),
        b"current losing source"
    );
    assert!(!home.path().join("continued/winner-only").exists());
}

#[cfg(unix)]
#[test]
fn an_interrupted_cli_restore_finishes_the_current_file_and_preserves_the_next_one() {
    use rustix::process::{Pid, Signal, kill_process};

    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    success(add(home.path(), &server.endpoint, SECRET_KEY));
    let source = home.path().join("source");
    let target = home.path().join("target");
    fs::create_dir_all(source.join("directory")).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(source.join("a"), b"saved first").unwrap();
    fs::write(source.join("b"), b"saved second").unwrap();
    fs::write(target.join("a"), b"original first").unwrap();
    fs::write(target.join("b"), b"original second").unwrap();
    let saved = success(s3_backup(home.path()).output().unwrap());

    let (entered, release) = server.hold_next_pack_read();
    let child = s3_restore(home.path(), "latest", "target")
        .args(["--overwrite", "--progress"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    kill_process(
        Pid::from_raw(child.id().try_into().unwrap()).unwrap(),
        Signal::INT,
    )
    .unwrap();
    release.send(()).unwrap();

    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    let diagnostic: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(diagnostic["type"], "error");
    assert_eq!(diagnostic["data"]["code"], "restore_canceled");
    assert_eq!(diagnostic["data"]["snapshot_id"], saved["snapshot_id"]);
    assert_eq!(diagnostic["data"]["restored_paths"], json!(["a"]));
    assert_eq!(
        diagnostic["data"]["created_directories"],
        json!(["directory"])
    );
    assert_eq!(diagnostic["data"]["failures"], json!([]));
    let events: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let files: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "progress" && event["data"]["phase"] == "file")
        .map(|event| &event["data"]["path"])
        .collect();
    assert_eq!(files, [&json!("a")]);
    assert!(target.join("directory").is_dir());
    assert_eq!(fs::read(target.join("a")).unwrap(), b"saved first");
    assert_eq!(fs::read(target.join("b")).unwrap(), b"original second");
}

#[test]
fn declines_to_install_s3_pack_data_without_a_verified_range_and_checksum() {
    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    success(add(home.path(), &server.endpoint, SECRET_KEY));
    fs::create_dir(home.path().join("source")).unwrap();
    fs::write(home.path().join("source/report"), b"verified range bytes").unwrap();
    success(s3_backup(home.path()).output().unwrap());

    for (fault, code, message) in [
        (PackFault::IgnoredRange, "snapshot_io_error", "ignored"),
        (
            PackFault::MissingRange,
            "snapshot_io_error",
            "Content-Range",
        ),
        (PackFault::WrongStart, "snapshot_io_error", "Content-Range"),
        (PackFault::WrongEnd, "snapshot_io_error", "Content-Range"),
        (
            PackFault::InvalidTotal,
            "snapshot_io_error",
            "Content-Range",
        ),
        (PackFault::Truncated, "snapshot_io_error", "body length"),
        (PackFault::Overlong, "snapshot_io_error", "body length"),
        (
            PackFault::Corrupt,
            "snapshot_integrity_error",
            "checksum mismatch",
        ),
        (PackFault::Missing, "snapshot_io_error", "HTTP 404"),
    ] {
        server.bucket.lock().unwrap().pack_fault = fault;
        let output = s3_restore(home.path(), "latest", "failed-target")
            .args(["--only", "report"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{fault:?}, {output:?}");
        let diagnostic = error(&output);
        assert_eq!(diagnostic["data"]["code"], code, "{fault:?}");
        assert!(
            diagnostic["data"]["message"]
                .as_str()
                .unwrap()
                .contains(message),
            "{fault:?}, {diagnostic}",
        );
        assert!(
            !home.path().join("failed-target/report").exists(),
            "{fault:?}"
        );
    }
}

#[test]
fn refuses_to_publish_an_s3_backup_if_the_endpoint_cannot_restore_ranges() {
    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    server.bucket.lock().unwrap().ignore_probe_ranges = true;
    success(add(home.path(), &server.endpoint, SECRET_KEY));
    fs::create_dir(home.path().join("source")).unwrap();
    fs::write(home.path().join("source/report"), b"not yet backed up").unwrap();

    let output = s3_backup(home.path()).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let diagnostic = error(&output);
    assert_eq!(diagnostic["data"]["code"], "storage_publication_unverified");
    assert!(
        diagnostic["data"]["message"]
            .as_str()
            .unwrap()
            .contains("ignored the requested byte range")
    );
    assert_eq!(
        server
            .bucket
            .lock()
            .unwrap()
            .objects
            .values()
            .collect::<Vec<_>>(),
        [b"keep me"],
    );
}

#[test]
#[ignore = "requires an isolated S3-compatible fixture serving an empty bucket on loopback"]
fn backs_up_and_reopens_snapshots_on_a_real_s3_endpoint() {
    let address: std::net::SocketAddrV4 = std::env::var("GIB_TEST_S3_ADDR")
        .expect("set GIB_TEST_S3_ADDR to the disposable provider's IPv4 socket address")
        .parse()
        .unwrap();
    assert!(address.ip().is_loopback());
    let home = tempfile::tempdir().unwrap();
    success(add(home.path(), &format!("http://{address}"), SECRET_KEY));
    let source = home.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("other"), b"other file").unwrap();
    fs::write(source.join("report"), b"first report\x00\xff").unwrap();
    let first = success(s3_backup(home.path()).output().unwrap());

    fs::write(source.join("report"), b"second report\x00\xff").unwrap();
    let second = success(s3_backup(home.path()).output().unwrap());
    assert_ne!(first["snapshot_id"], second["snapshot_id"]);

    let first_id = first["snapshot_id"].as_str().unwrap();
    let previous = success(
        s3_restore(home.path(), first_id, "previous")
            .output()
            .unwrap(),
    );
    assert_eq!(previous["snapshot_id"], first_id);
    assert_eq!(
        fs::read(home.path().join("previous/report")).unwrap(),
        b"first report\x00\xff",
    );
    assert_eq!(
        fs::read(home.path().join("previous/other")).unwrap(),
        b"other file",
    );

    let latest = success(
        s3_restore(home.path(), "latest", "latest")
            .args(["--only", "report"])
            .output()
            .unwrap(),
    );
    assert_eq!(latest["snapshot_id"], second["snapshot_id"]);
    assert_eq!(
        fs::read(home.path().join("latest/report")).unwrap(),
        b"second report\x00\xff",
    );
    assert!(!home.path().join("latest/other").exists());
}

#[test]
fn refuses_to_initialize_over_legacy_s3_indexes() {
    let fixture = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    success(add(home.path(), &fixture.endpoint, SECRET_KEY));
    fs::create_dir(home.path().join("source")).unwrap();
    let expected = {
        let mut bucket = fixture.bucket.lock().unwrap();
        for name in ["backups", "chunks"] {
            bucket.objects.insert(
                format!("/s3/{BUCKET}/work/indexes/{name}"),
                format!("legacy {name}").into_bytes(),
            );
        }
        bucket.objects.clone()
    };

    let output = s3_backup(home.path()).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let diagnostic: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(diagnostic["data"]["code"], "legacy_repository");
    assert_eq!(fixture.bucket.lock().unwrap().objects, expected);
}

#[test]
fn a_second_attempt_at_an_active_s3_operation_is_busy() {
    use std::io::{BufRead, BufReader, Read};

    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    success(add(home.path(), &server.endpoint, SECRET_KEY));
    fs::create_dir(home.path().join("source")).unwrap();
    fs::write(home.path().join("source/report"), b"one publication").unwrap();
    let (entered, release) = server.hold_next_generation();
    let mut writer = s3_backup(home.path())
        .arg("--progress")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut progress = BufReader::new(writer.stdout.take().unwrap());
    let operation = progress
        .by_ref()
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
        .find(|event| event["data"]["phase"] == "publishing")
        .expect("backup reached publication")["data"]["operation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();

    let concurrent = s3_continue(home.path(), &operation).output().unwrap();
    release.send(()).unwrap();
    let mut completion = writer.wait_with_output().unwrap();
    completion.stdout = progress.lines().last().unwrap().unwrap().into_bytes();
    let committed = success(completion);

    assert_eq!(concurrent.status.code(), Some(1), "{concurrent:?}");
    assert_eq!(error(&concurrent)["data"]["code"], "backup_busy");
    assert_eq!(error(&concurrent)["data"]["operation_id"], operation);
    let replay = success(s3_continue(home.path(), &operation).output().unwrap());
    assert_eq!(replay["snapshot_id"], committed["snapshot_id"]);
}

fn s3_continue(home: &Path, operation: &str) -> Command {
    let mut command = gib(home, "json");
    command.args([
        "backup",
        "-s",
        "casa",
        "-k",
        "work",
        "--continue",
        operation,
    ]);
    command
}

#[test]
fn uncertain_s3_publication_replays_the_same_slot_when_the_old_request_arrives_late() {
    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    success(add(home.path(), &server.endpoint, SECRET_KEY));
    fs::create_dir(home.path().join("source")).unwrap();
    let report = home.path().join("source/report");
    fs::write(&report, b"before interrupted publication").unwrap();
    let previous = success(s3_backup(home.path()).output().unwrap());

    fs::write(&report, b"staged before disconnect").unwrap();
    server.bucket.lock().unwrap().generation_fault = s3::GenerationFault::DeliverLate;
    let uncertain = s3_backup(home.path()).output().unwrap();
    assert_eq!(uncertain.status.code(), Some(1), "{uncertain:?}");
    let diagnostic = error(&uncertain);
    assert_eq!(diagnostic["data"]["code"], "publication_uncertain");
    let operation = diagnostic["data"]["operation_id"].as_str().unwrap();

    let during = success(
        s3_restore(home.path(), "latest", "during")
            .output()
            .unwrap(),
    );
    assert_eq!(during["snapshot_id"], previous["snapshot_id"]);
    let pending = success(
        gib(home.path(), "json")
            .args(["backup", "pending", "-s", "casa", "-k", "work"])
            .output()
            .unwrap(),
    );
    assert_eq!(pending["entries"][0]["status"], "resumable");
    assert_eq!(pending["entries"][0]["operation_id"], operation);

    fs::write(&report, b"changed after disconnect").unwrap();
    let committed = success(s3_continue(home.path(), &operation[..12]).output().unwrap());
    assert_eq!(committed["operation_id"], operation);
    assert!(!server.deliver_late_generation());

    let newest = success(s3_backup(home.path()).output().unwrap());
    let replay = success(s3_continue(home.path(), operation).output().unwrap());
    assert_eq!(replay["snapshot_id"], committed["snapshot_id"]);
    assert_ne!(newest["snapshot_id"], committed["snapshot_id"]);
    let restored = success(
        s3_restore(
            home.path(),
            committed["snapshot_id"].as_str().unwrap(),
            "restored",
        )
        .output()
        .unwrap(),
    );
    assert_eq!(restored["snapshot_id"], committed["snapshot_id"]);
    assert_eq!(
        fs::read(home.path().join("restored/report")).unwrap(),
        b"staged before disconnect"
    );
}

#[cfg(unix)]
#[test]
fn s3_publication_confirms_a_lost_acknowledgement_even_after_interrupt() {
    use rustix::process::{Pid, Signal, kill_process};

    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    success(add(home.path(), &server.endpoint, SECRET_KEY));
    fs::create_dir(home.path().join("source")).unwrap();
    fs::write(home.path().join("source/report"), b"commit survives SIGINT").unwrap();

    let (entered, release) = server.hold_next_generation();
    server.bucket.lock().unwrap().generation_fault = s3::GenerationFault::LoseAcknowledgement;
    let writer = s3_backup(home.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    kill_process(
        Pid::from_raw(writer.id().try_into().unwrap()).unwrap(),
        Signal::INT,
    )
    .unwrap();
    release.send(()).unwrap();
    let committed = success(writer.wait_with_output().unwrap());
    let operation = committed["operation_id"].as_str().unwrap();
    let replay = success(s3_continue(home.path(), operation).output().unwrap());
    assert_eq!(replay["snapshot_id"], committed["snapshot_id"]);
    let latest = success(
        s3_restore(home.path(), "latest", "latest")
            .output()
            .unwrap(),
    );
    assert_eq!(latest["snapshot_id"], committed["snapshot_id"]);
    assert_eq!(
        fs::read(home.path().join("latest/report")).unwrap(),
        b"commit survives SIGINT"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_s3_pending_backup_continues_after_its_same_host_process_is_killed() {
    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    success(add(home.path(), &server.endpoint, SECRET_KEY));
    fs::create_dir(home.path().join("source")).unwrap();
    fs::write(
        home.path().join("source/report"),
        b"staged by killed worker",
    )
    .unwrap();
    let (entered, release) = server.hold_next_generation();
    let mut writer = s3_backup(home.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    let pending = || {
        success(
            gib(home.path(), "json")
                .args(["backup", "pending", "-s", "casa", "-k", "work"])
                .output()
                .unwrap(),
        )
    };
    let active = pending();
    assert_eq!(active["entries"][0]["status"], "active");
    let operation = active["entries"][0]["operation_id"].as_str().unwrap();
    writer.kill().unwrap();
    assert!(!writer.wait().unwrap().success());
    assert_eq!(pending()["entries"][0]["status"], "resumable");

    let resumed = success(s3_continue(home.path(), operation).output().unwrap());
    release.send(()).unwrap();
    assert_eq!(resumed["operation_id"], operation);
    let restored = success(
        s3_restore(home.path(), "latest", "restored")
            .output()
            .unwrap(),
    );
    assert_eq!(restored["snapshot_id"], resumed["snapshot_id"]);
    assert_eq!(
        fs::read(home.path().join("restored/report")).unwrap(),
        b"staged by killed worker"
    );
    assert_eq!(pending()["entries"], json!([]));
}

#[test]
fn a_failed_s3_cleanup_preserves_success_and_a_recheck_cleans_the_checkpoint() {
    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    success(add(home.path(), &server.endpoint, SECRET_KEY));
    fs::create_dir(home.path().join("source")).unwrap();
    fs::write(home.path().join("source/report"), b"already committed").unwrap();
    server.bucket.lock().unwrap().deny_pending_removal = true;
    let output = s3_backup(home.path()).output().unwrap();
    assert!(String::from_utf8_lossy(&output.stderr).contains("pending_cleanup_failed"));
    let committed = success(output);
    let operation = committed["operation_id"].as_str().unwrap();

    let pending = success(
        gib(home.path(), "json")
            .args(["backup", "pending", "-s", "casa", "-k", "work"])
            .output()
            .unwrap(),
    );
    assert_eq!(pending["entries"], json!([]));

    server.bucket.lock().unwrap().deny_pending_removal = false;
    let replay = s3_continue(home.path(), operation).output().unwrap();
    assert!(replay.stderr.is_empty(), "{replay:?}");
    assert_eq!(success(replay)["snapshot_id"], committed["snapshot_id"]);
    assert!(
        !server
            .bucket
            .lock()
            .unwrap()
            .objects
            .keys()
            .any(|key| key.contains("/pending/") || key.contains("/pending-work/"))
    );
}

#[test]
fn a_second_s3_process_can_recover_a_confirmed_commit_while_cleanup_is_blocked() {
    use std::time::Instant;

    let server = S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    success(add(home.path(), &server.endpoint, SECRET_KEY));
    fs::create_dir(home.path().join("source")).unwrap();
    fs::write(
        home.path().join("source/report"),
        b"confirmed after lost response",
    )
    .unwrap();
    server.bucket.lock().unwrap().generation_fault = s3::GenerationFault::LoseAcknowledgement;
    let (entered, release) = server.hold_next_pending_removal();
    let writer = s3_backup(home.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    let operation = loop {
        let bucket = server.bucket.lock().unwrap();
        if bucket.objects.keys().any(|key| key.contains("/release-")) {
            break bucket
                .objects
                .keys()
                .find_map(|key| {
                    key.split_once("/publication-intents/")
                        .map(|(_, operation)| operation.to_owned())
                })
                .unwrap();
        }
        if Instant::now() >= deadline {
            drop(bucket);
            release.send(()).unwrap();
            let _ = writer.wait_with_output();
            panic!("the confirmed commit did not release ownership while cleanup was blocked");
        }
        drop(bucket);
        std::thread::sleep(Duration::from_millis(10));
    };
    let recovered = s3_continue(home.path(), &operation).output().unwrap();
    release.send(()).unwrap();
    let original = writer.wait_with_output().unwrap();
    assert!(original.stderr.is_empty(), "{original:?}");
    assert!(recovered.stderr.is_empty(), "{recovered:?}");
    assert_eq!(
        success(recovered)["snapshot_id"],
        success(original)["snapshot_id"]
    );
    let bucket = server.bucket.lock().unwrap();
    assert_eq!(
        bucket
            .objects
            .keys()
            .filter(|key| key.contains("/generation-"))
            .count(),
        1
    );
    assert!(
        bucket
            .objects
            .keys()
            .all(|key| !key.contains("/pending/") && !key.contains("/pending-work/"))
    );
}
