//! Compiles placed clip fragments and transition windows onto the output clock.

use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::model::{Clip, Project, TrackKind};
use crate::settings::RenderSettings;
use crate::transition::TransitionKind;

use super::{
    MediaSlice, RenderError, Streams, TrackStreams, audio_filter, audio_silence, frame_phase,
    frame_position, probe_source, sample_position, video_blank, video_filter,
};

struct Span<'a> {
    placement: Range<u64>,
    content: Content<'a>,
}

enum Content<'a> {
    Clip(&'a Clip),
    Fade {
        clip: &'a Clip,
        direction: Direction,
    },
    Dissolve {
        from: &'a Clip,
        to: &'a Clip,
    },
}

#[derive(Clone, Copy)]
enum Direction {
    In,
    Out,
}

impl Direction {
    fn filter_name(self) -> &'static str {
        match self {
            Self::In => "in",
            Self::Out => "out",
        }
    }
}

#[derive(Default)]
struct Labels {
    audio: Option<String>,
    video: Option<String>,
}

pub(super) fn prepare(
    project: &Project,
    settings: RenderSettings,
    cancel: &AtomicBool,
    command: &mut Command,
    graph: &mut String,
) -> Result<(Vec<TrackStreams>, usize), RenderError> {
    let spans = plan(project)?;
    let mut compiler = Compiler {
        settings,
        cancel,
        command,
        graph,
        sources: HashMap::new(),
        input_count: 0,
    };
    let mut tracks = Vec::with_capacity(spans.len());
    for (track, spans) in project.tracks.iter().zip(spans) {
        let mut output = TrackStreams::default();
        for (index, span) in spans.into_iter().enumerate() {
            let name = format!("s{}_{}", track.id, index);
            compiler.append(&mut output, track.kind, span, &name)?;
        }
        tracks.push(output);
    }
    Ok((tracks, compiler.input_count))
}

fn plan(project: &Project) -> Result<Vec<Vec<Span<'_>>>, RenderError> {
    let mut tracks: Vec<Vec<Span<'_>>> = project.tracks.iter().map(|_| Vec::new()).collect();
    let indices: HashMap<_, _> = project
        .tracks
        .iter()
        .enumerate()
        .map(|(index, track)| (track.id, index))
        .collect();
    let clips: HashMap<_, _> = project.clips.iter().map(|clip| (clip.id, clip)).collect();
    let mut replacements: HashMap<u64, Vec<Range<u64>>> = HashMap::new();

    for transition in &project.transitions {
        let end = transition
            .start_ms
            .checked_add(transition.duration_ms)
            .ok_or(RenderError::TimeRange)?;
        let placement = transition.start_ms..end;
        let clip = |id| {
            clips
                .get(&id)
                .copied()
                .ok_or(RenderError::MissingTransitionClip {
                    id: transition.id,
                    clip_id: id,
                })
        };
        let (from, to, content) = match transition.kind {
            TransitionKind::FadeIn { clip_id } => {
                let clip = clip(clip_id)?;
                (
                    clip,
                    None,
                    Content::Fade {
                        clip,
                        direction: Direction::In,
                    },
                )
            }
            TransitionKind::FadeOut { clip_id } => {
                let clip = clip(clip_id)?;
                (
                    clip,
                    None,
                    Content::Fade {
                        clip,
                        direction: Direction::Out,
                    },
                )
            }
            TransitionKind::CrossDissolve {
                from_clip_id,
                to_clip_id,
            } => {
                let from = clip(from_clip_id)?;
                let to = clip(to_clip_id)?;
                (from, Some(to), Content::Dissolve { from, to })
            }
        };
        for clip in std::iter::once(from).chain(to) {
            replacements
                .entry(clip.id)
                .or_default()
                .push(placement.clone());
        }
        tracks[track_index(&indices, from)?].push(Span { placement, content });
    }

    for clip in &project.clips {
        let output = &mut tracks[track_index(&indices, clip)?];
        let mut start = clip.start_ms;
        let end = start
            .checked_add(clip.duration_ms)
            .ok_or(RenderError::TimeRange)?;
        if let Some(windows) = replacements.get_mut(&clip.id) {
            windows.sort_by_key(|window| window.start);
            for window in windows {
                push_clip(output, clip, start..window.start.min(end));
                start = start.max(window.end);
            }
        }
        push_clip(output, clip, start..end);
    }
    for spans in &mut tracks {
        spans.sort_by_key(|span| span.placement.start);
    }
    Ok(tracks)
}

