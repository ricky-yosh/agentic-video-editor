//! Rendering and playback for the current timeline revision.

use std::time::{Duration, Instant};

use ave::jobs::{JobInfo, JobState};
use ave::rpc::{Client, ClientError};
use ave::settings::RenderSettings;
use rune::tok::{Theme, type_};
use rune::{
    Align, Color, El, Icon, Latest, MediaSource, Player, PlayerState, SurfaceFit, Tx, Waker, col,
    el, icon, row, text,
};

use crate::{State, button, button_content};

// Original compact transport symbols, rendered as vectors rather than font glyphs.
static PLAY: Icon = Icon {
    name: "ave-play",
    view: 24.0,
    body: r#"<path d="M8 4 L21 12 L8 20 Z" fill="currentColor"/>"#,
};
static PAUSE: Icon = Icon {
    name: "ave-pause",
    view: 24.0,
    body: r#"<rect x="6" y="4" width="4" height="16" rx="1" fill="currentColor"/><rect x="14" y="4" width="4" height="16" rx="1" fill="currentColor"/>"#,
};
static PREVIOUS: Icon = Icon {
    name: "ave-previous-frame",
    view: 24.0,
    body: r#"<path d="M18 5 L8 12 L18 19 Z M4 5 H6 V19 H4 Z" fill="currentColor"/>"#,
};
static NEXT: Icon = Icon {
    name: "ave-next-frame",
    view: 24.0,
    body: r#"<path d="M6 5 L16 12 L6 19 Z M18 5 H20 V19 H18 Z" fill="currentColor"/>"#,
};
static RESTART: Icon = Icon {
    name: "ave-restart",
    view: 24.0,
    body: r#"<path d="M5 10 A8 8 0 1 1 6 17 M5 10 V4 M5 10 H11" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round" stroke-linecap="round"/>"#,
};

fn transport_button(
    key: &str,
    symbol: &'static Icon,
    label: &str,
    help: &str,
    disabled: bool,
    primary: bool,
    palette: &Theme,
) -> El {
    let color = if disabled {
        palette.text_secondary
    } else if primary {
        crate::appearance::accent_ink(palette)
    } else {
        palette.text
    };
    let mut control = button_content(key, disabled, palette)
        .size(if primary { 42.0 } else { 32.0 }, 32.0)
        .px(0.0)
        .radius(6.0)
        .label(label)
        .help(help)
        .press_on_return()
        .child(
            icon(symbol, if primary { 20.0 } else { 16.0 })
                .color(color)
                .a11y_hidden(),
        );
    if primary && !disabled {
        let face = crate::appearance::accent(palette);
        control = control.fill(face).hover_fill(face.mix(palette.text, 0.12));
    }
    control
}

const CHECK_INTERVAL: Duration = Duration::from_millis(400);

#[derive(Default)]
pub(super) struct Preview {
    status: Status,
    request: Latest<Result<JobInfo, ClientError>>,
    waker: Option<Waker>,
    next_check: Option<Instant>,
}

#[derive(Default)]
enum Status {
    #[default]
    Empty,
    Starting,
    Running {
        id: u64,
        progress: Option<u8>,
    },
    Cancelling,
    Stale {
        refresh_required: bool,
    },
    Ready {
        id: u64,
        player: Player,
        playback: PlayerState,
        position_ms: u64,
        settings: RenderSettings,
    },
    Message(String),
}

impl Preview {
    pub(super) fn set_waker(&mut self, waker: Waker) {
        self.request.set_waker(waker.clone());
        self.waker = Some(waker);
    }

    pub(super) fn can_render(&self) -> bool {
        matches!(
            self.status,
            Status::Empty | Status::Stale { .. } | Status::Message(_) | Status::Ready { .. }
        )
    }

    pub(super) fn start(&mut self, client: &Client, revision: &str) {
        if !self.can_render() {
            return;
        }
        self.pause();
        self.status = Status::Starting;
        self.next_check = None;
        self.request.request(
            (client.clone(), revision.to_owned()),
            |(client, revision)| client.render_preview(Some(&revision)),
        );
    }

    pub(super) fn cancel(&mut self, client: &Client) {
        if let Status::Running { id, .. } = self.status {
            self.status = Status::Cancelling;
            self.next_check = None;
            self.request
                .request((client.clone(), id), |(client, id)| client.cancel_job(id));
        }
    }

