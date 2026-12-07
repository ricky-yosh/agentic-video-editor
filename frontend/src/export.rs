//! Export jobs use independent backend snapshots and are never invalidated by timeline edits.
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ave::jobs::{JobInfo, JobKind, JobState};
use ave::rpc::{Client, ClientError};
use rune::tok::{Theme, type_};
use rune::{
    El, FileDialogOptions, Latest, ScrollSpec, TextEdit, Tx, Waker, col, row, text, text_input,
};

use crate::{State, button, message};

const POLL_INTERVAL: Duration = Duration::from_millis(400);

#[derive(Default)]
pub(super) struct Export {
    request: Latest<Result<JobInfo, ClientError>>,
    client: Option<Client>,
    job: Option<JobInfo>,
    path: Option<PathBuf>,
    source: Option<PathBuf>,
    destination_entry: TextEdit,
    destination_advanced: bool,
    revision: Option<String>,
    phase: Phase,
    next_check: Option<Instant>,
    error: Option<String>,
}

#[derive(Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    Choosing,
    Starting,
    Running,
    Cancelling,
    Terminal,
}

impl Export {
    pub(super) fn set_waker(&mut self, waker: Waker) {
        self.request.set_waker(waker);
    }

    pub(super) fn settled(&self) -> bool {
        !matches!(
            self.phase,
            Phase::Starting | Phase::Running | Phase::Cancelling
        )
    }

    pub(super) fn has_job(&self) -> bool {
        self.phase != Phase::Idle
    }

    pub(super) fn choosing(&self) -> bool {
        self.phase == Phase::Choosing
    }

    fn can_start(&self) -> bool {
        matches!(self.phase, Phase::Idle | Phase::Terminal)
    }

    fn start(&mut self, client: Client, path: PathBuf, revision: String, source: Option<PathBuf>) {
        self.phase = Phase::Starting;
        self.path = Some(path.clone());
        self.source = source;
        self.revision = Some(revision.clone());
        self.client = Some(client.clone());
        self.job = None;
        self.error = None;
        self.next_check = None;
        self.request
            .request((client, path, revision), |(client, path, revision)| {
                client.export(&path, Some(&revision))
            });
    }

    fn reveal_output(&mut self, tx: &mut Tx, key_repeat: bool) -> Result<(), String> {
        if key_repeat {
            return Ok(());
        }
        let Some(output) = self
            .job
            .as_ref()
            .filter(|job| job.kind == JobKind::Export && job.state == JobState::Succeeded)
            .and_then(|job| job.output.as_ref())
        else {
            return Ok(());
        };
        tx.reveal_path(output).map_err(|error| error.to_string())?;
        Ok(())
    }

    fn cancel(&mut self) {
        if self.phase != Phase::Running {
            return;
        }
        let (Some(client), Some(job)) = (&self.client, &self.job) else {
            return;
        };
        self.phase = Phase::Cancelling;
        self.next_check = None;
        self.request
            .request((client.clone(), job.id), |(client, id)| {
                client.cancel_job(id)
            });
    }

    pub(super) fn poll(&mut self, tx: &mut Tx) -> bool {
        let mut changed = false;
        if let Some(result) = self.request.take() {
            changed = true;
            self.accept(result);
        }
        if let Some(next) = self.next_check {
            let delay = next.saturating_duration_since(Instant::now());
            if delay.is_zero() {
                self.next_check = None;
                if let (Some(client), Some(job)) = (&self.client, &self.job) {
                    self.request
                        .request((client.clone(), job.id), |(client, id)| {
                            client.job_status(id)
                        });
                }
            } else {
                tx.wake_after(delay);
            }
        }
        changed
    }

