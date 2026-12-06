//! Project files and backend-owned multitrack timeline edits.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::settings::{RenderSettings, SettingsPatch};
use crate::title::{Title, TitlePatch, TitleSpec};
use crate::transition::{Transition, TransitionKind};

const PROJECT_VERSION: u32 = 7;
const PRIMARY_TRACK_ID: u64 = 1;
const LOCK_EXTENSION: &str = "ave-lock";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_POLL_INTERVAL: Duration = Duration::from_millis(10);
const PROBE_OUTPUT_LIMIT: u64 = 256 * 1024;
/// Maximum number of input paths in an atomic batch append.
pub const MAX_IMPORT_PATHS: usize = 16;
/// Maximum JSON-encoded path array size in an atomic batch append.
pub const MAX_IMPORT_PATH_BYTES: usize = 48 * 1024;
/// Maximum aggregate media probing budget for a batch append.
pub const IMPORT_PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// Canonical source metadata for read-only media inspection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaInfo {
    /// Absolute, canonical local file reference; the source is not copied.
    pub path: PathBuf,
    /// Positive finite source duration in milliseconds.
    pub duration_ms: u64,
    /// Whether the source contains a usable audio stream.
    pub has_audio: bool,
    /// Whether the source contains a video stream (excluding attached pictures).
    pub has_video: bool,
}

/// A saved project with ordered video and audio tracks and a title layer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    /// On-disk schema version.
    pub version: u32,
    /// Default video dimensions and frame rate for this project.
    pub settings: RenderSettings,
    /// Tracks in composition order, from bottom to top.
    pub tracks: Vec<Track>,
    /// Clips grouped by track order and sorted by timeline start within each track.
    pub clips: Vec<Clip>,
    /// Titles in composition order, with later items over earlier items.
    pub titles: Vec<Title>,
    /// Transitions bound to clip edges, in creation order.
    pub transitions: Vec<Transition>,
    next_clip_id: u64,
    next_track_id: u64,
    next_title_id: u64,
    next_transition_id: u64,
}

/// A track with a stable identity and an editing layout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    /// The track's one-based identifier within the project.
    pub id: u64,
    /// The kind of media this track contributes to the composition.
    pub kind: TrackKind,
    /// How duration changes affect other clips on the track.
    pub layout: TrackLayout,
    /// Whether the track contributes silent audio.
    #[serde(default)]
    pub muted: bool,
}

/// The kind of media a track contributes to the render.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackKind {
    /// Composites source video and mixes source audio when available.
    Video,
    /// Mixes source audio without contributing a video layer.
    Audio,
}

/// The arrangement rule for a track.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackLayout {
    /// Clips are contiguous from zero and shift after a trim or reorder.
    Ripple,
    /// Each clip has an explicit start, with gaps permitted between clips.
    Positioned,
}

/// An edge of a clip on the timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipEdge {
    Start,
    End,
}

/// A reference to imported media placed on a timeline track.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Clip {
    /// The clip's one-based identifier within the project.
    pub id: u64,
    /// The stable identifier of the containing track.
    pub track_id: u64,
    /// The absolute path to the source media.
    pub path: PathBuf,
    /// The clip's position on the timeline in milliseconds.
    pub start_ms: u64,
    /// The selected duration on the timeline in milliseconds.
    pub duration_ms: u64,
    /// The inclusive start of the selected source range in milliseconds.
    pub source_in_ms: u64,
    /// The exclusive end of the selected source range in milliseconds.
    pub source_out_ms: u64,
    /// The full duration of the source media in milliseconds.
    pub media_duration_ms: u64,
    /// Linear audio gain, in percent of source volume.
    #[serde(default = "unity_gain")]
    pub gain_percent: u16,
    /// Whether the clip audio is muted independently of its gain.
    #[serde(default)]
    pub muted: bool,
}

const fn unity_gain() -> u16 {
    100
}

impl Clip {
    pub(crate) fn effective_gain(&self) -> u16 {
        if self.muted { 0 } else { self.gain_percent }
    }
}

/// The active project and the operations that update it.
#[derive(Debug, Default)]
pub struct Editor {
    active: Option<ActiveProject>,
    revision: u64,
}

#[derive(Debug)]
struct ActiveProject {
    path: PathBuf,
    activation_revision: u64,
    project: Project,
    lock: File,
    undo: Vec<Project>,
    redo: Vec<Project>,
}

/// An editing operation that could not be completed.
#[derive(Debug)]
pub struct ProjectError {
    code: i64,
    message: String,
    cause: Option<Box<dyn Error + Send + Sync>>,
}

impl ProjectError {
    /// Returns the JSON-RPC code for project state, project file, or media errors.
    ///
    /// The codes are -32001 for no active project, -32002 for project file or
    /// timeline errors, -32003 for media or FFprobe errors, and -32004 for
    /// invalid edits or unavailable undo.
    #[must_use]
    pub fn rpc_code(&self) -> i64 {
        self.code
    }

    fn project(message: impl Into<String>) -> Self {
        Self {
            code: -32002,
            message: message.into(),
            cause: None,
        }
    }

    fn media(path: &Path, message: impl fmt::Display) -> Self {
        Self {
            code: -32003,
            message: format!("media {}: {message}", path.display()),
            cause: None,
        }
    }

    fn edit(message: impl Into<String>) -> Self {
        Self {
            code: -32004,
            message: message.into(),
            cause: None,
        }
    }

    fn at(self, path: &Path, operation: &str) -> Self {
        Self {
            message: format!("{operation} {}: {}", path.display(), self.message),
            ..self
        }
    }

    fn caused_by(mut self, cause: impl Error + Send + Sync + 'static) -> Self {
        self.cause = Some(Box::new(cause));
        self
    }
}

impl fmt::Display for ProjectError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)?;
        if let Some(cause) = &self.cause {
            write!(formatter, ": {cause}")?;
        }
        Ok(())
    }
}

impl Error for ProjectError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.cause.as_deref().map(|cause| cause as &dyn Error)
    }
}

impl Editor {
    /// Creates and activates an empty project at a new path.
    ///
    /// # Errors
    ///
    /// Returns an error if the path is invalid, already exists, or cannot be written.
    pub fn create(&mut self, path: &Path) -> Result<Project, ProjectError> {
        let path = new_project_path(path, "create")?;
        let revision = next_revision(self.revision)?;
        let lock = lock_project(&path)?;
        let project = Project::with_primary_track(Vec::new(), 1);
        write_project(&path, &project, SaveMode::Create)?;
        self.revision = revision;
        Ok(self.activate(path, project, lock))
    }

    /// Saves the active timeline to a new file and switches to that file.
    /// The original remains unchanged; undo history starts fresh.
    pub fn save_as(&mut self, path: &Path) -> Result<Project, ProjectError> {
        let project = self.timeline()?;
        let path = new_project_path(path, "save as")?;
        let revision = next_revision(self.revision)?;
        let lock = lock_project(&path)?;
        write_project(&path, &project, SaveMode::Create)?;
        self.revision = revision;
        Ok(self.activate(path, project, lock))
    }

