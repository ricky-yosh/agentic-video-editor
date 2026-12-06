//! Background render jobs and the lifecycle of their staged media files.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tempfile::{Builder, NamedTempFile};
use thiserror::Error;

use crate::model::Project;
use crate::render::{RenderProfile, render};
use crate::settings::{RenderSettings, SettingsError, SettingsPatch};

const MAX_WORKERS: usize = 2;
const MAX_JOBS: usize = 32;

/// Whether the backend renders an ephemeral preview or a saved export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    /// Creates a temporary MP4 for the active timeline revision.
    Preview,
    /// Creates an MP4 at a new destination path.
    Export,
}

/// The current lifecycle state of a render job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// The backend is probing or rendering the timeline snapshot.
    Running,
    /// The rendered file is available at the reported output path.
    Succeeded,
    /// The render or output publication failed.
    Failed,
    /// Cancellation was accepted before successful publication.
    Cancelled,
    /// The preview's timeline revision is no longer active.
    Stale,
}

/// The status and result of a backend render job.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct JobInfo {
    /// Identifier used to query or cancel the job.
    pub id: u64,
    /// Whether this job renders a preview or export.
    pub kind: JobKind,
    /// The current job state.
    pub state: JobState,
    /// Real encoded timeline progress (0–99 while rendering, 100 after publication).
    #[serde(default)]
    pub progress_percent: Option<u8>,
    /// The timeline revision used to start the job.
    pub revision: String,
    /// The dimensions and frame rate resolved when the job started.
    pub settings: RenderSettings,
    /// The completed file path while the job is successful.
    pub output: Option<PathBuf>,
    /// Details of a render or publication failure.
    pub error: Option<String>,
}

