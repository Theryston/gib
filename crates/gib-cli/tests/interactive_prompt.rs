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
fn corrects_a_missing_local_storage_path_in_the_prompt() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join("backups")).unwrap();
    let mut terminal = Terminal::spawn_with(home.path(), &["storage", "add"], |command| {
        command.current_dir(home.path());
    });

    terminal.wait_for("Storage name");
    terminal.send("Casa\r");
    terminal.wait_for("Storage type");
    terminal.send("local\r");
    terminal.wait_for("Local directory");
    terminal.send("backup\r");
    terminal.wait_for("could not read the Local directory");
    terminal.send("s\r");
    terminal.wait_for("Registered storage casa");
    assert!(terminal.finish().success(), "{}", terminal.output());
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
fn retries_a_prompted_webdav_url_after_collection_probe_failure() {
    use webdav::{BASIC_AUTH, PASSWORD, Reply, Server, USERNAME, collection_xml};

    let home = tempfile::tempdir().unwrap();
    let server = Server::start(|request| {
        assert_eq!(request.header("Authorization"), Some(BASIC_AUTH));
        if request.path == "/vault/" {
            Reply::new("207 Multi-Status", collection_xml(&request.path))
        } else {
            Reply::new("404 Not Found", PASSWORD)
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
            "--username",
            USERNAME,
            "--password",
            PASSWORD,
        ],
    );
    terminal.wait_for("WebDAV collection URL");
    terminal.send(&format!("{}\r", server.url("/missing/")));
    terminal.wait_for_after("404", "WebDAV collection URL");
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
}

impl Terminal {
    fn spawn(home: &Path, arguments: &[&str]) -> Self {
        Self::spawn_with(home, arguments, |_| {})
    }

    fn spawn_with(home: &Path, arguments: &[&str], configure: impl FnOnce(&mut Command)) -> Self {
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
                ws_row: 24,
                ws_col: 80,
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
