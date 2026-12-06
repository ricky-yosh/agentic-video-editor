//! JSON-RPC 2.0 requests and responses over newline-framed Unix sockets.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use crate::jobs::{JobError, JobInfo, JobManager};
use crate::model::{ClipEdge, Editor, Project, TrackKind, resolve_source, validate_import_paths};
pub use crate::model::{MAX_IMPORT_PATH_BYTES, MAX_IMPORT_PATHS, MediaInfo};
use crate::render;
pub use crate::render::Thumbnail;
use crate::session::{Registration, SessionInfo};
use crate::settings::{RenderSettings, SettingsPatch};
use crate::title::{TitlePatch, TitleSpec};
use crate::transition::TransitionKind;

const REQUEST_LIMIT: u64 = 64 * 1024;
const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time the client waits between reads while receiving a response.
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(20);
/// Maximum supported number of uniformly distributed waveform peak bins.
pub const WAVEFORM_MAX_BINS: usize = 512;
/// Maximum time to wait for an individual waveform response.
pub const WAVEFORM_RESPONSE_TIMEOUT: Duration = Duration::from_secs(6);
/// Maximum time the client waits for each media preflight or batch append response.
pub const IMPORT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum time the client waits for a representative source frame response.
pub const THUMBNAIL_RESPONSE_TIMEOUT: Duration = Duration::from_secs(8);

/// Returns the AVE socket path, with an optional `AVE_SOCKET` override.
pub fn default_socket() -> PathBuf {
    match std::env::var_os("AVE_SOCKET") {
        Some(path) => PathBuf::from(path),
        None => std::env::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".ave/server.sock"),
    }
}

/// A client that connects once per request to the local editing process.
#[derive(Debug, Clone)]
pub struct Client {
    socket: PathBuf,
    session: Option<String>,
}

/// A timeline and the revision required to edit that exact snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineSnapshot {
    /// The active project's timeline data.
    pub project: Project,
    /// Canonical active project path, when supplied by the backend.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Opaque document activation identity; stable across edits, changes on switching documents.
    #[serde(default)]
    pub document_id: Option<String>,
    /// An opaque token that changes when the backend or active timeline changes.
    pub revision: String,
    #[serde(default)]
    pub can_undo: bool,
    #[serde(default)]
    pub can_redo: bool,
}

/// An edit to apply to the active project's timeline.
#[derive(Debug, Clone)]
pub enum TimelineEdit {
    /// Append imported media to a track.
    AppendClip { path: PathBuf, track_id: u64 },
    /// Append a bounded batch of sources, in order, as one atomic edit.
    AppendClips { paths: Vec<PathBuf>, track_id: u64 },
    /// Replace a clip source without modifying its trim or placement.
    RelinkClip { clip_id: u64, path: PathBuf },
    /// Change a clip audio gain or mute state.
    SetClipAudio {
        clip_id: u64,
        gain_percent: Option<u16>,
        muted: Option<bool>,
    },
    /// Change a track mute state.
    SetTrackMute { track_id: u64, muted: bool },
    /// Change the project's default render settings.
    SetSettings {
        /// Settings to replace while preserving omitted fields.
        settings: SettingsPatch,
    },
    /// Set the half-open source range of a clip in milliseconds.
    Trim {
        /// The stable clip identifier.
        clip_id: u64,
        /// Inclusive start in the source media.
        source_in_ms: u64,
        /// Exclusive end in the source media.
        source_out_ms: u64,
    },
    /// Trim a single timeline edge, retaining the opposite edge.
    TrimEdge {
        clip_id: u64,
        edge: ClipEdge,
        time_ms: u64,
    },
    /// Split one clip at a timeline millisecond.
    SplitClip { clip_id: u64, time_ms: u64 },
    /// Remove a clip and attached transitions without deleting source media.
    RemoveClip { clip_id: u64 },
    /// Move a clip to a final index on the timeline.
    Reorder {
        /// The stable clip identifier.
        clip_id: u64,
        /// Zero-based index after the move.
        to_index: usize,
    },
    /// Add an empty track at the top of the stack.
    AddTrack {
        /// Whether the track contributes video as well as audio.
        kind: TrackKind,
    },
    /// Remove an empty non-primary track.
    RemoveTrack { track_id: u64 },
    /// Move a track to a final index in the bottom-to-top order.
    ReorderTrack {
        /// The stable track identifier.
        track_id: u64,
        /// Zero-based index after the move.
        to_index: usize,
    },
    /// Move a clip to an explicit track and timeline position.
    MoveClip {
        /// The stable clip identifier.
        clip_id: u64,
        /// The destination track identifier.
        track_id: u64,
        /// Timeline placement in milliseconds.
        start_ms: u64,
    },
    /// Insert a title above the current composition.
    AddTitle {
        /// Timing, text, and appearance of the new title.
        title: TitleSpec,
    },
    /// Change the specified fields of an existing title.
    EditTitle {
        /// The stable title identifier.
        title_id: u64,
        /// Fields to replace.
        changes: TitlePatch,
    },
    /// Remove a title from the composition.
    RemoveTitle {
        /// The stable title identifier.
        title_id: u64,
    },
    /// Bind a transition to a clip edge or a cut.
    AddTransition {
        /// The effect and its clip binding.
        kind: TransitionKind,
        /// Requested duration in milliseconds.
        duration_ms: u64,
    },
    /// Change a transition's duration while retaining its clip binding.
    ResizeTransition {
        /// The stable transition identifier.
        transition_id: u64,
        /// New duration in milliseconds.
        duration_ms: u64,
    },
    /// Remove a transition while retaining its clips.
    RemoveTransition {
        /// The stable transition identifier.
        transition_id: u64,
    },
    /// Undo the most recent successful timeline change in the active session.
    Undo,
    /// Reapply the most recently undone timeline edit.
    Redo,
}

