#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags, open};
use rustix::io::{FdFlags, fcntl_setfd};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

#[path = "interactive/log_first_backup.rs"]
mod log_first_backup;

#[path = "interactive/log_dashboard.rs"]
mod log_dashboard;

#[path = "interactive/log_backup.rs"]
mod log_backup;

#[path = "interactive/log_recovery.rs"]
mod log_recovery;

#[test]
fn corrects_an_invalid_prompt_value_in_place_and_saves_it() {
    let home = tempfile::tempdir().unwrap();
    let mut terminal = Terminal::spawn(home.path(), &["config"]);

    terminal.wait_for("Name <email>");
    terminal.send("João <joao@examplecom>\r");
    terminal.wait_for("expected a valid email address inside the angle brackets");
    terminal.send("\x1b[D\x1b[D\x1b[D\x1b[D.\r");

    terminal.wait_for("Saved author João <joao@example.com>");
    let status = terminal.finish();
    assert!(status.success(), "{}", terminal.output());
    let has_color = terminal
        .output()
        .split("\x1b[")
        .skip(1)
        .filter_map(|escape| escape.bytes().find(|byte| (b'@'..=b'~').contains(byte)))
        .any(|terminator| terminator == b'm');
    assert!(!has_color, "NO_COLOR output: {:?}", terminal.output());

    let result = Command::new(env!("CARGO_BIN_EXE_gib"))
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .arg("whoami")
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        String::from_utf8(result.stdout).unwrap().trim(),
        "João <joao@example.com>"
    );
}

#[test]
fn confirms_a_hidden_new_repository_password_but_unlocks_with_one_prompt() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join("source")).unwrap();
    std::fs::write(home.path().join("source/private"), "personal file").unwrap();
    let registered = Command::new(env!("CARGO_BIN_EXE_gib"))
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .args([
            "--mode", "json", "storage", "add", "--name", "local", "--type", "local", "--path",
            "storage",
        ])
        .output()
        .unwrap();
    assert!(registered.status.success(), "{registered:?}");

    let command = ["backup", "-s", "local", "-k", "work", "-r", "source"];
    let password = "private-PTY-test-input";
    let mut first = Terminal::spawn_with(
        home.path(),
        &[&command[..], &["--encrypt"]].concat(),
        |cli| {
            cli.current_dir(home.path());
        },
    );
    first.wait_for("New repository password");
    first.send(&format!("{password}\r"));
    first.wait_for("Confirm repository password");
    assert!(!home.path().join("storage/work/.gib-repository").exists());
    first.send(&format!("{password}\r"));
    first.wait_for("Comment (optional");
    first.send("\r");
    assert!(first.finish().success(), "{}", first.output());
    assert!(!first.output().contains(password));

    let mut next = Terminal::spawn_with(home.path(), &command, |cli| {
        cli.current_dir(home.path());
    });
    next.wait_for("Repository password");
    next.send(&format!("{password}\r"));
    next.wait_for("Comment (optional");
    next.send("\r");
    assert!(next.finish().success(), "{}", next.output());
    assert!(!next.output().contains(password));
    assert!(!next.output().contains("Confirm repository password"));
}

#[test]
fn keyboard_cancellation_preserves_the_author_preference() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".gib/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let old_config = "author = 'Previous Author <previous@example.org>'\n";
    std::fs::write(&config, old_config).unwrap();

    for key in ["\x1b", "\x03"] {
        let mut terminal = Terminal::spawn(home.path(), &["config"]);
        terminal.wait_for("Name <email>");
        terminal.send("Draft");
        terminal.wait_for("Draft");
        terminal.send(key);

        assert!(!terminal.finish().success(), "{}", terminal.output());
        assert!(!terminal.output().contains("Saved author"));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), old_config);
    }
}

#[test]
fn json_requires_the_argument_even_when_a_terminal_is_available() {
    let home = tempfile::tempdir().unwrap();
    let mut terminal = Terminal::spawn(home.path(), &["config", "--mode=json"]);

    assert_eq!(terminal.finish().code(), Some(2), "{}", terminal.output());
    let response: Value = serde_json::from_slice(&terminal.output).unwrap();
    assert_eq!(response["type"], "error");
    assert_eq!(response["data"]["code"], "cli_error");
    let message = response["data"]["message"].as_str().unwrap();
    assert!(message.contains("--author"), "{message:?}");
    assert!(!home.path().join(".gib").exists());
}

#[test]
fn an_invalid_explicit_argument_fails_even_when_a_terminal_is_available() {
    let home = tempfile::tempdir().unwrap();
    let mut terminal = Terminal::spawn(home.path(), &["config", "-a", "Invalid <email>"]);

    assert_eq!(terminal.finish().code(), Some(2), "{}", terminal.output());
    assert!(terminal.output().contains("valid email address"));
    assert!(!home.path().join(".gib").exists());
}

