//! Executable checks for project settings and the 60 fps output clock.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use ave::rpc::{Client, ClientError, TimelineEdit};
use ave::settings::SettingsPatch;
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

    fn root(&self) -> &Path {
        self.socket.parent().expect("socket parent")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ave"))
            .env("AVE_SOCKET", &self.socket)
            .current_dir(self.root())
            .args(args)
            .output()
            .expect("run AVE CLI")
    }

    fn call(&self, args: &[&str]) -> Value {
        serde_json::from_slice(&success(self.run(args), &format!("ave {args:?}")))
            .expect("decode CLI JSON")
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

fn success(output: Output, description: &str) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{description}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn ffmpeg(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("ffmpeg")
        .current_dir(root)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error"])
        .args(args)
        .output()
        .expect("run FFmpeg");
    success(output, &format!("ffmpeg {args:?}"))
}

#[test]
fn settings_migrate_lazily_and_resolve_preview_and_export_jobs() {
    let fixture =
        TempDir::with_prefix_in("ave-settings-", "/tmp").expect("create settings fixture");
    let root = fixture.path();
    let path = root.join("cut.json");
    let original = json!({
        "version": 5, "next_clip_id": 1, "next_track_id": 2, "next_title_id": 2,
        "next_transition_id": 1,
        "tracks": [{"id": 1, "kind": "video", "layout": "ripple"}],
        "clips": [], "transitions": [],
        "titles": [{"id": 1, "text": "Legacy title", "start_ms": 0, "duration_ms": 200,
            "x_percent": 50, "y_percent": 50, "alignment": "center", "size_px": 56,
            "weight": "regular", "color": {"r": 255, "g": 255, "b": 255},
            "background": "transparent"}]
    })
    .to_string();
    fs::write(&path, &original).expect("write v5 project");
    let server = Server::start(root);
    let client = server.client();
    let defaults = json!({"width": 1280, "height": 720, "fps": 30});
    let hd60 = json!({"width": 1920, "height": 1080, "fps": 60});
    let migrated = server.call(&["open", "cut.json"]);
    assert_eq!(migrated["version"], 7);
    assert_eq!(migrated["settings"], defaults);
    assert_eq!(migrated["titles"][0]["text"], "Legacy title");
    assert_eq!(server.call(&["settings"]), defaults);
    assert_eq!(
        fs::read_to_string(&path).expect("read migrated file"),
        original
    );
    let old_revision = client.snapshot().expect("initial snapshot").revision;

    let preview = server.call(&["preview", "--wait"]);
    assert_eq!(
        preview["settings"],
        json!({"width": 640, "height": 360, "fps": 30})
    );
    let preview_id = preview["id"].to_string();

    assert_eq!(
        server.call(&[
            "settings", "--width", "1920", "--height", "1080", "--fps", "60"
        ]),
        hd60
    );
    let saved = fs::read(&path).expect("read saved project");
    let revision = client.snapshot().expect("updated snapshot").revision;
    let stale_preview = server.call(&["job-status", &preview_id]);
    assert_eq!(stale_preview["state"], "stale");
    assert!(stale_preview["output"].is_null());

    let stale = client.edit(
        TimelineEdit::SetSettings {
            settings: SettingsPatch {
                fps: Some(25),
                ..SettingsPatch::default()
            },
        },
        Some(&old_revision),
    );
    assert!(matches!(
        stale,
        Err(ClientError::Server { code: -32005, .. })
    ));
    for (flag, value) in [("--width", "1919"), ("--height", "0"), ("--fps", "59")] {
        let output = server.run(&["settings", flag, value]);
        assert!(
            !output.status.success(),
            "invalid settings accepted: {flag} {value}"
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("-32004"));
    }
    assert_eq!(server.call(&["settings", "--fps", "60"]), hd60);
    assert_eq!(
        client.snapshot().expect("unchanged snapshot").revision,
        revision
    );
    assert_eq!(fs::read(&path).expect("read unchanged file"), saved);

    let invalid_export = server.run(&["export", "invalid.mp4", "--wait", "--width", "319"]);
    assert!(
        !invalid_export.status.success(),
        "invalid export override accepted"
    );
    assert!(!root.join("invalid.mp4").exists());
    let export = server.call(&[
        "export",
        "override.mp4",
        "--wait",
        "--width",
        "320",
        "--height",
        "240",
        "--fps",
        "25",
    ]);
    assert_eq!(export["state"], "succeeded");
    assert_eq!(
        export["settings"],
        json!({"width": 320, "height": 240, "fps": 25})
    );
    assert_video(root, "override.mp4", 320, 240, "25/1", "5");
    assert_eq!(server.call(&["settings"]), hd60);
    assert_eq!(
        client.snapshot().expect("settings snapshot").revision,
        revision
    );
    assert_eq!(fs::read(&path).expect("read project after override"), saved);

    let preview = server.call(&["preview", "--wait"]);
    assert_eq!(preview["state"], "succeeded");
    assert_eq!(
        preview["settings"],
        json!({"width": 640, "height": 360, "fps": 60})
    );
    assert_video(
        root,
        preview["output"].as_str().expect("rendered preview path"),
        640,
        360,
        "60/1",
        "12",
    );

    assert_eq!(server.call(&["undo"])["settings"], defaults);
    let current = client.snapshot().expect("snapshot after undo").revision;
    let updated = client
        .edit(
            TimelineEdit::SetSettings {
                settings: SettingsPatch {
                    fps: Some(60),
                    ..SettingsPatch::default()
                },
            },
            Some(&current),
        )
        .expect("set frame rate through RPC");
    assert_eq!(
        serde_json::to_value(updated.project.settings).expect("serialize RPC settings"),
        json!({"width": 1280, "height": 720, "fps": 60})
    );
    drop(server);
    let server = Server::start(root);
    let reopened = server.call(&["open", "cut.json"]);
    assert_eq!(reopened["version"], 7);
    assert_eq!(
        reopened["settings"],
        json!({"width": 1280, "height": 720, "fps": 60})
    );
    assert_eq!(reopened["titles"], migrated["titles"]);
}

fn assert_video(root: &Path, path: &str, width: u32, height: u32, fps: &str, frames: &str) {
    let output = Command::new("ffprobe")
        .current_dir(root)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,avg_frame_rate,nb_frames",
            "-of",
            "json",
            path,
        ])
        .output()
        .expect("run FFprobe");
    let probe: Value = serde_json::from_slice(&success(output, "probe output video"))
        .expect("decode FFprobe JSON");
    assert_eq!(
        probe["streams"],
        json!([{"width": width, "height": height, "avg_frame_rate": fps, "nb_frames": frames}])
    );
}

