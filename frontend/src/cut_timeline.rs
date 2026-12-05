//! The Cut workspace's time ruler, playhead, and media lanes.

use ave::model::{Clip, Project, Track, TrackKind};
use rune::tok::{self, TextStyle, Theme};
use rune::{Color, Cursor, Drag, El, Phase, ScrollSpec, Spring, col, el, row, text};

use crate::State;

const RAIL_WIDTH: f32 = 112.0;
const RULER_HEIGHT: f32 = 32.0;
const TITLE_HEIGHT: f32 = 38.0;
const MIN_SEQUENCE_WIDTH: f32 = 720.0;
const AXIS_INSET: f32 = 8.0;
const TRACK_LABEL: TextStyle = TextStyle::new(11.0, 600.0);
const CLIP_LABEL: TextStyle = TextStyle::new(10.0, 550.0);
const TIME_LABEL: TextStyle = TextStyle::new(10.0, 500.0).mono();

#[derive(Clone, Copy)]
struct Axis {
    width: f32,
    extent_ms: u64,
    duration_ms: u64,
    fps: u32,
}

impl Axis {
    fn new(project: &Project, width: f32) -> Self {
        let duration_ms = duration_ms(project);
        Self {
            width: (width - RAIL_WIDTH).max(MIN_SEQUENCE_WIDTH),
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

fn nearest_frame(ms: u64, fps: u32) -> u128 {
    (u128::from(ms) * u128::from(fps) + 500) / 1_000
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

pub(super) fn view(state: &State, palette: &Theme, width: f32) -> El {
    let Some(snapshot) = &state.snapshot else {
        return el().key("cut-timeline").w_full().grow(1.0).fill(palette.bg);
    };
    let project = &snapshot.project;
    let axis = Axis::new(project, width);
    let accent = tok::accent(3, true);
    let mut height = RULER_HEIGHT;
    let mut rail = col()
        .key("cut-track-rail")
        .w(RAIL_WIDTH)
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
        height += TITLE_HEIGHT;
        rail = rail.child(rail_label("Titles", TITLE_HEIGHT, palette.text, palette));
        lanes = lanes.child(title_lane(project, &axis, palette));
    }
    for track in project.tracks.iter().rev() {
        let (name, lane_height) = match track.kind {
            TrackKind::Video => ("Video", 58.0),
            TrackKind::Audio => ("Audio", 46.0),
        };
        height += lane_height;
        rail = rail.child(
            rail_label(
                format!("{name} {}", track.id),
                lane_height,
                palette.text,
                palette,
            )
            .key(format!("cut-rail-track-{}", track.id)),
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
    let mut sequence = el().key("cut-sequence").size(axis.width, height);
    for ms in axis.ticks(axis.major_interval()) {
        sequence = sequence.child(
            el().absolute(axis.x(ms), RULER_HEIGHT)
                .size(1.0, height - RULER_HEIGHT)
                .fill(palette.separator),
        );
    }
    sequence = sequence.child(lanes.absolute(0.0, 0.0));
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
        TrackKind::Video => tok::accent(0, true),
        TrackKind::Audio => tok::accent(4, true),
    };
    project
        .clips
        .iter()
        .filter(|clip| clip.track_id == track.id)
        .fold(
            lane(height, palette).key(format!("cut-track-{}", track.id)),
            |lane, clip| lane.child(clip_block(clip, height, axis, state, palette, tint, accent)),
        )
}

fn lane(height: f32, palette: &Theme) -> El {
    el().w_full()
        .h(height)
        .shrink_by(0.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], palette.separator)
}

fn clip_block(
    clip: &Clip,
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
    let fill = palette.card.mix(tint, if selected { 0.23 } else { 0.15 });
    let border = if selected {
        accent
    } else {
        palette.card.mix(tint, 0.45)
    };
    let card = block(axis.x(clip.start_ms), width, height, fill, border)
        .key(format!("cut-clip-{id}"))
        .label(format!("Clip {id}, {name}"))
        .checked(selected)
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .hover_fill(fill.mix(palette.text, 0.07))
        .hover_motion(Spring::new(0.18, 0.0), Spring::new(0.18, 0.0))
        .press_fill(fill.mix(palette.text, 0.13))
        .focus_ring(1.0, -1.0, accent)
        .on_press(move |state: &mut State| state.select_from_timeline(id));

    if width >= 30.0 {
        card.child(
            text(name)
                .w(width - 10.0)
                .truncate()
                .font(CLIP_LABEL)
                .color(palette.text)
                .a11y_hidden(),
        )
    } else if width >= 13.0 {
        card.child(
            text(id.to_string())
                .w(width - 8.0)
                .truncate()
                .font(CLIP_LABEL)
                .color(palette.text)
                .a11y_hidden(),
        )
    } else {
        card
    }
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

fn title_lane(project: &Project, axis: &Axis, palette: &Theme) -> El {
    let tint = tok::accent(1, true);
    let fill = palette.card.mix(tint, 0.19);
    let border = palette.card.mix(tint, 0.45);
    project.titles.iter().fold(
        lane(TITLE_HEIGHT, palette).key("cut-title-lane"),
        |lane, title| {
            let spec = &title.spec;
            let width = axis.length(spec.duration_ms);
            let mut card = block(axis.x(spec.start_ms), width, TITLE_HEIGHT, fill, border)
                .key(format!("cut-title-{}", title.id))
                .label(format!("Title {}, {}", title.id, spec.text));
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