/// A local transport, protocol, or server error.
#[derive(Debug, Error)]
pub enum ClientError {
    /// A filesystem or socket operation failed.
    #[error("{operation} {path}: {source}")]
    Io {
        /// The operation that failed.
        operation: &'static str,
        /// The path involved in the operation.
        path: PathBuf,
        /// The operating system error.
        #[source]
        source: io::Error,
    },
    /// The response could not be decoded.
    #[error("invalid JSON-RPC response: {0}")]
    Json(#[from] serde_json::Error),
    /// The request was sent but the server response could not be received.
    #[error(
        "no response from {path} after sending {method}; the request may have taken effect: {source}"
    )]
    ResponseLost {
        /// The method that may have run.
        method: &'static str,
        /// The server socket.
        path: PathBuf,
        /// The read failure.
        #[source]
        source: io::Error,
    },
    /// The response envelope failed JSON-RPC validation.
    #[error("invalid JSON-RPC response envelope")]
    Protocol,
    /// The server rejected the request.
    #[error("JSON-RPC error {code}: {message}")]
    Server {
        /// Stable numeric JSON-RPC error code.
        code: i64,
        /// Explanation from the editing process.
        message: String,
    },
}

#[derive(Deserialize)]
struct ErrorResponse {
    code: i64,
    message: String,
}

impl Client {
    /// Targets the given Unix socket.
    pub fn new(socket: PathBuf) -> Self {
        Self {
            socket,
            session: None,
        }
    }

    /// Targets a socket and requires this backend identity for each request.
    pub fn for_session(socket: PathBuf, session: String) -> Self {
        Self {
            socket,
            session: Some(session),
        }
    }

    /// Pins a copy of this client to a verified backend identity.
    /// This prevents status/cancel requests from targeting reused job IDs after restart.
    pub fn pinned_to(&self, session: String) -> Self {
        Self::for_session(self.socket.clone(), session)
    }

    /// Creates and activates a project file.
    ///
    /// # Errors
    /// Returns an error if the path or the RPC request fails.
    pub fn create(&self, path: &Path) -> Result<Project, ClientError> {
        self.call("project.create", self.path_params(path)?)
    }

    /// Opens and activates an existing project file.
    ///
    /// # Errors
    /// Returns an error if the path or the RPC request fails.
    pub fn open(&self, path: &Path) -> Result<Project, ClientError> {
        self.call("project.open", self.path_params(path)?)
    }

    /// Closes the active project, optionally checking the displayed revision.
    pub fn close_project(
        &self,
        expected_revision: Option<&str>,
    ) -> Result<SessionInfo, ClientError> {
        self.call(
            "project.close",
            json!({ "expected_revision": expected_revision }),
        )
    }

    /// Creates or opens a project and returns its canonical path and revision in one response.
    pub fn activate_project(
        &self,
        path: &Path,
        create: bool,
        expected_revision: Option<&str>,
    ) -> Result<TimelineSnapshot, ClientError> {
        self.call(
            if create {
                "project.createSnapshot"
            } else {
                "project.openSnapshot"
            },
            json!({ "path": self.absolute_path(path)?, "expected_revision": expected_revision }),
        )
    }

    /// Saves a copy at a new path and activates it, optionally checking the revision.
    pub fn save_as(
        &self,
        path: &Path,
        expected_revision: Option<&str>,
    ) -> Result<TimelineSnapshot, ClientError> {
        self.call(
            "project.saveAs",
            json!({ "path": self.absolute_path(path)?, "expected_revision": expected_revision }),
        )
    }

    /// Imports video and appends it to the active project's timeline.
    ///
    /// # Errors
    /// Returns an error if the path or the RPC request fails.
    pub fn add_clip(&self, path: &Path) -> Result<Project, ClientError> {
        self.call("timeline.addClip", self.path_params(path)?)
    }

    /// Inspect a local media source without editing the timeline.
    ///
    /// The backend requires an active project and can check its revision. Probing
    /// each source is bounded to five seconds. Returned path is canonical.
    pub fn inspect_media(
        &self,
        path: &Path,
        expected_revision: Option<&str>,
    ) -> Result<MediaInfo, ClientError> {
        self.inspect_media_with_timeout(path, expected_revision, IMPORT_RESPONSE_TIMEOUT)
    }

    /// Inspect a source with a caller-supplied remaining response wait budget.
    ///
    /// The wait is capped at the regular import response timeout. An exhausted
    /// budget returns without sending a request. The backend's own probe cap
    /// remains five seconds even if the client stops waiting sooner.
    pub fn inspect_media_with_timeout(
        &self,
        path: &Path,
        expected_revision: Option<&str>,
        timeout: Duration,
    ) -> Result<MediaInfo, ClientError> {
        if timeout.is_zero() {
            return Err(ClientError::Io {
                operation: "inspect",
                path: path.to_owned(),
                source: io::Error::new(
                    io::ErrorKind::TimedOut,
                    "media inspection budget exhausted",
                ),
            });
        }
        let path = self.absolute_path(path)?;
        if serde_json::to_vec(&[&path])?.len() > MAX_IMPORT_PATH_BYTES {
            return Err(ClientError::Server {
                code: -32602,
                message: "Media path exceeds the 48 KiB limit".into(),
            });
        }
        self.call_with_timeout(
            "media.inspect",
            json!({ "path": path, "expected_revision": expected_revision }),
            timeout.min(IMPORT_RESPONSE_TIMEOUT),
        )
    }

    /// Decode a representative source-video frame without changing the timeline.
    ///
    /// Returns a fixed 320×180 aspect-fit RGBA frame, or `None` for sources
    /// without moving video or times with no remaining frame. The backend
    /// limits probing and extraction to four seconds total.
    pub fn thumbnail(
        &self,
        path: &Path,
        time_ms: u64,
        expected_revision: Option<&str>,
    ) -> Result<Option<Thumbnail>, ClientError> {
        let path = self.absolute_path(path)?;
        if serde_json::to_vec(&[&path])?.len() > MAX_IMPORT_PATH_BYTES {
            return Err(ClientError::Server {
                code: -32602,
                message: "Media path exceeds the 48 KiB limit".into(),
            });
        }
        let result: Option<Thumbnail> = self.call_with_timeout(
            "media.thumbnail",
            json!({ "path": path, "time_ms": time_ms, "expected_revision": expected_revision }),
            THUMBNAIL_RESPONSE_TIMEOUT,
        )?;
        if result.as_ref().is_some_and(|thumbnail| !thumbnail.valid()) {
            return Err(ClientError::Protocol);
        }
        Ok(result)
    }

