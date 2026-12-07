//! The Cut workspace's time ruler, playhead, and media lanes.

use ave::model::{Clip, ClipEdge, Project, Track, TrackKind};
use ave::rpc::TimelineEdit;
use ave::transition::{Transition, TransitionKind};
use rune::tok::{TextStyle, Theme};
use rune::{Color, Cursor, Drag, El, Phase, ScrollSpec, Spring, col, el, row, text};

use crate::State;

fn rail_width(width: f32) -> f32 {
    if width >= 1400.0 {
        198.0
    } else if width >= 1000.0 {
        136.0
    } else {
        112.0
    }
}
const RULER_HEIGHT: f32 = 32.0;
fn title_height(width: f32) -> f32 {
    if width >= 1400.0 { 44.0 } else { 38.0 }
}
const MIN_SEQUENCE_WIDTH: f32 = 240.0;
pub(super) const MAX_ZOOM: u8 = 5;
const MAX_SEQUENCE_WIDTH: f32 = 65_536.0;
const AXIS_INSET: f32 = 8.0;
const TRACK_LABEL: TextStyle = TextStyle::new(12.0, 600.0);
const CLIP_LABEL: TextStyle = TextStyle::new(12.0, 550.0);
const TIME_LABEL: TextStyle = TextStyle::new(11.0, 500.0).mono();

#[derive(Clone, Copy)]
struct Axis {
    width: f32,
    extent_ms: u64,
    duration_ms: u64,
    fps: u32,
}

impl Axis {
    fn new(project: &Project, width: f32, zoom: u8) -> Self {
        let duration_ms = duration_ms(project);
        Self {
            width: (viewport_width(width) * f32::from(1_u16 << zoom.min(MAX_ZOOM)))
                .min(MAX_SEQUENCE_WIDTH),
            extent_ms: duration_ms.max(1_000),
            duration_ms,
            fps: project.settings.fps,
        }
    }

    fn length(&self, ms: u64) -> f32 {
        (f64::from(self.width - 2.0 * AXIS_INSET) * ms as f64 / self.extent_ms as f64) as f32
    }

    fn x(&self, ms: u64) -> f32 {
        AXIS_INSET + self.length(ms)
    }

    fn time_at(&self, x: f32) -> u64 {
        let fraction = (x - AXIS_INSET) / (self.width - 2.0 * AXIS_INSET);
        let ms = (f64::from(fraction.clamp(0.0, 1.0)) * self.extent_ms as f64).round() as u64;
        self.snap_to_frame(ms)
    }

    fn snap_to_frame(&self, ms: u64) -> u64 {
        if ms >= self.duration_ms {
            return self.duration_ms;
        }
        let frame = nearest_frame(ms, self.fps).min(self.end_frame() - 1);
        self.frame_time(frame)
    }

    fn step(&self, ms: u64, delta: i32) -> u64 {
        let end_frame = self.end_frame();
        let frame = if ms >= self.duration_ms {
            end_frame
        } else {
            nearest_frame(ms, self.fps).min(end_frame - 1)
        };
        let frame = if delta < 0 {
            frame.saturating_sub(u128::from(delta.unsigned_abs()))
        } else {
            frame + u128::from(delta.unsigned_abs())
        };
        self.frame_time(frame)
    }

    fn end_frame(&self) -> u128 {
        // The final seekable frame must have a whole-millisecond timestamp before the end.
        self.duration_ms.checked_sub(1).map_or(0, |last_ms| {
            u128::from(last_ms) * u128::from(self.fps) / 1_000 + 1
        })
    }

    fn frame_time(&self, frame: u128) -> u64 {
        // A rounded-down seek may still be inside the preceding decoded frame.
        (frame * 1_000)
            .div_ceil(u128::from(self.fps))
            .min(u128::from(self.duration_ms)) as u64
    }

    fn major_interval(&self) -> u64 {
        // Choose a 1, 2, or 5 multiple of a power of ten at a readable spacing.
        let count = ((self.width - 2.0 * AXIS_INSET) / 72.0) as u64;
        let target = self.extent_ms.div_ceil(count.max(1));
        let magnitude = 10_u64.pow(target.ilog10());
        [1, 2, 5, 10]
            .map(|multiple| magnitude.saturating_mul(multiple))
            .into_iter()
            .find(|&interval| interval >= target)
            .unwrap_or(u64::MAX)
    }

    fn ticks(&self, interval_ms: u64) -> impl Iterator<Item = u64> {
        let extent_ms = self.extent_ms;
        std::iter::successors(Some(0_u64), move |ms| ms.checked_add(interval_ms))
            .take_while(move |&ms| ms < extent_ms)
    }
}

pub(super) fn step_frame(project: &Project, current_ms: u64, delta: i32) -> u64 {
    Axis::new(project, 900.0, 0).step(current_ms, delta)
}

fn viewport_width(window_width: f32) -> f32 {
    (window_width - rail_width(window_width)).max(MIN_SEQUENCE_WIDTH)
}

impl State {
    pub(super) fn set_timeline_zoom(&mut self, zoom: u8, window_width: f32, tx: &mut rune::Tx) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        if self.clip_drag.is_some() || self.gain_drag.is_some() {
            return;
        }
        let zoom = zoom.min(MAX_ZOOM);
        if self.timeline_zoom == zoom {
            return;
        }
        self.timeline_zoom = zoom;
        let axis = Axis::new(&snapshot.project, window_width, zoom);
        let viewport = viewport_width(window_width);
        let playhead = self.playhead_ms();
        let anchor = self.selected_clip().map_or(playhead, |clip| {
            let end = clip.start_ms + clip.duration_ms;
            if playhead >= clip.start_ms && playhead <= end {
                playhead
            } else {
                clip.start_ms + clip.duration_ms / 2
            }
        });
        let offset = (axis.x(anchor) - viewport / 2.0).clamp(0.0, (axis.width - viewport).max(0.0));
        // Keep geometry and scroll offset in sync during zoom; do not animate between scales.
        tx.instant();
        tx.scroll_to_x("cut-horizontal-scroll", offset);
    }
}

