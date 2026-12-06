//! Local recent-project preferences, separate from project documents and session state.
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::session::{check_registry_parent, create_directory, owned_private};

const LIMIT: usize = 12;
const MAX_BYTES: u64 = 64 * 1024;
const FILE: &str = "recent-projects.json";
const LOCK: &str = "recent-projects.lock";

/// Recent paths ordered most recently used first.
#[derive(Default)]
pub struct RecentProjects {
    directory: Option<PathBuf>,
    paths: Vec<PathBuf>,
    pending: Vec<PathBuf>,
}

impl RecentProjects {
    /// Load user preferences, falling back to an in-memory list if unavailable.
    pub fn from_home() -> Self {
        let directory = std::env::home_dir()
            .and_then(|home| home.canonicalize().ok())
            .map(|home| home.join(".ave"));
        let mut recent = Self {
            directory,
            paths: Vec::new(),
            pending: Vec::new(),
        };
        let _ = recent.refresh();
        recent
    }

    /// Load preferences from an explicit directory (useful for isolated clients/tests).
    pub fn at_dir(directory: PathBuf) -> Self {
        let mut recent = Self {
            directory: Some(directory),
            paths: Vec::new(),
            pending: Vec::new(),
        };
        let _ = recent.refresh();
        recent
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Merge in updates from other AVE windows without rewriting the file.
    pub fn refresh(&mut self) -> io::Result<()> {
        let Some(directory) = &self.directory else {
            return Ok(());
        };
        match check_registry_parent(directory) {
            Ok(()) => {
                let mut persisted = read_paths(directory)?;
                for path in self.pending.iter().rev() {
                    promote(&mut persisted, path);
                }
                self.paths = persisted;
                Ok(())
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Record a successfully activated absolute project path. A preference storage
    /// failure never affects the open document; the current window retains the path.
    pub fn record(&mut self, path: &Path) -> io::Result<()> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Recent project path must be absolute",
            ));
        }
        promote(&mut self.paths, path);
        let Some(directory) = &self.directory else {
            return Ok(());
        };
        promote(&mut self.pending, path);
        if !directory.is_absolute() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Recent project directory must be absolute",
            ));
        }
        let parent = directory.parent().ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidInput,
                "Expected preference directory parent",
            )
        })?;
        check_registry_parent(parent)?;
        create_directory(directory)?;
        check_registry_parent(directory)?;
        let lock_path = directory.join(LOCK);
        match fs::symlink_metadata(&lock_path) {
            Ok(metadata) if !metadata.is_file() || !owned_private(&metadata) => {
                return Err(unsafe_file(&lock_path));
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)?;
        if !owned_private(&lock.metadata()?) {
            return Err(unsafe_file(&lock_path));
        }
        let deadline = Instant::now() + Duration::from_millis(150);
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        let mut paths = read_paths(directory)?;
        for path in self.pending.iter().rev() {
            promote(&mut paths, path);
        }
        let data = serde_json::to_vec(&paths)?;
        if data.len() as u64 > MAX_BYTES {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "Recent project list is too large",
            ));
        }
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(&data)?;
        file.as_file().sync_all()?;
        file.persist(directory.join(FILE))
            .map_err(|error| error.error)?;
        self.paths = paths;
        self.pending.clear();
        Ok(())
    }
}

fn unsafe_file(path: &Path) -> io::Error {
    io::Error::new(
        ErrorKind::PermissionDenied,
        format!(
            "{} is not a private regular AVE preference file",
            path.display()
        ),
    )
}

fn read_paths(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let path = directory.join(FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || !owned_private(&metadata) {
        return Err(unsafe_file(&path));
    }
    let mut data = Vec::new();
    File::open(&path)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "Recent project list is too large",
        ));
    }
    let paths: Vec<PathBuf> = serde_json::from_slice(&data)?;
    let mut unique = Vec::new();
    for path in paths {
        if path.is_absolute() && !unique.contains(&path) {
            unique.push(path);
            if unique.len() == LIMIT {
                break;
            }
        }
    }
    Ok(unique)
}

fn promote(paths: &mut Vec<PathBuf>, path: &Path) {
    paths.retain(|entry| entry != path);
    paths.insert(0, path.to_owned());
    paths.truncate(LIMIT);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_list_is_bounded_and_deduplicated() {
        let mut recent = RecentProjects::default();
        for id in 0..20 {
            recent
                .record(&PathBuf::from(format!("/project-{id}.ave.json")))
                .unwrap();
        }
        recent.record(Path::new("/project-15.ave.json")).unwrap();
        assert_eq!(recent.paths().len(), LIMIT);
        assert_eq!(recent.paths()[0], Path::new("/project-15.ave.json"));
        assert_eq!(
            recent
                .paths()
                .iter()
                .filter(|path| *path == Path::new("/project-15.ave.json"))
                .count(),
            1
        );
    }
}

#[cfg(test)]
mod disk_tests {
    use super::*;
    #[test]
    fn contended_write_waits_and_retains_both_entries() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join(".ave");
        let mut recent = RecentProjects::at_dir(directory.clone());
        recent.record(Path::new("/first.ave.json")).unwrap();
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(directory.join(LOCK))
            .unwrap();
        lock.try_lock().unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            drop(lock);
        });
        recent.record(Path::new("/second.ave.json")).unwrap();
        release.join().unwrap();
        let reloaded = RecentProjects::at_dir(directory);
        assert_eq!(
            reloaded.paths(),
            &[
                PathBuf::from("/second.ave.json"),
                PathBuf::from("/first.ave.json")
            ]
        );
    }

    #[test]
    fn recent_preferences_merge_windows_and_preserve_invalid_data() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join(".ave");
        let mut first = RecentProjects::at_dir(directory.clone());
        let mut second = RecentProjects::at_dir(directory.clone());
        first.record(Path::new("/first.ave.json")).unwrap();
        second.record(Path::new("/second.ave.json")).unwrap();
        first.refresh().unwrap();
        assert_eq!(
            first.paths(),
            &[
                PathBuf::from("/second.ave.json"),
                PathBuf::from("/first.ave.json")
            ]
        );
        let reloaded = RecentProjects::at_dir(directory.clone());
        assert_eq!(reloaded.paths(), first.paths());
        first.record(Path::new("/first.ave.json")).unwrap();
        let file = directory.join(FILE);
        assert!(owned_private(&fs::metadata(&file).unwrap()));
        fs::write(&file, "invalid").unwrap();
        assert!(first.record(Path::new("/third.ave.json")).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "invalid");
        assert_eq!(first.paths()[0], Path::new("/third.ave.json"));
    }
}