    fn accept(&mut self, result: Result<JobInfo, ClientError>) {
        match result {
            Ok(job)
                if job.kind == JobKind::Export
                    && self.revision.as_deref() == Some(&job.revision)
                    && self
                        .job
                        .as_ref()
                        .is_none_or(|previous| previous.id == job.id) =>
            {
                self.error = None;
                if job.state == JobState::Running {
                    self.phase = Phase::Running;
                    self.next_check = Some(Instant::now() + POLL_INTERVAL);
                } else {
                    self.phase = Phase::Terminal;
                    self.next_check = None;
                }
                self.job = Some(job);
            }
            Ok(_) => {
                self.phase = Phase::Terminal;
                self.error =
                    Some("Export job identity changed; no further requests will be sent.".into());
                self.next_check = None;
            }
            Err(error) => {
                self.error = Some(error.to_string());
                // A temporary transport failure should not lose a running job or its ID.
                if self
                    .job
                    .as_ref()
                    .is_some_and(|job| job.state == JobState::Running)
                    && !matches!(
                        error,
                        ClientError::Server {
                            code: -32007 | -32006,
                            ..
                        }
                    )
                {
                    self.phase = Phase::Running;
                    self.next_check = Some(Instant::now() + POLL_INTERVAL);
                } else {
                    self.phase = Phase::Terminal;
                    self.next_check = None;
                }
            }
        }
    }

    pub(super) fn status(&self) -> &'static str {
        match self.phase {
            Phase::Idle => "Ready to export",
            Phase::Choosing => "Choose a destination…",
            Phase::Starting => "Starting export…",
            Phase::Running => {
                if self.error.is_some() {
                    "Checking export status…"
                } else {
                    "Rendering export…"
                }
            }
            Phase::Cancelling => "Cancelling export…",
            Phase::Terminal if self.error.is_some() => "Export status unavailable",
            Phase::Terminal => match self.job.as_ref().map(|job| job.state) {
                Some(JobState::Succeeded) => "Export complete",
                Some(JobState::Cancelled) => "Export cancelled",
                Some(JobState::Failed) => "Export failed",
                _ => "Export ended",
            },
        }
    }
}

impl State {
    fn export_picker_failed(&mut self, error: impl std::fmt::Display) {
        self.export.destination_advanced = true;
        self.notice = Some(format!(
            "File picker unavailable: {error}. Enter the absolute MP4 path below or use the AVE CLI export command."
        ));
    }