    /// Opens a saved project and activates it after validating its timeline.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read, is active on another server,
    /// or has an invalid project format.
    pub fn open(&mut self, path: &Path) -> Result<Project, ProjectError> {
        let path = path.canonicalize().map_err(|error| {
            ProjectError::project("cannot resolve project path")
                .at(path, "open")
                .caused_by(error)
        })?;
        require_project_path(&path)?;
        let revision = next_revision(self.revision)?;
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.owns_lock(&path))
        {
            let project = read_project(&path)?;
            if active.project != project {
                active.undo.clear();
                active.redo.clear();
                active.project = project.clone();
                active.activation_revision = revision;
            }
            self.revision = revision;
            return Ok(project);
        }
        let lock = lock_project(&path)?;
        let project = read_project(&path)?;
        self.revision = revision;
        Ok(self.activate(path, project, lock))
    }

    /// Closes the saved active project, releasing its lock and session history.
    pub fn close(&mut self) -> Result<(), ProjectError> {
        if self.active.is_none() {
            return Err(no_active_project());
        }
        let revision = next_revision(self.revision)?;
        self.active = None;
        self.revision = revision;
        Ok(())
    }

    /// Probes local media and appends it to the project's default video track.
    ///
    /// # Errors
    ///
    /// Returns an error if no project is active, FFprobe cannot read the media,
    /// the resulting timeline exceeds the time range, or the updated file cannot be saved.
    pub fn add_clip(&mut self, path: &Path) -> Result<Project, ProjectError> {
        self.append_clip(path, PRIMARY_TRACK_ID)
    }

    /// Append media at the end of a track without changing its layout.
    pub fn append_clip(&mut self, path: &Path, track_id: u64) -> Result<Project, ProjectError> {
        let active = self.active.as_ref().ok_or_else(no_active_project)?;
        active.project.track_index(track_id)?;
        let start_ms = active.project.track_end(track_id)?;
        let (path, media_duration_ms) = read_source(path)?;
        self.apply_edit(|project| project.insert_clip(path, track_id, start_ms, media_duration_ms))
    }

    /// Inspect local media without changing project state, history, or revision.
    pub fn inspect_media(&self, path: &Path) -> Result<MediaInfo, ProjectError> {
        self.active.as_ref().ok_or_else(no_active_project)?;
        if !path.is_absolute() {
            return Err(ProjectError::media(
                path,
                "expected an absolute source path",
            ));
        }
        let deadline = Instant::now() + PROBE_TIMEOUT;
        let path = resolve_source(path)?;
        probe_media(&path, deadline, true)
    }

    /// Append a bounded batch in input order as a single validated, saved edit.
    /// Canonically duplicate paths within the batch are appended only once.
    pub fn append_clips(
        &mut self,
        paths: &[PathBuf],
        track_id: u64,
    ) -> Result<Project, ProjectError> {
        let active = self.active.as_ref().ok_or_else(no_active_project)?;
        validate_import_paths(paths)?;
        let track = &active.project.tracks[active.project.track_index(track_id)?];
        let start = active.project.track_end(track_id)?;
        let deadline = Instant::now() + IMPORT_PROBE_TIMEOUT;
        let mut seen = HashSet::new();
        let mut canonical = Vec::with_capacity(paths.len());
        for path in paths {
            let resolved = resolve_source(path)?;
            if seen.insert(resolved.clone()) {
                canonical.push(resolved);
            }
        }
        validate_import_paths(&canonical)?;

        let mut sources = Vec::with_capacity(canonical.len());
        for path in &canonical {
            let source = probe_media(path, deadline, true)?;
            if track.kind == TrackKind::Audio && !source.has_audio {
                return Err(ProjectError::media(
                    path,
                    format!("audio track {track_id} requires a source with audio"),
                ));
            }
            sources.push(source);
        }
        self.apply_edit(|project| {
            let mut start_ms = start;
            for source in sources {
                let end = clip_end(start_ms, source.duration_ms)?;
                project.insert_clip(source.path, track_id, start_ms, source.duration_ms)?;
                start_ms = end;
            }
            Ok(())
        })
    }

    /// Replaces one clip's media reference without changing its timeline or trim.
    pub fn relink_clip(&mut self, clip_id: u64, path: &Path) -> Result<Project, ProjectError> {
        let active = self.active.as_ref().ok_or_else(no_active_project)?;
        let index = active.project.clip_index(clip_id)?;
        let (path, media_duration_ms) = read_source(path)?;
        self.apply_edit(|project| {
            let clip = &mut project.clips[index];
            if clip.source_out_ms > media_duration_ms {
                return Err(ProjectError::edit(format!("clip {clip_id}: replacement media is {media_duration_ms} ms but the source out point is {} ms", clip.source_out_ms)));
            }
            clip.path = path;
            clip.media_duration_ms = media_duration_ms;
            Ok(())
        })
    }

    /// Change a clip's gain and/or mute state without affecting placement.
    pub fn set_clip_audio(
        &mut self,
        clip_id: u64,
        gain_percent: Option<u16>,
        muted: Option<bool>,
    ) -> Result<Project, ProjectError> {
        self.apply_edit(|project| {
            let index = project.clip_index(clip_id)?;
            let clip = &mut project.clips[index];
            if let Some(gain) = gain_percent {
                if gain > 200 {
                    return Err(ProjectError::edit(
                        "clip gain must be between 0 and 200 percent",
                    ));
                }
                clip.gain_percent = gain;
            }
            if let Some(muted) = muted {
                clip.muted = muted;
            }
            Ok(())
        })
    }

    /// Mute or unmute an entire track without affecting video or individual clip settings.
    pub fn set_track_mute(&mut self, track_id: u64, muted: bool) -> Result<Project, ProjectError> {
        self.apply_edit(|project| {
            let index = project.track_index(track_id)?;
            project.tracks[index].muted = muted;
            Ok(())
        })
    }

    /// Adds an empty positioned track above the existing tracks.
    ///
    /// # Errors
    /// Returns an error if no project is active, identifiers are exhausted, or saving fails.
    pub fn add_track(&mut self, kind: TrackKind) -> Result<Project, ProjectError> {
        self.apply_edit(|project| {
            let id = project.next_track_id;
            project.next_track_id = next_track_id(id)?;
            project.tracks.push(Track {
                id,
                kind,
                layout: TrackLayout::Positioned,
                muted: false,
            });
            Ok(())
        })
    }

    /// Removes an empty non-primary track. Media and populated tracks are not deleted.
    pub fn remove_track(&mut self, track_id: u64) -> Result<Project, ProjectError> {
        self.apply_edit(|project| {
            if track_id == PRIMARY_TRACK_ID {
                return Err(ProjectError::edit(
                    "The primary video track cannot be removed",
                ));
            }
            let index = project.track_index(track_id)?;
            if project.clips.iter().any(|clip| clip.track_id == track_id) {
                return Err(ProjectError::edit(format!(
                    "track {track_id} is not empty; move or remove its clips first"
                )));
            }
            project.tracks.remove(index);
            Ok(())
        })
    }

    /// Moves a track to its final zero-based composition index, bottom to top.
    ///
    /// # Errors
    /// Returns an error if no project is active, the track or index is invalid, or saving fails.
    pub fn reorder_track(
        &mut self,
        track_id: u64,
        to_index: usize,
    ) -> Result<Project, ProjectError> {
        self.apply_edit(|project| {
            let index = project.track_index(track_id)?;
            if to_index >= project.tracks.len() {
                return Err(ProjectError::edit(format!(
                    "invalid track index {to_index}"
                )));
            }
            let track = project.tracks.remove(index);
            project.tracks.insert(to_index, track);
            Ok(())
        })
    }

    /// Imports a new clip at an explicit timeline start and positions its track.
    ///
    /// # Errors
    /// Returns an error if the project, track, source, or placement is invalid, or saving fails.
    pub fn place_clip(
        &mut self,
        path: &Path,
        track_id: u64,
        start_ms: u64,
    ) -> Result<Project, ProjectError> {
        let active = self.active.as_ref().ok_or_else(no_active_project)?;
        let track = active.project.track_index(track_id)?;
        let (path, media_duration_ms) = read_source(path)?;
        self.apply_edit(|project| {
            project.tracks[track].layout = TrackLayout::Positioned;
            project.insert_clip(path, track_id, start_ms, media_duration_ms)
        })
    }

    /// Moves a clip to an explicit start, converting affected tracks to positioned layout.
    ///
    /// # Errors
    /// Returns an error if the project, clip, track, or placement is invalid, or saving fails.
    pub fn move_clip(
        &mut self,
        clip_id: u64,
        track_id: u64,
        start_ms: u64,
    ) -> Result<Project, ProjectError> {
        self.apply_edit(|project| project.move_clip(clip_id, track_id, start_ms))
    }

    /// Selects a half-open source range, shifting followers only on a ripple track.
    ///
    /// # Errors
    /// Returns an error if no project is active, the clip or source range is
    /// invalid, or the updated project cannot be saved.
    pub fn trim(
        &mut self,
        clip_id: u64,
        source_in_ms: u64,
        source_out_ms: u64,
    ) -> Result<Project, ProjectError> {
        self.apply_edit(|project| project.trim(clip_id, source_in_ms, source_out_ms))
    }

    /// Trims a timeline edge while preserving the opposite edge and other clips.
    /// A changed edge puts its track in positioned mode.
    pub fn trim_edge(
        &mut self,
        clip_id: u64,
        edge: ClipEdge,
        time_ms: u64,
    ) -> Result<Project, ProjectError> {
        self.apply_edit(|project| project.trim_edge(clip_id, edge, time_ms))
    }

    /// Splits a clip at an exact timeline millisecond, retaining the left ID.
    /// Outgoing transitions follow the right segment; incoming transitions stay left.
    pub fn split_clip(&mut self, clip_id: u64, time_ms: u64) -> Result<Project, ProjectError> {
        self.apply_edit(|project| {
            let index = project.clip_index(clip_id)?;
            let clip = &project.clips[index];
            let end = clip_end(clip.start_ms, clip.duration_ms)?;
            if time_ms <= clip.start_ms || time_ms >= end {
                return Err(ProjectError::edit(format!(
                    "clip {clip_id}: split time must be strictly inside {}..{} ms",
                    clip.start_ms, end
                )));
            }
            let left_duration = time_ms - clip.start_ms;
            let source_cut = clip.source_in_ms + left_duration;
            let right_id = project.next_clip_id;
            project.next_clip_id = next_id(right_id)?;
            let mut right = clip.clone();
            right.id = right_id;
            right.start_ms = time_ms;
            right.source_in_ms = source_cut;
            right.duration_ms = end - time_ms;
            let left = &mut project.clips[index];
            left.source_out_ms = source_cut;
            left.duration_ms = left_duration;
            project.clips.insert(index + 1, right);
            for transition in &mut project.transitions {
                match &mut transition.kind {
                    TransitionKind::CrossDissolve { from_clip_id, .. }
                        if *from_clip_id == clip_id =>
                    {
                        *from_clip_id = right_id
                    }
                    TransitionKind::FadeOut { clip_id: bound } if *bound == clip_id => {
                        *bound = right_id
                    }
                    _ => {}
                }
            }
            Ok(())
        })
    }

    /// Removes a clip and its bound transitions, preserving the source media.
    /// Ripple tracks close the gap; positioned tracks keep all other starts.
    pub fn remove_clip(&mut self, clip_id: u64) -> Result<Project, ProjectError> {
        self.apply_edit(|project| {
            let index = project.clip_index(clip_id)?;
            let track_id = project.clips[index].track_id;
            let track = project.track_index(track_id)?;
            project.clips.remove(index);
            project
                .transitions
                .retain(|transition| match transition.kind {
                    TransitionKind::CrossDissolve {
                        from_clip_id,
                        to_clip_id,
                    } => from_clip_id != clip_id && to_clip_id != clip_id,
                    TransitionKind::FadeIn { clip_id: bound }
                    | TransitionKind::FadeOut { clip_id: bound } => bound != clip_id,
                });
            if project.tracks[track].layout == TrackLayout::Ripple {
                project.reflow(track_id)?;
            }
            Ok(())
        })
    }

    /// Moves a clip to its final zero-based index within a ripple track.
    ///
    /// # Errors
    /// Returns an error if no project is active, the clip or index is invalid,
    /// or the updated project cannot be saved.
    pub fn reorder(&mut self, clip_id: u64, to_index: usize) -> Result<Project, ProjectError> {
        self.apply_edit(|project| project.reorder(clip_id, to_index))
    }

    /// Adds a title above the existing title items.
    ///
    /// # Errors
    /// Returns an error if there is no active project, the title is invalid, or saving fails.
    pub fn add_title(&mut self, spec: TitleSpec) -> Result<Project, ProjectError> {
        self.apply_edit(move |project| {
            let id = project.next_title_id;
            project.next_title_id = id
                .checked_add(1)
                .ok_or_else(|| ProjectError::edit("title identifier overflow"))?;
            project.titles.push(Title { id, spec });
            Ok(())
        })
    }

    /// Updates selected properties of a title without changing its composition order.
    ///
    /// # Errors
    /// Returns an error if there is no active project, the title or patch is invalid, or saving fails.
    pub fn edit_title(
        &mut self,
        title_id: u64,
        patch: TitlePatch,
    ) -> Result<Project, ProjectError> {
        self.apply_edit(move |project| {
            let index = project.title_index(title_id)?;
            patch.apply_to(&mut project.titles[index].spec);
            Ok(())
        })
    }

    /// Removes a title identified by its stable ID.
    ///
    /// # Errors
    /// Returns an error if there is no active project, the title does not exist, or saving fails.
    pub fn remove_title(&mut self, title_id: u64) -> Result<Project, ProjectError> {
        self.apply_edit(|project| {
            let index = project.title_index(title_id)?;
            project.titles.remove(index);
            Ok(())
        })
    }

    /// Adds a transition anchored to the given clip edge or cut.
    ///
    /// # Errors
    /// Returns an error if the project, clip bindings, duration, or placement is invalid,
    /// or if saving fails.
    pub fn add_transition(
        &mut self,
        kind: TransitionKind,
        duration_ms: u64,
    ) -> Result<Project, ProjectError> {
        self.apply_edit(|project| project.insert_transition(kind, duration_ms))
    }

    /// Changes the length of a transition while keeping its clip bindings.
    ///
    /// # Errors
    /// Returns an error if the project, transition, or duration is invalid, or if saving fails.
    pub fn resize_transition(
        &mut self,
        transition_id: u64,
        duration_ms: u64,
    ) -> Result<Project, ProjectError> {
        self.apply_edit(|project| {
            let index = project.transition_index(transition_id)?;
            project.transitions[index].duration_ms = duration_ms;
            Ok(())
        })
    }

    /// Removes a transition by stable ID, leaving its clips in place.
    ///
    /// # Errors
    /// Returns an error if there is no active project, the transition does not exist,
    /// or saving fails.
    pub fn remove_transition(&mut self, transition_id: u64) -> Result<Project, ProjectError> {
        self.apply_edit(|project| {
            let index = project.transition_index(transition_id)?;
            project.transitions.remove(index);
            Ok(())
        })
    }

    /// Changes the project video settings while retaining timeline placement in milliseconds.
    ///
    /// # Errors
    /// Returns an error if there is no active project, the new settings are unsupported,
    /// or if saving fails.
    pub fn set_settings(&mut self, patch: SettingsPatch) -> Result<Project, ProjectError> {
        self.apply_edit(|project| {
            let settings = patch.apply_to(project.settings);
            settings
                .validate()
                .map_err(|error| ProjectError::edit("invalid render settings").caused_by(error))?;
            project.settings = settings;
            Ok(())
        })
    }

    /// Saves the reversal of the last successful timeline edit in this session.
    ///
    /// # Errors
    /// Returns an error if no project is active, there is no edit to undo, or
    /// the updated project cannot be saved.
    pub fn undo(&mut self) -> Result<Project, ProjectError> {
        let active = self.active.as_mut().ok_or_else(no_active_project)?;
        let mut project = active
            .undo
            .last()
            .cloned()
            .ok_or_else(|| ProjectError::edit("no timeline edit to undo"))?;
        let revision = next_revision(self.revision)?;
        // An undone addition must not make its identifier reusable.
        project.next_clip_id = active.project.next_clip_id;
        project.next_track_id = active.project.next_track_id;
        project.next_title_id = active.project.next_title_id;
        project.next_transition_id = active.project.next_transition_id;
        write_project(&active.path, &project, SaveMode::Replace)?;
        let previous = std::mem::replace(&mut active.project, project.clone());
        active.redo.push(previous);
        active.undo.pop();
        self.revision = revision;
        Ok(project)
    }

    /// Reapplies the most recently undone edit, preserving allocated identifiers.
    pub fn redo(&mut self) -> Result<Project, ProjectError> {
        let active = self.active.as_mut().ok_or_else(no_active_project)?;
        let mut project = active
            .redo
            .last()
            .cloned()
            .ok_or_else(|| ProjectError::edit("no timeline edit to redo"))?;
        let revision = next_revision(self.revision)?;
        project.next_clip_id = active.project.next_clip_id;
        project.next_track_id = active.project.next_track_id;
        project.next_title_id = active.project.next_title_id;
        project.next_transition_id = active.project.next_transition_id;
        write_project(&active.path, &project, SaveMode::Replace)?;
        let previous = std::mem::replace(&mut active.project, project.clone());
        active.undo.push(previous);
        active.redo.pop();
        self.revision = revision;
        Ok(project)
    }

    /// Reports whether an undo/redo operation is available in this session.
    pub fn history_availability(&self) -> (bool, bool) {
        self.active.as_ref().map_or((false, false), |active| {
            (!active.undo.is_empty(), !active.redo.is_empty())
        })
    }

    /// Returns the active snapshot revision for this editor process.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The revision at which the active document was activated or replaced.
    pub(crate) fn activation_revision(&self) -> Option<u64> {
        self.active
            .as_ref()
            .map(|active| active.activation_revision)
    }

    /// Returns the path of the project that is currently active.
    pub(crate) fn active_path(&self) -> Option<&Path> {
        self.active.as_ref().map(|active| active.path.as_path())
    }

    /// Returns a snapshot of the active project and its timeline.
    ///
    /// # Errors
    ///
    /// Returns an error if no project is active.
    pub fn timeline(&self) -> Result<Project, ProjectError> {
        self.active
            .as_ref()
            .map(|active| active.project.clone())
            .ok_or_else(no_active_project)
    }

    fn apply_edit(
        &mut self,
        edit: impl FnOnce(&mut Project) -> Result<(), ProjectError>,
    ) -> Result<Project, ProjectError> {
        let active = self.active.as_mut().ok_or_else(no_active_project)?;
        let mut project = active.project.clone();
        edit(&mut project)?;
        if project == active.project {
            return Ok(project);
        }
        project.normalize_edit()?;
        let revision = next_revision(self.revision)?;
        write_project(&active.path, &project, SaveMode::Replace)?;
        let previous = std::mem::replace(&mut active.project, project.clone());
        active.undo.push(previous);
        active.redo.clear();
        self.revision = revision;
        Ok(project)
    }

    fn activate(&mut self, path: PathBuf, project: Project, lock: File) -> Project {
        self.active = Some(ActiveProject {
            path,
            activation_revision: self.revision,
            project: project.clone(),
            lock,
            undo: Vec::new(),
            redo: Vec::new(),
        });
        project
    }
}

