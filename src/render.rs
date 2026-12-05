//! FFmpeg rendering of backend-owned timeline snapshots.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::ops::Range;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tempfile::TempDir;
use thiserror::Error;

use crate::model::{Clip, Project, TrackKind};
use crate::settings::RenderSettings;
use crate::title::Title;
use crate::title_image::{TitleImageError, write_title_image};

#[path = "transition_render.rs"]
mod transition_render;

const SAMPLES_PER_MS: u64 = 48;
const VIDEO_CLOCK: i128 = 3_000_000;
const POLL_INTERVAL: Duration = Duration::from_millis(15);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const OUTPUT_LIMIT: u64 = 256 * 1024;

#[derive(Debug, Clone, Copy)]
pub(crate) enum RenderProfile {
    Preview,
    Export,
}

impl RenderProfile {
    fn quality(self) -> &'static str {
        match self {
            Self::Preview => "25",
            Self::Export => "18",
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum RenderError {
    #[error("render cancelled")]
    Cancelled,
    #[error("cannot render an empty timeline")]
    Empty,
    #[error("clip {id} ({path}): {message}")]
    Source {
        id: u64,
        path: String,
        message: String,
    },
    #[error("timeline exceeds the supported render time range")]
    TimeRange,
    #[error("clip {clip_id} refers to missing track {track_id}")]
    MissingTrack { clip_id: u64, track_id: u64 },
    #[error("transition {id} refers to missing clip {clip_id}")]
    MissingTransitionClip { id: u64, clip_id: u64 },
    #[error("cannot create temporary title image directory: {0}")]
    TitleDirectory(#[source] io::Error),
    #[error("cannot rasterize title {id}: {source}")]
    TitleImage {
        id: u64,
        #[source]
        source: TitleImageError,
    },
    #[error("{program}: {source}")]
    Process {
        program: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("{program}: {message}")]
    Failed {
        program: &'static str,
        message: String,
    },
}

#[derive(Debug, Default, Clone, Copy)]
struct Streams {
    video: Option<u32>,
    audio: Option<u32>,
}

#[derive(Debug, Default)]
struct TrackStreams {
    video: Segments,
    audio: Segments,
}

#[derive(Debug, Default)]
struct TitleInputs {
    directory: Option<TempDir>,
    duration_ms: u64,
    layers: Vec<TitleLayer>,
}

#[derive(Debug)]
struct TitleLayer {
    input: usize,
    frames: Range<i64>,
}

#[derive(Debug, Default)]
struct Segments {
    labels: Vec<String>,
    end: i64,
}

impl Segments {
    fn push(
        &mut self,
        graph: &mut String,
        placement: Range<i64>,
        label: &str,
        gap: impl FnOnce(i64) -> String,
    ) {
        self.fill_gap(graph, placement.start, &format!("{label}gap"), gap);
        self.labels.push(format!("[{label}]"));
        self.end = placement.end;
    }

    fn fill_gap(
        &mut self,
        graph: &mut String,
        end: i64,
        label: &str,
        gap: impl FnOnce(i64) -> String,
    ) {
        if end > self.end {
            graph.push_str(&format!("{}[{label}];", gap(end - self.end)));
            self.labels.push(format!("[{label}]"));
            self.end = end;
        }
    }
}

#[derive(Deserialize)]
struct ProbeOutput {
    streams: Vec<ProbeStream>,
}

#[derive(Deserialize)]
struct ProbeStream {
    index: u32,
    codec_type: String,
    #[serde(default)]
    disposition: ProbeDisposition,
}

#[derive(Default, Deserialize)]
struct ProbeDisposition {
    #[serde(default)]
    attached_pic: u8,
}

/// Renders a timeline snapshot to the private output staging file supplied by the job.
pub(crate) fn render(
    project: &Project,
    profile: RenderProfile,
    settings: RenderSettings,
    output: &Path,
    cancel: &AtomicBool,
) -> Result<(), RenderError> {
    if project.clips.is_empty() && project.titles.is_empty() {
        return Err(RenderError::Empty);
    }

    let mut command = Command::new("ffmpeg");
    command.args(["-nostdin", "-v", "error", "-xerror", "-y"]);
    let (graph, _title_directory) = composition_graph(project, settings, cancel, &mut command)?;

    command
        .args(["-filter_complex_threads", "2", "-filter_complex"])
        .arg(graph)
        .args([
            "-map",
            "[outv]",
            "-map",
            "[outa]",
            "-map_metadata",
            "-1",
            "-map_chapters",
            "-1",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            profile.quality(),
            "-pix_fmt",
            "yuv420p",
            "-abort_on",
            "empty_output_stream",
            "-threads:v",
            "2",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
        ])
        .arg(output);
    run(&mut command, "ffmpeg", cancel, None)?;
    Ok(())
}

fn composition_graph(
    project: &Project,
    settings: RenderSettings,
    cancel: &AtomicBool,
    command: &mut Command,
) -> Result<(String, Option<TempDir>), RenderError> {
    let mut graph = String::new();
    let duration = project.clips.iter().try_fold(0, |duration, clip| {
        let end = clip
            .start_ms
            .checked_add(clip.duration_ms)
            .ok_or(RenderError::TimeRange)?;
        Ok(duration.max(end))
    })?;
    let (mut track_streams, input_count) = if project.transitions.is_empty() {
        prepare_clip_inputs(project, settings, cancel, command, &mut graph)?
    } else {
        transition_render::prepare(project, settings, cancel, command, &mut graph)?
    };
    let titles = prepare_title_inputs(&project.titles, settings, input_count, cancel, command)?;
    let duration = duration.max(titles.duration_ms);
    composite_video(
        &mut graph,
        settings,
        frame_position(duration, settings.fps)?,
        &track_streams,
        &titles.layers,
    );
    mix_audio(&mut graph, sample_position(duration)?, &mut track_streams);
    Ok((graph, titles.directory))
}

fn prepare_clip_inputs(
    project: &Project,
    settings: RenderSettings,
    cancel: &AtomicBool,
    command: &mut Command,
    graph: &mut String,
) -> Result<(Vec<TrackStreams>, usize), RenderError> {
    let tracks: HashMap<_, _> = project
        .tracks
        .iter()
        .enumerate()
        .map(|(index, track)| (track.id, (index, track.kind)))
        .collect();
    let mut track_streams: Vec<_> = project
        .tracks
        .iter()
        .map(|_| TrackStreams::default())
        .collect();
    let mut sources = HashMap::new();
    let mut input_index = 0;

    for clip in &project.clips {
        let end_ms = clip
            .start_ms
            .checked_add(clip.duration_ms)
            .ok_or(RenderError::TimeRange)?;
        let &(track_index, kind) = tracks
            .get(&clip.track_id)
            .ok_or(RenderError::MissingTrack {
                clip_id: clip.id,
                track_id: clip.track_id,
            })?;
        let source = match sources.entry(clip.path.as_path()) {
            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                *entry.insert(probe_source(clip, cancel)?)
            }
        };
        let frames =
            frame_position(clip.start_ms, settings.fps)?..frame_position(end_ms, settings.fps)?;
        let video = source
            .video
            .filter(|_| kind == TrackKind::Video && !frames.is_empty());
        if video.is_none() && source.audio.is_none() {
            continue;
        }
        command
            .args(["-protocol_whitelist", "file", "-threads", "2", "-i"])
            .arg(&clip.path);

        let track = &mut track_streams[track_index];
        let media = MediaSlice {
            start_ms: clip.start_ms,
            source_in_ms: clip.source_in_ms,
            source_out_ms: clip.source_out_ms,
        };
        if let Some(stream) = video {
            graph.push_str(&video_filter(
                media,
                stream,
                input_index,
                settings,
                &frames,
            )?);
            track
                .video
                .push(graph, frames, &format!("v{input_index}"), |frames| {
                    video_blank(settings, frames, "black@0", "yuva420p")
                });
        }
        if let Some(stream) = source.audio {
            graph.push_str(&audio_filter(media, stream, input_index)?);
            let samples = sample_position(clip.start_ms)?..sample_position(end_ms)?;
            track
                .audio
                .push(graph, samples, &format!("a{input_index}"), audio_silence);
        }
        input_index += 1;
    }

    Ok((track_streams, input_index))
}

fn prepare_title_inputs(
    titles: &[Title],
    settings: RenderSettings,
    first_input: usize,
    cancel: &AtomicBool,
    command: &mut Command,
) -> Result<TitleInputs, RenderError> {
    if titles.is_empty() {
        return Ok(TitleInputs::default());
    }
    let directory = tempfile::Builder::new()
        .prefix("ave-titles-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(RenderError::TitleDirectory)?;
    let mut layers = Vec::new();
    let mut duration_ms = 0;
    for title in titles {
        if cancel.load(Ordering::Relaxed) {
            return Err(RenderError::Cancelled);
        }
        let end_ms = title
            .spec
            .start_ms
            .checked_add(title.spec.duration_ms)
            .ok_or(RenderError::TimeRange)?;
        duration_ms = duration_ms.max(end_ms);
        let frames = frame_position(title.spec.start_ms, settings.fps)?
            ..frame_position(end_ms, settings.fps)?;
        if frames.is_empty() {
            continue;
        }
        let input = first_input + layers.len();
        let path = directory.path().join(format!("{input}.png"));
        write_title_image(&title.spec, settings.width, settings.height, &path).map_err(
            |source| RenderError::TitleImage {
                id: title.id,
                source,
            },
        )?;
        command
            .args([
                "-protocol_whitelist",
                "file",
                "-f",
                "image2",
                "-pattern_type",
                "none",
                "-framerate",
            ])
            .arg(settings.fps.to_string())
            .args(["-threads", "1", "-i"])
            .arg(path);
        layers.push(TitleLayer { input, frames });
    }
    Ok(TitleInputs {
        directory: Some(directory),
        duration_ms,
        layers,
    })
}

fn composite_video(
    graph: &mut String,
    settings: RenderSettings,
    frames: i64,
    tracks: &[TrackStreams],
    titles: &[TitleLayer],
) {
    let fps = settings.fps;
    graph.push_str(&format!(
        "{}[canvas];",
        video_blank(settings, frames, "black", "yuv420p")
    ));
    let mut canvas = "canvas".to_owned();
    for (index, track) in tracks.iter().enumerate() {
        let video = &track.video.labels;
        if video.is_empty() {
            continue;
        }
        graph.push_str(&format!(
            "{}concat=n={}:v=1:a=0,settb=1/{fps},setpts=N[layer{index}];\
             [{canvas}][layer{index}]overlay=eof_action=pass:repeatlast=0[canvas{index}];",
            video.concat(),
            video.len(),
        ));
        canvas = format!("canvas{index}");
    }
    for title in titles {
        let input = title.input;
        let start = title.frames.start;
        let count = title.frames.end - start;
        graph.push_str(&format!(
            "[{input}:v]loop=loop=-1:size=1:start=0,trim=end_frame={count},\
             settb=1/{fps},setpts=N+{start},format=yuva420p[title{input}];\
             [{canvas}][title{input}]overlay=eof_action=pass:repeatlast=0[withtitle{input}];"
        ));
        canvas = format!("withtitle{input}");
    }
    graph.push_str(&format!("[{canvas}]null[outv];"));
}

fn mix_audio(graph: &mut String, samples: i64, tracks: &mut [TrackStreams]) {
    let mut audio_tracks = Vec::new();
    for (index, track) in tracks.iter_mut().enumerate() {
        if track.audio.labels.is_empty() {
            continue;
        }
        track
            .audio
            .fill_gap(graph, samples, &format!("tail{index}"), audio_silence);
        graph.push_str(&format!(
            "{}concat=n={}:v=0:a=1,asetpts=N/SR/TB[audio{index}];",
            track.audio.labels.concat(),
            track.audio.labels.len(),
        ));
        audio_tracks.push(format!("[audio{index}]"));
    }
    match audio_tracks.as_slice() {
        [] => graph.push_str(&format!("{}[outa]", audio_silence(samples))),
        [only] => graph.push_str(&format!("{only}anull[outa]")),
        _ => graph.push_str(&format!(
            "{}amix=inputs={}:duration=longest:normalize=0,asoftclip=type=hard[outa]",
            audio_tracks.concat(),
            audio_tracks.len(),
        )),
    }
}

fn video_blank(settings: RenderSettings, frames: i64, color: &str, format: &str) -> String {
    let RenderSettings { width, height, fps } = settings;
    format!("color=c={color}:s={width}x{height}:r={fps},format={format},trim=end_frame={frames}")
}

#[derive(Clone, Copy)]
struct MediaSlice {
    start_ms: u64,
    source_in_ms: u64,
    source_out_ms: u64,
}

fn video_filter(
    media: MediaSlice,
    stream: u32,
    index: usize,
    settings: RenderSettings,
    placement: &Range<i64>,
) -> Result<String, RenderError> {
    let frames = placement.end - placement.start;
    let RenderSettings { width, height, fps } = settings;
    let phase = frame_phase(media.start_ms, placement.start, fps);
    let position = i128::from(media.source_in_ms) * (VIDEO_CLOCK / 1_000)
        + phase * VIDEO_CLOCK / (1_000 * i128::from(fps));
    let position = i64::try_from(position).map_err(|_| RenderError::TimeRange)?;
    let source_out = media_time(media.source_out_ms);
    let base = video_blank(settings, frames, "black", "yuv420p");
    // Framesync leaves the base black until source video starts. Bound its
    // output again because a last secondary frame can outlive the base.
    Ok(format!(
        "{base}[base{index}];\
         [{index}:{stream}]trim=end={source_out},settb=1/{VIDEO_CLOCK},setpts=PTS-{position},\
         scale=w='max(2,trunc(min({width},{height}*dar)/2)*2)':\
         h='max(2,trunc(min({height},{width}/dar)/2)*2)',\
         setsar=1,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:black[media{index}];\
         [base{index}][media{index}]overlay=eof_action=repeat:repeatlast=1:shortest=0,\
         trim=end_frame={frames},settb=1/{fps},setpts=N,format=yuva420p[v{index}];"
    ))
}

fn audio_silence(samples: i64) -> String {
    format!("anullsrc=r=48000:cl=stereo,aformat=sample_fmts=fltp,atrim=end_sample={samples}")
}

fn audio_filter(media: MediaSlice, stream: u32, index: usize) -> Result<String, RenderError> {
    let start = sample_position(media.source_in_ms)?;
    let end = sample_position(media.source_out_ms)?;
    Ok(format!(
        "[{index}:{stream}]aresample=48000:async=1:first_pts=0,\
         aformat=sample_fmts=fltp:sample_rates=48000:channel_layouts=stereo,apad=whole_len={end},\
         atrim=start_sample={start}:end_sample={end},asetpts=N/SR/TB[a{index}];"
    ))
}

// Use absolute boundaries so frame rounding never accumulates at clip cuts.
fn frame_position(milliseconds: u64, fps: u32) -> Result<i64, RenderError> {
    i64::try_from((u128::from(milliseconds) * u128::from(fps)).div_ceil(1_000))
        .map_err(|_| RenderError::TimeRange)
}

// Convert the gap from an interval boundary to its first frame without rounding.
fn frame_phase(milliseconds: u64, first_frame: i64, fps: u32) -> i128 {
    i128::from(first_frame) * 1_000 - i128::from(milliseconds) * i128::from(fps)
}

fn sample_position(milliseconds: u64) -> Result<i64, RenderError> {
    milliseconds
        .checked_mul(SAMPLES_PER_MS)
        .and_then(|samples| i64::try_from(samples).ok())
        .ok_or(RenderError::TimeRange)
}

fn media_time(milliseconds: u64) -> String {
    format!("{}.{:03}", milliseconds / 1_000, milliseconds % 1_000)
}

fn probe_source(clip: &Clip, cancel: &AtomicBool) -> Result<Streams, RenderError> {
    let info = fs::metadata(&clip.path).map_err(|error| source_error(clip, error.to_string()))?;
    if !info.is_file() {
        return Err(source_error(clip, "expected a regular local file".into()));
    }
    let mut probe = Command::new("ffprobe");
    probe
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-show_entries",
            "stream=index,codec_type:stream_disposition=attached_pic",
            "-of",
            "json",
            "-i",
        ])
        .arg(&clip.path);
    let output = run(&mut probe, "ffprobe", cancel, Some(PROBE_TIMEOUT)).map_err(|error| {
        if matches!(error, RenderError::Cancelled) {
            error
        } else {
            source_error(clip, error.to_string())
        }
    })?;
    let output: ProbeOutput =
        serde_json::from_slice(&output).map_err(|error| source_error(clip, error.to_string()))?;
    let mut streams = Streams::default();
    for stream in output.streams {
        match stream.codec_type.as_str() {
            "video" if stream.disposition.attached_pic == 0 => {
                streams.video.get_or_insert(stream.index);
            }
            "audio" => {
                streams.audio.get_or_insert(stream.index);
            }
            _ => {}
        }
    }
    if streams.video.is_none() && streams.audio.is_none() {
        return Err(source_error(clip, "no video or audio stream found".into()));
    }
    Ok(streams)
}

fn source_error(clip: &Clip, message: String) -> RenderError {
    RenderError::Source {
        id: clip.id,
        path: clip.path.display().to_string(),
        message,
    }
}

fn run(
    command: &mut Command,
    program: &'static str,
    cancel: &AtomicBool,
    timeout: Option<Duration>,
) -> Result<Vec<u8>, RenderError> {
    let io_error = |source| RenderError::Process { program, source };
    let failure = |message| RenderError::Failed { program, message };
    if cancel.load(Ordering::Relaxed) {
        return Err(RenderError::Cancelled);
    }

    // File-backed capture never blocks a child on an undrained pipe. The poll
    // loop also limits growth while FFmpeg is running.
    let mut stdout = tempfile::tempfile().map_err(io_error)?;
    let mut stderr = tempfile::tempfile().map_err(io_error)?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(stdout.try_clone().map_err(io_error)?)
        .stderr(stderr.try_clone().map_err(io_error)?)
        .spawn()
        .map_err(io_error)?;
    let started = Instant::now();
    let status = loop {
        let next = (|| {
            if cancel.load(Ordering::Relaxed) {
                return Err(RenderError::Cancelled);
            }
            if timeout.is_some_and(|timeout| started.elapsed() >= timeout) {
                return Err(failure("timed out".into()));
            }
            if stdout.metadata().map_err(io_error)?.len() > OUTPUT_LIMIT
                || stderr.metadata().map_err(io_error)?.len() > OUTPUT_LIMIT
            {
                return Err(failure("diagnostic output exceeded the size limit".into()));
            }
            child.try_wait().map_err(io_error)
        })();
        match next {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(POLL_INTERVAL),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
    };

    if !status.success() {
        let diagnostic = capture(&mut stderr).map_err(io_error)?;
        let diagnostic = String::from_utf8_lossy(&diagnostic);
        return Err(failure(format!("{} ({status})", diagnostic.trim())));
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(RenderError::Cancelled);
    }
    capture(&mut stdout).map_err(io_error)
}

fn capture(file: &mut File) -> io::Result<Vec<u8>> {
    file.rewind()?;
    let mut output = Vec::new();
    file.take(OUTPUT_LIMIT + 1).read_to_end(&mut output)?;
    if output.len() as u64 > OUTPUT_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "diagnostic output exceeded the size limit",
        ));
    }
    Ok(output)
}
