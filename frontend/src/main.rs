//! Native timeline controls backed by the AVE editing process.

#![forbid(unsafe_code)]

mod appearance;
mod cut_timeline;
mod documents;
mod export;
mod importer;
mod preview;
mod settings;
mod thumbnails;
mod titles;
mod tracks;
mod transitions;
mod waveform;
mod workspace;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ave::model::{Clip, ClipEdge};
use ave::rpc::{
    Client, ClientError, RESPONSE_TIMEOUT, TimelineEdit, TimelineSnapshot, default_socket,
};
use rune::tok::{Theme, type_};
use rune::{App, AppSpec, El, Latest, Spring, TextEdit, el, text};

const WINDOW_SIZE: (f32, f32) = (1200.0, 760.0);
const SESSION_SYNC_INTERVAL: Duration = Duration::from_secs(1);
const SYNC_OFFLINE_NOTICE: &str =
    "Backend connection unavailable. Retrying automatically before editing.";
const MIN_WINDOW_SIZE: (f32, f32) = (620.0, 480.0);
// Leave time for the request write and for Rune to process the response.
const HEADLESS_SETTLE_LIMIT: Duration = RESPONSE_TIMEOUT.saturating_add(Duration::from_secs(6));

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditorPanel {
    Export,
    Project,
    Clip,
    Clips,
    Tracks,
    Activity,
    Titles,
    Transitions,
    Settings,
}

impl EditorPanel {
    fn section(self) -> Self {
        match self {
            Self::Clips | Self::Tracks | Self::Activity => Self::Clip,
            panel => panel,
        }
    }
}

struct State {
    client: Client,
    document_path: TextEdit,
    document_advanced: bool,
    document_operation: bool,
    document_dialog_open: bool,
    media_dialog_open: bool,
    importer: importer::Importer,
    select_new_clip: bool,
    recent_projects: ave::recent::RecentProjects,
    recent_error: Option<String>,
    pending: Latest<Result<Option<TimelineSnapshot>, ClientError>>,
    automatic_sync: bool,
    sync_offline: bool,
    next_sync: Instant,
    snapshot: Option<TimelineSnapshot>,
    busy: bool,
    refreshing: bool,
    refresh_required: bool,
    notice: Option<String>,
    selected: Option<u64>,
    clip_inspector_mode: Option<tracks::ClipInspectorMode>,
    clip_drag: Option<cut_timeline::ClipDrag>,
    gain_drag: Option<cut_timeline::GainDrag>,
    waveforms: waveform::Waveforms,
    thumbnails: thumbnails::Thumbnails,
    timeline_zoom: u8,
    clip_gain: TextEdit,
    source_in: TextEdit,
    source_out: TextEdit,
    target_track: TextEdit,
    placement_choosing: bool,
    timeline_start: TextEdit,
    preview: preview::Preview,
    export: export::Export,
    titles: titles::TitleEditor,
    transitions: transitions::TransitionEditor,
    settings: settings::SettingsEditor,
    panel: EditorPanel,
    inspector_open: Option<bool>,
    cursor_ms: u64,
    pending_activity: Option<String>,
    activity: VecDeque<String>,
}

impl State {
    fn new() -> Self {
        Self {
            client: Client::new(default_socket()),
            document_path: TextEdit::default(),
            document_advanced: false,
            document_operation: false,
            document_dialog_open: false,
            media_dialog_open: false,
            importer: importer::Importer::default(),
            select_new_clip: false,
            recent_projects: ave::recent::RecentProjects::default(),
            recent_error: None,
            pending: Latest::default(),
            automatic_sync: false,
            sync_offline: false,
            next_sync: Instant::now() + SESSION_SYNC_INTERVAL,
            snapshot: None,
            busy: false,
            refreshing: false,
            refresh_required: false,
            notice: None,
            selected: None,
            clip_inspector_mode: None,
            clip_drag: None,
            gain_drag: None,
            waveforms: waveform::Waveforms::default(),
            thumbnails: thumbnails::Thumbnails::default(),
            timeline_zoom: 0,
            clip_gain: TextEdit::new("100"),
            source_in: TextEdit::default(),
            source_out: TextEdit::default(),
            target_track: TextEdit::default(),
            placement_choosing: false,
            timeline_start: TextEdit::default(),
            preview: preview::Preview::default(),
            export: export::Export::default(),
            titles: titles::TitleEditor::default(),
            transitions: transitions::TransitionEditor::default(),
            settings: settings::SettingsEditor::default(),
            panel: EditorPanel::Clip,
            inspector_open: None,
            cursor_ms: 0,
            pending_activity: None,
            activity: VecDeque::new(),
        }
    }

