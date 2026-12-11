use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

#[test]
fn registers_a_relative_local_path_without_touching_the_destination() {
    let home = tempfile::tempdir().unwrap();
    let destination = home.path().join("backups");
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("existing"), "original data").unwrap();

    let output = gib(home.path())
        .args([
            "storage", "add", "--name", "Casa", "--type", "local", "--path", "backups",
        ])
        .output()
        .unwrap();

    assert!(output.stderr.is_empty(), "{output:?}");
    let result = success(output);
    assert_eq!(
        result,
        json!({"name": "casa", "storage_type": "local", "path": destination})
    );
    let config = fs::read_to_string(home.path().join(".gib/config.toml")).unwrap();
    let config = config.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(config["storage"]["casa"]["type"].as_str(), Some("local"));
    assert_eq!(
        config["storage"]["casa"]["path"].as_str(),
        destination.to_str()
    );
    assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
    assert_eq!(
        fs::read_to_string(destination.join("existing")).unwrap(),
        "original data"
    );
}

#[test]
fn creates_a_nested_local_path_from_home_for_a_flag_invocation() {
    let home = tempfile::tempdir().unwrap();
    let destination = home.path().join("Missing folder").join("révisions");
    let output = add(home.path(), "Casa", "~/Missing folder/révisions");
    assert_eq!(success(output)["path"], json!(destination));
    assert!(destination.is_dir());
    assert!(fs::read_dir(destination).unwrap().next().is_none());
}

#[cfg(unix)]
#[test]
fn local_registration_requires_directory_search_access_and_can_run_without_write_access() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let destination = home.path().join("backups");
    fs::create_dir(&destination).unwrap();

    if !rustix::process::geteuid().is_root() {
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o400)).unwrap();
        let output = add(home.path(), "Casa", "backups");
        assert!(
            errors(&output)[0]["data"]["message"]
                .as_str()
                .unwrap()
                .contains("could not prepare the Local directory")
        );
        assert!(!home.path().join(".gib").exists());
    }

    fs::set_permissions(&destination, fs::Permissions::from_mode(0o500)).unwrap();
    let output = add(home.path(), "Casa", "backups");
    assert_eq!(success(output)["path"], json!(destination));
    assert!(fs::read_dir(&destination).unwrap().next().is_none());
    fs::set_permissions(&destination, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn accepts_the_legacy_local_short_flags() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join("backups")).unwrap();
    let add = gib(home.path())
        .args(["storage", "add", "-nCasa", "-t", "local", "-p=backups"])
        .output()
        .unwrap();
    assert_eq!(success(add)["name"], "casa");
    let remove = gib(home.path())
        .args(["storage", "remove", "-n", "CASA"])
        .output()
        .unwrap();
    assert_eq!(success(remove)["removed"], true);
}

#[test]
fn lists_manual_and_added_registrations_in_order_and_removes_offline() {
    let home = tempfile::tempdir().unwrap();
    let destination = home.path().join("backups");
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("existing"), "original data").unwrap();

    let list = || success(gib(home.path()).args(["storage", "list"]).output().unwrap());
    assert_eq!(list(), json!([]));
    assert!(!home.path().join(".gib").exists());

    let config = write_config(
        home.path(),
        &format!(
            "# Personal preferences\nauthor = 'Former Author <former@example.com>'\n\
        [storage.Zebra]\ntype = 'local'\npath = {destination:?}\n\
        [unrelated]\nvalue = 'keep me'\n"
        ),
    );
    assert_eq!(
        success(add(home.path(), "a_Root-3", "backups")),
        json!({
            "name": "a_root-3", "storage_type": "local", "path": destination,
        })
    );
    assert_eq!(
        list(),
        json!([
            {"name": "a_root-3", "storage_type": "local", "path": destination},
            {"name": "zebra", "storage_type": "local", "path": destination},
        ])
    );

    let moved = home.path().join("offline");
    fs::rename(&destination, &moved).unwrap();
    assert_eq!(list().as_array().unwrap().len(), 2);
    let remove = |name| {
        gib(home.path())
            .args(["storage", "remove", "--name", name])
            .output()
            .unwrap()
    };
    assert_eq!(
        success(remove("ZEBRA")),
        json!({"name": "zebra", "removed": true})
    );
    let diagnostic = errors(&remove("zebra"));
    assert!(
        diagnostic[0]["data"]["message"]
            .as_str()
            .unwrap()
            .contains("not registered")
    );
    assert_eq!(
        success(remove("a_ROOT-3")),
        json!({"name": "a_root-3", "removed": true})
    );
    assert_eq!(list(), json!([]));
    let diagnostic = errors(&remove("zebra"));
    assert_eq!(diagnostic[0]["type"], "error");
    assert_eq!(diagnostic[0]["data"]["code"], "storage_error");
    assert!(
        diagnostic[0]["data"]["message"]
            .as_str()
            .unwrap()
            .contains("No storage destinations are registered")
    );

    let saved = fs::read_to_string(config).unwrap();
    assert!(saved.contains("# Personal preferences"));
    assert!(saved.contains("author = 'Former Author <former@example.com>'"));
    assert!(saved.contains("value = 'keep me'"));
    assert_eq!(
        fs::read_to_string(moved.join("existing")).unwrap(),
        "original data"
    );
    assert!(!destination.exists());
}

