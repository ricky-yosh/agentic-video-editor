//! Executable checks for transition persistence, editing, and rendered boundaries.

use std::fs;
use std::os::unix::fs::PermissionsExt;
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
        Self::start_with_path(root, None)
    }

    fn start_with_path(root: &Path, extra_path: Option<&Path>) -> Self {
        let socket = root.join("ave.sock");
        let mut command = Command::new(env!("CARGO_BIN_EXE_ave"));
        command
            .env("AVE_SOCKET", &socket)
            .current_dir(root)
            .arg("serve");
        if let Some(extra_path) = extra_path {
            let path = std::env::var_os("PATH").expect("PATH");
            let path = std::env::join_paths(
                std::iter::once(extra_path.to_owned()).chain(std::env::split_paths(&path)),
            )
            .unwrap();
            command.env("PATH", path);
        }
        let child = command.spawn().expect("start AVE server");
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
fn transitions_migrate_projects_and_reject_invalid_edits_without_writing() {
    let fixture = TempDir::with_prefix_in("ave-trans-", "/tmp").expect("create transition fixture");
    let root = fixture.path();
    let path = root.join("cut.json");
    let mut legacy = json!({
        "version": 4, "next_clip_id": 4, "next_track_id": 2, "next_title_id": 8,
        "tracks": [{"id": 1, "kind": "video", "layout": "ripple"}],
        "clips": [
            {"id": 1, "track_id": 1, "path": root.join("out.mov"), "start_ms": 0,
             "duration_ms": 1000, "source_in_ms": 0, "source_out_ms": 1000, "media_duration_ms": 1600},
            {"id": 2, "track_id": 1, "path": root.join("in.mkv"), "start_ms": 1000,
             "duration_ms": 1000, "source_in_ms": 500, "source_out_ms": 1500, "media_duration_ms": 1600},
            {"id": 3, "track_id": 1, "path": root.join("tail.mov"), "start_ms": 2000,
             "duration_ms": 600, "source_in_ms": 0, "source_out_ms": 600, "media_duration_ms": 600}
        ],
        "titles": [{"id": 7, "text": "Existing title", "start_ms": 100, "duration_ms": 600,
            "x_percent": 50, "y_percent": 50, "alignment": "center", "size_px": 56,
            "weight": "regular", "color": {"r": 255, "g": 255, "b": 255}, "background": "transparent"}]
    });
    let original = legacy.to_string();
    fs::write(&path, &original).expect("write v4 fixture");

    let server = Server::start(root);
    let client = server.client();
    let migrated = server.call(&["open", "cut.json"]);
    assert_eq!(migrated["version"], 7);
    for track in legacy["tracks"].as_array_mut().unwrap() {
        track["muted"] = json!(false);
    }
    for clip in legacy["clips"].as_array_mut().unwrap() {
        clip["muted"] = json!(false);
        clip["gain_percent"] = json!(100);
    }

    assert_eq!(migrated["transitions"], json!([]));
    for field in [
        "tracks",
        "clips",
        "titles",
        "next_clip_id",
        "next_track_id",
        "next_title_id",
    ] {
        assert_eq!(migrated[field], legacy[field], "migration changed {field}");
    }
    assert_eq!(fs::read_to_string(&path).expect("read project"), original);
    let prior = client.snapshot().expect("migrated snapshot").revision;

    let added = server.call(&["transition", "dissolve", "1", "2", "800"]);
    assert_eq!(
        added["transitions"],
        json!([{"id": 1, "kind": "cross_dissolve", "from_clip_id": 1, "to_clip_id": 2,
            "start_ms": 600, "duration_ms": 800}])
    );
    assert_eq!(added["clips"], legacy["clips"]);
    let revision = client.snapshot().expect("added snapshot").revision;
    let saved = fs::read(&path).expect("read saved transition");

    assert!(matches!(
        client.edit(
            TimelineEdit::ResizeTransition {
                transition_id: 1,
                duration_ms: 600
            },
            Some(&prior)
        ),
        Err(ClientError::Server { code: -32005, .. })
    ));
    for args in [
        ["transition", "resize", "1", "0"].as_slice(),
        ["transition", "resize", "1", "1100"].as_slice(),
        ["transition", "dissolve", "1", "3", "300"].as_slice(),
        ["transition", "fade-in", "2", "150"].as_slice(),
        ["transition", "fade-out", "3", "601"].as_slice(),
        ["trim", "1", "0", "1400"].as_slice(),
        ["reorder", "3", "1"].as_slice(),
    ] {
        let output = server.run(args);
        assert!(!output.status.success(), "invalid edit succeeded: {args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("-32004"),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(server.call(&["transition", "resize", "1", "800"]), added);
    assert_eq!(
        client.snapshot().expect("unedited snapshot").revision,
        revision
    );
    assert_eq!(fs::read(&path).expect("read unchanged project"), saved);

    let resized = client
        .edit(
            TimelineEdit::ResizeTransition {
                transition_id: 1,
                duration_ms: 601,
            },
            Some(&revision),
        )
        .expect("resize through typed RPC");
    let edited = server.call(&["timeline"]);
    assert_eq!(edited["transitions"][0]["start_ms"], 700);
    assert_eq!(edited["transitions"][0]["duration_ms"], 601);
    assert_eq!(
        edited,
        serde_json::to_value(resized.project).expect("serialize RPC result")
    );
    assert_eq!(server.call(&["undo"]), added);

    let faded = server.call(&["transition", "fade-in", "1", "600"]);
    assert_eq!(faded["transitions"][1]["id"], 2);
    assert_eq!(faded["transitions"][1]["start_ms"], 0);
    let undo_fade = server.call(&["undo"]);
    assert_eq!(undo_fade["transitions"], added["transitions"]);
    drop(server);

    let server = Server::start(root);
    assert_eq!(server.call(&["open", "cut.json"]), undo_fade);
    let removed = server.call(&["transition", "remove", "1"]);
    assert_eq!(removed["transitions"], json!([]));
    assert_eq!(server.call(&["undo"]), undo_fade);
    let new = server.call(&["transition", "fade-out", "3", "400"]);
    assert_eq!(new["transitions"][1]["id"], 3);
    assert_eq!(new["transitions"][1]["start_ms"], 2200);
}

fn generate_media(root: &Path) {
    ffmpeg(
        root,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=red:s=96x64:r=24:d=1.625,drawbox=w=iw:h=ih:color=yellow:t=fill:enable='gte(t,1.1)'",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=1.625",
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
            "color=blue:s=64x96:r=30:d=1.6,drawbox=w=iw:h=ih:color=lime:t=fill:enable='lt(t,0.4)'",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=660:sample_rate=48000:duration=1.6",
            "-c:v",
            "ffv1",
            "-c:a",
            "pcm_s16le",
            "in.mkv",
        ],
    );
    ffmpeg(
        root,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=lime:s=96x64:r=30:d=2",
            "-c:v",
            "ffv1",
            "under.mkv",
        ],
    );
}

fn decode_frames(root: &Path) -> Vec<[u8; 3]> {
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
    let (frames, trailing) = raw.as_chunks();
    assert!(trailing.is_empty());
    frames.to_vec()
}

fn decode_audio(root: &Path) -> Vec<f32> {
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
    let (samples, trailing) = raw.as_chunks();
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
    2.0 * sine.hypot(cosine) / 4_800.0
}

fn assert_pixel(frames: &[[u8; 3]], index: usize, expected: [u8; 3], tolerance: u8) {
    let actual = frames[index];
    assert!(
        actual
            .iter()
            .zip(expected)
            .all(|(channel, expected)| channel.abs_diff(expected) <= tolerance),
        "frame {index} was {actual:?}, expected {expected:?} ± {tolerance}"
    );
}

#[test]
fn transitions_render_source_handles_and_fade_at_frame_and_sample_boundaries() {
    let fixture = TempDir::with_prefix_in("ave-trans-", "/tmp").expect("create render fixture");
    let root = fixture.path();
    generate_media(root);

    let server = Server::start(root);
    server.call(&["create", "cut.json"]);
    server.call(&["add-track", "video"]);
    server.call(&["place-clip", "under.mkv", "1", "0"]);
    server.call(&["place-clip", "out.mov", "2", "0"]);
    server.call(&["trim", "2", "0", "1000"]);
    server.call(&["place-clip", "in.mkv", "2", "1000"]);
    let edits = server.call(&["trim", "3", "500", "1500"]);
    server.call(&["transition", "fade-in", "2", "300"]);
    server.call(&["transition", "dissolve", "2", "3", "800"]);
    let fades = server.call(&["transition", "fade-out", "3", "300"]);
    assert_eq!(
        fades["clips"], edits["clips"],
        "transitions do not move clips"
    );
    server.call(&[
        "title",
        "add",
        "--text",
        "Top layer",
        "--start-ms",
        "650",
        "--duration-ms",
        "50",
        "--y-percent",
        "12",
        "--background",
        "#00FF00",
    ]);

    let export = server.call(&["export", "render.mp4", "--wait"]);
    assert_eq!(export["state"], "succeeded");
    let samples = decode_audio(root);
    let full_out = tone_level(&samples, 400, 440.0);
    let full_in = tone_level(&samples, 1450, 660.0);
    assert!(full_out > 0.05 && full_in > 0.05);
    let check_gain = |start_ms, frequency_hz, base, expected| {
        let gain = tone_level(&samples, start_ms, frequency_hz) / base;
        assert!(
            f64::abs(gain - expected) < 0.10,
            "{frequency_hz} Hz at {start_ms} ms had gain {gain:.3}, expected {expected:.3}"
        );
    };
    check_gain(0, 440.0, full_out, 1.0 / 6.0);
    check_gain(500, 440.0, full_out, 1.0);
    check_gain(500, 660.0, full_in, 0.0);
    check_gain(750, 440.0, full_out, 0.75);
    check_gain(750, 660.0, full_in, 0.25);
    check_gain(950, 440.0, full_out, 0.50);
    check_gain(950, 660.0, full_in, 0.50);
    check_gain(1400, 440.0, full_out, 0.0);
    check_gain(1400, 660.0, full_in, 1.0);
    check_gain(1900, 660.0, full_in, 1.0 / 6.0);

    let frames = decode_frames(root);
    assert_eq!(
        frames.len(),
        60,
        "transitions must keep the original two seconds"
    );
    assert_pixel(&frames, 0, [0, 0, 0], 10);
    assert_pixel(&frames, 4, [113, 0, 0], 33);
    assert_pixel(&frames, 9, [255, 0, 0], 18);
    assert_pixel(&frames, 18, [255, 0, 0], 18);
    assert_pixel(&frames, 20, [0, 255, 0], 18);
    assert_pixel(&frames, 24, [191, 64, 0], 30);
    assert_pixel(&frames, 30, [128, 0, 128], 28);
    assert_pixel(&frames, 36, [64, 64, 191], 30);
    assert_pixel(&frames, 42, [0, 0, 255], 18);
    assert_pixel(&frames, 51, [0, 0, 255], 18);
    assert_pixel(&frames, 55, [0, 0, 142], 34);
    assert_pixel(&frames, 59, [0, 0, 28], 22);

    let preview = server.call(&["preview", "--wait"]);
    assert_eq!(preview["state"], "succeeded");
    let id = preview["id"].as_u64().expect("preview job id").to_string();
    server.call(&["transition", "resize", "2", "600"]);
    let stale = server.call(&["job-status", &id]);
    assert_eq!(stale["state"], "stale");
    assert!(stale["output"].is_null());
}

#[test]
fn audio_edits_migrate_v6_and_support_revision_history() {
    let fixture = TempDir::with_prefix_in("ave-audio-", "/tmp").unwrap();
    let root = fixture.path();
    let path = root.join("audio.json");
    let original = json!({
        "version": 6, "settings":{"width":640,"height":360,"fps":30},
        "next_clip_id": 2, "next_track_id": 2, "next_title_id":1, "next_transition_id":1,
        "tracks": [{"id":1, "kind":"video", "layout":"ripple"}],
        "clips": [{"id":1, "track_id":1, "path":root.join("offline.wav"), "start_ms":0,
            "duration_ms":1000,"source_in_ms":0,"source_out_ms":1000,"media_duration_ms":1000}],
        "titles":[], "transitions":[]
    })
    .to_string();
    fs::write(&path, &original).unwrap();
    let server = Server::start(root);
    let client = server.client();
    let migrated = server.call(&["open", "audio.json"]);
    assert_eq!(migrated["version"], 7);
    assert_eq!(migrated["clips"][0]["gain_percent"], 100);
    assert_eq!(migrated["clips"][0]["muted"], false);
    assert_eq!(migrated["tracks"][0]["muted"], false);
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    let initial = client.snapshot().unwrap();
    let gained = client
        .edit(
            TimelineEdit::SetClipAudio {
                clip_id: 1,
                gain_percent: Some(180),
                muted: Some(true),
            },
            Some(&initial.revision),
        )
        .unwrap();
    assert_ne!(initial.revision, gained.revision);
    assert_eq!(gained.project.clips[0].gain_percent, 180);
    assert!(gained.project.clips[0].muted);
    assert!(matches!(
        client.edit(
            TimelineEdit::SetTrackMute {
                track_id: 1,
                muted: true
            },
            Some(&initial.revision)
        ),
        Err(ClientError::Server { code: -32005, .. })
    ));
    for invalid in [201, u16::MAX] {
        assert!(matches!(
            client.edit(
                TimelineEdit::SetClipAudio {
                    clip_id: 1,
                    gain_percent: Some(invalid),
                    muted: Some(false)
                },
                Some(&gained.revision)
            ),
            Err(ClientError::Server { code: -32004, .. })
        ));
    }
    let no_op = client
        .edit(
            TimelineEdit::SetClipAudio {
                clip_id: 1,
                gain_percent: None,
                muted: Some(true),
            },
            Some(&gained.revision),
        )
        .unwrap();
    assert_eq!(no_op.revision, gained.revision);
    let muted = server.call(&["set-track-mute", "1", "true"]);
    assert_eq!(muted["tracks"][0]["muted"], true);
    assert_eq!(
        server.call(&["undo"]),
        serde_json::to_value(&gained.project).unwrap()
    );
    assert_eq!(server.call(&["undo"]), migrated);
    assert_eq!(
        server.call(&["redo"]),
        serde_json::to_value(&gained.project).unwrap()
    );
    assert_eq!(server.call(&["redo"]), muted);
    let unmuted = server.call(&["set-clip-audio", "1", "--muted", "false"]);
    assert_eq!(unmuted["clips"][0]["gain_percent"], 180);
    assert_eq!(unmuted["clips"][0]["muted"], false);
    let split = server.call(&["split-clip", "1", "500"]);
    assert_eq!(split["clips"][1]["gain_percent"], 180);
    assert_eq!(split["clips"][1]["muted"], false);
    server.call(&["close"]);
    assert_eq!(server.call(&["open", "audio.json"]), split);
}

#[test]
fn audio_gain_mute_and_transitions_are_applied_to_samples_without_changing_video() {
    let fixture = TempDir::with_prefix_in("ave-audio-render-", "/tmp").unwrap();
    let root = fixture.path();
    generate_media(root);
    let server = Server::start(root);
    server.call(&["create", "cut.json"]);
    server.call(&["settings", "--width", "320", "--height", "180"]);
    server.call(&["add-clip", "out.mov"]);
    server.call(&["trim", "1", "0", "1000"]);
    server.call(&["add-clip", "in.mkv"]);
    server.call(&["trim", "2", "500", "1500"]);
    let render = || {
        let output = root.join("render.mp4");
        if output.exists() {
            fs::remove_file(output).unwrap();
        }
        assert_eq!(
            server.call(&["export", "render.mp4", "--wait"])["state"],
            "succeeded"
        );
        decode_audio(root)
    };
    let baseline = render();
    let full_out = tone_level(&baseline, 400, 440.0);
    let full_in = tone_level(&baseline, 1450, 660.0);
    assert!(full_out > 0.05 && full_in > 0.05);
    server.call(&["set-clip-audio", "1", "--gain-percent", "50"]);
    server.call(&["set-clip-audio", "2", "--gain-percent", "200"]);
    let adjusted = render();
    let check = |samples: &[f32], start, hz, base, expected| {
        let ratio = tone_level(samples, start, hz) / base;
        assert!(
            f64::abs(ratio - expected) < 0.12,
            "at {start} ms, {hz} Hz gain {ratio:.3} != {expected}"
        );
    };
    check(&adjusted, 400, 440.0, full_out, 0.5);
    check(&adjusted, 1450, 660.0, full_in, 2.0);
    server.call(&["set-clip-audio", "1", "--muted", "true"]);
    let muted = render();
    check(&muted, 400, 440.0, full_out, 0.0);
    check(&muted, 1450, 660.0, full_in, 2.0);
    assert_pixel(&decode_frames(root), 12, [255, 0, 0], 18);
    server.call(&["set-clip-audio", "1", "--muted", "false"]);
    server.call(&["transition", "fade-in", "1", "300"]);
    server.call(&["transition", "dissolve", "1", "2", "800"]);
    let transitioned = render();
    check(&transitioned, 0, 440.0, full_out, 0.5 / 6.0);
    check(&transitioned, 950, 440.0, full_out, 0.25);
    check(&transitioned, 950, 660.0, full_in, 1.0);
    server.call(&["set-clip-audio", "2", "--muted", "true"]);
    let muted_transition = render();
    check(&muted_transition, 950, 440.0, full_out, 0.25);
    check(&muted_transition, 950, 660.0, full_in, 0.0);
    server.call(&["set-track-mute", "1", "true"]);
    let muted_track = render();
    assert!(muted_track.iter().all(|x| x.abs() < 0.001));
    assert_pixel(&decode_frames(root), 30, [128, 0, 128], 28);
}

#[test]
fn waveform_is_bounded_revision_checked_and_uses_the_selected_source_range() {
    let fixture = TempDir::with_prefix_in("ave-waveform-", "/tmp").unwrap();
    let root = fixture.path();
    ffmpeg(
        root,
        &[
            "-f",
            "lavfi",
            "-i",
            r"aevalsrc=if(lt(t\,0.5)\,0.05\,if(lt(t\,1)\,0.3\,if(lt(t\,1.5)\,0\,0.8)))*sin(2*PI*440*t):s=48000:d=2",
            "-c:a",
            "pcm_s16le",
            "envelope.wav",
        ],
    );
    ffmpeg(
        root,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=red:s=64x64:d=1",
            "-an",
            "-c:v",
            "ffv1",
            "video.mkv",
        ],
    );
    let server = Server::start(root);
    let client = server.client();
    server.call(&["create", "waveform.json"]);
    server.call(&["add-track", "audio"]);
    server.call(&["append-clip", "envelope.wav", "2"]);
    server.call(&["add-clip", "video.mkv"]);
    let before = client.snapshot().unwrap();
    let bytes = fs::read(root.join("waveform.json")).unwrap();

    let peaks = client
        .waveform(1, 8, Some(&before.revision))
        .unwrap()
        .unwrap();
    assert_eq!(peaks.len(), 8);
    assert!(
        peaks
            .iter()
            .all(|peak| peak.is_finite() && (0.0..=1.0).contains(peak))
    );
    assert!((0.02..0.06).contains(&peaks[0]), "{peaks:?}");
    assert!((0.18..0.25).contains(&peaks[2]), "{peaks:?}");
    assert!(peaks[4] < 0.003, "{peaks:?}");
    assert!((0.5..0.65).contains(&peaks[6]), "{peaks:?}");
    assert_eq!(client.waveform(2, 8, Some(&before.revision)).unwrap(), None);
    for invalid in [0, ave::rpc::WAVEFORM_MAX_BINS + 1] {
        assert!(matches!(
            client.waveform(1, invalid, None),
            Err(ClientError::Server { code: -32602, .. })
        ));
    }
    assert!(matches!(
        client.waveform(77, 8, None),
        Err(ClientError::Server { code: -32004, .. })
    ));
    assert_eq!(before.revision, client.snapshot().unwrap().revision);
    assert_eq!(bytes, fs::read(root.join("waveform.json")).unwrap());

    server.call(&["trim", "1", "500", "1500"]);
    assert!(matches!(
        client.waveform(1, 4, Some(&before.revision)),
        Err(ClientError::Server { code: -32005, .. })
    ));
    let trimmed = client.waveform(1, 4, None).unwrap().unwrap();
    assert_eq!(trimmed.len(), 4);
    assert!((0.18..0.25).contains(&trimmed[0]), "{trimmed:?}");
    assert!((0.18..0.25).contains(&trimmed[1]), "{trimmed:?}");
    assert!(trimmed[2] < 0.003 && trimmed[3] < 0.003, "{trimmed:?}");

    server.call(&[
        "set-clip-audio",
        "1",
        "--gain-percent",
        "0",
        "--muted",
        "true",
    ]);
    server.call(&["set-track-mute", "2", "true"]);
    assert_eq!(client.waveform(1, 4, None).unwrap().unwrap(), trimmed);
    server.call(&["trim", "1", "700", "701"]);
    assert_eq!(client.waveform(1, 512, None).unwrap().unwrap().len(), 512);
    fs::remove_file(root.join("envelope.wav")).unwrap();
    assert!(matches!(
        client.waveform(1, 4, None),
        Err(ClientError::Server { code: -32003, .. })
    ));
    let mut long = serde_json::to_value(client.snapshot().unwrap().project).unwrap();
    server.call(&["close"]);
    // Project clips are grouped by track order, so modify the audio clip by ID.
    let clips = long["clips"].as_array_mut().unwrap();
    let clip = clips.iter_mut().find(|clip| clip["id"] == 1).unwrap();
    clip["source_in_ms"] = json!(0);
    clip["source_out_ms"] = json!(600_001);
    clip["duration_ms"] = json!(600_001);
    clip["media_duration_ms"] = json!(600_001);
    fs::write(root.join("long.json"), long.to_string()).unwrap();
    server.call(&["open", "long.json"]);
    assert!(
        matches!(client.waveform(1, 8, None),Err(ClientError::Server{code:-32003,message}) if message.contains("10 minutes"))
    );
}

