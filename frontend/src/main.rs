//! Native timeline controls backed by the AVE editing process.

#![forbid(unsafe_code)]

mod cut_timeline;
mod preview;
mod settings;
mod titles;
mod tracks;
mod transitions;
mod workspace;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ave::model::Clip;
use ave::rpc::{
    Client, ClientError, RESPONSE_TIMEOUT, TimelineEdit, TimelineSnapshot, default_socket,
};
use rune::tok::{Theme, type_};
use rune::{App, AppSpec, El, Latest, Spring, TextEdit, el, text};

const WINDOW_SIZE: (f32, f32) = (1200.0, 760.0);
const SESSION_SYNC_INTERVAL: Duration = Duration::from_secs(1);
const MIN_WINDOW_SIZE: (f32, f32) = (620.0, 480.0);
// Leave time for the request write and for Rune to process the response.
const HEADLESS_SETTLE_LIMIT: Duration = RESPONSE_TIMEOUT.saturating_add(Duration::from_secs(6));

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditorPanel {
    Clip,
    Clips,
    Tracks,
    Activity,
    Titles,
    Transitions,
    Settings,
}

struct State {
    client: Client,
    pending: Latest<Result<Option<TimelineSnapshot>, ClientError>>,
    automatic_sync: bool,
    next_sync: Instant,
    snapshot: Option<TimelineSnapshot>,
    busy: bool,
    refreshing: bool,
    refresh_required: bool,
    notice: Option<String>,
    selected: Option<u64>,
    source_in: TextEdit,
    source_out: TextEdit,
    target_track: TextEdit,
    timeline_start: TextEdit,
    preview: preview::Preview,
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
            pending: Latest::default(),
            automatic_sync: false,
            next_sync: Instant::now() + SESSION_SYNC_INTERVAL,
            snapshot: None,
            busy: false,
            refreshing: false,
            refresh_required: false,
            notice: None,
            selected: None,
            source_in: TextEdit::default(),
            source_out: TextEdit::default(),
            target_track: TextEdit::default(),
            timeline_start: TextEdit::default(),
            preview: preview::Preview::default(),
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
        self.busy = true;
        self.automatic_sync = false;
        self.refreshing = true;
        self.cursor_ms = self.playhead_ms();
        self.preview.pause();
        self.notice = None;
        self.selected = None;
        self.pending
            .request(self.client.clone(), |client| client.snapshot().map(Some));
    }

    fn select_from_timeline(&mut self, clip_id: u64) {
        if self.busy {
            return;
        }
        if self.selected != Some(clip_id) {
            self.selected = Some(clip_id);
            self.sync_clip_fields(None);
        }
        self.show_panel(EditorPanel::Clip);
    }

    fn sync_clip_fields(&mut self, previous: Option<&Clip>) {
        let Some(clip) = self.selected_clip() else {
            self.selected = None;
            return;
        };
        let (source_in, source_out, track_id, start_ms) = (
            clip.source_in_ms,
            clip.source_out_ms,
            clip.track_id,
            clip.start_ms,
        );
        if previous
            .is_none_or(|old| (old.source_in_ms, old.source_out_ms) != (source_in, source_out))
        {
            self.source_in = TextEdit::new(source_in.to_string());
            self.source_out = TextEdit::new(source_out.to_string());
        }
        if previous.is_none_or(|old| (old.track_id, old.start_ms) != (track_id, start_ms)) {
            self.target_track = TextEdit::new(track_id.to_string());
            self.timeline_start = TextEdit::new(start_ms.to_string());
        }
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
            self.notice = Some("Enter a track ID and a start time in whole milliseconds.".into());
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
        self.pending_activity = Some(workspace::edit_summary(&edit));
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
        if automatic && !matches!(result, Ok(Some(_))) {
            return false;
        }
        self.busy = false;
        let activity = self.pending_activity.take();
        let refreshed = std::mem::take(&mut self.refreshing) || automatic;
        let title_added = std::mem::take(&mut self.titles.adding);
        let transition_added = std::mem::take(&mut self.transitions.adding);
        let settings_saved = std::mem::take(&mut self.settings.saving);
        match result {
            Ok(None) => return false,
            Ok(Some(snapshot)) => {
                let revision_changed = self
                    .snapshot
                    .as_ref()
                    .is_some_and(|previous| previous.revision != snapshot.revision);
                if revision_changed {
                    self.preview.invalidate(false);
                    if refreshed {
                        self.selected = None;
                        self.cursor_ms = 0;
                        self.activity.clear();
                    }
                }
                if revision_changed && let Some(activity) = activity {
                    self.activity.push_front(activity);
                    self.activity.truncate(20);
                }
                self.preview.refreshed();
                if settings_saved {
                    self.settings.load(snapshot.project.settings);
                } else {
                    self.settings.sync(snapshot.project.settings);
                    if refreshed && revision_changed {
                        self.settings.review_draft();
                    }
                }
                let previous = self.snapshot.replace(snapshot);
                if let Some(snapshot) = &self.snapshot {
                    let previous_project = previous.as_ref().map(|previous| &previous.project);
                    if refreshed && revision_changed {
                        let title_draft = self.titles.detach_after_refresh(previous_project);
                        let transition_draft =
                            self.transitions.detach_after_refresh(previous_project);
                        if title_draft || transition_draft {
                            let notice = if transition_draft
                                && (self.panel == EditorPanel::Transitions || !title_draft)
                            {
                                "The timeline changed. Choose clips again for your transition draft."
                            } else {
                                "The timeline changed. You can add your draft as a new title."
                            };
                            self.notice = Some(notice.into());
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
                let previous_clip = previous.as_ref().and_then(|snapshot| {
                    let id = self.selected?;
                    snapshot.project.clips.iter().find(|clip| clip.id == id)
                });
                self.sync_clip_fields(previous_clip);
                self.cursor_ms = self.cursor_ms.min(self.timeline_duration_ms());
            }
            Err(ClientError::Server { code: -32001, .. }) => {
                self.preview.invalidate(true);
                self.refresh_required = true;
                self.notice =
                    Some("Create or open a project with the AVE CLI, then refresh.".into());
            }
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
                self.notice = Some(error.to_string());
            }
        }
        true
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
        let revision = self
            .snapshot
            .as_ref()
            .filter(|_| !self.refresh_required)
            .map(|snapshot| snapshot.revision.clone());
        self.automatic_sync = true;
        self.pending
            .request((self.client.clone(), revision), |(client, revision)| {
                let info = client.session_info()?;
                if info.project.is_none() || revision.as_deref() == Some(info.revision.as_str()) {
                    return Ok(None);
                }
                client.snapshot().map(Some)
            });
    }

    fn show_panel(&mut self, panel: EditorPanel) {
        self.panel = panel;
        self.inspector_open = Some(true);
    }

    fn toggle_panel(&mut self, panel: EditorPanel, inspector_open: bool) {
        if self.panel == panel && inspector_open {
            self.inspector_open = Some(false);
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
    let mut spec = AppSpec::new("AVE", WINDOW_SIZE, State::new, workspace::view);
    spec.min_size = Some(MIN_WINDOW_SIZE);
    spec.setup = Some(|state, waker| {
        state.preview.set_waker(waker.clone());
        state.pending.set_waker(waker);
        state.refresh();
    });
    spec.poll = Some(|state, _, tx| {
        let timeline_changed = state.update_timeline();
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
        state.sync_session(tx);
        timeline_changed || preview_changed
    });
    let app = App::new(spec);
    #[cfg(target_os = "macos")]
    let app = app.titlebar(rune::Titlebar::new(workspace::HEADER_HEIGHT));
    app.settle_ready(HEADLESS_SETTLE_LIMIT, |state| {
        !state.busy && state.preview.settled()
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
        .radius(8.0)
        .fill(face)
        .hover_fill(face.mix(palette.text, 0.08))
        .press_fill(face.mix(palette.text, 0.14))
        .motion(Spring::SNAPPY)
        .focus_ring(2.0, 2.0, palette.text_secondary)
}

fn message(key: &str, message: &str, palette: &Theme) -> El {
    text(message)
        .key(key)
        .w_full()
        .wrap_anywhere()
        .font(type_::BODY)
        .color(palette.text_secondary)
}
