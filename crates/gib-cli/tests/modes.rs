use std::process::{Command, Output};

use serde_json::Value;

#[test]
fn storage_dashboard_rejects_json_and_lists_the_script_commands() {
    for arguments in [["storage", "--mode=json"], ["--mode=json", "storage"]] {
        let output = gib(&arguments);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        let message = error["data"]["message"].as_str().unwrap();
        assert!(message.contains("interactive dashboard"));
        for command in ["gib storage list", "gib storage add", "gib storage remove"] {
            assert!(message.contains(command));
        }
    }
}

#[test]
fn storage_dashboard_requires_a_terminal() {
    let output = gib(&["storage"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires an interactive terminal"));
}

#[test]
fn json_help_is_a_single_object_on_stdout() {
    let output = gib(&["--mode", "json", "--help"]);

    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["type"], "help");
    assert!(
        response["data"]["text"]
            .as_str()
            .unwrap()
            .contains("Usage:")
    );
}

#[test]
fn help_subcommand_accepts_json_mode_after_help() {
    for arguments in [
        ["help", "config", "--mode=json"].as_slice(),
        ["help", "--mode", "json", "config"].as_slice(),
    ] {
        let output = gib(arguments);

        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["type"], "help");
        let text = response["data"]["text"].as_str().unwrap();
        assert!(text.contains("Usage: gib config"), "{text:?}");
        assert!(text.contains("--author"), "{text:?}");
    }
}

#[test]
fn json_version_is_a_single_object_on_stdout() {
    let output = gib(&["--version", "--mode=json"]);

    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["type"], "version");
    assert_eq!(
        response["data"]["text"].as_str().unwrap().trim(),
        concat!("gib ", env!("CARGO_PKG_VERSION")),
    );
}

#[test]
fn json_reports_an_unknown_argument_even_before_the_mode_option() {
    let output = gib(&["--unknown", "--mode", "json"]);

    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let response: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(response["type"], "error");
    assert_eq!(response["data"]["code"], "cli_error");
    let message = response["data"]["message"].as_str().unwrap();
    assert!(message.contains("--unknown"), "{message:?}");
    assert!(!message.contains('\x1b'), "{message:?}");
}

#[test]
fn interactive_mode_displays_plain_help_version_and_argument_errors() {
    let help = gib(&["--help"]);
    assert!(help.status.success(), "{help:?}");
    assert!(help.stderr.is_empty(), "{help:?}");
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(text.contains("Usage:"), "{text:?}");
    assert!(text.contains("--mode"), "{text:?}");

    let version = gib(&["--mode=interactive", "--version"]);
    assert!(version.status.success(), "{version:?}");
    assert!(version.stderr.is_empty(), "{version:?}");
    assert_eq!(
        String::from_utf8(version.stdout).unwrap().trim(),
        concat!("gib ", env!("CARGO_PKG_VERSION")),
    );

    let error = Command::new(env!("CARGO_BIN_EXE_gib"))
        .env_remove("NO_COLOR")
        .env("CLICOLOR_FORCE", "1")
        .args(["--mode", "invalid"])
        .output()
        .unwrap();
    assert!(!error.status.success(), "{error:?}");
    assert!(error.stdout.is_empty(), "{error:?}");
    let text = String::from_utf8(error.stderr).unwrap();
    assert!(text.starts_with("error:"), "{text:?}");
    assert!(text.contains("invalid"), "{text:?}");
    assert!(!text.contains('\x1b'), "{text:?}");
}

#[test]
fn json_mode_reports_a_missing_mode_value() {
    let output = gib(&["--mode=json", "--mode"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let response: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(response["type"], "error");
    let message = response["data"]["message"].as_str().unwrap();
    assert!(message.contains("a value is required"), "{message:?}");
}

#[test]
fn the_first_valid_mode_presents_errors_for_invalid_mode_declarations() {
    for arguments in [
        ["--mode", "--mode", "json", "whoami"],
        ["--mode=unknown", "--mode", "json", "whoami"],
    ] {
        let output = gib(&arguments);

        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let response: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(response["type"], "error");
        assert_eq!(response["data"]["code"], "cli_error");
        let message = response["data"]["message"].as_str().unwrap();
        assert!(message.contains("--mode"), "{message:?}");
    }
}

#[test]
fn the_first_mode_presents_the_conflicting_mode_error() {
    let output = gib(&["--mode=interactive", "--mode=json"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(text.starts_with("error:"), "{text:?}");
    assert!(text.contains("cannot be used multiple times"), "{text:?}");
}

#[test]
fn help_does_not_allow_a_second_mode_declaration() {
    let output = gib(&["--mode=json", "--help", "--mode", "interactive"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let response: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(response["type"], "error");
    let message = response["data"]["message"].as_str().unwrap();
    assert!(
        message.contains("cannot be used multiple times"),
        "{message:?}"
    );
}

#[test]
fn mode_selection_stops_at_the_end_of_options_marker() {
    let output = gib(&["--", "--mode=json"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(text.starts_with("error:"), "{text:?}");
    assert!(text.contains("--mode=json"), "{text:?}");
}

#[test]
fn interactive_config_requires_an_author_without_a_terminal() {
    let output = Command::new(env!("CARGO_BIN_EXE_gib"))
        .env_remove("NO_COLOR")
        .env("CLICOLOR_FORCE", "1")
        .arg("config")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(text.contains("Usage: gib config --author"), "{text:?}");
    assert!(!text.contains('\x1b'), "{text:?}");
}

fn gib(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gib"))
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap()
}
