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
    assert_eq!(migrated["version"], 7);
    assert_eq!(
        migrated["tracks"],
        json!([{"id": 1, "kind": "video", "layout": "ripple", "muted": false}])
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
        json!({"id": 2, "kind": "video", "layout": "positioned", "muted": false})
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

    // A muted track is silent without changing the other track's volume or video.
    server.call(&["set-track-mute", "3", "true"]);
    server.call(&["export", "muted-track.mp4", "--wait"]);
    let muted = decode_audio(root, "muted-track.mp4");
    assert!((tone_level(&muted, 900, 440.0) - base_only).abs() < 0.02);
    assert!(tone_level(&muted, 900, 660.0) < 0.01);
    server.call(&["set-track-mute", "3", "false"]);
    server.call(&["set-clip-audio", "1", "--gain-percent", "0"]);
    server.call(&["export", "zero-gain.mp4", "--wait"]);
    let zero = decode_audio(root, "zero-gain.mp4");
    assert!(tone_level(&zero, 900, 440.0) < 0.01);
    assert!((tone_level(&zero, 900, 660.0) - audio_only).abs() < 0.02);
}

#[test]
fn edge_trim_previews_and_commits_match_and_keep_other_clips_fixed() {
    use ave::model::{ClipEdge, TrackLayout};
    let fixture = TempDir::with_prefix_in("ave-edge-", "/tmp").unwrap();
    let root = fixture.path();
    fs::write(
        root.join("edit.json"),
        json!({"version": 2, "next_clip_id": 3, "clips": [
            {"id": 1, "path": root.join("first.mov"), "start_ms": 0, "duration_ms": 400,
             "source_in_ms": 100, "source_out_ms": 500, "media_duration_ms": 900},
            {"id": 2, "path": root.join("second.mov"), "start_ms": 400, "duration_ms": 200,
             "source_in_ms": 100, "source_out_ms": 300, "media_duration_ms": 700}
        ]})
        .to_string(),
    )
    .unwrap();
    let server = Server::start(root);
    let client = server.client();
    server.call(&["open", "edit.json"]);
    let original = client.snapshot().unwrap();
    let unchanged = client
        .edit(
            TimelineEdit::TrimEdge {
                clip_id: 1,
                edge: ClipEdge::End,
                time_ms: 400,
            },
            Some(&original.revision),
        )
        .unwrap();
    assert_eq!(unchanged.revision, original.revision);
    let preview = original
        .project
        .preview_trim_edge(1, ClipEdge::Start, 111)
        .unwrap();
    assert_eq!(preview.clips[0].start_ms, 100);
    assert_eq!(preview.clips[0].source_in_ms, 200);
    assert_eq!(preview.clips[0].source_out_ms, 500);
    assert_eq!(preview.tracks[0].layout, TrackLayout::Positioned);
    assert_eq!(preview.clips[1], original.project.clips[1]);
    let edited = client
        .edit(
            TimelineEdit::TrimEdge {
                clip_id: 1,
                edge: ClipEdge::Start,
                time_ms: 111,
            },
            Some(&original.revision),
        )
        .unwrap();
    assert_eq!(edited.project, preview);
    assert!(matches!(
        client.edit(
            TimelineEdit::TrimEdge {
                clip_id: 1,
                edge: ClipEdge::End,
                time_ms: 200
            },
            Some(&original.revision)
        ),
        Err(ClientError::Server { code: -32005, .. })
    ));
    let undo = client
        .edit(TimelineEdit::Undo, Some(&edited.revision))
        .unwrap();
    assert_eq!(undo.project, original.project);
    let shrunk = server.call(&["trim-edge", "1", "end", "250"]);
    assert_eq!(shrunk["clips"][0]["duration_ms"], 267);
    let extended = server.call(&["trim-edge", "1", "end", "99999"]);
    assert_eq!(extended["clips"][0]["duration_ms"], 400);
    // First clip leaves no gap for the second clip's left extension.
    let blocked = server.call(&["trim-edge", "2", "start", "100"]);
    assert_eq!(blocked, extended);
    let extended = server.call(&["trim-edge", "2", "end", "99999"]);
    assert_eq!(extended["clips"][1]["source_out_ms"], 700);
    assert_eq!(extended["clips"][1]["duration_ms"], 600);
    let shortened = server.call(&["trim-edge", "2", "start", "500"]);
    assert_eq!(shortened["clips"][1]["start_ms"], 500);
    let restored = server.call(&["trim-edge", "2", "start", "0"]);
    assert_eq!(restored["clips"][1]["start_ms"], 400);
    assert_eq!(restored["clips"][1]["source_in_ms"], 100);
    server.call(&["trim-edge", "1", "end", "400"]);
    let transition = server.call(&["transition", "dissolve", "1", "2", "100"]);
    let before = client.snapshot().unwrap();
    assert!(
        before
            .project
            .preview_trim_edge(1, ClipEdge::End, 200)
            .is_err()
    );
    assert!(
        !server
            .run(&["trim-edge", "1", "end", "200"])
            .status
            .success()
    );
    assert_eq!(client.snapshot().unwrap().revision, before.revision);
    assert_eq!(server.call(&["timeline"]), transition);
}