#[test]
fn nonterminal_stdin_disables_color_when_output_is_a_terminal() {
    let home = tempfile::tempdir().unwrap();
    for (argument, exit_code, text) in [("--help", 0, "Usage:"), ("--unknown", 2, "error:")] {
        let mut terminal = Terminal::spawn_with(home.path(), &[argument], |command| {
            command
                .stdin(Stdio::null())
                .env_remove("NO_COLOR")
                .env("CLICOLOR_FORCE", "1");
        });

        assert_eq!(
            terminal.finish().code(),
            Some(exit_code),
            "{}",
            terminal.output()
        );
        assert!(terminal.output().contains(text), "{:?}", terminal.output());
        assert!(
            !terminal.output().contains('\x1b'),
            "{:?}",
            terminal.output()
        );
    }
}

#[test]
fn selects_local_and_corrects_a_file_path_to_create_nested_directories() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("backup"), "existing file").unwrap();
    let mut terminal = Terminal::spawn_with(home.path(), &["storage", "add"], |command| {
        command.current_dir(home.path());
    });

    terminal.wait_for("Storage name");
    terminal.send("Casa\r");
    terminal.wait_for_after("Storage type", "WebDAV");
    terminal.send("\r");
    terminal.wait_for("Local directory");
    terminal.send("backup\r");
    terminal.wait_for("the destination is not a directory");
    terminal.send("s/révisions de nuit\r");
    terminal.wait_for("Registered storage casa");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(home.path().join("backups/révisions de nuit").is_dir());
    assert_eq!(
        std::fs::read_to_string(home.path().join("backup")).unwrap(),
        "existing file"
    );
}

#[test]
fn selects_a_registered_destination_to_remove_and_errors_on_an_empty_list() {
    let home = tempfile::tempdir().unwrap();
    let mut empty = Terminal::spawn(home.path(), &["storage", "remove"]);
    assert_eq!(empty.finish().code(), Some(1), "{}", empty.output());
    assert!(
        empty
            .output()
            .contains("No storage destinations are registered")
    );
    assert!(!empty.output().contains("Storage to remove"));

    let config = home.path().join(".gib/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let alpha = home.path().join("alpha");
    let bravo = home.path().join("bravo");
    std::fs::create_dir(&bravo).unwrap();
    std::fs::write(bravo.join("keep"), "repository data").unwrap();
    std::fs::write(&config, format!(
        "[storage.alpha]\ntype = 'local'\npath = {alpha:?}\n[storage.bravo]\ntype = 'local'\npath = {bravo:?}\n"
    )).unwrap();

    let mut terminal = Terminal::spawn(home.path(), &["storage", "remove"]);
    terminal.wait_for_after("Storage to remove", "bravo");
    terminal.send("\x1b[B\r");
    terminal.wait_for("Removed storage registration bravo");
    assert!(terminal.finish().success(), "{}", terminal.output());
    let saved = std::fs::read_to_string(config).unwrap();
    assert!(saved.contains("storage.alpha"));
    assert!(!saved.contains("storage.bravo"));
    assert_eq!(
        std::fs::read_to_string(bravo.join("keep")).unwrap(),
        "repository data"
    );
}

#[test]
fn renders_the_storage_list_with_brand_color_and_reflows_long_destinations() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".gib/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let destination = home
        .path()
        .join("révisions-de-nuit")
        .join("projeto-com-um-caminho-longo");
    std::fs::write(
        config,
        format!("[storage.backups]\ntype = 'local'\npath = {destination:?}\n"),
    )
    .unwrap();

    let mut wide = Terminal::spawn_with(home.path(), &["storage", "list"], |command| {
        command
            .env_remove("NO_COLOR")
            .env("COLORTERM", "truecolor")
            .env("COLORFGBG", "15;0");
    });
    assert!(wide.finish().success(), "{}", wide.output());
    let output = wide.output();
    assert!(output.contains("\x1b[38;2;178;167;255m"));
    assert!(output.contains("Storage destinations"));
    assert!(output.contains("1 registered"));
    assert!(output.contains("DESTINATION"));

    let mut narrow = Terminal::spawn_with_width(home.path(), &["storage", "list"], 34, |_| {});
    assert!(narrow.finish().success(), "{}", narrow.output());
    let output = narrow.output();
    let (_, path_lines) = output.split_once("backups  Local\r\n").unwrap();
    assert_eq!(
        path_lines.lines().map(str::trim_start).collect::<String>(),
        destination.to_str().unwrap()
    );
    assert!(!output.contains('\x1b'));
}

#[test]
fn json_storage_requires_the_path_even_in_a_terminal() {
    let home = tempfile::tempdir().unwrap();
    let mut terminal = Terminal::spawn(
        home.path(),
        &[
            "--mode=json",
            "storage",
            "add",
            "--name",
            "Casa",
            "--type",
            "local",
        ],
    );

    assert_eq!(terminal.finish().code(), Some(2));
    let response: Value = serde_json::from_slice(&terminal.output).unwrap();
    assert_eq!(response["type"], "error");
    assert!(
        response["data"]["message"]
            .as_str()
            .unwrap()
            .contains("--path")
    );
    assert!(!home.path().join(".gib").exists());
}

#[path = "../../gib-core/tests/support/webdav.rs"]
mod webdav;

