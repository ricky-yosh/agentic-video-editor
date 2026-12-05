//! Explicit discovery of local AVE backends that opted into publication.

use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::process::geteuid;
use serde::{Deserialize, Serialize};

use crate::rpc::Client;

/// Identity and current project reported by a backend.
#[derive(Debug, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Unique identity of this backend process.
    pub id: String,
    /// Canonical path of the active project, if the backend has opened one.
    pub project: Option<PathBuf>,
    /// Opaque token identifying the current timeline revision.
    pub revision: String,
}

/// A published backend whose socket answered an identity check.
#[derive(Debug, Serialize)]
pub struct Session {
    /// Unix socket to pass to a local client.
    pub socket: PathBuf,
    /// Current session identity and project.
    #[serde(flatten)]
    pub info: SessionInfo,
}

pub(crate) struct Registration(PathBuf);

impl Registration {
    pub(crate) fn publish(id: &str, socket: &Path) -> io::Result<Self> {
        let socket = fs::canonicalize(socket)?;
        check_socket(&socket)?;
        let directory = registry_path()?;
        let parent = directory.parent().expect("registry has a parent");
        create_directory(parent)?;
        check_registry_parent(parent)?;
        create_directory(&directory)?;
        check_registry(&directory)?;

        let entry = directory.join(format!("{id}.json"));
        let mut temp = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut temp, &socket)?;
        temp.persist_noclobber(&entry)
            .map_err(|error| error.error)?;
        Ok(Self(entry))
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Lists verifiably live backends with an open project, ordered by session ID.
///
/// # Errors
/// Returns an error if the registry exists but cannot be read safely.
pub fn list() -> io::Result<Vec<Session>> {
    let directory = registry_path()?;
    match check_registry(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    let mut sessions = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(id) = filename
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
        else {
            continue;
        };
        if let Ok(session) = resolve_entry(id, &entry.path()) {
            sessions.push(session);
        }
    }
    sessions.sort_unstable_by(|a, b| a.info.id.cmp(&b.info.id));
    Ok(sessions)
}

/// Resolves exactly the requested published session after a fresh identity check.
///
/// # Errors
/// Returns an error if the selected session is invalid, unavailable, or has no open project.
pub fn resolve(id: &str) -> io::Result<Session> {
    if !valid_id(id) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "Invalid AVE session ID",
        ));
    }
    let directory = registry_path()?;
    check_registry(&directory).map_err(|error| unavailable(id, error))?;
    resolve_entry(id, &directory.join(format!("{id}.json"))).map_err(|error| unavailable(id, error))
}

fn resolve_entry(id: &str, entry: &Path) -> io::Result<Session> {
    let metadata = fs::symlink_metadata(entry)?;
    if !valid_id(id) || !metadata.is_file() || !owned_private(&metadata) || metadata.len() > 4096 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "Invalid session record",
        ));
    }
    let socket: PathBuf = serde_json::from_slice(&fs::read(entry)?)?;
    check_socket(&socket)?;
    let info = Client::new(socket.clone())
        .probe_session()
        .map_err(io::Error::other)?;
    if info.id != id || info.project.is_none() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "Session identity or active project changed",
        ));
    }
    Ok(Session { socket, info })
}

fn unavailable(id: &str, cause: io::Error) -> io::Error {
    io::Error::new(
        cause.kind(),
        format!("AVE session {id} is unavailable ({cause}). Run sessions to find a live ID."),
    )
}

fn valid_id(id: &str) -> bool {
    id.len() <= 64
        && id.split_once('-').is_some_and(|(pid, time)| {
            [pid, time]
                .into_iter()
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_hexdigit()))
        })
}

fn registry_path() -> io::Result<PathBuf> {
    let home = std::env::home_dir().ok_or_else(|| {
        io::Error::new(ErrorKind::NotFound, "No home directory for AVE discovery")
    })?;
    Ok(fs::canonicalize(home)?.join(".ave/sessions"))
}

fn create_directory(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

fn check_registry(path: &Path) -> io::Result<()> {
    check_registry_parent(path.parent().expect("registry has a parent"))?;
    check_private_directory(path)
}

fn check_registry_parent(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.uid() != geteuid().as_raw()
        || metadata.permissions().mode() & 0o022 != 0
    {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "{} must be owned by this user and writable only by its owner",
                path.display()
            ),
        ));
    }
    check_ancestors(path)
}

fn check_socket(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !path.is_absolute() || !metadata.file_type().is_socket() || !owned_private(&metadata) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "Session socket must be private and owned by this user",
        ));
    }
    let parent = path.parent().expect("absolute socket path has a parent");
    check_private_directory(parent)?;
    check_ancestors(&fs::canonicalize(parent)?)
}

fn check_private_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || !owned_private(&metadata) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "{} must be a private directory owned by this user",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn owned_private(metadata: &fs::Metadata) -> bool {
    metadata.uid() == geteuid().as_raw() && metadata.permissions().mode() & 0o077 == 0
}

fn check_ancestors(path: &Path) -> io::Result<()> {
    let user = geteuid().as_raw();
    for directory in path.ancestors().skip(1) {
        let metadata = fs::metadata(directory)?;
        let mode = metadata.permissions().mode();
        if (metadata.uid() != user && metadata.uid() != 0)
            || (mode & 0o022 != 0 && mode & 0o1000 == 0)
        {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "{} cannot safely contain AVE session data",
                    directory.display()
                ),
            ));
        }
    }
    Ok(())
}