    fn refresh(&mut self) {
        if self.busy {
            return;
        }
        self.waveforms.invalidate();
        self.thumbnails.invalidate();
        self.busy = true;
        self.automatic_sync = false;
        self.refreshing = true;
        self.cursor_ms = self.playhead_ms();
        self.preview.pause();
        self.notice = None;
        self.pending
            .request(self.client.clone(), |client| client.snapshot().map(Some));
    }

    fn select_from_timeline(&mut self, clip_id: u64) {
        if self.busy {
            return;
        }
        if self.selected != Some(clip_id) {
            self.selected = Some(clip_id);
            self.placement_choosing = false;
            self.sync_clip_fields(None);
        }
        self.show_panel(EditorPanel::Clip);
    }

    fn sync_clip_fields(&mut self, previous: Option<&Clip>) {
        let Some(clip) = self.selected_clip() else {
            self.selected = None;
            return;
        };
        let gain_changed = previous.is_none_or(|old| old.gain_percent != clip.gain_percent);
        let gain_percent = clip.gain_percent;
        let (source_in, source_out, track_id, start_ms) = (
            clip.source_in_ms,
            clip.source_out_ms,
            clip.track_id,
            clip.start_ms,
        );
        if previous.is_none_or(|old| {
            (old.source_in_ms, old.source_out_ms) != (source_in, source_out)
                || old.path != clip.path
                || old.media_duration_ms != clip.media_duration_ms
        }) {
            self.source_in = TextEdit::new(source_in.to_string());
            self.source_out = TextEdit::new(source_out.to_string());
        }
        if previous.is_none_or(|old| (old.track_id, old.start_ms) != (track_id, start_ms)) {
            self.target_track = TextEdit::new(track_id.to_string());
            self.placement_choosing = false;
            self.timeline_start = TextEdit::new(start_ms.to_string());
        }
        if gain_changed {
            self.clip_gain = TextEdit::new(gain_percent.to_string());
        }
    }

    fn clip_draft_conflicts(&self, previous: Option<&Clip>) -> bool {
        let Some(old) = previous else {
            return false;
        };
        let Some(new) = self.selected_clip() else {
            return self.source_in.text.trim().parse::<u64>() != Ok(old.source_in_ms)
                || self.source_out.text.trim().parse::<u64>() != Ok(old.source_out_ms)
                || self.target_track.text.trim().parse::<u64>() != Ok(old.track_id)
                || self.timeline_start.text.trim().parse::<u64>() != Ok(old.start_ms);
        };
        let trim_changed = (old.source_in_ms, old.source_out_ms)
            != (new.source_in_ms, new.source_out_ms)
            || old.path != new.path
            || old.media_duration_ms != new.media_duration_ms;
        let placement_changed = (old.track_id, old.start_ms) != (new.track_id, new.start_ms);
        (trim_changed
            && (self.source_in.text.trim().parse::<u64>() != Ok(old.source_in_ms)
                || self.source_out.text.trim().parse::<u64>() != Ok(old.source_out_ms)))
            || (placement_changed
                && (self.target_track.text.trim().parse::<u64>() != Ok(old.track_id)
                    || self.timeline_start.text.trim().parse::<u64>() != Ok(old.start_ms)))
    }

    fn selected_clip(&self) -> Option<&Clip> {
        let id = self.selected?;
        self.snapshot
            .as_ref()?
            .project
            .clips
            .iter()
            .find(|clip| clip.id == id)
    }

    fn apply_trim(&mut self) {
        if self.busy || self.refresh_required {
            return;
        }
        let Some(clip_id) = self.selected else {
            return;
        };
        let (Ok(source_in_ms), Ok(source_out_ms)) = (
            self.source_in.text.trim().parse(),
            self.source_out.text.trim().parse(),
        ) else {
            self.notice = Some("Enter whole milliseconds for both source times.".into());
            return;
        };
        self.submit(TimelineEdit::Trim {
            clip_id,
            source_in_ms,
            source_out_ms,
        });
    }

    fn commit_clip_gain(&mut self) {
        if self.busy || self.refresh_required {
            return;
        }
        let Some(clip) = self.selected_clip() else {
            return;
        };
        let Ok(gain_percent) = self.clip_gain.text.trim().parse::<u16>() else {
            self.notice = Some("Enter a whole number from 0 to 200 for clip gain.".into());
            return;
        };
        if gain_percent > 200 {
            self.notice = Some("Clip gain must be between 0 and 200%".into());
            return;
        }
        self.set_clip_gain(clip.id, gain_percent);
    }

    fn cancel_clip_gain(&mut self) {
        if let Some(clip) = self.selected_clip() {
            self.clip_gain = TextEdit::new(clip.gain_percent.to_string());
        }
        self.clear_clip_gain_notice();
    }

