use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

#[path = "../../gib-core/tests/support/clear_snapshot.rs"]
mod clear_snapshot;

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

#[test]
fn logs_committed_snapshots_as_one_json_event_using_project_defaults() {
    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(
        fixture.root().join("gib.toml"),
        "[repository]\nstorage = 'local'\nkey = 'work'\n[backup]\nroot_path = 'source'\n",
    )
    .unwrap();
    let legacy = success(
        fixture
            .command()
            .args(["backup", "--comment", "Older backup"])
            .output()
            .unwrap(),
    );
    let empty = fixture.backup();
    fs::write(source.join("report"), b"daily report").unwrap();
    let second = success(
        fixture
            .command()
            .args(["backup", "--comment", "Second backup"])
            .output()
            .unwrap(),
    );
    let newest = success(
        fixture
            .restore("latest", &fixture.root().join("target"))
            .output()
            .unwrap(),
    );
    fs::remove_dir_all(source).unwrap();
    clear_snapshot::edit_manifest(&fixture.root().join("storage/work"), 1, |manifest| {
        let fields = manifest.as_object_mut().unwrap();
        fields.remove("created_at");
        fields.remove("logical_bytes");
    });

    let snapshots = success(fixture.command().arg("log").output().unwrap());
    let entries = snapshots.as_array().unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(
        entries[2],
        json!({
            "snapshot_id": legacy["snapshot_id"],
            "comment": "Older backup",
            "created_at": null,
            "logical_bytes": null,
        }),
    );
    for (entry, id, comment, bytes) in [
        (
            &entries[0],
            &second["snapshot_id"],
            json!("Second backup"),
            12,
        ),
        (&entries[1], &empty["snapshot_id"], Value::Null, 0),
    ] {
        let date = entry["created_at"].as_str().unwrap();
        assert!(date.ends_with('Z'));
        assert!(
            time::OffsetDateTime::parse(date, &time::format_description::well_known::Rfc3339)
                .is_ok()
        );
        assert_eq!(
            entry,
            &json!({
                "snapshot_id": id,
                "comment": comment,
                "created_at": date,
                "logical_bytes": bytes,
            }),
        );
    }
    assert_eq!(entries[0]["snapshot_id"], newest["snapshot_id"]);
}

#[test]
fn log_distinguishes_empty_uninitialized_and_corrupt_repositories() {
    let fixture = Fixture::new();
    let root = fixture.root().join("storage/work");
    assert_eq!(
        log_error(fixture.log().output().unwrap()),
        "repository_error"
    );
    assert!(!root.exists());

    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime
        .block_on(gib_core::Repository::init(
            gib_core::Storage::local(&root).unwrap(),
        ))
        .unwrap();
    assert_eq!(success(fixture.log().output().unwrap()), json!([]));

    fs::create_dir(fixture.root().join("source")).unwrap();
    fixture.backup();
    let manifest = fs::read_dir(&root)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.file_name().to_string_lossy().starts_with("snapshot-"))
        .unwrap();
    fs::write(manifest.path(), b"corrupt manifest").unwrap();
    assert_eq!(
        log_error(fixture.log().output().unwrap()),
        "snapshot_integrity_error"
    );
}

fn log_error(output: Output) -> String {
    assert!(
        !output.status.success() && output.stdout.is_empty(),
        "{output:?}"
    );
    let event: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(event["type"], "error");
    event["data"]["code"].as_str().unwrap().to_owned()
}

