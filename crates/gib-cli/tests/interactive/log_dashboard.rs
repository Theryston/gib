use super::*;

#[test]
fn log_dashboard_displays_an_empty_repository_and_restores_the_terminal() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register_log_storage(root);
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(gib_core::Repository::init(
            gib_core::Storage::local(root.join("storage/work")).unwrap(),
        ))
        .unwrap();

    let mut terminal = Terminal::spawn_with(root, &["log", "-s", "local", "-k", "work"], |cli| {
        cli.current_dir(root);
    });
    terminal.wait_for_screen("Backup dashboard");
    terminal.wait_for_screen("Storage local");
    terminal.wait_for_screen("Repository work");
    terminal.wait_for_screen("No snapshots yet");
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    for sequence in ["\x1b[?1049l", "\x1b[?2004l", "\x1b[?1006l", "\x1b[?25h"] {
        assert!(
            terminal.output().contains(sequence),
            "{}",
            terminal.output()
        );
    }
}

fn register_log_storage(root: &Path) {
    log_fixture_command(
        root,
        &[
            "storage", "add", "-n", "local", "-t", "local", "--path", "storage",
        ],
    );
}

fn log_fixture_command(root: &Path, args: &[&str]) -> std::process::Output {
    let output = Command::new(env!("CARGO_BIN_EXE_gib"))
        .current_dir(root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .args(["--mode", "json"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    output
}

#[test]
fn log_dashboard_lists_newest_first_and_shows_details_for_the_selected_row() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register_log_storage(root);
    std::fs::create_dir(root.join("source")).unwrap();
    log_fixture_command(root, &["config", "-a", "Log Author <author@example.org>"]);
    std::fs::write(root.join("source/payload.txt"), b"abc").unwrap();
    let older = log_fixture_backup(root, "first snapshot");
    std::fs::remove_file(root.join("source/payload.txt")).unwrap();
    let latest = log_fixture_backup(root, "empty snapshot");
    std::fs::remove_dir(root.join("source")).unwrap();

    let mut terminal =
        Terminal::spawn_with_width(root, &["log", "-s", "local", "-k", "work"], 140, |cli| {
            cli.current_dir(root).env("TZ", "UTC-07");
        });
    terminal.wait_for_screen(&latest);
    terminal.wait_for_screen("Author Log Author <author@example.org>");
    terminal.wait_for_screen("Size 0 B");
    terminal.wait_for_screen("+07:00");
    let older_row = terminal.text_position("first snapshot").1;
    let latest_row = terminal
        .text_position_on_line("empty snapshot", |line| line.contains('›'))
        .1;
    assert!(latest_row < older_row);
    terminal.click_text("first snapshot");
    terminal.wait_for_screen(&older);
    terminal.wait_for_screen("Size 3 B");
    terminal.send("\x1b[A");
    terminal.wait_for_screen(&latest);
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
}

fn log_fixture_backup(root: &Path, comment: &str) -> String {
    let result = log_fixture_command(
        root,
        &[
            "backup", "-s", "local", "-k", "work", "-r", "source", "-m", comment,
        ],
    );
    let output = String::from_utf8(result.stdout).unwrap();
    output
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find_map(|event| {
            (event["type"] == "output")
                .then(|| event["data"]["snapshot_id"].as_str().unwrap().to_owned())
        })
        .unwrap()
}

#[test]
fn log_dashboard_filters_and_preserves_selection_during_refresh_at_narrow_width() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register_log_storage(root);
    std::fs::create_dir(root.join("source")).unwrap();
    let older = log_fixture_backup(root, "first backup");

    let mut terminal =
        Terminal::spawn_with_width(root, &["log", "-s", "local", "-k", "work"], 48, |cli| {
            cli.current_dir(root);
        });
    terminal.wait_for_screen("first backup");
    let newest = log_fixture_backup(root, "second backup");
    terminal.click_text("R Refresh");
    terminal.wait_for_screen("second backup");
    terminal.wait_for_screen("Snapshot details");
    terminal.wait_for_screen(&older);
    terminal.wait_for_screen("Browse files");
    terminal.send("/");
    terminal.wait_for_screen("Filter by snapshot ID or comment");
    terminal.send("missing");
    terminal.wait_for_screen("No matching snapshots");
    terminal.send("\x1b");
    terminal.wait_for_screen("second backup");
    terminal.send("/SECOND\r");
    terminal.wait_for_screen("/ SECOND");
    terminal.wait_for_screen("Browse files");
    terminal.text_position_on_line("second backup", |line| line.contains('›'));
    terminal.send("\x1b");
    terminal.wait_for_screen("first backup");
    terminal.send(&format!("/{}\r", &newest[24..]));
    terminal.text_position_on_line("second backup", |line| line.contains('›'));
    terminal.send("\r");
    terminal.wait_for_screen(&newest);
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
}

#[test]
fn log_dashboard_browses_folder_pages_in_the_exact_selected_snapshot() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register_log_storage(root);
    let source = root.join("source");
    std::fs::create_dir_all(source.join("saved-folder")).unwrap();
    std::fs::write(source.join("saved-folder/saved-file.txt"), b"previous").unwrap();
    for index in 0..64 {
        std::fs::create_dir(source.join(format!("folder-{index:02}"))).unwrap();
    }
    let saved = log_fixture_backup(root, "snapshot to browse");
    let mut terminal = Terminal::spawn_with(root, &["log", "-s", "local", "-k", "work"], |cli| {
        cli.current_dir(root);
    });
    terminal.wait_for_screen("snapshot to browse");
    std::fs::remove_dir_all(source.join("saved-folder")).unwrap();
    std::fs::write(source.join("new-only"), b"published later").unwrap();
    log_fixture_backup(root, "another snapshot");

    terminal.send("\x1b[C");
    terminal.wait_for_screen(&saved);
    terminal.wait_for_screen("folder-00/");
    terminal.send("\x1b[F");
    terminal.wait_for_screen("Load more entries");
    terminal.send("\r");
    terminal.wait_for_screen("saved-folder/");
    terminal.click_text("saved-folder/");
    terminal.send("s");
    terminal.wait_for_screen("0 selected");
    terminal.text_position_on_line("[ ] saved-folder/", |line| line.contains('›'));
    terminal.send("\x1b");
    terminal.wait_for_screen("S Restore selected paths");
    terminal.text_position_on_line("saved-folder/", |line| line.contains('›'));
    terminal.send("\r");
    terminal.wait_for_screen("Path /saved-folder");
    terminal.wait_for_screen("saved-file.txt");

    terminal.send("s");
    terminal.wait_for_screen("Path /saved-folder");
    terminal.wait_for_screen("[ ] saved-file.txt");
    terminal.send("\x1b[D");
    terminal.text_position_on_line("[ ] saved-folder/", |line| line.contains('›'));
    terminal.send("\x1b");
    terminal.wait_for_screen("S Restore selected paths");
    terminal.wait_for_screen("Path /saved-folder");
    terminal.wait_for_screen("saved-file.txt");
    terminal.send("\x1b");
    terminal.wait_for_screen("saved-folder/");
    terminal.send("\x1b");
    terminal.wait_for_screen("snapshot to browse");
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!source.join("saved-folder").exists());
}

#[test]
fn log_dashboard_reports_a_directory_read_failure_and_retries_in_place() {
    let server = s3::S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    log_fixture_command(
        root,
        &[
            "storage",
            "add",
            "-n",
            "local",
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
    std::fs::create_dir_all(root.join("source/reports")).unwrap();
    std::fs::write(root.join("source/reports/annual.txt"), b"saved report").unwrap();
    log_fixture_backup(root, "reports snapshot");

    let mut terminal = Terminal::spawn_with(root, &["log", "-s", "local", "-k", "work"], |cli| {
        cli.current_dir(root);
    });
    terminal.wait_for_screen("reports snapshot");
    terminal.send("\r");
    terminal.wait_for_screen("reports/");
    server.bucket.lock().unwrap().deny_read = true;
    terminal.send("\r");
    terminal.wait_for_screen("Could not read directory /reports.");
    terminal.wait_for_screen("Path /");
    terminal.wait_for_screen("R Retry directory");
    server.bucket.lock().unwrap().deny_read = false;
    terminal.send("r");
    terminal.wait_for_screen("Path /reports");
    terminal.wait_for_screen("annual.txt");
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
}

#[path = "log_dashboard_restore.rs"]
mod restore;