    /// Imports media at an explicit timeline position on a track.
    ///
    /// # Errors
    /// Returns an error if the media, placement, or expected revision is invalid.
    pub fn place_clip(
        &self,
        path: &Path,
        track_id: u64,
        start_ms: u64,
        expected_revision: Option<&str>,
    ) -> Result<TimelineSnapshot, ClientError> {
        self.call(
            "timeline.placeClip",
            json!({
                "path": self.absolute_path(path)?, "track_id": track_id, "start_ms": start_ms,
                "expected_revision": expected_revision,
            }),
        )
    }

    /// Retrieves the active project's timeline.
    ///
    /// # Errors
    /// Returns an error if the RPC request fails or there is no active project.
    pub fn timeline(&self) -> Result<Project, ClientError> {
        self.call("timeline.inspect", json!({}))
    }

    /// Reads source audio peaks for the clip's selected range, ignoring gain and mute.
    ///
    /// Accepts 1–512 bins and selected ranges up to 10 minutes. Peaks are normalized
    /// to 0–1; `None` indicates a source with no audio stream. Source probing and
    /// extraction share a three-second backend budget. This does not edit the timeline.
    pub fn waveform(
        &self,
        clip_id: u64,
        bins: usize,
        expected_revision: Option<&str>,
    ) -> Result<Option<Vec<f32>>, ClientError> {
        self.call_with_timeout(
            "timeline.waveform",
            json!({"clip_id": clip_id, "bins": bins, "expected_revision": expected_revision}),
            WAVEFORM_RESPONSE_TIMEOUT,
        )
    }

    /// Retrieves the active project's default render settings.
    ///
    /// # Errors
    /// Returns an error if the request fails or there is no active project.
    pub fn settings(&self) -> Result<RenderSettings, ClientError> {
        self.call("project.settings", json!({}))
    }

    /// Reads the server identity, active project path, and current revision.
    ///
    /// # Errors
    /// Returns an error if the server cannot be reached or the response is invalid.
    pub fn session_info(&self) -> Result<SessionInfo, ClientError> {
        self.call("session.info", json!([]))
    }

    pub(crate) fn probe_session(&self) -> Result<SessionInfo, ClientError> {
        self.call_with_timeout("session.info", json!([]), Duration::from_secs(1))
    }

    /// Retrieves the timeline and an opaque revision for conditional edits.
    ///
    /// # Errors
    /// Returns an error if the RPC request fails or there is no active project.
    pub fn snapshot(&self) -> Result<TimelineSnapshot, ClientError> {
        self.call("timeline.snapshot", json!({}))
    }

    /// Applies an edit, optionally requiring the timeline revision to match.
    ///
    /// # Errors
    /// Returns an error if the RPC fails, the revision is stale, or the edit is invalid.
    pub fn edit(
        &self,
        edit: TimelineEdit,
        expected_revision: Option<&str>,
    ) -> Result<TimelineSnapshot, ClientError> {
        let (method, params) = match edit {
            TimelineEdit::AppendClip { path, track_id } => (
                "timeline.appendClip",
                json!({ "path": self.absolute_path(&path)?, "track_id": track_id, "expected_revision": expected_revision }),
            ),
            TimelineEdit::AppendClips { paths, track_id } => {
                if !(1..=MAX_IMPORT_PATHS).contains(&paths.len()) {
                    return Err(ClientError::Server {
                        code: -32602,
                        message: format!("Expected between 1 and {MAX_IMPORT_PATHS} media paths"),
                    });
                }
                let paths: Vec<_> = paths
                    .iter()
                    .map(|path| self.absolute_path(path))
                    .collect::<Result<_, _>>()?;
                if serde_json::to_vec(&paths)?.len() > MAX_IMPORT_PATH_BYTES {
                    return Err(ClientError::Server {
                        code: -32602,
                        message: "Media paths exceed the 48 KiB batch limit".into(),
                    });
                }
                (
                    "timeline.appendClips",
                    json!({ "paths": paths, "track_id": track_id, "expected_revision": expected_revision }),
                )
            }
            TimelineEdit::RelinkClip { clip_id, path } => (
                "timeline.relinkClip",
                json!({ "clip_id": clip_id, "path": self.absolute_path(&path)?, "expected_revision": expected_revision }),
            ),
            TimelineEdit::SetClipAudio {
                clip_id,
                gain_percent,
                muted,
            } => (
                "timeline.setClipAudio",
                json!({ "clip_id": clip_id, "gain_percent": gain_percent, "muted": muted, "expected_revision": expected_revision }),
            ),
            TimelineEdit::SetTrackMute { track_id, muted } => (
                "track.setMute",
                json!({ "track_id": track_id, "muted": muted, "expected_revision": expected_revision }),
            ),
            TimelineEdit::SetSettings { settings } => (
                "project.setSettings",
                json!({ "settings": settings, "expected_revision": expected_revision }),
            ),
            TimelineEdit::Trim {
                clip_id,
                source_in_ms,
                source_out_ms,
            } => (
                "timeline.trim",
                json!({ "clip_id": clip_id, "source_in_ms": source_in_ms, "source_out_ms": source_out_ms,
                    "expected_revision": expected_revision }),
            ),
            TimelineEdit::TrimEdge {
                clip_id,
                edge,
                time_ms,
            } => (
                "timeline.trimEdge",
                json!({ "clip_id": clip_id, "edge": edge, "time_ms": time_ms, "expected_revision": expected_revision }),
            ),
            TimelineEdit::SplitClip { clip_id, time_ms } => (
                "timeline.splitClip",
                json!({ "clip_id": clip_id, "time_ms": time_ms, "expected_revision": expected_revision }),
            ),
            TimelineEdit::RemoveClip { clip_id } => (
                "timeline.removeClip",
                json!({ "clip_id": clip_id, "expected_revision": expected_revision }),
            ),
            TimelineEdit::Reorder { clip_id, to_index } => (
                "timeline.reorder",
                json!({ "clip_id": clip_id, "to_index": to_index, "expected_revision": expected_revision }),
            ),
            TimelineEdit::AddTrack { kind } => (
                "track.add",
                json!({ "kind": kind, "expected_revision": expected_revision }),
            ),
            TimelineEdit::RemoveTrack { track_id } => (
                "track.remove",
                json!({ "track_id": track_id, "expected_revision": expected_revision }),
            ),
            TimelineEdit::ReorderTrack { track_id, to_index } => (
                "track.reorder",
                json!({ "track_id": track_id, "to_index": to_index, "expected_revision": expected_revision }),
            ),
            TimelineEdit::MoveClip {
                clip_id,
                track_id,
                start_ms,
            } => (
                "timeline.moveClip",
                json!({ "clip_id": clip_id, "track_id": track_id, "start_ms": start_ms,
                    "expected_revision": expected_revision }),
            ),
            TimelineEdit::AddTitle { title } => (
                "title.add",
                json!({ "title": title, "expected_revision": expected_revision }),
            ),
            TimelineEdit::EditTitle { title_id, changes } => (
                "title.edit",
                json!({ "title_id": title_id, "changes": changes, "expected_revision": expected_revision }),
            ),
            TimelineEdit::RemoveTitle { title_id } => (
                "title.remove",
                json!({ "title_id": title_id, "expected_revision": expected_revision }),
            ),
            TimelineEdit::AddTransition { kind, duration_ms } => (
                "transition.add",
                json!({ "transition": kind, "duration_ms": duration_ms, "expected_revision": expected_revision }),
            ),
            TimelineEdit::ResizeTransition {
                transition_id,
                duration_ms,
            } => (
                "transition.resize",
                json!({ "transition_id": transition_id, "duration_ms": duration_ms,
                    "expected_revision": expected_revision }),
            ),
            TimelineEdit::RemoveTransition { transition_id } => (
                "transition.remove",
                json!({ "transition_id": transition_id, "expected_revision": expected_revision }),
            ),
            TimelineEdit::Redo => (
                "timeline.redo",
                json!({ "expected_revision": expected_revision }),
            ),
            TimelineEdit::Undo => (
                "timeline.undo",
                json!({ "expected_revision": expected_revision }),
            ),
        };
        if method == "timeline.appendClips" {
            self.call_with_timeout(method, params, IMPORT_RESPONSE_TIMEOUT)
        } else {
            self.call(method, params)
        }
    }

