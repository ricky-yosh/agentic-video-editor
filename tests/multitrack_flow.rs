//! End-to-end checks for multitrack edits and FFmpeg composition.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use ave::rpc::{Client, ClientError, TimelineEdit};
use serde_json::{Value, json};
use tempfile::TempDir;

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
        if matches!(self.child.try_wait(), Ok(None)) {
            // Graceful shutdown also collects temporary previews.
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
fn v2_timeline_migrates_and_multitrack_edits_are_atomic_and_undoable() {
    let fixture = TempDir::with_prefix_in("ave-tracks-", "/tmp").expect("create project fixture");
    let root = fixture.path();
    let project_path = root.join("legacy.json");
    let legacy = json!({"version": 2, "next_clip_id": 13, "clips": [
        {"id": 4, "path": root.join("first.mov"), "start_ms": 0, "duration_ms": 350,
            "source_in_ms": 100, "source_out_ms": 450, "media_duration_ms": 800},
        {"id": 8, "path": root.join("second.mov"), "start_ms": 350, "duration_ms": 200,
            "source_in_ms": 50, "source_out_ms": 250, "media_duration_ms": 700}
    ]});
    fs::write(&project_path, legacy.to_string()).expect("write version 2 project");

    let server = Server::start(root);
    let client = server.client();
    let migrated = server.call(&["open", "legacy.json"]);
    assert_eq!(migrated["version"], 6);
    assert_eq!(
        migrated["tracks"],
        json!([{"id": 1, "kind": "video", "layout": "ripple"}])
    );
    assert_eq!(migrated["next_clip_id"], 13);
    assert_eq!(migrated["clips"][0]["track_id"], 1);
    assert_eq!(migrated["clips"][0]["source_in_ms"], 100);
    assert_eq!(migrated["clips"][0]["source_out_ms"], 450);
    assert_eq!(migrated["clips"][1]["id"], 8);
    assert_eq!(migrated["clips"][1]["start_ms"], 350);

    let trimmed = server.call(&["trim", "4", "200", "450"]);
    assert_eq!(trimmed["clips"][1]["start_ms"], 250);
    assert_eq!(server.call(&["undo"]), migrated);

    let old_revision = client.snapshot().expect("inspect revision").revision;
    let added = server.call(&["add-track", "video"]);
    assert_eq!(
        added["tracks"][1],
        json!({"id": 2, "kind": "video", "layout": "positioned"})
    );
    assert!(matches!(
        client.edit(
            TimelineEdit::MoveClip {
                clip_id: 8,
                track_id: 2,
                start_ms: 150
            },
            Some(&old_revision),
        ),
        Err(ClientError::Server { code: -32005, .. })
    ));
    assert_eq!(server.call(&["timeline"]), added);

    let moved = server.call(&["move-clip", "8", "2", "150"]);
    assert_eq!(moved["tracks"][0]["layout"], "positioned");
    assert_eq!(moved["clips"][1]["track_id"], 2);
    assert_eq!(moved["clips"][1]["start_ms"], 150);
    assert_eq!(moved["clips"][1]["source_in_ms"], 50);
    let after_move = fs::read(&project_path).expect("read saved move");
    let revision_after_move = client.snapshot().expect("inspect moved revision").revision;
    let overlapping = server.run(&["move-clip", "4", "2", "100"]);
    assert!(!overlapping.status.success());
    assert!(String::from_utf8_lossy(&overlapping.stderr).contains("-32004"));
    assert_eq!(server.call(&["timeline"]), moved);
    assert_eq!(
        fs::read(&project_path).expect("read unchanged project"),
        after_move
    );
    assert_eq!(
        client
            .snapshot()
            .expect("inspect unchanged revision")
            .revision,
        revision_after_move
    );

    let layered = server.call(&["reorder-track", "2", "0"]);
    assert_eq!(layered["tracks"][0]["id"], 2);
    assert_eq!(layered["clips"][0]["id"], 8);
    assert_eq!(server.call(&["undo"]), moved);
    assert_eq!(server.call(&["undo"]), added);
    assert_eq!(server.call(&["move-clip", "8", "2", "150"]), moved);
    assert_eq!(server.call(&["add-track", "audio"])["tracks"][2]["id"], 3);
    let saved = server.call(&["undo"]);
    assert_eq!(saved["clips"], moved["clips"]);
    assert_eq!(saved["tracks"], moved["tracks"]);
    drop(server);

    let reopened = Server::start(root);
    assert_eq!(reopened.call(&["open", "legacy.json"]), saved);
    assert_eq!(reopened.call(&["add-track", "audio"])["tracks"][2]["id"], 4);
}

fn create_render_fixtures(root: &Path) {
    ffmpeg(
        root,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=96x64:r=24:d=1.25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=1.25",
            "-c:v",
            "mpeg4",
            "-c:a",
            "pcm_s16le",
            "base.mov",
        ],
    );
    ffmpeg(
        root,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=lime:s=64x96:r=30:d=0.4",
            "-an",
            "-c:v",
            "ffv1",
            "upper.mkv",
        ],
    );
    ffmpeg(
        root,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=yellow:s=96x64:r=30:d=0.7",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=660:sample_rate=48000:duration=0.7",
            "-c:v",
            "mpeg4",
            "-c:a",
            "pcm_s16le",
            "audio-carrier.mov",
        ],
    );
    ffmpeg(
        root,
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=660:sample_rate=48000:duration=0.4",
            "-c:a",
            "pcm_s16le",
            "audio.wav",
        ],
    );
}