    fn clear_clip_gain_notice(&mut self) {
        if self.notice.as_deref().is_some_and(|notice| {
            notice.starts_with("Clip gain")
                || notice.starts_with("Enter a whole number from 0 to 200")
        }) {
            self.notice = None;
        }
    }

    fn set_clip_gain(&mut self, clip_id: u64, gain_percent: u16) {
        if self.busy || self.refresh_required || gain_percent > 200 {
            return;
        }
        let Some(clip) = self.snapshot.as_ref().and_then(|snapshot| {
            snapshot
                .project
                .clips
                .iter()
                .find(|clip| clip.id == clip_id)
        }) else {
            return;
        };
        let current = clip.gain_percent;
        self.clip_gain = TextEdit::new(gain_percent.to_string());
        self.clear_clip_gain_notice();
        if gain_percent != current {
            self.submit(TimelineEdit::SetClipAudio {
                clip_id,
                gain_percent: Some(gain_percent),
                muted: None,
            });
        }
    }

    fn undo_redo_shortcut(&mut self, key: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
        if !key.mods.cmd
            || key.mods.alt
            || (cfg!(target_os = "macos") && key.mods.ctrl)
            || (!cfg!(target_os = "macos") && key.mods.logo)
        {
            return false;
        }
        let redo = if key.is_command('z') {
            key.mods.shift
        } else if !cfg!(target_os = "macos") && key.is_command('y') && !key.mods.shift {
            true
        } else {
            return false;
        };
        let available = self.snapshot.as_ref().is_some_and(|snapshot| {
            if redo {
                snapshot.can_redo
            } else {
                snapshot.can_undo
            }
        });
        if available && !tx.key_repeat() {
            self.submit(if redo {
                TimelineEdit::Redo
            } else {
                TimelineEdit::Undo
            });
        }
        true
    }

    fn timeline_playback_shortcut(&mut self, key: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
        if key.mods.cmd || key.mods.ctrl || key.mods.alt || key.mods.logo || key.mods.shift {
            return false;
        }
        let available = !self.busy
            && !self.refresh_required
            && !self.importer.open
            && !self.document_dialog_open
            && !self.media_dialog_open
            && !self.export.choosing();
        match &key.key {
            rune::Key::Left | rune::Key::Right => {
                // Leave arrows to sliders, text fields and other native controls.
                let frame_focus = tx.focused().is_some_and(|key| {
                    key == "preview-stage" || key == "cut-ruler" || key.starts_with("cut-clip-")
                });
                if !frame_focus {
                    return false;
                }
                if available {
                    self.step_playhead(if key.key == rune::Key::Left { -1 } else { 1 });
                    tx.scroll_into_view_in("cut-horizontal-scroll", "cut-playhead");
                }
            }
            rune::Key::Text(text) if text == " " => {
                if available && !tx.key_repeat() {
                    if self.preview.can_playback() {
                        self.preview.toggle_playback();
                    } else if self.preview.fallback_available() {
                        self.notice = Some(
                            "Playback is unavailable here. Use Open in player to view this render."
                                .into(),
                        );
                    } else if self.preview.rendering() {
                        self.notice = Some("The preview is still rendering.".into());
                    } else {
                        self.notice = Some("Render a preview before playing.".into());
                    }
                }
            }
            _ => return false,
        }
        true
    }

    fn clip_shortcut(&mut self, clip_id: u64, key: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
        if key.mods.cmd || key.mods.ctrl || key.mods.alt || key.mods.logo || key.mods.shift {
            return false;
        }
        let remove = matches!(key.key, rune::Key::Delete | rune::Key::Backspace);
        let split = matches!(&key.key, rune::Key::Text(text) if text == "s");
        if !remove && !split {
            return false;
        }
        if !tx.key_repeat() && !self.busy && !self.refresh_required {
            self.select_from_timeline(clip_id);
            if remove {
                self.submit(TimelineEdit::RemoveClip { clip_id });
            } else if self.split_time().is_some() {
                self.split_at_playhead();
            } else {
                self.notice =
                    Some("Place the playhead inside the selected clip to split it.".into());
            }
        }
        true
    }

    fn trim_edge_at_playhead(&mut self, edge: ClipEdge) {
        if self.busy || self.refresh_required {
            return;
        }
        let Some(clip) = self.selected_clip() else {
            return;
        };
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let clip_id = clip.id;
        let time_ms = self.playhead_ms();
        if (edge == ClipEdge::Start && time_ms >= clip.start_ms + clip.duration_ms)
            || (edge == ClipEdge::End && time_ms <= clip.start_ms)
        {
            return;
        }
        match snapshot.project.preview_trim_edge(clip_id, edge, time_ms) {
            Ok(candidate) if candidate != snapshot.project => self.submit(TimelineEdit::TrimEdge {
                clip_id,
                edge,
                time_ms,
            }),
            Ok(_) => {
                self.notice = Some(
                    "This edge cannot move further within its source and neighboring clips.".into(),
                )
            }
            Err(error) => self.notice = Some(error.to_string()),
        }
    }

