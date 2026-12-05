//! Process-level checks for the CLI, local socket, and saved timeline.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Server {
    child: Child,
    socket: PathBuf,
}

impl Server {
    fn start(root: &Path, socket_name: &str) -> Self {
        let socket = root.join(socket_name);
        let child = Command::new(env!("CARGO_BIN_EXE_ave"))
            .args(["--socket"])
            .arg(&socket)
            .arg("serve")
            .current_dir("/")
            .spawn()
            .expect("start AVE server");
        let mut server = Self { child, socket };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !server.socket.exists() {
            assert!(
                server.child.try_wait().unwrap().is_none() && Instant::now() < deadline,
                "server failed to start on {}",
                server.socket.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
        server
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ave"))
            .env("AVE_SOCKET", &self.socket)
            .current_dir(cwd)
            .args(args)
            .output()
            .expect("run AVE CLI")
    }

    fn call(&self, cwd: &Path, args: &[&str]) -> Value {
        let output = self.run(cwd, args);
        assert!(
            output.status.success(),
            "ave {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("CLI emits a project as JSON")
    }

    fn raw(&self, frame: &str) -> Value {
        let mut stream = UnixStream::connect(&self.socket).expect("connect RPC client");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        writeln!(stream, "{frame}").expect("write RPC frame");
        let mut response = String::new();
        BufReader::new(stream)
            .read_line(&mut response)
            .expect("read RPC frame");
        serde_json::from_str(&response).expect("decode RPC response")
    }

    fn stop(&mut self) {
        assert!(
            Command::new("kill")
                .args(["-TERM", &self.child.id().to_string()])
                .status()
                .expect("signal AVE server")
                .success()
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "server exited with {status}");
                break;
            }
            assert!(Instant::now() < deadline, "server did not stop on SIGTERM");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!self.socket.exists(), "server should remove its socket");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn cli_edits_are_visible_over_rpc_and_survive_restart() {
    // A short Unix socket path also works on macOS when TMPDIR is long.
    let fixture = TempDir::with_prefix_in("ave-", "/tmp").expect("create temporary fixture");
    let cwd = fixture.path();
    let video = cwd.join("fixture.mov");
    let output = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=32x32:r=25:d=0.4",
            "-c:v",
            "mpeg4",
        ])
        .arg(&video)
        .stdin(Stdio::null())
        .output()
        .expect("FFmpeg must be installed to run the media integration test");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut server = Server::start(cwd, "ave.sock");
    let created = server.call(cwd, &["create", "cut.ave.json"]);
    assert_eq!(created["clips"], json!([]));
    assert!(
        !server
            .run(cwd, &["add-clip", "cut.ave.json"])
            .status
            .success()
    );
    assert_eq!(server.call(cwd, &["timeline"]), created);
    server.call(cwd, &["add-clip", "fixture.mov"]);
    let edited = server.call(cwd, &["add-clip", "fixture.mov"]);
    assert_eq!(edited["clips"].as_array().unwrap().len(), 2);
    assert_eq!(edited["clips"][0]["duration_ms"], 400);
    assert_eq!(edited["clips"][0]["media_duration_ms"], 400);
    assert_eq!(edited["clips"][0]["source_in_ms"], 0);
    assert_eq!(edited["clips"][0]["source_out_ms"], 400);
    assert_eq!(edited["clips"][1]["start_ms"], 400);
    assert_eq!(
        edited["clips"][0]["path"],
        video.canonicalize().unwrap().to_str().unwrap()
    );

    let rpc = server.raw(r#"{"jsonrpc":"2.0","method":"timeline.inspect","id":"agent"}"#);
    assert_eq!(rpc["id"], "agent");
    assert_eq!(rpc["result"], edited);
    assert!(
        !server
            .run(cwd, &["create", "cut.ave.json"])
            .status
            .success()
    );
    assert!(
        !server
            .run(cwd, &["open", "missing.ave.json"])
            .status
            .success()
    );
    assert_eq!(server.call(cwd, &["timeline"]), edited);

    let mut other = Server::start(cwd, "other.sock");
    let output = other.run(cwd, &["open", "cut.ave.json"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("active on another server"));
    server.stop();

    assert_eq!(other.call(cwd, &["open", "cut.ave.json"]), edited);
    other.stop();

    let mut restarted = Server::start(cwd, "ave.sock");
    assert!(!restarted.run(cwd, &["timeline"]).status.success());
    assert_eq!(restarted.call(cwd, &["open", "cut.ave.json"]), edited);
    assert_eq!(restarted.call(cwd, &["timeline"]), edited);
    let added = restarted.call(cwd, &["add-clip", "fixture.mov"]);
    assert_eq!(added["clips"][2]["id"], 3);
    let undone = restarted.call(cwd, &["undo"]);
    assert_eq!(undone["clips"], edited["clips"]);
    restarted.stop();

    let mut after_undo = Server::start(cwd, "ave.sock");
    assert_eq!(after_undo.call(cwd, &["open", "cut.ave.json"]), undone);
    let added = after_undo.call(cwd, &["add-clip", "fixture.mov"]);
    assert_eq!(added["clips"][2]["id"], 4);
    after_undo.stop();
}

#[test]
fn semantic_edits_migrate_v1_preserve_source_ranges_and_undo() {
    let fixture = TempDir::with_prefix_in("ave-", "/tmp").expect("create edit fixture");
    let cwd = fixture.path();
    let path = cwd.join("legacy.ave.json");
    fs::write(
        &path,
        json!({"version": 1, "clips": [
            {"id": 1, "path": cwd.join("first.mov"), "start_ms": 0, "duration_ms": 400},
            {"id": 2, "path": cwd.join("second.mov"), "start_ms": 400, "duration_ms": 600}
        ]})
        .to_string(),
    )
    .expect("write v1 project");

    let mut server = Server::start(cwd, "ave.sock");
    let original = server.call(cwd, &["open", "legacy.ave.json"]);
    assert_eq!(original["version"], 6);
    assert_eq!(original["tracks"][0]["layout"], "ripple");
    assert_eq!(original["clips"][0]["track_id"], 1);
    assert_eq!(original["clips"][0]["source_out_ms"], 400);
    let snapshot = server.raw(r#"{"jsonrpc":"2.0","method":"timeline.snapshot","id":1}"#);
    let old_revision = &snapshot["result"]["revision"];
    assert!(old_revision.is_string());
    assert_eq!(snapshot["result"]["project"], original);

    let trimmed = server.call(cwd, &["trim", "1", "100", "350"]);
    assert_eq!(trimmed["clips"][0]["media_duration_ms"], 400);
    assert_eq!(trimmed["clips"][0]["source_in_ms"], 100);
    assert_eq!(trimmed["clips"][0]["source_out_ms"], 350);
    assert_eq!(trimmed["clips"][0]["duration_ms"], 250);
    assert_eq!(trimmed["clips"][1]["start_ms"], 250);
    let after_trim = fs::read(&path).expect("read saved trim");

    let invalid_edits: &[&[&str]] = &[
        &["trim", "1", "350", "350"],
        &["trim", "1", "0", "401"],
        &["trim", "99", "0", "100"],
        &["reorder", "1", "2"],
    ];
    for args in invalid_edits {
        let output = server.run(cwd, args);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("-32004"));
    }
    let stale = server.raw(
        &json!({
            "jsonrpc": "2.0", "id": 2, "method": "timeline.reorder",
            "params": {"clip_id": 1, "to_index": 1, "expected_revision": old_revision}
        })
        .to_string(),
    );
    assert_eq!(stale["error"]["code"], -32005);
    assert_eq!(server.call(cwd, &["timeline"]), trimmed);
    assert_eq!(fs::read(&path).unwrap(), after_trim);

    let reordered = server.call(cwd, &["reorder", "1", "1"]);
    assert_eq!(reordered["clips"][0]["id"], 2);
    assert_eq!(reordered["clips"][1]["id"], 1);
    assert_eq!(reordered["clips"][1]["start_ms"], 600);
    assert_eq!(reordered["clips"][1]["source_in_ms"], 100);
    assert_eq!(server.call(cwd, &["reorder", "1", "1"]), reordered);
    assert_eq!(server.call(cwd, &["undo"]), trimmed);
    assert_eq!(server.call(cwd, &["undo"]), original);
    let final_edit = server.call(cwd, &["trim", "2", "50", "500"]);
    let revised = server.raw(r#"{"jsonrpc":"2.0","method":"timeline.snapshot","id":1}"#);
    assert_eq!(revised["result"]["project"], final_edit);
    server.stop();

    let mut reopened = Server::start(cwd, "ave.sock");
    assert_eq!(reopened.call(cwd, &["open", "legacy.ave.json"]), final_edit);
    let stale_after_restart = reopened.raw(
        &json!({
            "jsonrpc": "2.0", "id": 3, "method": "timeline.undo",
            "params": {"expected_revision": revised["result"]["revision"]}
        })
        .to_string(),
    );
    assert_eq!(stale_after_restart["error"]["code"], -32005);
    assert!(!reopened.run(cwd, &["undo"]).status.success());
    assert_eq!(reopened.call(cwd, &["timeline"]), final_edit);

    let before_switch = reopened.raw(r#"{"jsonrpc":"2.0","method":"timeline.snapshot","id":1}"#);
    let other_path = cwd.join("copy.ave.json");
    fs::copy(&path, &other_path).expect("copy edited project");
    assert_eq!(reopened.call(cwd, &["open", "copy.ave.json"]), final_edit);
    let wrong_project = reopened.raw(
        &json!({
            "jsonrpc": "2.0", "id": 4, "method": "timeline.trim",
            "params": {"clip_id": 1, "source_in_ms": 0, "source_out_ms": 200,
                "expected_revision": before_switch["result"]["revision"]}
        })
        .to_string(),
    );
    assert_eq!(wrong_project["error"]["code"], -32005);
    assert_eq!(reopened.call(cwd, &["timeline"]), final_edit);
    reopened.stop();
}

#[test]
fn rpc_preserves_ids_and_uses_standard_error_codes() {
    let fixture = TempDir::with_prefix_in("ave-", "/tmp").expect("create socket fixture");
    let mut server = Server::start(fixture.path(), "ave.sock");
    assert_eq!(server.raw("{")["error"]["code"], -32700);
    assert_eq!(server.raw("[]")["error"]["code"], -32600);
    let batch = json!([
        {"jsonrpc": "2.0", "method": "timeline.inspect"},
        {"jsonrpc": "2.0", "method": "missing", "id": "a"},
        {"jsonrpc": "2.0", "method": "project.open", "params": {"path": "relative"}, "id": 2},
        {"jsonrpc": "2.0", "method": "timeline.inspect", "id": 3}
    ]);
    let responses = server.raw(&batch.to_string());
    assert_eq!(responses.as_array().unwrap().len(), 3);
    assert_eq!(responses[0]["id"], "a");
    assert_eq!(responses[0]["error"]["code"], -32601);
    assert_eq!(responses[1]["id"], 2);
    assert_eq!(responses[1]["error"]["code"], -32602);
    assert_eq!(responses[2]["id"], 3);
    assert_eq!(responses[2]["error"]["code"], -32001);
    server.stop();
}