#[test]
fn corrects_an_empty_webdav_password_without_echoing_it() {
    use webdav::{BASIC_AUTH, PASSWORD, Reply, Server, USERNAME, collection_xml};

    let home = tempfile::tempdir().unwrap();
    let server = Server::start(|request| {
        assert_eq!(request.method, "PROPFIND");
        assert_eq!(request.header("Authorization"), Some(BASIC_AUTH));
        assert!(
            std::str::from_utf8(&request.body)
                .unwrap()
                .contains("propfind")
        );
        Reply::new("207 Multi-Status", collection_xml(&request.path))
    });
    let mut terminal = Terminal::spawn(
        home.path(),
        &[
            "storage",
            "add",
            "--name",
            "casa",
            "--type",
            "webdav",
            "--url",
            &server.url("/vault/"),
            "--username",
            USERNAME,
        ],
    );

    terminal.wait_for("WebDAV password");
    terminal.send("\r");
    terminal.wait_for("expected a nonempty WebDAV password");
    terminal.send(&format!("{PASSWORD}\r"));
    terminal.wait_for("Registered storage casa");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!terminal.output().contains(PASSWORD));
    assert_eq!(server.stop().len(), 1);
}

#[test]
fn retries_a_prompted_webdav_password_after_the_server_rejects_it() {
    use webdav::{BASIC_AUTH, PASSWORD, Reply, Server, USERNAME, collection_xml};

    let home = tempfile::tempdir().unwrap();
    let rejected = "previous-app-password";
    let server = Server::start(move |request| {
        assert_eq!(request.path, "/vault/");
        if request.header("Authorization") == Some(BASIC_AUTH) {
            Reply::new("207 Multi-Status", collection_xml(&request.path))
        } else {
            Reply::new("401 Unauthorized", rejected)
        }
    });
    let mut terminal = Terminal::spawn(
        home.path(),
        &[
            "storage",
            "add",
            "-n",
            "casa",
            "-t",
            "webdav",
            "--url",
            &server.url("/vault/"),
            "--username",
            USERNAME,
        ],
    );
    terminal.wait_for("WebDAV password");
    terminal.send(&format!("{rejected}\r"));
    terminal.wait_for("401");
    terminal.wait_for_after("401", "WebDAV password");
    terminal.send(&format!("{PASSWORD}\r"));

    terminal.wait_for("Registered storage casa");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!terminal.output().contains(rejected));
    assert!(!terminal.output().contains(PASSWORD));
    assert_eq!(server.stop().len(), 2);
}

#[test]
fn selects_webdav_and_retries_a_prompted_url_after_probe_failure() {
    use webdav::{BASIC_AUTH, PASSWORD, Reply, Server, USERNAME, collection_xml};

    let home = tempfile::tempdir().unwrap();
    let server = Server::start(|request| {
        assert_eq!(request.header("Authorization"), Some(BASIC_AUTH));
        if request.path == "/vault/" {
            Reply::new("207 Multi-Status", collection_xml(&request.path))
        } else {
            Reply::new("403 Forbidden", PASSWORD)
        }
    });
    let mut terminal = Terminal::spawn(
        home.path(),
        &[
            "storage",
            "add",
            "-n",
            "casa",
            "--username",
            USERNAME,
            "--password",
            PASSWORD,
        ],
    );
    terminal.wait_for_after("Storage type", "WebDAV");
    terminal.send("\x1b[B\x1b[B\r");
    terminal.wait_for("WebDAV collection URL");
    terminal.send(&format!("{}\r", server.url("/missing/")));
    terminal.wait_for_after("403", "WebDAV collection URL");
    terminal.send(&format!("{}\r", server.url("/vault/")));

    terminal.wait_for("Registered storage casa");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!terminal.output().contains(PASSWORD));
    let requests = server.stop();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/missing/");
    assert_eq!(requests[1].path, "/vault/");
}

struct Terminal {
    child: Child,
    master: File,
    output: Vec<u8>,
    deadline: Instant,
    size: (u16, u16),
}

