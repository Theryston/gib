use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

#[test]
fn backs_up_and_restores_a_local_snapshot_across_cli_processes() {
    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir_all(source.join("notes")).unwrap();
    fs::create_dir(source.join("empty")).unwrap();
    fs::write(source.join("notes/report"), b"saved contents\x00\xff").unwrap();
    fs::write(source.join("summary"), b"summary").unwrap();

    let backup = fixture.backup();
    assert_eq!(backup["file_count"], 2);
    let id = backup["snapshot_id"].as_str().unwrap();
    let repository_id = backup["repository_id"].as_str().unwrap();

    let full = fixture.root().join("full");
    let restore = success(fixture.restore(id, &full).output().unwrap());
    assert_eq!(restore["snapshot_id"], id);
    assert_eq!(restore["repository_id"], repository_id);
    assert_eq!(restore["file_count"], 2);
    assert!(full.join("empty").is_dir());
    assert_eq!(
        fs::read(full.join("notes/report")).unwrap(),
        b"saved contents\x00\xff"
    );
    assert_eq!(fs::read(full.join("summary")).unwrap(), b"summary");

    let selected = fixture.root().join("selected");
    let restore = success(
        fixture
            .restore("latest", &selected)
            .args(["--only", "notes/report"])
            .output()
            .unwrap(),
    );
    assert_eq!(restore["file_count"], 1);
    assert_eq!(
        fs::read(selected.join("notes/report")).unwrap(),
        b"saved contents\x00\xff"
    );
    assert!(!selected.join("summary").exists());
    assert!(!selected.join("empty").exists());
}

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        let fixture = Self(tempfile::tempdir().unwrap());
        success(
            fixture
                .command()
                .args([
                    "storage", "add", "--name", "local", "--type", "local", "--path", "storage",
                ])
                .output()
                .unwrap(),
        );
        fixture
    }

    fn root(&self) -> &Path {
        self.0.path()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gib"));
        command
            .current_dir(self.root())
            .env("HOME", self.root())
            .env("USERPROFILE", self.root())
            .args(["--mode", "json"]);
        command
    }

    fn backup(&self) -> Value {
        success(
            self.command()
                .args([
                    "backup",
                    "--storage",
                    "local",
                    "--key",
                    "work",
                    "--root-path",
                    "source",
                ])
                .output()
                .unwrap(),
        )
    }

    fn restore(&self, reference: &str, target: &Path) -> Command {
        let mut command = self.command();
        command
            .args([
                "restore",
                "--storage",
                "local",
                "--key",
                "work",
                "--backup",
                reference,
                "--target-path",
            ])
            .arg(target);
        command
    }
}

fn success(output: Output) -> Value {
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{output:?}"
    );
    let outcome: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(outcome["type"], "output");
    outcome["data"].clone()
}

#[test]
fn subsequent_backups_leave_previous_snapshots_restorable() {
    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), b"first version").unwrap();
    let first = fixture.backup();

    fs::write(source.join("report"), b"second version").unwrap();
    fs::write(source.join("added"), []).unwrap();
    let second = fixture.backup();
    assert_eq!(first["repository_id"], second["repository_id"]);
    assert_ne!(first["snapshot_id"], second["snapshot_id"]);

    let old = fixture.root().join("old");
    success(
        fixture
            .restore(first["snapshot_id"].as_str().unwrap(), &old)
            .output()
            .unwrap(),
    );
    assert_eq!(fs::read(old.join("report")).unwrap(), b"first version");
    assert!(!old.join("added").exists());

    let newest = fixture.root().join("newest");
    success(fixture.restore("latest", &newest).output().unwrap());
    assert_eq!(fs::read(newest.join("report")).unwrap(), b"second version");
    assert_eq!(fs::read(newest.join("added")).unwrap(), b"");
}

#[test]
fn a_corrupt_pack_never_installs_the_unverified_file() {
    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), b"verified data").unwrap();
    fixture.backup();

    let repository = fixture.root().join("storage/work");
    let pack = fs::read_dir(repository)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.file_name().to_string_lossy().starts_with("pack-"))
        .unwrap()
        .path();
    let mut damaged = fs::read(&pack).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(pack, damaged).unwrap();

    let destination = fixture.root().join("target");
    let output = fixture.restore("latest", &destination).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let outcome: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(outcome["type"], "error");
    assert_eq!(outcome["data"]["code"], "snapshot_integrity_error");
    assert!(fs::read_dir(destination).unwrap().next().is_none());
}

#[test]
fn terminal_mode_reports_the_committed_snapshot_and_verified_restore() {
    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), b"terminal output").unwrap();

    let backup = fixture
        .command()
        .args(["backup", "-s", "local", "-k", "work", "-r", "source"])
        .output()
        .unwrap();
    let backup = success(backup);
    let snapshot = backup["snapshot_id"].as_str().unwrap();
    let repository = backup["repository_id"].as_str().unwrap();

    let run = |command: &str, extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_gib"))
            .current_dir(fixture.root())
            .env("HOME", fixture.root())
            .env("USERPROFILE", fixture.root())
            .args([command, "-s", "local", "-k", "work"])
            .args(extra)
            .output()
            .unwrap()
    };
    let output = run("backup", &["-r", "source"]);
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{output:?}"
    );
    let message = String::from_utf8(output.stdout).unwrap();
    assert!(message.contains("Committed snapshot"));
    assert!(message.contains(repository));

    let output = run(
        "restore",
        &["--backup", snapshot, "--target-path", "terminal"],
    );
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{output:?}"
    );
    let message = String::from_utf8(output.stdout).unwrap();
    assert!(message.contains("Restored 1 files"));
    assert!(message.contains(snapshot) && message.contains(repository));
    assert_eq!(
        fs::read(fixture.root().join("terminal/report")).unwrap(),
        b"terminal output"
    );
}
