//! Published sessions are selected explicitly and stale records cannot attach to a new backend.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

use ave::model::TrackKind;
use ave::rpc::{Client, ClientError, TimelineEdit};
use serde_json::Value;

struct Server {
    child: Child,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ave"));
    command
        .env("HOME", home)
        .env_remove("AVE_SOCKET")
        .current_dir("/");
    command
}

fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("CLI returns JSON")
}

fn start(home: &Path, socket: &Path, project: &Path) -> Server {
    let server = Server {
        child: command(home)
            .arg("--socket")
            .arg(socket)
            .args(["serve", "--discover"])
            .spawn()
            .expect("start discoverable AVE backend"),
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let result = command(home)
            .arg("--socket")
            .arg(socket)
            .arg("create")
            .arg(project)
            .output()
            .expect("create disposable project");
        if result.status.success() {
            return server;
        }
        assert!(
            Instant::now() < deadline,
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn selects_live_sessions_and_rejects_stale_or_reused_sockets() {
    let home = tempfile::tempdir().expect("private test home");
    let home = home.path().canonicalize().expect("absolute test home");
    assert_eq!(
        success(command(&home).arg("sessions").output().unwrap()),
        serde_json::json!([])
    );

    let sockets = tempfile::tempdir().expect("private test socket directory");
    fs::set_permissions(sockets.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let first = sockets.path().join("one.sock");
    let second = sockets.path().join("two.sock");
    let first_project = home.join("one.ave.json");
    let second_project = home.join("two.ave.json");
    let mut one = start(&home, &first, &first_project);
    let _two = start(&home, &second, &second_project);

    let discovered = success(command(&home).arg("sessions").output().unwrap());
    let sessions = discovered.as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    let id_for = |project: &Path| {
        sessions
            .iter()
            .find(|session| session["project"].as_str() == project.to_str())
            .expect("list exact active project")["id"]
            .as_str()
            .unwrap()
    };
    let first_id = id_for(&first_project);
    let second_id = id_for(&second_project);
    let edited = success(
        command(&home)
            .args(["--session", first_id, "add-track", "audio"])
            .output()
            .unwrap(),
    );
    assert_eq!(edited["tracks"].as_array().unwrap().len(), 2);
    let untouched = success(
        command(&home)
            .args(["--session", second_id, "timeline"])
            .output()
            .unwrap(),
    );
    assert_eq!(untouched["tracks"].as_array().unwrap().len(), 1);
    let registry = home.join(".ave/sessions");
    assert_eq!(
        fs::metadata(&registry).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&first).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let wrong_server = Client::for_session(second.clone(), first_id.into());
    assert!(matches!(
        wrong_server.edit(
            TimelineEdit::AddTrack {
                kind: TrackKind::Audio
            },
            None
        ),
        Err(ClientError::Server { code: -32007, .. })
    ));

    let first_record = registry.join(format!("{first_id}.json"));
    assert!(first_record.exists());
    one.child.kill().unwrap();
    one.child.wait().unwrap();
    assert!(
        first_record.exists(),
        "simulated crash left a stale registration"
    );
    fs::remove_file(&first).unwrap();
    let _replacement = start(&home, &first, &home.join("replacement.ave.json"));

    let listed = success(command(&home).arg("sessions").output().unwrap());
    let listed = listed.as_array().unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|session| session["id"] != first_id));
    let stale = command(&home)
        .args(["--session", first_id, "timeline"])
        .output()
        .unwrap();
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("unavailable"));
    for unsafe_id in ["../../anything", "auto"] {
        assert!(
            !command(&home)
                .args(["--session", unsafe_id, "timeline"])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
}

#[test]
fn discovers_and_selects_an_empty_backend() {
    let home = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .expect("private test home and socket directory");
    let home = home.path().canonicalize().unwrap();
    let socket = home.join("blank.sock");
    let _server = Server {
        child: command(&home)
            .arg("--socket")
            .arg(&socket)
            .args(["serve", "--discover"])
            .spawn()
            .unwrap(),
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let discovered = loop {
        let listed = success(command(&home).arg("sessions").output().unwrap());
        if !listed.as_array().unwrap().is_empty() {
            break listed;
        }
        assert!(Instant::now() < deadline, "empty backend not discovered");
        std::thread::sleep(Duration::from_millis(25));
    };
    let id = discovered[0]["id"].as_str().unwrap();
    assert!(discovered[0]["project"].is_null());
    let info = success(
        command(&home)
            .args(["--session", id, "session-info"])
            .output()
            .unwrap(),
    );
    assert_eq!(info["id"], id);
    assert!(info["project"].is_null());
    assert!(
        !command(&home)
            .args(["--session", id, "timeline"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let path = home.join("new.ave.json");
    success(
        command(&home)
            .args(["--session", id, "create"])
            .arg(&path)
            .output()
            .unwrap(),
    );
    let listed = success(command(&home).arg("sessions").output().unwrap());
    assert_eq!(listed[0]["id"], id);
    assert_eq!(listed[0]["project"], path.to_str().unwrap());
}
