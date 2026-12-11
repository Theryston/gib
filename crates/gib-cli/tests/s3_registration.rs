#[path = "../../gib-core/tests/support/s3.rs"]
mod s3;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

use s3::{ACCESS_KEY, BUCKET, REGION, S3Fixture, SECRET_KEY};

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
