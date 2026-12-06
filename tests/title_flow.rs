//! End-to-end checks for title editing, project migration, and rendered overlays.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use ave::rpc::{Client, ClientError, TimelineEdit};
use ave::title::TitlePatch;
use serde_json::{Value, json};
use tempfile::TempDir;

const OVERLAY_TEXT: &str = r#"Café Δ Ж: '[\]' ;
100% %{pts} \"literal\""#;
const FRAME_WIDTH: usize = 320;
const FRAME_HEIGHT: usize = 180;

struct Server {
    child: Child,
    socket: PathBuf,
}

impl Server {
    fn start(root: &Path) -> Self {
        let socket = root.join("ave.sock");
        let child = Command::new(env!("CARGO_BIN_EXE_ave"))
            .env("AVE_SOCKET", &socket)
            .current_dir(root)
            .arg("serve")
            .spawn()
            .expect("start AVE server");
        let mut server = Self { child, socket };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !server.socket.exists() {
            assert!(
                server.child.try_wait().expect("check server").is_none()
                    && Instant::now() < deadline,
                "server failed to open its socket"
            );
            thread::sleep(Duration::from_millis(10));
        }
        server
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ave"))
            .env("AVE_SOCKET", &self.socket)
            .current_dir(self.socket.parent().expect("socket parent"))
            .args(args)
            .output()
            .expect("run AVE CLI")
    }

    fn call(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert_success(&output, &format!("ave {args:?}"));
        serde_json::from_slice(&output.stdout).expect("decode CLI JSON")
    }

    fn client(&self) -> Client {
        Client::new(self.socket.clone())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(None)) {
            return;
        }
        // A graceful shutdown also removes any ready preview.
        let _ = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn assert_success(output: &Output, description: &str) {
    assert!(
        output.status.success(),
        "{description}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn ffmpeg(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("ffmpeg")
        .current_dir(root)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error"])
        .args(args)
        .output()
        .expect("run FFmpeg");
    assert_success(&output, &format!("ffmpeg {args:?}"));
    output.stdout
}

#[test]
fn title_edits_migrate_reopen_and_undo_without_reusing_ids() {
    let fixture = TempDir::with_prefix_in("ave-title-", "/tmp").expect("create project fixture");
    let root = fixture.path();
    let project_path = root.join("legacy.json");
    let mut legacy = json!({
        "version": 3,
        "next_clip_id": 19,
        "next_track_id": 8,
        "tracks": [
            {"id": 1, "kind": "video", "layout": "ripple"},
            {"id": 4, "kind": "audio", "layout": "positioned"}
        ],
        "clips": [{
            "id": 12, "track_id": 4, "path": root.join("offline.wav"), "start_ms": 50,
            "duration_ms": 300, "source_in_ms": 100, "source_out_ms": 400,
            "media_duration_ms": 800
        }]
    });
    let bytes = legacy.to_string();
    fs::write(&project_path, &bytes).expect("write v3 project");

    let server = Server::start(root);
    let client = server.client();
    let migrated = server.call(&["open", "legacy.json"]);
    assert_eq!(migrated["version"], 7);
    for track in legacy["tracks"].as_array_mut().unwrap() {
        track["muted"] = json!(false);
    }
    for clip in legacy["clips"].as_array_mut().unwrap() {
        clip["muted"] = json!(false);
        clip["gain_percent"] = json!(100);
    }

    for field in ["tracks", "clips", "next_clip_id", "next_track_id"] {
        assert_eq!(migrated[field], legacy[field], "migration changed {field}");
    }
    assert_eq!(migrated["titles"], json!([]));
    assert_eq!(
        fs::read_to_string(&project_path).expect("read original project"),
        bytes,
        "open should not rewrite the v3 project"
    );
    let old_revision = client.snapshot().expect("inspect v3 migration").revision;

    let added = server.call(&["title", "add", "--text", OVERLAY_TEXT]);
    assert_eq!(added["titles"][0]["id"], 1);
    assert_eq!(added["titles"][0]["text"], OVERLAY_TEXT);
    let added_revision = client.snapshot().expect("inspect added title").revision;
    let added_on_disk = fs::read(&project_path).expect("read saved title");
    assert!(matches!(
        client.edit(
            TimelineEdit::RemoveTitle { title_id: 1 },
            Some(&old_revision)
        ),
        Err(ClientError::Server { code: -32005, .. })
    ));
    let invalid = server.run(&["title", "edit", "1", "--duration-ms", "0"]);
    assert!(!invalid.status.success(), "zero-duration edit should fail");
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("-32004"));
    assert_eq!(server.call(&["timeline"]), added);
    assert_eq!(
        fs::read(&project_path).expect("read unchanged project"),
        added_on_disk
    );
    assert_eq!(
        client
            .snapshot()
            .expect("inspect unchanged revision")
            .revision,
        added_revision
    );

    let live_edit = client
        .edit(
            TimelineEdit::EditTitle {
                title_id: 1,
                changes: TitlePatch {
                    size_px: Some(100),
                    start_ms: Some(300),
                    ..TitlePatch::default()
                },
            },
            Some(&added_revision),
        )
        .expect("edit title through RPC");
    let edited = server.call(&["timeline"]);
    assert_eq!(edited["titles"][0]["start_ms"], 300);
    assert_eq!(edited["titles"][0]["size_px"], 100);
    assert_eq!(edited["titles"][0]["text"], OVERLAY_TEXT);
    assert_eq!(
        edited,
        serde_json::to_value(live_edit.project).expect("serialize RPC timeline")
    );
    let no_change = server.call(&["title", "edit", "1", "--start-ms", "300"]);
    assert_eq!(no_change, edited);
    assert_eq!(
        client.snapshot().expect("inspect no-op revision").revision,
        live_edit.revision
    );
    assert_eq!(server.call(&["undo"]), added);
    assert_eq!(
        server.call(&[
            "title",
            "edit",
            "1",
            "--start-ms",
            "300",
            "--size-px",
            "100"
        ]),
        edited
    );
    drop(server);

    let server = Server::start(root);
    assert_eq!(server.call(&["open", "legacy.json"]), edited);
    let removed = server.call(&["title", "remove", "1"]);
    assert_eq!(removed["titles"], json!([]));
    assert_eq!(server.call(&["undo"]), edited);
    let added_again = server.call(&["title", "add", "--text", "Fresh"]);
    assert_eq!(added_again["titles"][1]["id"], 2);
    let undone = server.call(&["undo"]);
    assert_eq!(undone["titles"], edited["titles"]);
    drop(server);

    let server = Server::start(root);
    assert_eq!(server.call(&["open", "legacy.json"]), undone);
    let newest = server.call(&["title", "add", "--text", "Another"]);
    assert_eq!(newest["titles"][1]["id"], 3);
}

struct Frame(Vec<u8>);

impl Frame {
    fn at(root: &Path, source: &str, seconds: &str) -> Self {
        let bytes = ffmpeg(
            root,
            &[
                "-ss",
                seconds,
                "-i",
                source,
                "-frames:v",
                "1",
                "-vf",
                &format!("scale={FRAME_WIDTH}:{FRAME_HEIGHT},format=rgb24"),
                "-threads",
                "1",
                "-f",
                "rawvideo",
                "-",
            ],
        );
        assert_eq!(bytes.len(), FRAME_WIDTH * FRAME_HEIGHT * 3);
        Self(bytes)
    }

