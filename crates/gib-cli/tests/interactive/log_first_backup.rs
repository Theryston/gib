use super::*;

const LOG: &[&str] = &["log"];

#[test]
fn log_dashboard_creates_its_first_clear_backup_only_after_confirmation() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register(root);
    let repository = root.join("storage/work");
    std::fs::write(root.join("password"), "unused-clear-creation-password").unwrap();
    let mut terminal = open(root, &["log", "--password-file", "password"]);

    terminal.wait_for_screen("Repository is uninitialized");
    terminal.wait_for_screen("N New backup");
    assert!(!repository.exists());
    terminal.send("n");
    terminal.wait_for_screen("New backup");
    terminal.send("\r");
    terminal.wait_for_screen("Review backup");
    terminal.wait_for_screen(&format!("Source root {}", root.join("source").display()));
    terminal.wait_for_screen("Storage local");
    terminal.wait_for_screen("Repository key work");
    terminal.wait_for_screen("Protection Clear");
    terminal.send("\r");
    terminal.wait_for_screen("New backup");
    terminal.send("\x1b");
    terminal.wait_for_screen("Repository is uninitialized");
    assert!(!repository.exists());
    assert_error(root, LOG, "repository_error");

    terminal.send("n");
    terminal.wait_for_screen("New backup");
    terminal.send("\r");
    terminal.wait_for_screen("Review backup");
    terminal.send("y");
    terminal.wait_for_screen("Committed snapshot");
    let id = snapshot(root, LOG);
    terminal.text_position_on_line("First backup", |line| line.contains('›'));
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    restore(root, &id, &[]);
}

#[test]
fn log_dashboard_confirms_a_hidden_password_and_reopens_its_first_encrypted_snapshot() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register(root);
    let repository = root.join("storage/work");
    let mut terminal = open(root, LOG);
    terminal.wait_for_screen("N New backup");
    terminal.send("n");
    terminal.wait_for_screen("Protection Clear");
    terminal.send("\t\t ");
    terminal.wait_for_screen("Protection Encrypted");
    terminal.send("\r");
    terminal.wait_for_screen("New repository password");
    terminal.send("\r");
    terminal.wait_for_screen("A repository password must contain");
    let password = "secret-first-backup-passphrase";
    let mismatch = "secret-mismatched-passphrase";
    terminal.send(&format!("{password}\r"));
    terminal.wait_for_screen("Confirm repository password");
    terminal.send(&format!("{mismatch}\r"));
    terminal.wait_for_screen("Passwords do not match");
    assert!(!repository.exists());
    terminal.send(&format!("{password}\r"));
    terminal.wait_for_screen("Review backup");
    terminal.wait_for_screen("Protection Encrypted");
    assert!(!repository.exists());
    terminal.send("y");

    terminal.wait_for_screen("Committed snapshot");
    terminal.wait_for_screen("N New backup");
    terminal.text_position_on_line("First backup", |line| line.contains('›'));
    terminal.send("b");
    terminal.wait_for_screen("report");
    terminal.send("\x1b");
    terminal.wait_for_screen("N New backup");
    terminal.send("n");
    terminal.wait_for_screen("New backup");
    terminal.send("\r");
    terminal.wait_for_screen("Review backup");
    terminal.wait_for_screen("Protection Encrypted");
    terminal.send("\x1b");
    terminal.wait_for_screen("New backup");
    terminal.send("\x1b");
    terminal.wait_for_screen("N New backup");
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!terminal.output().contains(password));
    assert!(!terminal.output().contains(mismatch));

    assert_error(root, LOG, "repository_password_required");
    std::fs::write(root.join("password"), format!("{password}\r\n")).unwrap();
    let id = snapshot(root, &["log", "--password-file", "password"]);
    restore(root, &id, &["--password-file", "password"]);
}

#[test]
fn log_dashboard_uses_a_password_file_for_explicit_encrypted_creation() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register(root);
    std::fs::write(root.join("password"), "first-backup-file-password\r\n").unwrap();
    let args = ["log", "--password-file", "password"];
    let mut terminal = open(root, &args);
    terminal.wait_for_screen("N New backup");
    terminal.send("n");
    terminal.wait_for_screen("Protection Clear");
    terminal.click_text("Protection Clear");
    terminal.wait_for_screen("Protection Encrypted");
    terminal.send("\r");
    terminal.wait_for_screen("Review backup");
    assert!(!root.join("storage/work").exists());
    terminal.send("y");
    terminal.wait_for_screen("Committed snapshot");
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!terminal.output().contains("first-backup-file-password"));

    let id = snapshot(root, &args);
    restore(root, &id, &["--password-file", "password"]);
}

