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

#[test]
fn discovers_the_closest_project_and_resolves_the_source_and_key_independently() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let working = root.join("project/Nested");
    fs::create_dir_all(&working).unwrap();
    fs::create_dir(root.join("project/source")).unwrap();
    fs::write(root.join("project/source/report"), b"project source").unwrap();
    fs::write(root.join("gib.toml"), "[repository]\nkey = 'wrong'\n").unwrap();
    fs::write(
        root.join("project/gib.toml"),
        "[repository]\nstorage = 'local'\n[backup]\nroot_path = 'source'\n",
    )
    .unwrap();

    let backup = success(
        fixture
            .command()
            .current_dir(&working)
            .arg("backup")
            .output()
            .unwrap(),
    );
    let target = root.join("result");
    let restore = success(
        fixture
            .command()
            .args([
                "restore", "-s", "local", "-k", "nested", "--backup", "latest",
            ])
            .arg("--target-path")
            .arg(&target)
            .output()
            .unwrap(),
    );
    assert_eq!(backup["repository_id"], restore["repository_id"]);
    assert_eq!(fs::read(target.join("report")).unwrap(), b"project source");
}

#[test]
fn reports_an_invalid_project_field_with_its_location_before_applying_overrides() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let config = root.join("settings.toml");
    fs::write(
        &config,
        "version = 1\n[backup]\nroot_path = 'missing'\n[restore]\ntarget_path = 5 # confidential text\n",
    )
    .unwrap();

    let output = fixture
        .command()
        .args([
            "backup",
            "--config",
            "settings.toml",
            "-s",
            "local",
            "-k",
            "work",
            "-r",
            "source",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty());
    let failure: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(failure["type"], "error");
    assert_eq!(failure["data"]["code"], "project_config_error");
    assert_eq!(
        failure["data"]["path"],
        config.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(failure["data"]["field"], "restore.target_path");
    assert_eq!(failure["data"]["line"], 5);
    assert_eq!(failure["data"]["column"], 15);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("confidential text"));
    assert!(!root.join("storage/work").exists());
}

#[test]
fn literal_exclusions_and_registered_roots_are_pruned_from_new_snapshots() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let source = root.join("source");
    for name in [
        ".git",
        "nested/dist",
        "nested/Dist",
        "nested/skip",
        "vault-copy",
    ] {
        fs::create_dir_all(source.join(name)).unwrap();
        fs::write(source.join(name).join("keep"), name).unwrap();
    }
    fs::write(source.join("plain.log"), "keep").unwrap();
    #[cfg(unix)]
    fs::write(source.join("*.log"), "omit").unwrap();
    fs::write(source.join("gib.toml"), "").unwrap();
    let before = fixture.backup();

    success(
        fixture
            .command()
            .args([
                "storage",
                "add",
                "--name",
                "other",
                "--type",
                "local",
                "--path",
                "source/vault",
            ])
            .output()
            .unwrap(),
    );
    fs::write(source.join("vault/private"), "omit").unwrap();
    fs::write(
        source.join("gib.toml"),
        "[repository]\nstorage = 'local'\nkey = 'work'\n[backup]\nignore = ['dist', '*.log']\n",
    )
    .unwrap();
    success(
        fixture
            .command()
            .current_dir(&source)
            .args(["backup", "-i", "skip", "--ignore", "dist"])
            .output()
            .unwrap(),
    );

    let latest = root.join("pruned");
    success(fixture.restore("latest", &latest).output().unwrap());
    for name in ["nested/dist", "nested/skip", "*.log", "vault"] {
        assert!(!latest.join(name).exists(), "{name}");
    }
    for name in [
        ".git/keep",
        "nested/Dist/keep",
        "plain.log",
        "vault-copy/keep",
    ] {
        assert!(latest.join(name).is_file(), "{name}");
    }
    let prior = root.join("unpruned");
    success(
        fixture
            .restore(before["snapshot_id"].as_str().unwrap(), &prior)
            .output()
            .unwrap(),
    );
    assert!(prior.join("nested/dist/keep").is_file());
    assert!(prior.join("nested/skip/keep").is_file());

    success(
        fixture
            .command()
            .args([
                "backup",
                "--no-config",
                "-s",
                "local",
                "-k",
                "work",
                "-r",
                "source/vault",
            ])
            .output()
            .unwrap(),
    );
    let from_registered_root = root.join("vault-restored");
    success(
        fixture
            .restore("latest", &from_registered_root)
            .output()
            .unwrap(),
    );
    assert_eq!(
        fs::read(from_registered_root.join("private")).unwrap(),
        b"omit"
    );
}