    fn pixel(&self, x: usize, y: usize) -> [u8; 3] {
        let index = (y * FRAME_WIDTH + x) * 3;
        self.0[index..index + 3]
            .try_into()
            .expect("decode RGB triplet")
    }

    fn count(
        &self,
        x: std::ops::Range<usize>,
        y: std::ops::Range<usize>,
        predicate: impl Fn([u8; 3]) -> bool,
    ) -> usize {
        self.0
            .as_chunks::<3>()
            .0
            .iter()
            .enumerate()
            .filter(|(index, rgb)| {
                x.contains(&(index % FRAME_WIDTH))
                    && y.contains(&(index / FRAME_WIDTH))
                    && predicate(**rgb)
            })
            .count()
    }
}

fn audio_peak(root: &Path, path: &str, seconds: &str) -> u16 {
    ffmpeg(
        root,
        &[
            "-ss",
            seconds,
            "-i",
            path,
            "-t",
            "0.08",
            "-map",
            "0:a:0",
            "-ac",
            "1",
            "-c:a",
            "pcm_s16le",
            "-f",
            "s16le",
            "-",
        ],
    )
    .as_chunks::<2>()
    .0
    .iter()
    .map(|sample| i16::from_le_bytes(*sample).unsigned_abs())
    .max()
    .expect("decode PCM audio")
}

fn probe_duration(root: &Path, source: &str) -> f64 {
    let output = Command::new("ffprobe")
        .current_dir(root)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            source,
        ])
        .output()
        .expect("run FFprobe");
    assert_success(&output, "probe render duration");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("parse duration")
}