#[cfg(target_os = "linux")]
#[test]
fn backs_up_a_wide_tree_and_large_files_without_a_temp_directory() {
    use std::os::unix::process::CommandExt;

    let fixture = Fixture::new();
    let root = fixture.root();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let mut seed = 0x3fu64;
    let bytes: Vec<_> = (0..20 * 1024 * 1024)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        })
        .collect();
    fs::write(source.join("large"), &bytes).unwrap();

    for i in 0..70 {
        fs::create_dir(source.join(format!("empty-{i}"))).unwrap();
    }

    for (key, budget) in [("small", "4MiB"), ("normal", "128MiB")] {
        let mut command = fixture.command();
        command.args([
            "backup",
            "--no-config",
            "-s",
            "local",
            "-k",
            key,
            "-r",
            "source",
            "--compress",
            "0",
            "--memory-budget",
            budget,
        ]);
        command.env("TMPDIR", root.join("does-not-exist"));
        if key == "small" {
            // SAFETY: The child only lowers its file size limit and configures a signal.
            unsafe {
                command.pre_exec(|| {
                    let limit = libc::rlimit {
                        rlim_cur: 9 * 1024 * 1024,
                        rlim_max: 9 * 1024 * 1024,
                    };
                    if libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR
                        || libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let backup = success(command.output().unwrap());
        assert_eq!(backup["logical_bytes"], bytes.len() as u64);
        assert!(backup["data_pack_bytes_uploaded"].as_u64().unwrap() >= bytes.len() as u64);
        let target = root.join(format!("restore-{key}"));
        success(
            fixture
                .command()
                .args([
                    "restore",
                    "--no-config",
                    "-s",
                    "local",
                    "-k",
                    key,
                    "--backup",
                    "latest",
                    "--target-path",
                ])
                .arg(&target)
                .output()
                .unwrap(),
        );
        assert_eq!(fs::read(target.join("large")).unwrap(), bytes);
        assert!(target.join("empty-69").is_dir());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn restores_verified_files_when_explicit_sync_is_unavailable() {
    use std::io;
    use std::os::unix::{fs::PermissionsExt, process::CommandExt};

    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), b"saved report").unwrap();
    fs::set_permissions(source.join("report"), fs::Permissions::from_mode(0o640)).unwrap();
    fs::write(source.join("summary"), b"saved summary").unwrap();
    fixture.backup();

    let target = fixture.root().join("restored");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("report"), b"original report").unwrap();
    let mut restore = fixture.restore("latest", &target);
    restore.arg("--overwrite");

    // SAFETY: The child installs a filter before exec using only its stack and syscalls.
    unsafe {
        restore.pre_exec(|| {
            let load = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
            let equals = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
            let ret = (libc::BPF_RET | libc::BPF_K) as u16;
            let instruction = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
            let mut filter = [
                // The syscall number is the first field of seccomp_data.
                instruction(load, 0, 0, 0),
                instruction(equals, 2, 0, libc::SYS_fsync as u32),
                instruction(equals, 1, 0, libc::SYS_fdatasync as u32),
                instruction(ret, 0, 0, libc::SECCOMP_RET_ALLOW),
                instruction(ret, 0, 0, libc::SECCOMP_RET_ERRNO | libc::EOPNOTSUPP as u32),
            ];
            let program = libc::sock_fprog {
                len: filter.len() as u16,
                filter: filter.as_mut_ptr(),
            };
            let zero: libc::c_ulong = 0;
            let enabled: libc::c_ulong = 1;
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, enabled, zero, zero, zero) != 0
                || libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER as libc::c_ulong,
                    &program,
                    zero,
                    zero,
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let restored = success(restore.output().unwrap());
    assert_eq!(restored["file_count"], 2);
    let report = target.join("report");
    assert_eq!(fs::read(&report).unwrap(), b"saved report");
    assert_eq!(
        fs::metadata(report).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(fs::read(target.join("summary")).unwrap(), b"saved summary");
}

#[test]
fn encrypted_repository_unlocks_across_cli_processes_without_persisting_paths() {
    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir(&source).unwrap();
    for number in 0..80 {
        fs::create_dir(source.join(format!("private-dir-{number:02}"))).unwrap();
    }
    let filename = "concealed-plan-path.txt";
    let contents = b"concealed uncompressed payload";
    fs::write(source.join(filename), contents).unwrap();
    let password = "protect-this-repository";
    fs::write(fixture.root().join("password"), format!("{password}\r\n")).unwrap();

    let mut backup = fixture.command();
    backup.args([
        "backup",
        "--storage",
        "local",
        "--key",
        "work",
        "--root-path",
        "source",
        "--encrypt",
        "--compress",
        "0",
        "--password-file",
        "password",
    ]);
    let backup = success(backup.output().unwrap());
    let repo = fixture.root().join("storage/work");
    for entry in fs::read_dir(repo).unwrap().map(Result::unwrap) {
        if entry.file_type().unwrap().is_file() {
            let bytes = fs::read(entry.path()).unwrap();
            for secret in [filename.as_bytes(), &contents[..], password.as_bytes()] {
                assert!(!bytes.windows(secret.len()).any(|window| window == secret));
            }
        }
    }
    let mut caches = fs::read_dir(fixture.root().join(".gib/source-cache")).unwrap();
    let bytes = fs::read(caches.next().unwrap().unwrap().path()).unwrap();
    assert!(caches.next().is_none());
    assert!(bytes.starts_with(b"GIBAEAD\x01"));
    for secret in [filename.as_bytes(), &contents[..], password.as_bytes()] {
        assert!(!bytes.windows(secret.len()).any(|window| window == secret));
    }

    assert_eq!(
        log_error(fixture.log().output().unwrap()),
        "repository_password_required"
    );
    let inventory = success(
        fixture
            .log()
            .args(["--password-file", "password"])
            .output()
            .unwrap(),
    );
    assert_eq!(inventory[0]["snapshot_id"], backup["snapshot_id"]);
    assert_eq!(inventory[0]["logical_bytes"], contents.len());

    let missing_target = fixture.root().join("missing");
    let missing = fixture.restore("latest", &missing_target).output().unwrap();
    assert!(!missing.status.success());
    assert!(!missing_target.exists());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("--password-file"));
    fs::write(fixture.root().join("incorrect"), "wrong-private-password").unwrap();
    assert_eq!(
        log_error(
            fixture
                .log()
                .args(["--password-file", "incorrect"])
                .output()
                .unwrap(),
        ),
        "repository_authentication_failed"
    );
    let wrong = fixture
        .restore("latest", &missing_target)
        .args(["--password-file", "incorrect"])
        .output()
        .unwrap();
    assert!(!wrong.status.success());
    assert!(!String::from_utf8_lossy(&wrong.stderr).contains("wrong-private-password"));
    assert!(!missing_target.exists());

    let target = fixture.root().join("restored");
    let mut child = fixture
        .restore("latest", &target)
        .args(["--password-file", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), password.as_bytes()).unwrap();
    let restored = success(child.wait_with_output().unwrap());
    assert_eq!(restored["snapshot_id"], backup["snapshot_id"]);
    assert_eq!(fs::read(target.join(filename)).unwrap(), contents);
    for number in 0..80 {
        assert!(target.join(format!("private-dir-{number:02}")).is_dir());
    }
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

    fn log(&self) -> Command {
        let mut command = self.command();
        command.args(["log", "--no-config", "--storage", "local", "--key", "work"]);
        command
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
    assert!(message.contains("1 file") && message.contains("in snapshot"));
    assert!(message.contains("No new file data"));
    assert!(!message.contains("Scanning source") && !message.contains('\x1b'));

    let output = run(
        "restore",
        &["--backup", snapshot, "--target-path", "terminal"],
    );
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{output:?}"
    );
    let message = String::from_utf8(output.stdout).unwrap();
    assert!(message.contains("Restore complete  ·  ") && message.contains("1 file restored"));
    assert!(!message.contains("Restoring files") && !message.contains('\x1b'));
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
fn records_saved_author_and_the_resolved_optional_comment() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), "content").unwrap();
    fs::write(
        root.join("gib.toml"),
        "[repository]\nstorage = 'local'\nkey = 'work'\n[backup]\nroot_path = 'source'\ncomment = 'project description'\n",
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
            .args(["backup", "--comment", "overridden description"])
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
    assert_eq!(configured["comment"], "project description");
    assert_eq!(configured["message"], "project description");
    let overridden = success(
        fixture
            .restore("latest", &root.join("second"))
            .output()
            .unwrap(),
    );
    assert_eq!(overridden["author"], "Test Author <test@example.com>");
    assert_eq!(overridden["comment"], "overridden description");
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
        assert_eq!(line["data"].as_object().unwrap().len(), 5);
    }
    assert_eq!(lines.len(), 5);
}

#[cfg(unix)]
#[test]
fn unchanged_backups_publish_fresh_snapshots_without_source_payload_reads() {
    let fixture = Fixture::new();
    let root = fixture.root();
    fs::create_dir(root.join("source")).unwrap();
    fs::write(root.join("source/report"), b"cached payload").unwrap();
    let first = fixture.backup();
    let unchanged = fixture.backup();

    assert_ne!(first["snapshot_id"], unchanged["snapshot_id"]);
    assert_eq!(first["source_bytes_read"], 14);
    assert_eq!(unchanged["source_bytes_read"], 0);
    assert_eq!(unchanged["reused_logical_bytes"], 14);
}

#[cfg(unix)]
#[test]
fn unchanged_backup_checkpoint_uploads_stay_small_for_a_wide_source() {
    let fixture = Fixture::new();
    let root = fixture.root();
    fs::create_dir(root.join("source")).unwrap();
    for index in 0..400 {
        fs::write(root.join(format!("source/item-{index:04}")), b"committed").unwrap();
    }
    let first = fixture.backup();
    let unchanged = fixture.backup();

    assert_ne!(first["snapshot_id"], unchanged["snapshot_id"]);
    assert_eq!(unchanged["source_bytes_read"], 0);
    assert_eq!(unchanged["data_pack_bytes_uploaded"], 0);
    let uploaded = unchanged["uploaded_bytes"].as_u64().unwrap();
    assert!(
        uploaded < 8 * 1024,
        "unchanged backup uploaded {uploaded} bytes despite having no file work to checkpoint"
    );
}

#[cfg(unix)]
#[test]
fn unavailable_or_bypassed_cache_rereads_without_creating_another_pack() {
    let fixture = Fixture::new();
    let root = fixture.root();
    fs::create_dir(root.join("source")).unwrap();
    fs::write(root.join("source/report"), b"cached payload").unwrap();
    let backup_without_cache = || {
        success(
            fixture
                .command()
                .args([
                    "backup",
                    "-s",
                    "local",
                    "-k",
                    "work",
                    "-r",
                    "source",
                    "--no-cache",
                ])
                .output()
                .unwrap(),
        )
    };
    assert_eq!(backup_without_cache()["source_bytes_read"], 14);
    assert!(!root.join(".gib/source-cache").exists());
    fixture.backup();
    let cache = fs::read_dir(root.join(".gib/source-cache"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(&cache, b"corrupt cache record").unwrap();
    assert_eq!(fixture.backup()["source_bytes_read"], 14);
    fs::write(&cache, b"keep cache state unchanged").unwrap();
    assert_eq!(backup_without_cache()["source_bytes_read"], 14);
    assert_eq!(fs::read(&cache).unwrap(), b"keep cache state unchanged");
    fs::remove_file(cache).unwrap();
    assert_eq!(fixture.backup()["source_bytes_read"], 14);
    assert_eq!(
        fs::read_dir(root.join("storage/work"))
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("pack-")
            })
            .count(),
        1
    );
}

#[cfg(unix)]
#[test]
fn restores_native_names_metadata_and_links_without_following_source_links() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, SystemTime};

    let fixture = Fixture::new();
    let root = fixture.root();
    let source = root.join("real-source");
    fs::create_dir_all(source.join("empty")).unwrap();
    symlink(&source, root.join("source")).unwrap();
    let native = OsString::from_vec(b"report-\xff".to_vec());
    let file = source.join(&native);
    fs::write(&file, b"native bytes").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o641)).unwrap();
    let modified = SystemTime::UNIX_EPOCH + Duration::new(1_650_000_000, 614);
    fs::File::open(&file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fs::set_permissions(source.join("empty"), fs::Permissions::from_mode(0o731)).unwrap();
    fs::hard_link(&file, source.join("hard-link")).unwrap();
    symlink(&native, source.join("symbolic")).unwrap();
    symlink("missing", source.join("dangling")).unwrap();
    let _socket = UnixListener::bind(source.join("socket")).unwrap();

    let output = fixture
        .command()
        .args(["backup", "-s", "local", "-k", "work", "-r", "source"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let outcome: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(outcome["data"]["file_count"], 2);
    let warning: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(warning["type"], "warning");
    assert_eq!(warning["data"]["entry_type"], "socket");
    assert_eq!(warning["data"]["path"], "socket");

    let destination = root.join("native-restore");
    success(fixture.restore("latest", &destination).output().unwrap());
    let restored = destination.join(&native);
    assert_eq!(fs::read(&restored).unwrap(), b"native bytes");
    assert_eq!(
        fs::read(destination.join("hard-link")).unwrap(),
        b"native bytes"
    );
    let metadata = fs::metadata(&restored).unwrap();
    assert_ne!(
        metadata.ino(),
        fs::metadata(destination.join("hard-link")).unwrap().ino()
    );
    assert_eq!(metadata.permissions().mode() & 0o777, 0o641);
    assert_eq!(metadata.modified().unwrap(), modified);
    assert_eq!(
        fs::metadata(destination.join("empty"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o731
    );
    assert_eq!(
        fs::read_link(destination.join("symbolic")).unwrap(),
        Path::new(&native)
    );
    assert_eq!(
        fs::read_link(destination.join("dangling")).unwrap(),
        Path::new("missing")
    );
    assert!(!destination.join("socket").exists());
}

#[cfg(unix)]
#[test]
fn an_inaccessible_file_does_not_replace_the_previous_snapshot() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let root = fixture.root();
    fs::create_dir(root.join("source")).unwrap();
    let report = root.join("source/report");
    fs::write(&report, b"published").unwrap();
    let first = fixture.backup();
    fs::set_permissions(&report, fs::Permissions::from_mode(0o000)).unwrap();
    // Root can read a mode-000 file, so there is no access failure to exercise.
    if fs::File::open(&report).is_ok() {
        return;
    }
    let output = fixture
        .command()
        .args(["backup", "-s", "local", "-k", "work", "-r", "source"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let diagnostic: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(diagnostic["data"]["code"], "snapshot_io_error");
    assert!(
        diagnostic["data"]["message"]
            .as_str()
            .unwrap()
            .contains("source/report")
    );
    let destination = root.join("intact");
    let restore = success(fixture.restore("latest", &destination).output().unwrap());
    assert_eq!(restore["snapshot_id"], first["snapshot_id"]);
    assert_eq!(fs::read(destination.join("report")).unwrap(), b"published");
}

#[cfg(unix)]
#[test]
fn a_wide_source_restores_every_directory_and_preserves_the_snapshot_on_walk_failure() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let fixture = Fixture::new();
    let root = fixture.root();
    let source = root.join("source");
    for number in 0..144 {
        let branch = source.join(format!("branch-{number:03}"));
        fs::create_dir_all(branch.join("empty")).unwrap();
        fs::create_dir(branch.join("skip")).unwrap();
        fs::write(branch.join("value"), format!("value {number}")).unwrap();
        symlink("value", branch.join("link")).unwrap();
    }
    let scratch = source.join("branch-000/empty");
    let backup = || {
        fixture
            .command()
            .env("TMPDIR", &scratch)
            .args([
                "backup", "-s", "local", "-k", "work", "-r", "source", "-i", "skip",
            ])
            .output()
            .unwrap()
    };
    let first = success(backup());
    assert_eq!(first["file_count"], 144);
    let target = root.join("wide");
    success(fixture.restore("latest", &target).output().unwrap());
    assert_eq!(fs::read_dir(&target).unwrap().count(), 144);
    for number in 0..144 {
        let branch = target.join(format!("branch-{number:03}"));
        assert_eq!(
            fs::read_to_string(branch.join("value")).unwrap(),
            format!("value {number}")
        );
        assert_eq!(fs::read_dir(branch.join("empty")).unwrap().count(), 0);
        assert_eq!(
            fs::read_link(branch.join("link")).unwrap(),
            Path::new("value")
        );
        assert!(!branch.join("skip").exists());
    }

    let inaccessible = source.join("branch-143/empty");
    fs::set_permissions(&inaccessible, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&inaccessible).is_ok() {
        return;
    }
    let failure = backup();
    fs::set_permissions(&inaccessible, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(failure.status.code(), Some(1), "{failure:?}");
    let error: Value = serde_json::from_slice(&failure.stderr).unwrap();
    assert_eq!(error["data"]["code"], "snapshot_io_error");
    assert!(
        error["data"]["message"]
            .as_str()
            .unwrap()
            .contains("branch-143/empty")
    );

    let second = root.join("after-failure");
    let restored = success(fixture.restore("latest", &second).output().unwrap());
    assert_eq!(restored["snapshot_id"], first["snapshot_id"]);
    assert_eq!(
        fs::read(second.join("branch-143/value")).unwrap(),
        b"value 143"
    );
}

#[cfg(unix)]
#[test]
fn checks_metadata_for_every_file_and_restores_added_changed_and_removed_entries() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("change"), b"old").unwrap();
    fs::write(source.join("remove"), b"old only").unwrap();
    fs::write(source.join("keep"), b"never changed").unwrap();
    let first = fixture.backup();
    let modified = fs::metadata(source.join("change"))
        .unwrap()
        .modified()
        .unwrap();
    fs::write(source.join("change"), b"new").unwrap();
    fs::File::open(source.join("change"))
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fs::remove_file(source.join("remove")).unwrap();
    fs::write(source.join("add"), b"added").unwrap();
    let changed = fixture.backup();
    assert_eq!(changed["source_bytes_read"], 8);
    assert_eq!(changed["reused_logical_bytes"], 13);
    let old = root.join("previous");
    success(
        fixture
            .restore(first["snapshot_id"].as_str().unwrap(), &old)
            .output()
            .unwrap(),
    );
    assert_eq!(fs::read(old.join("change")).unwrap(), b"old");
    assert_eq!(fs::read(old.join("remove")).unwrap(), b"old only");
    let destination = root.join("newest");
    success(fixture.restore("latest", &destination).output().unwrap());
    assert_eq!(fs::read(destination.join("change")).unwrap(), b"new");
    assert_eq!(fs::read(destination.join("add")).unwrap(), b"added");
    assert_eq!(
        fs::read(destination.join("keep")).unwrap(),
        b"never changed"
    );
    assert!(!destination.join("remove").exists());
    fs::remove_dir_all(&source).unwrap();
    fs::create_dir(&source).unwrap();
    let empty = fixture.backup();
    assert_eq!(empty["file_count"], 0);
    assert_eq!(empty["source_bytes_read"], 0);
    let empty_directory = root.join("empty");
    success(
        fixture
            .restore("latest", &empty_directory)
            .output()
            .unwrap(),
    );
    assert!(fs::read_dir(empty_directory).unwrap().next().is_none());
}

#[cfg(unix)]
#[test]
fn restore_skips_escaping_link_chains_and_installs_independent_entries() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let root = fixture.root();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), b"safe file").unwrap();
    fs::write(root.join("outside"), b"unrelated data").unwrap();
    symlink(".", source.join("within")).unwrap();
    symlink("within/../outside", source.join("escapes")).unwrap();
    symlink(root.join("outside"), source.join("absolute")).unwrap();
    let backup = fixture.backup();
    assert_eq!(backup["source_bytes_read"], 9);

    let target = root.join("restored");
    let output = fixture.restore("latest", &target).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let failure: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(failure["data"]["code"], "restore_entries_failed");
    assert_eq!(
        failure["data"]["restored_paths"],
        serde_json::json!(["report", "within"])
    );
    assert_eq!(failure["data"]["failures"][0]["path"], "absolute");
    assert_eq!(failure["data"]["failures"][1]["path"], "escapes");
    for entry in failure["data"]["failures"].as_array().unwrap() {
        assert!(
            entry["message"]
                .as_str()
                .unwrap()
                .contains("target escapes")
        );
    }
    assert!(fs::symlink_metadata(target.join("absolute")).is_err());
    assert!(fs::symlink_metadata(target.join("escapes")).is_err());
    assert_eq!(
        fs::read_link(target.join("within")).unwrap(),
        Path::new(".")
    );
    assert_eq!(fs::read(target.join("report")).unwrap(), b"safe file");
}