impl Project {
    fn with_primary_track(clips: Vec<Clip>, next_clip_id: u64) -> Self {
        Self {
            version: PROJECT_VERSION,
            settings: RenderSettings::default(),
            tracks: vec![Track {
                id: PRIMARY_TRACK_ID,
                kind: TrackKind::Video,
                layout: TrackLayout::Ripple,
                muted: false,
            }],
            clips,
            titles: Vec::new(),
            transitions: Vec::new(),
            next_clip_id,
            next_track_id: PRIMARY_TRACK_ID + 1,
            next_title_id: 1,
            next_transition_id: 1,
        }
    }

    fn validate(&self) -> Result<(), ProjectError> {
        self.settings
            .validate()
            .map_err(|error| ProjectError::edit("invalid render settings").caused_by(error))?;
        self.validate_clips_and_titles()?;
        let starts = self.resolve_transition_starts()?;
        for (transition, start_ms) in self.transitions.iter().zip(starts) {
            if transition.start_ms != start_ms {
                return Err(ProjectError::edit(format!(
                    "transition {}: expected start at {start_ms} ms",
                    transition.id
                )));
            }
        }
        Ok(())
    }

    fn validate_clips_and_titles(&self) -> Result<(), ProjectError> {
        let tracks = self.track_order();
        if tracks.len() != self.tracks.len()
            || self
                .tracks
                .iter()
                .any(|track| track.id == 0 || track.id >= self.next_track_id)
        {
            return Err(ProjectError::edit("invalid or duplicate track identifier"));
        }
        if !self
            .tracks
            .iter()
            .any(|track| track.id == PRIMARY_TRACK_ID && track.kind == TrackKind::Video)
        {
            return Err(ProjectError::edit("missing default video track"));
        }
        if self.next_clip_id == 0 {
            return Err(ProjectError::edit("invalid next clip identifier"));
        }

        let mut previous_track = None;
        let mut end_ms = 0;
        let mut ids = HashSet::new();
        for clip in &self.clips {
            if clip.gain_percent > 200 {
                return Err(ProjectError::edit(format!(
                    "clip {} gain must be between 0 and 200 percent",
                    clip.id
                )));
            }
            if clip.id == 0 || clip.id >= self.next_clip_id || !ids.insert(clip.id) {
                return Err(ProjectError::edit(format!(
                    "invalid or duplicate clip identifier {}",
                    clip.id
                )));
            }
            if !clip.path.is_absolute()
                || range_duration(
                    clip.source_in_ms,
                    clip.source_out_ms,
                    clip.media_duration_ms,
                ) != Some(clip.duration_ms)
            {
                return Err(ProjectError::edit(format!(
                    "clip {} has an invalid source path, range, or duration",
                    clip.id
                )));
            }
            let track = tracks.get(&clip.track_id).copied().ok_or_else(|| {
                ProjectError::edit(format!(
                    "clip {} references unknown track {}",
                    clip.id, clip.track_id
                ))
            })?;
            if previous_track.is_some_and(|previous| previous > track) {
                return Err(ProjectError::edit("clips are out of track order"));
            }
            if previous_track != Some(track) {
                previous_track = Some(track);
                end_ms = 0;
            }
            if clip.start_ms < end_ms {
                return Err(ProjectError::edit(format!(
                    "clip {} overlaps another clip or is out of order on track {}",
                    clip.id, clip.track_id
                )));
            }
            if self.tracks[track].layout == TrackLayout::Ripple && clip.start_ms != end_ms {
                return Err(ProjectError::edit(format!(
                    "clip {} leaves a gap on ripple track {}",
                    clip.id, clip.track_id
                )));
            }
            end_ms = clip_end(clip.start_ms, clip.duration_ms)?;
        }
        self.validate_titles()
    }

    fn validate_titles(&self) -> Result<(), ProjectError> {
        if self.next_title_id == 0 {
            return Err(ProjectError::edit("invalid next title identifier"));
        }
        let mut ids = HashSet::new();
        for title in &self.titles {
            if title.id == 0 || title.id >= self.next_title_id || !ids.insert(title.id) {
                return Err(ProjectError::edit(format!(
                    "invalid or duplicate title identifier {}",
                    title.id
                )));
            }
            title
                .spec
                .validate()
                .map_err(|error| ProjectError::edit(format!("title {}: {error}", title.id)))?;
        }
        Ok(())
    }

    fn title_index(&self, title_id: u64) -> Result<usize, ProjectError> {
        self.titles
            .iter()
            .position(|title| title.id == title_id)
            .ok_or_else(|| ProjectError::edit(format!("title {title_id} does not exist")))
    }

    fn transition_index(&self, transition_id: u64) -> Result<usize, ProjectError> {
        self.transitions
            .iter()
            .position(|transition| transition.id == transition_id)
            .ok_or_else(|| ProjectError::edit(format!("transition {transition_id} does not exist")))
    }

    fn resolve_transition_starts(&self) -> Result<Vec<u64>, ProjectError> {
        if self.next_transition_id == 0 {
            return Err(ProjectError::edit("invalid next transition identifier"));
        }
        if self.transitions.is_empty() {
            return Ok(Vec::new());
        }

        let clips: HashMap<_, _> = self.clips.iter().map(|clip| (clip.id, clip)).collect();
        let mut ids = HashSet::new();
        let mut windows = Vec::with_capacity(self.transitions.len());
        let mut starts = Vec::with_capacity(self.transitions.len());
        for transition in &self.transitions {
            let id = transition.id;
            if id == 0 || id >= self.next_transition_id || !ids.insert(id) {
                return Err(ProjectError::edit(format!(
                    "invalid or duplicate transition identifier {id}"
                )));
            }
            let window = transition_window(transition, &clips)?;
            windows.push(window);
            starts.push(window.start_ms);
        }

        // Group windows by track so adjacent sorted intervals can detect any overlap.
        windows.sort_unstable_by_key(|window| (window.track_id, window.start_ms, window.id));
        for pair in windows.windows(2) {
            let prior = &pair[0];
            let next = &pair[1];
            if prior.track_id == next.track_id && next.start_ms < prior.end_ms {
                return Err(ProjectError::edit(format!(
                    "transition {} overlaps transition {} on track {}",
                    next.id, prior.id, next.track_id
                )));
            }
        }
        Ok(starts)
    }

    fn insert_clip(
        &mut self,
        path: PathBuf,
        track_id: u64,
        start_ms: u64,
        media_duration_ms: u64,
    ) -> Result<(), ProjectError> {
        let id = self.next_clip_id;
        self.next_clip_id = next_id(id)?;
        self.clips.push(Clip {
            id,
            track_id,
            path,
            start_ms,
            duration_ms: media_duration_ms,
            source_in_ms: 0,
            source_out_ms: media_duration_ms,
            media_duration_ms,
            gain_percent: unity_gain(),
            muted: false,
        });
        Ok(())
    }