#[test]
fn records_saved_author_and_the_resolved_optional_message() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), "content").unwrap();
    fs::write(
        root.join("gib.toml"),
        "[repository]\nstorage = 'local'\nkey = 'work'\n[backup]\nroot_path = 'source'\nmessage = 'project description'\n",
    )
    .unwrap();
    success(
        fixture
            .command()
            .args(["config", "--author", "Test Author <test@example.com>"])
            .output()
            .unwrap(),
    );
    let configured = success(fixture.command().arg("backup").output().unwrap());
    success(
        fixture
            .command()
            .args(["backup", "-m", "overridden description"])
            .output()
            .unwrap(),
    );

    let configured = success(
        fixture
            .restore(
                configured["snapshot_id"].as_str().unwrap(),
                &root.join("first"),
            )
            .output()
            .unwrap(),
    );
    assert_eq!(configured["author"], "Test Author <test@example.com>");
    assert_eq!(configured["message"], "project description");
    let overridden = success(
        fixture
            .restore("latest", &root.join("second"))
            .output()
            .unwrap(),
    );
    assert_eq!(overridden["author"], "Test Author <test@example.com>");
    assert_eq!(overridden["message"], "overridden description");
}

#[test]
fn refuses_legacy_and_incompatible_metadata_without_writing_a_repository() {
    let fixture = Fixture::new();
    let root = fixture.root();
    fs::create_dir(root.join("source")).unwrap();
    let repository = root.join("storage/work");
    fs::create_dir_all(repository.join("indexes")).unwrap();
    fs::write(repository.join("indexes/backups"), b"legacy backup index").unwrap();
    fs::write(repository.join("indexes/chunks"), b"legacy chunk index").unwrap();

    let try_backup = || {
        fixture
            .command()
            .args(["backup", "-s", "local", "-k", "work", "-r", "source"])
            .output()
            .unwrap()
    };
    let output = try_backup();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let diagnostic: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(diagnostic["data"]["code"], "legacy_repository");
    assert!(
        diagnostic["data"]["message"]
            .as_str()
            .unwrap()
            .contains("gib migrate")
    );
    assert_eq!(fs::read_dir(&repository).unwrap().count(), 1);
    assert_eq!(
        fs::read(repository.join("indexes/backups")).unwrap(),
        b"legacy backup index"
    );

    let marker = repository.join(".gib-repository");
    fs::write(&marker, b"invalid marker").unwrap();
    let output = try_backup();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let diagnostic: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(diagnostic["data"]["code"], "repository_error");
    assert!(
        diagnostic["data"]["message"]
            .as_str()
            .unwrap()
            .contains("gib migrate")
    );
    assert_eq!(fs::read(&marker).unwrap(), b"invalid marker");
    assert_eq!(fs::read_dir(&repository).unwrap().count(), 2);
}