    fn step_playhead(&mut self, delta: i32) {
        if self.busy || self.refresh_required {
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let next = cut_timeline::step_frame(&snapshot.project, self.playhead_ms(), delta);
        self.preview.pause();
        self.seek_timeline(next);
    }

    fn split_time(&self) -> Option<u64> {
        let clip = self.selected_clip()?;
        let snapshot = self.snapshot.as_ref()?;
        let time = self.playhead_ms();
        let end = clip.start_ms + clip.duration_ms;
        if time <= clip.start_ms || time >= end {
            return None;
        }
        let fps = u128::from(snapshot.project.settings.fps);
        let frame = (u128::from(time) * fps + 500) / 1_000;
        let snapped = (frame * 1_000).div_ceil(fps).min(u128::from(u64::MAX)) as u64;
        (snapped > clip.start_ms && snapped < end).then_some(snapped)
    }

    fn split_at_playhead(&mut self) {
        if let (Some(clip_id), Some(time_ms)) = (self.selected, self.split_time()) {
            self.submit(TimelineEdit::SplitClip { clip_id, time_ms });
        }
    }

    fn apply_placement(&mut self) {
        if self.busy || self.refresh_required {
            return;
        }
        let Some(clip_id) = self.selected else {
            return;
        };
        let (Ok(track_id), Ok(start_ms)) = (
            self.target_track.text.trim().parse(),
            self.timeline_start.text.trim().parse(),
        ) else {
            self.notice =
                Some("Choose a track and enter a start time in whole milliseconds.".into());
            return;
        };
        self.submit(TimelineEdit::MoveClip {
            clip_id,
            track_id,
            start_ms,
        });
    }

    fn submit(&mut self, edit: TimelineEdit) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        if self.busy || self.refresh_required {
            return;
        }
        self.busy = true;
        self.automatic_sync = false;
        self.cursor_ms = self.playhead_ms();
        self.preview.pause();
        self.notice = None;
        self.pending_activity = Some(match &edit {
            TimelineEdit::AppendClips { paths, track_id } => format!(
                "Added {} clip{} to {} · Undo available",
                paths.len(),
                if paths.len() == 1 { "" } else { "s" },
                importer::track_name(self, *track_id)
            ),
            _ => workspace::edit_summary(&edit),
        });
        self.select_new_clip = matches!(
            &edit,
            TimelineEdit::AppendClip { .. }
                | TimelineEdit::AppendClips { .. }
                | TimelineEdit::SplitClip { .. }
        );
        self.titles.adding = matches!(&edit, TimelineEdit::AddTitle { .. });
        self.transitions.adding = matches!(&edit, TimelineEdit::AddTransition { .. });
        self.settings.saving = matches!(&edit, TimelineEdit::SetSettings { .. });
        self.pending.request(
            (self.client.clone(), edit, snapshot.revision.clone()),
            |(client, edit, revision)| client.edit(edit, Some(&revision)).map(Some),
        );
    }

    fn update_timeline(&mut self) -> bool {
        let Some(result) = self.pending.take() else {
            return false;
        };
        let automatic = std::mem::take(&mut self.automatic_sync);
        self.next_sync = Instant::now() + SESSION_SYNC_INTERVAL;
        self.apply_timeline_result(result, automatic)
    }