#[cfg(unix)]
#[test]
fn repairs_permissions_from_verified_local_bytes_without_changing_hard_link_aliases() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let fixture = Fixture::new();
    let root = fixture.root();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), b"verified local bytes").unwrap();
    fs::set_permissions(source.join("report"), fs::Permissions::from_mode(0o641)).unwrap();
    fixture.backup();

    let destination = root.join("restored");
    success(fixture.restore("latest", &destination).output().unwrap());
    let report = destination.join("report");
    let alias = destination.join("alias");
    fs::set_permissions(&report, fs::Permissions::from_mode(0o444)).unwrap();
    fs::hard_link(&report, &alias).unwrap();
    let original = fs::metadata(&alias).unwrap().ino();

    let repository = root.join("storage/work");
    let pack = fs::read_dir(&repository)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.file_name().to_string_lossy().starts_with("pack-"))
        .unwrap();
    fs::remove_file(pack.path()).unwrap();

    let repair = fixture
        .restore("latest", &destination)
        .arg("--overwrite")
        .output()
        .unwrap();
    let outcome = success(repair);
    assert_eq!(outcome["restored_paths"], serde_json::json!(["report"]));
    assert_eq!(fs::read(&report).unwrap(), b"verified local bytes");
    assert_eq!(fs::metadata(&report).unwrap().mode() & 0o777, 0o641);
    assert_ne!(fs::metadata(&report).unwrap().ino(), original);
    assert_eq!(fs::metadata(&alias).unwrap().ino(), original);
    assert_eq!(fs::metadata(&alias).unwrap().mode() & 0o777, 0o444);

    let unchanged = success(fixture.restore("latest", &destination).output().unwrap());
    assert_eq!(unchanged["unchanged_paths"], serde_json::json!(["report"]));
    assert_eq!(unchanged["file_count"], 0);
    assert_eq!(fs::metadata(&alias).unwrap().ino(), original);
}

