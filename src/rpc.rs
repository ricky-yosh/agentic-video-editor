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
use crate::model::{Editor, Project, TrackKind};
use crate::session::{Registration, SessionInfo};
use crate::settings::{RenderSettings, SettingsPatch};
use crate::title::{TitlePatch, TitleSpec};
use crate::transition::TransitionKind;

const REQUEST_LIMIT: u64 = 64 * 1024;
const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time the client waits between reads while receiving a response.
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(20);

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
    /// An opaque token that changes when the backend or active timeline changes.
    pub revision: String,
}

/// An edit to apply to the active project's timeline.
#[derive(Debug, Clone)]
pub enum TimelineEdit {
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

    /// Imports video and appends it to the active project's timeline.
    ///
    /// # Errors
    /// Returns an error if the path or the RPC request fails.
    pub fn add_clip(&self, path: &Path) -> Result<Project, ClientError> {
        self.call("timeline.addClip", self.path_params(path)?)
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
            TimelineEdit::Reorder { clip_id, to_index } => (
                "timeline.reorder",
                json!({ "clip_id": clip_id, "to_index": to_index, "expected_revision": expected_revision }),
            ),
            TimelineEdit::AddTrack { kind } => (
                "track.add",
                json!({ "kind": kind, "expected_revision": expected_revision }),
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
            TimelineEdit::Undo => (
                "timeline.undo",
                json!({ "expected_revision": expected_revision }),
            ),
        };
        self.call(method, params)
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
        Some("timeline.placeClip") => parse_params::<PlaceClipParams>(params)
            .and_then(|params| place_clip(editor, session, params)),
        Some("timeline.inspect") if params.is_none_or(empty_params) => {
            rpc_project(editor.timeline())
        }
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
        Some("timeline.undo") => parse_params::<RevisionParams>(params).and_then(|params| {
            apply_edit(
                editor,
                session,
                params.expected_revision.as_deref(),
                TimelineEdit::Undo,
            )
        }),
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
struct TrimParams {
    clip_id: u64,
    source_in_ms: u64,
    source_out_ms: u64,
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
        TimelineEdit::SetSettings { settings } => editor.set_settings(settings),
        TimelineEdit::Trim {
            clip_id,
            source_in_ms,
            source_out_ms,
        } => editor.trim(clip_id, source_in_ms, source_out_ms),
        TimelineEdit::Reorder { clip_id, to_index } => editor.reorder(clip_id, to_index),
        TimelineEdit::AddTrack { kind } => editor.add_track(kind),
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
        revision: revision(editor, session),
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