    /// Validate a proposed transition without mutating a live document or allocating a saved ID.
    pub fn preview_add_transition(
        &self,
        kind: TransitionKind,
        duration_ms: u64,
    ) -> Result<Self, ProjectError> {
        let mut candidate = self.clone();
        candidate.insert_transition(kind, duration_ms)?;
        candidate.normalize_edit()?;
        Ok(candidate)
    }

    fn insert_transition(
        &mut self,
        kind: TransitionKind,
        duration_ms: u64,
    ) -> Result<(), ProjectError> {
        let id = self.next_transition_id;
        self.next_transition_id = id
            .checked_add(1)
            .ok_or_else(|| ProjectError::edit("transition identifier overflow"))?;
        self.transitions.push(Transition {
            id,
            start_ms: 0,
            duration_ms,
            kind,
        });
        Ok(())
    }

    /// Computes a move using the same placement and transition validation as a committed edit.
    pub fn preview_move_clip(
        &self,
        clip_id: u64,
        track_id: u64,
        start_ms: u64,
    ) -> Result<Self, ProjectError> {
        let mut candidate = self.clone();
        candidate.move_clip(clip_id, track_id, start_ms)?;
        candidate.normalize_edit()?;
        Ok(candidate)
    }

    fn move_clip(
        &mut self,
        clip_id: u64,
        track_id: u64,
        start_ms: u64,
    ) -> Result<(), ProjectError> {
        let index = self.clip_index(clip_id)?;
        let clip = &self.clips[index];
        if clip.track_id == track_id && clip.start_ms == start_ms {
            return Ok(());
        }
        let source_track = self.track_index(clip.track_id)?;
        let destination_track = self.track_index(track_id)?;
        self.tracks[source_track].layout = TrackLayout::Positioned;
        self.tracks[destination_track].layout = TrackLayout::Positioned;
        self.clips[index].track_id = track_id;
        self.clips[index].start_ms = start_ms;
        Ok(())
    }

    /// Computes the exact candidate timeline for an edge drag, without writing anything.
    /// The same operation is applied by the editing backend on commit.
    pub fn preview_trim_edge(
        &self,
        clip_id: u64,
        edge: ClipEdge,
        time_ms: u64,
    ) -> Result<Self, ProjectError> {
        let mut project = self.clone();
        project.trim_edge(clip_id, edge, time_ms)?;
        project.normalize_edit()?;
        Ok(project)
    }

    fn trim_edge(
        &mut self,
        clip_id: u64,
        edge: ClipEdge,
        time_ms: u64,
    ) -> Result<(), ProjectError> {
        let index = self.clip_index(clip_id)?;
        let clip = &self.clips[index];
        let start = clip.start_ms;
        let end = start + clip.duration_ms;
        let track = self.track_index(clip.track_id)?;
        let (lower, upper, original) = match edge {
            ClipEdge::Start => {
                let previous_end = self
                    .clips
                    .iter()
                    .filter(|other| {
                        other.track_id == clip.track_id
                            && other.id != clip_id
                            && other.start_ms < start
                    })
                    .map(|other| other.start_ms + other.duration_ms)
                    .max()
                    .unwrap_or(0);
                (
                    previous_end.max(start.saturating_sub(clip.source_in_ms)),
                    end - 1,
                    start,
                )
            }
            ClipEdge::End => {
                let next_start = self
                    .clips
                    .iter()
                    .filter(|other| {
                        other.track_id == clip.track_id
                            && other.id != clip_id
                            && other.start_ms >= end
                    })
                    .map(|other| other.start_ms)
                    .min()
                    .unwrap_or(u64::MAX);
                (
                    start + 1,
                    next_start
                        .min(start.saturating_add(clip.media_duration_ms - clip.source_in_ms)),
                    end,
                )
            }
        };
        if time_ms == original {
            return Ok(());
        }
        // Snap to the first whole millisecond at or after the nearest output frame.
        // Source and collision bounds take priority if they are off the frame grid.
        let fps = u128::from(self.settings.fps);
        let frame = (u128::from(time_ms) * fps + 500) / 1_000;
        let snapped = (frame * 1_000).div_ceil(fps).min(u128::from(u64::MAX)) as u64;
        let target = snapped.clamp(lower, upper);
        if target == original {
            return Ok(());
        }
        let clip = &mut self.clips[index];
        match edge {
            ClipEdge::Start => {
                clip.source_in_ms = if target >= start {
                    clip.source_in_ms + (target - start)
                } else {
                    clip.source_in_ms - (start - target)
                };
                clip.start_ms = target;
                clip.duration_ms = end - target;
            }
            ClipEdge::End => {
                clip.duration_ms = target - start;
                clip.source_out_ms = clip.source_in_ms + clip.duration_ms;
            }
        }
        self.tracks[track].layout = TrackLayout::Positioned;
        Ok(())
    }

    fn normalize_edit(&mut self) -> Result<(), ProjectError> {
        self.sort_clips();
        self.validate_clips_and_titles()?;
        let starts = self.resolve_transition_starts()?;
        for (transition, start_ms) in self.transitions.iter_mut().zip(starts) {
            transition.start_ms = start_ms;
        }
        Ok(())
    }

    fn trim(
        &mut self,
        clip_id: u64,
        source_in_ms: u64,
        source_out_ms: u64,
    ) -> Result<(), ProjectError> {
        let index = self.clip_index(clip_id)?;
        let track_id = self.clips[index].track_id;
        let track = self.track_index(track_id)?;
        let clip = &mut self.clips[index];
        let duration_ms = range_duration(source_in_ms, source_out_ms, clip.media_duration_ms)
            .ok_or_else(|| {
                ProjectError::edit(format!(
                    "clip {clip_id}: expected a source range with start < end within 0..={} ms",
                    clip.media_duration_ms
                ))
            })?;
        clip.source_in_ms = source_in_ms;
        clip.source_out_ms = source_out_ms;
        clip.duration_ms = duration_ms;
        if self.tracks[track].layout == TrackLayout::Ripple {
            self.reflow(track_id)?;
        }
        Ok(())
    }

    fn reorder(&mut self, clip_id: u64, to_index: usize) -> Result<(), ProjectError> {
        let from_index = self.clip_index(clip_id)?;
        let track_id = self.clips[from_index].track_id;
        let track = self.track_index(track_id)?;
        if self.tracks[track].layout != TrackLayout::Ripple {
            return Err(ProjectError::edit(format!(
                "track {track_id} uses explicit placement; use move instead"
            )));
        }
        let before = self.clips[..from_index]
            .iter()
            .rev()
            .take_while(|clip| clip.track_id == track_id)
            .count();
        let after = self.clips[from_index + 1..]
            .iter()
            .take_while(|clip| clip.track_id == track_id)
            .count();
        if to_index >= before + 1 + after {
            return Err(ProjectError::edit(format!(
                "invalid timeline index {to_index} on track {track_id}"
            )));
        }
        let clip = self.clips.remove(from_index);
        self.clips.insert(from_index - before + to_index, clip);
        self.reflow(track_id)
    }

    fn clip_index(&self, clip_id: u64) -> Result<usize, ProjectError> {
        self.clips
            .iter()
            .position(|clip| clip.id == clip_id)
            .ok_or_else(|| ProjectError::edit(format!("clip {clip_id} does not exist")))
    }

    fn track_index(&self, track_id: u64) -> Result<usize, ProjectError> {
        self.tracks
            .iter()
            .position(|track| track.id == track_id)
            .ok_or_else(|| ProjectError::edit(format!("track {track_id} does not exist")))
    }

    fn track_end(&self, track_id: u64) -> Result<u64, ProjectError> {
        self.clips
            .iter()
            .rev()
            .find(|clip| clip.track_id == track_id)
            .map_or(Ok(0), |clip| clip_end(clip.start_ms, clip.duration_ms))
    }

    fn track_order(&self) -> HashMap<u64, usize> {
        self.tracks
            .iter()
            .enumerate()
            .map(|(index, track)| (track.id, index))
            .collect()
    }

    fn sort_clips(&mut self) {
        let tracks = self.track_order();
        self.clips
            .sort_by_key(|clip| (tracks.get(&clip.track_id).copied(), clip.start_ms));
    }

    fn reflow(&mut self, track_id: u64) -> Result<(), ProjectError> {
        let mut start_ms = 0;
        for clip in self
            .clips
            .iter_mut()
            .filter(|clip| clip.track_id == track_id)
        {
            clip.start_ms = start_ms;
            start_ms = clip_end(start_ms, clip.duration_ms)?;
        }
        Ok(())
    }
}

impl ActiveProject {
    fn owns_lock(&self, path: &Path) -> bool {
        if self.path == path {
            return true;
        }
        // On a case-insensitive filesystem, differently spelled paths may use
        // the same sidecar even after canonicalization.
        match (
            self.lock.metadata(),
            fs::symlink_metadata(path.with_added_extension(LOCK_EXTENSION)),
        ) {
            (Ok(active), Ok(target)) => {
                (active.dev(), active.ino()) == (target.dev(), target.ino())
            }
            _ => false,
        }
    }
}

fn no_active_project() -> ProjectError {
    ProjectError {
        code: -32001,
        message: "no active project; create or open a project first".into(),
        cause: None,
    }
}

fn require_project_path(path: &Path) -> Result<(), ProjectError> {
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case(LOCK_EXTENSION))
    {
        return Err(ProjectError::project(format!(
            "{} is reserved for AVE project locks",
            path.display()
        )));
    }
    Ok(())
}

fn project_exists(path: &Path) -> ProjectError {
    ProjectError::project("project path already exists").at(path, "create")
}

fn next_id(id: u64) -> Result<u64, ProjectError> {
    id.checked_add(1)
        .ok_or_else(|| ProjectError::project("clip identifier overflow"))
}

fn next_track_id(id: u64) -> Result<u64, ProjectError> {
    id.checked_add(1)
        .ok_or_else(|| ProjectError::project("track identifier overflow"))
}

fn next_revision(revision: u64) -> Result<u64, ProjectError> {
    revision
        .checked_add(1)
        .ok_or_else(|| ProjectError::project("timeline revision overflow"))
}

fn range_duration(source_in_ms: u64, source_out_ms: u64, media_duration_ms: u64) -> Option<u64> {
    if source_out_ms > media_duration_ms || source_in_ms >= source_out_ms {
        return None;
    }
    Some(source_out_ms - source_in_ms)
}

fn clip_end(start_ms: u64, duration_ms: u64) -> Result<u64, ProjectError> {
    start_ms
        .checked_add(duration_ms)
        .ok_or_else(|| ProjectError::edit("timeline duration overflow"))
}

#[derive(Clone, Copy)]
struct TransitionWindow {
    id: u64,
    track_id: u64,
    start_ms: u64,
    end_ms: u64,
}