#[test]
fn warns_on_a_successful_case_insensitive_replacement() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join("first")).unwrap();
    let destination = home.path().join("second");
    fs::create_dir(&destination).unwrap();

    assert!(add(home.path(), "Casa", "first").status.success());
    let output = add(home.path(), "casa", "second");
    let warning: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(warning["type"], "warning");
    assert_eq!(warning["data"]["name"], "casa");
    assert_eq!(success(output)["path"], json!(destination));
    let output = gib(home.path()).args(["storage", "list"]).output().unwrap();
    assert_eq!(
        success(output),
        json!([
            {"name": "casa", "storage_type": "local", "path": destination},
        ])
    );
}

#[test]
fn rejects_invalid_inputs_and_preserves_an_existing_registration() {
    let home = tempfile::tempdir().unwrap();
    let destination = home.path().join("backups");
    let contents = format!(
        "author = 'Former Author <former@example.com>'\n[storage.Casa]\ntype = 'local'\npath = {destination:?}\n"
    );
    let config = write_config(home.path(), &contents);
    fs::write(home.path().join("file"), "ordinary file").unwrap();

    for (name, path, argument) in [
        ("", "backups", "--name"),
        ("cásá", "backups", "--name"),
        ("bad/name", "backups", "--name"),
        ("casa", "", "--path"),
        ("casa", "file", "--path"),
        ("casa", "file/child", "--path"),
    ] {
        let output = add(home.path(), name, path);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let diagnostic = errors(&output);
        assert_eq!(diagnostic.len(), 1);
        assert_eq!(diagnostic[0]["type"], "error");
        assert!(
            diagnostic[0]["data"]["message"]
                .as_str()
                .unwrap()
                .contains(argument)
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), contents);
    }
    assert_eq!(
        fs::read_to_string(home.path().join("file")).unwrap(),
        "ordinary file"
    );
}

#[cfg(unix)]
#[test]
fn a_failed_publish_leaves_current_registration_and_preferences_intact() {
    let home = tempfile::tempdir().unwrap();
    let destination = home.path().join("backups");
    fs::create_dir(&destination).unwrap();
    let contents = "author = 'Former Author <former@example.com>'\n\
                    [storage.casa]\ntype = 'local'\npath = '/previous'\n";
    let config = write_config(home.path(), contents);

    let output = Command::new("sh")
        .current_dir(home.path())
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
            "local",
            "--path",
            "backups",
        ])
        .output()
        .unwrap();

    let diagnostic = errors(&output);
    assert_eq!(diagnostic.len(), 2);
    assert_eq!(diagnostic[0]["type"], "warning");
    assert_eq!(diagnostic[1]["type"], "error");
    assert_eq!(diagnostic[1]["data"]["code"], "preferences_error");
    assert!(
        diagnostic[1]["data"]["message"]
            .as_str()
            .unwrap()
            .contains("write")
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), contents);
}

#[test]
fn a_malformed_config_diagnostic_omits_the_config_contents() {
    let home = tempfile::tempdir().unwrap();
    let contents = "author = 'Former Author <former@example.com>'\npassword = \"fake-secret";
    let config = write_config(home.path(), contents);
    let output = gib(home.path()).args(["storage", "list"]).output().unwrap();

    let diagnostics = errors(&output);
    assert_eq!(diagnostics[0]["data"]["code"], "preferences_error");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("fake-secret"));
    assert_eq!(fs::read_to_string(config).unwrap(), contents);
}

fn add(home: &Path, name: &str, path: &str) -> Output {
    gib(home)
        .args([
            "storage", "add", "--name", name, "--type", "local", "--path", path,
        ])
        .output()
        .unwrap()
}

fn errors(output: &Output) -> Vec<Value> {
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn write_config(home: &Path, contents: &str) -> std::path::PathBuf {
    let path = home.join(".gib/config.toml");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, contents).unwrap();
    path
}

fn gib(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gib"));
    command
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .arg("--mode=json");
    command
}

fn success(output: Output) -> Value {
    assert!(output.status.success(), "{output:?}");
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["type"], "output");
    response["data"].clone()
}
