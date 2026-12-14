use std::fs;

use super::*;

#[test]
fn log_dashboard_reviews_and_restores_the_exact_selected_snapshot() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register_log_storage(root);

    fs::create_dir_all(root.join("source/folder")).unwrap();
    fs::create_dir(root.join("invocation")).unwrap();
    fs::create_dir(root.join("restored")).unwrap();
    fs::write(
        root.join("gib.toml"),
        "[restore]\ntarget_path = \"restored\"\n",
    )
    .unwrap();
    fs::write(root.join("source/folder/report"), b"saved report").unwrap();
    fs::write(root.join("source/readme"), b"saved first version").unwrap();
    fs::write(root.join("restored/readme"), b"existing copy").unwrap();
    let saved = log_fixture_backup(root, "original snapshot");

    let mut terminal =
        Terminal::spawn_with_width(root, &["log", "-s", "local", "-k", "work"], 110, |cli| {
            cli.current_dir(root.join("invocation"));
        });
    terminal.wait_for_screen("original snapshot");

    fs::write(root.join("source/readme"), b"newer copy").unwrap();
    fs::write(root.join("source/new-only"), b"only in the newer snapshot").unwrap();
    log_fixture_backup(root, "newer snapshot");

    terminal.click_text("S Restore");
    terminal.wait_for_screen("Confirm restore");
    terminal.wait_for_screen(&root.join("restored").display().to_string());
    terminal.wait_for_screen(&saved);
    terminal.wait_for_screen("Entire snapshot");
    terminal.wait_for_screen("1 existing entry differs");
    terminal.wait_for_screen("readme");
    terminal.send("n");
    terminal.wait_for_screen("S Restore");
    assert_eq!(
        fs::read(root.join("restored/readme")).unwrap(),
        b"existing copy"
    );
    assert!(!root.join("restored/folder").exists());

    terminal.send("s");
    terminal.wait_for_screen("Approve overwrite");
    terminal.send("y");
    terminal.wait_for_screen("Restore complete");
    assert_eq!(
        fs::read(root.join("restored/readme")).unwrap(),
        b"saved first version"
    );
    assert_eq!(
        fs::read(root.join("restored/folder/report")).unwrap(),
        b"saved report"
    );
    assert!(!root.join("restored/new-only").exists());

    terminal.send("\x1b");
    terminal.wait_for_screen("original snapshot");
    terminal.text_position_on_line("original snapshot", |line| line.contains('›'));
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
}

#[test]
fn log_dashboard_restores_only_the_paths_selected_from_the_file_browser() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    register_log_storage(root);
    fs::create_dir_all(root.join("source/docs")).unwrap();
    fs::create_dir_all(root.join("source/photos/deep")).unwrap();
    fs::write(root.join("source/docs/quarterly"), b"saved report").unwrap();
    fs::write(root.join("source/photos/print"), b"saved photo").unwrap();
    fs::write(root.join("source/photos/deep/other"), b"nested photo").unwrap();
    fs::write(root.join("source/unselected"), b"unused").unwrap();
    fs::write(
        root.join("gib.toml"),
        "[restore]\ntarget_path = 'recovered files'\n",
    )
    .unwrap();
    log_fixture_backup(root, "snapshot for partial restore");

    let mut terminal =
        Terminal::spawn_with_width(root, &["log", "-s", "local", "-k", "work"], 48, |cli| {
            cli.current_dir(root);
        });
    terminal.wait_for_screen("snapshot for partial restore");
    terminal.send("\x1b[C");
    terminal.wait_for_screen("S Restore selected paths");
    terminal.send("\x1b[B");
    let (_, row) = terminal.text_position_on_line("photos/", |line| line.contains('›'));
    terminal.send("s");
    terminal.wait_for_screen("0 selected");
    terminal.wait_for_screen("Backup dashboard");
    terminal.wait_for_screen("Storage local");
    terminal.wait_for_screen("Repository work");
    terminal.wait_for_screen("Snapshot files");
    terminal.wait_for_screen("Path /");
    let (_, marked_row) = terminal.text_position_on_line("[ ] photos/", |line| line.contains('›'));
    assert_eq!(row, marked_row);
    terminal.send(" ");
    terminal.wait_for_screen("[x] photos/");
    terminal.send("/quarterly\r");
    terminal.wait_for_screen("docs/quarterly");
    terminal.send(" ");
    terminal.wait_for_screen("2 selected");
    terminal.send("\r");
    terminal.wait_for_screen("Confirm restore");
    terminal.wait_for_screen("2 selected paths");
    terminal.wait_for_screen("recovered files");
    terminal.wait_for_screen("docs/quarterly");
    terminal.wait_for_screen("No conflicts");
    assert!(!root.join("recovered files").exists());

    terminal.send("\r");
    terminal.wait_for_screen("Restore complete");
    assert_eq!(
        fs::read(root.join("recovered files/docs/quarterly")).unwrap(),
        b"saved report"
    );
    assert_eq!(
        fs::read(root.join("recovered files/photos/print")).unwrap(),
        b"saved photo"
    );
    assert_eq!(
        fs::read(root.join("recovered files/photos/deep/other")).unwrap(),
        b"nested photo"
    );
    assert!(!root.join("recovered files/unselected").exists());
    terminal.send("\x1b");
    terminal.wait_for_screen("S Restore selected paths");
    terminal.send("\x1b");
    terminal.wait_for_screen("snapshot for partial restore");
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert_eq!(terminal.output().matches("\x1b[?1049h").count(), 1);
}