fn transition_window(
    transition: &Transition,
    clips: &HashMap<u64, &Clip>,
) -> Result<TransitionWindow, ProjectError> {
    let id = transition.id;
    let duration = transition.duration_ms;
    let error = |message| ProjectError::edit(format!("transition {id}: {message}"));
    let clip = |clip_id| {
        clips.get(&clip_id).copied().ok_or_else(|| {
            ProjectError::edit(format!("transition {id}: clip {clip_id} does not exist"))
        })
    };
    if duration == 0 {
        return Err(error("duration must be at least one millisecond"));
    }

    let (track_id, start_ms) = match transition.kind {
        TransitionKind::FadeIn { clip_id } => {
            let clip = clip(clip_id)?;
            if duration > clip.duration_ms {
                return Err(error("fade exceeds the clip duration"));
            }
            (clip.track_id, clip.start_ms)
        }
        TransitionKind::FadeOut { clip_id } => {
            let clip = clip(clip_id)?;
            if duration > clip.duration_ms {
                return Err(error("fade exceeds the clip duration"));
            }
            (
                clip.track_id,
                clip_end(clip.start_ms, clip.duration_ms)? - duration,
            )
        }
        TransitionKind::CrossDissolve {
            from_clip_id,
            to_clip_id,
        } => {
            let from = clip(from_clip_id)?;
            let to = clip(to_clip_id)?;
            let cut_ms = clip_end(from.start_ms, from.duration_ms)?;
            if from.track_id != to.track_id || cut_ms != to.start_ms {
                return Err(error(
                    "dissolve requires adjacent clips on the same track with no gap",
                ));
            }
            let before = duration / 2;
            let after = duration - before;
            if before > from.duration_ms || after > to.duration_ms {
                return Err(error(
                    "dissolve exceeds the selected clip ranges on either side of the cut",
                ));
            }
            if after > from.media_duration_ms - from.source_out_ms || before > to.source_in_ms {
                return Err(error(
                    "dissolve needs unused source after the outgoing trim and before the incoming trim",
                ));
            }
            (from.track_id, cut_ms - before)
        }
    };
    Ok(TransitionWindow {
        id,
        track_id,
        start_ms,
        end_ms: clip_end(start_ms, duration)?,
    })
}

fn lock_project(path: &Path) -> Result<File, ProjectError> {
    let lock_path = path.with_added_extension(LOCK_EXTENSION);
    let io_error = |error: io::Error| {
        ProjectError::project("cannot open project lock")
            .at(&lock_path, "lock")
            .caused_by(error)
    };
    match fs::symlink_metadata(&lock_path) {
        Ok(metadata) if !metadata.is_file() => {
            return Err(
                ProjectError::project("expected a regular lock file").at(&lock_path, "lock")
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error)),
    }

    // Keep the sidecar in place when the lock is released. Replacing it could let
    // different servers lock different inodes while editing the same project.
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(io_error)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => {
            Err(ProjectError::project("project is active on another server").at(path, "lock"))
        }
        Err(TryLockError::Error(error)) => Err(io_error(error)),
    }
}

fn read_project(path: &Path) -> Result<Project, ProjectError> {
    let io_error = |error| {
        ProjectError::project("cannot read project")
            .at(path, "open")
            .caused_by(error)
    };
    if !fs::metadata(path).map_err(io_error)?.is_file() {
        return Err(ProjectError::project("expected a regular project file").at(path, "open"));
    }
    let file = File::open(path).map_err(io_error)?;
    let json_error = |error: serde_json::Error| {
        ProjectError::project("invalid project JSON")
            .at(path, "open")
            .caused_by(error)
    };
    let mut document: serde_json::Value =
        serde_json::from_reader(io::BufReader::new(file)).map_err(json_error)?;
    let version = document.get("version").and_then(serde_json::Value::as_u64);
    // Older schemas have no audio properties, including in unknown extension fields.
    if matches!(version, Some(1..=6)) {
        if let Some(tracks) = document
            .get_mut("tracks")
            .and_then(serde_json::Value::as_array_mut)
        {
            for track in tracks
                .iter_mut()
                .filter_map(serde_json::Value::as_object_mut)
            {
                track.remove("muted");
            }
        }
        if let Some(clips) = document
            .get_mut("clips")
            .and_then(serde_json::Value::as_array_mut)
        {
            for clip in clips
                .iter_mut()
                .filter_map(serde_json::Value::as_object_mut)
            {
                clip.remove("gain_percent");
                clip.remove("muted");
            }
        }
    }
    let project = match version {
        Some(1) => serde_json::from_value::<LegacyProject>(document)
            .map_err(json_error)?
            .upgrade()
            .map_err(|error| error.at(path, "open"))?,
        Some(2) => serde_json::from_value::<VersionTwoProject>(document)
            .map_err(json_error)?
            .upgrade(),
        Some(3) => serde_json::from_value::<VersionThreeProject>(document)
            .map_err(json_error)?
            .upgrade(),
        Some(4) => serde_json::from_value::<VersionFourProject>(document)
            .map_err(json_error)?
            .upgrade(),
        Some(5) => serde_json::from_value::<VersionFiveProject>(document)
            .map_err(json_error)?
            .upgrade(),
        Some(6) => {
            let mut project: Project = serde_json::from_value(document).map_err(json_error)?;
            project.version = PROJECT_VERSION;
            project
        }
        Some(version) if version == u64::from(PROJECT_VERSION) => {
            serde_json::from_value(document).map_err(json_error)?
        }
        Some(version) => {
            return Err(
                ProjectError::project(format!("unsupported project version {version}"))
                    .at(path, "open"),
            );
        }
        None => return Err(ProjectError::project("expected a project version").at(path, "open")),
    };
    project.validate().map_err(|error| {
        ProjectError::project("invalid project timeline")
            .at(path, "open")
            .caused_by(error)
    })?;
    Ok(project)
}

#[derive(Deserialize)]
struct LegacyProject {
    clips: Vec<LegacyClip>,
}

#[derive(Deserialize)]
struct LegacyClip {
    id: u64,
    path: PathBuf,
    start_ms: u64,
    duration_ms: u64,
}

impl LegacyProject {
    fn upgrade(self) -> Result<Project, ProjectError> {
        let mut next_clip_id = 1;
        let mut clips = Vec::with_capacity(self.clips.len());
        for clip in self.clips {
            if clip.id != next_clip_id {
                return Err(ProjectError::project(format!(
                    "invalid legacy clip identifier {}",
                    clip.id
                )));
            }
            next_clip_id = next_id(clip.id)?;
            clips.push(Clip {
                id: clip.id,
                track_id: PRIMARY_TRACK_ID,
                path: clip.path,
                start_ms: clip.start_ms,
                duration_ms: clip.duration_ms,
                source_in_ms: 0,
                source_out_ms: clip.duration_ms,
                media_duration_ms: clip.duration_ms,
                gain_percent: unity_gain(),
                muted: false,
            });
        }
        Ok(Project::with_primary_track(clips, next_clip_id))
    }
}

#[derive(Deserialize)]
struct VersionTwoProject {
    clips: Vec<VersionTwoClip>,
    next_clip_id: u64,
}

#[derive(Deserialize)]
struct VersionTwoClip {
    #[serde(flatten)]
    placement: LegacyClip,
    source_in_ms: u64,
    source_out_ms: u64,
    media_duration_ms: u64,
}

impl VersionTwoProject {
    fn upgrade(self) -> Project {
        let clips = self
            .clips
            .into_iter()
            .map(|clip| Clip {
                id: clip.placement.id,
                track_id: PRIMARY_TRACK_ID,
                path: clip.placement.path,
                start_ms: clip.placement.start_ms,
                duration_ms: clip.placement.duration_ms,
                source_in_ms: clip.source_in_ms,
                source_out_ms: clip.source_out_ms,
                media_duration_ms: clip.media_duration_ms,
                gain_percent: unity_gain(),
                muted: false,
            })
            .collect();
        Project::with_primary_track(clips, self.next_clip_id)
    }
}

#[derive(Deserialize)]
struct VersionThreeProject {
    tracks: Vec<Track>,
    clips: Vec<Clip>,
    next_clip_id: u64,
    next_track_id: u64,
}

impl VersionThreeProject {
    fn upgrade(self) -> Project {
        Project {
            version: PROJECT_VERSION,
            settings: RenderSettings::default(),
            tracks: self.tracks,
            clips: self.clips,
            titles: Vec::new(),
            transitions: Vec::new(),
            next_clip_id: self.next_clip_id,
            next_track_id: self.next_track_id,
            next_title_id: 1,
            next_transition_id: 1,
        }
    }
}

#[derive(Deserialize)]
struct VersionFourProject {
    #[serde(flatten)]
    timeline: VersionThreeProject,
    titles: Vec<Title>,
    next_title_id: u64,
}

impl VersionFourProject {
    fn upgrade(self) -> Project {
        let mut project = self.timeline.upgrade();
        project.titles = self.titles;
        project.next_title_id = self.next_title_id;
        project
    }
}

#[derive(Deserialize)]
struct VersionFiveProject {
    #[serde(flatten)]
    timeline: VersionFourProject,
    transitions: Vec<Transition>,
    next_transition_id: u64,
}

impl VersionFiveProject {
    fn upgrade(self) -> Project {
        let mut project = self.timeline.upgrade();
        project.transitions = self.transitions;
        project.next_transition_id = self.next_transition_id;
        project
    }
}

fn new_project_path(path: &Path, operation: &str) -> Result<PathBuf, ProjectError> {
    let name = path
        .file_name()
        .ok_or_else(|| ProjectError::project("expected a project filename").at(path, operation))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let parent = parent.unwrap_or_else(|| Path::new("."));
    let parent = parent.canonicalize().map_err(|error| {
        ProjectError::project("cannot resolve project directory")
            .at(path, operation)
            .caused_by(error)
    })?;
    let path = parent.join(name);
    require_project_path(&path)?;
    if fs::symlink_metadata(&path).is_ok() {
        return Err(project_exists(&path));
    }
    Ok(path)
}

enum SaveMode {
    Create,
    Replace,
}

fn write_project(path: &Path, project: &Project, mode: SaveMode) -> Result<(), ProjectError> {
    let parent = path
        .parent()
        .ok_or_else(|| ProjectError::project("expected a project directory").at(path, "save"))?;
    let io_error = |error: io::Error| {
        ProjectError::project("cannot save project")
            .at(path, "save")
            .caused_by(error)
    };
    let mut file = NamedTempFile::new_in(parent).map_err(io_error)?;
    serde_json::to_writer_pretty(&mut file, project).map_err(|error| {
        ProjectError::project("cannot serialize project")
            .at(path, "save")
            .caused_by(error)
    })?;
    file.as_file().sync_all().map_err(io_error)?;

    match mode {
        SaveMode::Create => file.persist_noclobber(path).map_err(|error| {
            if error.error.kind() == io::ErrorKind::AlreadyExists {
                project_exists(path)
            } else {
                io_error(error.error)
            }
        })?,
        SaveMode::Replace => file.persist(path).map_err(|error| io_error(error.error))?,
    };
    Ok(())
}