fn nearest_frame(ms: u64, fps: u32) -> u128 {
    (u128::from(ms) * u128::from(fps) + 500) / 1_000
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragKind {
    Trim(ClipEdge),
    Move,
}

/// A local-only drag proposal. Backend state is not changed until release.
pub(super) struct ClipDrag {
    clip_id: u64,
    kind: DragKind,
    track_id: u64,
    revision: String,
    origin_ms: u64,
    milliseconds_per_point: f64,
    requested_ms: u64,
    proposal: Option<Clip>,
    feedback: Option<String>,
}

impl ClipDrag {
    pub(super) fn feedback(&self) -> Option<&str> {
        self.feedback.as_deref()
    }
}

pub(super) struct GainDrag {
    id: u64,
    revision: String,
    initial: u16,
    value: u16,
    pub(super) feedback: String,
}

impl State {
    fn gain_drag_event(&mut self, id: u64, drag: &Drag) {
        match drag.phase {
            Phase::Down => {
                if self.busy || self.refresh_required {
                    return;
                }
                self.select_from_timeline(id);
                let Some(snapshot) = &self.snapshot else {
                    return;
                };
                let Some(clip) = snapshot.project.clips.iter().find(|c| c.id == id) else {
                    return;
                };
                self.gain_drag = Some(GainDrag {
                    id,
                    revision: snapshot.revision.clone(),
                    initial: clip.gain_percent,
                    value: clip.gain_percent,
                    feedback: format!("Clip {id} gain: {}%", clip.gain_percent),
                });
            }
            Phase::Move | Phase::Up => {
                let Some(mut gesture) = self.gain_drag.take() else {
                    return;
                };
                if drag.cancelled()
                    || self.busy
                    || self.refresh_required
                    || gesture.id != id
                    || self
                        .snapshot
                        .as_ref()
                        .is_none_or(|s| s.revision != gesture.revision)
                {
                    return;
                }
                let dy = if drag.dy.abs() < 2.0 { 0.0 } else { drag.dy };
                gesture.value = (f32::from(gesture.initial) - dy * 5.0)
                    .round()
                    .clamp(0.0, 200.0) as u16;
                gesture.feedback = format!("Clip {id} gain: {}%", gesture.value);
                if matches!(drag.phase, Phase::Move) {
                    self.gain_drag = Some(gesture);
                } else if gesture.value != gesture.initial {
                    self.submit(TimelineEdit::SetClipAudio {
                        clip_id: id,
                        gain_percent: Some(gesture.value),
                        muted: None,
                    });
                }
            }
        }
    }
}

impl State {
    fn clip_drag_event(&mut self, id: u64, kind: DragKind, axis: Axis, drag: &Drag) {
        match drag.phase {
            Phase::Down => {
                if self.busy || self.refresh_required {
                    return;
                }
                self.select_from_timeline(id);
                let Some(snapshot) = &self.snapshot else {
                    return;
                };
                let Some(clip) = snapshot.project.clips.iter().find(|clip| clip.id == id) else {
                    return;
                };
                let origin_ms = match kind {
                    DragKind::Trim(ClipEdge::End) => clip.start_ms + clip.duration_ms,
                    _ => clip.start_ms,
                };
                self.clip_drag = Some(ClipDrag {
                    clip_id: id,
                    kind,
                    track_id: clip.track_id,
                    revision: snapshot.revision.clone(),
                    origin_ms,
                    milliseconds_per_point: axis.extent_ms as f64
                        / f64::from(axis.width - 2.0 * AXIS_INSET),
                    requested_ms: origin_ms,
                    proposal: None,
                    feedback: None,
                });
                self.notice = None;
            }
            Phase::Move | Phase::Up => {
                let Some(mut gesture) = self.clip_drag.take() else {
                    return;
                };
                if drag.cancelled() {
                    self.notice = None;
                    return;
                }
                if self.busy
                    || self.refresh_required
                    || gesture.clip_id != id
                    || gesture.kind != kind
                {
                    return;
                }
                let Some(snapshot) = &self.snapshot else {
                    return;
                };
                if gesture.revision != snapshot.revision {
                    self.notice = Some("Timeline changed during the gesture. Drag again.".into());
                    return;
                }
                let threshold = if kind == DragKind::Move { 4.0 } else { 2.0 };
                let delta = if drag.dx.abs() < threshold {
                    0
                } else {
                    (f64::from(drag.dx) * gesture.milliseconds_per_point).round() as i128
                };
                let raw_ms = i128::from(gesture.origin_ms)
                    .saturating_add(delta)
                    .clamp(0, i128::from(u64::MAX)) as u64;
                if raw_ms == gesture.origin_ms {
                    if matches!(drag.phase, Phase::Move) {
                        gesture.proposal = None;
                        gesture.feedback = None;
                        self.clip_drag = Some(gesture);
                    }
                    self.notice = None;
                    return;
                }
                gesture.requested_ms = if kind == DragKind::Move {
                    (nearest_frame(raw_ms, axis.fps) * 1_000)
                        .div_ceil(u128::from(axis.fps))
                        .min(u128::from(u64::MAX)) as u64
                } else {
                    raw_ms
                };
                let candidate = match kind {
                    DragKind::Trim(edge) => {
                        snapshot
                            .project
                            .preview_trim_edge(id, edge, gesture.requested_ms)
                    }
                    DragKind::Move => snapshot.project.preview_move_clip(
                        id,
                        gesture.track_id,
                        gesture.requested_ms,
                    ),
                };
                match candidate {
                    Ok(project) => {
                        let original = snapshot.project.clips.iter().find(|clip| clip.id == id);
                        gesture.proposal = project.clips.into_iter().find(|clip| clip.id == id);
                        gesture.feedback = gesture.proposal.as_ref().map(|clip| {
                            let (action, actual) = match kind {
                                DragKind::Trim(ClipEdge::Start) => ("Trim start", clip.start_ms),
                                DragKind::Trim(ClipEdge::End) => {
                                    ("Trim end", clip.start_ms + clip.duration_ms)
                                }
                                DragKind::Move => ("Move", clip.start_ms),
                            };
                            let snapped = (nearest_frame(raw_ms, axis.fps) * 1_000)
                                .div_ceil(u128::from(axis.fps))
                                .min(u128::from(u64::MAX))
                                as u64;
                            let limit = if matches!(kind, DragKind::Trim(_))
                                && (actual != snapped
                                    || i128::from(gesture.origin_ms).saturating_add(delta) < 0)
                            {
                                " · source/clip limit"
                            } else {
                                ""
                            };
                            format!(
                                "{action} · {:.3}s duration · {:.3}s edge{limit}",
                                clip.duration_ms as f64 / 1000.0,
                                actual as f64 / 1000.0
                            )
                        });
                        self.notice = None;
                        if matches!(drag.phase, Phase::Up) {
                            if gesture.proposal.as_ref() != original {
                                let edit = match kind {
                                    DragKind::Trim(edge) => TimelineEdit::TrimEdge {
                                        clip_id: id,
                                        edge,
                                        time_ms: gesture.requested_ms,
                                    },
                                    DragKind::Move => TimelineEdit::MoveClip {
                                        clip_id: id,
                                        track_id: gesture.track_id,
                                        start_ms: gesture.requested_ms,
                                    },
                                };
                                self.submit(edit);
                            }
                            return;
                        }
                    }
                    Err(error) => {
                        gesture.proposal = None;
                        gesture.feedback = Some(format!("Cannot place: {error}"));
                        if matches!(drag.phase, Phase::Up) {
                            self.notice = Some(error.to_string());
                        }
                    }
                }
                if matches!(drag.phase, Phase::Move) {
                    self.clip_drag = Some(gesture);
                }
            }
        }
    }
}

pub(super) fn duration_ms(project: &Project) -> u64 {
    project
        .clips
        .iter()
        .map(|clip| clip.start_ms.saturating_add(clip.duration_ms))
        .chain(
            project
                .titles
                .iter()
                .map(|title| title.spec.start_ms.saturating_add(title.spec.duration_ms)),
        )
        .max()
        .unwrap_or(0)
}

pub(super) fn natural_height(project: &Project, width: f32) -> f32 {
    RULER_HEIGHT
        + if project.titles.is_empty() {
            0.0
        } else {
            title_height(width)
        }
        + project
            .tracks
            .iter()
            .map(|track| track_height(track.kind, width))
            .sum::<f32>()
}

fn track_height(kind: TrackKind, width: f32) -> f32 {
    match kind {
        TrackKind::Video => {
            if width >= 1400.0 {
                84.0
            } else if width < 850.0 {
                50.0
            } else {
                58.0
            }
        }
        TrackKind::Audio => {
            if width >= 1400.0 {
                78.0
            } else if width < 850.0 {
                60.0
            } else {
                70.0
            }
        }
    }
}

pub(super) fn view(state: &State, palette: &Theme, width: f32) -> El {
    let Some(snapshot) = &state.snapshot else {
        return el().key("cut-timeline").w_full().grow(1.0).fill(palette.bg);
    };
    let project = &snapshot.project;
    let axis = Axis::new(project, width, state.timeline_zoom);
    let accent = crate::appearance::accent(palette);
    let mut height = RULER_HEIGHT;
    let mut rail = col()
        .key("cut-track-rail")
        .w(rail_width(width))
        .shrink_by(0.0)
        .fill(palette.card)
        .border_sides([0.0, 1.0, 0.0, 0.0], palette.separator)
        .child(rail_label(
            "Tracks",
            RULER_HEIGHT,
            palette.text_secondary,
            palette,
        ));
    let mut lanes = col().key("cut-time-lanes").w(axis.width).child(ruler(
        axis,
        state.playhead_ms(),
        accent,
        palette,
    ));

    if !project.titles.is_empty() {
        height += title_height(width);
        rail = rail.child(rail_label(
            "Titles",
            title_height(width),
            palette.text,
            palette,
        ));
        lanes = lanes.child(title_lane(project, &axis, state, palette, width));
    }
    for track in project.tracks.iter().rev() {
        let name = crate::importer::track_name(state, track.id);
        let lane_height = track_height(track.kind, width);
        height += lane_height;
        let target = state.importer.target() == track.id;
        let track_id = track.id;
        rail = rail.child(
            row()
                .key(format!("cut-rail-track-{track_id}"))
                .w_full()
                .h(lane_height)
                .shrink_by(0.0)
                .px(7.0)
                .items_center()
                .gap(4.0)
                .fill(if target {
                    crate::appearance::selected(palette)
                } else {
                    palette.card
                })
                .border_sides(
                    [0.0, 0.0, 1.0, if target { 3.0 } else { 0.0 }],
                    if target { accent } else { palette.separator },
                )
                .child(
                    col()
                        .key(format!("select-import-track-{track_id}"))
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .focusable(true)
                        .press_on_return()
                        .role("button")
                        .label(format!("Set import destination to {name}"))
                        .checked(target)
                        .help(format!("Append new media to {name}"))
                        .on_press(move |s: &mut State| s.set_import_target(track_id))
                        .child(text(name).font(TRACK_LABEL).color(palette.text).truncate())
                        .child(
                            text(match track.layout {
                                ave::model::TrackLayout::Positioned => "Positioned",
                                ave::model::TrackLayout::Ripple => "Ripple",
                            })
                            .font(TIME_LABEL)
                            .color(palette.text_secondary)
                            .truncate(),
                        ),
                )
                .child(
                    crate::button(
                        format!("cut-mute-track-{track_id}"),
                        if track.muted { "M×" } else { "M" },
                        state.busy || state.refresh_required,
                        palette,
                    )
                    .h(24.0)
                    .px(7.0)
                    .checked(track.muted)
                    .label(format!(
                        "{} track {track_id}",
                        if track.muted { "Unmute" } else { "Mute" }
                    ))
                    .help("Toggle track audio")
                    .on_press({
                        let muted = !track.muted;
                        move |s: &mut State| {
                            s.submit(TimelineEdit::SetTrackMute { track_id, muted })
                        }
                    }),
                ),
        );
        lanes = lanes.child(media_lane(
            project,
            track,
            lane_height,
            &axis,
            state,
            palette,
            accent,
        ));
    }

    // Grid lines and the playhead share the ruler's scale and scroll with the sequence.
    let preview_width = state
        .clip_drag
        .as_ref()
        .and_then(|trim| trim.proposal.as_ref())
        .map_or(axis.width, |clip| {
            axis.x(clip.start_ms + clip.duration_ms) + AXIS_INSET
        });
    let mut sequence = el()
        .key("cut-sequence")
        .size(axis.width.max(preview_width), height);
    for ms in axis.ticks(axis.major_interval()) {
        sequence = sequence.child(
            el().absolute(axis.x(ms), RULER_HEIGHT)
                .size(1.0, height - RULER_HEIGHT)
                .fill(palette.separator),
        );
    }
    sequence = sequence.child(lanes.absolute(0.0, 0.0));
    if let Some(gesture) = &state.clip_drag
        && let Some(proposal) = &gesture.proposal
        && let Some(feedback) = gesture.feedback()
    {
        let lane_top = RULER_HEIGHT
            + if project.titles.is_empty() {
                0.0
            } else {
                title_height(width)
            }
            + project
                .tracks
                .iter()
                .rev()
                .take_while(|t| t.id != proposal.track_id)
                .map(|t| track_height(t.kind, width))
                .sum::<f32>();
        let edge = match gesture.kind {
            DragKind::Trim(ClipEdge::End) => proposal.start_ms + proposal.duration_ms,
            _ => proposal.start_ms,
        };
        let x = (axis.x(edge) - 188.0).clamp(2.0, (axis.width - 194.0).max(2.0));
        sequence = sequence.child(
            col()
                .key("local-gesture-callout")
                .absolute(x, (lane_top - 36.0).max(0.0))
                .size(190.0, 34.0)
                .px(6.0)
                .center()
                .gap(2.0)
                .radius(5.0)
                .fill(palette.card)
                .border(1.0, accent)
                .child(
                    text(format!(
                        "{} · {:.3}s",
                        match gesture.kind {
                            DragKind::Trim(ClipEdge::Start) => "Start",
                            DragKind::Trim(ClipEdge::End) => "End",
                            DragKind::Move => "Move",
                        },
                        edge as f64 / 1000.0
                    ))
                    .w_full()
                    .truncate()
                    .font(CLIP_LABEL)
                    .color(palette.text),
                )
                .child(
                    text(format!(
                        "Duration {:.3}s{}",
                        proposal.duration_ms as f64 / 1000.0,
                        if feedback.contains("limit") {
                            " · limit"
                        } else {
                            ""
                        }
                    ))
                    .w_full()
                    .truncate()
                    .font(TIME_LABEL)
                    .color(palette.text_secondary),
                ),
        );
    }
    if axis.duration_ms != 0 {
        let playhead_x = axis.x(state.playhead_ms().min(axis.duration_ms));
        sequence = sequence
            .child(
                el().key("cut-playhead")
                    .absolute(playhead_x, 3.0)
                    .size(1.0, height - 3.0)
                    .fill(accent),
            )
            .child(
                el().absolute(playhead_x - 3.0, 2.0)
                    .size(7.0, 8.0)
                    .radius(2.0)
                    .fill(accent),
            );
    }

    col()
        .key("cut-timeline")
        .on_key(State::timeline_playback_shortcut)
        .label("Multitrack timeline")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .fill(palette.bg)
        .scroll(ScrollSpec::default())
        .child(
            row().w_full().min_h(height).child(rail).child(
                col()
                    .key("cut-horizontal-scroll")
                    .grow(1.0)
                    .min_w(0.0)
                    .h(height)
                    .scroll_x()
                    .child(sequence),
            ),
        )
}

fn rail_label(label: impl Into<String>, height: f32, color: Color, palette: &Theme) -> El {
    row()
        .w_full()
        .h(height)
        .shrink_by(0.0)
        .px(12.0)
        .items_center()
        .border_sides([0.0, 0.0, 1.0, 0.0], palette.separator)
        .child(text(label).font(TRACK_LABEL).color(color))
}

fn ruler(axis: Axis, ms: u64, accent: Color, palette: &Theme) -> El {
    let total = axis.duration_ms;
    let mut ruler = el()
        .key("cut-ruler")
        .w_full()
        .h(RULER_HEIGHT)
        .shrink_by(0.0)
        .fill(palette.card)
        .border_sides([0.0, 0.0, 1.0, 0.0], palette.separator);

    let major = axis.major_interval();
    let minor = (major / 5).max(1);
    for ms in axis.ticks(minor) {
        let x = axis.x(ms);
        let is_major = ms.is_multiple_of(major);
        let tick_height = if is_major { 8.0 } else { 4.0 };
        ruler = ruler.child(
            el().absolute(x, RULER_HEIGHT - tick_height - 1.0)
                .size(1.0, tick_height)
                .fill(if is_major {
                    palette.text_secondary
                } else {
                    palette.separator
                }),
        );
        if is_major && x + 56.0 < axis.width {
            let seconds = ms / 1_000;
            let label = if major < 1_000 {
                format!("{seconds}.{:03}s", ms % 1_000)
            } else {
                format!("{:02}:{:02}", seconds / 60, seconds % 60)
            };
            ruler = ruler.child(
                text(label)
                    .absolute(x + 4.0, 6.0)
                    .font(TIME_LABEL)
                    .color(palette.text_secondary)
                    .a11y_hidden(),
            );
        }
    }

    if total == 0 {
        return ruler;
    }
    let frame_ms = 1_000.0 / f64::from(axis.fps);
    ruler
        .role("slider")
        .label("Timeline playhead")
        .cursor(Cursor::ResizeEw)
        .focus_ring(1.0, -1.0, accent)
        .range_value(ms.min(total) as f64, 0.0, total as f64)
        .range_step(frame_ms)
        .a11y_value(format!("{:.3} seconds", ms.min(total) as f64 / 1_000.0))
        .on_press_tx(move |state: &mut State, tx| {
            if let Some(point) = tx.press_point() {
                state.seek_timeline(axis.time_at(point.x));
            }
        })
        .on_drag(
            move |state: &mut State, drag: &mut Drag, _| match drag.phase {
                Phase::Move => {
                    drag.data = 1.0;
                    state.seek_timeline(axis.time_at(drag.x));
                }
                Phase::Up if drag.data != 0.0 && !drag.cancelled() => {
                    state.seek_timeline(axis.time_at(drag.x));
                }
                _ => {}
            },
        )
        .on_step(move |state: &mut State, delta, _| {
            state.seek_timeline(axis.step(state.playhead_ms(), delta));
        })
        .on_step_limit(move |state: &mut State, end, _| {
            state.seek_timeline(if end { total } else { 0 });
        })
        .on_set_value(move |state: &mut State, value, _| {
            state.seek_timeline(axis.snap_to_frame(value.round() as u64));
        })
}

fn media_lane(
    project: &Project,
    track: &Track,
    height: f32,
    axis: &Axis,
    state: &State,
    palette: &Theme,
    accent: Color,
) -> El {
    let tint = match track.kind {
        TrackKind::Video => crate::appearance::video(palette),
        TrackKind::Audio => crate::appearance::audio(palette),
    };
    let transitions: Vec<_> = project
        .transitions
        .iter()
        .filter(|transition| {
            let bound = match transition.kind {
                TransitionKind::CrossDissolve { from_clip_id, .. } => from_clip_id,
                TransitionKind::FadeIn { clip_id } | TransitionKind::FadeOut { clip_id } => clip_id,
            };
            project
                .clips
                .iter()
                .any(|clip| clip.id == bound && clip.track_id == track.id)
        })
        .collect();
    // Keep transition targets separate from the clip edge/body hit regions.
    let clip_height = if transitions.is_empty() {
        height
    } else {
        height - 14.0
    };
    let mut result = project
        .clips
        .iter()
        .filter(|clip| clip.track_id == track.id)
        .fold(
            lane(height, palette).key(format!("cut-track-{}", track.id)),
            |lane, clip| {
                lane.child(clip_block(
                    clip,
                    track,
                    clip_height,
                    axis,
                    state,
                    palette,
                    tint,
                    accent,
                ))
            },
        );
    if let Some(proposal) = state
        .clip_drag
        .as_ref()
        .and_then(|trim| trim.proposal.as_ref())
        .filter(|clip| clip.track_id == track.id)
    {
        result = result.child(
            block(
                axis.x(proposal.start_ms),
                axis.length(proposal.duration_ms),
                clip_height,
                accent.alpha(0.22),
                accent,
            )
            .key(
                if state
                    .clip_drag
                    .as_ref()
                    .is_some_and(|drag| drag.kind == DragKind::Move)
                {
                    "move-preview"
                } else {
                    "trim-preview"
                },
            )
            .label(format!(
                "Local clip drag preview, {:.3} seconds",
                proposal.duration_ms as f64 / 1_000.0
            )),
        );
    }
    for transition in transitions {
        result = result.child(transition_marker(transition, axis, height, state, palette));
    }
    if state.import_allowed() && !state.importer.open {
        let id = track.id;
        result = result
            .on_drop_hover(move |s: &mut State, over, tx| {
                s.importer.hover_track = if over { Some(id) } else { None };
                s.importer.hover_count = if over {
                    tx.drag_paths().map(|p| p.len())
                } else {
                    None
                };
            })
            .on_drop_files(move |s: &mut State, paths, _| s.stage_drop(id, paths));
    } else if !state.importer.open {
        result = result
            .on_drop_files(|_: &mut State, _, _| {})
            .accepts_files(|_| false)
            .on_drop_rejected(|s: &mut State, _, _| {
                s.notice = Some("Finish the current operation before adding media.".into());
            });
    }
    if state.importer.hover_track == Some(track.id) {
        result = result.child(
            el().absolute(1.0, 1.0)
                .size(axis.width - 2.0, height - 2.0)
                .border(2.0, accent)
                .fill(accent.alpha(0.12))
                .child(
                    text(format!(
                        "Stage {} → {} · Append after review",
                        state.importer.hover_count.map_or_else(
                            || "files".into(),
                            |n| format!("{n} file{}", if n == 1 { "" } else { "s" })
                        ),
                        crate::importer::track_name(state, track.id)
                    ))
                    .absolute(12.0, 4.0)
                    .font(TRACK_LABEL)
                    .color(palette.text),
                ),
        );
    }
    result
}

fn transition_marker(
    transition: &Transition,
    axis: &Axis,
    height: f32,
    state: &State,
    palette: &Theme,
) -> El {
    let id = transition.id;
    let (name, tint) = match transition.kind {
        TransitionKind::CrossDissolve { .. } => ("Dissolve", crate::appearance::title(palette)),
        TransitionKind::FadeIn { .. } => ("Fade in", crate::appearance::warning(palette)),
        TransitionKind::FadeOut { .. } => ("Fade out", crate::appearance::audio(palette)),
    };
    let width = axis.length(transition.duration_ms).max(1.0);
    let selected =
        state.transitions.is_selected(id) && state.panel == crate::EditorPanel::Transitions;
    let mut marker = el()
        .key(format!("cut-transition-{id}"))
        .absolute(axis.x(transition.start_ms), height - 14.0)
        .size(width, 11.0)
        .radius(2.0)
        .fill(tint.alpha(if selected { 0.95 } else { 0.65 }))
        .border(1.0, if selected { palette.text } else { tint })
        .role("button")
        .label(format!(
            "{name} transition {id}, {} milliseconds",
            transition.duration_ms
        ))
        .checked(selected)
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .hover_fill(tint)
        .help(format!(
            "{name} • {:.3}s. Select to edit.",
            transition.duration_ms as f64 / 1000.0
        ))
        .focus_ring(1.0, 0.0, palette.text)
        .on_press(move |state: &mut State| {
            if !state.busy {
                state.selected = None;
                state.select_transition(id);
                state.show_panel(crate::EditorPanel::Transitions);
            }
        });
    if width >= 45.0 {
        marker = marker.child(
            text(name)
                .font(CLIP_LABEL)
                .color(palette.text)
                .a11y_hidden()
                .truncate(),
        );
    }
    marker
}

fn lane(height: f32, palette: &Theme) -> El {
    el().w_full()
        .h(height)
        .shrink_by(0.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], palette.separator)
}

