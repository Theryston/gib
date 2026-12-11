use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

#[test]
fn saves_with_the_alias_and_reads_the_author_from_another_directory() {
    let home = tempfile::tempdir().unwrap();
    let first_directory = tempfile::tempdir().unwrap();
    let second_directory = tempfile::tempdir().unwrap();
    let author = "Zoë D'Ávila <zoe+gib@example.com>";
    let input = format!("  {author}  ");
    let config_path = home.path().join(".gib/config.toml");

    let set = gib(home.path(), first_directory.path())
        .args(["config", "-a", &input, "--mode=json"])
        .output()
        .unwrap();
    assert_eq!(
        success_data(set),
        json!({ "author": author, "path": config_path })
    );
    assert!(config_path.is_file());

    let get = gib(home.path(), second_directory.path())
        .args(["--mode", "json", "whoami"])
        .output()
        .unwrap();
    assert_eq!(success_data(get), json!({ "author": author }));
}

fn gib(home: &Path, cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gib"));
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("NO_COLOR", "1")
        .current_dir(cwd)
        .stdin(Stdio::null());
    command
}

fn success_data(output: Output) -> Value {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["type"], "output");
    response["data"].clone()
}

#[test]
fn replacing_the_author_preserves_other_settings_and_comments() {
    let home = tempfile::tempdir().unwrap();
    let path = write_config(
        home.path(),
        concat!(
            "# User preferences\n",
            "author = 'Former Author <former@example.com>' # Display name and address\n",
            "color = false\n",
            "\n[custom]\n",
            "paths = ['a', 'b']\n",
        ),
    );
    let author = "New Author <new@example.com>";
    let result = gib(home.path(), home.path())
        .args(["config", "--author", author])
        .output()
        .unwrap();

    assert!(result.status.success(), "{result:?}");
    assert!(result.stderr.is_empty(), "{result:?}");
    assert!(String::from_utf8(result.stdout).unwrap().contains(author));
    let config = std::fs::read_to_string(path).unwrap();
    assert!(config.contains("# User preferences\n"), "{config:?}");
    assert!(
        config.contains("# Display name and address\n"),
        "{config:?}"
    );
    assert!(config.contains("color = false\n"), "{config:?}");
    assert!(
        config.contains("[custom]\npaths = ['a', 'b']\n"),
        "{config:?}"
    );

    let query = gib(home.path(), home.path())
        .arg("whoami")
        .output()
        .unwrap();
    assert!(query.status.success(), "{query:?}");
    assert!(query.stderr.is_empty(), "{query:?}");
    assert_eq!(String::from_utf8(query.stdout).unwrap().trim(), author);
}

#[test]
fn invalid_input_leaves_the_existing_author_intact() {
    let home = tempfile::tempdir().unwrap();
    let existing = "author = 'Former Author <former@example.com>'\n";
    let path = write_config(home.path(), existing);

    let error = gib(home.path(), home.path())
        .args(["config", "--author", "Invalid <email>", "--mode=json"])
        .output()
        .unwrap();

    assert_eq!(error.status.code(), Some(2), "{error:?}");
    let message = error_message(error, "cli_error");
    assert!(message.contains("--author"), "{message:?}");
    assert!(message.contains("email address"), "{message:?}");
    assert_eq!(std::fs::read_to_string(path).unwrap(), existing);
}

#[test]
fn json_requires_an_explicit_author() {
    let home = tempfile::tempdir().unwrap();
    let error = gib(home.path(), home.path())
        .args(["--mode=json", "config"])
        .output()
        .unwrap();

    assert_eq!(error.status.code(), Some(2), "{error:?}");
    let message = error_message(error, "cli_error");
    assert!(message.contains("Usage:"), "{message:?}");
    assert!(message.contains("--author"), "{message:?}");
    assert!(!home.path().join(".gib").exists());
}

#[test]
fn a_valid_config_without_an_author_reports_an_unset_preference() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "[custom]\nauthor = 'This is a nested key'\n");
    let output = gib(home.path(), home.path())
        .args(["whoami", "--mode=json"])
        .output()
        .unwrap();
    assert_eq!(success_data(output), json!({ "author": null }));

    let output = gib(home.path(), home.path())
        .arg("whoami")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let message = String::from_utf8(output.stdout).unwrap();
    assert!(message.contains("unset"), "{message:?}");
    assert!(message.contains("gib config --author"), "{message:?}");
}