#[derive(Deserialize)]
struct ProbeOutput {
    streams: Vec<ProbeStream>,
    format: ProbeFormat,
}

#[derive(Deserialize)]
struct ProbeStream {
    codec_type: Option<String>,
    #[serde(default)]
    disposition: ProbeDisposition,
}

#[derive(Default, Deserialize)]
struct ProbeDisposition {
    #[serde(default)]
    attached_pic: u8,
}

#[derive(Deserialize)]
struct ProbeFormat {
    duration: Option<String>,
}

pub(crate) fn validate_import_paths(paths: &[PathBuf]) -> Result<(), ProjectError> {
    if !(1..=MAX_IMPORT_PATHS).contains(&paths.len()) {
        return Err(ProjectError::edit(format!(
            "expected between 1 and {MAX_IMPORT_PATHS} media paths"
        )));
    }
    if paths.iter().any(|path| !path.is_absolute()) {
        return Err(ProjectError::edit("expected absolute media paths"));
    }
    let encoded = serde_json::to_vec(paths)
        .map_err(|error| ProjectError::edit("media paths must be UTF-8").caused_by(error))?;
    if encoded.len() > MAX_IMPORT_PATH_BYTES {
        return Err(ProjectError::edit(
            "media paths exceed the 48 KiB batch limit",
        ));
    }
    Ok(())
}

fn read_source(path: &Path) -> Result<(PathBuf, u64), ProjectError> {
    let path = resolve_source(path)?;
    // Keep the legacy single-file import contract, including its original
    // permissive treatment of video-only sources on audio tracks.
    let info = probe_media(&path, Instant::now() + PROBE_TIMEOUT, false)?;
    Ok((info.path, info.duration_ms))
}

pub(crate) fn resolve_source(path: &Path) -> Result<PathBuf, ProjectError> {
    let path = path.canonicalize().map_err(|error| {
        ProjectError::media(path, "cannot resolve source path").caused_by(error)
    })?;
    let metadata = fs::metadata(&path).map_err(|error| {
        ProjectError::media(&path, "cannot read source metadata").caused_by(error)
    })?;
    if !metadata.is_file() {
        return Err(ProjectError::media(&path, "expected a regular file"));
    }
    if path.to_str().is_none() {
        return Err(ProjectError::media(&path, "source path must be UTF-8"));
    }
    Ok(path)
}

fn probe_media(
    path: &Path,
    batch_deadline: Instant,
    strict: bool,
) -> Result<MediaInfo, ProjectError> {
    let started = Instant::now();
    let deadline = batch_deadline.min(started + PROBE_TIMEOUT);
    let timed_out = || {
        ProjectError::media(
            path,
            "media probe timed out (per-file or total batch deadline)",
        )
    };
    if deadline <= started {
        return Err(timed_out());
    }
    let io_error =
        |error| ProjectError::media(path, "cannot capture ffprobe output").caused_by(error);
    // Files let FFprobe write both streams without blocking on undrained pipes while we wait.
    let mut stdout = tempfile::tempfile().map_err(io_error)?;
    let mut stderr = tempfile::tempfile().map_err(io_error)?;
    let mut probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-show_entries",
            "stream=codec_type:stream_disposition=attached_pic:format=duration",
            "-of",
            "json",
            "-i",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(stdout.try_clone().map_err(io_error)?)
        .stderr(stderr.try_clone().map_err(io_error)?)
        .spawn()
        .map_err(|error| ProjectError::media(path, "cannot launch ffprobe").caused_by(error))?;

    let status = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let result = (|| {
            if remaining.is_zero() {
                return Err(timed_out());
            }
            if stdout.metadata().map_err(io_error)?.len() > PROBE_OUTPUT_LIMIT
                || stderr.metadata().map_err(io_error)?.len() > PROBE_OUTPUT_LIMIT
            {
                return Err(ProjectError::media(
                    path,
                    "ffprobe output exceeds the size limit",
                ));
            }
            probe.try_wait().map_err(|error| {
                ProjectError::media(path, "cannot wait for ffprobe").caused_by(error)
            })
        })();
        let result = match result {
            Ok(Some(status)) => break status,
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            let _ = probe.kill();
            let _ = probe.wait();
            return Err(error);
        }
        thread::sleep(PROBE_POLL_INTERVAL.min(remaining));
    };

    if stdout.metadata().map_err(io_error)?.len() > PROBE_OUTPUT_LIMIT
        || stderr.metadata().map_err(io_error)?.len() > PROBE_OUTPUT_LIMIT
    {
        return Err(ProjectError::media(
            path,
            "ffprobe output exceeds the size limit",
        ));
    }
    if !status.success() {
        let diagnostic = read_probe_output(&mut stderr).map_err(io_error)?;
        let diagnostic = String::from_utf8_lossy(&diagnostic);
        return Err(ProjectError::media(
            path,
            format_args!("ffprobe failed ({status}): {}", diagnostic.trim()),
        ));
    }

    let output = read_probe_output(&mut stdout).map_err(io_error)?;
    let probe: ProbeOutput = serde_json::from_slice(&output)
        .map_err(|error| ProjectError::media(path, "invalid ffprobe output").caused_by(error))?;
    let has_audio = probe
        .streams
        .iter()
        .any(|stream| stream.codec_type.as_deref() == Some("audio"));
    let has_video = probe.streams.iter().any(|stream| {
        stream.codec_type.as_deref() == Some("video")
            && (!strict || stream.disposition.attached_pic == 0)
    });
    if !has_audio && !has_video {
        return Err(ProjectError::media(path, "no audio or video stream found"));
    }

    let duration_ms = probe
        .format
        .duration
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|seconds| *seconds > 0.0)
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .and_then(|duration| u64::try_from(duration.as_millis().max(1)).ok());
    let duration_ms = duration_ms
        .ok_or_else(|| ProjectError::media(path, "no positive, finite duration found"))?;
    Ok(MediaInfo {
        path: path.to_owned(),
        duration_ms,
        has_audio,
        has_video,
    })
}