fn clip_block(
    clip: &Clip,
    track: &Track,
    height: f32,
    axis: &Axis,
    state: &State,
    palette: &Theme,
    tint: Color,
    accent: Color,
) -> El {
    let id = clip.id;
    let selected = state.selected == Some(id);
    let name = clip
        .path
        .file_name()
        .unwrap_or(clip.path.as_os_str())
        .to_string_lossy();
    let width = axis.length(clip.duration_ms);
    let fill = palette.card.mix(tint, if selected { 0.65 } else { 0.43 });
    let border = if selected {
        accent
    } else {
        palette.card.mix(tint, 0.45)
    };
    let gesture_axis = *axis;
    let mut card = block(axis.x(clip.start_ms), width, height, fill, border)
        .key(format!("cut-clip-{id}"))
        .label(format!("Clip {id}, {name}"))
        .checked(selected)
        .help("Drag to move · ←/→ step a frame · S split · Delete remove")
        .on_key(move |state: &mut State, key, tx| state.clip_shortcut(id, key, tx))
        .focusable(true)
        .press_on_return()
        .cursor(
            if state
                .clip_drag
                .as_ref()
                .is_some_and(|drag| drag.clip_id == id && drag.kind == DragKind::Move)
            {
                Cursor::Grabbing
            } else {
                Cursor::Grab
            },
        )
        .on_drag(move |state: &mut State, drag, _| {
            state.clip_drag_event(id, DragKind::Move, gesture_axis, drag)
        })
        .hover_fill(fill.mix(palette.text, 0.07))
        .hover_motion(Spring::new(0.18, 0.0), Spring::new(0.18, 0.0))
        .press_fill(fill.mix(palette.text, 0.13))
        .focus_ring(1.0, -1.0, accent)
        .on_press(move |state: &mut State| state.select_from_timeline(id));

    let thumb = if track.kind == TrackKind::Video && width >= 155.0 && height >= 45.0 {
        state.thumbnails.get(&crate::thumbnails::Key::clip(clip))
    } else {
        None
    };
    let thumb_w = if thumb.is_some() {
        ((height - 10.0) * 1.6).min(112.0).min(width * 0.4)
    } else {
        0.0
    };
    let offset = if let Some(pixels) = thumb {
        card = card.child(
            el().key(format!("clip-{id}-thumbnail"))
                .absolute(12.0, 3.0)
                .size(thumb_w, height - 10.0)
                .pixels_fit(pixels, rune::SurfaceFit::Fit)
                .radius(3.0)
                .a11y_hidden(),
        );
        thumb_w + 5.0
    } else {
        0.0
    };
    let show_duration = width - offset >= 180.0;
    if width >= 36.0 {
        let gutter = (width / 4.0).clamp(4.0, 12.0) + 3.0;
        card = card.child(
            text(name)
                .absolute(gutter + offset, 5.0)
                .w(
                    (width - gutter * 2.0 - offset - if show_duration { 66.0 } else { 0.0 })
                        .max(1.0),
                )
                .truncate()
                .font(CLIP_LABEL)
                .color(palette.text)
                .a11y_hidden(),
        );
    } else if (13.0..16.0).contains(&width) {
        card = card.child(
            text(id.to_string())
                .w(width - 8.0)
                .truncate()
                .font(CLIP_LABEL)
                .color(palette.text)
                .a11y_hidden(),
        );
    }
    if show_duration {
        card = card.child(
            text(format!("{:.3}s", clip.duration_ms as f64 / 1000.0))
                .absolute(width - 78.0, 5.0)
                .w(62.0)
                .font(TIME_LABEL)
                .color(palette.text_secondary)
                .a11y_hidden(),
        );
    }
    if width >= 40.0
        && let Some(peaks) = state.waveforms.peaks(id)
    {
        let left = 13.0 + offset;
        let available = width - left - 13.0;
        let count = ((available / 3.0) as usize).clamp(1, peaks.len().max(1));
        let center = (height - 8.0 + 20.0) * 0.5;
        let amplitude = (height - 30.0).max(2.0) * 0.45;
        for i in 0..count {
            let from = i * peaks.len() / count;
            let to = (i + 1) * peaks.len() / count;
            let peak = peaks[from..to].iter().copied().fold(0.0_f32, f32::max);
            let bar = (peak * amplitude * 2.0).max(1.0);
            card = card.child(
                el().absolute(
                    left + available * i as f32 / count as f32,
                    center - bar / 2.0,
                )
                .size((available / count as f32 - 1.0).max(1.0), bar)
                .fill(
                    crate::appearance::waveform(palette).alpha(if clip.muted || track.muted {
                        0.3
                    } else {
                        0.8
                    }),
                )
                .a11y_hidden(),
            );
        }
    }
    if track.kind == TrackKind::Audio && width >= 40.0 {
        let gain = state
            .gain_drag
            .as_ref()
            .filter(|g| g.id == id)
            .map_or(clip.gain_percent, |g| g.value);
        let y = 24.0 + (200 - gain) as f32 / 200.0 * (height - 38.0).max(4.0);
        let color = if clip.muted || track.muted {
            palette.text_secondary
        } else {
            palette.text
        };
        card = card.child(
            el().key(format!("clip-{id}-gain"))
                .absolute(13.0, y - 4.0)
                .size(width - 26.0, 9.0)
                .cursor(Cursor::ResizeNs)
                .role("slider")
                .label(format!("Clip {id} gain"))
                .range_value(gain as f64, 0.0, 200.0)
                .range_step(1.0)
                .on_step(move |state: &mut State, step, _| {
                    if let Some(clip) = state
                        .snapshot
                        .as_ref()
                        .and_then(|s| s.project.clips.iter().find(|c| c.id == id))
                    {
                        let gain_percent =
                            (i32::from(clip.gain_percent) + step).clamp(0, 200) as u16;
                        state.submit(TimelineEdit::SetClipAudio {
                            clip_id: id,
                            gain_percent: Some(gain_percent),
                            muted: None,
                        });
                    }
                })
                .on_set_value(move |state: &mut State, value, _| {
                    state.submit(TimelineEdit::SetClipAudio {
                        clip_id: id,
                        gain_percent: Some(value.round().clamp(0.0, 200.0) as u16),
                        muted: None,
                    })
                })
                .help("Drag vertically to adjust clip gain; release to save.")
                .on_drag(move |state: &mut State, drag, _| state.gain_drag_event(id, drag))
                .child(
                    el().absolute(0.0, 4.0)
                        .size(width - 26.0, 2.0)
                        .fill(color)
                        .a11y_hidden(),
                ),
        );
    }
    if width >= 16.0 {
        let handle_width = (width / 4.0).clamp(4.0, 12.0);
        for (edge, x, label) in [
            (ClipEdge::Start, 0.0, "Trim start"),
            (ClipEdge::End, width - handle_width, "Trim end"),
        ] {
            let axis = *axis;
            card = card.child(
                el().key(format!("clip-{id}-edge-{edge:?}"))
                    .absolute(x, 0.0)
                    .size(handle_width, height - 8.0)
                    .fill(if selected {
                        accent.alpha(0.65)
                    } else {
                        tint.alpha(0.45)
                    })
                    .hover_fill(accent)
                    .child(
                        el().absolute((handle_width - 2.0) / 2.0, (height - 8.0) * 0.30)
                            .size(2.0, (height - 8.0) * 0.40)
                            .radius(1.0)
                            .fill(palette.text.alpha(if selected { 0.95 } else { 0.65 }))
                            .a11y_hidden(),
                    )
                    .cursor(Cursor::ResizeEw)
                    .label(format!("{label} of clip {id} (no ripple)"))
                    .help("Trim edge · no ripple")
                    .on_drag(move |state: &mut State, drag: &mut Drag, _| {
                        state.clip_drag_event(id, DragKind::Trim(edge), axis, drag)
                    }),
            );
        }
    }
    card
}