    fn apply_timeline_result(
        &mut self,
        result: Result<Option<TimelineSnapshot>, ClientError>,
        automatic: bool,
    ) -> bool {
        if automatic {
            match &result {
                Err(ClientError::Server { code: -32001, .. }) | Ok(Some(_)) => {}
                Err(_) => {
                    if self.sync_offline {
                        return false;
                    }
                    self.sync_offline = true;
                    self.cursor_ms = self.playhead_ms();
                    self.preview.invalidate(true);
                    self.refresh_required = true;
                    self.notice = Some(SYNC_OFFLINE_NOTICE.into());
                    return true;
                }
                Ok(None) => {
                    if (self.sync_offline || self.refresh_required) && self.snapshot.is_none() {
                        self.sync_offline = false;
                        self.refresh_required = false;
                        self.notice = Some("Create or open a project to get started.".into());
                        return true;
                    }
                    return false;
                }
            }
        }
        if (self.sync_offline || self.refresh_required)
            && matches!(
                &result,
                Ok(_) | Err(ClientError::Server { code: -32001, .. })
            )
        {
            self.sync_offline = false;
            if automatic || self.notice.as_deref() == Some(SYNC_OFFLINE_NOTICE) {
                self.notice = None;
            }
        }
        self.busy = false;
        let document_operation = std::mem::take(&mut self.document_operation);
        let select_new_clip = std::mem::take(&mut self.select_new_clip);
        let activity = self.pending_activity.take();
        let import_commit = !automatic && self.importer.committing;
        if import_commit {
            self.importer.committing = false;
        }
        let refreshed = std::mem::take(&mut self.refreshing) || automatic;
        let title_added = std::mem::take(&mut self.titles.adding);
        let transition_added = std::mem::take(&mut self.transitions.adding);
        let settings_saved = std::mem::take(&mut self.settings.saving);
        match result {
            Ok(None) if document_operation => self.clear_document(),
            Ok(None) => return false,
            Ok(Some(snapshot)) => {
                let mut sync_notices = Vec::new();
                let project_changed = self.snapshot.as_ref().is_none_or(|previous| {
                    match (&previous.document_id, &snapshot.document_id) {
                        (Some(old), Some(new)) => old != new,
                        _ => {
                            document_operation
                                || previous.path != snapshot.path
                                || previous
                                    .revision
                                    .rsplit_once('-')
                                    .map(|(session, _)| session)
                                    != snapshot
                                        .revision
                                        .rsplit_once('-')
                                        .map(|(session, _)| session)
                        }
                    }
                });
                if project_changed {
                    self.thumbnails.invalidate();
                    self.importer.reset();
                    self.importer.target = 1;
                    self.timeline_zoom = 0;
                    self.preview.clear();
                    self.notice = None;
                    if let Some(path) = &snapshot.path {
                        self.recent_error =
                            self.recent_projects.record(path).err().map(|error| {
                                format!("Recent projects could not be saved: {error}")
                            });
                    }
                    self.selected = None;
                    self.cursor_ms = 0;
                    self.activity.clear();
                    self.titles = titles::TitleEditor::default();
                    self.transitions = transitions::TransitionEditor::default();
                    self.settings = settings::SettingsEditor::default();
                    self.settings.load(snapshot.project.settings);
                    self.document_path = TextEdit::new(
                        snapshot
                            .path
                            .as_ref()
                            .map_or_else(String::new, |path| path.to_string_lossy().into_owned()),
                    );
                }
                let revision_changed = self
                    .snapshot
                    .as_ref()
                    .is_some_and(|previous| previous.revision != snapshot.revision);
                if revision_changed {
                    if self.clip_drag.take().is_some() | self.gain_drag.take().is_some() {
                        sync_notices.push(
                            "Timeline changed during the gesture. Drag again to edit the new timeline.",
                        );
                    }
                    if !project_changed {
                        self.cursor_ms = self.playhead_ms();
                        self.preview.invalidate(false);
                    }
                }
                if revision_changed && !project_changed {
                    if let Some(activity) = activity.clone() {
                        self.activity.push_front(activity);
                    } else if let Some(previous) = self.snapshot.as_ref().filter(|_| refreshed) {
                        self.activity.push_front(workspace::synced_edit_summary(
                            &previous.project,
                            &snapshot.project,
                        ));
                    }
                    self.activity.truncate(20);
                }
                self.preview.refreshed();
                if settings_saved || project_changed {
                    self.settings.load(snapshot.project.settings);
                } else {
                    self.settings.sync(snapshot.project.settings);
                    if refreshed
                        && revision_changed
                        && self
                            .snapshot
                            .as_ref()
                            .is_some_and(|old| old.project.settings != snapshot.project.settings)
                    {
                        self.settings.review_draft();
                    }
                }
                let previous = self.snapshot.replace(snapshot);
                if let Some(snapshot) = &self.snapshot {
                    let previous_project = previous
                        .as_ref()
                        .filter(|_| !project_changed)
                        .map(|previous| &previous.project);
                    if refreshed && revision_changed && !project_changed {
                        let title_draft = self
                            .titles
                            .sync_after_refresh(previous_project, &snapshot.project);
                        let transition_draft = self
                            .transitions
                            .sync_after_refresh(previous_project, &snapshot.project);
                        if title_draft {
                            sync_notices.push("The selected title changed. You can add your draft as a new title.");
                        }
                        if transition_draft {
                            sync_notices.push("The timeline changed. Choose clips again for your transition draft.");
                        }
                    } else {
                        self.titles
                            .sync(previous_project, &snapshot.project, title_added);
                        self.transitions.sync(
                            previous_project,
                            &snapshot.project,
                            transition_added,
                        );
                    }
                }
                self.refresh_required = false;
                if let Some(snapshot) = &self.snapshot {
                    self.importer.sync_target(&snapshot.project);
                }
                if import_commit {
                    self.importer.reset();
                    self.notice = activity.clone();
                }
                if select_new_clip {
                    self.selected = self.snapshot.as_ref().and_then(|snapshot| {
                        snapshot
                            .project
                            .clips
                            .iter()
                            .filter(|clip| {
                                !import_commit
                                    || previous.as_ref().is_none_or(|old| {
                                        !old.project.clips.iter().any(|c| c.id == clip.id)
                                    })
                            })
                            .map(|clip| clip.id)
                            .reduce(|a, b| if import_commit { a.min(b) } else { a.max(b) })
                    });
                    self.show_panel(EditorPanel::Clip);
                }
                let previous_clip = previous.as_ref().and_then(|snapshot| {
                    let id = self.selected?;
                    snapshot.project.clips.iter().find(|clip| clip.id == id)
                });
                let clip_conflict = refreshed
                    && revision_changed
                    && !project_changed
                    && self.clip_draft_conflicts(previous_clip);
                let selected_removed = previous_clip.is_some() && self.selected_clip().is_none();
                self.sync_clip_fields(previous_clip);
                if clip_conflict {
                    sync_notices.push(if selected_removed {
                        "The selected clip was removed by another client. Its inspector draft was discarded."
                    } else {
                        "The selected clip changed in another client. Its changed inspector fields were refreshed."
                    });
                }
                if !sync_notices.is_empty() {
                    self.notice = Some(sync_notices.join(" "));
                }
                self.cursor_ms = self.cursor_ms.min(self.timeline_duration_ms());
            }
            Err(ClientError::Server { code: -32001, .. }) => self.clear_document(),
            Err(ClientError::Server {
                code: -32005,
                message,
            }) => {
                self.preview.invalidate(true);
                self.refresh_required = true;
                self.notice = Some(message);
            }
            Err(
                ClientError::ResponseLost { .. } | ClientError::Protocol | ClientError::Json(_),
            ) => {
                self.preview.invalidate(true);
                self.refresh_required = true;
                self.notice =
                    Some("The timeline could not be confirmed. Refresh before editing.".into());
            }
            Err(error) => {
                if refreshed {
                    self.refresh_required = true;
                    self.preview.invalidate(true);
                }
                self.notice = Some(error.to_string());
            }
        }
        if import_commit && self.importer.open {
            self.importer.set_commit_error(
                self.notice
                    .clone()
                    .unwrap_or_else(|| "Import failed; review files.".into()),
                self.refresh_required,
            );
        }
        true
    }