    pub(super) fn pause(&self) {
        if let Status::Ready { player, .. } = &self.status {
            player.pause();
        }
    }

    pub(super) fn can_playback(&self) -> bool {
        matches!(&self.status, Status::Ready { playback, .. } if !matches!(playback, PlayerState::Failed(_)))
    }

    pub(super) fn fallback_available(&self) -> bool {
        matches!(
            self.status,
            Status::Ready {
                playback: PlayerState::Failed(_),
                ..
            }
        )
    }

    pub(super) fn rendering(&self) -> bool {
        matches!(
            self.status,
            Status::Starting | Status::Running { .. } | Status::Cancelling
        )
    }

    pub(super) fn open_fallback(&mut self, tx: &mut Tx, key_repeat: bool) -> Result<(), String> {
        if key_repeat {
            return Ok(());
        }
        let Status::Ready {
            player,
            playback: PlayerState::Failed(_),
            ..
        } = &mut self.status
        else {
            return Ok(());
        };
        let MediaSource::File(path) = player.source() else {
            return Ok(());
        };
        tx.open_path(path).map_err(|error| error.to_string())?;
        Ok(())
    }

    pub(super) fn toggle_playback(&self) {
        if let Status::Ready { player, .. } = &self.status {
            if player.is_playing() {
                player.pause();
            } else {
                player.play();
            }
        }
    }

    fn restart(&mut self) {
        self.seek_ms(0);
        if let Status::Ready { player, .. } = &self.status {
            player.play();
        }
    }

    /// Seek the current preview while keeping its play or pause state.
    pub(super) fn seek_ms(&mut self, milliseconds: u64) {
        if let Status::Ready {
            player,
            playback,
            position_ms,
            ..
        } = &mut self.status
        {
            if matches!(playback, PlayerState::Failed(_)) {
                *position_ms = milliseconds;
            } else {
                player.seek(milliseconds as f64 / 1_000.0);
                *position_ms = to_milliseconds(player.time());
            }
        }
    }

    /// Last observed playback position for the current preview revision.
    pub(super) fn position_ms(&self) -> Option<u64> {
        match &self.status {
            Status::Ready {
                position_ms,
                playback,
                ..
            } if !matches!(playback, PlayerState::Failed(_)) => Some(*position_ms),
            _ => None,
        }
    }

    pub(super) fn clear(&mut self) {
        self.pause();
        self.request.cancel();
        self.next_check = None;
        self.status = Status::Empty;
    }

    pub(super) fn invalidate(&mut self, refresh_required: bool) {
        if matches!(self.status, Status::Empty | Status::Message(_)) {
            return;
        }
        self.pause();
        self.request.cancel();
        self.next_check = None;
        self.status = Status::Stale { refresh_required };
    }

    pub(super) fn needs_refresh(&self) -> bool {
        matches!(
            self.status,
            Status::Stale {
                refresh_required: true
            }
        )
    }

    pub(super) fn refreshed(&mut self) {
        if self.needs_refresh() {
            self.status = Status::Stale {
                refresh_required: false,
            };
        }
    }

    pub(super) fn thumbnail_key(
        &self,
        playhead_ms: u64,
        duration_ms: u64,
    ) -> Option<crate::thumbnails::Key> {
        if let Status::Ready {
            player,
            playback: PlayerState::Failed(_),
            settings,
            ..
        } = &self.status
            && let MediaSource::File(path) = player.source()
        {
            let time_ms = rendered_frame_time(playhead_ms, duration_ms, settings.fps);
            return Some(crate::thumbnails::Key {
                path: path.clone(),
                time_ms,
            });
        }
        None
    }

    pub(super) fn fallback_thumbnail_settled(
        &self,
        playhead_ms: u64,
        duration_ms: u64,
        thumbnails: &crate::thumbnails::Thumbnails,
    ) -> bool {
        if matches!(
            self.status,
            Status::Ready {
                playback: PlayerState::Loading,
                ..
            }
        ) {
            return false;
        }
        self.thumbnail_key(playhead_ms, duration_ms)
            .is_none_or(|key| thumbnails.cached(&key))
    }
    pub(super) fn settled(&self) -> bool {
        !matches!(
            self.status,
            Status::Starting | Status::Running { .. } | Status::Cancelling
        )
    }