#[test]
fn whoami_preserves_the_stored_author_spelling() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "author = '  Ada<ada@example.com>  '\n");

    let output = gib(home.path(), home.path())
        .args(["whoami", "--mode=json"])
        .output()
        .unwrap();
    assert_eq!(
        success_data(output),
        json!({ "author": "  Ada<ada@example.com>  " })
    );
}

#[test]
fn missing_preferences_tell_the_user_how_to_set_an_author() {
    let home = tempfile::tempdir().unwrap();
    let output = gib(home.path(), home.path())
        .args(["whoami", "--mode=json"])
        .output()
        .unwrap();

    let message = error_message(output, "preferences_error");
    assert!(message.contains("gib config --author"), "{message:?}");
    assert!(!home.path().join(".gib").exists());
}

#[test]
fn malformed_toml_is_reported_and_never_replaced() {
    let home = tempfile::tempdir().unwrap();
    let existing = "invalid = [\n";
    let path = write_config(home.path(), existing);

    for arguments in [
        ["whoami"].as_slice(),
        ["config", "--author", "New Author <new@example.com>"].as_slice(),
    ] {
        let output = gib(home.path(), home.path())
            .args(arguments)
            .arg("--mode=json")
            .output()
            .unwrap();

        let message = error_message(output, "preferences_error");
        assert!(message.contains(path.to_str().unwrap()), "{message:?}");
        assert!(message.contains("parse"), "{message:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), existing);
    }
}

#[test]
fn invalid_configured_authors_report_the_path_and_cause() {
    let home = tempfile::tempdir().unwrap();

    for (contents, cause) in [
        ("author = true\n", "expected a TOML string"),
        ("author = 'Invalid User <invalid>'\n", "email address"),
    ] {
        let path = write_config(home.path(), contents);
        let output = gib(home.path(), home.path())
            .args(["whoami", "--mode=json"])
            .output()
            .unwrap();

        let message = error_message(output, "preferences_error");
        assert!(message.contains(path.to_str().unwrap()), "{message:?}");
        assert!(message.contains(cause), "{message:?}");
    }
}

#[test]
fn a_read_failure_identifies_the_preference_path() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(".gib/config.toml");
    std::fs::create_dir_all(&path).unwrap();

    let output = gib(home.path(), home.path())
        .args(["whoami", "--mode=json"])
        .output()
        .unwrap();

    let message = error_message(output, "preferences_error");
    assert!(message.contains(path.to_str().unwrap()), "{message:?}");
    assert!(message.contains("expected a regular file"), "{message:?}");
}

#[cfg(unix)]
#[test]
fn a_failed_write_leaves_the_existing_preference_file_intact() {
    let home = tempfile::tempdir().unwrap();
    let existing = "author = 'Former Author <former@example.com>'\n";
    let path = write_config(home.path(), existing);

    let error = gib_with_zero_file_size_limit(home.path())
        .args([
            "config",
            "--author",
            "New Author <new@example.com>",
            "--mode=json",
        ])
        .output()
        .unwrap();

    let message = error_message(error, "preferences_error");
    assert!(message.contains(path.to_str().unwrap()), "{message:?}");
    assert!(message.contains("write"), "{message:?}");
    assert_eq!(std::fs::read_to_string(path).unwrap(), existing);
}

#[cfg(unix)]
fn gib_with_zero_file_size_limit(home: &Path) -> Command {
    let mut command = Command::new("sh");
    command
        .current_dir(home)
        .env("HOME", home)
        .env("LC_ALL", "C")
        .args([
            "-c",
            "ulimit -f 0 && trap '' XFSZ && exec \"$@\"",
            "sh",
            env!("CARGO_BIN_EXE_gib"),
        ]);
    command
}

fn write_config(home: &Path, contents: &str) -> std::path::PathBuf {
    let directory = home.join(".gib");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("config.toml");
    std::fs::write(&path, contents).unwrap();
    path
}

fn error_message(output: Output, code: &str) -> String {
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let response: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(response["type"], "error");
    assert_eq!(response["data"]["code"], code);
    response["data"]["message"].as_str().unwrap().to_owned()
}

#[test]
fn whoami_migrates_an_author_written_by_gib_0_0_47() {
    // Both fixtures were produced by 0.0.47 with gib config --author.
    for (legacy, author) in [
        (
            include_bytes!("fixtures/v0.0.47-custom.msgpack").as_slice(),
            "Legacy Writer <legacy@example.com>",
        ),
        (
            include_bytes!("fixtures/v0.0.47-address-literal.msgpack").as_slice(),
            "Local Author <help@[192.0.2.1]>",
        ),
    ] {
        let home = tempfile::tempdir().unwrap();
        let legacy_path = write_legacy_config(home.path(), legacy);
        let toml_path = home.path().join(".gib/config.toml");

        let output = gib(home.path(), home.path())
            .args(["whoami", "--mode=json"])
            .output()
            .unwrap();

        assert_eq!(success_data(output), json!({ "author": author }));
        assert!(toml_path.is_file());
        assert_eq!(std::fs::read(legacy_path).unwrap(), legacy);
    }
}