    fn clear_document(&mut self) {
        self.preview.clear();
        self.importer.reset();
        self.importer.target = 1;
        self.waveforms.invalidate();
        self.thumbnails.invalidate();
        self.refresh_required = false;
        self.clip_drag = None;
        self.gain_drag = None;
        self.timeline_zoom = 0;
        if self.snapshot.take().is_some() {
            self.document_path = TextEdit::default();
            self.selected = None;
            self.cursor_ms = 0;
            self.activity.clear();
            self.titles = titles::TitleEditor::default();
            self.transitions = transitions::TransitionEditor::default();
            self.settings = settings::SettingsEditor::default();
        }
        self.show_panel(EditorPanel::Project);
        self.notice = Some("Create or open a project to get started.".into());
    }

    fn sync_session(&mut self, tx: &mut rune::Tx) {
        if self.busy || self.automatic_sync {
            return;
        }
        let delay = self.next_sync.saturating_duration_since(Instant::now());
        if !delay.is_zero() {
            tx.wake_after(delay);
            return;
        }
        let has_project = self.snapshot.is_some();
        let revision = self
            .snapshot
            .as_ref()
            .filter(|_| !self.refresh_required)
            .map(|snapshot| snapshot.revision.clone());
        self.automatic_sync = true;
        self.pending.request(
            (self.client.clone(), revision, has_project),
            |(client, revision, has_project)| {
                let info = client.session_info()?;
                if info.project.is_none() && has_project {
                    return Err(ClientError::Server {
                        code: -32001,
                        message: "No project open".into(),
                    });
                }
                if info.project.is_none() || revision.as_deref() == Some(info.revision.as_str()) {
                    return Ok(None);
                }
                client.snapshot().map(Some)
            },
        );
    }

    fn show_panel(&mut self, panel: EditorPanel) {
        if panel == EditorPanel::Project {
            self.recent_error = self
                .recent_projects
                .refresh()
                .err()
                .map(|error| format!("Recent projects could not be loaded: {error}"));
        }
        self.panel = panel;
        self.inspector_open = Some(true);
    }

    fn toggle_panel(&mut self, panel: EditorPanel, inspector_open: bool) {
        if self.panel.section() == panel {
            if inspector_open {
                self.inspector_open = Some(false);
            } else {
                self.show_panel(self.panel);
            }
        } else {
            self.show_panel(panel);
        }
    }

