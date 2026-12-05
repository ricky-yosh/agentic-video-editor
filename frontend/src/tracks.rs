//! Track controls and the selected clip inspector.

use ave::model::{Clip, Project, Track, TrackKind, TrackLayout};
use ave::rpc::TimelineEdit;
use rune::tok::{Theme, type_};
use rune::{Align, El, ScrollSpec, TextEdit, col, row, text, text_input};

use crate::{State, button, button_content, message};

pub(super) fn toolbar(state: &State, palette: &Theme) -> El {
    let disabled = state.busy || state.refresh_required;
    row()
        .key("tracks-toolbar")
        .w_full()
        .h(40.0)
        .px(12.0)
        .fill(palette.card)
        .items_center()
        .justify_between()
        .gap(8.0)
        .child(
            text("Timeline")
                .role("heading")
                .font(type_::SECTION)
                .color(palette.text),
        )
        .child(
            row()
                .gap(8.0)
                .child(
                    button("add-video-track", "+ Video track", disabled, palette)
                        .h(28.0)
                        .px(8.0)
                        .label("Add video track")
                        .on_press(|state: &mut State| {
                            state.submit(TimelineEdit::AddTrack {
                                kind: TrackKind::Video,
                            })
                        }),
                )
                .child(
                    button("add-audio-track", "+ Audio track", disabled, palette)
                        .h(28.0)
                        .px(8.0)
                        .label("Add audio track")
                        .on_press(|state: &mut State| {
                            state.submit(TimelineEdit::AddTrack {
                                kind: TrackKind::Audio,
                            })
                        }),
                ),
        )
}

pub(super) fn track_order(project: &Project, state: &State, palette: &Theme) -> El {
    let mut tracks = col()
        .key("track-order")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    for (index, track) in project.tracks.iter().enumerate().rev() {
        tracks = tracks.child(track_header(
            track,
            index,
            project.tracks.len(),
            state,
            palette,
        ));
    }
    tracks
}

pub(super) fn clip_list(project: &Project, state: &State, palette: &Theme) -> El {
    let mut list = col()
        .key("clip-list")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(5.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    if project.clips.is_empty() {
        return list.child(message(
            "clip-list-empty",
            "No clips on the timeline.",
            palette,
        ));
    }
    for clip in &project.clips {
        let id = clip.id;
        let name = clip
            .path
            .file_name()
            .unwrap_or(clip.path.as_os_str())
            .to_string_lossy();
        list = list.child(
            button_content(format!("edit-clip-{id}"), state.busy, palette)
                .w_full()
                .h(46.0)
                .checked(state.selected == Some(id))
                .label(format!("Edit clip {id}, {name}"))
                .child(
                    col()
                        .w_full()
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text(name.as_ref())
                                .w_full()
                                .truncate()
                                .font(type_::LABEL)
                                .color(palette.text),
                        )
                        .child(
                            text(format!(
                                "Track {} · {}",
                                clip.track_id,
                                seconds(clip.start_ms)
                            ))
                            .font(type_::MONO_CAPTION.mono())
                            .color(palette.text_secondary),
                        ),
                )
                .on_press(move |state: &mut State| state.select_from_timeline(id)),
        );
    }
    list
}

fn track_header(track: &Track, index: usize, count: usize, state: &State, palette: &Theme) -> El {
    let track_id = track.id;
    let kind = match track.kind {
        TrackKind::Video => "Video",
        TrackKind::Audio => "Audio",
    };
    let layout = match track.layout {
        TrackLayout::Ripple => "Ripple",
        TrackLayout::Positioned => "Positioned",
    };
    let disabled = state.busy || state.refresh_required;
    row()
        .key(format!("track-heading-{track_id}"))
        .w_full()
        .h(46.0)
        .items_center()
        .justify_between()
        .px(14.0)
        .gap(8.0)
        .fill(palette.control_track)
        .border_sides([1.0, 0.0, 0.0, 0.0], palette.separator)
        .child(
            col()
                .gap(1.0)
                .child(
                    text(format!("{kind} {track_id}"))
                        .font(type_::LABEL)
                        .color(palette.text),
                )
                .child(
                    text(layout)
                        .font(type_::LABEL)
                        .color(palette.text_secondary),
                ),
        )
        .child(
            row()
                .gap(6.0)
                .child(
                    button(
                        format!("track-raise-{track_id}"),
                        "Raise",
                        disabled || index + 1 == count,
                        palette,
                    )
                    .h(30.0)
                    .label(format!("Raise {kind} track {track_id}"))
                    .on_press(move |state: &mut State| {
                        state.submit(TimelineEdit::ReorderTrack {
                            track_id,
                            to_index: index + 1,
                        })
                    }),
                )
                .child(
                    button(
                        format!("track-lower-{track_id}"),
                        "Lower",
                        disabled || index == 0,
                        palette,
                    )
                    .h(30.0)
                    .label(format!("Lower {kind} track {track_id}"))
                    .on_press(move |state: &mut State| {
                        state.submit(TimelineEdit::ReorderTrack {
                            track_id,
                            to_index: index.saturating_sub(1),
                        })
                    }),
                ),
        )
}

