use super::*;

#[test]
fn log_backup_reviews_changes_then_selects_the_committed_snapshot() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    command(
        root,
        &[
            "storage", "add", "-n", "local", "-t", "local", "--path", "storage",
        ],
    );
    command(
        root,
        &[
            "storage",
            "add",
            "-n",
            "archive",
            "-t",
            "local",
            "--path",
            "chosen/archive",
        ],
    );
    command(
        root,
        &["config", "-a", "Backup Author <backup@example.org>"],
    );
    let password = "backup-dashboard-passphrase";
    std::fs::write(root.join("password"), password).unwrap();
    let access = gib_core::RepositoryAccess::default()
        .encrypt_on_creation()
        .with_password(password.as_bytes());
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(gib_core::Repository::init_with_access(
            gib_core::Storage::local(root.join("storage/work")).unwrap(),
            &access,
        ))
        .unwrap();
    std::fs::create_dir_all(root.join("settings")).unwrap();
    std::fs::create_dir_all(root.join("chosen/ignored")).unwrap();
    std::fs::write(root.join("chosen/report.txt"), b"from the edited source").unwrap();
    std::fs::write(root.join("chosen/ignored/file.txt"), b"project ignore").unwrap();
    std::fs::write(root.join("chosen/archive/payload"), b"storage data").unwrap();
    std::fs::write(
        root.join("settings/backup.toml"),
        "[repository]\nstorage = 'local'\nkey = 'work'\n[backup]\nroot_path = 'initial'\ncomment = 'Initial comment'\nignore = ['ignored']\n",
    )
    .unwrap();

    let args = [
        "log",
        "--config",
        "settings/backup.toml",
        "--password-file",
        "password",
    ];
    let mut terminal = Terminal::spawn_with_width(root, &args, 148, |cli| {
        cli.current_dir(root);
    });
    terminal.deadline = Instant::now() + Duration::from_secs(30);
    terminal.wait_for_screen("No snapshots yet");
    terminal.send("/");
    terminal.wait_for_screen("Enter Done");
    terminal.send("hide results\r");
    terminal.wait_for_screen("N New backup");
    terminal.send("n");
    terminal.wait_for_screen("settings/initial");
    terminal.wait_for_screen("Initial comment");
    terminal.send("\x01chosen\t\x01Reviewed report\r");
    terminal.wait_for_screen("Review backup");
    terminal.wait_for_screen(&format!("Source root {}", root.join("chosen").display()));
    terminal.wait_for_screen("Storage local");
    terminal.wait_for_screen("Repository key work");
    terminal.wait_for_screen("Comment Reviewed report");
    assert_eq!(json_output(root, &args), serde_json::json!([]));
    terminal.send("\r");
    terminal.wait_for_screen("New backup");
    assert_eq!(json_output(root, &args), serde_json::json!([]));
    terminal.send("\r");
    terminal.wait_for_screen("Review backup");
    terminal.send("y");
    terminal.wait_for_screen("Committed snapshot");
    terminal.wait_for_screen("Author Backup Author <backup@example.org>");
    let output = json_output(root, &args);
    let entries = output.as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["comment"], "Reviewed report");
    let id = entries[0]["snapshot_id"].as_str().unwrap();
    terminal.wait_for_screen(id);
    terminal.text_position_on_line("Reviewed report", |line| line.contains('›'));
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!terminal.output().contains(password));

    command(
        root,
        &[
            "restore",
            "-s",
            "local",
            "-k",
            "work",
            "--backup",
            id,
            "--target-path",
            "restored",
            "--password-file",
            "password",
        ],
    );
    assert_eq!(
        std::fs::read(root.join("restored/report.txt")).unwrap(),
        b"from the edited source"
    );
    assert!(!root.join("restored/ignored").exists());
    assert!(!root.join("restored/archive").exists());
}

fn command(root: &Path, args: &[&str]) -> std::process::Output {
    let output = Command::new(env!("CARGO_BIN_EXE_gib"))
        .current_dir(root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .args(["--mode", "json"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?} : {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

pub(super) fn json_output(root: &Path, args: &[&str]) -> Value {
    String::from_utf8(command(root, args).stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find_map(|event| (event["type"] == "output").then(|| event["data"].clone()))
        .unwrap()
}

#[test]
fn log_backup_waits_for_cooperative_cancellation_and_returns_to_history() {
    let server = s3::S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    command(
        root,
        &[
            "storage",
            "add",
            "-n",
            "cloud",
            "-t",
            "s3",
            "--region",
            s3::REGION,
            "--bucket",
            s3::BUCKET,
            "--access-key",
            s3::ACCESS_KEY,
            "--secret-key",
            s3::SECRET_KEY,
            "--endpoint",
            &server.endpoint,
        ],
    );
    std::fs::create_dir(root.join("source")).unwrap();
    std::fs::write(root.join("source/report"), b"previous payload").unwrap();
    command(
        root,
        &[
            "backup",
            "-s",
            "cloud",
            "-k",
            "work",
            "-r",
            "source",
            "-m",
            "Previous backup",
        ],
    );
    std::fs::write(
        root.join("source/report"),
        b"more payload for the new backup",
    )
    .unwrap();
    std::fs::write(
        root.join("gib.toml"),
        "[repository]\nstorage = 'cloud'\nkey = 'work'\n[backup]\nroot_path = 'source'\n",
    )
    .unwrap();
    let args = ["log"];
    let before = json_output(root, &args);
    let mut terminal = Terminal::spawn_with(root, &args, |cli| {
        cli.current_dir(root);
    });
    terminal.deadline = Instant::now() + Duration::from_secs(15);
    terminal.wait_for_screen("Previous backup");
    let (entered, release) = server.hold_next_pack_write();
    terminal.send("n");
    terminal.wait_for_screen("Source root");
    terminal.send("\r");
    terminal.wait_for_screen("Review backup");
    terminal.send("y");
    terminal.wait_for_screen("Storing data");
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    terminal.wait_for_screen("Files checked 1");
    terminal.send("qn\x03");
    terminal.wait_for_screen("Canceling backup. Waiting for the operation to finish");
    release.send(()).unwrap();
    terminal.wait_for_screen("Backup canceled");
    terminal.wait_for_screen("Canceled before publication.");
    assert_eq!(json_output(root, &args), before);
    terminal.send("\x1b");
    terminal.wait_for_screen("Previous backup");
    terminal.click_text("N New backup");
    terminal.wait_for_screen("Source root");
    terminal.send("\x1b");
    terminal.wait_for_screen("Previous backup");
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
}