fn track_index(indices: &HashMap<u64, usize>, clip: &Clip) -> Result<usize, RenderError> {
    indices
        .get(&clip.track_id)
        .copied()
        .ok_or(RenderError::MissingTrack {
            clip_id: clip.id,
            track_id: clip.track_id,
        })
}

fn push_clip<'a>(track: &mut Vec<Span<'a>>, clip: &'a Clip, placement: Range<u64>) {
    if !placement.is_empty() {
        track.push(Span {
            placement,
            content: Content::Clip(clip),
        });
    }
}

struct Compiler<'a> {
    settings: RenderSettings,
    cancel: &'a AtomicBool,
    command: &'a mut Command,
    graph: &'a mut String,
    sources: HashMap<&'a Path, Streams>,
    input_count: usize,
}

impl<'a> Compiler<'a> {
    fn append(
        &mut self,
        output: &mut TrackStreams,
        kind: TrackKind,
        span: Span<'a>,
        name: &str,
    ) -> Result<(), RenderError> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(RenderError::Cancelled);
        }
        let placement = &span.placement;
        let frames = frame_position(placement.start, self.settings.fps)?
            ..frame_position(placement.end, self.settings.fps)?;
        let samples = sample_position(placement.start)?..sample_position(placement.end)?;
        let labels = match span.content {
            Content::Clip(clip) => self.normalize(clip, placement, kind, &frames)?,
            Content::Fade { clip, direction } => {
                let labels = self.normalize(clip, placement, kind, &frames)?;
                self.fade(labels, direction, placement, &frames, &samples, name)
            }
            Content::Dissolve { from, to } => {
                let from = self.normalize(from, placement, kind, &frames)?;
                let to = self.normalize(to, placement, kind, &frames)?;
                self.dissolve(from, to, placement, &frames, &samples, name)
            }
        };
        if let Some(video) = labels.video {
            output.video.push(self.graph, frames, &video, |len| {
                video_blank(self.settings, len, "black@0", "yuva420p")
            });
        }
        if let Some(audio) = labels.audio {
            output
                .audio
                .push(self.graph, samples, &audio, audio_silence);
        }
        Ok(())
    }

    fn normalize(
        &mut self,
        clip: &'a Clip,
        placement: &Range<u64>,
        kind: TrackKind,
        frames: &Range<i64>,
    ) -> Result<Labels, RenderError> {
        let streams = match self.sources.entry(&clip.path) {
            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                *entry.insert(probe_source(clip, self.cancel)?)
            }
        };
        let video = streams
            .video
            .filter(|_| kind == TrackKind::Video && !frames.is_empty());
        if video.is_none() && streams.audio.is_none() {
            return Ok(Labels::default());
        }
        let input = self.input_count;
        self.input_count += 1;
        // Independent inputs let concat demand each fragment without buffering
        // future branches of the same split decoder.
        self.command
            .args(["-protocol_whitelist", "file", "-threads", "2", "-i"])
            .arg(&clip.path);
        let source_at = |timeline| {
            u64::try_from(
                i128::from(clip.source_in_ms) + i128::from(timeline) - i128::from(clip.start_ms),
            )
            .map_err(|_| RenderError::TimeRange)
        };
        let media = MediaSlice {
            start_ms: placement.start,
            source_in_ms: source_at(placement.start)?,
            source_out_ms: source_at(placement.end)?,
        };
        let video = if let Some(stream) = video {
            self.graph
                .push_str(&video_filter(media, stream, input, self.settings, frames)?);
            Some(format!("v{input}"))
        } else {
            None
        };
        let audio = if let Some(stream) = streams.audio {
            self.graph
                .push_str(&audio_filter(media, stream, input, clip.effective_gain())?);
            Some(format!("a{input}"))
        } else {
            None
        };
        Ok(Labels { video, audio })
    }

    fn fade(
        &mut self,
        labels: Labels,
        direction: Direction,
        placement: &Range<u64>,
        frames: &Range<i64>,
        samples: &Range<i64>,
        name: &str,
    ) -> Labels {
        let video = labels.video.map(|label| {
            let black = format!("{name}black");
            let count = frames.end - frames.start;
            let source = video_blank(self.settings, count, "black", "yuva420p");
            self.graph.push_str(&format!("{source}[{black}];"));
            let progress = video_progress(placement, frames.start, self.settings.fps);
            let (from, to) = match direction {
                Direction::In => (&black, &label),
                Direction::Out => (&label, &black),
            };
            self.blend(from, to, &progress, name)
        });
        let audio = labels.audio.map(|label| {
            self.audio_fade(
                &label,
                direction,
                samples.end - samples.start,
                &format!("{name}a"),
            )
        });
        Labels { video, audio }
    }

    fn dissolve(
        &mut self,
        from: Labels,
        to: Labels,
        placement: &Range<u64>,
        frames: &Range<i64>,
        samples: &Range<i64>,
        name: &str,
    ) -> Labels {
        let progress = video_progress(placement, frames.start, self.settings.fps);
        let video = match (from.video, to.video) {
            (Some(from), Some(to)) => Some(self.blend(&from, &to, &progress, name)),
            (Some(label), None) => Some(self.opacity(&label, &format!("1-{progress}"), name)),
            (None, Some(label)) => Some(self.opacity(&label, &progress, name)),
            (None, None) => None,
        };
        let count = samples.end - samples.start;
        let from = from
            .audio
            .map(|label| self.audio_fade(&label, Direction::Out, count, &format!("{name}from")));
        let to = to
            .audio
            .map(|label| self.audio_fade(&label, Direction::In, count, &format!("{name}to")));
        let audio = match (from, to) {
            (Some(from), Some(to)) => {
                let label = format!("{name}a");
                self.graph.push_str(&format!(
                    "[{from}][{to}]amix=inputs=2:duration=first:normalize=0[{label}];"
                ));
                Some(label)
            }
            (from, to) => from.or(to),
        };
        Labels { video, audio }
    }

    fn blend(&mut self, from: &str, to: &str, progress: &str, name: &str) -> String {
        let label = format!("{name}v");
        self.graph.push_str(&format!(
            "[{from}][{to}]blend=all_expr='A*(1-{progress})+B*{progress}':shortest=1[{label}];"
        ));
        label
    }

    fn opacity(&mut self, source: &str, opacity: &str, name: &str) -> String {
        let label = format!("{name}v");
        self.graph.push_str(&format!(
            "[{source}]geq=lum='lum(X,Y)':cb='cb(X,Y)':cr='cr(X,Y)':a='alpha(X,Y)*({opacity})'[{label}];"
        ));
        label
    }

    fn audio_fade(
        &mut self,
        source: &str,
        direction: Direction,
        samples: i64,
        name: &str,
    ) -> String {
        self.graph.push_str(&format!(
            "[{source}]afade=t={}:ss=0:ns={samples}:curve=tri[{name}];",
            direction.filter_name()
        ));
        name.to_owned()
    }
}

// A transition can begin between output frames. The initial phase keeps its
// opacity aligned to the millisecond window rather than to the first sample.
fn video_progress(placement: &Range<u64>, first_frame: i64, fps: u32) -> String {
    let phase = frame_phase(placement.start, first_frame, fps);
    let length = placement.end - placement.start;
    format!("clip((T*1000+{phase}/{fps})/{length},0,1)")
}