#[test]
fn dashboard_adds_renames_filters_and_removes_a_destination() {
    let home = tempfile::tempdir().unwrap();
    let mut terminal = Terminal::spawn_with(home.path(), &["storage"], |command| {
        command.current_dir(home.path());
    });
    terminal.wait_for_screen("No destinations yet");
    terminal.send("N");
    terminal.wait_for_screen("New destination");
    terminal.send("Nightly\t\tvault/nested\x13");
    terminal.wait_for_screen("Saved 'nightly'.");

    terminal.send("/");
    terminal.wait_for_screen("Filter by name, type or address");
    terminal.send("unmatched");
    terminal.wait_for_screen("No matching destinations");
    terminal.wait_for_screen("/ unmatched");
    terminal.send("\r");
    terminal.wait_for_screen("R Reload");
    terminal.send("\x1b");
    terminal.wait_for_screen("› nightly");
    terminal.send("E");
    terminal.wait_for_screen("Edit destination");
    terminal.send("\x15Archive\x13");
    terminal.wait_for_screen("Saved 'archive'.");
    let config = home.path().join(".gib/config.toml");
    let saved = std::fs::read_to_string(&config).unwrap();
    assert!(saved.contains("[storage.archive]"));
    assert!(!saved.contains("[storage.nightly]"));

    terminal.send("\x1b[3~");
    terminal.wait_for_screen("Remove registration");
    terminal.send("\r");
    terminal.send("\x1b[3~y");
    terminal.wait_for_screen("Removed 'archive'.");
    terminal.send("Q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(terminal.output().contains("\x1b[?1049l"));
    assert!(terminal.output().contains("\x1b[?2004l"));
    assert!(
        !std::fs::read_to_string(&config)
            .unwrap()
            .contains("[storage.archive]")
    );
    assert!(home.path().join("vault/nested").is_dir());
}

#[test]
fn dashboard_selects_webdav_and_keeps_passwords_out_of_terminal_output() {
    use webdav::{BASIC_AUTH, PASSWORD, Reply, Server, USERNAME, collection_xml};

    let home = tempfile::tempdir().unwrap();
    let server = Server::start(|request| {
        assert_eq!(request.method, "PROPFIND");
        assert_eq!(request.header("Authorization"), Some(BASIC_AUTH));
        Reply::new("207 Multi-Status", collection_xml(&request.path))
    });
    let mut terminal = Terminal::spawn(home.path(), &["storage"]);
    terminal.wait_for_screen("No destinations yet");
    terminal.send("n");
    terminal.wait_for_screen("New destination");
    terminal.send("Cloud\t\r\x1b[B\x1b[B\r");
    terminal.wait_for_screen("Collection URL");
    let url = server.url("/vault/");
    terminal.send(&format!("{url}\t{USERNAME}\t{PASSWORD}\x13"));
    terminal.wait_for_screen("Saved 'cloud'.");
    terminal.send("e");
    terminal.wait_for_screen("Edit destination");
    terminal.send("\x03");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!terminal.output().contains(PASSWORD));
    let config = std::fs::read_to_string(home.path().join(".gib/config.toml")).unwrap();
    assert!(config.contains(PASSWORD));
    assert_eq!(server.stop().len(), 1);
}

#[test]
fn dashboard_mouse_uses_toolbar_fields_picker_context_menu_and_confirmation() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".gib/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let original = home.path().join("archive");
    std::fs::create_dir(&original).unwrap();
    std::fs::write(original.join("keep"), "archive data").unwrap();
    std::fs::write(
        &config,
        format!("[storage.archive]\ntype = 'local'\npath = {original:?}\n"),
    )
    .unwrap();
    let mut terminal = Terminal::spawn_with(home.path(), &["storage"], |command| {
        command.current_dir(home.path());
    });

    terminal.click_text("N New");
    terminal.wait_for_screen("New destination");
    terminal.click_text("Name");
    terminal.send("old-name");
    let name = terminal.text_position("old-name");
    terminal.mouse(0, name, 'M');
    terminal.mouse(32, (name.0 + 8, name.1), 'M');
    terminal.mouse(0, (name.0 + 8, name.1), 'm');
    terminal.send("Nightly");
    terminal.wait_for_screen("Nightly");

    terminal.click_text("Storage type");
    terminal.click_text("WebDAV");
    terminal.wait_for_screen("Collection URL");
    terminal.click_text("WebDAV  ▾");
    terminal.click_text("Local");
    let field = terminal.text_position("Directory");
    let save = terminal.text_position("Save destination");
    assert_eq!(save.0, field.0 + 2);
    assert!(save.1 >= field.1 + 3);

    terminal.click_text("Directory");
    terminal.send("vault/nested");
    terminal.click_text("Save destination");
    terminal.wait_for_screen("Saved 'nightly'.");
    assert!(home.path().join("vault/nested").is_dir());

    terminal.click_text("archive");
    terminal.wait_for_screen("› archive");
    let selected = terminal.text_position("› archive");
    for _ in 0..2 {
        terminal.mouse(0, selected, 'M');
        terminal.mouse(0, selected, 'm');
    }
    terminal.wait_for_screen("Destination details");
    terminal.click_text("Esc Close");
    terminal.right_click_text("› archive");
    terminal.click_text("Edit destination");
    terminal.wait_for_screen("Edit destination");
    terminal.right_click_text("Name");
    terminal.click_text("Select all");
    terminal.send("Keep");
    terminal.wait_for_screen("Keep");
    terminal.click_text("Save destination");
    terminal.wait_for_screen("Saved 'keep'.");

    terminal.click_text("Del Remove");
    terminal.wait_for_screen("Remove registration");
    terminal.click_text("Cancel");
    terminal.right_click_text("› keep");
    terminal.click_text("Remove registration");
    terminal.wait_for_screen("Repository data stays");
    let confirm = terminal.text_position_on_line("Remove", |line| line.contains("Cancel"));
    terminal.mouse(0, confirm, 'M');
    terminal.mouse(0, confirm, 'm');
    terminal.wait_for_screen("Removed 'keep'.");
    terminal.click_text("Q Quit");
    assert!(terminal.finish().success());
    assert!(terminal.output().contains("\x1b[?1006h"));
    assert!(terminal.output().contains("\x1b[?1006l"));
    assert_eq!(
        std::fs::read_to_string(original.join("keep")).unwrap(),
        "archive data"
    );
    let saved = std::fs::read_to_string(config).unwrap();
    assert!(saved.contains("[storage.nightly]"));
    assert!(!saved.contains("[storage.keep]"));
}

