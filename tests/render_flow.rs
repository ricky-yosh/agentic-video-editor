//! CLI render job checks using generated video and audio fixtures.

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

struct Server {
    child: Child,
    socket: PathBuf,
}

impl Server {
    fn start(root: &Path, path: Option<&Path>) -> Self {
        let socket = root.join("ave.sock");
        let mut command = Command::new(env!("CARGO_BIN_EXE_ave"));
        command.args(["--socket"]).arg(&socket).arg("serve");
        command.current_dir(root);
        if let Some(path) = path {
            let current = env::var_os("PATH").expect("PATH for FFprobe");
            let path =
                env::join_paths(std::iter::once(path.to_owned()).chain(env::split_paths(&current)))
                    .expect("prepend the test encoder to PATH");
            command
                .env("PATH", path)
                .env("AVE_TEST_ENCODER_PID", root.join("encoder.pid"));
        }
        let mut server = Self {
            child: command.spawn().expect("start AVE server"),
            socket,
        };
        wait_until("server opens its local socket", || {
            assert!(
                server
                    .child
                    .try_wait()
                    .expect("check server process")
                    .is_none()
            );
            server.socket.exists()
        });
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
        serde_json::from_slice(&output.stdout).expect("AVE CLI returns JSON")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = Command::new("kill")
                .args(["-TERM", &self.child.id().to_string()])
                .status();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn wait_until(reason: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {reason}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn assert_success(output: &Output, operation: &str) {
    assert!(
        output.status.success(),
        "{operation}: {}\n{}",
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
        .expect("FFmpeg must be installed for render integration tests");
    assert_success(&output, &format!("ffmpeg {args:?}"));
    output.stdout
}

fn silent_fixture(root: &Path) {
    ffmpeg(
        root,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=96x64:r=24:d=1",
            "-an",
            "-c:v",
            "ffv1",
            "silent.mkv",
        ],
    );
}

fn audible_fixture(root: &Path) {
    ffmpeg(
        root,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=64x96:r=10:d=0.5",
            "-f",
            "lavfi",
            "-i",
            "color=c=lime:s=64x96:r=10:d=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=1",
            "-filter_complex",
            "[0:v][1:v]concat=n=2:v=1:a=0[v];[2:a]adelay=500:all=1[a]",
            "-map",
            "[v]",
            "-map",
            "[a]",
            "-c:v",
            "mpeg4",
            "-c:a",
            "pcm_s16le",
            "audible.mov",
        ],
    );
}

fn probe(root: &Path, path: &str) -> Value {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,width,height,start_time:format=duration",
            "-of",
            "json",
            "-i",
            path,
        ])
        .current_dir(root)
        .output()
        .expect("FFprobe must be installed for render integration tests");
    assert_success(&output, "probe rendered MP4");
    serde_json::from_slice(&output.stdout).expect("FFprobe emits JSON")
}