    pub(super) fn poll(&mut self, client: &Client, revision: Option<&str>, tx: &mut Tx) -> bool {
        let mut changed = false;
        if let Some(result) = self.request.take() {
            changed = self.accept(result, revision);
        }
        if let Some(next) = self.next_check {
            let remaining = next.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.next_check = None;
                if let Status::Running { id, .. } | Status::Ready { id, .. } = self.status {
                    self.request
                        .request((client.clone(), id), |(client, id)| client.job_status(id));
                }
            } else {
                tx.wake_after(remaining);
            }
        }
        if let Status::Ready {
            player,
            playback,
            position_ms,
            settings,
            ..
        } = &mut self.status
        {
            let now = player.state();
            let failed = matches!(now, PlayerState::Failed(_));
            let now_ms = (!failed).then(|| to_milliseconds(player.time()));
            changed |= *playback != now || now_ms.is_some_and(|ms| *position_ms != ms);
            *playback = now;
            if let Some(now_ms) = now_ms {
                *position_ms = now_ms;
            }
            if !failed && (player.is_playing() || player.is_seeking()) {
                tx.wake_after(Duration::from_secs(1) / settings.fps.max(1));
            }
        }
        changed
    }

    fn accept(&mut self, result: Result<JobInfo, ClientError>, revision: Option<&str>) -> bool {
        let job = match result {
            Ok(job) => job,
            Err(ClientError::Server { code: -32005, .. }) => {
                self.invalidate(true);
                return true;
            }
            Err(error) => {
                self.pause();
                self.status = Status::Message(error.to_string());
                return true;
            }
        };
        if revision != Some(job.revision.as_str()) {
            self.invalidate(true);
            return true;
        }
        match job.state {
            JobState::Running => {
                self.next_check = Some(Instant::now() + CHECK_INTERVAL);
                if let Status::Running { id, progress } = self.status
                    && id == job.id
                    && progress == job.progress_percent
                {
                    return false;
                }
                self.status = Status::Running {
                    id: job.id,
                    progress: job.progress_percent,
                };
            }
            JobState::Succeeded => {
                self.next_check = Some(Instant::now() + CHECK_INTERVAL);
                if let Status::Ready { id, .. } = self.status
                    && id == job.id
                {
                    return false;
                }
                let Some(path) = job.output else {
                    self.next_check = None;
                    self.status = Status::Message("The preview job returned no file.".into());
                    return true;
                };
                let player = Player::file(path);
                player.set_muted(false);
                if let Some(waker) = &self.waker {
                    player.set_waker(waker.clone());
                }
                player.preload();
                self.status = Status::Ready {
                    id: job.id,
                    playback: player.state(),
                    position_ms: to_milliseconds(player.time()),
                    player,
                    settings: job.settings,
                };
            }
            JobState::Failed => {
                self.pause();
                self.status = Status::Message(
                    job.error
                        .unwrap_or_else(|| "Preview rendering failed.".into()),
                );
            }
            JobState::Cancelled => {
                self.pause();
                self.status = Status::Message("Preview rendering was cancelled.".into());
            }
            JobState::Stale => self.invalidate(true),
        }
        true
    }
}