fn write_legacy_config(home: &Path, contents: &[u8]) -> std::path::PathBuf {
    let directory = home.join(".gib");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("config.msgpack");
    std::fs::write(&path, contents).unwrap();
    path
}

#[test]
fn legacy_preferences_with_trailing_bytes_are_reported_as_malformed() {
    let home = tempfile::tempdir().unwrap();
    let mut contents = include_bytes!("fixtures/v0.0.47-custom.msgpack").to_vec();
    contents.push(0xc0);
    let legacy_path = write_legacy_config(home.path(), &contents);

    let output = gib(home.path(), home.path())
        .args(["whoami", "--mode=json"])
        .output()
        .unwrap();

    let message = error_message(output, "preferences_error");
    assert!(
        message.contains(legacy_path.to_str().unwrap()),
        "{message:?}"
    );
    assert!(message.contains("trailing"), "{message:?}");
    assert!(!home.path().join(".gib/config.toml").exists());
    assert_eq!(std::fs::read(legacy_path).unwrap(), contents);
}

#[cfg(target_os = "linux")]
#[test]
fn a_concurrent_explicit_author_takes_precedence_over_migration() {
    assert_concurrent_explicit_author_wins(include_bytes!("fixtures/v0.0.47-custom.msgpack"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_concurrent_toml_also_takes_precedence_over_a_legacy_decode_failure() {
    assert_concurrent_explicit_author_wins(&[0xc1]);
}

#[cfg(target_os = "linux")]
fn assert_concurrent_explicit_author_wins(legacy: &[u8]) {
    use std::fs::OpenOptions;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::thread;
    use std::time::{Duration, Instant};

    let home = tempfile::tempdir().unwrap();
    let legacy_path = write_legacy_config(home.path(), legacy);
    let legacy_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&legacy_path)
        .unwrap();
    let fcntl = |operation, argument: libc::c_int| {
        // The file descriptor stays open and these operations take integer arguments.
        let result = unsafe { libc::fcntl(legacy_file.as_raw_fd(), operation, argument) };
        assert_ne!(result, -1, "fcntl failed: {}", io::Error::last_os_error());
        result
    };

    // A Linux write lease blocks whoami's open after it has found the TOML absent.
    // Clear the lease's signal recipient so the test can poll for the blocked open.
    fcntl(libc::F_SETLEASE, libc::F_WRLCK);
    fcntl(libc::F_SETOWN, 0);
    let mut migration = gib(home.path(), home.path())
        .args(["whoami", "--mode=json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    // A waiting reader requests a downgrade to a read lease.
    let blocked = loop {
        if fcntl(libc::F_GETLEASE, 0) == libc::F_RDLCK {
            break true;
        }
        if migration.try_wait().unwrap().is_some() || Instant::now() >= deadline {
            break false;
        }
        thread::sleep(Duration::from_millis(1));
    };
    let explicit_author = "Explicit Writer <explicit@example.com>";
    let explicit = blocked.then(|| {
        gib(home.path(), home.path())
            .args(["config", "--author", explicit_author, "--mode=json"])
            .output()
    });
    fcntl(libc::F_SETLEASE, libc::F_UNLCK);
    let migrated = migration.wait_with_output().unwrap();

    let explicit = explicit
        .expect("whoami never waited to read config.msgpack")
        .unwrap();
    assert_eq!(success_data(explicit)["author"], explicit_author);
    assert_eq!(success_data(migrated), json!({ "author": explicit_author }));
    let subsequent = gib(home.path(), home.path())
        .args(["whoami", "--mode=json"])
        .output()
        .unwrap();
    assert_eq!(
        success_data(subsequent),
        json!({ "author": explicit_author })
    );
    assert_eq!(std::fs::read(legacy_path).unwrap(), legacy);
}

#[test]
fn whoami_preserves_the_legacy_anonymous_author_and_reuses_the_toml() {
    let home = tempfile::tempdir().unwrap();
    // Produced by 0.0.47 with gib setup --no-recursive.
    let legacy = include_bytes!("fixtures/v0.0.47-anonymous.msgpack");
    let legacy_path = write_legacy_config(home.path(), legacy);
    let toml_path = home.path().join(".gib/config.toml");
    let author = "anonymous <anonymous@trygib.org>";

    let output = gib(home.path(), home.path())
        .arg("whoami")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), author);
    let migrated = std::fs::read(&toml_path).unwrap();
    assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy);

    std::fs::write(&legacy_path, [0xc1]).unwrap();
    let later = gib(home.path(), home.path())
        .args(["whoami", "--mode=json"])
        .output()
        .unwrap();
    assert_eq!(success_data(later), json!({ "author": author }));
    assert_eq!(std::fs::read(toml_path).unwrap(), migrated);
}

#[test]
fn existing_toml_takes_precedence_over_a_valid_legacy_author() {
    let home = tempfile::tempdir().unwrap();
    let legacy = include_bytes!("fixtures/v0.0.47-custom.msgpack");
    let legacy_path = write_legacy_config(home.path(), legacy);
    let current_author = "Current Writer <current@example.com>";

    for (toml, expected_author) in [
        (
            "author = 'Current Writer <current@example.com>'\n",
            json!(current_author),
        ),
        ("color = false\n", Value::Null),
    ] {
        let toml_path = write_config(home.path(), toml);
        let output = gib(home.path(), home.path())
            .args(["whoami", "--mode=json"])
            .output()
            .unwrap();
        assert_eq!(success_data(output), json!({ "author": expected_author }));
        assert_eq!(std::fs::read_to_string(toml_path).unwrap(), toml);
    }

    for (toml, cause) in [
        ("author = [\n", "parse"),
        ("author = 'Invalid <email>'\n", "email address"),
    ] {
        let toml_path = write_config(home.path(), toml);
        let output = gib(home.path(), home.path())
            .args(["whoami", "--mode=json"])
            .output()
            .unwrap();
        let message = error_message(output, "preferences_error");
        assert!(message.contains(toml_path.to_str().unwrap()), "{message:?}");
        assert!(message.contains(cause), "{message:?}");
        assert_eq!(std::fs::read_to_string(toml_path).unwrap(), toml);
    }
    assert_eq!(std::fs::read(legacy_path).unwrap(), legacy);
}

#[test]
fn legacy_preferences_report_decode_and_author_validation_errors() {
    let home = tempfile::tempdir().unwrap();

    for (contents, cause) in [
        (b"\x91\xd9\x04abc".as_slice(), "unexpected end of file"),
        (b"\x91\xa9not valid".as_slice(), "Name <email>"),
    ] {
        let legacy_path = write_legacy_config(home.path(), contents);
        let output = gib(home.path(), home.path())
            .args(["whoami", "--mode=json"])
            .output()
            .unwrap();
        let message = error_message(output, "preferences_error");
        assert!(
            message.contains(legacy_path.to_str().unwrap()),
            "{message:?}"
        );
        assert!(message.contains(cause), "{message:?}");
        assert!(!home.path().join(".gib/config.toml").exists());
        assert_eq!(std::fs::read(legacy_path).unwrap(), contents);
    }
}

#[test]
fn an_unreadable_legacy_preference_reports_the_path_and_cause() {
    let home = tempfile::tempdir().unwrap();
    let legacy_path = home.path().join(".gib/config.msgpack");
    std::fs::create_dir_all(&legacy_path).unwrap();

    let output = gib(home.path(), home.path())
        .arg("whoami")
        .output()
        .unwrap();

    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(
        message.contains(legacy_path.to_str().unwrap()),
        "{message:?}"
    );
    assert!(message.contains("expected a regular file"), "{message:?}");
    assert!(!home.path().join(".gib/config.toml").exists());
}

#[cfg(unix)]
#[test]
fn a_failed_migration_write_leaves_no_partial_preference_file() {
    let home = tempfile::tempdir().unwrap();
    let legacy = include_bytes!("fixtures/v0.0.47-custom.msgpack");
    let legacy_path = write_legacy_config(home.path(), legacy);
    let toml_path = home.path().join(".gib/config.toml");

    let output = gib_with_zero_file_size_limit(home.path())
        .args(["whoami", "--mode=json"])
        .output()
        .unwrap();

    let message = error_message(output, "preferences_error");
    assert!(message.contains(toml_path.to_str().unwrap()), "{message:?}");
    assert!(message.contains("File too large"), "{message:?}");
    assert_eq!(std::fs::read(legacy_path).unwrap(), legacy);
    assert_eq!(
        std::fs::read_dir(home.path().join(".gib")).unwrap().count(),
        1
    );
}
