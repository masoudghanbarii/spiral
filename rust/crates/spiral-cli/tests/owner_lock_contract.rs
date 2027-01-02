//! A second server on one data folder is refused (issue #5304).

use spiral_store::owner_lock::claim;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

fn home(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("spiral-owner-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn spiral(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_spiral"));
    command
        .args(args)
        .current_dir(home)
        .env("SPIRAL_HOME", home)
        .env("HOME", home)
        .env_remove("ISSUE_AGENT_DIR")
        .env_remove("AGENT_DASHBOARD_PORT")
        .env_remove("AGENT_DASHBOARD_BIND")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// A server that owns its folder once it has announced itself.
struct Server {
    child: Child,
    // Kept open: a closed pipe would end the server at its next line.
    _out: BufReader<std::process::ChildStdout>,
}

impl Server {
    fn start(home: &Path) -> std::io::Result<Server> {
        let mut child = spiral(home, &["serve", "--port", "0"]).spawn()?;
        let mut out = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| std::io::Error::other("no stdout"))?,
        );
        let mut line = String::new();
        out.read_line(&mut line)?;
        assert!(line.contains("loopback only"), "no announcement: {line}");
        Ok(Server { child, _out: out })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn refused(output: &Output, role: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!("another `spiral {role}`")),
        "{stderr}"
    );
}

#[test]
fn a_second_serve_is_refused_until_the_first_one_dies() -> std::io::Result<()> {
    let home = home("serve");
    std::fs::create_dir_all(&home)?;
    let first = Server::start(&home)?;
    refused(&spiral(&home, &["serve", "--port", "0"]).output()?, "serve");
    // Reading stays open to every other command.
    let read = spiral(&home, &["score"]).output()?;
    assert!(!String::from_utf8_lossy(&read.stderr).contains("already works"));
    // A killed owner leaves its file behind, and the next one takes over.
    drop(first);
    let _next = Server::start(&home)?;
    Ok(())
}

#[test]
fn a_second_run_takes_no_work() -> Result<(), Box<dyn std::error::Error>> {
    let home = home("run");
    let _held = claim(&home, "run")?;
    refused(&spiral(&home, &["run", "--once"]).output()?, "run");
    Ok(())
}