#[test]
fn excludes_its_exact_temporary_file_when_the_source_contains_temp_storage() {
    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    let temp = source.join("scratch");
    fs::create_dir_all(&temp).unwrap();
    fs::write(temp.join(".tmp-user-file"), b"a file belonging to the user").unwrap();

    let outcome = success(
        fixture
            .command()
            .env("TMPDIR", &temp)
            .env("TMP", &temp)
            .env("TEMP", &temp)
            .args(["backup", "-s", "local", "-k", "work", "-r", "source"])
            .output()
            .unwrap(),
    );
    assert_eq!(outcome["file_count"], 1);

    let target = fixture.root().join("restored");
    success(fixture.restore("latest", &target).output().unwrap());
    assert_eq!(
        fs::read(target.join("scratch/.tmp-user-file")).unwrap(),
        b"a file belonging to the user"
    );
    assert_eq!(fs::read_dir(target.join("scratch")).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn continues_an_interrupted_cli_backup_with_current_source() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    use rustix::process::{Pid, Signal, kill_process};

    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("notes"), b"previous").unwrap();
    let first = fixture.backup();
    let first_id = first["snapshot_id"].as_str().unwrap();

    let pending = || {
        fixture
            .command()
            .args(["backup", "pending", "--storage", "local", "--key", "work"])
            .output()
            .unwrap()
    };
    assert_eq!(success(pending())["entries"], serde_json::json!([]));

    // Leave enough work to signal the process after it emits Scanning.
    let changing_file = source.join("changing");
    fs::File::create(&changing_file)
        .unwrap()
        .set_len(256 * 1024 * 1024)
        .unwrap();
    let mut child = fixture
        .command()
        .args([
            "backup",
            "--storage",
            "local",
            "--key",
            "work",
            "--root-path",
            "source",
            "--compress",
            "0",
            "--ignore",
            "ignored",
            "--message",
            "from first invocation",
            "--progress",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    let mut operation = None;
    for line in output.lines() {
        let row: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let data = &row["data"];
        if data["phase"] == "scanning" {
            operation = Some(data["operation_id"].as_str().unwrap().to_owned());
            break;
        }
    }
    let operation = operation.expect("interrupted backup emitted progress");
    assert_eq!(success(pending())["entries"][0]["status"], "active");
    kill_process(
        Pid::from_raw(child.id().try_into().unwrap()).unwrap(),
        Signal::INT,
    )
    .unwrap();
    let interrupted = child.wait_with_output().unwrap();
    assert_eq!(interrupted.status.code(), Some(130), "{interrupted:?}");
    let error: Value = serde_json::from_slice(&interrupted.stderr).unwrap();
    assert_eq!(error["data"]["operation_id"], operation.as_str());
    let healthy = success(pending());
    assert_eq!(healthy["entries"][0]["operation_id"], operation.as_str());
    assert_eq!(healthy["entries"][0]["status"], "resumable");

    let broken = fixture
        .root()
        .join("storage/work/pending/00000000-0000-0000-0000-000000000000");
    fs::write(&broken, b"corrupt checkpoint").unwrap();
    let partial = pending();
    assert_eq!(partial.status.code(), Some(1), "{partial:?}");
    let listing: Value = serde_json::from_slice(&partial.stdout).unwrap();
    let entries = listing["data"]["entries"].as_array().unwrap();
    assert!(entries.iter().any(|entry| entry["status"] == "invalid"));
    assert!(entries.iter().any(|entry| entry["status"] == "resumable"));
    fs::remove_file(&broken).unwrap();

    fs::remove_file(changing_file).unwrap();
    fs::write(source.join("notes"), b"current").unwrap();
    fs::write(source.join("ignored"), b"still excluded").unwrap();
    fs::write(fixture.root().join("gib.toml"),
        "[backup]\ncompress = 20\nchunk_size = \"32 KiB\"\nconcurrency = 1\nmemory_budget = \"8 MiB\"\nmessage = \"different default\"\n"
    ).unwrap();
    let resume = || {
        let mut command = fixture.command();
        command.args([
            "backup",
            "--storage",
            "local",
            "--key",
            "work",
            "--continue",
            &operation[..12],
        ]);
        command
    };
    let conflict = resume().args(["--compress", "2"]).output().unwrap();
    assert_eq!(conflict.status.code(), Some(2), "{conflict:?}");

    let previous = fixture.root().join("previous");
    let restored = success(fixture.restore("latest", &previous).output().unwrap());
    assert_eq!(restored["snapshot_id"], first_id);
    assert_eq!(fs::read(previous.join("notes")).unwrap(), b"previous");

    let result = success(
        resume()
            .args(["--memory-budget", "12 MiB"])
            .output()
            .unwrap(),
    );
    assert_eq!(result["operation_id"], operation.as_str());
    assert_ne!(result["snapshot_id"], operation.as_str());
    assert_eq!(success(pending())["entries"], serde_json::json!([]));
    let target = fixture.root().join("continued");
    let restored = success(fixture.restore("latest", &target).output().unwrap());
    assert_eq!(restored["snapshot_id"], result["snapshot_id"]);
    assert_eq!(restored["message"], "from first invocation");
    assert_eq!(fs::read(target.join("notes")).unwrap(), b"current");
    assert!(!target.join("changing").exists());
    assert!(!target.join("ignored").exists());
}

#[test]
fn preserves_an_existing_readonly_file_when_its_replacement_cannot_be_verified() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let source = root.join("source");
    let destination = root.join("restored");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&destination).unwrap();
    fs::write(source.join("report"), b"verified replacement").unwrap();
    fs::write(source.join("empty"), b"").unwrap();
    let existing = destination.join("report");
    fs::write(&existing, b"original").unwrap();
    let original_permissions = fs::metadata(&existing).unwrap().permissions();
    let mut readonly_permissions = original_permissions.clone();
    readonly_permissions.set_readonly(true);
    fs::set_permissions(&existing, readonly_permissions).unwrap();
    fixture.backup();

    let repository = root.join("storage/work");
    let pack = fs::read_dir(&repository)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.file_name().to_string_lossy().starts_with("pack-"))
        .unwrap();
    let mut damaged = fs::read(pack.path()).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(pack.path(), damaged).unwrap();

    let result = fixture
        .restore("latest", &destination)
        .arg("--overwrite")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    let diagnostic: Value = serde_json::from_slice(&result.stderr).unwrap();
    assert_eq!(diagnostic["data"]["failures"][0]["path"], "report");
    assert_eq!(
        diagnostic["data"]["restored_paths"],
        serde_json::json!(["empty"])
    );
    assert_eq!(fs::read(destination.join("empty")).unwrap(), b"");
    assert_eq!(fs::read(&existing).unwrap(), b"original");
    assert!(fs::metadata(&existing).unwrap().permissions().readonly());
    assert_eq!(fs::read_dir(destination).unwrap().count(), 2);
    fs::set_permissions(existing, original_permissions).unwrap();
}