#[test]
fn dashboard_forms_fit_their_fields_in_a_tall_terminal() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".gib/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let path = home.path().join("archive");
    std::fs::write(
        config,
        format!("[storage.archive]\ntype = 'local'\npath = {path:?}\n"),
    )
    .unwrap();

    let form_border = format!("╰{}╯", "─".repeat(76));
    let mut terminal = Terminal::spawn_with_size(home.path(), &["storage"], (80, 40), |_| {});
    terminal.wait_for_screen("› archive");
    terminal.send("n");
    terminal.wait_for_screen("New destination");
    let local_save = terminal.text_position("Save destination");
    assert_eq!(terminal.text_position(&form_border).1, local_save.1 + 2);
    terminal.send("\t\r\x1b[B\x1b[B\r");
    terminal.wait_for_screen("Collection URL");
    let webdav_save = terminal.text_position("Save destination");
    assert!(webdav_save.1 > local_save.1);
    assert_eq!(terminal.text_position(&form_border).1, webdav_save.1 + 2);
    terminal.send("\x03");
    assert!(terminal.finish().success());

    let mut terminal = Terminal::spawn_with_size(home.path(), &["storage"], (80, 40), |_| {});
    terminal.wait_for_screen("› archive");
    terminal.send("e");
    terminal.wait_for_screen("Edit destination");
    assert_eq!(terminal.text_position("Save destination"), local_save);
    assert_eq!(terminal.text_position(&form_border).1, local_save.1 + 2);
    terminal.send("\x03");
    assert!(terminal.finish().success());
}

#[test]
fn dashboard_wheel_scrolls_rows_and_reveals_save_in_a_short_form() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".gib/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let destinations: String = (1..=20)
        .map(|number| {
            format!(
                "[storage.target{number:02}]\ntype = 'local'\npath = {:?}\n",
                home.path().join(format!("target{number:02}"))
            )
        })
        .collect();
    std::fs::write(config, destinations).unwrap();
    let mut terminal = Terminal::spawn_with_size(home.path(), &["storage"], (55, 12), |_| {});
    let row = terminal.text_position("› target01");
    for _ in 0..5 {
        terminal.mouse(65, row, 'M');
    }
    terminal.wait_for_screen("› target16");
    terminal.click_text("N New");
    terminal.click_text("Storage type");
    terminal.click_text("S3");
    terminal.wait_for_screen("Region");
    let form = terminal.text_position("New destination");
    terminal.mouse(65, form, 'M');
    terminal.mouse(65, form, 'M');
    terminal.mouse(65, form, 'M');
    terminal.wait_for_screen("Save destination");
    terminal.click_text("Esc Back");
    terminal.click_text("Q Quit");
    assert!(terminal.finish().success());
}

impl Terminal {
    fn wait_for_screen(&mut self, message: &str) {
        self.text_position(message);
    }

    fn text_position(&mut self, message: &str) -> (usize, usize) {
        self.text_position_on_line(message, |_| true)
    }

    fn text_position_on_line(
        &mut self,
        message: &str,
        line_matches: impl Fn(&str) -> bool,
    ) -> (usize, usize) {
        let mut parser = vt100::Parser::new(self.size.1, self.size.0, 0);
        let mut read = 0;
        loop {
            parser.process(&self.output[read..]);
            read = self.output.len();
            let screen = parser.screen().contents();
            if let Some(position) = screen
                .lines()
                .enumerate()
                .filter(|(_, line)| line_matches(line))
                .filter_map(|(row, line)| {
                    line.find(message)
                        .map(|index| (line[..index].width() + 1, row + 1))
                })
                .last()
            {
                return position;
            }
            assert!(self.read(), "expected {message:?} on screen:\n{screen}");
        }
    }

    fn mouse(&mut self, button: u8, (column, row): (usize, usize), suffix: char) {
        self.send(&format!("\x1b[<{button};{column};{row}{suffix}"));
    }

    fn click_text(&mut self, label: &str) {
        let position = self.text_position(label);
        self.mouse(0, position, 'M');
        self.mouse(0, position, 'm');
    }

    fn right_click_text(&mut self, label: &str) {
        let position = self.text_position(label);
        self.mouse(2, position, 'M');
        self.mouse(2, position, 'm');
    }

    fn spawn(home: &Path, arguments: &[&str]) -> Self {
        Self::spawn_with(home, arguments, |_| {})
    }

    fn spawn_with(home: &Path, arguments: &[&str], configure: impl FnOnce(&mut Command)) -> Self {
        Self::spawn_with_width(home, arguments, 80, configure)
    }

    fn spawn_with_width(
        home: &Path,
        arguments: &[&str],
        columns: u16,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        Self::spawn_with_size(home, arguments, (columns, 24), configure)
    }

