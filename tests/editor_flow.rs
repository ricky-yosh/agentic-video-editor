//! Process-level checks for the CLI, local socket, and saved timeline.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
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
        Self::start_with_path(root, socket_name, None)
    }

    fn start_with_path(root: &Path, socket_name: &str, extra_path: Option<&Path>) -> Self {
        let socket = root.join(socket_name);
        let mut command = Command::new(env!("CARGO_BIN_EXE_ave"));
        command
            .args(["--socket"])
            .arg(&socket)
            .arg("serve")
            .current_dir("/");
        if let Some(extra_path) = extra_path {
            let path = std::env::var_os("PATH").expect("PATH");
            command.env(
                "PATH",
                std::env::join_paths(
                    std::iter::once(extra_path.to_owned()).chain(std::env::split_paths(&path)),
                )
                .unwrap(),
            );
        }
        let child = command.spawn().expect("start AVE server");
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
    assert_eq!(original["version"], 7);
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

#[test]
fn save_as_is_atomic_revision_checked_and_switches_project() {
    let fixture = TempDir::with_prefix_in("ave-", "/tmp").unwrap();
    let cwd = fixture.path();
    let mut server = Server::start(cwd, "ave.sock");
    server.call(cwd, &["create", "original.ave.json"]);
    let edited = server.call(cwd, &["add-track", "audio"]);
    let original = fs::read(cwd.join("original.ave.json")).unwrap();
    let snapshot = server.raw(r#"{"jsonrpc":"2.0","method":"timeline.snapshot","id":1}"#);
    let revision = &snapshot["result"]["revision"];
    let stale = server.raw(
        &json!({
            "jsonrpc":"2.0","method":"project.saveAs","id":1,
            "params":{"path":cwd.join("copy.ave.json"),"expected_revision":"stale"}
        })
        .to_string(),
    );
    assert_eq!(stale["error"]["code"], -32005);
    assert!(!cwd.join("copy.ave.json").exists());
    assert!(
        !server
            .run(cwd, &["save-as", "original.ave.json"])
            .status
            .success()
    );
    assert!(
        !server
            .run(cwd, &["save-as", "missing/copy.ave.json"])
            .status
            .success()
    );
    let unchanged = server.raw(r#"{"jsonrpc":"2.0","method":"timeline.snapshot","id":1}"#);
    assert_eq!(&unchanged["result"]["revision"], revision);
    let copied = server.raw(
        &json!({
            "jsonrpc":"2.0","method":"project.saveAs","id":1,
            "params":{"path":cwd.join("copy.ave.json"),"expected_revision":revision}
        })
        .to_string(),
    );
    assert_eq!(copied["result"]["project"], edited);
    assert_ne!(&copied["result"]["revision"], revision);
    assert_eq!(fs::read(cwd.join("original.ave.json")).unwrap(), original);
    assert_eq!(fs::read(cwd.join("copy.ave.json")).unwrap(), original);
    assert!(!server.run(cwd, &["undo"]).status.success());
    let mut other = Server::start(cwd, "other.sock");
    assert_eq!(other.call(cwd, &["open", "original.ave.json"]), edited);
    assert!(!other.run(cwd, &["open", "copy.ave.json"]).status.success());
    server.call(cwd, &["add-track", "video"]);
    assert_eq!(fs::read(cwd.join("original.ave.json")).unwrap(), original);
    other.stop();
    server.stop();
}

#[test]
fn document_snapshot_methods_return_canonical_path_and_reject_stale_switches() {
    let fixture = TempDir::with_prefix_in("ave-", "/tmp").unwrap();
    let cwd = fixture.path();
    let mut server = Server::start(cwd, "ave.sock");
    let client = ave::rpc::Client::new(server.socket.clone());
    let empty = client.session_info().unwrap();
    let first = client
        .activate_project(&cwd.join("first.ave.json"), true, Some(&empty.revision))
        .unwrap();
    assert_eq!(
        first.path,
        Some(cwd.canonicalize().unwrap().join("first.ave.json"))
    );
    let second = client
        .activate_project(&cwd.join("second.ave.json"), true, Some(&first.revision))
        .unwrap();
    assert_ne!(first.revision, second.revision);
    assert!(matches!(
        client.activate_project(&cwd.join("first.ave.json"), false, Some(&first.revision)),
        Err(ave::rpc::ClientError::Server { code: -32005, .. })
    ));
    assert_eq!(client.snapshot().unwrap().path, second.path);
    let opened = client
        .activate_project(&cwd.join("first.ave.json"), false, Some(&second.revision))
        .unwrap();
    assert_eq!(opened.path, first.path);
    server.stop();
}

#[test]
fn append_media_is_revision_checked_and_preserves_track_layout() {
    use ave::model::TrackLayout;
    use ave::rpc::{Client, ClientError, TimelineEdit};
    let fixture = TempDir::with_prefix_in("ave-import-", "/tmp").unwrap();
    let cwd = fixture.path();
    let path = cwd.join("video.mov");
    assert!(
        Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=32x32:r=25:d=0.4",
                "-c:v",
                "mpeg4"
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let mut server = Server::start(cwd, "ave.sock");
    let client = Client::new(server.socket.clone());
    server.call(cwd, &["create", "project.ave.json"]);
    let before = client.snapshot().unwrap();
    let primary = client
        .edit(
            TimelineEdit::AppendClip {
                path: path.clone(),
                track_id: 1,
            },
            Some(&before.revision),
        )
        .unwrap();
    assert_eq!(primary.project.tracks[0].layout, TrackLayout::Ripple);
    assert_eq!(primary.project.clips[0].path, path.canonicalize().unwrap());
    assert!(matches!(
        client.edit(
            TimelineEdit::AppendClip {
                path: path.clone(),
                track_id: 1
            },
            Some(&before.revision)
        ),
        Err(ClientError::Server { code: -32005, .. })
    ));
    server.call(cwd, &["add-track", "audio"]);
    let appended = server.call(cwd, &["append-clip", "video.mov", "2"]);
    assert_eq!(appended["tracks"][1]["layout"], "positioned");
    assert_eq!(appended["clips"][1]["start_ms"], 0);
    let appended_again = server.call(cwd, &["append-clip", "video.mov", "2"]);
    assert_eq!(appended_again["clips"][2]["start_ms"], 400);
    let saved = client.snapshot().unwrap();
    assert!(
        !server
            .run(cwd, &["append-clip", "missing.mov", "2"])
            .status
            .success()
    );
    assert_eq!(client.snapshot().unwrap().revision, saved.revision);
    assert_eq!(server.call(cwd, &["undo"])["clips"], appended["clips"]);
    server.stop();
}

#[test]
fn relink_missing_media_preserves_edits_and_rejects_short_replacements() {
    use ave::rpc::{Client, ClientError, TimelineEdit};
    let fixture = TempDir::with_prefix_in("ave-relink-", "/tmp").unwrap();
    let cwd = fixture.path();
    for (name, duration) in [
        ("old.mov", "1"),
        ("replacement.mov", "2"),
        ("short.mov", "0.2"),
        ("handle.mov", "0.8"),
    ] {
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c=blue:s=32x32:r=25:d={duration}"),
                    "-c:v",
                    "mpeg4"
                ])
                .arg(cwd.join(name))
                .status()
                .unwrap()
                .success()
        );
    }
    let mut server = Server::start(cwd, "ave.sock");
    let client = Client::new(server.socket.clone());
    server.call(cwd, &["create", "project.ave.json"]);
    server.call(cwd, &["add-clip", "old.mov"]);
    server.call(cwd, &["trim", "1", "200", "800"]);
    let placed = server.call(cwd, &["move-clip", "1", "1", "500"]);
    fs::remove_file(cwd.join("old.mov")).unwrap();
    let before = client.snapshot().unwrap();
    assert!(
        !server
            .run(cwd, &["relink-clip", "1", "short.mov"])
            .status
            .success()
    );
    assert_eq!(client.snapshot().unwrap().revision, before.revision);
    let replacement = cwd.join("replacement.mov");
    let relinked = client
        .edit(
            TimelineEdit::RelinkClip {
                clip_id: 1,
                path: replacement.clone(),
            },
            Some(&before.revision),
        )
        .unwrap();
    let clip = &relinked.project.clips[0];
    assert_eq!(clip.path, replacement.canonicalize().unwrap());
    assert_eq!(clip.media_duration_ms, 2000);
    assert_eq!(
        (
            clip.id,
            clip.track_id,
            clip.start_ms,
            clip.source_in_ms,
            clip.source_out_ms,
            clip.duration_ms
        ),
        (1, 1, 500, 200, 800, 600)
    );
    assert!(matches!(
        client.edit(
            TimelineEdit::RelinkClip {
                clip_id: 1,
                path: replacement.clone()
            },
            Some(&before.revision)
        ),
        Err(ClientError::Server { code: -32005, .. })
    ));
    let no_op = client
        .edit(
            TimelineEdit::RelinkClip {
                clip_id: 1,
                path: replacement,
            },
            Some(&relinked.revision),
        )
        .unwrap();
    assert_eq!(no_op.revision, relinked.revision);
    assert_eq!(server.call(cwd, &["undo"]), placed);
    server.call(cwd, &["place-clip", "replacement.mov", "1", "1100"]);
    server.call(cwd, &["trim", "2", "100", "1000"]);
    server.call(cwd, &["transition", "dissolve", "1", "2", "100"]);
    let with_transition = client.snapshot().unwrap();
    let output = server.run(cwd, &["relink-clip", "1", "handle.mov"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("transition"));
    assert_eq!(
        client.snapshot().unwrap().revision,
        with_transition.revision
    );
    server.stop();
}

#[test]
fn redo_is_revision_checked_branch_safe_and_preserves_allocated_ids() {
    use ave::rpc::{Client, ClientError, TimelineEdit};
    let fixture = TempDir::with_prefix_in("ave-history-", "/tmp").unwrap();
    let cwd = fixture.path();
    let mut server = Server::start(cwd, "ave.sock");
    let client = Client::new(server.socket.clone());
    server.call(cwd, &["create", "project.ave.json"]);
    let initial = client.snapshot().unwrap();
    assert!(!initial.can_undo && !initial.can_redo);
    server.call(cwd, &["add-track", "audio"]);
    server.call(cwd, &["add-track", "video"]);
    let edited = client.snapshot().unwrap();
    assert!(edited.can_undo && !edited.can_redo);
    server.call(cwd, &["undo"]);
    let undone = client.snapshot().unwrap();
    assert!(undone.can_undo && undone.can_redo);
    assert!(matches!(
        client.edit(TimelineEdit::Redo, Some(&edited.revision)),
        Err(ClientError::Server { code: -32005, .. })
    ));
    assert!(
        !server
            .run(cwd, &["reorder-track", "999", "0"])
            .status
            .success()
    );
    server.call(cwd, &["reorder-track", "1", "0"]); // no-op retains redo
    assert_eq!(client.snapshot().unwrap().revision, undone.revision);
    assert!(client.snapshot().unwrap().can_redo);
    server.call(cwd, &["open", "project.ave.json"]); // unchanged same-document open
    assert!(client.snapshot().unwrap().can_redo);
    assert_eq!(
        server.call(cwd, &["redo"])["tracks"],
        serde_json::to_value(&edited.project.tracks).unwrap()
    );
    assert!(!client.snapshot().unwrap().can_redo);
    server.call(cwd, &["undo"]);
    server.call(cwd, &["undo"]);
    let empty_history = client.snapshot().unwrap();
    assert!(!empty_history.can_undo && empty_history.can_redo);
    server.call(cwd, &["redo"]);
    let branch = server.call(cwd, &["add-track", "audio"]);
    assert_eq!(branch["tracks"][2]["id"], 4);
    assert!(!client.snapshot().unwrap().can_redo);
    assert!(!server.run(cwd, &["redo"]).status.success());
    server.call(cwd, &["save-as", "copy.ave.json"]);
    let copy = client.snapshot().unwrap();
    assert!(!copy.can_undo && !copy.can_redo);
    server.stop();
}

#[test]
fn document_activation_identity_distinguishes_switches_from_edits() {
    let fixture = TempDir::with_prefix_in("ave-identity-", "/tmp").unwrap();
    let cwd = fixture.path();
    let mut server = Server::start(cwd, "ave.sock");
    let client = ave::rpc::Client::new(server.socket.clone());
    server.call(cwd, &["create", "a.ave.json"]);
    let a = client.snapshot().unwrap();
    assert!(a.document_id.is_some());
    server.call(cwd, &["add-track", "audio"]);
    assert_eq!(client.snapshot().unwrap().document_id, a.document_id);
    server.call(cwd, &["open", "a.ave.json"]);
    assert_eq!(client.snapshot().unwrap().document_id, a.document_id);
    server.call(cwd, &["create", "b.ave.json"]);
    assert_ne!(client.snapshot().unwrap().document_id, a.document_id);
    server.call(cwd, &["open", "a.ave.json"]);
    let returned = client.snapshot().unwrap();
    assert_eq!(returned.path, a.path);
    assert_ne!(returned.document_id, a.document_id);
    server.stop();
}

#[test]
fn close_releases_project_lock_without_discarding_saved_edits() {
    let fixture = TempDir::with_prefix_in("ave-close-", "/tmp").unwrap();
    let cwd = fixture.path();
    let mut server = Server::start(cwd, "ave.sock");
    let client = ave::rpc::Client::new(server.socket.clone());
    server.call(cwd, &["create", "project.ave.json"]);
    let edited = server.call(cwd, &["add-track", "audio"]);
    let active = client.snapshot().unwrap();
    assert!(matches!(
        client.close_project(Some("stale")),
        Err(ave::rpc::ClientError::Server { code: -32005, .. })
    ));
    assert!(client.snapshot().is_ok());
    let closed = client.close_project(Some(&active.revision)).unwrap();
    assert!(closed.project.is_none());
    assert_ne!(closed.revision, active.revision);
    assert!(client.timeline().is_err());
    let info = server.call(cwd, &["session-info"]);
    assert!(info["project"].is_null());
    let mut other = Server::start(cwd, "other.sock");
    assert_eq!(other.call(cwd, &["open", "project.ave.json"]), edited);
    other.stop();
    server.call(cwd, &["open", "project.ave.json"]);
    let reopened = client.snapshot().unwrap();
    assert!(!reopened.can_undo && !reopened.can_redo);
    assert_ne!(reopened.document_id, active.document_id);
    assert!(server.call(cwd, &["close"])["project"].is_null());
    server.stop();
}

#[test]
fn media_preflight_and_batch_import_are_atomic_ordered_and_revision_checked() {
    use ave::model::{MAX_IMPORT_PATH_BYTES, MAX_IMPORT_PATHS, TrackLayout};
    use ave::rpc::{Client, ClientError, TimelineEdit};
    use std::os::unix::fs::symlink;

    let fixture = TempDir::with_prefix_in("ave-batch-", "/tmp").unwrap();
    let cwd = fixture.path();
    let video = cwd.join("video.mov");
    let audio = cwd.join("audio.wav");
    let av = cwd.join("both.mov");
    let alias = cwd.join("alias.wav");
    let invalid = cwd.join("not-media.txt");
    let ffmpeg = |args: &[&str], path: &Path| {
        assert!(
            Command::new("ffmpeg")
                .args(["-nostdin", "-v", "error", "-f", "lavfi"])
                .args(args)
                .arg(path)
                .status()
                .unwrap()
                .success()
        );
    };
    ffmpeg(
        &["-i", "color=c=blue:s=32x32:r=25:d=0.4", "-c:v", "mpeg4"],
        &video,
    );
    ffmpeg(
        &["-i", "sine=frequency=440:duration=0.2", "-c:a", "pcm_s16le"],
        &audio,
    );
    ffmpeg(
        &[
            "-i",
            "color=c=red:s=32x32:r=25:d=0.6",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=660:duration=0.6",
            "-c:v",
            "mpeg4",
            "-c:a",
            "pcm_s16le",
        ],
        &av,
    );
    let cover = cwd.join("cover.m4a");
    ffmpeg(
        &[
            "-i",
            "sine=frequency=220:duration=0.2",
            "-f",
            "lavfi",
            "-i",
            "color=c=green:s=32x32",
            "-map",
            "0:a",
            "-map",
            "1:v",
            "-c:a",
            "aac",
            "-c:v",
            "mjpeg",
            "-frames:v",
            "1",
            "-disposition:v",
            "attached_pic",
        ],
        &cover,
    );
    symlink(&audio, &alias).unwrap();
    fs::write(&invalid, "not media").unwrap();

    let server = Server::start(cwd, "ave.sock");
    let client = Client::new(server.socket.clone());
    assert!(matches!(
        client.inspect_media(&audio, None),
        Err(ClientError::Server { code: -32001, .. })
    ));
    server.call(cwd, &["create", "cut.json"]);
    let empty = client.snapshot().unwrap();
    let saved = fs::read(cwd.join("cut.json")).unwrap();
    let video_info = client.inspect_media(&video, Some(&empty.revision)).unwrap();
    assert_eq!(video_info.path, video.canonicalize().unwrap());
    assert_eq!(video_info.duration_ms, 400);
    assert!(video_info.has_video && !video_info.has_audio);
    let audio_info = client.inspect_media(&alias, Some(&empty.revision)).unwrap();
    assert_eq!(audio_info.path, audio.canonicalize().unwrap());
    assert_eq!(audio_info.duration_ms, 200);
    assert!(!audio_info.has_video && audio_info.has_audio);
    let av_info = client.inspect_media(&av, Some(&empty.revision)).unwrap();
    assert_eq!(av_info.duration_ms, 600);
    assert!(av_info.has_video && av_info.has_audio);
    let cover_info = client.inspect_media(&cover, Some(&empty.revision)).unwrap();
    assert!(
        cover_info.has_audio && !cover_info.has_video,
        "cover art is not a renderable video stream"
    );
    assert!(matches!(
        client.inspect_media(&invalid, Some(&empty.revision)),
        Err(ClientError::Server { code: -32003, .. })
    ));
    assert!(matches!(
        client.inspect_media(cwd, Some(&empty.revision)),
        Err(ClientError::Server { code: -32003, .. })
    ));
    assert_eq!(client.snapshot().unwrap().revision, empty.revision);
    assert_eq!(fs::read(cwd.join("cut.json")).unwrap(), saved);
    assert!(!client.snapshot().unwrap().can_undo);

    // Raw requests must enforce bounds even if clients bypass Rust-side validation.
    for paths in [
        vec![],
        vec![video.clone(); MAX_IMPORT_PATHS + 1],
        vec![PathBuf::from(format!(
            "/{}",
            "\"".repeat(MAX_IMPORT_PATH_BYTES / 2)
        ))],
        vec![PathBuf::from("relative.mov")],
    ] {
        let request = json!({"jsonrpc":"2.0","id":1,"method":"timeline.appendClips","params":{"paths":paths,"track_id":1,"expected_revision":empty.revision}});
        let response = server.raw(&request.to_string());
        assert_eq!(response["error"]["code"], -32602, "{response}");
    }

    let batch = |paths, track_id| TimelineEdit::AppendClips { paths, track_id };
    let error = client.edit(
        batch(vec![video.clone(), invalid.clone()], 1),
        Some(&empty.revision),
    );
    assert!(
        matches!(error,Err(ClientError::Server{code:-32003,message}) if message.contains("not-media.txt"))
    );
    let unchanged = client.snapshot().unwrap();
    assert_eq!(unchanged.project, empty.project);
    assert_eq!(unchanged.revision, empty.revision);
    assert!(!unchanged.can_undo);
    assert_eq!(fs::read(cwd.join("cut.json")).unwrap(), saved);

    // The primary ripple track accepts audio-only media; canonical duplicates collapse.
    let imported = client
        .edit(
            batch(vec![video.clone(), alias.clone(), audio.clone()], 1),
            Some(&empty.revision),
        )
        .unwrap();
    assert_ne!(imported.revision, empty.revision);
    assert_eq!(imported.project.tracks[0].layout, TrackLayout::Ripple);
    assert_eq!(imported.project.clips.len(), 2);
    assert_eq!(
        (
            imported.project.clips[0].id,
            imported.project.clips[0].start_ms
        ),
        (1, 0)
    );
    assert_eq!(
        (
            imported.project.clips[1].id,
            imported.project.clips[1].start_ms
        ),
        (2, 400)
    );
    assert_eq!(imported.project.clips[1].path, audio_info.path);
    assert!(matches!(
        client.inspect_media(&audio, Some(&empty.revision)),
        Err(ClientError::Server { code: -32005, .. })
    ));
    assert!(matches!(
        client.edit(batch(vec![audio.clone()], 1), Some(&empty.revision)),
        Err(ClientError::Server { code: -32005, .. })
    ));
    let undone = client
        .edit(TimelineEdit::Undo, Some(&imported.revision))
        .unwrap();
    assert!(undone.project.clips.is_empty());
    assert!(!undone.can_undo && undone.can_redo);
    let redone = client
        .edit(TimelineEdit::Redo, Some(&undone.revision))
        .unwrap();
    assert_eq!(redone.project, imported.project);

    server.call(cwd, &["add-track", "audio"]);
    server.call(cwd, &["place-clip", "audio.wav", "2", "500"]);
    let before_audio = client.snapshot().unwrap();
    let before_audio_bytes = fs::read(cwd.join("cut.json")).unwrap();
    let rejected = client.edit(
        batch(vec![audio.clone(), video.clone()], 2),
        Some(&before_audio.revision),
    );
    assert!(
        matches!(rejected,Err(ClientError::Server{code:-32003,message}) if message.contains("requires a source with audio"))
    );
    assert_eq!(client.snapshot().unwrap().project, before_audio.project);
    assert_eq!(client.snapshot().unwrap().revision, before_audio.revision);
    assert_eq!(fs::read(cwd.join("cut.json")).unwrap(), before_audio_bytes);
    let audio_batch = client
        .edit(
            batch(vec![av.clone(), audio.clone()], 2),
            Some(&before_audio.revision),
        )
        .unwrap();
    assert_eq!(
        audio_batch.project.tracks[1].layout,
        TrackLayout::Positioned
    );
    assert_eq!(&audio_batch.project.clips[..3], &before_audio.project.clips);
    assert_eq!(
        (
            audio_batch.project.clips[3].id,
            audio_batch.project.clips[3].start_ms
        ),
        (4, 700)
    );
    assert_eq!(
        (
            audio_batch.project.clips[4].id,
            audio_batch.project.clips[4].start_ms
        ),
        (5, 1300)
    );
    assert_eq!(audio_batch.project.clips[3].path, av_info.path);
    assert_eq!(audio_batch.project.clips[4].path, audio_info.path);
    let old = client
        .edit(TimelineEdit::Undo, Some(&audio_batch.revision))
        .unwrap();
    assert_eq!(old.project.clips, before_audio.project.clips);
    assert_eq!(
        client
            .edit(TimelineEdit::Redo, Some(&old.revision))
            .unwrap()
            .project,
        audio_batch.project
    );
    // CLI commands use the same validated APIs and allow intentional reuse across batches.
    assert_eq!(
        server.call(cwd, &["inspect-media", "alias.wav"])["path"],
        audio_info.path.to_str().unwrap()
    );
    let cli = server.call(cwd, &["append-clips", "2", "audio.wav", "both.mov"]);
    assert_eq!(cli["clips"].as_array().unwrap().len(), 7);
    assert_eq!(cli["clips"][5]["start_ms"], 1500);
    assert_eq!(cli["clips"][6]["start_ms"], 1700);
    let cli_before = client.snapshot().unwrap();
    // Legacy single append remains permissive on Audio tracks.
    let legacy = server.call(cwd, &["append-clip", "video.mov", "2"]);
    assert_eq!(legacy["clips"].as_array().unwrap().len(), 8);
    assert_eq!(legacy["clips"][7]["start_ms"], 2300);
    assert_eq!(
        client.edit(TimelineEdit::Undo, None).unwrap().project.clips,
        cli_before.project.clips
    );
}

#[test]
fn import_probes_bound_process_lifetime_and_diagnostics() {
    use ave::rpc::{Client, ClientError, TimelineEdit};

    let fixture = TempDir::with_prefix_in("ave-batch-probe-", "/tmp").unwrap();
    let root = fixture.path();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let ffprobe = bin.join("ffprobe");
    let source = root.join("source.wav");
    fs::write(&source, "fixture").unwrap();
    let set_probe = |script: &str| {
        fs::write(&ffprobe, script).unwrap();
        fs::set_permissions(&ffprobe, fs::Permissions::from_mode(0o700)).unwrap();
    };

    set_probe("#!/bin/sh\nexec sleep 30\n");
    let server = Server::start_with_path(root, "ave.sock", Some(&bin));
    let client = Client::new(server.socket.clone());
    server.call(root, &["create", "cut.json"]);
    let before = client.snapshot().unwrap();
    let started = Instant::now();
    assert!(
        matches!(client.inspect_media(&source,Some(&before.revision)),Err(ClientError::Server{code:-32003,message}) if message.contains("timed out"))
    );
    assert!(started.elapsed() < Duration::from_secs(8));
    assert_eq!(client.snapshot().unwrap().revision, before.revision);

    assert!(matches!(
        client.inspect_media_with_timeout(&source, Some(&before.revision), Duration::ZERO),
        Err(ClientError::Io {source, ..}) if source.kind() == std::io::ErrorKind::TimedOut
    ));
    let started = Instant::now();
    assert!(matches!(
        client.inspect_media_with_timeout(
            &source,
            Some(&before.revision),
            Duration::from_millis(100)
        ),
        Err(ClientError::ResponseLost { .. })
    ));
    assert!(started.elapsed() < Duration::from_secs(2));
    // The server still bounds and reaps its process even if this read-only client
    // stopped waiting early; a subsequent timeline read succeeds.
    assert_eq!(client.snapshot().unwrap().revision, before.revision);

    set_probe("#!/bin/sh\nhead -c 524288 /dev/zero >&2\nexec sleep 30\n");
    let started = Instant::now();
    assert!(
        matches!(client.edit(TimelineEdit::AppendClips{paths:vec![source.clone()],track_id:1},Some(&before.revision)),Err(ClientError::Server{code:-32003,message}) if message.contains("output exceeds"))
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(client.snapshot().unwrap().revision, before.revision);
    assert!(!client.snapshot().unwrap().can_undo);
}

#[test]
fn import_batch_shares_one_aggregate_probe_deadline() {
    use ave::rpc::{Client, ClientError, TimelineEdit};
    let fixture = TempDir::with_prefix_in("ave-batch-deadline-", "/tmp").unwrap();
    let root = fixture.path();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let ffprobe = bin.join("ffprobe");
    fs::write(
        &ffprobe,
        r#"#!/bin/sh
sleep 4
printf '%s\n' '{"streams":[{"codec_type":"audio"}],"format":{"duration":"1"}}'
"#,
    )
    .unwrap();
    fs::set_permissions(&ffprobe, fs::Permissions::from_mode(0o700)).unwrap();
    let paths: Vec<_> = (0..6)
        .map(|i| {
            let path = root.join(format!("source-{i}.wav"));
            fs::write(&path, "fixture").unwrap();
            path
        })
        .collect();
    let server = Server::start_with_path(root, "ave.sock", Some(&bin));
    let client = Client::new(server.socket.clone());
    server.call(root, &["create", "cut.json"]);
    let initial = client.snapshot().unwrap();
    let bytes = fs::read(root.join("cut.json")).unwrap();
    let started = Instant::now();
    assert!(
        matches!(client.edit(TimelineEdit::AppendClips{paths,track_id:1},Some(&initial.revision)),Err(ClientError::Server{code:-32003,message}) if message.contains("timed out"))
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(16) && elapsed < Duration::from_secs(23),
        "aggregate deadline took {elapsed:?}"
    );
    let after = client.snapshot().unwrap();
    assert_eq!(after.project, initial.project);
    assert_eq!(after.revision, initial.revision);
    assert!(!after.can_undo);
    assert_eq!(fs::read(root.join("cut.json")).unwrap(), bytes);
}

#[test]
fn thumbnail_decodes_real_source_frames_and_preview_without_mutating_timeline() {
    use ave::rpc::{Client, ClientError, Thumbnail};
    use std::os::unix::fs::symlink;

    let fixture = TempDir::with_prefix_in("ave-thumbnail-", "/tmp").unwrap();
    let root = fixture.path();
    let portrait = root.join("portrait.mov");
    let alias = root.join("alias.mov");
    let audio = root.join("audio.wav");
    let cover = root.join("cover.m4a");
    let still = root.join("still.png");
    let ffmpeg = |args: &[&str], path: &Path| {
        assert!(
            Command::new("ffmpeg")
                .args(["-nostdin", "-v", "error", "-f", "lavfi"])
                .args(args)
                .arg(path)
                .status()
                .unwrap()
                .success()
        );
    };
    ffmpeg(
        &[
            "-i",
            "color=red:s=64x96:r=25:d=2,drawbox=w=iw:h=ih:color=blue:t=fill:enable='gte(t,1)'",
            "-c:v",
            "mpeg4",
        ],
        &portrait,
    );
    ffmpeg(
        &["-i", "sine=frequency=440:duration=0.2", "-c:a", "pcm_s16le"],
        &audio,
    );
    ffmpeg(
        &[
            "-i",
            "sine=frequency=220:duration=0.2",
            "-f",
            "lavfi",
            "-i",
            "color=c=green:s=32x32",
            "-map",
            "0:a",
            "-map",
            "1:v",
            "-c:a",
            "aac",
            "-c:v",
            "mjpeg",
            "-frames:v",
            "1",
            "-disposition:v",
            "attached_pic",
        ],
        &cover,
    );
    ffmpeg(
        &[
            "-i",
            "color=c=green:s=32x32",
            "-c:v",
            "png",
            "-threads:v",
            "1",
            "-frames:v",
            "1",
        ],
        &still,
    );
    symlink(&portrait, &alias).unwrap();
    let server = Server::start(root, "ave.sock");
    let client = Client::new(server.socket.clone());
    assert!(matches!(
        client.thumbnail(&portrait, 200, None),
        Err(ClientError::Server { code: -32001, .. })
    ));
    server.call(root, &["create", "cut.json"]);
    let before = client.snapshot().unwrap();
    let original = fs::read(root.join("cut.json")).unwrap();
    let pixel = |thumb: &Thumbnail, x: usize, y: usize| -> [u8; 4] {
        let offset = (y * thumb.width as usize + x) * 4;
        thumb.rgba[offset..offset + 4].try_into().unwrap()
    };
    let assert_color = |actual: [u8; 4], expected: [u8; 4]| {
        assert!(
            actual
                .into_iter()
                .zip(expected)
                .all(|(a, b)| a.abs_diff(b) < 20),
            "{actual:?} != {expected:?}"
        );
    };

    // A staged source (not yet in the timeline) is accepted by canonical local reference.
    let red = client
        .thumbnail(&alias, 200, Some(&before.revision))
        .unwrap()
        .unwrap();
    assert_eq!((red.width, red.height), (320, 180));
    assert_eq!(red.rgba.len(), 230_400);
    assert_color(pixel(&red, 160, 90), [255, 0, 0, 255]);
    // Portrait content is centered without stretching or cropping.
    assert_color(pixel(&red, 0, 90), [0, 0, 0, 255]);
    assert_color(pixel(&red, 319, 90), [0, 0, 0, 255]);
    let blue = client
        .thumbnail(&portrait, 1200, Some(&before.revision))
        .unwrap()
        .unwrap();
    assert_color(pixel(&blue, 160, 90), [0, 0, 255, 255]);
    for path in [&audio, &cover, &still] {
        assert_eq!(
            client.thumbnail(path, 0, Some(&before.revision)).unwrap(),
            None,
            "{}",
            path.display()
        );
    }
    assert_eq!(
        client
            .thumbnail(&portrait, 10_000, Some(&before.revision))
            .unwrap(),
        None
    );
    assert!(matches!(
        client.thumbnail(&root.join("missing.mov"), 0, None),
        Err(ClientError::Server { code: -32003, .. })
    ));
    assert!(matches!(
        client.thumbnail(&portrait, u64::MAX, None),
        Err(ClientError::Server { code: -32602, .. })
    ));
    let relative=server.raw(r#"{"jsonrpc":"2.0","id":1,"method":"media.thumbnail","params":{"path":"portrait.mov","time_ms":0}}"#);
    assert_eq!(relative["error"]["code"], -32602);
    let unchanged = client.snapshot().unwrap();
    assert_eq!(unchanged.project, before.project);
    assert_eq!(unchanged.revision, before.revision);
    assert!(!unchanged.can_undo);
    assert_eq!(fs::read(root.join("cut.json")).unwrap(), original);

    server.call(root, &["add-clip", "portrait.mov"]);
    let added = client.snapshot().unwrap();
    assert!(matches!(
        client.thumbnail(&portrait, 200, Some(&before.revision)),
        Err(ClientError::Server { code: -32005, .. })
    ));
    let included = client
        .thumbnail(&portrait, 1200, Some(&added.revision))
        .unwrap()
        .unwrap();
    assert_eq!(included, blue);
    let preview = server.call(root, &["preview", "--wait"]);
    assert_eq!(preview["state"], "succeeded");
    let output = Path::new(preview["output"].as_str().unwrap());
    let generated = client
        .thumbnail(output, 1200, Some(&added.revision))
        .unwrap()
        .unwrap();
    assert_eq!((generated.width, generated.height), (320, 180));
    assert_color(pixel(&generated, 160, 90), [0, 0, 255, 255]);
    assert_eq!(client.snapshot().unwrap().revision, added.revision);
    assert_eq!(client.snapshot().unwrap().project, added.project);
}

#[test]
fn thumbnail_bounds_probe_decode_and_untrusted_output() {
    use ave::rpc::{Client, ClientError, THUMBNAIL_RESPONSE_TIMEOUT};
    let fixture = TempDir::with_prefix_in("ave-thumbnail-bounds-", "/tmp").unwrap();
    let root = fixture.path();
    let source = root.join("video.mov");
    assert!(
        Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=32x32:d=1",
                "-c:v",
                "mpeg4",
            ])
            .arg(&source)
            .status()
            .unwrap()
            .success()
    );
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let encoder = bin.join("ffmpeg");
    let set_script = |path: &Path, script: &str| {
        fs::write(path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    };
    set_script(&encoder, "#!/bin/sh\nexec sleep 30\n");
    let probe = bin.join("ffprobe");
    set_script(
        &probe,
        r#"#!/bin/sh
sleep 1
printf '%s\n' '{"streams":[{"index":0,"codec_type":"video"}],"format":{"format_name":"mov"}}'
"#,
    );
    let server = Server::start_with_path(root, "ave.sock", Some(&bin));
    let client = Client::new(server.socket.clone());
    server.call(root, &["create", "cut.json"]);
    let before = client.snapshot().unwrap();
    let bytes = fs::read(root.join("cut.json")).unwrap();
    let started = Instant::now();
    assert!(
        matches!(client.thumbnail(&source,0,Some(&before.revision)),Err(ClientError::Server{code:-32003,message}) if message.contains("timed out"))
    );
    let elapsed = started.elapsed();
    assert!(elapsed < THUMBNAIL_RESPONSE_TIMEOUT);
    assert!(
        elapsed < Duration::from_millis(4800),
        "combined probe and decode took {elapsed:?}"
    );
    assert_eq!(client.snapshot().unwrap().revision, before.revision);
    fs::remove_file(&probe).unwrap();
    set_script(&encoder, "#!/bin/sh\nprintf 'bad'\n");
    assert!(
        matches!(client.thumbnail(&source,0,None),Err(ClientError::Server{code:-32003,message}) if message.contains("byte length"))
    );
    set_script(
        &encoder,
        "#!/bin/sh\nhead -c 524288 /dev/zero\nexec sleep 30\n",
    );
    assert!(
        matches!(client.thumbnail(&source,0,None),Err(ClientError::Server{code:-32003,message}) if message.contains("size limit"))
    );
    set_script(&probe, "#!/bin/sh\nexec sleep 30\n");
    let started = Instant::now();
    assert!(
        matches!(client.thumbnail(&source,0,None),Err(ClientError::Server{code:-32003,message}) if message.contains("timed out"))
    );
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_eq!(client.snapshot().unwrap().revision, before.revision);
    assert_eq!(fs::read(root.join("cut.json")).unwrap(), bytes);
}