#[test]
fn log_dashboard_cancels_between_files_and_returns_to_the_selected_snapshot() {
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
    fs::create_dir_all(root.join("source/0-folder")).unwrap();
    fs::create_dir(root.join("target")).unwrap();
    fs::write(
        root.join("gib.toml"),
        "[restore]\ntarget_path = \"target\"\n",
    )
    .unwrap();
    fs::write(root.join("source/a"), b"saved first").unwrap();
    fs::write(root.join("source/b"), b"saved second").unwrap();
    fs::write(root.join("target/a"), b"original first").unwrap();
    fs::write(root.join("target/b"), b"original second").unwrap();
    log_fixture_backup(root, "snapshot for cancellation");

    let mut terminal = Terminal::spawn_with(root, &["log", "-s", "local", "-k", "work"], |cli| {
        cli.current_dir(root);
    });
    terminal.wait_for_screen("snapshot for cancellation");
    terminal.send("\r");
    terminal.wait_for_screen("S Restore selected paths");
    terminal.send("s");
    terminal.wait_for_screen("[ ] 0-folder/");
    let (entered, release) = server.hold_next_directory_read();
    terminal.send("\x1b[C");
    entered.recv_timeout(Duration::from_secs(4)).unwrap();
    terminal.wait_for_screen("Reading snapshot paths");
    terminal.text_position_on_line("Esc Cancel", |line| !line.contains("/ Search"));
    terminal.text_position_on_line("Space Select", |line| !line.contains("Open"));
    release.send(()).unwrap();
    terminal.wait_for_screen("Empty directory");
    terminal.send("\x1b");
    terminal.wait_for_screen("S Restore selected paths");
    terminal.send("\x1b");
    terminal.wait_for_screen("snapshot for cancellation");
    terminal.send("s");
    terminal.wait_for_screen("Approve overwrite");
    let (entered, release) = server.hold_next_pack_read();
    terminal.send("y");
    entered.recv_timeout(Duration::from_secs(4)).unwrap();
    terminal.wait_for_screen("Restoring files");
    terminal.wait_for_screen("0/2 files checked");
    terminal.wait_for_screen("0%");

    terminal.send("qns\x03");
    terminal.wait_for_screen("Canceling restore");
    assert_eq!(fs::read(root.join("target/a")).unwrap(), b"original first");
    assert_eq!(fs::read(root.join("target/b")).unwrap(), b"original second");
    release.send(()).unwrap();
    terminal.wait_for_screen("Restore canceled");
    terminal.wait_for_screen("1 file restored");
    assert_eq!(fs::read(root.join("target/a")).unwrap(), b"saved first");
    assert_eq!(fs::read(root.join("target/b")).unwrap(), b"original second");

    terminal.send("\x1b");
    terminal.wait_for_screen("snapshot for cancellation");
    terminal.text_position_on_line("snapshot for cancellation", |line| line.contains('›'));
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
}