/// Show the current revision's preview and transport beside the inspector.
#[cfg(test)]
pub(super) fn view(state: &State, compact: bool, palette: &Theme) -> El {
    view_sized(state, compact, palette, 720.0, 444.0)
}
pub(super) fn view_sized(
    state: &State,
    compact: bool,
    palette: &Theme,
    viewer_width: f32,
    upper_height: f32,
) -> El {
    let preview = &state.preview;
    let render_disabled = state.busy
        || state.refresh_required
        || !preview.can_render()
        || !state.has_renderable_timeline();
    let mut header = row()
        .key("preview-header")
        .w_full()
        .h(44.0)
        .px(if compact { 8.0 } else { 12.0 })
        .items_center()
        .gap(if compact { 4.0 } else { 8.0 })
        .fill(palette.card)
        .child(
            text("Preview")
                .key("preview-heading")
                .role("heading")
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .font(type_::TITLE)
                .color(palette.text),
        );
    let rendering = matches!(preview.status, Status::Running { .. });
    if rendering {
        header = header.child(
            button("cancel-preview", "Cancel", false, palette)
                .label("Cancel preview render")
                .h(28.0)
                .press_scale(0.97)
                .on_press(State::cancel_preview),
        );
    }
    if !compact || !rendering {
        let label = if compact { "Render" } else { "Render preview" };
        let render = if render_disabled || matches!(preview.status, Status::Ready { .. }) {
            button("render-preview", label, render_disabled, palette)
        } else {
            crate::importer::add_button("render-preview", label, false, palette)
        };
        header = header.child(
            render
                .label("Render preview")
                .h(28.0)
                .press_scale(0.97)
                .on_press(State::render_preview),
        );
    }

    header = header.child(
        button(
            "open-export",
            if !compact && !state.export.settled() {
                "Exporting…"
            } else {
                "Export"
            },
            state.snapshot.is_none() && !state.export.has_job(),
            palette,
        )
        .h(28.0)
        .label("Open export panel")
        .on_press(|state: &mut State| state.show_panel(crate::EditorPanel::Export)),
    );

    let ratio = state.snapshot.as_ref().map_or(16.0 / 9.0, |s| {
        s.project.settings.width as f32 / s.project.settings.height.max(1) as f32
    });
    let stage_height = (upper_height - 88.0).max(40.0);
    let pad = if stage_height < 160.0 { 5.0 } else { 12.0 };
    let avail_w = (viewer_width - 2.0 * pad).max(32.0);
    let avail_h = (stage_height - 2.0 * pad).max(32.0);
    let aperture_w = avail_w.min(avail_h * ratio);
    let aperture_h = aperture_w / ratio;
    let short = aperture_h < 138.0;
    let mut aperture = col()
        .key("preview-aperture")
        .size(aperture_w, aperture_h)
        .min_h(0.0)
        .radius(3.0)
        .clip_rounded(3.0)
        .fill(crate::appearance::aperture(palette))
        .border(1.0, palette.separator)
        .center();
    let mut stage = col()
        .key("preview-stage")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .fill(palette.bg)
        .center();
    let mut output = None;
    let mut playing = false;
    let mut can_play = false;
    let mut format = None;
    let progress_label = match &preview.status {
        Status::Running {
            progress: Some(percent),
            ..
        } => Some(format!("Rendering preview… {percent}%")),
        _ => None,
    };
    let status = match &preview.status {
        Status::Empty if state.busy => "Loading timeline…",
        Status::Empty if state.snapshot.is_none() => "Open a project to preview it.",
        Status::Empty if !state.has_renderable_timeline() => {
            "Add your first media. Drop files here or choose Add media."
        }
        Status::Empty => "Render the timeline to preview it.",
        Status::Starting => "Starting preview…",
        Status::Running { .. } => progress_label.as_deref().unwrap_or("Rendering preview…"),
        Status::Cancelling => "Cancelling preview…",
        Status::Stale {
            refresh_required: true,
        } => "The timeline changed. Refresh before rendering a new preview.",
        Status::Stale {
            refresh_required: false,
        } => "The timeline changed. Render a new preview.",
        Status::Message(notice) => notice,
        Status::Ready {
            player,
            playback,
            settings,
            ..
        } => {
            playing = player.is_playing();
            can_play = !state.busy
                && !state.refresh_required
                && !matches!(playback, PlayerState::Failed(_));
            format = Some(format!(
                "{} × {} at {} fps",
                settings.width, settings.height, settings.fps,
            ));
            if let PlayerState::Failed(error) = playback {
                if let MediaSource::File(path) = player.source() {
                    output = Some(path.clone());
                }
                error
            } else {
                aperture = aperture.fill(Color::BLACK).child(
                    el().key("preview-video")
                        .label("Rendered timeline preview")
                        .w_full()
                        .grow(1.0)
                        .min_h(0.0)
                        .video(player, SurfaceFit::Fit),
                );
                match playback {
                    PlayerState::Ended => "Ended",
                    _ if playing => "Playing",
                    PlayerState::Loading => "Opening preview…",
                    _ => "Paused",
                }
            }
        }
    };
    let video_available = matches!(
        &preview.status,
        Status::Ready { playback, .. } if !matches!(playback, PlayerState::Failed(_))
    );
    let stage_import = state.snapshot.is_some()
        && !state.has_renderable_timeline()
        && !state.busy
        && !state.refresh_required
        && !state.media_dialog_open
        && !state.document_dialog_open
        && !state.export.choosing();
    if stage_import {
        let track_id = state.importer.target();
        stage = stage
            .on_drop_hover(move |s: &mut State, over, _| {
                s.importer.hover_track = if over { Some(track_id) } else { None }
            })
            .on_drop_files(move |s: &mut State, paths, _| s.stage_drop(track_id, paths));
    } else {
        stage = stage
            .focusable(true)
            .on_key(State::timeline_playback_shortcut);
    }
    let heading = match &preview.status {
        Status::Empty if state.busy => "Loading timeline",
        Status::Empty if state.snapshot.is_none() => "No project open",
        Status::Empty if !state.has_renderable_timeline() => "Add your first media",
        Status::Empty => "Preview not rendered",
        Status::Starting | Status::Running { .. } => "Rendering preview",
        Status::Cancelling => "Cancelling preview",
        Status::Stale { .. } => "Preview is out of date",
        Status::Message(_) => "Preview unavailable",
        Status::Ready { .. } => "Preview rendered",
    };
    if !video_available {
        let detail = if stage_import {
            format!(
                "Drop files here or browse. Review before appending to {}.",
                crate::importer::track_name(state, state.importer.target())
            )
        } else {
            status.to_owned()
        };
        let mut card = col()
            .key("preview-state-card")
            .w_full()
            .max_w(360.0)
            .padding(if short { 4.0 } else { 14.0 })
            .gap(if short { 4.0 } else { 8.0 })
            .items_center()
            .child(
                text(heading)
                    .key("preview-state-heading")
                    .font(rune::tok::TextStyle::new(
                        if short { 13.0 } else { 18.0 },
                        650.0,
                    ))
                    .color(palette.text),
            )
            .child(if short {
                el().key("preview-status").label(detail.clone())
            } else {
                text(detail)
                    .key("preview-status")
                    .w_full()
                    .align(Align::Center)
                    .wrap_anywhere()
                    .font(type_::BODY)
                    .color(palette.text_secondary)
            });
        if let Some(path) = &output {
            let display = path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy();
            card = card
                .fill(palette.card)
                .radius(8.0)
                .border(1.0, palette.card_border)
                .child(
                    text(format!("Output: {display}"))
                        .key("preview-output")
                        .w_full()
                        .truncate()
                        .help(path.display().to_string())
                        .label(format!("Rendered preview file: {}", path.display()))
                        .font(type_::BODY)
                        .color(palette.text),
                )
                .child(
                    text(path.display().to_string())
                        .w_full()
                        .wrap_anywhere()
                        .selectable(true)
                        .font(type_::LABEL)
                        .color(palette.text_secondary),
                );
        }
        if let Some(f) = format
            .as_ref()
            .filter(|_| matches!(preview.status, Status::Ready { .. }))
        {
            card = card.child(text(f).font(type_::LABEL).color(palette.text_secondary));
        }
        if stage_import {
            card = card.child(
                crate::importer::add_button("import-preview-stage", "Add media…", false, palette)
                    .on_press_tx(State::import_media),
            );
        }
        let frame_key = preview.thumbnail_key(state.playhead_ms(), state.timeline_duration_ms());
        let still = if let Some(key) = &frame_key {
            state.thumbnails.get(&key).map(|pixels| {
                (
                    pixels,
                    format!(
                        "Rendered frame · {} · Playback unavailable",
                        elapsed_time(key.time_ms)
                    ),
                )
            })
        } else if matches!(
            preview.status,
            Status::Empty
                | Status::Stale {
                    refresh_required: false
                }
        ) {
            state.snapshot.as_ref().and_then(|s| {
                s.project
                    .clips
                    .iter()
                    .filter(|c| {
                        s.project
                            .tracks
                            .iter()
                            .any(|t| t.id == c.track_id && t.kind == ave::model::TrackKind::Video)
                    })
                    .min_by_key(|c| (state.selected != Some(c.id), c.id))
                    .and_then(|c| {
                        state
                            .thumbnails
                            .get(&crate::thumbnails::Key::clip(c))
                            .map(|pixels| {
                                (
                                    pixels,
                                    format!(
                                        "Source still · {} · Timeline not rendered",
                                        c.path
                                            .file_name()
                                            .unwrap_or(c.path.as_os_str())
                                            .to_string_lossy()
                                    ),
                                )
                            })
                    })
            })
        } else {
            None
        };
        if let Some((pixels, caption)) = still {
            let caption_height = if compact || short { 24.0 } else { 38.0 };
            aperture = aperture
                .fill(Color::BLACK)
                .child(
                    el().key("preview-source-still")
                        .absolute(0.0, 0.0)
                        .size(aperture_w, aperture_h)
                        .pixels_fit(pixels, SurfaceFit::Fit)
                        .a11y_hidden(),
                )
                .child(
                    row()
                        .key("preview-still-caption")
                        .absolute(0.0, aperture_h - caption_height)
                        .size(aperture_w, caption_height)
                        .px(8.0)
                        .gap(6.0)
                        .items_center()
                        .fill(Color::BLACK.alpha(0.85))
                        .child(
                            text(caption)
                                .key("preview-state-heading")
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate()
                                .color(Color::WHITE)
                                .font(type_::LABEL),
                        )
                        .child(
                            if !compact
                                && !short
                                && let Some(path) = &output
                            {
                                text(path.display().to_string())
                                    .selectable(true)
                                    .key("preview-output")
                                    .w(150.0)
                                    .truncate()
                                    .color(Color::WHITE)
                                    .font(type_::LABEL)
                                    .help(format!("{} · {}", status, path.display()))
                                    .label(format!(
                                        "Rendered preview file: {}. {}",
                                        path.display(),
                                        status
                                    ))
                            } else {
                                el().key("preview-status").label(status)
                            },
                        ),
                );
        } else if let Some(key) = &frame_key {
            let (status_key, status) = if state.thumbnails.cached(key) {
                ("preview-frame-unavailable", "Rendered frame unavailable")
            } else {
                ("preview-frame-loading", "Loading rendered frame")
            };
            let time = elapsed_time(key.time_ms);
            aperture = aperture.fill(Color::BLACK).child(
                text(format!("{status} · {time}"))
                    .key(status_key)
                    .label(format!("{status} at {time}"))
                    .font(type_::LABEL)
                    .color(Color::WHITE),
            );
        } else {
            aperture = aperture.child(card);
        }
    }

    stage = stage.child(aperture);
    if let Some(path) = output.as_ref() {
        stage = stage.child(
            row().key("preview-output-path-row").w_full().px(8.0).child(
                text(path.display().to_string())
                    .key("preview-output-path")
                    .w_full()
                    .truncate()
                    .selectable(true)
                    .help(path.display().to_string())
                    .label(format!("Rendered preview file: {}", path.display()))
                    .font(type_::LABEL)
                    .color(palette.text_secondary),
            ),
        );
    }
    let timecode = format!(
        "{} / {}",
        elapsed_time(state.playhead_ms()),
        elapsed_time(state.timeline_duration_ms()),
    );
    let visible_timecode = if compact {
        elapsed_time(state.playhead_ms())
    } else {
        timecode.clone()
    };
    let transport_padding = if compact { 8.0 } else { 12.0 };
    let fallback_output = output.as_ref();
    let mut controls = row().key("preview-controls").gap(6.0).items_center().child(
        transport_button(
            "previous-frame",
            &PREVIOUS,
            "Previous frame",
            "Pause and step back one output frame",
            state.busy || state.refresh_required || state.playhead_ms() == 0,
            false,
            palette,
        )
        .on_press_tx(|state: &mut State, tx| {
            state.step_playhead(-1);
            tx.scroll_into_view_in("cut-horizontal-scroll", "cut-playhead");
        }),
    );
    if let Some(path) = fallback_output {
        controls = controls.child(
            button("open-preview-output", "Open in player", false, palette)
                .h(30.0)
                .px(8.0)
                .label(format!(
                    "Open rendered preview in player: {}",
                    path.display()
                ))
                .help(path.display().to_string())
                .on_press_tx(|state: &mut State, tx| {
                    let key_repeat = tx.key_repeat();
                    if let Err(error) = state.preview.open_fallback(tx, key_repeat) {
                        state.notice = Some(format!("Could not open rendered preview: {error}"));
                    }
                }),
        );
    } else {
        controls = controls.child(
            transport_button(
                "preview-play-pause",
                if playing { &PAUSE } else { &PLAY },
                if playing { "Pause" } else { "Play" },
                if playing {
                    "Pause (Space)"
                } else {
                    "Play (Space)"
                },
                !can_play,
                true,
                palette,
            )
            .on_press(|state: &mut State| state.preview.toggle_playback()),
        );
    }
    controls = controls.child(
        transport_button(
            "next-frame",
            &NEXT,
            "Next frame",
            "Pause and step forward one output frame",
            state.busy
                || state.refresh_required
                || state.playhead_ms() >= state.timeline_duration_ms(),
            false,
            palette,
        )
        .on_press_tx(|state: &mut State, tx| {
            state.step_playhead(1);
            tx.scroll_into_view_in("cut-horizontal-scroll", "cut-playhead");
        }),
    );
    if !compact {
        if fallback_output.is_none() {
            controls = controls.child(
                transport_button(
                    "restart-preview",
                    &RESTART,
                    "Restart playback",
                    "Restart from the beginning",
                    !can_play,
                    false,
                    palette,
                )
                .on_press(|state: &mut State| state.preview.restart()),
            );
        }
    }
    let mut transport = row()
        .key("preview-transport")
        .w_full()
        .h(44.0)
        .px(transport_padding)
        .gap(6.0)
        .items_center()
        .fill(palette.card)
        .child(
            text(visible_timecode)
                .key("preview-timecode")
                .label(timecode)
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .font(type_::MONO_CAPTION)
                .color(palette.text),
        )
        .child(controls);
    if !compact {
        let transport_status = if video_available {
            status
        } else {
            match &preview.status {
                Status::Empty => "Not rendered",
                Status::Starting | Status::Running { .. } => "Rendering",
                Status::Stale { .. } => "Out of date",
                Status::Ready { .. } | Status::Message(_) => "Unavailable",
                Status::Cancelling => "Cancelling",
            }
        };
        transport = transport.child(
            row().grow(1.0).min_w(0.0).justify_end().child(
                text(transport_status)
                    .key("preview-transport-status")
                    .truncate()
                    .font(type_::LABEL)
                    .color(palette.text_secondary),
            ),
        );
    }
    if let Some(format) = format.filter(|_| !compact) {
        header = header.child(
            text(format)
                .key("preview-settings")
                .min_w(0.0)
                .truncate()
                .font(type_::LABEL)
                .color(palette.text_secondary),
        );
    }

    col()
        .key("preview-panel")
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .child(header)
        .child(stage)
        .child(transport)
}