    /// Starts a rendered preview of the active timeline.
    ///
    /// # Errors
    /// Returns an error if the request fails, the timeline is stale, or the job cannot start.
    pub fn render_preview(&self, expected_revision: Option<&str>) -> Result<JobInfo, ClientError> {
        self.call(
            "render.preview",
            json!({ "expected_revision": expected_revision }),
        )
    }

    /// Starts a render to a new MP4 output file.
    ///
    /// # Errors
    /// Returns an error if the path or request fails, or the job cannot start.
    pub fn export(
        &self,
        output: &Path,
        expected_revision: Option<&str>,
    ) -> Result<JobInfo, ClientError> {
        self.export_with_settings(output, expected_revision, SettingsPatch::default())
    }

    /// Starts an export with settings that apply only to this job.
    ///
    /// # Errors
    /// Returns an error if the path or request fails, or the settings are invalid.
    pub fn export_with_settings(
        &self,
        output: &Path,
        expected_revision: Option<&str>,
        settings: SettingsPatch,
    ) -> Result<JobInfo, ClientError> {
        self.call(
            "render.export",
            json!({
                "path": self.absolute_path(output)?,
                "expected_revision": expected_revision,
                "settings": settings,
            }),
        )
    }

    /// Gets the current state of a render job.
    ///
    /// # Errors
    /// Returns an error if the request fails or the job is unknown.
    pub fn job_status(&self, id: u64) -> Result<JobInfo, ClientError> {
        self.call("render.status", json!({ "job_id": id }))
    }

    /// Requests cancellation of an in-progress render job.
    ///
    /// # Errors
    /// Returns an error if the request fails or the job is unknown.
    pub fn cancel_job(&self, id: u64) -> Result<JobInfo, ClientError> {
        self.call("render.cancel", json!({ "job_id": id }))
    }

    fn path_params(&self, path: &Path) -> Result<Value, ClientError> {
        Ok(json!({ "path": self.absolute_path(path)? }))
    }

    fn absolute_path(&self, path: &Path) -> Result<Value, ClientError> {
        let path = std::path::absolute(path).map_err(|source| ClientError::Io {
            operation: "resolve",
            path: path.to_owned(),
            source,
        })?;
        Ok(serde_json::to_value(path)?)
    }