    fn spawn_with_size(
        home: &Path,
        arguments: &[&str],
        size: (u16, u16),
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        fcntl_setfd(&master, FdFlags::CLOEXEC).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let name = ptsname(&master, Vec::new()).unwrap();
        let slave = File::from(
            open(
                &name,
                OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .unwrap(),
        );
        tcsetwinsize(
            &slave,
            Winsize {
                ws_row: size.1,
                ws_col: size.0,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_gib"));
        command
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("TERM", "xterm")
            .env("NO_COLOR", "1")
            .args(arguments)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        configure(&mut command);
        let child = command.spawn().unwrap();
        Self {
            child,
            master: File::from(master),
            output: Vec::new(),
            deadline: Instant::now() + Duration::from_secs(5),
            size,
        }
    }

    fn wait_for(&mut self, message: &str) {
        self.wait_for_after("", message);
    }

    fn wait_for_after(&mut self, previous: &str, message: &str) {
        let contains = |bytes: &[u8]| {
            let text = String::from_utf8_lossy(bytes);
            text.split_once(previous)
                .is_some_and(|(_, after)| after.contains(message))
        };
        while !contains(&self.output) && self.read() {}
        assert!(
            contains(&self.output),
            "expected {message:?} after {previous:?} in {:?}",
            self.output()
        );
    }

    fn send(&mut self, input: &str) {
        self.master.write_all(input.as_bytes()).unwrap();
    }

    fn finish(&mut self) -> ExitStatus {
        while self.read() {}
        self.child.wait().unwrap()
    }

    fn output(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.output)
    }

    fn read(&mut self) -> bool {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        let timeout = Timespec {
            tv_sec: remaining.as_secs().try_into().unwrap(),
            tv_nsec: remaining.subsec_nanos().into(),
        };
        let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
        assert_ne!(
            poll(&mut fds, Some(&timeout)).unwrap(),
            0,
            "terminal timed out: {:?}",
            self.output()
        );
        let mut buffer = [0; 4096];
        match self.master.read(&mut buffer) {
            Ok(0) => false,
            Ok(count) => {
                self.output.extend_from_slice(&buffer[..count]);
                true
            }
            // Linux reports EIO once the child closes the slave.
            Err(error) if error.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) => {
                false
            }
            Err(error) => panic!("could not read terminal: {error}"),
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[path = "../../gib-core/tests/support/s3.rs"]
mod s3;

#[test]
fn prompts_for_the_s3_secret_without_echo_and_retries_empty_input() {
    let server = s3::S3Fixture::start();
    let home = tempfile::tempdir().unwrap();
    let mut terminal = Terminal::spawn(
        home.path(),
        &[
            "storage",
            "add",
            "--name",
            "Casa",
            "--type",
            "s3",
            "--region",
            s3::REGION,
            "--bucket",
            s3::BUCKET,
            "--access-key",
            s3::ACCESS_KEY,
            "--endpoint",
            &server.endpoint,
        ],
    );

    terminal.wait_for("S3 secret key");
    terminal.send("\r");
    terminal.wait_for("expected a nonempty S3 secret key");
    terminal.send(&format!("{}\r", s3::SECRET_KEY));

    terminal.wait_for("Registered storage casa");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!terminal.output().contains(s3::SECRET_KEY));
    assert!(!server.bucket.lock().unwrap().requests.is_empty());
}

#[test]
fn dashboard_retries_a_rejected_s3_check_without_reentering_fields() {
    let server = s3::S3Fixture::start();
    server.bucket.lock().unwrap().deny_read = true;
    let home = tempfile::tempdir().unwrap();
    let mut terminal = Terminal::spawn(home.path(), &["storage"]);
    terminal.wait_for_screen("No destinations yet");
    terminal.send("n");
    terminal.wait_for_screen("New destination");
    terminal.send("ObjectStore\t\r\x1b[B\r");
    terminal.wait_for_screen("Bucket");
    terminal.send(&format!(
        "{}\t{}\t{}\t{}\t{}\x13",
        s3::REGION,
        s3::BUCKET,
        s3::ACCESS_KEY,
        s3::SECRET_KEY,
        server.endpoint,
    ));
    terminal.wait_for_screen("403");
    assert!(!home.path().join(".gib/config.toml").exists());
    server.bucket.lock().unwrap().deny_read = false;
    terminal.send("\x13");
    terminal.wait_for_screen("Saved 'objectstore'.");
    terminal.send("q");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(!terminal.output().contains(s3::ACCESS_KEY));
    assert!(!terminal.output().contains(s3::SECRET_KEY));
    assert_eq!(server.bucket.lock().unwrap().requests.len(), 2);
}

#[test]
fn backup_and_restore_update_a_single_terminal_line_then_keep_the_summary() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    std::fs::create_dir(root.join("source")).unwrap();
    std::fs::write(root.join("source/report"), b"backup contents").unwrap();
    let server = s3::S3Fixture::start();
    let registration = Command::new(env!("CARGO_BIN_EXE_gib"))
        .env("HOME", root)
        .env("USERPROFILE", root)
        .args([
            "--mode",
            "json",
            "storage",
            "add",
            "--name",
            "remote",
            "--type",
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
        ])
        .output()
        .unwrap();
    assert!(registration.status.success(), "{registration:?}");
    for (width, key) in [(80, "wide"), (32, "narrow")] {
        let (entered, release) = server.hold_next_generation();
        let mut terminal = Terminal::spawn_with_width(
            root,
            &[
                "backup",
                "--no-config",
                "-s",
                "remote",
                "-k",
                key,
                "-r",
                "source",
                "--comment",
                "",
            ],
            width,
            |command| {
                command.current_dir(root);
            },
        );
        entered.recv_timeout(Duration::from_secs(4)).unwrap();
        terminal.wait_for_screen("Publishing snapshot");
        terminal.wait_for_after("Publishing snapshot", "Publishing snapshot");
        release.send(()).unwrap();
        assert!(terminal.finish().success(), "{}", terminal.output());

        let mut parser = vt100::Parser::new(24, width, 0);
        parser.process(&terminal.output);
        let screen = parser.screen().contents();
        assert!(screen.contains("Committed snapshot"), "{screen}");
        assert!(
            screen.contains("1 file") && screen.contains("data packs"),
            "{screen}"
        );
        assert!(!screen.contains("Publishing snapshot"), "{screen}");
        assert!(!terminal.output().contains("\x1b[?1049h"));

        let target = root.join(key);
        std::fs::create_dir(&target).unwrap();
        let (entered, release) = server.hold_next_pack_read();
        let mut terminal = Terminal::spawn_with_width(
            root,
            &[
                "restore",
                "--no-config",
                "-s",
                "remote",
                "--backup",
                "latest",
            ],
            width,
            |command| {
                command.current_dir(&target);
            },
        );
        terminal.wait_for("Restore this selection?");
        assert!(!terminal.output().contains("Repository key"));
        assert!(!terminal.output().contains("Restore destination"));
        terminal.send("y\r");
        entered.recv_timeout(Duration::from_secs(4)).unwrap();
        terminal.wait_for_screen("Restoring files");
        terminal.wait_for_after("Restoring files", "Restoring files");
        release.send(()).unwrap();
        assert!(terminal.finish().success(), "{}", terminal.output());

        let mut parser = vt100::Parser::new(24, width, 0);
        parser.process(&terminal.output);
        let screen = parser.screen().contents();
        assert!(screen.contains("Restore complete  ·  "), "{screen}");
        assert!(screen.contains("1 file restored"), "{screen}");
        assert!(!screen.contains("Restoring files"), "{screen}");
        assert_eq!(
            std::fs::read(target.join("report")).unwrap(),
            b"backup contents"
        );
    }
}

#[test]
fn backup_prompts_to_select_the_only_storage_and_to_replace_an_invalid_directory_key() {
    let home = tempfile::tempdir().unwrap();
    let source = home.path().join("Project name");
    let destination = home.path().join("storage");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("test.txt"), "source").unwrap();
    let registration = Command::new(env!("CARGO_BIN_EXE_gib"))
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .args([
            "--mode",
            "json",
            "storage",
            "add",
            "--name",
            "only-storage",
            "--type",
            "local",
            "--path",
        ])
        .arg(&destination)
        .output()
        .unwrap();
    assert!(registration.status.success(), "{registration:?}");
    let mut terminal = Terminal::spawn_with(home.path(), &["backup", "--no-config"], |command| {
        command.current_dir(&source);
    });
    terminal.wait_for("Select storage");
    terminal.wait_for("only-storage");
    assert!(!destination.join("chosen-key").exists());
    terminal.send("\r");
    terminal.wait_for("Repository key");
    terminal.send("chosen-key\r");
    terminal.wait_for("Comment (optional");
    terminal.send("Before moving my files\r");
    terminal.wait_for("Committed snapshot");
    assert!(terminal.finish().success(), "{}", terminal.output());
    assert!(destination.join("chosen-key").is_dir());

    let output = terminal.output();
    let id = output
        .lines()
        .find_map(|line| line.trim().strip_prefix("Snapshot").map(str::trim))
        .unwrap();
    std::fs::write(source.join("test.txt"), "newer content").unwrap();
    let mut newer = Terminal::spawn_with(
        home.path(),
        &[
            "backup",
            "--no-config",
            "-s",
            "only-storage",
            "-k",
            "chosen-key",
        ],
        |command| {
            command.current_dir(&source);
        },
    );
    newer.wait_for("Comment (optional");
    newer.send("\r");
    assert!(newer.finish().success(), "{}", newer.output());

    let mut restore = Terminal::spawn_with(
        home.path(),
        &[
            "restore",
            "--no-config",
            "-s",
            "only-storage",
            "-k",
            "chosen-key",
            "--target-path",
            "restored",
        ],
        |command| {
            command.current_dir(home.path());
        },
    );
    restore.wait_for_screen("No comment");
    restore.wait_for_screen(&format!("{}  ·  Before moving my files", &id[..8]));
    assert!(!restore.output().contains(id));
    restore.send("Before moving\r");
    restore.wait_for("Restore this selection?");
    restore.send("y\r");
    assert!(restore.finish().success(), "{}", restore.output());
    assert_eq!(
        std::fs::read(home.path().join("restored/test.txt")).unwrap(),
        b"source"
    );
}

#[test]
fn restore_review_previews_collisions_and_applies_the_full_selection() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    std::fs::create_dir(root.join("source")).unwrap();
    std::fs::create_dir(root.join("target")).unwrap();
    for index in 0..8 {
        let name = format!("conflict-{index:02}.txt");
        std::fs::write(root.join("source").join(&name), b"saved").unwrap();
        std::fs::write(root.join("target").join(&name), b"existing").unwrap();
    }
    for args in [
        &[
            "storage", "add", "-n", "local", "-t", "local", "--path", "storage",
        ][..],
        &["backup", "-s", "local", "-k", "work", "-r", "source"][..],
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_gib"))
            .env("HOME", root)
            .env("USERPROFILE", root)
            .current_dir(root)
            .args(["--mode", "json"])
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    }
    let mut terminal = Terminal::spawn_with(
        root,
        &[
            "restore",
            "-s",
            "local",
            "-k",
            "work",
            "--backup",
            "latest",
            "--target-path",
            "target",
        ],
        |command| {
            command.current_dir(root);
        },
    );
    terminal.wait_for("Approve these collisions");
    let preview = terminal.output();
    assert!(preview.contains("8 existing entries differ"), "{preview}");
    assert!(
        preview.contains("conflict-04.txt") && preview.contains("and 3 more items"),
        "{preview}"
    );
    assert!(
        !preview.contains("conflict-05.txt") && !preview.contains("conflict-07.txt"),
        "{preview}"
    );
    terminal.send("y\r");
    assert!(terminal.finish().success(), "{}", terminal.output());
    for index in 0..8 {
        assert_eq!(
            std::fs::read(root.join(format!("target/conflict-{index:02}.txt"))).unwrap(),
            b"saved"
        );
    }
}