#[derive(Debug, Error)]
pub(crate) enum JobError {
    #[error("cannot render an empty timeline")]
    EmptyTimeline,
    #[error("render workers are busy; wait for an existing job to finish")]
    Busy,
    #[error("render job {0} does not exist")]
    Unknown(u64),
    #[error("render job identifier overflow")]
    IdOverflow,
    #[error("invalid render settings: {0}")]
    InvalidSettings(#[from] SettingsError),
    #[error("export destination must be an absolute path ending in .mp4")]
    InvalidDestination,
    #[error("export destination is a source file: {}", .0.display())]
    SourceDestination(PathBuf),
    #[error("export destination already exists: {}", .0.display())]
    ExistingDestination(PathBuf),
    #[error("{operation} {}: {source}", .path.display())]
    Output {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot start render worker: {0}")]
    Spawn(#[source] io::Error),
    #[error("render job state is unavailable")]
    Unavailable,
}

impl JobError {
    pub(crate) fn rpc_code(&self) -> i64 {
        -32006
    }
}

#[derive(Debug, Default)]
pub(crate) struct JobManager {
    next_id: Option<u64>,
    jobs: BTreeMap<u64, Job>,
}

#[derive(Debug)]
struct Job {
    shared: Arc<SharedJob>,
    worker: Option<JoinHandle<()>>,
}

#[derive(Debug)]
struct SharedJob {
    cancelled: AtomicBool,
    data: Mutex<JobData>,
}

#[derive(Debug)]
struct JobData {
    info: JobInfo,
    preview: Option<NamedTempFile>,
}

impl JobManager {
    pub(crate) fn start(
        &mut self,
        project: Project,
        revision: String,
        destination: Option<PathBuf>,
        settings: Option<SettingsPatch>,
    ) -> Result<JobInfo, JobError> {
        self.reap_workers();
        if project.clips.is_empty() && project.titles.is_empty() {
            return Err(JobError::EmptyTimeline);
        }
        if self
            .jobs
            .values()
            .filter(|job| job.worker.is_some())
            .count()
            >= MAX_WORKERS
        {
            return Err(JobError::Busy);
        }

        let destination = destination
            .as_deref()
            .map(|path| export_path(path, &project))
            .transpose()?;
        let kind = if destination.is_some() {
            JobKind::Export
        } else {
            JobKind::Preview
        };
        let settings = match kind {
            JobKind::Preview => {
                project.settings.validate()?;
                project.settings.preview()
            }
            JobKind::Export => {
                let resolved = settings.unwrap_or_default().apply_to(project.settings);
                resolved.validate()?;
                resolved
            }
        };
        let output_dir = destination
            .as_deref()
            .and_then(Path::parent)
            .map_or_else(std::env::temp_dir, Path::to_path_buf);
        let stage = Builder::new()
            .prefix(".ave-render-")
            .suffix(".mp4")
            .tempfile_in(&output_dir)
            .map_err(|source| JobError::Output {
                operation: "stage render in",
                path: output_dir,
                source,
            })?;
        if stage.path().to_str().is_none() {
            return Err(JobError::Output {
                operation: "stage render at",
                path: stage.path().to_owned(),
                source: io::Error::new(io::ErrorKind::InvalidInput, "path must be UTF-8"),
            });
        }

        let id = self.next_id.unwrap_or_else(first_job_id);
        let next_id = id.checked_add(1).ok_or(JobError::IdOverflow)?;
        let info = JobInfo {
            id,
            kind,
            state: JobState::Running,
            progress_percent: None,
            revision,
            settings,
            output: None,
            error: None,
        };
        let shared = Arc::new(SharedJob {
            cancelled: AtomicBool::new(false),
            data: Mutex::new(JobData {
                info: info.clone(),
                preview: None,
            }),
        });
        let worker = {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name(format!("ave-render-{id}"))
                .spawn(move || run_job(&project, kind, settings, destination, stage, &shared))
                .map_err(JobError::Spawn)?
        };
        self.next_id = Some(next_id);
        if self.jobs.len() >= MAX_JOBS
            && let Some((&oldest, _)) = self.jobs.iter().find(|(_, job)| job.worker.is_none())
        {
            self.jobs.remove(&oldest);
        }
        self.jobs.insert(
            id,
            Job {
                shared,
                worker: Some(worker),
            },
        );
        Ok(info)
    }

    pub(crate) fn status(&mut self, id: u64) -> Result<JobInfo, JobError> {
        self.reap_workers();
        let job = self.jobs.get(&id).ok_or(JobError::Unknown(id))?;
        Ok(job.shared.lock()?.info.clone())
    }

    pub(crate) fn cancel(&mut self, id: u64) -> Result<JobInfo, JobError> {
        self.reap_workers();
        let job = self.jobs.get(&id).ok_or(JobError::Unknown(id))?;
        let mut data = job.shared.lock()?;
        if data.info.state == JobState::Running {
            job.shared.cancelled.store(true, Ordering::Relaxed);
            data.info.state = JobState::Cancelled;
        }
        Ok(data.info.clone())
    }

    pub(crate) fn invalidate_previews(&mut self, revision: &str) {
        self.reap_workers();
        for job in self.jobs.values() {
            let Ok(mut data) = job.shared.lock() else {
                continue;
            };
            if data.info.kind == JobKind::Preview
                && data.info.revision != revision
                && matches!(data.info.state, JobState::Running | JobState::Succeeded)
            {
                job.shared.cancelled.store(true, Ordering::Relaxed);
                data.info.state = JobState::Stale;
                data.info.output = None;
                data.preview = None;
            }
        }
    }

    fn reap_workers(&mut self) {
        for job in self.jobs.values_mut() {
            if job.worker.as_ref().is_some_and(JoinHandle::is_finished)
                && let Some(worker) = job.worker.take()
                && worker.join().is_err()
                && let Ok(mut data) = job.shared.lock()
                && data.info.state == JobState::Running
            {
                data.fail("render worker stopped unexpectedly".to_owned());
            }
        }
    }
}

impl Drop for JobManager {
    fn drop(&mut self) {
        for job in self.jobs.values() {
            job.shared.cancelled.store(true, Ordering::Relaxed);
        }
        for job in self.jobs.values_mut() {
            if let Some(worker) = job.worker.take() {
                let _ = worker.join();
            }
        }
    }
}

impl SharedJob {
    fn lock(&self) -> Result<MutexGuard<'_, JobData>, JobError> {
        self.data.lock().map_err(|_| JobError::Unavailable)
    }
}

impl JobData {
    fn fail(&mut self, error: String) {
        self.info.state = JobState::Failed;
        self.info.error = Some(error);
    }

    fn succeed(&mut self, output: PathBuf) {
        self.info.state = JobState::Succeeded;
        self.info.progress_percent = Some(100);
        self.info.output = Some(output);
    }
}

fn run_job(
    project: &Project,
    kind: JobKind,
    settings: RenderSettings,
    destination: Option<PathBuf>,
    stage: NamedTempFile,
    shared: &SharedJob,
) {
    let profile = match kind {
        JobKind::Preview => RenderProfile::Preview,
        JobKind::Export => RenderProfile::Export,
    };
    let report = |percent: u8| {
        if let Ok(mut data) = shared.lock()
            && data.info.state == JobState::Running
        {
            data.info.progress_percent = Some(data.info.progress_percent.unwrap_or(0).max(percent));
        }
    };
    let result = render(
        project,
        profile,
        settings,
        stage.path(),
        &shared.cancelled,
        &report,
    )
    .map_err(|error| error.to_string())
    .and_then(|()| {
        if shared.cancelled.load(Ordering::Relaxed) {
            return Ok(());
        }
        check_rendered_file(stage.path(), kind)
    });
    finish_job(destination, stage, shared, result);
}

fn check_rendered_file(path: &Path, kind: JobKind) -> Result<(), String> {
    let file = fs::File::options()
        .write(true)
        .open(path)
        .map_err(|error| format!("cannot open rendered output: {error}"))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect rendered output: {error}"))?;
    if metadata.len() == 0 {
        return Err("rendered output is empty".to_owned());
    }
    if kind == JobKind::Export {
        file.sync_all()
            .map_err(|error| format!("cannot sync rendered output: {error}"))?;
    }
    Ok(())
}

fn finish_job(
    destination: Option<PathBuf>,
    stage: NamedTempFile,
    shared: &SharedJob,
    result: Result<(), String>,
) {
    // Cancellation and publication use the same lock. The first terminal transition wins.
    let Ok(mut data) = shared.lock() else {
        return;
    };
    if data.info.state != JobState::Running || shared.cancelled.load(Ordering::Relaxed) {
        return;
    }
    if let Err(error) = result {
        data.fail(error);
        return;
    }

    match destination {
        Some(destination) => match stage.persist_noclobber(&destination) {
            Ok(_) => data.succeed(destination),
            Err(error) => data.fail(format!(
                "cannot publish export {}: {}",
                destination.display(),
                error.error
            )),
        },
        None => {
            data.succeed(stage.path().to_owned());
            data.preview = Some(stage);
        }
    }
}

fn first_job_id() -> u64 {
    // Seed process-local IDs so a client holding an earlier daemon's ID cannot
    // normally query or cancel a new daemon's first job.
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_micros()).ok())
        .unwrap_or(1)
}