    fn call<T: DeserializeOwned>(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<T, ClientError> {
        self.call_with_timeout(method, params, RESPONSE_TIMEOUT)
    }

    fn call_with_timeout<T: DeserializeOwned>(
        &self,
        method: &'static str,
        params: Value,
        timeout: Duration,
    ) -> Result<T, ClientError> {
        let transport = |operation| {
            move |source| ClientError::Io {
                operation,
                path: self.socket.clone(),
                source,
            }
        };
        let mut stream = UnixStream::connect(&self.socket).map_err(transport("connect to"))?;
        stream
            .set_read_timeout(Some(timeout))
            .and_then(|()| stream.set_write_timeout(Some(timeout.min(FRAME_TIMEOUT))))
            .map_err(transport("set timeout on"))?;
        let mut request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        if let Some(session) = &self.session {
            request["ave_session"] = json!(session);
        }
        writeln!(stream, "{request}").map_err(transport("write to"))?;

        let mut response = String::new();
        let response_lost = |source| ClientError::ResponseLost {
            method,
            path: self.socket.clone(),
            source,
        };
        BufReader::new(stream)
            .read_line(&mut response)
            .map_err(response_lost)?;
        if !response.ends_with('\n') {
            return Err(response_lost(io::ErrorKind::UnexpectedEof.into()));
        }
        let response: Value = serde_json::from_str(&response)?;
        if response["jsonrpc"] != "2.0" || response["id"] != 1 {
            return Err(ClientError::Protocol);
        }
        match (response.get("result"), response.get("error")) {
            (Some(result), None) => Ok(serde_json::from_value(result.clone())?),
            (None, Some(error)) => {
                let ErrorResponse { code, message } = serde_json::from_value(error.clone())?;
                Err(ClientError::Server { code, message })
            }
            _ => Err(ClientError::Protocol),
        }
    }
}

struct SocketPath {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(&self.path)
            && (metadata.dev(), metadata.ino()) == (self.device, self.inode)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Serves one active project until the shutdown flag is set.
///
/// # Errors
/// Returns an error if the socket cannot bind or accept a connection.
pub fn serve(socket: &Path, shutdown: &AtomicBool) -> io::Result<()> {
    serve_local(socket, shutdown, false)
}

/// Serves one active project and advertises the socket to same-user clients.
///
/// # Errors
/// Returns an error if the socket cannot be served or registered privately.
pub fn serve_discoverable(socket: &Path, shutdown: &AtomicBool) -> io::Result<()> {
    serve_local(socket, shutdown, true)
}

fn serve_local(socket: &Path, shutdown: &AtomicBool, discover: bool) -> io::Result<()> {
    let socket = std::path::absolute(socket)?;
    if let Some(parent) = socket.parent()
        && !parent.exists()
        && std::env::home_dir().is_some_and(|home| parent == home.join(".ave"))
    {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(parent)?;
    }
    let listener = UnixListener::bind(&socket)?;
    let metadata = fs::symlink_metadata(&socket)?;
    let socket_path = SocketPath {
        path: socket,
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    fs::set_permissions(&socket_path.path, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;

    let started = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut backend = Backend {
        jobs: JobManager::default(),
        editor: Editor::default(),
        session: format!("{:x}-{started:x}", std::process::id()),
    };
    let _registration = discover
        .then(|| Registration::publish(&backend.session, &socket_path.path))
        .transpose()?;
    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if let Err(error) = handle_connection(&mut stream, &mut backend) {
                    eprintln!("AVE RPC connection: {error}");
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

struct Backend {
    jobs: JobManager,
    editor: Editor,
    session: String,
}

fn handle_connection(stream: &mut UnixStream, backend: &mut Backend) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_write_timeout(Some(FRAME_TIMEOUT))?;
    let deadline = Instant::now() + FRAME_TIMEOUT;
    let mut reader = BufReader::new(&*stream).take(REQUEST_LIMIT + 1);
    let mut frame = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "request frame"));
        }
        stream.set_read_timeout(Some(remaining))?;
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(());
        }
        if let Some(newline) = available.iter().position(|byte| *byte == b'\n') {
            frame.extend_from_slice(&available[..=newline]);
            break;
        }
        let len = available.len();
        frame.extend_from_slice(available);
        reader.consume(len);
        if frame.len() as u64 > REQUEST_LIMIT {
            break;
        }
    }
    let response = if frame.len() as u64 > REQUEST_LIMIT {
        Some(failure(
            &Value::Null,
            -32600,
            "Request frame exceeds 64 KiB",
        ))
    } else {
        match serde_json::from_slice(&frame) {
            Ok(request) => dispatch(&request, backend),
            Err(_) => Some(failure(&Value::Null, -32700, "Parse error")),
        }
    };
    if let Some(response) = response {
        writeln!(stream, "{response}")?;
    }
    Ok(())
}

fn dispatch(request: &Value, backend: &mut Backend) -> Option<Value> {
    match request.as_array() {
        Some(batch) if !batch.is_empty() => {
            let responses: Vec<_> = batch
                .iter()
                .filter_map(|request| dispatch_one(request, backend))
                .collect();
            (!responses.is_empty()).then_some(Value::Array(responses))
        }
        _ => dispatch_one(request, backend),
    }
}