#[test]
fn restore_selector_searches_nested_paths_and_reviews_collisions_before_writing() {
    use std::fs;

    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    fs::create_dir_all(root.join("source/docs")).unwrap();
    fs::create_dir(root.join("target")).unwrap();
    fs::write(root.join("source/docs/quarterly"), "saved notes").unwrap();
    for index in 0..70 {
        fs::write(root.join(format!("source/docs/candidate-{index:02}")), "").unwrap();
    }
    fs::write(root.join("source/alpha"), "saved alpha").unwrap();
    fs::write(root.join("source/unselected"), "not chosen").unwrap();
    fs::write(root.join("target/alpha"), "existing alpha").unwrap();
    fs::write(root.join("target/unrelated"), "keep").unwrap();
    for arguments in [
        vec![
            "storage", "add", "--name", "local", "--type", "local", "--path", "storage",
        ],
        vec!["backup", "-s", "local", "-k", "work", "-r", "source"],
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_gib"))
            .env("HOME", root)
            .env("USERPROFILE", root)
            .current_dir(root)
            .arg("--mode=json")
            .args(arguments)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    }

    let mut json = Terminal::spawn_with(
        root,
        &[
            "restore",
            "-s",
            "local",
            "-k",
            "work",
            "--backup",
            "latest",
            "--target-path",
            "target",
            "--mode=json",
            "--only",
        ],
        |command| {
            command.current_dir(root);
        },
    );
    assert_eq!(json.finish().code(), Some(2), "{}", json.output());
    let diagnostic: Value = serde_json::from_str(&json.output()).unwrap();
    assert_eq!(diagnostic["type"], "error");
    assert!(
        diagnostic["data"]["message"]
            .as_str()
            .unwrap()
            .contains("--only")
    );

    let arguments = [
        "restore",
        "-s",
        "local",
        "-k",
        "work",
        "--target-path",
        "target",
        "--only",
    ];
    let start = || {
        Terminal::spawn_with(root, &arguments, |command| {
            command.current_dir(root);
        })
    };
    let mut cancelled = start();
    cancelled.wait_for("Select snapshot");
    cancelled.send("\r");
    cancelled.wait_for_screen("Select restore paths");
    cancelled.send("\x1b");
    assert!(!cancelled.finish().success());
    assert_eq!(
        fs::read_to_string(root.join("target/alpha")).unwrap(),
        "existing alpha"
    );

    let review = |session: &mut Terminal| {
        session.wait_for("Select snapshot");
        session.send("\r");
        session.wait_for_screen("[ ] alpha");
        session.send(" ");
        session.wait_for_screen("[x] alpha");
        session.send("\x1b[B\x1b[C");
        session.wait_for_screen("candidate-00");
        session.send("\x1b[D");
        session.wait_for_screen("[x] alpha");
        session.send("/quarterly\r");
        session.wait_for_screen("docs/quarterly");
        session.send(" ");
        session.wait_for_screen("2 selected");
        session.send("\r");
        session.wait_for("Approve these collisions");
        let output = session.output();
        assert!(output.contains("Restore review"), "{output:?}");
        assert!(
            output.contains("Collisions") && output.contains("1 existing entry differs"),
            "{output:?}"
        );
        assert!(output.contains("quarterly"), "{output:?}");
        assert!(!root.join("target/docs").exists());
    };

    let mut declined = start();
    review(&mut declined);
    declined.send("n\r");
    assert!(!declined.finish().success());
    assert_eq!(
        fs::read_to_string(root.join("target/alpha")).unwrap(),
        "existing alpha"
    );

    let mut approved = start();
    review(&mut approved);
    approved.send("y\r");
    assert!(approved.finish().success(), "{}", approved.output());
    assert_eq!(
        fs::read_to_string(root.join("target/alpha")).unwrap(),
        "saved alpha"
    );
    assert_eq!(
        fs::read_to_string(root.join("target/docs/quarterly")).unwrap(),
        "saved notes"
    );
    assert_eq!(
        fs::read_to_string(root.join("target/unrelated")).unwrap(),
        "keep"
    );
    assert!(!root.join("target/unselected").exists());
}
