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

fn set_up_repository(root: &Path, server: &s3::S3Fixture) -> Value {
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
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    inventory
}