fn dispatch_one(request: &Value, backend: &mut Backend) -> Option<Value> {
    let id = request.get("id");
    let method = request["method"].as_str();
    if request["jsonrpc"] != "2.0"
        || method.is_none()
        || id.is_some_and(|id| !(id.is_null() || id.is_number() || id.is_string()))
    {
        return Some(failure(&Value::Null, -32600, "Invalid Request"));
    }
    if let Some(expected) = request.get("ave_session")
        && expected.as_str() != Some(backend.session.as_str())
    {
        return id.map(|id| {
            failure(
                id,
                -32007,
                "AVE session changed. Run sessions to find a live ID.",
            )
        });
    }
    let params = request.get("params");
    let editor = &mut backend.editor;
    let session = &backend.session;
    let old_revision = editor.revision();
    let result = match method {
        Some("session.info") if params.is_none_or(empty_params) => encode(SessionInfo {
            id: session.clone(),
            project: editor.active_path().map(Path::to_owned),
            revision: revision(editor, session),
        }),
        Some("project.create") => {
            path_param(params).and_then(|path| rpc_project(editor.create(path)))
        }
        Some("project.open") => path_param(params).and_then(|path| rpc_project(editor.open(path))),
        Some("project.saveAs" | "project.createSnapshot" | "project.openSnapshot") => {
            parse_params::<ProjectPathParams>(params).and_then(|params| {
                check_revision(
                    params.expected_revision.as_deref(),
                    &revision(editor, session),
                )?;
                if !params.path.is_absolute() {
                    return Err((-32602, "Expected an absolute path".to_owned()));
                }
                let project = match method {
                    Some("project.createSnapshot") => editor.create(&params.path),
                    Some("project.openSnapshot") => editor.open(&params.path),
                    _ => editor.save_as(&params.path),
                }
                .map_err(project_error)?;
                encode(snapshot(project, editor, session))
            })
        }
        Some("project.close") => parse_params::<RevisionParams>(params).and_then(|params| {
            check_revision(
                params.expected_revision.as_deref(),
                &revision(editor, session),
            )?;
            editor.close().map_err(project_error)?;
            encode(SessionInfo {
                id: session.clone(),
                project: None,
                revision: revision(editor, session),
            })
        }),
        Some("project.settings") if params.is_none_or(empty_params) => editor
            .timeline()
            .map_err(project_error)
            .and_then(|project| encode(project.settings)),
        Some("project.setSettings") => parse_params::<SettingsParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::SetSettings {
                    settings: params.settings,
                },
            )
        }),
        Some("timeline.addClip") => {
            path_param(params).and_then(|path| rpc_project(editor.add_clip(path)))
        }
        Some("timeline.appendClip") => {
            parse_params::<AppendClipParams>(params).and_then(|params| {
                if !params.path.is_absolute() {
                    return Err((-32602, "Expected an absolute path".to_owned()));
                }
                apply_edit(
                    editor,
                    session,
                    params.expected_revision.as_deref(),
                    TimelineEdit::AppendClip {
                        path: params.path,
                        track_id: params.track_id,
                    },
                )
            })
        }
        Some("media.thumbnail") => parse_params::<ThumbnailParams>(params).and_then(|params| {
            validate_import_paths(std::slice::from_ref(&params.path))
                .map_err(|error| (-32602, error.to_string()))?;
            if params.time_ms > i64::MAX as u64 / 1000 {
                return Err((-32602, "Thumbnail time exceeds the supported range".into()));
            }
            check_revision(
                params.expected_revision.as_deref(),
                &revision(editor, session),
            )?;
            if editor.active_path().is_none() {
                return Err((
                    -32001,
                    "no active project; create or open a project first".into(),
                ));
            }
            let path = resolve_source(&params.path).map_err(project_error)?;
            render::thumbnail(&path, params.time_ms)
                .map_err(|error| (-32003, format!("media {}: {error}", path.display())))
                .and_then(encode)
        }),
        Some("media.inspect") => parse_params::<InspectMediaParams>(params).and_then(|params| {
            validate_import_paths(std::slice::from_ref(&params.path))
                .map_err(|error| (-32602, error.to_string()))?;
            check_revision(
                params.expected_revision.as_deref(),
                &revision(editor, session),
            )?;
            editor
                .inspect_media(&params.path)
                .map_err(project_error)
                .and_then(encode)
        }),
        Some("timeline.appendClips") => {
            parse_params::<AppendClipsParams>(params).and_then(|params| {
                validate_import_paths(&params.paths)
                    .map_err(|error| (-32602, error.to_string()))?;
                apply_edit(
                    editor,
                    session,
                    params.expected_revision.as_deref(),
                    TimelineEdit::AppendClips {
                        paths: params.paths,
                        track_id: params.track_id,
                    },
                )
            })
        }
        Some("timeline.relinkClip") => {
            parse_params::<RelinkClipParams>(params).and_then(|params| {
                if !params.path.is_absolute() {
                    return Err((-32602, "Expected an absolute path".to_owned()));
                }
                apply_edit(
                    editor,
                    session,
                    params.expected_revision.as_deref(),
                    TimelineEdit::RelinkClip {
                        clip_id: params.clip_id,
                        path: params.path,
                    },
                )
            })
        }
        Some("timeline.setClipAudio") => {
            parse_params::<ClipAudioParams>(params).and_then(|params| {
                apply_edit(
                    editor,
                    session,
                    params.expected_revision.as_deref(),
                    TimelineEdit::SetClipAudio {
                        clip_id: params.clip_id,
                        gain_percent: params.gain_percent,
                        muted: params.muted,
                    },
                )
            })
        }
        Some("track.setMute") => parse_params::<TrackMuteParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::SetTrackMute {
                    track_id: params.track_id,
                    muted: params.muted,
                },
            )
        }),
        Some("timeline.placeClip") => parse_params::<PlaceClipParams>(params)
            .and_then(|params| place_clip(editor, session, params)),
        Some("timeline.inspect") if params.is_none_or(empty_params) => {
            rpc_project(editor.timeline())
        }
        Some("timeline.waveform") => parse_params::<WaveformParams>(params).and_then(|params| {
            if !(1..=WAVEFORM_MAX_BINS).contains(&params.bins) {
                return Err((
                    -32602,
                    format!("Expected between 1 and {WAVEFORM_MAX_BINS} waveform bins"),
                ));
            }
            check_revision(
                params.expected_revision.as_deref(),
                &revision(editor, session),
            )?;
            let project = editor.timeline().map_err(project_error)?;
            let clip = project
                .clips
                .iter()
                .find(|clip| clip.id == params.clip_id)
                .ok_or_else(|| (-32004, format!("unknown clip {}", params.clip_id)))?;
            render::waveform(clip, params.bins)
                .map_err(|error| (-32003, error.to_string()))
                .and_then(encode)
        }),
        Some("timeline.snapshot") if params.is_none_or(empty_params) => editor
            .timeline()
            .map_err(project_error)
            .and_then(|project| encode(snapshot(project, editor, session))),
        Some("session.info" | "project.settings" | "timeline.inspect" | "timeline.snapshot") => {
            Err((-32602, "Expected no parameters".to_owned()))
        }
        Some("timeline.trim") => parse_params::<TrimParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::Trim {
                    clip_id: params.clip_id,
                    source_in_ms: params.source_in_ms,
                    source_out_ms: params.source_out_ms,
                },
            )
        }),
        Some("timeline.trimEdge") => parse_params::<TrimEdgeParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::TrimEdge {
                    clip_id: params.clip_id,
                    edge: params.edge,
                    time_ms: params.time_ms,
                },
            )
        }),
        Some("timeline.splitClip") => parse_params::<SplitClipParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::SplitClip {
                    clip_id: params.clip_id,
                    time_ms: params.time_ms,
                },
            )
        }),
        Some("timeline.removeClip") => {
            parse_params::<RemoveClipParams>(params).and_then(|params| {
                apply_edit(
                    editor,
                    session,
                    params.expected_revision.as_deref(),
                    TimelineEdit::RemoveClip {
                        clip_id: params.clip_id,
                    },
                )
            })
        }
        Some("timeline.reorder") => parse_params::<ReorderParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::Reorder {
                    clip_id: params.clip_id,
                    to_index: params.to_index,
                },
            )
        }),
        Some("track.add") => parse_params::<AddTrackParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::AddTrack { kind: params.kind },
            )
        }),
        Some("track.remove") => parse_params::<RemoveTrackParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::RemoveTrack {
                    track_id: params.track_id,
                },
            )
        }),
        Some("track.reorder") => parse_params::<ReorderTrackParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::ReorderTrack {
                    track_id: params.track_id,
                    to_index: params.to_index,
                },
            )
        }),
        Some("timeline.moveClip") => parse_params::<MoveClipParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::MoveClip {
                    clip_id: params.clip_id,
                    track_id: params.track_id,
                    start_ms: params.start_ms,
                },
            )
        }),
        Some("title.add") => parse_params::<AddTitleParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::AddTitle {
                    title: params.title,
                },
            )
        }),
        Some("title.edit") => parse_params::<EditTitleParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::EditTitle {
                    title_id: params.title_id,
                    changes: params.changes,
                },
            )
        }),
        Some("title.remove") => parse_params::<RemoveTitleParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::RemoveTitle {
                    title_id: params.title_id,
                },
            )
        }),
        Some("transition.add") => parse_params::<AddTransitionParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::AddTransition {
                    kind: params.transition,
                    duration_ms: params.duration_ms,
                },
            )
        }),
        Some("transition.resize") => {
            parse_params::<ResizeTransitionParams>(params).and_then(|params| {
                apply_edit(
                    editor,
                    session,
                    params.expected_revision.as_deref(),
                    TimelineEdit::ResizeTransition {
                        transition_id: params.transition_id,
                        duration_ms: params.duration_ms,
                    },
                )
            })
        }
        Some("transition.remove") => {
            parse_params::<RemoveTransitionParams>(params).and_then(|params| {
                apply_edit(
                    editor,
                    session,
                    params.expected_revision.as_deref(),
                    TimelineEdit::RemoveTransition {
                        transition_id: params.transition_id,
                    },
                )
            })
        }
        Some("timeline.undo" | "timeline.redo") => {
            parse_params::<RevisionParams>(params).and_then(|params| {
                apply_edit(
                    editor,
                    session,
                    params.expected_revision.as_deref(),
                    if method == Some("timeline.redo") {
                        TimelineEdit::Redo
                    } else {
                        TimelineEdit::Undo
                    },
                )
            })
        }
        Some("render.preview") => parse_params::<RevisionParams>(params).and_then(|params| {
            start_render(backend, params.expected_revision.as_deref(), None, None)
        }),
        Some("render.export") => parse_params::<ExportParams>(params).and_then(|params| {
            start_render(
                backend,
                params.expected_revision.as_deref(),
                Some(params.path),
                params.settings,
            )
        }),
        Some("render.status") => parse_params::<JobParams>(params).and_then(|params| {
            backend
                .jobs
                .status(params.job_id)
                .map_err(job_error)
                .and_then(encode)
        }),
        Some("render.cancel") => parse_params::<JobParams>(params).and_then(|params| {
            backend
                .jobs
                .cancel(params.job_id)
                .map_err(job_error)
                .and_then(encode)
        }),
        _ => Err((-32601, "Method not found".to_owned())),
    };
    if backend.editor.revision() != old_revision {
        backend
            .jobs
            .invalidate_previews(&revision(&backend.editor, &backend.session));
    }

    id.map(|id| match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => failure(id, code, &message),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaveformParams {
    clip_id: u64,
    bins: usize,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClipAudioParams {
    clip_id: u64,
    gain_percent: Option<u16>,
    muted: Option<bool>,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrackMuteParams {
    track_id: u64,
    muted: bool,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RelinkClipParams {
    clip_id: u64,
    path: PathBuf,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThumbnailParams {
    path: PathBuf,
    time_ms: u64,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectMediaParams {
    path: PathBuf,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppendClipsParams {
    paths: Vec<PathBuf>,
    track_id: u64,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppendClipParams {
    path: PathBuf,
    track_id: u64,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectPathParams {
    path: PathBuf,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrimParams {
    clip_id: u64,
    source_in_ms: u64,
    source_out_ms: u64,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrimEdgeParams {
    clip_id: u64,
    edge: ClipEdge,
    time_ms: u64,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SplitClipParams {
    clip_id: u64,
    time_ms: u64,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveClipParams {
    clip_id: u64,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReorderParams {
    clip_id: u64,
    to_index: usize,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddTrackParams {
    kind: TrackKind,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveTrackParams {
    track_id: u64,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReorderTrackParams {
    track_id: u64,
    to_index: usize,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveClipParams {
    clip_id: u64,
    track_id: u64,
    start_ms: u64,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlaceClipParams {
    path: PathBuf,
    track_id: u64,
    start_ms: u64,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddTitleParams {
    title: TitleSpec,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditTitleParams {
    title_id: u64,
    changes: TitlePatch,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveTitleParams {
    title_id: u64,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddTransitionParams {
    transition: TransitionKind,
    duration_ms: u64,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResizeTransitionParams {
    transition_id: u64,
    duration_ms: u64,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveTransitionParams {
    transition_id: u64,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevisionParams {
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportParams {
    path: PathBuf,
    expected_revision: Option<String>,
    settings: Option<SettingsPatch>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsParams {
    settings: SettingsPatch,
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobParams {
    job_id: u64,
}

fn parse_params<T: DeserializeOwned>(params: Option<&Value>) -> Result<T, (i64, String)> {
    match params {
        Some(params) if params.is_object() => {
            T::deserialize(params).map_err(|error| (-32602, format!("Invalid params: {error}")))
        }
        None => {
            T::deserialize(&json!({})).map_err(|error| (-32602, format!("Invalid params: {error}")))
        }
        _ => Err((-32602, "Expected named parameters".to_owned())),
    }
}

fn apply_edit(
    editor: &mut Editor,
    session: &str,
    expected_revision: Option<&str>,
    edit: TimelineEdit,
) -> Result<Value, (i64, String)> {
    check_revision(expected_revision, &revision(editor, session))?;
    let project = match edit {
        TimelineEdit::AppendClip { path, track_id } => editor.append_clip(&path, track_id),
        TimelineEdit::AppendClips { paths, track_id } => editor.append_clips(&paths, track_id),
        TimelineEdit::RelinkClip { clip_id, path } => editor.relink_clip(clip_id, &path),
        TimelineEdit::SetSettings { settings } => editor.set_settings(settings),
        TimelineEdit::SetClipAudio {
            clip_id,
            gain_percent,
            muted,
        } => editor.set_clip_audio(clip_id, gain_percent, muted),
        TimelineEdit::SetTrackMute { track_id, muted } => editor.set_track_mute(track_id, muted),
        TimelineEdit::Trim {
            clip_id,
            source_in_ms,
            source_out_ms,
        } => editor.trim(clip_id, source_in_ms, source_out_ms),
        TimelineEdit::TrimEdge {
            clip_id,
            edge,
            time_ms,
        } => editor.trim_edge(clip_id, edge, time_ms),
        TimelineEdit::SplitClip { clip_id, time_ms } => editor.split_clip(clip_id, time_ms),
        TimelineEdit::RemoveClip { clip_id } => editor.remove_clip(clip_id),
        TimelineEdit::Reorder { clip_id, to_index } => editor.reorder(clip_id, to_index),
        TimelineEdit::AddTrack { kind } => editor.add_track(kind),
        TimelineEdit::RemoveTrack { track_id } => editor.remove_track(track_id),
        TimelineEdit::ReorderTrack { track_id, to_index } => {
            editor.reorder_track(track_id, to_index)
        }
        TimelineEdit::MoveClip {
            clip_id,
            track_id,
            start_ms,
        } => editor.move_clip(clip_id, track_id, start_ms),
        TimelineEdit::AddTitle { title } => editor.add_title(title),
        TimelineEdit::EditTitle { title_id, changes } => editor.edit_title(title_id, changes),
        TimelineEdit::RemoveTitle { title_id } => editor.remove_title(title_id),
        TimelineEdit::AddTransition { kind, duration_ms } => {
            editor.add_transition(kind, duration_ms)
        }
        TimelineEdit::ResizeTransition {
            transition_id,
            duration_ms,
        } => editor.resize_transition(transition_id, duration_ms),
        TimelineEdit::RemoveTransition { transition_id } => editor.remove_transition(transition_id),
        TimelineEdit::Undo => editor.undo(),
        TimelineEdit::Redo => editor.redo(),
    }
    .map_err(project_error)?;
    encode(snapshot(project, editor, session))
}

fn place_clip(
    editor: &mut Editor,
    session: &str,
    params: PlaceClipParams,
) -> Result<Value, (i64, String)> {
    check_revision(
        params.expected_revision.as_deref(),
        &revision(editor, session),
    )?;
    if !params.path.is_absolute() {
        return Err((-32602, "Expected an absolute media path".to_owned()));
    }
    let project = editor
        .place_clip(&params.path, params.track_id, params.start_ms)
        .map_err(project_error)?;
    encode(snapshot(project, editor, session))
}

fn start_render(
    backend: &mut Backend,
    expected_revision: Option<&str>,
    destination: Option<PathBuf>,
    settings: Option<SettingsPatch>,
) -> Result<Value, (i64, String)> {
    let current = revision(&backend.editor, &backend.session);
    check_revision(expected_revision, &current)?;
    if destination.as_ref().is_some_and(|path| !path.is_absolute()) {
        return Err((-32602, "Expected an absolute output path".to_owned()));
    }
    let project = backend.editor.timeline().map_err(project_error)?;
    backend
        .jobs
        .start(project, current, destination, settings)
        .map_err(job_error)
        .and_then(encode)
}

fn check_revision(expected: Option<&str>, current: &str) -> Result<(), (i64, String)> {
    if expected.is_some_and(|expected| expected != current) {
        return Err((
            -32005,
            "Timeline changed. Refresh it before continuing.".to_owned(),
        ));
    }
    Ok(())
}

fn snapshot(project: Project, editor: &Editor, session: &str) -> TimelineSnapshot {
    TimelineSnapshot {
        project,
        path: editor.active_path().map(Path::to_owned),
        document_id: editor
            .activation_revision()
            .map(|revision| format!("{session}-{revision:x}")),
        revision: revision(editor, session),
        can_undo: editor.history_availability().0,
        can_redo: editor.history_availability().1,
    }
}

fn revision(editor: &Editor, session: &str) -> String {
    format!("{session}-{:x}", editor.revision())
}

fn rpc_project(
    project: Result<Project, crate::model::ProjectError>,
) -> Result<Value, (i64, String)> {
    project.map_err(project_error).and_then(encode)
}

fn encode(value: impl Serialize) -> Result<Value, (i64, String)> {
    serde_json::to_value(value).map_err(|_| (-32603, "Internal error".to_owned()))
}

fn path_param(params: Option<&Value>) -> Result<&Path, (i64, String)> {
    params
        .and_then(Value::as_object)
        .filter(|params| params.len() == 1)
        .and_then(|params| params.get("path"))
        .and_then(Value::as_str)
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| (-32602, "Expected one absolute path parameter".to_owned()))
}

fn empty_params(params: &Value) -> bool {
    params.as_object().is_some_and(|params| params.is_empty())
        || params.as_array().is_some_and(|params| params.is_empty())
}

fn project_error(error: crate::model::ProjectError) -> (i64, String) {
    (error.rpc_code(), error.to_string())
}

fn job_error(error: JobError) -> (i64, String) {
    (error.rpc_code(), error.to_string())
}

fn failure(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}