fn to_milliseconds(seconds: f64) -> u64 {
    (seconds * 1_000.0).round() as u64
}

// FFmpeg's accurate `-ss` seek returns the frame at or after the requested
// timestamp. Use floor-millisecond frame starts so the requested timestamp is
// still within the intended frame, then clamp EOF seeks to the final frame.
fn rendered_frame_time(position_ms: u64, duration_ms: u64, fps: u32) -> u64 {
    if duration_ms == 0 || fps == 0 {
        return 0;
    }
    let fps = u128::from(fps);
    let duration = u128::from(duration_ms);
    let frames = (duration * fps).div_ceil(1_000);
    let last_frame = frames.saturating_sub(1);
    let frame = (u128::from(position_ms.min(duration_ms)) * fps / 1_000).min(last_frame);
    (frame * 1_000 / fps).min(duration) as u64
}

fn elapsed_time(milliseconds: u64) -> String {
    let minutes = milliseconds / 60_000;
    let seconds = milliseconds / 1_000 % 60;
    let remainder = milliseconds % 1_000;
    format!("{minutes:02}:{seconds:02}.{remainder:03}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Cx, Env, Key, KeyEvent, Mods, Runtime, TextEdit, text_input};

    #[test]
    fn failed_playback_open_requests_native_path_per_activation() {
        let path =
            std::env::temp_dir().join(format!("ave-open-preview-{}.mp4", std::process::id()));
        let mut state = State::new();
        state.preview.status = Status::Ready {
            id: 1,
            player: Player::file(path.clone()),
            playback: PlayerState::Failed("unsupported".into()),
            position_ms: 0,
            settings: RenderSettings::default(),
        };
        let mut rt = Runtime::new(
            state,
            |state: &State, _: &mut Cx<State>| {
                let palette = rune::tok::theme(true);
                super::view_sized(state, true, &palette, 390.0, 460.0)
            },
            (390.0, 460.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.find("open-preview-output").is_some());
        assert!(rt.find("preview-frame-loading").is_some());
        rt.update(|state, tx| {
            state.preview.open_fallback(tx, true).unwrap();
            state.preview.open_fallback(tx, false).unwrap();
            state.preview.open_fallback(tx, false).unwrap();
        });
        assert_eq!(
            rt.take_path_requests(),
            [
                rune::PathRequest {
                    path: path.clone(),
                    action: rune::PathAction::Open,
                },
                rune::PathRequest {
                    path,
                    action: rune::PathAction::Open,
                }
            ]
        );
    }

    #[test]
    fn failed_rendered_frame_replaces_loading_message_and_keeps_open_action() {
        let root = std::env::temp_dir().join(format!(
            "ave-frame-failure-{}-{:?}",
            std::process::id(),
            Instant::now()
        ));
        std::fs::create_dir(&root).unwrap();
        let mut editor = ave::model::Editor::default();
        let project = editor.create(&root.join("project.ave.json")).unwrap();
        drop(editor);
        std::fs::remove_dir_all(&root).unwrap();

        let mut state = State::new();
        state.client = Client::new(root.join("missing.sock"));
        state.snapshot = Some(ave::rpc::TimelineSnapshot {
            project,
            path: None,
            document_id: Some("test".into()),
            revision: "test-1".into(),
            can_undo: false,
            can_redo: false,
        });
        state.preview.status = Status::Ready {
            id: 1,
            player: Player::file(root.join("preview.mp4")),
            playback: PlayerState::Failed("unsupported".into()),
            position_ms: 0,
            settings: RenderSettings::default(),
        };

        let key = state.preview.thumbnail_key(0, 0).unwrap();
        let mut rt = Runtime::new(
            state,
            |state: &State, _: &mut Cx<State>| {
                let palette = rune::tok::theme(true);
                super::view_sized(state, true, &palette, 390.0, 460.0)
            },
            (390.0, 460.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.find("preview-frame-loading").is_some());

        rt.update(|state, _| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !state.thumbnails.cached(&key) {
                state.thumbnails.poll(
                    &state.client,
                    state.snapshot.as_ref(),
                    false,
                    None,
                    vec![key.clone()],
                );
                assert!(
                    Instant::now() < deadline,
                    "thumbnail request did not settle"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(state.thumbnails.get(&key).is_none());
        });

        rt.frame(0.016);
        assert!(rt.find("preview-frame-loading").is_none());
        assert!(rt.find("preview-frame-unavailable").is_some());
        assert!(rt.find("open-preview-output").is_some());
    }

    #[test]
    fn rendered_fallback_seek_uses_output_frames_and_clamps_eof() {
        for (fps, frame_times, seek_times) in [
            (30, [0, 34, 67, 1_000], [0, 33, 66, 966]),
            (60, [0, 17, 34, 1_000], [0, 16, 33, 983]),
        ] {
            for (frame_time, seek_time) in frame_times.into_iter().zip(seek_times) {
                assert_eq!(rendered_frame_time(frame_time, 1_000, fps), seek_time);
            }
        }
        assert_eq!(rendered_frame_time(10, 0, 30), 0);
    }

    #[test]
    fn viewer_space_is_scoped_and_respects_text_and_dialog_focus() {
        fn view(state: &State, _: &mut Cx<State>) -> El {
            let theme = rune::tok::theme(true);
            col()
                .child(
                    text_input(&state.document_path, type_::BODY)
                        .key("edit-test")
                        .h(36.0)
                        .on_edit(|s: &mut State| &mut s.document_path),
                )
                .child(super::view(state, false, &theme))
        }
        let mut state = State::new();
        state.document_path = TextEdit::new("test");
        let mut rt = Runtime::new(state, view, (720.0, 480.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let space = || KeyEvent {
            key: Key::Text(" ".into()),
            mods: Mods::default(),
        };
        let (x, y) = rt.find("edit-test").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        rt.key(space());
        rt.frame(0.016);
        assert!(rt.state.notice.is_none());
        let (x, y) = rt.find("preview-stage").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        rt.key(space());
        rt.frame(0.016);
        assert_eq!(
            rt.state.notice.as_deref(),
            Some("Render a preview before playing.")
        );
        rt.state.notice = None;
        rt.state.document_dialog_open = true;
        rt.key(space());
        rt.frame(0.016);
        assert!(rt.state.notice.is_none());
        assert!(rt.find("preview-play-pause").is_some());
    }
}