#[test]
fn remove_clip_closes_only_ripple_gaps_and_restores_bound_transitions_on_undo() {
    let fixture = TempDir::with_prefix_in("ave-remove-", "/tmp").unwrap();
    let root = fixture.path();
    let path = root.join("first.mov");
    fs::write(&path, b"source stays unchanged").unwrap();
    fs::write(root.join("edit.json"), json!({"version": 2,"next_clip_id":4, "clips":[
        {"id":1,"path":path,"start_ms":0,"duration_ms":400,"source_in_ms":100,"source_out_ms":500,"media_duration_ms":900},
        {"id":2,"path":root.join("second.mov"),"start_ms":400,"duration_ms":400,"source_in_ms":100,"source_out_ms":500,"media_duration_ms":900},
        {"id":3,"path":root.join("third.mov"),"start_ms":800,"duration_ms":400,"source_in_ms":100,"source_out_ms":500,"media_duration_ms":900}
    ]}).to_string()).unwrap();
    let server = Server::start(root);
    let client = server.client();
    server.call(&["open", "edit.json"]);
    server.call(&["transition", "dissolve", "1", "2", "100"]);
    server.call(&["transition", "fade-out", "2", "100"]);
    let before = server.call(&["transition", "fade-in", "3", "100"]);
    let revision = client.snapshot().unwrap().revision;
    let removed = client
        .edit(TimelineEdit::RemoveClip { clip_id: 2 }, Some(&revision))
        .unwrap();
    assert_eq!(removed.project.clips[1].id, 3);
    assert_eq!(removed.project.clips[1].start_ms, 400);
    assert_eq!(removed.project.transitions.len(), 1);
    assert_eq!(removed.project.transitions[0].start_ms, 400);
    assert!(matches!(
        client.edit(TimelineEdit::RemoveClip { clip_id: 1 }, Some(&revision)),
        Err(ClientError::Server { code: -32005, .. })
    ));
    assert_eq!(server.call(&["undo"]), before);
    server.call(&["move-clip", "3", "1", "1000"]);
    let removed = server.call(&["remove-clip", "1"]);
    assert_eq!(removed["clips"][0]["start_ms"], 400);
    assert_eq!(removed["clips"][1]["start_ms"], 1000);
    assert_eq!(fs::read(&path).unwrap(), b"source stays unchanged");
    assert_eq!(removed["next_clip_id"], 4);
}

#[test]
fn split_clip_partitions_source_ranges_and_preserves_transition_bindings() {
    let fixture = TempDir::with_prefix_in("ave-split-", "/tmp").unwrap();
    let root = fixture.path();
    fs::write(root.join("edit.json"), json!({"version":2,"next_clip_id":4,"clips":[
        {"id":1,"path":root.join("first.mov"),"start_ms":0,"duration_ms":400,"source_in_ms":100,"source_out_ms":500,"media_duration_ms":900},
        {"id":2,"path":root.join("second.mov"),"start_ms":400,"duration_ms":400,"source_in_ms":100,"source_out_ms":500,"media_duration_ms":900},
        {"id":3,"path":root.join("third.mov"),"start_ms":800,"duration_ms":400,"source_in_ms":100,"source_out_ms":500,"media_duration_ms":900}
    ]}).to_string()).unwrap();
    let server = Server::start(root);
    let client = server.client();
    server.call(&["open", "edit.json"]);
    server.call(&["transition", "dissolve", "1", "2", "100"]);
    let original = server.call(&["transition", "dissolve", "2", "3", "100"]);
    let before = client.snapshot().unwrap();
    for invalid in ["400", "800", "410"] {
        assert!(!server.run(&["split-clip", "2", invalid]).status.success());
    }
    assert_eq!(client.snapshot().unwrap().revision, before.revision);
    let split = client
        .edit(
            TimelineEdit::SplitClip {
                clip_id: 2,
                time_ms: 600,
            },
            Some(&before.revision),
        )
        .unwrap();
    let left = &split.project.clips[1];
    let right = &split.project.clips[2];
    assert_eq!(
        (
            left.id,
            left.start_ms,
            left.duration_ms,
            left.source_in_ms,
            left.source_out_ms
        ),
        (2, 400, 200, 100, 300)
    );
    assert_eq!(
        (
            right.id,
            right.start_ms,
            right.duration_ms,
            right.source_in_ms,
            right.source_out_ms
        ),
        (4, 600, 200, 300, 500)
    );
    assert_eq!(left.path, right.path);
    assert_eq!(split.project.clips[3], before.project.clips[2]);
    assert_eq!(split.project.tracks, before.project.tracks);
    assert_eq!(split.project.transitions[0], before.project.transitions[0]);
    assert_eq!(
        split.project.transitions[1].id,
        before.project.transitions[1].id
    );
    assert_eq!(
        split.project.transitions[1].start_ms,
        before.project.transitions[1].start_ms
    );
    assert_eq!(
        split.project.transitions[1].kind,
        ave::transition::TransitionKind::CrossDissolve {
            from_clip_id: 4,
            to_clip_id: 3
        }
    );
    assert!(matches!(
        client.edit(
            TimelineEdit::SplitClip {
                clip_id: 2,
                time_ms: 500
            },
            Some(&before.revision)
        ),
        Err(ClientError::Server { code: -32005, .. })
    ));
    let undone = server.call(&["undo"]);
    assert_eq!(undone["clips"], original["clips"]);
    assert_eq!(undone["transitions"], original["transitions"]);
    assert_eq!(undone["next_clip_id"], 5);
    let moved = server.call(&["move-clip", "1", "1", "0"]); // unchanged placement does not change ripple layout
    assert_eq!(moved["tracks"][0]["layout"], "ripple");
    server.call(&["transition", "remove", "1"]);
    server.call(&["transition", "remove", "2"]);
    server.call(&["move-clip", "3", "1", "1000"]);
    let split = server.call(&["split-clip", "3", "1201"]);
    assert_eq!(split["tracks"][0]["layout"], "positioned");
    assert_eq!(split["clips"][3]["id"], 5);
    assert_eq!(split["clips"][3]["start_ms"], 1201);
}