fn block(x: f32, width: f32, lane_height: f32, fill: Color, border: Color) -> El {
    let border_width = if width >= 2.0 { 1.0 } else { 0.0 };
    col()
        .absolute(x, 4.0)
        .size(width, lane_height - 8.0)
        .px(if width >= 13.0 { 4.0 } else { 0.0 })
        .py(5.0)
        .radius(4.0)
        .clip_rounded(4.0)
        .fill(if width >= 2.0 { fill } else { border })
        .border(border_width, border)
}

fn title_lane(project: &Project, axis: &Axis, state: &State, palette: &Theme, width: f32) -> El {
    let lane_height = title_height(width);
    let tint = crate::appearance::title(palette);
    let fill = palette.card.mix(tint, 0.19);
    let border = palette.card.mix(tint, 0.45);
    project.titles.iter().fold(
        lane(lane_height, palette)
            .key("cut-title-lane")
            .on_drop_files(|_: &mut State, _, _| {})
            .accepts_files(|_| false)
            .on_drop_rejected(|s: &mut State, _, _| {
                s.notice =
                    Some("Drop media on a video or audio track, not the Titles lane.".into());
            }),
        |lane, title| {
            let id = title.id;
            let selected =
                state.titles.is_selected(id) && state.panel == crate::EditorPanel::Titles;
            let spec = &title.spec;
            let width = axis.length(spec.duration_ms);
            let mut card = block(
                axis.x(spec.start_ms),
                width,
                lane_height,
                fill,
                if selected { palette.text } else { border },
            )
            .key(format!("cut-title-{}", title.id))
            .role("button")
            .label(format!("Title {}, {}", title.id, spec.text))
            .checked(selected)
            .focusable(true)
            .press_on_return()
            .cursor(Cursor::Pointer)
            .hover_fill(fill.mix(palette.text, 0.10))
            .focus_ring(1.0, -1.0, palette.text)
            .on_press(move |state: &mut State| {
                if !state.busy {
                    state.selected = None;
                    state.select_title(id);
                    state.show_panel(crate::EditorPanel::Titles);
                }
            });
            if width >= 30.0 {
                card = card.child(
                    text(spec.text.lines().next().unwrap_or_default())
                        .w(width - 10.0)
                        .truncate()
                        .font(CLIP_LABEL)
                        .color(palette.text)
                        .a11y_hidden(),
                );
            }
            lane.child(card)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::{Axis, nearest_frame};

    #[test]
    fn rune_edge_drag_previews_cancels_and_submits_only_on_release() {
        use crate::State;
        use ave::model::Editor;
        use ave::rpc::{Client, TimelineSnapshot};
        use rune::{Cx, El, Env, Runtime};
        let root = std::env::temp_dir().join(format!(
            "ave-edge-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("project.json");
        std::fs::write(&path, format!(r#"{{"version":2,"next_clip_id":2,"clips":[{{"id":1,"path":"{}","start_ms":0,"duration_ms":1000,"source_in_ms":100,"source_out_ms":1100,"media_duration_ms":1500}}]}}"#, root.join("media.mov").display())).unwrap();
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
            super::view(state, &rune::tok::theme(true), 900.0)
        }
        let mut rt = Runtime::new(state, view, (900.0, 300.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("clip-1-edge-Start").expect("start handle");
        rt.pointer_down(x, y);
        rt.pointer_move(x + 80.0, y);
        rt.frame(0.016);
        assert!(!rt.state.busy);
        assert!(
            rt.state
                .clip_drag
                .as_ref()
                .unwrap()
                .proposal
                .as_ref()
                .unwrap()
                .start_ms
                > 0
        );
        assert!(rt.find("trim-preview").is_some());
        rt.cancel_pointer();
        rt.frame(0.016);
        assert!(rt.state.clip_drag.is_none());
        assert!(!rt.state.busy);
        let (x, y) = rt.find("clip-1-edge-End").expect("end handle");
        rt.pointer_down(x, y);
        rt.pointer_move(x + 80.0, y);
        rt.frame(0.016);
        assert!(
            rt.state
                .clip_drag
                .as_ref()
                .unwrap()
                .proposal
                .as_ref()
                .unwrap()
                .duration_ms
                > 1000
        );
        assert!(rt.find("trim-preview").is_some());
        rt.state.snapshot.as_mut().unwrap().revision = "test-2".into();
        rt.pointer_up(x + 80.0, y);
        rt.frame(0.016);
        assert!(rt.state.clip_drag.is_none());
        assert!(!rt.state.busy);
        let (x, y) = rt.find("clip-1-edge-End").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_move(x + 80.0, y);
        rt.frame(0.016);
        assert!(!rt.state.busy);
        rt.pointer_up(x + 80.0, y);
        rt.frame(0.016);
        assert!(
            rt.state.busy,
            "release did not submit: {}",
            rt.state.notice.as_deref().unwrap_or("no notice")
        );
        assert!(rt.state.clip_drag.is_none());
        drop(rt);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rune_audio_gain_drag_previews_cancels_and_submits_only_on_release() {
        use crate::State;
        use ave::model::Editor;
        use ave::rpc::{Client, TimelineSnapshot};
        use rune::{Cx, El, Env, Runtime};
        let root = std::env::temp_dir().join(format!(
            "ave-gain-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("project.json");
        std::fs::write(&path, format!(r#"{{"version":2,"next_clip_id":2,"clips":[{{"id":1,"path":"{}","start_ms":0,"duration_ms":1000,"source_in_ms":100,"source_out_ms":1100,"media_duration_ms":1500}}]}}"#, root.join("media.mov").display())).unwrap();
        let mut editor = Editor::default();
        let mut project = editor.open(&path).unwrap();
        project.tracks[0].kind = ave::model::TrackKind::Audio;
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
            super::view(state, &rune::tok::theme(true), 900.0)
        }
        let mut rt = Runtime::new(state, view, (900.0, 300.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("clip-1-gain").expect("gain handle");
        rt.pointer_down(x, y);
        rt.pointer_move(x, y - 10.0);
        rt.frame(0.016);
        assert_eq!(rt.state.gain_drag.as_ref().unwrap().value, 150);
        assert_eq!(
            rt.state.snapshot.as_ref().unwrap().project.clips[0].gain_percent,
            100
        );
        rt.cancel_pointer();
        rt.frame(0.016);
        assert!(rt.state.gain_drag.is_none());
        assert!(!rt.state.busy);
        let (x, y) = rt.find("clip-1-gain").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_move(x, y + 10.0);
        rt.frame(0.016);
        assert_eq!(rt.state.gain_drag.as_ref().unwrap().value, 50);
        rt.pointer_up(x, y + 10.0);
        rt.frame(0.016);
        assert!(rt.state.gain_drag.is_none());
        assert!(rt.state.busy);
        drop(rt);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn body_drag_clicks_select_and_moves_preview_without_overlapping() {
        use crate::State;
        use ave::model::Editor;
        use ave::rpc::{Client, TimelineSnapshot};
        use rune::{Cx, El, Env, Runtime};
        let root = std::env::temp_dir().join(format!(
            "ave-move-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("project.json");
        std::fs::write(&path, format!(r#"{{"version":1,"clips":[{{"id":1,"path":"{}","start_ms":0,"duration_ms":400}},{{"id":2,"path":"{}","start_ms":400,"duration_ms":400}}]}}"#, root.join("first.mov").display(), root.join("second.mov").display())).unwrap();
        let mut editor = Editor::default();
        let project = editor.open(&path).unwrap();
        let mut state = State::new();
        state.client = Client::new(root.join("unused.sock"));
        state.snapshot = Some(TimelineSnapshot {
            project,
            path: Some(path),
            document_id: Some("doc".into()),
            revision: "test-1".into(),
            can_undo: false,
            can_redo: false,
        });
        fn view(state: &State, _: &mut Cx<State>) -> El {
            super::view(state, &rune::tok::theme(true), 900.0)
        }
        let mut rt = Runtime::new(state, view, (900.0, 300.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("cut-clip-2").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        assert_eq!(rt.state.selected, Some(2));
        assert!(rt.state.clip_drag.is_none());
        assert!(!rt.state.busy);
        rt.pointer_down(x, y);
        rt.pointer_move(x - 80.0, y);
        rt.frame(0.016);
        assert!(rt.state.clip_drag.as_ref().unwrap().proposal.is_none());
        assert!(
            rt.state
                .clip_drag
                .as_ref()
                .and_then(|drag| drag.feedback())
                .unwrap()
                .contains("overlaps")
        );
        rt.pointer_up(x - 80.0, y);
        rt.frame(0.016);
        assert!(!rt.state.busy);
        rt.pointer_down(x, y);
        rt.pointer_move(x + 80.0, y);
        rt.frame(0.016);
        let proposal = rt
            .state
            .clip_drag
            .as_ref()
            .unwrap()
            .proposal
            .as_ref()
            .unwrap();
        assert!(proposal.start_ms > 400);
        assert_eq!(proposal.duration_ms, 400);
        assert!(rt.find("move-preview").is_some());
        rt.cancel_pointer();
        rt.frame(0.016);
        assert!(!rt.state.busy);
        rt.pointer_down(x, y);
        rt.pointer_move(x + 80.0, y);
        rt.frame(0.016);
        rt.pointer_up(x + 80.0, y);
        rt.frame(0.016);
        assert!(rt.state.busy);
        assert_eq!(rt.state.pending_activity.as_deref(), Some("Moved clip 2"));
        drop(rt);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn timeline_shortcuts_are_focus_scoped_and_do_not_steal_text_editing() {
        use crate::State;
        use ave::model::Editor;
        use ave::rpc::{Client, TimelineSnapshot};
        use rune::{Cx, El, Env, Key, KeyEvent, Mods, Runtime, col, text_input};
        let root = std::env::temp_dir().join(format!(
            "ave-key-ui-{}-{}",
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
        let state = || {
            let mut state = State::new();
            state.client = Client::new(root.join("unused.sock"));
            state.snapshot = Some(TimelineSnapshot {
                project: project.clone(),
                path: Some(path.clone()),
                document_id: Some("test-document".into()),
                revision: "test-1".into(),
                can_undo: true,
                can_redo: true,
            });
            state.source_in = rune::TextEdit::new("123");
            state
        };
        fn view(state: &State, _: &mut Cx<State>) -> El {
            col()
                .w_full()
                .h_full()
                .on_key(State::undo_redo_shortcut)
                .child(
                    text_input(&state.source_in, rune::tok::type_::BODY)
                        .key("test-input")
                        .label("Test text input")
                        .h(36.0)
                        .w_full()
                        .on_edit(|state: &mut State| &mut state.source_in),
                )
                .child(super::view(state, &rune::tok::theme(true), 900.0))
        }
        let mut rt = Runtime::new(state(), view, (900.0, 330.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("test-input").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        rt.key(KeyEvent {
            key: Key::Right,
            mods: Mods::default(),
        });
        assert_eq!(
            rt.state.playhead_ms(),
            0,
            "text editing keeps its arrow keys"
        );
        rt.key(KeyEvent {
            key: Key::Backspace,
            mods: Mods::default(),
        });
        rt.key(KeyEvent {
            key: Key::Text(" ".into()),
            mods: Mods::default(),
        });
        rt.key(KeyEvent {
            key: Key::Command('z'),
            mods: Mods {
                cmd: true,
                ..Default::default()
            },
        });
        rt.frame(0.016);
        assert!(!rt.state.busy);
        assert!(rt.state.pending_activity.is_none());
        let (x, y) = rt.find("cut-clip-1").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        for (key, time) in [(Key::Right, 34), (Key::Right, 67), (Key::Left, 34)] {
            rt.key(KeyEvent {
                key,
                mods: Mods::default(),
            });
            rt.frame(0.016);
            assert_eq!(rt.state.playhead_ms(), time);
        }
        rt.key(KeyEvent {
            key: Key::Backspace,
            mods: Mods::default(),
        });
        rt.frame(0.016);
        assert_eq!(rt.state.pending_activity.as_deref(), Some("Removed clip 1"));
        assert!(rt.state.busy);
        drop(rt);
        let mut rt = Runtime::new(state(), view, (900.0, 330.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("cut-clip-1").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        rt.key(KeyEvent {
            key: Key::Command('z'),
            mods: Mods {
                cmd: true,
                shift: true,
                ..Default::default()
            },
        });
        rt.frame(0.016);
        assert_eq!(
            rt.state.pending_activity.as_deref(),
            Some("Redid the previous edit")
        );
        drop(rt);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn title_and_transition_markers_open_their_inspectors_without_editing() {
        use crate::{EditorPanel, State};
        use ave::model::Editor;
        use ave::rpc::TimelineSnapshot;
        use ave::title::TitleSpec;
        use ave::transition::TransitionKind;
        use rune::{Cx, El, Env, Runtime};
        let root = std::env::temp_dir().join(format!(
            "ave-marker-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("project.json");
        std::fs::write(&path,format!(r#"{{"version":1,"clips":[{{"id":1,"path":"{}","start_ms":0,"duration_ms":1000}}]}}"#,root.join("media.mov").display())).unwrap();
        let mut editor = Editor::default();
        editor.open(&path).unwrap();
        editor
            .add_title(TitleSpec {
                text: "Test title".into(),
                duration_ms: 500,
                ..Default::default()
            })
            .unwrap();
        let project = editor
            .add_transition(TransitionKind::FadeOut { clip_id: 1 }, 200)
            .unwrap();
        let mut state = State::new();
        state.snapshot = Some(TimelineSnapshot {
            project,
            path: Some(path),
            document_id: Some("doc".into()),
            revision: "test-1".into(),
            can_undo: false,
            can_redo: false,
        });
        fn view(state: &State, _: &mut Cx<State>) -> El {
            super::view(state, &rune::tok::theme(true), 900.0)
        }
        let mut rt = Runtime::new(state, view, (900.0, 300.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("cut-transition-1").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        assert!(rt.state.panel == EditorPanel::Transitions);
        assert!(rt.state.transitions.is_selected(1));
        assert!(!rt.state.busy);
        let (x, y) = rt.find("cut-title-1").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        assert!(rt.state.panel == EditorPanel::Titles);
        assert!(rt.state.titles.is_selected(1));
        let (x, y) = rt.find("clip-1-edge-End").unwrap();
        rt.pointer_down(x, y);
        rt.frame(0.016);
        assert!(rt.state.clip_drag.is_some());
        rt.cancel_pointer();
        rt.frame(0.016);
        assert!(!rt.state.busy);
        drop(rt);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fit_and_zoom_make_short_clip_edges_reachable_without_backend_edits() {
        use crate::State;
        use ave::model::Editor;
        use ave::rpc::TimelineSnapshot;
        use rune::{Cx, El, Env, Runtime, col};
        let root = std::env::temp_dir().join(format!(
            "ave-zoom-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("project.json");
        std::fs::write(&path, format!(r#"{{"version":1,"clips":[{{"id":1,"path":"{}","start_ms":0,"duration_ms":10000}},{{"id":2,"path":"{}","start_ms":10000,"duration_ms":50}}]}}"#, root.join("media.mov").display(), root.join("short.mov").display())).unwrap();
        let mut editor = Editor::default();
        let project = editor.open(&path).unwrap();
        let fit = Axis::new(&project, 620.0, 0);
        assert_eq!(fit.width, 508.0);
        assert!(fit.length(50) < 16.0);
        let zoomed = Axis::new(&project, 620.0, 3);
        assert!(zoomed.length(50) >= 16.0);
        assert!(Axis::new(&project, 4000.0, super::MAX_ZOOM).width <= super::MAX_SEQUENCE_WIDTH);
        let mut state = State::new();
        state.snapshot = Some(TimelineSnapshot {
            project,
            path: Some(path),
            document_id: Some("doc".into()),
            revision: "test-1".into(),
            can_undo: false,
            can_redo: false,
        });
        state.select_from_timeline(2);
        fn view(state: &State, _: &mut Cx<State>) -> El {
            let palette = rune::tok::theme(true);
            col()
                .w_full()
                .h_full()
                .child(crate::tracks::toolbar(state, &palette, 620.0))
                .child(super::view(state, &palette, 620.0))
        }
        let mut rt = Runtime::new(state, view, (620.0, 300.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("clip-2-edge-Start").is_none());
        for _ in 0..3 {
            let (x, y) = rt.find("zoom-in").unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.016);
        }
        assert_eq!(rt.state.timeline_zoom, 3);
        let (edge_x, edge_y) = rt
            .find("clip-2-edge-Start")
            .expect("zoomed short clip edge");
        assert!(
            (112.0..620.0).contains(&edge_x),
            "selected clip edge must be horizontally visible: {edge_x}"
        );
        rt.pointer_down(edge_x, edge_y);
        rt.frame(0.016);
        assert!(rt.state.clip_drag.is_some());
        rt.cancel_pointer();
        rt.frame(0.016);
        let (x, y) = rt.find("zoom-fit").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        assert_eq!(rt.state.timeline_zoom, 0);
        assert!(rt.find("clip-2-edge-Start").is_none());
        assert_eq!(rt.state.snapshot.as_ref().unwrap().revision, "test-1");
        assert!(!rt.state.busy);
        drop(rt);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_frame_seek_lands_at_or_after_its_timestamp_and_steps_back() {
        for fps in [24, 25, 30, 50, 60] {
            let axis = Axis {
                width: 720.0,
                extent_ms: 1_000,
                duration_ms: 1_000,
                fps,
            };
            for frame in 0..u128::from(fps) {
                let seek_ms = axis.frame_time(frame);
                assert!(
                    u128::from(seek_ms) * u128::from(fps) >= frame * 1_000,
                    "seek {seek_ms} ms is before frame {frame} at {fps} fps"
                );
                assert_eq!(nearest_frame(seek_ms, fps), frame, "frame at {fps} fps");
                assert_eq!(axis.step(seek_ms, 1), axis.frame_time(frame + 1));
                assert_eq!(
                    axis.step(seek_ms, -1),
                    axis.frame_time(frame.saturating_sub(1))
                );
            }
        }
    }

    #[test]
    fn a_partial_last_frame_remains_seekable_before_the_end() {
        let axis = Axis {
            width: 720.0,
            extent_ms: 1_000,
            duration_ms: 166,
            fps: 30,
        };
        assert_eq!(axis.snap_to_frame(165), 134);
        assert_eq!(axis.step(166, -1), 134);
        assert_eq!(axis.step(134, 1), 166);
    }

    #[test]
    fn stepping_left_leaves_an_end_that_rounds_up_to_the_same_millisecond() {
        let axis = Axis {
            width: 720.0,
            extent_ms: 1_000,
            duration_ms: 34,
            fps: 60,
        };
        assert_eq!(axis.snap_to_frame(33), 17);
        assert_eq!(axis.step(34, -1), 17);
        assert_eq!(axis.step(17, 1), 34);
    }
}