fn center_pixel(root: &Path, path: &str, seconds: &str) -> [u8; 3] {
    ffmpeg(
        root,
        &[
            "-ss",
            seconds,
            "-i",
            path,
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
    .expect("decode one RGB pixel from the center of the frame")
}

fn audio_peak(root: &Path, path: &str, seconds: &str) -> u16 {
    let output = ffmpeg(
        root,
        &[
            "-ss",
            seconds,
            "-i",
            path,
            "-t",
            "0.1",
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
    );
    output
        .as_chunks::<2>()
        .0
        .iter()
        .map(|sample| i16::from_le_bytes(*sample).unsigned_abs())
        .max()
        .expect("decode audio samples")
}

fn job_id(job: &Value) -> String {
    job["id"]
        .as_u64()
        .expect("job has a numeric ID")
        .to_string()
}

#[test]
fn render_black_frames_when_a_trim_ends_before_delayed_video() {
    let fixture =
        TempDir::with_prefix_in("ave-render-", "/tmp").expect("create offset render fixture");
    let root = fixture.path();
    ffmpeg(
        root,
        &[
            "-itsoffset",
            "1",
            "-f",
            "lavfi",
            "-i",
            "color=c=lime:s=64x96:r=10:d=0.5",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=1.5",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "mpeg4",
            "-c:a",
            "pcm_s16le",
            "delayed.mov",
        ],
    );
    let delayed = probe(root, "delayed.mov");
    let video = delayed["streams"]
        .as_array()
        .expect("fixture streams")
        .iter()
        .find(|stream| stream["codec_type"] == "video")
        .expect("video source with an offset");
    assert_eq!(
        video["start_time"], "1.000000",
        "fixture must start video after audio"
    );
    silent_fixture(root);

    let server = Server::start(root, None);
    server.call(&["create", "cut.ave.json"]);
    server.call(&["add-clip", "delayed.mov"]);
    server.call(&["trim", "1", "0", "500"]);
    server.call(&["add-clip", "silent.mkv"]);
    server.call(&["trim", "2", "0", "500"]);
    let export = server.call(&["export", "delayed-cut.mp4", "--wait"]);
    assert_eq!(export["state"], "succeeded");

    let pixel = center_pixel(root, "delayed-cut.mp4", "0.2");
    assert!(
        pixel.iter().all(|channel| *channel < 30),
        "trim before the video stream should show black: {pixel:?}"
    );
    let [r, g, b] = center_pixel(root, "delayed-cut.mp4", "0.7");
    assert!(
        b > 180 && r < 70 && g < 70,
        "the next clip should stay at 500ms: {:?}",
        [r, g, b]
    );
    assert!(
        audio_peak(root, "delayed-cut.mp4", "0.2") > 500,
        "the delayed video clip should retain its leading audio"
    );
}

#[test]
fn render_jobs_export_the_edited_timeline_and_invalidate_old_previews() {
    let fixture = TempDir::with_prefix_in("ave-render-", "/tmp").expect("create render fixture");
    let root = fixture.path();
    audible_fixture(root);
    silent_fixture(root);
    let source_paths = [root.join("audible.mov"), root.join("silent.mkv")];
    let originals = source_paths
        .each_ref()
        .map(|path| fs::read(path).expect("read source"));

    let server = Server::start(root, None);
    server.call(&["create", "cut.ave.json"]);
    server.call(&["add-clip", "audible.mov"]);
    server.call(&["add-clip", "silent.mkv"]);
    server.call(&["trim", "1", "500", "1100"]);
    server.call(&["trim", "2", "0", "500"]);
    server.call(&["reorder", "2", "0"]);

    let export = server.call(&["export", "cut.mp4", "--wait"]);
    assert_eq!(export["state"], "succeeded");
    assert_eq!(export["kind"], "export");
    assert_eq!(export["progress_percent"], 100);
    let export_path = root
        .join("cut.mp4")
        .canonicalize()
        .expect("published export path");
    assert_eq!(
        export["output"].as_str().map(Path::new),
        Some(export_path.as_path())
    );

    let media = probe(root, "cut.mp4");
    let streams = media["streams"].as_array().expect("rendered MP4 streams");
    assert_eq!(streams.len(), 2);
    assert!(
        streams
            .iter()
            .any(|stream| stream["codec_type"] == "video" && stream["codec_name"] == "h264")
    );
    assert!(
        streams
            .iter()
            .any(|stream| stream["codec_type"] == "audio" && stream["codec_name"] == "aac")
    );
    let duration: f64 = media["format"]["duration"]
        .as_str()
        .expect("duration")
        .parse()
        .expect("numeric duration");
    assert!(
        (duration - 1.1).abs() < 0.08,
        "duration was {duration}: {media}"
    );

    let [r, g, b] = center_pixel(root, "cut.mp4", "0.2");
    assert!(
        b > 180 && r < 70 && g < 70,
        "reordered first clip should be blue: {:?}",
        [r, g, b]
    );
    let [r, g, b] = center_pixel(root, "cut.mp4", "0.7");
    assert!(
        g > 180 && r < 70 && b < 70,
        "trimmed second clip should start green: {:?}",
        [r, g, b]
    );
    assert!(
        audio_peak(root, "cut.mp4", "0.2") < 100,
        "missing audio should render as silence"
    );
    assert!(
        audio_peak(root, "cut.mp4", "0.7") > 500,
        "trimming the silent lead should expose the audible clip's tone"
    );

    let preview = server.call(&["preview", "--wait"]);
    assert_eq!(preview["state"], "succeeded");
    assert_eq!(preview["kind"], "preview");
    assert_eq!(preview["progress_percent"], 100);
    assert_eq!(preview["revision"], export["revision"]);
    let preview_path = preview["output"].as_str().expect("preview output");
    let preview_media = probe(root, preview_path);
    assert!(
        preview_media["streams"]
            .as_array()
            .expect("preview streams")
            .iter()
            .any(|stream| stream["codec_type"] == "video"
                && stream["width"] == 640
                && stream["height"] == 360)
    );
    server.call(&["trim", "2", "0", "400"]);
    let stale = server.call(&["job-status", &job_id(&preview)]);
    assert_eq!(stale["state"], "stale");
    assert!(stale["output"].is_null());

    let rendered = fs::read(&export_path).expect("read completed export");
    let collision = server.run(&["export", "cut.mp4", "--wait"]);
    assert!(
        !collision.status.success(),
        "existing output should be refused"
    );
    assert!(
        fs::read(&export_path).expect("read after refused export") == rendered,
        "refused export must leave the existing output unchanged"
    );
    assert!(
        !server
            .run(&["export", "audible.mov", "--wait"])
            .status
            .success()
    );
    for (path, original) in source_paths.iter().zip(originals) {
        assert!(
            fs::read(path).expect("read source after render") == original,
            "rendering modified source {}",
            path.display()
        );
    }
}

fn encoder_script(root: &Path, body: &str) {
    let path = root.join("encoder/ffmpeg");
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write test encoder");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .expect("make test encoder executable");
}

#[test]
fn render_jobs_cancel_the_encoder_and_report_failures_without_publishing() {
    let fixture =
        TempDir::with_prefix_in("ave-render-", "/tmp").expect("create cancellation fixture");
    let root = fixture.path();
    silent_fixture(root);
    fs::create_dir(root.join("encoder")).expect("create test encoder directory");
    encoder_script(
        root,
        "printf '%s\\n' \"$$\" > \"$AVE_TEST_ENCODER_PID\"\nprintf 'out_time_us=250000\\nprogress=continue\\n'\nprintf 'out_time_us=100000\\nprogress=continue\\n'\nexec sleep 60",
    );

    let server = Server::start(root, Some(&root.join("encoder")));
    server.call(&["create", "cut.ave.json"]);
    server.call(&["add-clip", "silent.mkv"]);
    let started = server.call(&["export", "cancelled.mp4"]);
    let id = job_id(&started);
    wait_until("encoder process to start", || {
        fs::metadata(root.join("encoder.pid")).is_ok_and(|meta| meta.len() > 0)
    });
    let pid = fs::read_to_string(root.join("encoder.pid")).expect("read test encoder PID");
    wait_until("encoder progress", || {
        server.call(&["job-status", &id])["progress_percent"] == 25
    });
    assert_eq!(server.call(&["job-status", &id])["state"], "running");
    assert!(server.call(&["close"])["project"].is_null());
    assert_eq!(server.call(&["job-status", &id])["state"], "running");
    let cancelled = server.call(&["cancel-job", &id]);
    assert_eq!(cancelled["state"], "cancelled");
    assert_eq!(cancelled["progress_percent"], 25);
    wait_until("encoder to be killed and reaped", || {
        !Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .expect("check test encoder process")
            .success()
    });
    assert!(!root.join("cancelled.mp4").exists());
    server.call(&["open", "cut.ave.json"]);

    encoder_script(
        root,
        "for argument do output=$argument; done\ncase \"$output\" in /*) printf '%s\\n' 'partial data' > \"$output\" ;; esac\nprintf '%s\\n' 'forced renderer failure' >&2\nexit 23",
    );
    let failed = server.call(&["export", "failed.mp4"]);
    let id = job_id(&failed);
    let waited = server.run(&["wait-job", &id]);
    assert!(
        !waited.status.success(),
        "waiting on failed render should exit nonzero"
    );
    let failed = server.call(&["job-status", &id]);
    assert_eq!(failed["state"], "failed");
    assert!(
        failed["error"]
            .as_str()
            .unwrap_or_default()
            .contains("forced renderer failure"),
        "error should explain the encoder failure: {failed}"
    );
    assert!(failed["output"].is_null());
    assert!(!root.join("failed.mp4").exists());
}