    fn playhead_ms(&self) -> u64 {
        self.preview
            .position_ms()
            .unwrap_or(self.cursor_ms)
            .min(self.timeline_duration_ms())
    }

    fn seek_timeline(&mut self, ms: u64) {
        self.cursor_ms = ms.min(self.timeline_duration_ms());
        self.preview.seek_ms(self.cursor_ms);
    }

    fn timeline_duration_ms(&self) -> u64 {
        self.snapshot
            .as_ref()
            .map_or(0, |snapshot| cut_timeline::duration_ms(&snapshot.project))
    }

    fn has_renderable_timeline(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|snapshot| {
            !snapshot.project.clips.is_empty() || !snapshot.project.titles.is_empty()
        })
    }

    fn render_preview(&mut self) {
        if let Some(snapshot) = &self.snapshot
            && !self.busy
            && !self.refresh_required
            && self.has_renderable_timeline()
        {
            self.cursor_ms = self.playhead_ms();
            self.preview.start(&self.client, &snapshot.revision);
        }
    }

    fn cancel_preview(&mut self) {
        self.preview.cancel(&self.client);
    }
}

fn main() {
    let mut spec = AppSpec::new(
        "AVE",
        WINDOW_SIZE,
        || {
            let mut state = State::new();
            state.recent_projects = ave::recent::RecentProjects::from_home();
            state
        },
        workspace::view,
    );
    spec.min_size = Some(MIN_WINDOW_SIZE);
    spec.setup = Some(|state, waker| {
        state.preview.set_waker(waker.clone());
        state.export.set_waker(waker.clone());
        state.waveforms.set_waker(waker.clone());
        state.thumbnails.set_waker(waker.clone());
        state.importer.set_waker(waker.clone());
        state.pending.set_waker(waker);
        state.refresh();
    });
    spec.poll = Some(|state, _, tx| {
        let timeline_changed = state.update_timeline();
        let import_changed = state.importer.poll();
        let waveform_changed = state.waveforms.poll(
            &state.client,
            state.snapshot.as_ref(),
            state.busy || state.refresh_required,
            state.selected,
        );
        let revision = state
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.revision.as_str());
        let previous_position = state.preview.position_ms();
        let preview_changed = state.preview.poll(&state.client, revision, tx);
        if let Some(position) = state.preview.position_ms() {
            if previous_position.is_none() && state.cursor_ms != 0 {
                state.preview.seek_ms(state.cursor_ms);
            } else {
                state.cursor_ms = position.min(state.timeline_duration_ms());
            }
        }
        state.refresh_required |= state.preview.needs_refresh();
        let export_changed = state.export.poll(tx);
        let mut keys = state.importer.thumbnail_keys();
        if let Some(key) = state
            .preview
            .thumbnail_key(state.playhead_ms(), state.timeline_duration_ms())
        {
            keys.insert(0, key);
        }
        let thumbnail_changed = state.thumbnails.poll(
            &state.client,
            state.snapshot.as_ref(),
            state.busy || state.refresh_required || !state.importer.settled(),
            state.selected,
            keys,
        );
        state.sync_session(tx);
        timeline_changed
            || preview_changed
            || export_changed
            || waveform_changed
            || import_changed
            || thumbnail_changed
    });
    let app = App::new(spec);
    #[cfg(target_os = "macos")]
    let app = app.titlebar(rune::Titlebar::new(workspace::HEADER_HEIGHT));
    app.settle_ready(HEADLESS_SETTLE_LIMIT, |state| {
        !state.busy
            && state.preview.settled()
            && state.export.settled()
            && state.importer.settled()
            && state.preview.fallback_thumbnail_settled(
                state.playhead_ms(),
                state.timeline_duration_ms(),
                &state.thumbnails,
            )
    })
    .run();
}

fn button(key: impl Into<String>, caption: &str, disabled: bool, palette: &Theme) -> El {
    button_content(key, disabled, palette).child(text(caption).font(type_::LABEL).color(
        if disabled {
            palette.text_secondary
        } else {
            palette.text
        },
    ))
}

fn button_content(key: impl Into<String>, disabled: bool, palette: &Theme) -> El {
    let face = if disabled {
        palette.control_track
    } else {
        palette.control_off
    };
    el().key(key)
        .role("button")
        .focusable(!disabled)
        .disabled(disabled)
        .h(36.0)
        .px(12.0)
        .center()
        .radius(6.0)
        .fill(face)
        .hover_fill(face.mix(palette.text, 0.08))
        .press_fill(face.mix(palette.text, 0.14))
        .motion(Spring::SNAPPY)
        .focus_ring(2.0, 2.0, appearance::accent(palette))
}