#[cfg(windows)]
#[test]
fn restores_native_windows_readonly_metadata_and_preserves_a_locked_target() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::{Duration, SystemTime};

    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    let destination = fixture.root().join("restored");
    fs::create_dir(&source).unwrap();
    let source_file = source.join("report.Ps1");
    fs::write(&source_file, b"script").unwrap();
    let modified = SystemTime::UNIX_EPOCH + Duration::new(1_650_000_000, 600);
    fs::File::options()
        .write(true)
        .open(&source_file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let writable = fs::metadata(&source_file).unwrap().permissions();
    let mut readonly = writable.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&source_file, readonly).unwrap();
    fixture.backup();
    success(fixture.restore("latest", &destination).output().unwrap());
    let restored = destination.join("report.Ps1");
    assert!(fs::metadata(&restored).unwrap().permissions().readonly());
    assert_eq!(
        fs::metadata(&restored).unwrap().modified().unwrap(),
        modified
    );

    fs::set_permissions(&source_file, writable.clone()).unwrap();
    fs::write(&source_file, b"new script").unwrap();
    fixture.backup();
    let locked = fs::File::options()
        .read(true)
        .share_mode(0b011)
        .open(&restored)
        .unwrap();
    let result = fixture
        .restore("latest", &destination)
        .arg("--overwrite")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert_eq!(fs::read(&restored).unwrap(), b"script");
    assert!(fs::metadata(&restored).unwrap().permissions().readonly());
    assert_eq!(fs::read_dir(destination).unwrap().count(), 1);
    drop(locked);
    fs::set_permissions(restored, writable).unwrap();
}

