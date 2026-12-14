use super::*;
use log_backup::json_output;

#[test]
fn log_continues_the_same_interrupted_backup() {
    let server = s3::S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let before = set_up_repository(root, &server);
    let mut terminal = spawn_dashboard(root);
    let (entered, release) = server.hold_next_pack_write();
    start_backup(&mut terminal);
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    terminal.wait_for_screen("Storing data");
    terminal.send("\x03");
    terminal.wait_for_screen("Canceling backup.");
    release.send(()).unwrap();
    terminal.wait_for_screen("Continue backup");

    let pending = pending_backups(root);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["status"], "resumable");
    let operation = pending[0]["operation_id"].as_str().unwrap();
    terminal.wait_for_screen(operation);
    assert_eq!(json_output(root, &["log"]), before);

    let (entered, release) = server.hold_next_generation();
    terminal.click_text("Enter Continue backup");
    terminal.wait_for_screen("Publishing snapshot");
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    release.send(()).unwrap();
    assert_committed(&mut terminal, root, operation);
}

#[test]
fn log_checks_an_uncertain_backup_that_has_already_committed() {
    let server = s3::S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let before = set_up_repository(root, &server);
    let mut terminal = spawn_dashboard(root);
    server.bucket.lock().unwrap().generation_fault = s3::GenerationFault::DeliverLate;
    start_backup(&mut terminal);
    terminal.wait_for_screen("Backup publication unconfirmed");

    let pending = pending_backups(root);
    assert_eq!(pending.len(), 1);
    let operation = pending[0]["operation_id"].as_str().unwrap();
    terminal.wait_for_screen(operation);
    assert_eq!(json_output(root, &["log"]), before);

    assert!(server.deliver_late_generation());
    let committed = json_output(root, &["log"]);
    assert_eq!(committed.as_array().unwrap().len(), 2);
    assert!(pending_backups(root).is_empty());
    std::fs::rename(root.join("source"), root.join("moved-source")).unwrap();

    terminal.wait_for_screen("Check and continue");
    terminal.send("\r");
    assert_eq!(assert_committed(&mut terminal, root, operation), committed);
}

#[test]
fn log_can_resume_after_a_storage_error_with_a_durable_checkpoint() {
    let server = s3::S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let before = set_up_repository(root, &server);
    let config = root.join("gib.toml");
    let project = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{project}concurrency = 1\n")).unwrap();
    for index in 0..8 {
        std::fs::write(
            root.join("source").join(format!("file-{index}")),
            vec![index; 1024 * 1024],
        )
        .unwrap();
    }
    let mut terminal = spawn_dashboard(root);
    terminal.deadline = Instant::now() + Duration::from_secs(10);
    server.bucket.lock().unwrap().deny_pack_write = true;

    start_backup(&mut terminal);
    terminal.wait_for_screen("Backup failed");
    terminal.wait_for_screen("HTTP 403");
    terminal.wait_for_screen("Continue backup");
    let pending = pending_backups(root);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["status"], "resumable");
    let operation = pending[0]["operation_id"].as_str().unwrap();
    terminal.wait_for_screen(operation);
    assert_eq!(json_output(root, &["log"]), before);

    server.bucket.lock().unwrap().deny_pack_write = false;
    terminal.click_text("Enter Continue backup");
    assert_committed(&mut terminal, root, operation);
}

#[test]
fn log_reports_backup_metrics_and_warnings_after_publication() {
    let server = s3::S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    set_up_repository(root, &server);
    let _socket =
        std::os::unix::net::UnixListener::bind(root.join("source/ignored\x1b[31m")).unwrap();
    let mut terminal = spawn_dashboard(root);
    terminal.deadline = Instant::now() + Duration::from_secs(10);
    server.bucket.lock().unwrap().deny_pending_removal = true;

    start_backup(&mut terminal);
    terminal.wait_for_screen("Committed snapshot");
    terminal.wait_for_screen("warnings");
    terminal.click_text("O Backup result");
    terminal.wait_for_screen("1 file");
    terminal.wait_for_screen("in snapshot");
    terminal.wait_for_screen("Operation ");
    terminal.wait_for_screen("Skipped unsupported socket ignored");
    terminal.wait_for_screen("Cleanup warning");
    terminal.wait_for_screen("HTTP 403");

    terminal.send("\x1b");
    terminal.text_position_on_line("Dashboard backup", |line| line.contains('›'));
    let inventory = json_output(root, &["log"]);
    assert_eq!(inventory[0]["comment"], "Dashboard backup");
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!terminal.output().contains("ignored\x1b[31m"));
}