fn section_button(key: &str, caption: &str, active: bool, disabled: bool, palette: &Theme) -> El {
    let face = if active {
        palette.control_off
    } else {
        rune::Color::TRANSPARENT
    };
    let color = if active && !disabled {
        palette.text
    } else {
        palette.text_secondary
    };
    button_content(key, disabled, palette)
        .h(28.0)
        .px(9.0)
        .radius(4.0)
        .fill(face)
        .hover_fill(if active {
            palette.control_off.mix(palette.text, 0.08)
        } else {
            palette.control_track
        })
        .press_fill(palette.control_off.mix(palette.text, 0.14))
        .child(text(caption).font(type_::LABEL).color(color))
}

fn message(key: &str, message: &str, palette: &Theme) -> El {
    text(message)
        .key(key)
        .w_full()
        .wrap_anywhere()
        .font(type_::BODY)
        .color(palette.text_secondary)
}

#[cfg(test)]
mod sync_tests {
    use super::*;
    use ave::model::Editor;

    #[test]
    fn frame_transport_and_accessible_edge_trim_use_shared_frame_rules() {
        let root = std::env::temp_dir().join(format!(
            "ave-transport-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("project.json");
        std::fs::write(&path,format!(r#"{{"version":1,"clips":[{{"id":1,"path":"{}","start_ms":0,"duration_ms":400}}]}}"#,root.join("media.mov").display())).unwrap();
        let mut editor = Editor::default();
        let project = editor.open(&path).unwrap();
        let mut state = State::new();
        state.client = Client::new(root.join("unused.sock"));
        state.apply_timeline_result(
            Ok(Some(TimelineSnapshot {
                project,
                path: Some(path),
                document_id: Some("doc".into()),
                revision: "test-1".into(),
                can_undo: false,
                can_redo: false,
            })),
            false,
        );
        state.select_from_timeline(1);
        state.step_playhead(1);
        assert_eq!(state.playhead_ms(), 34);
        state.step_playhead(1);
        assert_eq!(state.playhead_ms(), 67);
        state.step_playhead(-1);
        assert_eq!(state.playhead_ms(), 34);
        state.trim_edge_at_playhead(ClipEdge::Start);
        assert!(state.busy);
        assert_eq!(state.pending_activity.as_deref(), Some("Trimmed clip 1"));
        drop(state);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn same_document_sync_preserves_selection_cursor_and_unrelated_drafts() {
        let root = std::env::temp_dir().join(format!(
            "ave-sync-ui-{}-{}",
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
        let snapshot = |project, revision: &str, document_id: &str| TimelineSnapshot {
            project,
            path: Some(path.clone()),
            document_id: Some(document_id.into()),
            revision: revision.into(),
            can_undo: false,
            can_redo: false,
        };
        let mut state = State::new();
        state.apply_timeline_result(
            Ok(Some(snapshot(project.clone(), "test-1", "doc-1"))),
            false,
        );
        state.select_from_timeline(1);
        state.cursor_ms = 200;
        state.source_in = TextEdit::new("100");
        state.activity.push_front("Local action".into());
        let edited = editor.add_track(ave::model::TrackKind::Audio).unwrap();
        state.apply_timeline_result(Ok(Some(snapshot(edited, "test-2", "doc-1"))), true);
        assert_eq!(state.selected, Some(1));
        assert_eq!(state.cursor_ms, 200);
        assert_eq!(state.source_in.text, "100");
        assert_eq!(state.activity[0], "Another client · tracks changed");
        assert!(
            state
                .activity
                .iter()
                .any(|activity| activity == "Local action")
        );
        let edited = editor.trim(1, 50, 300).unwrap();
        state.apply_timeline_result(Ok(Some(snapshot(edited.clone(), "test-3", "doc-1"))), true);
        assert_eq!(state.selected, Some(1));
        assert_eq!(state.source_in.text, "50");
        assert_eq!(state.activity[0], "Another client · 1 clip changed");
        assert!(
            state
                .notice
                .as_deref()
                .unwrap()
                .contains("selected clip changed")
        );
        state.apply_timeline_result(
            Err(ClientError::Server {
                code: -32603,
                message: "offline".into(),
            }),
            true,
        );
        assert!(state.refresh_required);
        assert_eq!(state.selected, Some(1));
        assert_eq!(state.cursor_ms, 200);
        state.apply_timeline_result(Ok(Some(snapshot(edited.clone(), "test-3", "doc-1"))), true);
        assert!(!state.refresh_required);
        assert!(!state.sync_offline);
        state.apply_timeline_result(Ok(Some(snapshot(edited, "test-4", "doc-2"))), true);
        assert_eq!(state.selected, None);
        assert_eq!(state.cursor_ms, 0);
        assert!(state.activity.is_empty());
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }
}
