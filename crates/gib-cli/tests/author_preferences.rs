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

    // Limit the new file to zero bytes while leaving the old file readable.
    let error = Command::new("sh")
        .current_dir(home.path())
        .env("HOME", home.path())
        .args([
            "-c",
            "ulimit -f 0 && trap '' XFSZ && exec \"$@\"",
            "sh",
            env!("CARGO_BIN_EXE_gib"),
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