#[cfg(unix)]
#[test]
fn explicit_configuration_uses_the_resolved_file_directory_and_flags_use_the_working_directory() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let root = fixture.root();
    let work = root.join("workdir");
    let settings = root.join("settings");
    fs::create_dir_all(work.join("data")).unwrap();
    fs::create_dir_all(settings.join("data")).unwrap();
    fs::write(work.join("gib.toml"), "malformed default config!").unwrap();
    fs::write(work.join("data/report"), "flag path").unwrap();
    fs::write(settings.join("data/report"), "project path").unwrap();
    fs::write(
        settings.join("backup.toml"),
        "[repository]\nstorage = 'missing'\nkey = 'fallback'\n[backup]\nroot_path = 'data'\n",
    )
    .unwrap();
    symlink(settings.join("backup.toml"), work.join("other.toml")).unwrap();

    success(
        fixture
            .command()
            .current_dir(&work)
            .args([
                "backup",
                "--config",
                "other.toml",
                "-s",
                "LOCAL",
                "-k",
                "work",
            ])
            .output()
            .unwrap(),
    );
    let configured = root.join("configured");
    success(fixture.restore("latest", &configured).output().unwrap());
    assert_eq!(
        fs::read(configured.join("report")).unwrap(),
        b"project path"
    );

    fs::remove_dir_all(settings.join("data")).unwrap();
    success(
        fixture
            .command()
            .current_dir(&work)
            .args([
                "backup",
                "--config",
                "other.toml",
                "-s",
                "local",
                "-k",
                "work",
                "-r",
                "data",
            ])
            .output()
            .unwrap(),
    );
    let flagged = root.join("flagged");
    success(fixture.restore("latest", &flagged).output().unwrap());
    assert_eq!(fs::read(flagged.join("report")).unwrap(), b"flag path");

    let run = |args: &[&str]| {
        fixture
            .command()
            .current_dir(&work)
            .args(["backup", "-s", "local", "-k", "work", "-r", "data"])
            .args(args)
            .output()
            .unwrap()
    };
    assert_eq!(
        run(&["--no-config", "--config", "other.toml"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(run(&["--config", "missing.toml"]).status.code(), Some(2));
    assert_eq!(run(&[]).status.code(), Some(2));
    success(run(&["--no-config"]));
}

#[cfg(unix)]
#[test]
fn refuses_source_and_repository_overlap_in_both_directions_through_aliases() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let root = fixture.root();
    symlink(root.join("storage"), root.join("alias")).unwrap();
    fs::create_dir_all(root.join("storage/ancestor/source")).unwrap();

    for (key, source) in [
        ("missing-child", "alias"),
        ("ancestor", "alias/ancestor/source"),
        ("ancestor", "alias/ancestor"),
    ] {
        let output = fixture
            .command()
            .args([
                "backup",
                "--no-config",
                "-s",
                "local",
                "-k",
                key,
                "-r",
                source,
                "-i",
                key,
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let diagnostic: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(diagnostic["data"]["code"], "overlapping_backup_roots");
    }
    assert!(!root.join("storage/missing-child").exists());
    assert!(!root.join("storage/ancestor/.gib-repository").exists());
}

#[test]
fn requires_storage_without_a_terminal_even_with_one_registration() {
    let fixture = Fixture::new();
    let root = fixture.root();
    fs::create_dir(root.join("source")).unwrap();
    let output = fixture
        .command()
        .args(["backup", "--no-config", "-k", "work", "-r", "source"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let diagnostic: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(diagnostic["data"]["code"], "cli_error");
    assert!(
        diagnostic["data"]["message"]
            .as_str()
            .unwrap()
            .contains("--storage")
    );
    assert!(!root.join("storage/work").exists());
}

#[test]
fn rejects_an_insufficient_budget_before_creating_the_repository() {
    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), b"must remain unpublished").unwrap();
    fs::write(
        fixture.root().join("gib.toml"),
        "[repository]\nstorage = 'local'\nkey = 'work'\n[backup]\nroot_path = 'source'\nchunk_size = '16 KiB'\n",
    )
    .unwrap();

    let output = fixture
        .command()
        .args(["backup", "--memory-budget", "1B"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["data"]["code"], "invalid_backup_tuning");
    let message = error["data"]["message"].as_str().unwrap();
    assert!(message.contains("minimum"), "{message}");
    assert!(message.contains("--memory-budget"), "{message}");
    assert!(!fixture.root().join("storage/work").exists());
}

#[test]
fn restores_compressed_and_raw_records_after_tuning_changes() {
    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir(&source).unwrap();
    let text = b"daily report\n".repeat(65_536);
    fs::write(source.join("report"), &text).unwrap();
    fs::write(source.join("marker"), [0xff]).unwrap();
    let invoke = |options: &[&str]| {
        success(
            fixture
                .command()
                .args(["backup", "-s", "local", "-k", "work", "-r", "source"])
                .args(options)
                .output()
                .unwrap(),
        )
    };
    let first = invoke(&["--compress", "6", "--chunk-size", "16KiB"]);
    let pack_bytes = fs::read_dir(fixture.root().join("storage/work"))
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("pack-"))
        .map(|entry| entry.metadata().unwrap().len())
        .sum::<u64>();
    assert!(pack_bytes < 16 * 1024, "{pack_bytes}");

    let raw = b"new data stored without compression".repeat(256);
    fs::write(source.join("raw"), &raw).unwrap();
    invoke(&["-z", "0", "--chunk-size", "4KB", "-c", "2"]);
    for reference in [first["snapshot_id"].as_str().unwrap(), "latest"] {
        let target = fixture.root().join(reference);
        success(fixture.restore(reference, &target).output().unwrap());
        assert_eq!(fs::read(target.join("report")).unwrap(), text);
        assert_eq!(fs::read(target.join("marker")).unwrap(), [0xff]);
        if reference == "latest" {
            assert_eq!(fs::read(target.join("raw")).unwrap(), raw);
        }
    }
}

#[test]
fn json_progress_is_explicit_and_precedes_the_confirmed_backup() {
    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), b"data").unwrap();
    let plain = fixture.backup();

    let result = fixture
        .command()
        .args([
            "backup",
            "-s",
            "local",
            "-k",
            "work",
            "-r",
            "source",
            "--progress",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success() && result.stderr.is_empty(),
        "{result:?}"
    );
    let lines: Vec<Value> = String::from_utf8(result.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.last().unwrap()["type"], "output");
    let outcome = &lines.last().unwrap()["data"];
    assert_ne!(outcome["operation_id"], plain["operation_id"]);
    assert!(outcome["uploaded_bytes"].as_u64().unwrap() > 0);
    for (line, phase) in lines
        .iter()
        .zip(["preparing", "scanning", "storing", "publishing"])
    {
        assert_eq!(line["type"], "progress");
        assert_eq!(line["data"]["phase"], phase);
        assert_eq!(line["data"]["operation_id"], outcome["operation_id"]);
    }
    assert_eq!(lines.len(), 5);
}