fn export_path(path: &Path, project: &Project) -> Result<PathBuf, JobError> {
    if !path.is_absolute()
        || path.to_str().is_none()
        || !path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("mp4"))
    {
        return Err(JobError::InvalidDestination);
    }
    let parent = path.parent().ok_or(JobError::InvalidDestination)?;
    let name = path.file_name().ok_or(JobError::InvalidDestination)?;
    let parent = parent.canonicalize().map_err(|source| JobError::Output {
        operation: "resolve export directory",
        path: parent.to_owned(),
        source,
    })?;
    let path = parent.join(name);
    if project.clips.iter().any(|clip| clip.path == path) {
        return Err(JobError::SourceDestination(path));
    }
    match fs::symlink_metadata(&path) {
        Ok(_) => Err(JobError::ExistingDestination(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path),
        Err(source) => Err(JobError::Output {
            operation: "inspect export destination",
            path,
            source,
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::model::Editor;
    use crate::title::TitleSpec;

    fn jobs_with_running_job(kind: JobKind) -> JobManager {
        let mut jobs = JobManager::default();
        jobs.jobs.insert(
            1,
            Job {
                shared: Arc::new(SharedJob {
                    cancelled: AtomicBool::new(false),
                    data: Mutex::new(JobData {
                        info: JobInfo {
                            id: 1,
                            kind,
                            state: JobState::Running,
                            progress_percent: None,
                            revision: "r1".to_owned(),
                            settings: RenderSettings::default(),
                            output: None,
                            error: None,
                        },
                        preview: None,
                    }),
                }),
                worker: None,
            },
        );
        jobs
    }

    #[test]
    fn invalid_export_settings_do_not_stage_or_allocate_a_job() {
        let directory = tempfile::tempdir().expect("test output directory");
        let mut editor = Editor::default();
        editor
            .create(&directory.path().join("project.json"))
            .expect("create test project");
        let project = editor
            .add_title(TitleSpec {
                text: "Test".to_owned(),
                ..TitleSpec::default()
            })
            .expect("add renderable title");
        let destination = directory.path().join("output.mp4");
        let mut jobs = JobManager::default();
        let result = jobs.start(
            project,
            "r1".to_owned(),
            Some(destination.clone()),
            Some(SettingsPatch {
                width: Some(1921),
                ..SettingsPatch::default()
            }),
        );

        assert!(matches!(result, Err(JobError::InvalidSettings(_))));
        assert!(jobs.jobs.is_empty() && jobs.next_id.is_none());
        assert!(!destination.exists());
        assert!(!directory.path().read_dir().unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".ave-render-")
        }));
    }

    #[test]
    fn cancelled_job_cannot_publish_and_late_cancel_preserves_export() {
        let directory = tempfile::tempdir().expect("test output directory");
        let destination = directory.path().join("output.mp4");
        let mut jobs = jobs_with_running_job(JobKind::Export);
        let staging = NamedTempFile::new_in(directory.path()).expect("stage cancelled export");
        let stage_path = staging.path().to_owned();
        assert_eq!(jobs.cancel(1).unwrap().state, JobState::Cancelled);
        finish_job(
            Some(destination.clone()),
            staging,
            &jobs.jobs[&1].shared,
            Ok(()),
        );
        assert!(!stage_path.exists(), "cancelled staging must be cleaned");
        assert!(!destination.exists(), "cancelled export must not publish");

        let mut jobs = jobs_with_running_job(JobKind::Export);
        let mut staging = NamedTempFile::new_in(directory.path()).expect("stage export");
        staging.write_all(b"rendered").expect("write mock render");
        finish_job(
            Some(destination.clone()),
            staging,
            &jobs.jobs[&1].shared,
            Ok(()),
        );
        assert_eq!(jobs.cancel(1).unwrap().state, JobState::Succeeded);
        assert_eq!(fs::read(&destination).unwrap(), b"rendered");
    }

    #[test]
    fn export_never_replaces_a_destination_created_during_render() {
        let directory = tempfile::tempdir().expect("test output directory");
        let destination = directory.path().join("output.mp4");
        let mut jobs = jobs_with_running_job(JobKind::Export);
        let staging = NamedTempFile::new_in(directory.path()).expect("stage export");
        fs::write(&destination, b"original").expect("create a competing destination");

        finish_job(
            Some(destination.clone()),
            staging,
            &jobs.jobs[&1].shared,
            Ok(()),
        );

        let status = jobs.status(1).unwrap();
        assert_eq!(status.state, JobState::Failed);
        assert!(status.error.unwrap().contains("cannot publish export"));
        assert_eq!(fs::read(&destination).unwrap(), b"original");
    }

    #[test]
    fn timeline_change_invalidates_running_and_completed_previews() {
        let mut running = jobs_with_running_job(JobKind::Preview);
        let staging = NamedTempFile::new().expect("stage running preview");
        running.invalidate_previews("r2");
        assert!(running.jobs[&1].shared.cancelled.load(Ordering::Relaxed));
        finish_job(None, staging, &running.jobs[&1].shared, Ok(()));
        assert_eq!(running.status(1).unwrap().state, JobState::Stale);

        let mut completed = jobs_with_running_job(JobKind::Preview);
        let staging = NamedTempFile::new().expect("stage completed preview");
        finish_job(None, staging, &completed.jobs[&1].shared, Ok(()));
        let output = completed.status(1).unwrap().output.unwrap();
        completed.invalidate_previews("r1");
        assert!(output.exists(), "same revision retains successful preview");
        completed.invalidate_previews("r2");
        let status = completed.status(1).unwrap();
        assert_eq!(status.state, JobState::Stale);
        assert!(status.output.is_none());
        assert!(!output.exists(), "stale preview file must be cleaned");
    }
}