#[test]
fn rendered_titles_layer_literal_text_and_cards_without_changing_audio() {
    let fixture = TempDir::with_prefix_in("ave-title-", "/tmp").expect("create render fixture");
    let root = fixture.path();
    let source = root.join("base.mov");
    ffmpeg(
        root,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=320x180:r=30:d=2.6",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=2.6",
            "-c:v",
            "mpeg4",
            "-c:a",
            "pcm_s16le",
            "-shortest",
            "base.mov",
        ],
    );
    let original = fs::read(&source).expect("read source bytes");
    let server = Server::start(root);
    server.call(&["create", "scene.json"]);
    server.call(&["add-clip", "base.mov"]);
    server.call(&[
        "title",
        "add",
        "--text",
        OVERLAY_TEXT,
        "--start-ms",
        "400",
        "--duration-ms",
        "1500",
        "--x-percent",
        "10",
        "--y-percent",
        "45",
        "--alignment",
        "left",
        "--size-px",
        "64",
        "--weight",
        "semibold",
    ]);
    server.call(&[
        "title",
        "add",
        "--text",
        "CARD",
        "--start-ms",
        "1000",
        "--duration-ms",
        "1000",
        "--x-percent",
        "80",
        "--y-percent",
        "75",
        "--background",
        "#CC1C24",
    ]);
    server.call(&[
        "title",
        "add",
        "--text",
        "FRONT",
        "--start-ms",
        "1200",
        "--duration-ms",
        "400",
        "--x-percent",
        "15",
        "--y-percent",
        "20",
        "--alignment",
        "left",
        "--color",
        "#FFFF00",
        "--size-px",
        "100",
    ]);

    let export = server.call(&["export", "titles.mp4", "--wait"]);
    assert_eq!(export["state"], "succeeded");
    let duration = probe_duration(root, "titles.mp4");
    assert!((duration - 2.6).abs() < 0.08, "render duration {duration}");
    let white = |[red, green, blue]: [u8; 3]| red > 170 && green > 170 && blue > 170;

    let before = Frame::at(root, "titles.mp4", "0.36");
    let [red, green, blue] = before.pixel(8, 8);
    assert!(
        blue > 180 && red < 60 && green < 60,
        "base is blue: {red}, {green}, {blue}"
    );
    assert_eq!(before.count(0..FRAME_WIDTH, 0..FRAME_HEIGHT, white), 0);

    let transparent = Frame::at(root, "titles.mp4", "0.40");
    assert_eq!(transparent.pixel(8, 8), before.pixel(8, 8));
    assert!(
        transparent.count(27..300, 54..81, white) > 30,
        "first Unicode line should draw"
    );
    assert!(
        transparent.count(27..300, 81..109, white) > 30,
        "second literal line should draw"
    );
    assert_eq!(transparent.count(0..23, 0..FRAME_HEIGHT, white), 0);

    let stacked = Frame::at(root, "titles.mp4", "1.40");
    let [red, green, blue] = stacked.pixel(8, 8);
    assert!(
        red > 155 && green < 90 && blue < 90,
        "card should cover base: {red}, {green}, {blue}"
    );
    assert!(
        stacked.count(210..300, 110..155, white) > 25,
        "card text should draw"
    );
    assert_eq!(
        stacked.count(27..300, 55..109, white),
        0,
        "card should cover earlier title"
    );
    let yellow = |[red, green, blue]: [u8; 3]| red > 160 && green > 160 && blue < 110;
    assert!(
        stacked.count(40..150, 18..55, yellow) > 30,
        "later title should draw over card"
    );
    assert_eq!(
        Frame::at(root, "titles.mp4", "1.60").count(40..150, 18..55, yellow),
        0
    );
    assert_eq!(
        Frame::at(root, "titles.mp4", "2.00").pixel(8, 8),
        before.pixel(8, 8)
    );

    let base_peak = audio_peak(root, "titles.mp4", "0.20");
    assert!(
        base_peak > 1_000,
        "base clip is unexpectedly silent: {base_peak}"
    );
    assert!(
        audio_peak(root, "titles.mp4", "1.35").abs_diff(base_peak) < 500,
        "title card should preserve the base audio"
    );
    assert!(
        fs::read(&source).expect("read source after export") == original,
        "title rendering changed the source"
    );

    let preview = server.call(&["preview", "--wait"]);
    let preview_id = preview["id"].as_u64().expect("preview ID").to_string();
    assert_eq!(preview["state"], "succeeded");
    let updated = server.call(&["title", "edit", "2", "--clear-background"]);
    assert_eq!(updated["titles"][1]["background"], "transparent");
    let stale = server.call(&["job-status", &preview_id]);
    assert_eq!(stale["state"], "stale");
    assert!(stale["output"].is_null());
}

#[test]
fn a_title_only_timeline_renders_black_and_silence_around_the_title() {
    let fixture = TempDir::with_prefix_in("ave-title-", "/tmp").expect("create title-only fixture");
    let root = fixture.path();
    let server = Server::start(root);
    server.call(&["create", "only.json"]);
    server.call(&[
        "title",
        "add",
        "--text",
        "Only a title",
        "--start-ms",
        "300",
        "--duration-ms",
        "500",
        "--background",
        "#00AA00",
    ]);
    assert_eq!(
        server.call(&["export", "only.mp4", "--wait"])["state"],
        "succeeded"
    );
    let duration = probe_duration(root, "only.mp4");
    assert!(
        (duration - 0.8).abs() < 0.08,
        "title-only duration {duration}"
    );
    assert!(
        Frame::at(root, "only.mp4", "0.10")
            .pixel(8, 8)
            .into_iter()
            .all(|component| component < 30)
    );
    let [red, green, blue] = Frame::at(root, "only.mp4", "0.50").pixel(8, 8);
    assert!(
        green > 130 && red < 60 && blue < 60,
        "visible card: {red}, {green}, {blue}"
    );
    assert!(
        audio_peak(root, "only.mp4", "0.50") < 50,
        "title-only audio should be silent"
    );
}