#[test]
fn continuing_a_committed_operation_returns_its_original_snapshot() {
    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), b"original").unwrap();
    let first = fixture.backup();
    fs::write(source.join("report"), b"newer").unwrap();
    let second = fixture.backup();
    fs::remove_dir_all(source).unwrap();

    let operation = first["operation_id"].as_str().unwrap();
    for reference in [operation, &operation[..12]] {
        let replay = success(
            fixture
                .command()
                .args([
                    "backup",
                    "-s",
                    "local",
                    "-k",
                    "work",
                    "--continue",
                    reference,
                ])
                .output()
                .unwrap(),
        );
        assert_eq!(replay["operation_id"], first["operation_id"]);
        assert_eq!(replay["snapshot_id"], first["snapshot_id"]);
        assert_eq!(replay["file_count"], first["file_count"]);
        assert_eq!(replay["logical_bytes"], first["logical_bytes"]);
        assert_eq!(replay["uploaded_bytes"], 0);
    }

    let destination = fixture.root().join("latest");
    let latest = success(fixture.restore("latest", &destination).output().unwrap());
    assert_eq!(latest["snapshot_id"], second["snapshot_id"]);
    assert_eq!(fs::read(destination.join("report")).unwrap(), b"newer");
}

#[test]
fn restores_overlapping_literal_selections_from_a_unique_snapshot_prefix() {
    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir_all(source.join("notes")).unwrap();
    fs::write(source.join("notes/report"), "report").unwrap();
    fs::write(source.join("special[1]"), "literal name").unwrap();
    fs::write(source.join("special1"), "unselected").unwrap();
    let backup = fixture.backup();
    for object in fs::read_dir(fixture.root().join("storage/work")).unwrap() {
        let object = object.unwrap();
        if object.file_name().to_string_lossy().starts_with("changes-") {
            fs::remove_file(object.path()).unwrap();
        }
    }
    let id = backup["snapshot_id"].as_str().unwrap();
    let target = fixture.root().join("selected");
    let output = fixture
        .restore(&id[..12], &target)
        .args([
            "--only",
            "notes",
            "--only",
            "notes/report",
            "--only",
            "special[1]",
        ])
        .output()
        .unwrap();
    assert_eq!(success(output)["file_count"], 2);
    assert_eq!(
        fs::read_to_string(target.join("notes/report")).unwrap(),
        "report"
    );
    assert_eq!(
        fs::read_to_string(target.join("special[1]")).unwrap(),
        "literal name"
    );
    assert!(!target.join("special1").exists());

    let target = fixture.root().join("invalid");
    let output = fixture
        .restore(id, &target)
        .args(["--only", "notes", "--only", "missing"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stderr).unwrap()["data"]["code"],
        "snapshot_path_not_found"
    );
    assert!(!target.exists());
}