pub(super) fn clip_controls(clip: &Clip, project: &Project, state: &State, palette: &Theme) -> El {
    let disabled = state.busy || state.refresh_required;
    let name = clip
        .path
        .file_name()
        .unwrap_or(clip.path.as_os_str())
        .to_string_lossy();
    let mut content = col()
        .key("clip-controls")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(10.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(
            text(name.as_ref())
                .key("selected-clip-name")
                .label(name.as_ref())
                .w_full()
                .truncate_middle()
                .font(type_::TITLE)
                .color(palette.text),
        )
        .child(
            text(format!(
                "Clip {} · {} of {} media",
                clip.id,
                seconds(clip.duration_ms),
                seconds(clip.media_duration_ms)
            ))
            .w_full()
            .font(type_::LABEL)
            .color(palette.text_secondary),
        )
        .child(text("Source trim").font(type_::SECTION).color(palette.text))
        .child(
            row()
                .w_full()
                .gap(8.0)
                .child(number_field(
                    "source-in",
                    "Source in (ms)",
                    &state.source_in,
                    |state| &mut state.source_in,
                    disabled,
                    palette,
                ))
                .child(number_field(
                    "source-out",
                    "Source out (ms)",
                    &state.source_out,
                    |state| &mut state.source_out,
                    disabled,
                    palette,
                )),
        )
        .child(
            button("apply-trim", "Apply trim", disabled, palette)
                .w_full()
                .on_press(State::apply_trim),
        )
        .child(
            text("Timeline placement")
                .font(type_::SECTION)
                .color(palette.text),
        )
        .child(
            row()
                .w_full()
                .gap(8.0)
                .child(number_field(
                    "target-track",
                    "Track ID",
                    &state.target_track,
                    |state| &mut state.target_track,
                    disabled,
                    palette,
                ))
                .child(number_field(
                    "timeline-start",
                    "Start (ms)",
                    &state.timeline_start,
                    |state| &mut state.timeline_start,
                    disabled,
                    palette,
                )),
        )
        .child(
            button("apply-placement", "Move clip", disabled, palette)
                .w_full()
                .on_press(State::apply_placement),
        );
    if project
        .tracks
        .iter()
        .any(|track| track.id == clip.track_id && track.layout == TrackLayout::Ripple)
    {
        content = content.child(ripple_controls(clip, project, disabled, palette));
    }
    content
}

fn ripple_controls(clip: &Clip, project: &Project, disabled: bool, palette: &Theme) -> El {
    let clip_id = clip.id;
    let mut clips = project
        .clips
        .iter()
        .filter(|item| item.track_id == clip.track_id);
    let index = clips.by_ref().take_while(|item| item.id != clip_id).count();
    let last = clips.next().is_none();
    row()
        .gap(6.0)
        .child(
            button("move-up", "Earlier", disabled || index == 0, palette)
                .h(30.0)
                .on_press(move |state: &mut State| {
                    state.submit(TimelineEdit::Reorder {
                        clip_id,
                        to_index: index.saturating_sub(1),
                    })
                }),
        )
        .child(
            button("move-down", "Later", disabled || last, palette)
                .h(30.0)
                .on_press(move |state: &mut State| {
                    state.submit(TimelineEdit::Reorder {
                        clip_id,
                        to_index: index + 1,
                    })
                }),
        )
}

fn number_field(
    key: &str,
    label: &str,
    edit: &TextEdit,
    access: fn(&mut State) -> &mut TextEdit,
    disabled: bool,
    palette: &Theme,
) -> El {
    col()
        .grow(1.0)
        .min_w(0.0)
        .gap(4.0)
        .child(text(label).font(type_::LABEL).color(palette.text_secondary))
        .child(
            text_input(edit, type_::BODY)
                .single_line()
                .key(key)
                .label(label)
                .disabled(disabled)
                .read_only(disabled)
                .w_full()
                .h(36.0)
                .px(10.0)
                .align_y(Align::Center)
                .radius(6.0)
                .fill(palette.bg)
                .border(1.0, palette.card_border)
                .color(palette.text)
                .caret(palette.text, palette.text.alpha(0.25))
                .focus_ring(2.0, 2.0, palette.text_secondary)
                .on_edit(access),
        )
}

fn seconds(milliseconds: u64) -> String {
    let whole = milliseconds / 1000;
    let fraction = milliseconds % 1000;
    format!("{whole}.{fraction:03} s")
}