#[test]
fn log_checks_an_uncertain_first_clear_backup_with_a_password_file() {
    let server = s3::S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register_s3_storage(root, &server);
    std::fs::create_dir(root.join("source")).unwrap();
    std::fs::write(root.join("source/report"), b"first clear backup").unwrap();
    std::fs::write(
        root.join("gib.toml"),
        "[repository]\nstorage = 'cloud'\nkey = 'work'\n[backup]\nroot_path = 'source'\ncomment = 'Project default'\n",
    )
    .unwrap();
    let unused_password = "unused-for-clear-recovery";
    std::fs::write(root.join("password"), unused_password).unwrap();
    let args = ["log", "--password-file", "password"];
    let mut terminal = Terminal::spawn_with_width(root, &args, 148, |cli| {
        cli.current_dir(root);
    });
    terminal.deadline = Instant::now() + Duration::from_secs(12);
    terminal.wait_for_screen("N New backup");
    server.bucket.lock().unwrap().generation_fault = s3::GenerationFault::DeliverLate;

    start_backup(&mut terminal);
    terminal.wait_for_screen("Backup publication unconfirmed");
    let pending = pending_backups(root);
    assert_eq!(pending.len(), 1);
    let operation = pending[0]["operation_id"].as_str().unwrap();
    terminal.wait_for_screen(operation);
    assert_eq!(json_output(root, &["log"]), serde_json::json!([]));

    assert!(server.deliver_late_generation());
    terminal.wait_for_screen("Check and continue");
    terminal.send("\r");
    terminal.wait_for_screen("Committed snapshot");
    let inventory = json_output(root, &["log"]);
    assert_eq!(inventory.as_array().unwrap().len(), 1);
    assert_eq!(inventory[0]["comment"], "Dashboard backup");
    terminal.text_position_on_line("Dashboard backup", |line| line.contains('›'));
    terminal.send("o");
    terminal.wait_for_screen(&format!("Operation {operation}"));
    terminal.send("\x1bq");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!terminal.output().contains(unused_password));
}

fn register_s3_storage(root: &Path, server: &s3::S3Fixture) {
    json_output(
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
}

fn set_up_repository(root: &Path, server: &s3::S3Fixture) -> Value {
    register_s3_storage(root, server);
    let source = root.join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("report"), b"previous payload").unwrap();
    json_output(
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
    std::fs::write(source.join("report"), b"payload staged by the dashboard").unwrap();
    std::fs::write(
        root.join("gib.toml"),
        "[repository]\nstorage = 'cloud'\nkey = 'work'\n[backup]\nroot_path = 'source'\ncomment = 'Project default'\n",
    )
    .unwrap();
    json_output(root, &["log"])
}

fn spawn_dashboard(root: &Path) -> Terminal {
    let mut terminal = Terminal::spawn_with_width(root, &["log"], 148, |cli| {
        cli.current_dir(root);
    });
    terminal.deadline = Instant::now() + Duration::from_secs(20);
    terminal.wait_for_screen("Previous backup");
    terminal
}

fn start_backup(terminal: &mut Terminal) {
    terminal.send("n");
    terminal.wait_for_screen("Source root");
    terminal.wait_for_screen("Project default");
    terminal.send("\t\x01Dashboard backup\r");
    terminal.wait_for_screen("Review backup");
    terminal.send("y");
}

fn pending_backups(root: &Path) -> Vec<Value> {
    json_output(root, &["backup", "pending"])["entries"]
        .as_array()
        .unwrap()
        .clone()
}

fn assert_committed(terminal: &mut Terminal, root: &Path, operation: &str) -> Value {
    terminal.wait_for_screen("Committed snapshot");
    let inventory = json_output(root, &["log"]);
    assert_eq!(inventory.as_array().unwrap().len(), 2);
    assert_eq!(inventory[0]["comment"], "Dashboard backup");
    assert_eq!(inventory[1]["comment"], "Previous backup");
    let published = &inventory[0]["snapshot_id"];
    terminal.wait_for_screen(published.as_str().unwrap());
    terminal.text_position_on_line("Dashboard backup", |line| line.contains('›'));
    assert!(pending_backups(root).is_empty());

    let confirmation = json_output(root, &["backup", "--continue", operation]);
    assert_eq!(confirmation["operation_id"], operation);
    assert_eq!(confirmation["snapshot_id"], *published);
    assert_eq!(json_output(root, &["log"]), inventory);
    terminal.send("o");
    terminal.wait_for_screen(&format!("Operation {operation}"));
    terminal.send("\x1b");
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    inventory
}