fn center_pixel(root: &Path, file: &str, offset: &str) -> [u8; 3] {
    ffmpeg(
        root,
        &[
            "-ss",
            offset,
            "-i",
            file,
            "-frames:v",
            "1",
            "-vf",
            "crop=2:2,scale=1:1,format=rgb24",
            "-threads",
            "1",
            "-f",
            "rawvideo",
            "-",
        ],
    )
    .try_into()
    .expect("decode one RGB pixel from frame center")
}

fn export_duration(root: &Path, file: &str) -> f64 {
    let output = Command::new("ffprobe")
        .current_dir(root)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "json",
            file,
        ])
        .output()
        .expect("run FFprobe");
    assert_success(&output, "probe multitrack export");
    let document: Value = serde_json::from_slice(&output.stdout).expect("decode FFprobe JSON");
    document["format"]["duration"]
        .as_str()
        .expect("probe container duration")
        .parse()
        .expect("parse container duration")
}

fn decode_audio(root: &Path, file: &str) -> Vec<f32> {
    let raw = ffmpeg(
        root,
        &[
            "-i",
            file,
            "-map",
            "0:a:0",
            "-ac",
            "1",
            "-ar",
            "48000",
            "-c:a",
            "pcm_f32le",
            "-f",
            "f32le",
            "-",
        ],
    );
    let (samples, trailing) = raw.as_chunks::<4>();
    assert!(trailing.is_empty());
    samples.iter().copied().map(f32::from_le_bytes).collect()
}

fn tone_level(samples: &[f32], start_ms: usize, frequency_hz: f64) -> f64 {
    let start = start_ms * 48;
    let window = &samples[start..start + 4_800];
    let (mut sine, mut cosine) = (0.0, 0.0);
    for (sample, index) in window.iter().zip(0_u32..) {
        let phase = std::f64::consts::TAU * frequency_hz * f64::from(index) / 48_000.0;
        let amplitude = f64::from(*sample);
        sine += amplitude * phase.sin();
        cosine += amplitude * phase.cos();
    }
    // A 100 ms window contains whole cycles of both fixture frequencies.
    2.0 * sine.hypot(cosine) / 4_800.0
}

#[test]
fn multitrack_render_preserves_gaps_layer_order_and_overlapping_audio() {
    let fixture = TempDir::with_prefix_in("ave-layers-", "/tmp").expect("create render fixture");
    let root = fixture.path();
    create_render_fixtures(root);
    let server = Server::start(root);
    server.call(&["create", "cut.json"]);
    server.call(&["add-track", "video"]);
    server.call(&["add-track", "audio"]);
    server.call(&["place-clip", "base.mov", "1", "250"]);
    server.call(&["place-clip", "upper.mkv", "2", "600"]);
    server.call(&["place-clip", "audio-carrier.mov", "3", "800"]);
    server.call(&["place-clip", "audio.wav", "3", "1500"]);
    let timeline = server.call(&["trim", "2", "50", "400"]);
    assert_eq!(timeline["clips"][0]["start_ms"], 250);
    assert_eq!(timeline["clips"][1]["start_ms"], 600);
    assert_eq!(timeline["clips"][1]["source_in_ms"], 50);
    assert_eq!(timeline["clips"][2]["start_ms"], 800);
    assert_eq!(timeline["clips"][3]["start_ms"], 1500);

    let preview = server.call(&["preview", "--wait"]);
    assert_eq!(preview["state"], "succeeded");
    let preview_id = preview["id"].as_u64().expect("preview ID").to_string();
    assert_eq!(
        server.call(&["export", "layers.mp4", "--wait"])["state"],
        "succeeded"
    );
    let duration = export_duration(root, "layers.mp4");
    assert!(
        (duration - 1.9).abs() < 0.035,
        "expected audio tail at 1.9s, got {duration}s"
    );

    for offset in ["0.100", "1.750"] {
        let pixel = center_pixel(root, "layers.mp4", offset);
        assert!(
            pixel.iter().all(|&channel| channel < 20),
            "expected black at {offset}s, got {pixel:?}"
        );
    }
    for offset in ["0.400", "1.200"] {
        let [red, green, blue] = center_pixel(root, "layers.mp4", offset);
        assert!(
            blue > 180 && red < 50 && green < 50,
            "expected base blue at {offset}s, got [{red}, {green}, {blue}]"
        );
    }
    let [red, green, blue] = center_pixel(root, "layers.mp4", "0.700");
    assert!(
        green > 180 && red < 50 && blue < 50,
        "expected upper green, got [{red}, {green}, {blue}]"
    );

    let audio = decode_audio(root, "layers.mp4");
    assert!(
        audio[4_800..9_600]
            .iter()
            .all(|sample| sample.abs() < 0.005)
    );
    let base_only = tone_level(&audio, 400, 440.0);
    let audio_only = tone_level(&audio, 1_650, 660.0);
    assert!(
        base_only > 0.04 && audio_only > 0.04,
        "quiet solo tones: {base_only}, {audio_only}"
    );
    assert!(tone_level(&audio, 400, 660.0) < 0.01);
    assert!(tone_level(&audio, 1_650, 440.0) < 0.01);
    assert!((tone_level(&audio, 900, 440.0) - base_only).abs() < 0.02);
    assert!((tone_level(&audio, 900, 660.0) - audio_only).abs() < 0.02);

    server.call(&["reorder-track", "2", "0"]);
    let stale_preview = server.call(&["job-status", &preview_id]);
    assert_eq!(stale_preview["state"], "stale");
    assert!(stale_preview["output"].is_null());
    server.call(&["export", "reordered.mp4", "--wait"]);
    let [red, green, blue] = center_pixel(root, "reordered.mp4", "0.700");
    assert!(
        blue > 180 && red < 50 && green < 50,
        "expected reordered blue, got [{red}, {green}, {blue}]"
    );
}