fn generate_media(root: &Path) {
    ffmpeg(
        root,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=red:s=96x64:r=24:d=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=1",
            "-c:v",
            "mpeg4",
            "-c:a",
            "pcm_s16le",
            "out.mov",
        ],
    );
    ffmpeg(
        root,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=blue:s=64x96:r=50:d=1.2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=660:sample_rate=44100:duration=1.2",
            "-c:v",
            "ffv1",
            "-c:a",
            "pcm_s16le",
            "in.mkv",
        ],
    );
}

fn tone_level(samples: &[f32], start_ms: usize, frequency_hz: f64) -> f64 {
    let start = start_ms * 48;
    let window = &samples[start..start + 4_800];
    let (mut sine, mut cosine) = (0.0, 0.0);
    for (sample, index) in window.iter().zip(0_u32..) {
        let phase = std::f64::consts::TAU * frequency_hz * f64::from(index) / 48_000.0;
        sine += f64::from(*sample) * phase.sin();
        cosine += f64::from(*sample) * phase.cos();
    }
    2.0 * sine.hypot(cosine) / 4_800.0
}

#[test]
fn mixed_inputs_render_exact_1080p60_transitions_titles_and_audio() {
    let fixture = TempDir::with_prefix_in("ave-settings-", "/tmp").expect("create render fixture");
    let root = fixture.path();
    generate_media(root);
    let server = Server::start(root);
    server.call(&["create", "cut.json"]);
    server.call(&[
        "settings", "--width", "1920", "--height", "1080", "--fps", "60",
    ]);
    server.call(&["place-clip", "out.mov", "1", "0"]);
    server.call(&["trim", "1", "0", "600"]);
    server.call(&["place-clip", "in.mkv", "1", "600"]);
    server.call(&["trim", "2", "500", "1100"]);
    server.call(&["transition", "dissolve", "1", "2", "300"]);
    server.call(&[
        "title",
        "add",
        "--text",
        "One frame",
        "--start-ms",
        "616",
        "--duration-ms",
        "16",
        "--y-percent",
        "12",
        "--background",
        "#00FF00",
    ]);
    let export = server.call(&["export", "render.mp4", "--wait"]);
    assert_eq!(export["state"], "succeeded");
    assert_eq!(
        export["settings"],
        json!({"width": 1920, "height": 1080, "fps": 60})
    );
    assert_video(root, "render.mp4", 1920, 1080, "60/1", "72");

    let raw = ffmpeg(
        root,
        &[
            "-i",
            "render.mp4",
            "-map",
            "0:v:0",
            "-vf",
            "crop=2:2,scale=1:1,format=rgb24",
            "-threads",
            "1",
            "-f",
            "rawvideo",
            "-",
        ],
    );
    let (frames, trailing) = raw.as_chunks::<3>();
    assert!(trailing.is_empty());
    assert_eq!(frames.len(), 72);
    // Both cut boundaries are on odd 60 fps frame numbers. The card covers frame 37 only.
    for (index, expected, tolerance) in [
        (26, [255_u8, 0, 0], 20),
        (27, [255, 0, 0], 20),
        (28, [241, 0, 14], 12),
        (36, [128, 0, 128], 20),
        (37, [0, 255, 0], 20),
        (38, [99, 0, 156], 20),
        (44, [14, 0, 241], 12),
        (45, [0, 0, 255], 14),
    ] {
        let actual = frames[index];
        assert!(
            actual
                .iter()
                .zip(expected)
                .all(|(actual, expected)| actual.abs_diff(expected) <= tolerance),
            "frame {index} was {actual:?}, expected {expected:?} ± {tolerance}"
        );
    }

    let raw = ffmpeg(
        root,
        &[
            "-i",
            "render.mp4",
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
    let samples: Vec<_> = samples.iter().copied().map(f32::from_le_bytes).collect();
    assert!(
        (57_600..57_600 + 1_024).contains(&samples.len()),
        "expected 1200 ms of audio with at most one AAC frame of padding, got {} samples",
        samples.len()
    );
    let full_out = tone_level(&samples, 300, 440.0);
    let full_in = tone_level(&samples, 800, 660.0);
    assert!(full_out > 0.05 && full_in > 0.05);
    for (start_ms, frequency, base, expected) in [
        (350, 440.0, full_out, 1.0),
        (350, 660.0, full_in, 0.0),
        (450, 440.0, full_out, 5.0 / 6.0),
        (450, 660.0, full_in, 1.0 / 6.0),
        (550, 440.0, full_out, 0.5),
        (550, 660.0, full_in, 0.5),
        (650, 440.0, full_out, 1.0 / 6.0),
        (650, 660.0, full_in, 5.0 / 6.0),
        (750, 440.0, full_out, 0.0),
        (750, 660.0, full_in, 1.0),
    ] {
        let gain = tone_level(&samples, start_ms, frequency) / base;
        assert!(
            f64::abs(gain - expected) < 0.08,
            "{frequency} Hz at {start_ms} ms had gain {gain:.3}, expected {expected:.3}"
        );
    }
}