fn read_probe_output(file: &mut File) -> io::Result<Vec<u8>> {
    file.rewind()?;
    let mut output = Vec::new();
    file.take(PROBE_OUTPUT_LIMIT + 1).read_to_end(&mut output)?;
    if output.len() as u64 > PROBE_OUTPUT_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ffprobe output exceeds the size limit",
        ));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEGACY_PROJECT: &str = r#"{
        "version": 1,
        "clips": [
            {"id": 1, "path": "/first.mp4", "start_ms": 0, "duration_ms": 1000},
            {"id": 2, "path": "/second.mp4", "start_ms": 1000, "duration_ms": 500}
        ]
    }"#;

    #[test]
    fn project_version_selects_the_schema_even_when_fields_overlap() {
        let directory = tempfile::tempdir().expect("create test directory");
        let path = directory.path().join("project.ave");
        let v1_with_extra_fields = r#"{
            "version": 1,
            "next_clip_id": 99,
            "clips": [{
                "id": 1, "path": "/clip.mp4", "start_ms": 0, "duration_ms": 50,
                "source_in_ms": 100, "source_out_ms": 150, "media_duration_ms": 900
            }]
        }"#;
        fs::write(&path, v1_with_extra_fields).expect("write v1 with additional fields");
        let upgraded = read_project(&path).expect("read the v1 fields only");
        assert_eq!(upgraded.next_clip_id, 2);
        assert_eq!(upgraded.clips[0].source_in_ms, 0);
        assert_eq!(upgraded.clips[0].media_duration_ms, 50);

        let v2_missing_source_range = r#"{
            "version": 2, "next_clip_id": 2,
            "clips": [{ "id": 1, "path": "/clip.mp4", "start_ms": 0, "duration_ms": 50 }]
        }"#;
        fs::write(&path, v2_missing_source_range).expect("write incomplete v2 project");
        assert!(read_project(&path).is_err(), "v2 requires a source range");
    }

    #[test]
    fn version_two_migration_preserves_ids_and_trimmed_ranges() {
        let directory = tempfile::tempdir().expect("create test directory");
        let path = directory.path().join("v2.ave");
        let contents = r#"{
            "version": 2, "next_clip_id": 24,
            "clips": [{
                "id": 19, "path": "/missing-source.mp4", "start_ms": 0,
                "duration_ms": 50, "source_in_ms": 200, "source_out_ms": 250,
                "media_duration_ms": 500
            }]
        }"#;
        fs::write(&path, contents).expect("write v2 without local media");
        let mut editor = Editor::default();
        let project = editor
            .open(&path)
            .expect("migrate v2 without probing media");
        assert_eq!(project.version, PROJECT_VERSION);
        assert_eq!(project.next_clip_id, 24);
        assert_eq!(project.tracks[0].layout, TrackLayout::Ripple);
        assert_eq!(project.clips[0].track_id, PRIMARY_TRACK_ID);
        assert_eq!(project.clips[0].id, 19);
        assert_eq!(project.clips[0].source_in_ms, 200);
        assert_eq!(project.clips[0].source_out_ms, 250);
        assert_eq!(project.clips[0].media_duration_ms, 500);
        assert_eq!(fs::read_to_string(path).unwrap(), contents);
    }

    #[test]
    fn multitrack_moves_preserve_gaps_and_reject_same_track_overlap() {
        let directory = tempfile::tempdir().expect("create test directory");
        let path = directory.path().join("multitrack.ave");
        fs::write(&path, LEGACY_PROJECT).expect("write legacy project");
        let mut editor = Editor::default();
        editor.open(&path).expect("open project");

        let with_track = editor
            .add_track(TrackKind::Video)
            .expect("add overlay track");
        let overlay = with_track.tracks[1].id;
        let revision = editor.revision();
        assert_eq!(
            editor.move_clip(1, PRIMARY_TRACK_ID, 0).unwrap(),
            with_track
        );
        assert_eq!(editor.revision(), revision);

        let layered = editor
            .move_clip(1, overlay, 300)
            .expect("move clip above base");
        assert_eq!(layered.tracks[0].layout, TrackLayout::Positioned);
        assert_eq!(layered.clips[0].id, 2);
        assert_eq!(layered.clips[0].start_ms, 1000);
        assert_eq!(layered.clips[1].id, 1);
        assert_eq!(layered.clips[1].start_ms, 300);
        let trimmed = editor.trim(2, 50, 300).expect("trim a positioned clip");
        assert_eq!(trimmed.clips[0].start_ms, 1000);
        assert_eq!(trimmed.clips[0].duration_ms, 250);

        let revision = editor.revision();
        let overlap = editor
            .move_clip(2, overlay, 1000)
            .expect_err("same-track overlap");
        assert_eq!(overlap.rpc_code(), -32004);
        assert!(overlap.to_string().contains("overlaps"));
        assert_eq!(
            editor
                .reorder(2, 0)
                .expect_err("requires ripple")
                .rpc_code(),
            -32004
        );
        assert_eq!(
            editor
                .move_clip(2, overlay, u64::MAX)
                .expect_err("overflow")
                .rpc_code(),
            -32004
        );
        assert_eq!(editor.revision(), revision);
        assert_eq!(read_project(&path).unwrap(), trimmed);

        let reordered = editor
            .reorder_track(overlay, 0)
            .expect("lower overlay track");
        assert_eq!(reordered.clips[0].id, 1);
        assert_eq!(reordered.clips[0].start_ms, 300);
        assert_eq!(reordered.clips[1].id, 2);
        assert_eq!(editor.undo().unwrap(), trimmed);
        assert_eq!(editor.undo().unwrap(), layered);
        assert_eq!(editor.undo().unwrap(), with_track);
        assert_eq!(editor.undo().unwrap().tracks.len(), 1);
        drop(editor);

        let mut editor = Editor::default();
        editor.open(&path).expect("reopen after undo");
        let next = editor.add_track(TrackKind::Audio).expect("add audio track");
        assert!(next.tracks[1].id > overlay);
        assert_eq!(next.tracks[1].kind, TrackKind::Audio);
    }

    #[test]
    fn current_projects_reject_missing_and_invalid_track_references() {
        let directory = tempfile::tempdir().expect("create test directory");
        let path = directory.path().join("project.ave");
        fs::write(&path, LEGACY_PROJECT).expect("write legacy project");
        let mut editor = Editor::default();
        let project = editor.open(&path).expect("open project");
        let mut invalid = serde_json::to_value(project).unwrap();
        invalid["clips"][0]["track_id"] = serde_json::json!(99);
        fs::write(&path, invalid.to_string()).expect("write dangling track reference");
        assert_eq!(
            read_project(&path).expect_err("unknown track").rpc_code(),
            -32002
        );
        invalid["clips"][0]["track_id"] = serde_json::json!(PRIMARY_TRACK_ID);
        invalid.as_object_mut().unwrap().remove("tracks");
        fs::write(&path, invalid.to_string()).expect("write project without tracks");
        assert_eq!(
            read_project(&path).expect_err("missing tracks").rpc_code(),
            -32002
        );
    }

    #[test]
    fn version_three_upgrades_without_reordering_or_rewriting_the_project() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v3.ave");
        let contents = r#"{
            "version": 3, "next_clip_id": 21, "next_track_id": 12,
            "tracks": [
                {"id": 9, "kind": "audio", "layout": "positioned"},
                {"id": 1, "kind": "video", "layout": "ripple"}
            ],
            "clips": [{
                "id": 17, "track_id": 9, "path": "/missing-source.wav", "start_ms": 137,
                "duration_ms": 50, "source_in_ms": 200, "source_out_ms": 250,
                "media_duration_ms": 500
            }]
        }"#;
        fs::write(&path, contents).unwrap();
        let mut editor = Editor::default();
        let migrated = editor
            .open(&path)
            .expect("open existing multitrack project");
        assert_eq!(migrated.version, PROJECT_VERSION);
        assert_eq!(
            migrated
                .tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            [9, 1]
        );
        assert_eq!(migrated.clips[0].id, 17);
        assert_eq!(migrated.clips[0].track_id, 9);
        assert_eq!(migrated.clips[0].start_ms, 137);
        assert_eq!(migrated.clips[0].source_in_ms, 200);
        assert_eq!(migrated.next_clip_id, 21);
        assert_eq!(migrated.next_track_id, 12);
        assert!(migrated.titles.is_empty());
        assert_eq!(migrated.next_title_id, 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), contents);

        let titled = editor
            .add_title(TitleSpec {
                text: "On location".to_owned(),
                ..TitleSpec::default()
            })
            .unwrap();
        assert_eq!(titled.tracks, migrated.tracks);
        assert_eq!(titled.clips, migrated.clips);
        let stored: serde_json::Value =
            serde_json::from_reader(File::open(&path).unwrap()).unwrap();
        assert_eq!(stored["version"], PROJECT_VERSION);
        assert_eq!(stored["titles"][0]["text"], "On location");
        assert_eq!(stored["next_title_id"], 2);
        assert_eq!(read_project(&path).unwrap(), titled);
    }

    #[test]
    fn title_edits_are_atomic_and_undo_never_reuses_ids() {
        use crate::title::{Rgb, TitleBackground};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("titles.ave");
        let mut editor = Editor::default();
        editor.create(&path).unwrap();
        let original = TitleSpec {
            text: "Café: [test] 100%".to_owned(),
            ..TitleSpec::default()
        };
        let created = editor.add_title(original.clone()).unwrap();
        let title_id = created.titles[0].id;
        let saved = fs::read(&path).unwrap();
        let revision = editor.revision();
        let unchanged = editor.edit_title(title_id, TitlePatch::default()).unwrap();
        assert_eq!(unchanged, created);
        assert_eq!(
            editor
                .edit_title(
                    title_id,
                    TitlePatch {
                        duration_ms: Some(0),
                        ..TitlePatch::default()
                    }
                )
                .unwrap_err()
                .rpc_code(),
            -32004
        );
        assert_eq!(
            editor.remove_title(title_id + 1).unwrap_err().rpc_code(),
            -32004
        );
        assert_eq!(editor.revision(), revision);
        assert_eq!(fs::read(&path).unwrap(), saved);

        let background = TitleBackground::Solid(Rgb {
            r: 16,
            g: 24,
            b: 32,
        });
        let patched = editor
            .edit_title(
                title_id,
                TitlePatch {
                    background: Some(background),
                    x_percent: Some(18),
                    ..TitlePatch::default()
                },
            )
            .unwrap();
        assert_eq!(patched.titles[0].spec.text, original.text);
        assert_eq!(patched.titles[0].spec.background, background);
        assert_eq!(patched.titles[0].spec.x_percent, 18);
        assert!(editor.remove_title(title_id).unwrap().titles.is_empty());
        assert_eq!(editor.undo().unwrap(), patched);
        assert_eq!(editor.undo().unwrap(), created);
        assert!(editor.undo().unwrap().titles.is_empty());
        assert_eq!(editor.undo().unwrap_err().rpc_code(), -32004);
        drop(editor);

        let mut editor = Editor::default();
        editor.open(&path).expect("reopen after undo");
        let replacement = editor.add_title(original).unwrap();
        assert_eq!(replacement.titles[0].id, title_id + 1);
    }

    #[test]
    fn version_four_requires_and_validates_title_data() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v4.ave");
        let mut editor = Editor::default();
        let project = editor.create(&path).unwrap();
        let mut document = serde_json::to_value(project).unwrap();
        document["version"] = serde_json::json!(4);
        document.as_object_mut().unwrap().remove("titles");
        fs::write(&path, document.to_string()).unwrap();
        assert_eq!(read_project(&path).unwrap_err().rpc_code(), -32002);

        let titled = editor
            .add_title(TitleSpec {
                text: "Actual title".to_owned(),
                ..TitleSpec::default()
            })
            .unwrap();
        let mut document = serde_json::to_value(titled).unwrap();
        document["version"] = serde_json::json!(4);
        document["titles"][0]["x_percent"] = serde_json::json!(101);
        fs::write(&path, document.to_string()).unwrap();
        assert_eq!(read_project(&path).unwrap_err().rpc_code(), -32002);
    }

    #[test]
    fn version_four_migrates_titles_and_requires_current_transition_placement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("project.ave");
        fs::write(&path, LEGACY_PROJECT).unwrap();
        let mut editor = Editor::default();
        editor.open(&path).unwrap();
        let titled = editor
            .add_title(TitleSpec {
                text: "Existing title".to_owned(),
                ..TitleSpec::default()
            })
            .unwrap();
        drop(editor);

        let mut document = serde_json::to_value(&titled).unwrap();
        document["version"] = serde_json::json!(4);
        let fields = document.as_object_mut().unwrap();
        fields.remove("transitions");
        fields.remove("next_transition_id");
        let legacy_bytes = document.to_string();
        fs::write(&path, &legacy_bytes).unwrap();
        let mut editor = Editor::default();
        assert_eq!(editor.open(&path).unwrap(), titled);
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy_bytes);

        let edited = editor
            .add_transition(TransitionKind::FadeOut { clip_id: 2 }, 200)
            .unwrap();
        assert_eq!(edited.transitions[0].start_ms, 1300);
        assert_eq!(edited.titles, titled.titles);
        assert_eq!(read_project(&path).unwrap(), edited);

        let mut invalid = serde_json::to_value(&edited).unwrap();
        invalid["transitions"][0]["start_ms"] = serde_json::json!(1200);
        fs::write(&path, invalid.to_string()).unwrap();
        let error = read_project(&path).unwrap_err();
        assert_eq!(error.rpc_code(), -32002);
        assert!(
            error
                .source()
                .unwrap()
                .to_string()
                .contains("expected start")
        );

        let mut missing = serde_json::to_value(edited).unwrap();
        missing.as_object_mut().unwrap().remove("transitions");
        fs::write(&path, missing.to_string()).unwrap();
        assert_eq!(read_project(&path).unwrap_err().rpc_code(), -32002);
    }

    #[test]
    fn transitions_preserve_clips_and_reject_invalid_edits_atomically() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("project.ave");
        fs::write(&path, LEGACY_PROJECT).unwrap();
        let mut editor = Editor::default();
        editor.open(&path).unwrap();
        let dissolve = TransitionKind::CrossDissolve {
            from_clip_id: 1,
            to_clip_id: 2,
        };
        assert!(
            editor
                .timeline()
                .unwrap()
                .preview_add_transition(dissolve, 200)
                .is_err()
        );
        let no_handles = editor.add_transition(dissolve, 200).unwrap_err();
        assert!(no_handles.to_string().contains("unused source"));
        editor.trim(1, 100, 800).unwrap();
        let trimmed = editor.trim(2, 100, 500).unwrap();

        let before_preview = fs::read(&path).unwrap();
        let revision_before_preview = editor.revision();
        let proposed = trimmed.preview_add_transition(dissolve, 201).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before_preview);
        assert_eq!(editor.revision(), revision_before_preview);
        let dissolved = editor.add_transition(dissolve, 201).unwrap();
        assert_eq!(proposed, dissolved);
        let first = dissolved.transitions[0];
        assert_eq!((first.start_ms, first.duration_ms), (600, 201));
        assert_eq!(dissolved.clips, trimmed.clips);
        let with_fades = editor
            .add_transition(TransitionKind::FadeIn { clip_id: 1 }, 600)
            .unwrap();
        assert_eq!(with_fades.transitions[1].start_ms, 0);
        let revision = editor.revision();
        let bytes = fs::read(&path).unwrap();
        let overlapping = editor
            .resize_transition(with_fades.transitions[1].id, 601)
            .unwrap_err();
        assert!(overlapping.to_string().contains("overlaps"));
        assert!(editor.resize_transition(first.id, 0).is_err());
        assert!(editor.resize_transition(first.id, 203).is_err());
        assert!(editor.move_clip(2, PRIMARY_TRACK_ID, 701).is_err());
        assert_eq!(editor.resize_transition(first.id, 201).unwrap(), with_fades);
        assert_eq!(editor.revision(), revision);
        assert_eq!(fs::read(&path).unwrap(), bytes);

        assert!(editor.trim(1, 100, 750).is_err(), "would overlap the fade");
        let removed = editor
            .remove_transition(with_fades.transitions[1].id)
            .unwrap();
        let shifted = editor.trim(1, 100, 750).unwrap();
        assert_eq!(shifted.transitions[0].start_ms, 550);
        assert_eq!(editor.undo().unwrap(), removed);
        assert_eq!(editor.undo().unwrap(), with_fades);
        let undone = editor.undo().unwrap();
        assert_eq!(undone.transitions, dissolved.transitions);
        assert!(editor.undo().unwrap().transitions.is_empty());
        drop(editor);

        let mut editor = Editor::default();
        editor.open(&path).unwrap();
        let next = editor
            .add_transition(TransitionKind::FadeOut { clip_id: 2 }, 400)
            .unwrap();
        assert_eq!(next.transitions[0].id, with_fades.transitions[1].id + 1);
        assert_eq!(next.transitions[0].start_ms, 700);
    }

    #[test]
    fn version_five_migrates_defaults_and_settings_edits_preserve_odd_timing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("project.ave");
        fs::write(&path, LEGACY_PROJECT).unwrap();
        let mut editor = Editor::default();
        editor.open(&path).unwrap();
        editor.trim(1, 100, 801).unwrap();
        editor.trim(2, 100, 500).unwrap();
        editor
            .add_title(TitleSpec {
                text: "Existing title".to_owned(),
                start_ms: 49,
                duration_ms: 207,
                ..TitleSpec::default()
            })
            .unwrap();
        let original = editor
            .add_transition(
                TransitionKind::CrossDissolve {
                    from_clip_id: 1,
                    to_clip_id: 2,
                },
                201,
            )
            .unwrap();
        assert_eq!(original.transitions[0].start_ms, 601);
        drop(editor);

        let mut document = serde_json::to_value(&original).unwrap();
        document["version"] = serde_json::json!(5);
        document.as_object_mut().unwrap().remove("settings");
        let legacy_bytes = document.to_string();
        fs::write(&path, &legacy_bytes).unwrap();

        let mut editor = Editor::default();
        let migrated = editor.open(&path).unwrap();
        assert_eq!(migrated, original);
        assert_eq!(migrated.settings, RenderSettings::default());
        let revision = editor.revision();
        assert_eq!(
            editor.set_settings(SettingsPatch::default()).unwrap(),
            migrated
        );
        let invalid = editor
            .set_settings(SettingsPatch {
                width: Some(1919),
                ..SettingsPatch::default()
            })
            .unwrap_err();
        assert_eq!(invalid.rpc_code(), -32004);
        assert_eq!(editor.revision(), revision);
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy_bytes);

        let settings = SettingsPatch {
            width: Some(1920),
            height: Some(1080),
            fps: Some(60),
        };
        let configured = editor.set_settings(settings).unwrap();
        assert_eq!(
            configured,
            Project {
                settings: settings.apply_to(migrated.settings),
                ..migrated.clone()
            }
        );
        assert_eq!(editor.revision(), revision + 1);
        assert_eq!(read_project(&path).unwrap(), configured);
        assert_eq!(editor.undo().unwrap(), migrated);
        let configured = editor.set_settings(settings).unwrap();
        drop(editor);
        assert_eq!(Editor::default().open(&path).unwrap(), configured);
    }

    #[test]
    fn version_six_requires_supported_settings() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("project.ave");
        let project = Editor::default().create(&path).unwrap();
        let mut document = serde_json::to_value(project).unwrap();
        let settings = document
            .as_object_mut()
            .unwrap()
            .remove("settings")
            .unwrap();
        fs::write(&path, document.to_string()).unwrap();
        assert_eq!(read_project(&path).unwrap_err().rpc_code(), -32002);
        document["settings"] = settings;
        document["settings"]["fps"] = serde_json::json!(59);
        fs::write(&path, document.to_string()).unwrap();
        let error = read_project(&path).unwrap_err();
        assert_eq!(error.rpc_code(), -32002);
        assert!(error.to_string().contains("59 fps"));
    }

    #[test]
    fn migrates_legacy_clips_and_undoes_edits_after_reopening_the_same_project() {
        let directory = tempfile::tempdir().expect("create test directory");
        let path = directory.path().join("legacy.ave");
        fs::write(&path, LEGACY_PROJECT).expect("write legacy project");
        let mut editor = Editor::default();

        let original = editor.open(&path).expect("migrate legacy project on open");
        assert_eq!(original.version, PROJECT_VERSION);
        assert_eq!(original.next_clip_id, 3);
        assert_eq!(original.clips[0].source_in_ms, 0);
        assert_eq!(original.clips[0].source_out_ms, 1000);
        assert_eq!(original.clips[0].media_duration_ms, 1000);
        assert_eq!(fs::read_to_string(&path).unwrap(), LEGACY_PROJECT);

        let trimmed = editor.trim(1, 100, 600).expect("trim first clip");
        assert_eq!(trimmed.clips[0].start_ms, 0);
        assert_eq!(trimmed.clips[0].duration_ms, 500);
        assert_eq!(trimmed.clips[0].media_duration_ms, 1000);
        assert_eq!(trimmed.clips[1].start_ms, 500);
        let reordered = editor.reorder(1, 1).expect("move first clip last");
        assert_eq!(reordered.clips[0].id, 2);
        assert_eq!(reordered.clips[0].start_ms, 0);
        assert_eq!(reordered.clips[1].id, 1);
        assert_eq!(reordered.clips[1].source_in_ms, 100);

        assert_eq!(
            editor.open(&path).expect("reopen edited project"),
            reordered
        );
        assert_eq!(editor.undo().expect("undo move"), trimmed);
        assert_eq!(editor.undo().expect("undo trim"), original);
        assert_eq!(read_project(&path).expect("read saved undo"), original);
        assert_eq!(
            editor.undo().expect_err("history exhausted").rpc_code(),
            -32004
        );
    }

    #[test]
    fn invalid_noop_and_failed_saves_preserve_the_timeline_and_undo_history() {
        let directory = tempfile::tempdir().expect("create test directory");
        let parent = directory.path().join("projects");
        fs::create_dir(&parent).expect("create project directory");
        let path = parent.join("cut.ave");
        fs::write(&path, LEGACY_PROJECT).expect("write project");
        let mut editor = Editor::default();
        let original = editor.open(&path).expect("open project");
        let trimmed = editor.trim(1, 100, 600).expect("trim first clip");
        let saved = fs::read(&path).expect("read saved trim");
        let revision = editor.revision();

        assert_eq!(editor.trim(1, 100, 600).expect("no-op trim"), trimmed);
        assert_eq!(editor.reorder(1, 0).expect("no-op reorder"), trimmed);
        assert_eq!(
            editor
                .trim(1, 0, 1001)
                .expect_err("out of range")
                .rpc_code(),
            -32004
        );
        assert_eq!(
            editor.reorder(1, 2).expect_err("out of range").rpc_code(),
            -32004
        );
        assert_eq!(
            editor.trim(9, 0, 1).expect_err("unknown clip").rpc_code(),
            -32004
        );
        assert_eq!(editor.revision(), revision);
        assert_eq!(fs::read(&path).unwrap(), saved);

        let moved_parent = directory.path().join("offline");
        fs::rename(&parent, &moved_parent).expect("make the project location unavailable");
        assert!(editor.reorder(1, 1).is_err(), "cannot save reorder");
        assert!(editor.undo().is_err(), "cannot save undo");
        assert_eq!(editor.timeline().unwrap(), trimmed);
        assert_eq!(editor.revision(), revision);
        fs::rename(&moved_parent, &parent).expect("restore the project location");
        assert_eq!(
            editor.undo().expect("undo the earlier successful trim"),
            original
        );
    }

    #[test]
    fn timeline_overflow_during_trim_does_not_change_the_project() {
        let directory = tempfile::tempdir().expect("create test directory");
        let path = directory.path().join("overflow.ave");
        let mut editor = Editor::default();
        let mut project = editor.create(&path).expect("create project");
        project.next_clip_id = 3;
        project.clips = vec![
            Clip {
                id: 1,
                track_id: PRIMARY_TRACK_ID,
                path: PathBuf::from("/first.mp4"),
                start_ms: 0,
                duration_ms: 1,
                source_in_ms: 0,
                source_out_ms: 1,
                media_duration_ms: u64::MAX,
                gain_percent: unity_gain(),
                muted: false,
            },
            Clip {
                id: 2,
                track_id: PRIMARY_TRACK_ID,
                path: PathBuf::from("/second.mp4"),
                start_ms: 1,
                duration_ms: 1,
                source_in_ms: 0,
                source_out_ms: 1,
                media_duration_ms: 1,
                gain_percent: unity_gain(),
                muted: false,
            },
        ];
        write_project(&path, &project, SaveMode::Replace).expect("save large media duration");
        assert_eq!(editor.open(&path).expect("open valid project"), project);
        let revision = editor.revision();
        let error = editor.trim(1, 0, u64::MAX).expect_err("timeline overflow");
        assert_eq!(error.rpc_code(), -32004);
        assert_eq!(editor.revision(), revision);
        assert_eq!(editor.timeline().unwrap(), project);
        assert_eq!(read_project(&path).unwrap(), project);
    }

    #[test]
    fn failed_create_or_open_preserves_the_active_project() {
        let directory = tempfile::tempdir().expect("create test directory");
        let active_path = directory.path().join("active.ave");
        let existing_path = directory.path().join("existing.ave");
        let existing_contents = b"{\"version\":1,\"clips\":[],\"note\":\"existing\"}";
        fs::write(&existing_path, existing_contents).expect("write existing project");
        let invalid_path = directory.path().join("invalid.ave");
        fs::write(&invalid_path, b"{\"version\":0,\"clips\":[]}").expect("write invalid project");

        let mut editor = Editor::default();
        let project = editor.create(&active_path).expect("create active project");
        assert!(editor.create(&existing_path).is_err());
        assert!(editor.open(&invalid_path).is_err());
        assert_eq!(editor.timeline().expect("read active project"), project);
        assert_eq!(
            fs::read(existing_path).expect("read existing file"),
            existing_contents
        );
        assert_eq!(
            editor.active.expect("active project path").path,
            active_path.canonicalize().expect("resolve test project")
        );
    }

    #[test]
    fn editors_exclude_each_other_while_a_project_is_active() {
        let directory = tempfile::tempdir().expect("create test directory");
        let path = directory.path().join("edit.ave");
        let mut first = Editor::default();
        let mut second = Editor::default();

        let project = first.create(&path).expect("create and lock project");
        let error = second.open(&path).expect_err("first editor owns the lock");
        assert_eq!(error.rpc_code(), -32002);
        assert_eq!(first.open(&path).expect("reopen own project"), project);

        drop(first);
        assert_eq!(second.open(&path).expect("lock released project"), project);
        let lock_path = path.with_added_extension(LOCK_EXTENSION);
        assert!(
            second.open(&lock_path).is_err(),
            "reserved sidecar must not open"
        );
        assert!(
            second
                .create(&directory.path().join("edit.AVE-LOCK"))
                .is_err()
        );
    }
}