#[test]
fn log_dashboard_shows_repository_errors_without_offering_initialization() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register(root);
    std::fs::write(root.join("password"), "repository-file-password").unwrap();
    let args = ["log", "--password-file", "password"];
    let repository = root.join("storage/work");
    std::fs::create_dir_all(repository.join("indexes")).unwrap();

    for index in ["backups", "chunks"] {
        std::fs::write(repository.join("indexes").join(index), "legacy index").unwrap();
    }
    verify_unavailable(root, &args, "Legacy Gib repository");
    assert!(!repository.join(".gib-repository").exists());

    let marker = repository.join(".gib-repository");
    std::fs::write(&marker, b"GIBREPO\0\x63\0\0\0").unwrap();
    verify_unavailable(root, &args, "Unsupported Gib repository format 99");
    std::fs::write(&marker, "broken marker").unwrap();
    verify_unavailable(root, &args, "Invalid Gib repository metadata");

    std::fs::remove_dir_all(&repository).unwrap();
    std::fs::write(&repository, "occupied path").unwrap();
    verify_unavailable(root, &args, "Not a directory");
    verify_unavailable(root, LOG, "Not a directory");
    assert_eq!(
        std::fs::read_to_string(repository).unwrap(),
        "occupied path"
    );
}

#[test]
fn log_dashboard_reloads_the_winning_policy_after_concurrent_initialization() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register(root);
    let mut terminal = open(root, LOG);
    terminal.wait_for_screen("N New backup");
    terminal.send("n");
    terminal.wait_for_screen("Protection Clear");
    terminal.send("\t\t \r");
    terminal.wait_for_screen("New repository password");
    terminal.send("competing-password\r");
    terminal.wait_for_screen("Confirm repository password");
    terminal.send("competing-password\r");
    terminal.wait_for_screen("Review backup");

    let storage = gib_core::Storage::local(root.join("storage/work")).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime
        .block_on(gib_core::Repository::init(storage))
        .unwrap();
    terminal.send("y");
    terminal.wait_for_screen("Clear repository policy");
    assert_eq!(output(root, LOG), serde_json::json!([]));

    terminal.send("\r");
    terminal.wait_for_screen("No snapshots yet");
    terminal.wait_for_screen("N New backup");
    terminal.send("n");
    terminal.wait_for_screen("New backup");
    terminal.send("\r");
    terminal.wait_for_screen("Protection Clear");
    terminal.send("y");
    terminal.wait_for_screen("Committed snapshot");
    snapshot(root, LOG);
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!terminal.output().contains("competing-password"));
}

#[test]
fn log_dashboard_unlocks_the_winning_concurrent_encrypted_repository() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register(root);
    let mut terminal = open(root, LOG);
    terminal.wait_for_screen("N New backup");
    terminal.send("n");
    terminal.wait_for_screen("Protection Clear");
    terminal.send("\t\t \r");
    terminal.wait_for_screen("New repository password");
    let attempted = "first-initializer-password";
    terminal.send(&format!("{attempted}\r"));
    terminal.wait_for_screen("Confirm repository password");
    terminal.send(&format!("{attempted}\r"));
    terminal.wait_for_screen("Review backup");

    let password = "winning-repository-password";
    let storage = gib_core::Storage::local(root.join("storage/work")).unwrap();
    let access = gib_core::RepositoryAccess::default()
        .encrypt_on_creation()
        .with_password(password.as_bytes());
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(gib_core::Repository::init_with_access(storage, &access))
        .unwrap();

    terminal.send("y");
    terminal.wait_for_screen("Backup failed");
    terminal.send("\r");
    terminal.wait_for_screen("Unlock repository");
    terminal.wait_for_screen("Could not authenticate the repository key");
    terminal.send(&format!("{password}\r"));
    terminal.wait_for_screen("No snapshots yet");
    terminal.send("n");
    terminal.wait_for_screen("New backup");
    terminal.send("\r");
    terminal.wait_for_screen("Protection Encrypted");
    terminal.send("y");
    terminal.wait_for_screen("Committed snapshot");
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    for secret in [attempted, password] {
        assert!(!terminal.output().contains(secret));
    }

    std::fs::write(root.join("password"), password).unwrap();
    snapshot(root, &["log", "--password-file", "password"]);
}