#[test]
fn single_track_gain_hard_clips_full_scale_output() {
    let fixture = TempDir::with_prefix_in("ave-clipping-", "/tmp").unwrap();
    let root = fixture.path();
    ffmpeg(
        root,
        &[
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.95*sin(2*PI*440*t)|0.95*sin(2*PI*440*t):s=48000:d=1",
            "-c:a",
            "pcm_f32le",
            "loud.wav",
        ],
    );
    let server = Server::start(root);
    server.call(&["create", "cut.json"]);
    server.call(&["settings", "--width", "320", "--height", "180"]);
    server.call(&["add-track", "audio"]);
    server.call(&["append-clip", "loud.wav", "2"]);
    server.call(&["set-clip-audio", "1", "--gain-percent", "200"]);
    let result = server.call(&["export", "render.mp4", "--wait"]);
    assert_eq!(result["state"], "succeeded");
    let raw = ffmpeg(
        root,
        &[
            "-i",
            "render.mp4",
            "-map",
            "0:a:0",
            "-ac",
            "2",
            "-c:a",
            "pcm_f32le",
            "-f",
            "f32le",
            "-",
        ],
    );
    let (bytes, remainder) = raw.as_chunks::<4>();
    assert!(remainder.is_empty());
    // AAC reconstruction may overshoot slightly; the source must not retain
    // its amplified (1.9) peaks. Third harmonic demonstrates hard clipping.
    let samples: Vec<_> = bytes
        .iter()
        .step_by(2)
        .copied()
        .map(f32::from_le_bytes)
        .collect();
    let peak = samples[4800..43200]
        .iter()
        .map(|sample| sample.abs())
        .fold(0.0, f32::max);
    assert!(peak < 1.2, "full-scale peak was {peak}");
    assert!(
        tone_level(&samples, 200, 1320.0) > 0.10,
        "expected clipping harmonics"
    );
}

#[test]
fn waveform_timeout_kills_a_stalled_encoder_and_keeps_server_available() {
    let fixture = TempDir::with_prefix_in("ave-waveform-timeout-", "/tmp").unwrap();
    let root = fixture.path();
    ffmpeg(root, &["-f", "lavfi", "-i", "sine=d=1", "tone.wav"]);
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let encoder = bin.join("ffmpeg");
    fs::write(&encoder, "#!/bin/sh\nexec sleep 30\n").unwrap();
    fs::set_permissions(&encoder, fs::Permissions::from_mode(0o700)).unwrap();
    let server = Server::start_with_path(root, Some(&bin));
    let client = server.client();
    server.call(&["create", "cut.json"]);
    server.call(&["add-track", "audio"]);
    server.call(&["append-clip", "tone.wav", "2"]);
    let before = client.snapshot().unwrap();
    let start = Instant::now();
    assert!(
        matches!(client.waveform(1, 32, Some(&before.revision)),Err(ClientError::Server{code:-32003,message}) if message.contains("timed out"))
    );
    assert!(start.elapsed() < ave::rpc::WAVEFORM_RESPONSE_TIMEOUT);
    assert_eq!(before.revision, client.snapshot().unwrap().revision);
}
