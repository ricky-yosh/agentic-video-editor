//! Rendering and playback for the current timeline revision.

use std::time::{Duration, Instant};

use ave::jobs::{JobInfo, JobState};
use ave::rpc::{Client, ClientError};
use ave::settings::RenderSettings;
use rune::tok::{Theme, type_};
use rune::{
    Align, Color, El, Latest, MediaSource, Player, PlayerState, SurfaceFit, Tx, Waker, col, el,
    row, text,
};

use crate::{State, button};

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
    Running(u64),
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
        if let Status::Running(id) = self.status {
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

    fn toggle_playback(&self) {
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
            && !matches!(playback, PlayerState::Failed(_))
        {
            player.seek(milliseconds as f64 / 1_000.0);
            *position_ms = to_milliseconds(player.time());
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

    pub(super) fn settled(&self) -> bool {
        !matches!(
            self.status,
            Status::Starting | Status::Running(_) | Status::Cancelling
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
                if let Status::Running(id) | Status::Ready { id, .. } = self.status {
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
            let now_ms = to_milliseconds(player.time());
            changed |= *playback != now || *position_ms != now_ms;
            *playback = now;
            *position_ms = now_ms;
            if player.is_playing() || player.is_seeking() {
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
                if let Status::Running(id) = self.status
                    && id == job.id
                {
                    return false;
                }
                self.status = Status::Running(job.id);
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
pub(super) fn view(state: &State, compact: bool, palette: &Theme) -> El {
    let preview = &state.preview;
    let render_disabled = state.busy
        || state.refresh_required
        || !preview.can_render()
        || !state.has_renderable_timeline();
    let mut header = row()
        .key("preview-header")
        .w_full()
        .h(44.0)
        .px(12.0)
        .items_center()
        .gap(8.0)
        .fill(palette.card)
        .child(
            text("Preview")
                .key("preview-heading")
                .role("heading")
                .grow(1.0)
                .font(type_::TITLE)
                .color(palette.text),
        );
    let rendering = matches!(preview.status, Status::Running(_));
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
        header = header.child(
            button("render-preview", label, render_disabled, palette)
                .label("Render preview")
                .h(28.0)
                .press_scale(0.97)
                .on_press(State::render_preview),
        );
    }

    let mut stage = col()
        .key("preview-stage")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .fill(Color::BLACK)
        .center();
    let mut playing = false;
    let mut can_play = false;
    let mut format = None;
    let status = match &preview.status {
        Status::Empty if state.busy => "Loading timeline…",
        Status::Empty if state.snapshot.is_none() => "Open a project to preview it.",
        Status::Empty if !state.has_renderable_timeline() => {
            "Add a clip or title to render a preview."
        }
        Status::Empty => "Render the timeline to preview it.",
        Status::Starting => "Starting preview…",
        Status::Running(_) => "Rendering preview…",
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
            can_play = !state.busy && !matches!(playback, PlayerState::Failed(_));
            format = Some(format!(
                "{} × {} at {} fps",
                settings.width, settings.height, settings.fps,
            ));
            if let PlayerState::Failed(error) = playback {
                if let MediaSource::File(path) = player.source() {
                    stage = stage.child(
                        stage_text("preview-output", path.to_string_lossy().as_ref())
                            .label("Rendered preview file"),
                    );
                }
                error
            } else {
                stage = stage.child(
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
    if !video_available {
        stage = stage.child(stage_text("preview-status", status));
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
    let mut transport = row()
        .key("preview-transport")
        .w_full()
        .h(40.0)
        .px(transport_padding)
        .items_center()
        .gap(6.0)
        .fill(palette.card)
        .child(
            text(visible_timecode)
                .key("preview-timecode")
                .label(timecode)
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .font(type_::MONO_CAPTION)
                .color(palette.text_secondary),
        )
        .child(
            button(
                "preview-play-pause",
                if playing { "Pause" } else { "Play" },
                !can_play,
                palette,
            )
            .h(28.0)
            .px(transport_padding)
            .press_scale(0.97)
            .on_press(|state: &mut State| state.preview.toggle_playback()),
        )
        .child(
            button("restart-preview", "Restart", !can_play, palette)
                .h(28.0)
                .px(transport_padding)
                .press_scale(0.97)
                .on_press(|state: &mut State| state.preview.restart()),
        );
    if video_available && !compact {
        transport = transport.child(
            text(status)
                .key("preview-status")
                .min_w(0.0)
                .truncate()
                .font(type_::LABEL)
                .color(palette.text_secondary),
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

fn stage_text(key: &str, content: &str) -> El {
    text(content)
        .key(key)
        .w_full()
        .px(16.0)
        .wrap_anywhere()
        .font(type_::BODY)
        .color(Color::WHITE.alpha(0.72))
        .align(Align::Center)
}

fn to_milliseconds(seconds: f64) -> u64 {
    (seconds * 1_000.0).round() as u64
}

fn elapsed_time(milliseconds: u64) -> String {
    let minutes = milliseconds / 60_000;
    let seconds = milliseconds / 1_000 % 60;
    let remainder = milliseconds % 1_000;
    format!("{minutes:02}:{seconds:02}.{remainder:03}")
}