#[test]
fn log_backup_review_exposes_the_destination_and_a_long_source_in_a_short_terminal() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register(root);
    let source = format!("{}/review-source-end", "nested directory/".repeat(34));
    std::fs::create_dir_all(root.join(&source)).unwrap();
    std::fs::write(
        root.join("gib.toml"),
        format!("[repository]\nstorage='local'\nkey='work'\n[backup]\nroot_path='{source}'\n"),
    )
    .unwrap();
    let mut terminal = Terminal::spawn_with_size(root, LOG, (46, 11), |command| {
        command.current_dir(root);
    });
    terminal.wait_for_screen("N New backup");
    terminal.send("n");
    terminal.wait_for_screen("Source root");
    terminal.send("\r");
    terminal.wait_for_screen("Review backup");
    terminal.wait_for_screen("Storage local");
    terminal.wait_for_screen("Repository key work");
    terminal.wait_for_screen("Protection Clear");

    terminal.wait_for_screen("Scroll to review");
    terminal.send("y\x1b[F");
    terminal.wait_for_screen("review-source-end");
    terminal.wait_for_screen("Repository key work");
    assert!(!root.join("storage/work").exists());
    terminal.send("y");
    terminal.wait_for_screen("Committed snapshot");
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
}

#[test]
fn log_backup_waits_for_room_to_review_the_destination_and_protection() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register(root);
    let mut terminal = Terminal::spawn_with_size(root, LOG, (46, 6), |command| {
        command.current_dir(root);
    });
    terminal.wait_for_screen("N New backup");
    terminal.send("n");
    terminal.wait_for_screen("New backup");
    terminal.send("\r");
    terminal.wait_for_screen("Review backup");
    terminal.wait_for_screen("Enlarge terminal to approve");
    terminal.send("\x1b[Fy");
    terminal.wait_for_screen("Enlarge terminal to approve");
    terminal.send("\x1b");
    terminal.wait_for_screen("New backup");
    terminal.send("\x1b");
    terminal.wait_for_screen("N New backup");
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!root.join("storage/work").exists());
}

fn verify_unavailable(root: &Path, args: &[&str], error: &str) {
    let mut terminal = open(root, args);
    terminal.wait_for_screen("Snapshot history unavailable");
    terminal.wait_for_screen(error);
    terminal.send("nq");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!terminal.output().contains("New backup"));
}

fn register(root: &Path) {
    output(
        root,
        &[
            "storage", "add", "-n", "local", "-t", "local", "--path", "storage",
        ],
    );
    std::fs::create_dir(root.join("source")).unwrap();
    std::fs::write(root.join("source/report"), "initial content").unwrap();
    std::fs::write(
        root.join("gib.toml"),
        "[repository]\nstorage = 'local'\nkey = 'work'\n[backup]\nroot_path = 'source'\ncomment = 'First backup'\n",
    )
    .unwrap();
}

fn open(root: &Path, args: &[&str]) -> Terminal {
    let mut terminal = Terminal::spawn_with_width(root, args, 128, |command| {
        command.current_dir(root);
    });
    terminal.deadline = Instant::now() + Duration::from_secs(25);
    terminal
}

fn execute(root: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_gib"))
        .current_dir(root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .args(["--mode", "json"])
        .args(args)
        .output()
        .unwrap()
}

fn output(root: &Path, args: &[&str]) -> Value {
    let response = execute(root, args);
    assert!(response.status.success(), "{args:?} {response:?}");
    String::from_utf8(response.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find_map(|event| (event["type"] == "output").then(|| event["data"].clone()))
        .unwrap()
}

fn assert_error(root: &Path, args: &[&str], expected: &str) {
    let response = execute(root, args);
    assert!(!response.status.success(), "{args:?} {response:?}");
    let event: Value = serde_json::from_slice(&response.stderr).unwrap();
    assert_eq!(event["data"]["code"], expected);
}

fn snapshot(root: &Path, args: &[&str]) -> String {
    let inventory = output(root, args);
    let entries = inventory.as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["comment"], "First backup");
    entries[0]["snapshot_id"].as_str().unwrap().to_owned()
}

fn restore(root: &Path, id: &str, access: &[&str]) {
    let mut args = vec![
        "restore",
        "-s",
        "local",
        "-k",
        "work",
        "--backup",
        id,
        "--target-path",
        "restored",
    ];
    args.extend_from_slice(access);
    output(root, &args);
    assert_eq!(
        std::fs::read_to_string(root.join("restored/report")).unwrap(),
        "initial content"
    );
}