#[test]
fn only_empty_nonprimary_tracks_can_be_removed_and_undone() {
    let fixture = TempDir::with_prefix_in("ave-track-remove-", "/tmp").unwrap();
    let root = fixture.path();
    fs::write(root.join("edit.json"), json!({"version":1,"clips":[{"id":1,"path":root.join("media.mov"),"start_ms":0,"duration_ms":400}]}).to_string()).unwrap();
    let server = Server::start(root);
    let client = server.client();
    server.call(&["open", "edit.json"]);
    server.call(&["add-track", "audio"]);
    let original = client.snapshot().unwrap();
    assert!(!server.run(&["remove-track", "1"]).status.success());
    server.call(&["move-clip", "1", "2", "100"]);
    assert!(!server.run(&["remove-track", "2"]).status.success());
    assert!(matches!(
        client.edit(
            TimelineEdit::RemoveTrack { track_id: 2 },
            Some(&original.revision)
        ),
        Err(ClientError::Server { code: -32005, .. })
    ));
    let moved = server.call(&["move-clip", "1", "1", "500"]);
    let removed = server.call(&["remove-track", "2"]);
    assert_eq!(removed["tracks"].as_array().unwrap().len(), 1);
    assert_eq!(removed["clips"], moved["clips"]);
    assert_eq!(server.call(&["undo"]), moved);
    assert_eq!(server.call(&["redo"]), removed);
    assert_eq!(server.call(&["add-track", "video"])["tracks"][1]["id"], 3);
}

#[test]
fn move_preview_matches_commit_and_rejects_overlap_without_edit() {
    let fixture = TempDir::with_prefix_in("ave-move-preview-", "/tmp").unwrap();
    let root = fixture.path();
    fs::write(
        root.join("edit.json"),
        json!({"version":1,"clips":[
            {"id":1,"path":root.join("first.mov"),"start_ms":0,"duration_ms":400},
            {"id":2,"path":root.join("second.mov"),"start_ms":400,"duration_ms":400}
        ]})
        .to_string(),
    )
    .unwrap();
    let server = Server::start(root);
    let client = server.client();
    server.call(&["open", "edit.json"]);
    let before = client.snapshot().unwrap();
    assert!(before.project.preview_move_clip(2, 1, 200).is_err());
    assert_eq!(client.snapshot().unwrap().revision, before.revision);
    let preview = before.project.preview_move_clip(2, 1, 601).unwrap();
    let moved = client
        .edit(
            TimelineEdit::MoveClip {
                clip_id: 2,
                track_id: 1,
                start_ms: 601,
            },
            Some(&before.revision),
        )
        .unwrap();
    assert_eq!(preview, moved.project);
    assert_eq!(moved.project.clips[0], before.project.clips[0]);
    assert_eq!(
        moved.project.clips[1].source_out_ms,
        before.project.clips[1].source_out_ms
    );
    assert_eq!(
        client
            .edit(TimelineEdit::Undo, Some(&moved.revision))
            .unwrap()
            .project,
        before.project
    );
}