    fn pick_export(&mut self, tx: &mut Tx) {
        if self.busy
            || self.refresh_required
            || !self.has_renderable_timeline()
            || !self.export.can_start()
            || self.media_dialog_open
            || self.document_dialog_open
        {
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let revision = snapshot.revision.clone();
        let source = snapshot.path.clone();
        let Some((session, _)) = revision.rsplit_once('-') else {
            self.notice =
                Some("Cannot identify the backend session. Refresh before exporting.".into());
            return;
        };
        let client = self.client.pinned_to(session.to_owned());
        let directory = snapshot
            .path
            .as_ref()
            .and_then(|path| path.parent())
            .map(std::path::Path::to_owned);
        let previous = std::mem::replace(&mut self.export.phase, Phase::Choosing);
        tx.save_file(FileDialogOptions { title: "Export MP4 to a new file".into(), directory, file_name: Some("Export.mp4".into()), ..Default::default() }.filter("MP4 video", &["mp4"]),
            move |state: &mut State, result, _| {
                state.export.phase = previous;
                match result {
                    Ok(Some(path)) => {
                        if state.snapshot.as_ref().is_none_or(|snapshot| snapshot.revision != revision) || state.busy || state.refresh_required {
                            state.notice = Some("The timeline changed while the picker was open. Choose an export destination again.".into());
                        } else if !path.is_absolute() {
                            state.notice = Some("Choose an absolute output path.".into());
                        } else {
                            state.export.destination_entry = TextEdit::new(path.to_string_lossy().into_owned());
                            state.export.start(client, path, revision, source);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => state.export_picker_failed(error),
                }
            });
    }
    fn export_at_path(&mut self) {
        if self.busy
            || self.refresh_required
            || !self.has_renderable_timeline()
            || !self.export.can_start()
            || self.media_dialog_open
            || self.document_dialog_open
        {
            return;
        }
        let path = PathBuf::from(&self.export.destination_entry.text);
        if !path.is_absolute() {
            self.notice = Some("Enter an absolute MP4 destination path.".into());
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let Some((session, _)) = snapshot.revision.rsplit_once('-') else {
            self.notice =
                Some("Cannot identify the backend session. Refresh before exporting.".into());
            return;
        };
        self.export.start(
            self.client.pinned_to(session.to_owned()),
            path,
            snapshot.revision.clone(),
            snapshot.path.clone(),
        );
    }
}

fn output_label(state: JobState) -> &'static str {
    if state == JobState::Succeeded {
        "Saved to"
    } else {
        "Output"
    }
}

fn destination_label(phase: &Phase) -> &'static str {
    if matches!(phase, Phase::Starting | Phase::Running | Phase::Cancelling) {
        "Pending"
    } else {
        "Destination"
    }
}

pub(super) fn view(state: &State, palette: &Theme) -> El {
    let export = &state.export;
    let blocked = !export.can_start()
        || state.busy
        || state.refresh_required
        || !state.has_renderable_timeline()
        || state.document_dialog_open
        || state.media_dialog_open;
    let mut panel = col()
        .w_full()
        .h_full()
        .scroll(ScrollSpec::default())
        .gap(8.0)
        .child(
            text(export.status())
                .key("export-status")
                .font(type_::TITLE)
                .color(palette.text),
        );
    panel = panel.child(
        row()
            .gap(8.0)
            .child(
                crate::importer::add_button("start-export", "Export…", blocked, palette)
                    .label("Choose a destination and start exporting")
                    .help("Choose an MP4 destination and start the export")
                    .on_press_tx(State::pick_export),
            )
            .child(if export.phase == Phase::Running {
                button("cancel-export", "Cancel export", false, palette)
                    .on_press(|state: &mut State| state.export.cancel())
            } else {
                rune::el()
            }),
    );
    if let Some(error) = &export.error {
        panel = panel.child(message("export-request-error", error, palette));
    }
    if let Some(job) = &export.job
        && let Some(percent) = job.progress_percent
    {
        panel = panel
            .child(message(
                "export-progress",
                &format!("Encoded progress: {percent}%"),
                palette,
            ))
            .child(
                rune::el()
                    .w(240.0)
                    .h(6.0)
                    .radius(3.0)
                    .key("export-progress-bar")
                    .fill(palette.control_track)
                    .child(
                        rune::el()
                            .w(2.4 * percent.min(100) as f32)
                            .h_full()
                            .radius(3.0)
                            .fill(crate::appearance::accent(palette)),
                    ),
            );
    }
    if let Some(job) = &export.job {
        if let Some(error) = &job.error {
            panel = panel.child(message("export-job-error", error, palette));
        }
        if let Some(output) = &job.output {
            let mut output_row = row()
                .key("export-output-row")
                .w_full()
                .gap(8.0)
                .items_center()
                .child(
                    text(format!("{} {}", output_label(job.state), output.display()))
                        .key("export-output")
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap_anywhere()
                        .selectable(true)
                        .font(type_::BODY)
                        .color(palette.text),
                );
            if job.state == JobState::Succeeded {
                let label = if cfg!(target_os = "macos") {
                    "Show in Finder"
                } else {
                    "Show in folder"
                };
                output_row = output_row.child(
                    button("reveal-export-output", label, false, palette)
                        .label(format!("{label}: {}", output.display()))
                        .help(output.display().to_string())
                        .on_press_tx(|state: &mut State, tx| {
                            let key_repeat = tx.key_repeat();
                            if let Err(error) = state.export.reveal_output(tx, key_repeat) {
                                state.notice =
                                    Some(format!("Could not show exported file: {error}"));
                            }
                        }),
                );
            }
            panel = panel.child(output_row);
        }
        panel = panel.child(message(
            "export-job",
            &format!(
                "Job {} · {} × {} · {} fps",
                job.id, job.settings.width, job.settings.height, job.settings.fps
            ),
            palette,
        ));
    }
    if let Some(source) = &export.source {
        panel = panel.child(message(
            "export-source-project",
            &format!("Source: {}", source.display()),
            palette,
        ));
    }
    if export.job.as_ref().is_none_or(|job| job.output.is_none())
        && let Some(path) = &export.path
    {
        panel = panel.child(message(
            "export-destination",
            &format!("{}: {}", destination_label(&export.phase), path.display()),
            palette,
        ));
    }
    if let Some(snapshot) = &state.snapshot {
        let settings = snapshot.project.settings;
        panel = panel.child(message(
            "export-settings",
            &format!(
                "Next export: {} × {} · {} fps · {:.3}s · MP4",
                settings.width,
                settings.height,
                settings.fps,
                crate::cut_timeline::duration_ms(&snapshot.project) as f64 / 1000.0
            ),
            palette,
        ));
    }
    panel = panel.child(message("export-description", "Uses the saved timeline snapshot. Existing files are never overwritten. Keep AVE running until completion.", palette));
    panel = panel.child(
        button(
            "export-path-disclosure",
            if export.destination_advanced {
                "Hide manual path ▾"
            } else {
                "Enter path manually ▸"
            },
            blocked,
            palette,
        )
        .h(30.0)
        .expanded(export.destination_advanced)
        .on_press(|state: &mut State| {
            state.export.destination_advanced = !state.export.destination_advanced
        }),
    );
    if export.destination_advanced {
        panel = panel
            .child(
                text("Or enter an absolute MP4 destination")
                    .font(type_::LABEL)
                    .color(palette.text_secondary),
            )
            .child(
                row()
                    .gap(6.0)
                    .child(
                        text_input(&export.destination_entry, type_::BODY)
                            .key("export-path")
                            .label("Export destination path")
                            .single_line()
                            .h(36.0)
                            .grow(1.0)
                            .min_w(0.0)
                            .px(10.0)
                            .radius(6.0)
                            .fill(palette.bg)
                            .border(1.0, palette.card_border)
                            .color(palette.text)
                            .caret(palette.text, palette.text.alpha(0.25))
                            .focus_ring(2.0, 2.0, palette.text_secondary)
                            .disabled(blocked)
                            .read_only(blocked)
                            .on_edit(|state: &mut State| &mut state.export.destination_entry),
                    )
                    .child(
                        button("export-at-path", "Export path", blocked, palette)
                            .on_press(State::export_at_path),
                    ),
            );
    }
    panel
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(state: JobState) -> JobInfo {
        JobInfo {
            id: 7,
            kind: JobKind::Export,
            state,
            progress_percent: None,
            revision: "session-1".into(),
            settings: ave::settings::RenderSettings::default(),
            output: None,
            error: None,
        }
    }

    #[test]
    fn picker_error_opens_manual_path_and_job_paths_use_state_accurate_labels() {
        use rune::{Cx, Env, Runtime};
        let mut state = State::new();
        state.export_picker_failed("native picker unavailable");
        assert!(state.export.destination_advanced);
        assert!(
            state
                .notice
                .as_deref()
                .unwrap()
                .contains("picker unavailable")
        );

        let mut rt = Runtime::new(
            state,
            |state: &State, _: &mut Cx<State>| super::view(state, &rune::tok::theme(true)),
            (600.0, 500.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.find("export-path").is_some());

        assert_eq!(destination_label(&Phase::Starting), "Pending");
        assert_eq!(destination_label(&Phase::Running), "Pending");
        assert_eq!(destination_label(&Phase::Terminal), "Destination");
        assert_eq!(output_label(JobState::Succeeded), "Saved to");
        assert_eq!(output_label(JobState::Failed), "Output");
    }

    #[test]
    fn export_picker_cancel_and_stale_revision_do_not_start_a_job() {
        use ave::model::Editor;
        use ave::rpc::TimelineSnapshot;
        use rune::{Cx, Env, Runtime};
        let root = std::env::temp_dir().join(format!(
            "ave-export-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("project.json");
        std::fs::write(&path, format!(r#"{{"version":1,"clips":[{{"id":1,"path":"{}","start_ms":0,"duration_ms":400}}]}}"#, root.join("media.mov").display())).unwrap();
        let mut editor = Editor::default();
        let project = editor.open(&path).unwrap();
        let mut state = State::new();
        state.client = Client::new(root.join("unused.sock"));
        state.snapshot = Some(TimelineSnapshot {
            project,
            path: Some(path),
            document_id: Some("test-document".into()),
            revision: "test-1".into(),
            can_undo: false,
            can_redo: false,
        });
        fn view(state: &State, _: &mut Cx<State>) -> El {
            super::view(state, &rune::tok::theme(true))
        }
        let mut rt = Runtime::new(state, view, (400.0, 330.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("start-export").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        assert_eq!(rt.file_dialog().unwrap().0, rune::FileDialogKind::Save);
        rt.resolve_file_dialog(None).unwrap();
        rt.frame(0.016);
        assert!(!rt.state.export.has_job());
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        rt.state.snapshot.as_mut().unwrap().revision = "test-2".into();
        rt.resolve_file_dialog(Some(root.join("output.mp4")))
            .unwrap();
        rt.frame(0.016);
        assert!(!rt.state.export.has_job());
        assert!(rt.state.notice.as_deref().unwrap().contains("changed"));
        drop(rt);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reveal_uses_successful_job_output_per_activation_and_ignores_destination_draft() {
        use rune::{Env, Runtime};
        let job_output = PathBuf::from("/tmp/completed.mp4");
        let mut complete = job(JobState::Succeeded);
        complete.output = Some(job_output.clone());
        let mut state = State::new();
        state.export.job = Some(complete);
        state.export.path = Some(PathBuf::from("/tmp/editable-destination.mp4"));
        let mut rt = Runtime::new(
            state,
            |state: &State, _: &mut rune::Cx<State>| super::view(state, &rune::tok::theme(true)),
            (600.0, 500.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.find("reveal-export-output").is_some());
        rt.update(|state, tx| {
            state.export.reveal_output(tx, true).unwrap();
            state.export.reveal_output(tx, false).unwrap();
            state.export.reveal_output(tx, false).unwrap();
        });
        assert_eq!(
            rt.take_path_requests(),
            [
                rune::PathRequest {
                    path: job_output.clone(),
                    action: rune::PathAction::Reveal,
                },
                rune::PathRequest {
                    path: job_output,
                    action: rune::PathAction::Reveal,
                }
            ]
        );

        let mut failed = job(JobState::Failed);
        failed.output = Some(PathBuf::from("/tmp/partial.mp4"));
        let mut state = State::new();
        state.export.job = Some(failed);
        let mut rt = Runtime::new(
            state,
            |state: &State, _: &mut rune::Cx<State>| super::view(state, &rune::tok::theme(true)),
            (600.0, 500.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.find("reveal-export-output").is_none());
        rt.update(|state, tx| state.export.reveal_output(tx, false).unwrap());
        assert!(rt.take_path_requests().is_empty());
    }

    #[test]
    fn export_status_retains_original_snapshot_across_timeline_changes() {
        let mut export = Export {
            revision: Some("session-1".into()),
            phase: Phase::Starting,
            ..Default::default()
        };
        export.accept(Ok(job(JobState::Running)));
        assert_eq!(export.status(), "Rendering export…");
        export.accept(Err(ClientError::Server {
            code: -32603,
            message: "temporary error".into(),
        }));
        assert_eq!(export.status(), "Checking export status…");
        assert_eq!(export.job.as_ref().unwrap().id, 7);
        let mut complete = job(JobState::Succeeded);
        complete.output = Some("/tmp/output.mp4".into());
        export.accept(Ok(complete));
        assert_eq!(export.status(), "Export complete");
        assert!(export.settled());
        let mut wrong = job(JobState::Running);
        wrong.revision = "new-session-1".into();
        export.accept(Ok(wrong));
        assert!(export.error.is_some());
        assert!(export.settled());
    }

    #[test]
    fn backend_restart_disables_cancellation_and_completes_status_monitor() {
        let mut export = Export {
            revision: Some("session-1".into()),
            phase: Phase::Starting,
            ..Default::default()
        };
        export.accept(Ok(job(JobState::Running)));
        export.accept(Err(ClientError::Server {
            code: -32007,
            message: "Session changed".into(),
        }));
        assert_eq!(export.status(), "Export status unavailable");
        assert!(export.settled());
        assert!(export.next_check.is_none());
    }
}