#[test]
fn json_restore_defaults_to_the_working_directory_and_resolves_repository_keys() {
    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), "saved report").unwrap();
    fixture.backup();
    fs::write(
        fixture.root().join("gib.toml"),
        "[repository]\nstorage = 'local'\nkey = 'work'\n[restore]\ntarget_path = 'configured'\n",
    )
    .unwrap();
    let invalid_calls = [
        (vec!["restore"], "--backup"),
        (vec!["restore", "--backup", "latest", "--only"], "--only"),
        (vec!["restore", "--backup", "latest", "--only="], "--only"),
    ];
    for (arguments, expected) in invalid_calls {
        let output = fixture.command().args(arguments).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty());
        let result: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(result["type"], "error");
        assert!(
            result["data"]["message"]
                .as_str()
                .unwrap()
                .contains(expected)
        );
        assert!(!fixture.root().join("configured").exists());
    }
    success(
        fixture
            .command()
            .args(["restore", "--backup", "latest"])
            .output()
            .unwrap(),
    );
    assert_eq!(
        fs::read_to_string(fixture.root().join("report")).unwrap(),
        "saved report"
    );
    assert!(!fixture.root().join("configured").exists());

    fs::write(
        fixture.root().join("gib.toml"),
        "[repository]\nstorage = 'local'\nkey = 'absent'\n",
    )
    .unwrap();
    success(
        fixture
            .command()
            .args([
                "restore",
                "--backup",
                "latest",
                "--key",
                "work",
                "--target-path",
                "explicit",
            ])
            .output()
            .unwrap(),
    );
    assert!(fixture.root().join("explicit/report").is_file());

    let working = fixture.root().join("Work");
    fs::create_dir(&working).unwrap();
    success(
        fixture
            .command()
            .current_dir(&working)
            .args([
                "restore",
                "--no-config",
                "-s",
                "local",
                "--backup",
                "latest",
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(
        fs::read_to_string(working.join("report")).unwrap(),
        "saved report"
    );
    let invalid = fixture.root().join("Invalid key");
    fs::create_dir(&invalid).unwrap();
    let failure = fixture
        .command()
        .current_dir(&invalid)
        .args([
            "restore",
            "--no-config",
            "-s",
            "local",
            "--backup",
            "latest",
        ])
        .output()
        .unwrap();
    assert_eq!(failure.status.code(), Some(2), "{failure:?}");
    assert!(String::from_utf8_lossy(&failure.stderr).contains("--key"));
}

#[cfg(unix)]
#[test]
fn restore_refuses_a_symlink_destination_and_an_unresolved_intermediate_link_alias() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let root = fixture.root();
    let source = root.join("source");
    fs::create_dir_all(source.join("dir")).unwrap();
    fs::write(source.join("report"), "independent").unwrap();
    symlink("..", source.join("dir/UP")).unwrap();
    symlink("dir/up/../outside", source.join("danger")).unwrap();
    fixture.backup();

    fs::create_dir_all(root.join("unrelated/existing")).unwrap();
    symlink("unrelated", root.join("alias")).unwrap();
    for suffix in ["existing", "missing"] {
        let output = fixture
            .restore("latest", &root.join("alias").join(suffix))
            .args(["--only", "report"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(!root.join("unrelated").join(suffix).join("report").exists());
    }
    assert!(!root.join("unrelated/missing").exists());

    let target = root.join("restored");
    let output = fixture.restore("latest", &target).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(result["data"]["status"], "restore_failed", "{result:?}");
    assert_eq!(result["data"]["failures"][0]["path"], "danger");
    assert!(fs::symlink_metadata(target.join("danger")).is_err());
    assert_eq!(
        fs::read_to_string(target.join("report")).unwrap(),
        "independent"
    );
}

#[test]
fn an_ambiguous_prefix_cannot_write_a_restore() {
    use std::collections::BTreeSet;

    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), "saved").unwrap();
    let mut seen = BTreeSet::new();
    let prefix = (0..17)
        .find_map(|_| {
            let backup = fixture.backup();
            let prefix = backup["snapshot_id"].as_str().unwrap()[..1].to_owned();
            (!seen.insert(prefix.clone())).then_some(prefix)
        })
        .expect("17 UUIDs share at least one first hex digit");
    let target = fixture.root().join("ambiguous");
    let output = fixture.restore(&prefix, &target).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(result["data"]["code"], "ambiguous_snapshot");
    assert!(!target.exists());
}

#[test]
fn tiny_chunk_targets_do_not_turn_small_files_into_large_manifests() {
    let fixture = Fixture::new();
    let source = fixture.root().join("source");
    fs::create_dir(&source).unwrap();
    let payload = vec![b'x'; 32 * 1024];
    fs::write(source.join("report"), &payload).unwrap();
    let outcome = success(
        fixture
            .command()
            .args([
                "backup",
                "-s",
                "local",
                "-k",
                "work",
                "-r",
                "source",
                "--chunk-size",
                "1",
                "--compress",
                "0",
                "--memory-budget",
                "128KiB",
            ])
            .output()
            .unwrap(),
    );
    assert!(
        outcome["uploaded_bytes"].as_u64().unwrap() < (payload.len() * 4) as u64,
        "{outcome:?}"
    );
    let target = fixture.root().join("target");
    success(fixture.restore("latest", &target).output().unwrap());
    assert_eq!(fs::read(target.join("report")).unwrap(), payload);
}
