//! Track controls and the selected clip inspector.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ClipInspectorMode {
    #[default]
    Timing,
    Audio,
}

use ave::model::{Clip, ClipEdge, Project, Track, TrackKind, TrackLayout};
use ave::rpc::TimelineEdit;
use rune::tok::{Theme, type_};
use rune::{Align, El, FileDialogOptions, ScrollSpec, TextEdit, Tx, col, row, text, text_input};

use crate::{State, button, button_content, message};

impl State {
    pub(super) fn import_media(&mut self, _tx: &mut Tx) {
        self.open_import(self.importer.target());
    }
    fn import_media_to(&mut self, track_id: u64, _tx: &mut Tx) {
        self.open_import(track_id);
    }
    fn relink_media(&mut self, clip_id: u64, tx: &mut Tx) {
        if self.busy
            || self.refresh_required
            || self.media_dialog_open
            || self.document_dialog_open
            || self.export.choosing()
        {
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let Some(clip) = snapshot
            .project
            .clips
            .iter()
            .find(|clip| clip.id == clip_id)
        else {
            return;
        };
        let revision = snapshot.revision.clone();
        let directory = clip
            .path
            .parent()
            .filter(|path| path.is_dir())
            .map(std::path::Path::to_owned)
            .or_else(|| {
                snapshot
                    .path
                    .as_ref()
                    .and_then(|path| path.parent())
                    .map(std::path::Path::to_owned)
            });
        self.media_dialog_open = true;
        tx.open_file(FileDialogOptions { title: format!("Relink media for clip {clip_id}"), directory, ..Default::default() },
            move |state: &mut State, result, _| {
                state.media_dialog_open = false;
                match result {
                    Ok(Some(path)) => {
                        if state.snapshot.as_ref().is_none_or(|snapshot| snapshot.revision != revision) {
                            state.notice = Some("The timeline changed while the picker was open. Choose media again.".into());
                        } else if !path.is_absolute() {
                            state.notice = Some("Choose media using an absolute file path.".into());
                        } else {
                            state.submit(TimelineEdit::RelinkClip { clip_id, path });
                        }
                    }
                    Ok(None) => {}
                    Err(error) => state.notice = Some(format!("File picker unavailable: {error}. Use the AVE CLI relink-clip command.")),
                }
            });
    }
}

pub(super) fn toolbar(state: &State, palette: &Theme, width: f32) -> El {
    let disabled = state.busy || state.refresh_required;
    let destination = crate::importer::track_name(state, state.importer.target());
    let import_label = format!("Add media to {destination}…");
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
            row()
                .gap(4.0)
                .items_center()
                .child(
                    text("Timeline")
                        .role("heading")
                        .font(type_::SECTION)
                        .color(palette.text),
                )
                .child(
                    button(
                        "zoom-out",
                        "−",
                        state.timeline_zoom == 0 || state.clip_drag.is_some(),
                        palette,
                    )
                    .h(28.0)
                    .px(8.0)
                    .label("Zoom out timeline")
                    .on_press_tx(move |state: &mut State, tx| {
                        state.set_timeline_zoom(state.timeline_zoom.saturating_sub(1), width, tx)
                    }),
                )
                .child(
                    button(
                        "zoom-fit",
                        if state.timeline_zoom == 0 {
                            "Fit".into()
                        } else {
                            format!("{}×", 1_u32 << state.timeline_zoom)
                        }
                        .as_str(),
                        state.timeline_zoom == 0 || state.clip_drag.is_some(),
                        palette,
                    )
                    .h(28.0)
                    .px(8.0)
                    .label("Fit timeline to window")
                    .help("Reset zoom to fit the whole timeline")
                    .on_press_tx(move |state: &mut State, tx| {
                        state.set_timeline_zoom(0, width, tx)
                    }),
                )
                .child(
                    button(
                        "zoom-in",
                        "+",
                        state.timeline_zoom >= crate::cut_timeline::MAX_ZOOM
                            || state.clip_drag.is_some(),
                        palette,
                    )
                    .h(28.0)
                    .px(8.0)
                    .label("Zoom in timeline")
                    .help("Zoom around the playhead or selected clip")
                    .on_press_tx(move |state: &mut State, tx| {
                        state.set_timeline_zoom(state.timeline_zoom.saturating_add(1), width, tx)
                    }),
                ),
        )
        .child(
            row()
                .gap(8.0)
                .child(
                    crate::importer::add_button(
                        "import-media",
                        &import_label,
                        disabled
                            || state.media_dialog_open
                            || state.document_dialog_open
                            || state.export.choosing(),
                        palette,
                    )
                    .h(28.0)
                    .px(8.0)
                    .help("Choose files and review the destination before appending")
                    .on_press_tx(State::import_media),
                )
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
                .on_press_tx(move |state: &mut State, tx| {
                    state.select_from_timeline(id);
                    tx.scroll_into_view(format!("cut-clip-{id}"));
                }),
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
    let populated = state.snapshot.as_ref().is_some_and(|snapshot| {
        snapshot
            .project
            .clips
            .iter()
            .any(|clip| clip.track_id == track_id)
    });
    let remove_blocked = disabled || track_id == 1 || populated;

    col()
        .key(format!("track-heading-{track_id}"))
        .w_full()
        .h(80.0)
        .padding(8.0)
        .gap(6.0)
        .fill(palette.control_track)
        .border_sides([1.0, 0.0, 0.0, 0.0], palette.separator)
        .child(
            row()
                .w_full()
                .justify_between()
                .items_center()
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
                    button(
                        format!("track-import-{track_id}"),
                        "Add media…",
                        disabled
                            || state.media_dialog_open
                            || state.document_dialog_open
                            || state.export.choosing(),
                        palette,
                    )
                    .h(28.0)
                    .label(format!("Import to {kind} track {track_id}"))
                    .on_press_tx(move |state: &mut State, tx| state.import_media_to(track_id, tx)),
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
                )
                .child(
                    button(
                        format!("track-remove-{track_id}"),
                        "Remove",
                        remove_blocked,
                        palette,
                    )
                    .h(30.0)
                    .px(8.0)
                    .label(format!("Remove empty {kind} track {track_id}"))
                    .help(if track_id == 1 {
                        "The primary video track cannot be removed"
                    } else if populated {
                        "Move or remove clips before removing this track"
                    } else {
                        "Remove this empty track (undoable)"
                    })
                    .on_press(move |state: &mut State| {
                        state.submit(TimelineEdit::RemoveTrack { track_id })
                    }),
                ),
        )
}

pub(super) fn clip_controls(clip: &Clip, project: &Project, state: &State, palette: &Theme) -> El {
    let disabled = state.busy || state.refresh_required;
    let audio_track = project
        .tracks
        .iter()
        .any(|track| track.id == clip.track_id && track.kind == TrackKind::Audio);
    let mode = effective_clip_inspector_mode(clip, project, state);
    let name = clip
        .path
        .file_name()
        .unwrap_or(clip.path.as_os_str())
        .to_string_lossy();
    let attached = project
        .transitions
        .iter()
        .filter(|transition| match transition.kind {
            ave::transition::TransitionKind::CrossDissolve {
                from_clip_id,
                to_clip_id,
            } => from_clip_id == clip.id || to_clip_id == clip.id,
            ave::transition::TransitionKind::FadeIn { clip_id }
            | ave::transition::TransitionKind::FadeOut { clip_id } => clip_id == clip.id,
        })
        .count();
    let remove_label = if attached == 0 {
        "Remove clip".to_string()
    } else {
        format!(
            "Remove clip + {attached} transition{}",
            if attached == 1 { "" } else { "s" }
        )
    };
    let header = col()
        .key("clip-controls-header")
        .w_full()
        .gap(7.0)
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
                "{} · {} of {} media",
                crate::importer::track_name(state, clip.track_id),
                seconds(clip.duration_ms),
                seconds(clip.media_duration_ms)
            ))
            .w_full()
            .font(type_::LABEL)
            .color(palette.text_secondary),
        )
        .child(
            row()
                .w_full()
                .gap(6.0)
                .child(
                    crate::section_button(
                        "clip-mode-timing",
                        "Timing",
                        mode == ClipInspectorMode::Timing,
                        false,
                        palette,
                    )
                    .grow(1.0)
                    .checked(mode == ClipInspectorMode::Timing)
                    .label("Show clip timing and media controls")
                    .on_press(|state: &mut State| {
                        state.clip_inspector_mode = Some(ClipInspectorMode::Timing)
                    }),
                )
                .child(
                    crate::section_button(
                        "clip-mode-audio",
                        "Audio",
                        mode == ClipInspectorMode::Audio,
                        false,
                        palette,
                    )
                    .grow(1.0)
                    .checked(mode == ClipInspectorMode::Audio)
                    .label("Show clip audio and fade controls")
                    .on_press(|state: &mut State| {
                        state.clip_inspector_mode = Some(ClipInspectorMode::Audio)
                    }),
                ),
        );
    let mut content = col()
        .key(match mode {
            ClipInspectorMode::Timing => "clip-timing-controls",
            ClipInspectorMode::Audio => "clip-audio-controls",
        })
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(7.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    let mut audio_controls = col()
        .w_full()
        .gap(6.0)
        .child(
            row()
                .key("clip-gain-controls")
                .w_full()
                .items_center()
                .gap(4.0)
                .child(
                    text("Gain")
                        .font(type_::LABEL)
                        .color(palette.text_secondary),
                )
                .child(
                    text_input(&state.clip_gain, type_::BODY)
                        .single_line()
                        .key("clip-gain-percent")
                        .label("Clip gain in percent, 0 to 200")
                        .help("Enter a whole percent from 0 to 200. Return applies; Escape restores the saved value.")
                        .w(52.0)
                        .h(30.0)
                        .px(6.0)
                        .align_y(Align::Center)
                        .radius(6.0)
                        .fill(palette.bg)
                        .border(1.0, palette.card_border)
                        .color(palette.text)
                        .caret(palette.text, palette.text.alpha(0.25))
                        .disabled(disabled)
                        .read_only(disabled)
                        .on_edit(|state: &mut State| &mut state.clip_gain)
                        .on_submit(|state: &mut State, _| state.commit_clip_gain())
                        .on_escape(|state: &mut State, _| state.cancel_clip_gain()),
                )
                .child(text("%").font(type_::LABEL).color(palette.text_secondary))
                .child(
                    button(
                        "gain-down",
                        "−10%",
                        disabled || clip.gain_percent == 0,
                        palette,
                    )
                    .px(7.0)
                    .on_press({
                        let clip_id = clip.id;
                        let gain_percent = clip.gain_percent.saturating_sub(10);
                        move |state: &mut State| {
                            state.set_clip_gain(clip_id, gain_percent)
                        }
                    }),
                )
                .child(
                    button(
                        "gain-reset",
                        "Reset",
                        disabled || clip.gain_percent == 100,
                        palette,
                    )
                    .px(7.0)
                    .help("Reset gain to 100%")
                    .on_press({
                        let clip_id = clip.id;
                        move |state: &mut State| {
                                state.set_clip_gain(clip_id, 100)
                        }
                    }),
                )
                .child(
                    button(
                        "gain-up",
                        "+10%",
                        disabled || clip.gain_percent == 200,
                        palette,
                    )
                    .px(7.0)
                    .on_press({
                        let clip_id = clip.id;
                        let gain_percent = (clip.gain_percent + 10).min(200);
                        move |state: &mut State| {
                            state.set_clip_gain(clip_id, gain_percent)
                        }
                    }),
                ),
        )
        .child(
            button(
                "clip-mute",
                if clip.muted {
                    "Unmute clip"
                } else {
                    "Mute clip"
                },
                disabled,
                palette,
            )
            .checked(clip.muted)
            .h(30.0)
            .on_press({
                let clip_id = clip.id;
                let muted = !clip.muted;
                move |state: &mut State| {
                    state.submit(TimelineEdit::SetClipAudio {
                        clip_id,
                        gain_percent: None,
                        muted: Some(muted),
                    })
                }
            }),
        );
    if audio_track {
        use ave::transition::TransitionKind;
        let clip_id = clip.id;
        for (label, kind) in [
            ("Fade in", TransitionKind::FadeIn { clip_id }),
            ("Fade out", TransitionKind::FadeOut { clip_id }),
        ] {
            let existing = project.transitions.iter().find(|t| t.kind == kind);
            let duration_ms = (clip.duration_ms / 4).clamp(1, 250);
            audio_controls = audio_controls.child(if let Some(t) = existing {
                let id = t.id;
                button(
                    format!("audio-fade-{label}"),
                    &format!("{label}: {} ms · edit", t.duration_ms),
                    disabled,
                    palette,
                )
                .h(30.0)
                .on_press(move |state: &mut State| {
                    state.select_transition(id);
                    state.show_panel(crate::EditorPanel::Transitions);
                })
            } else {
                button(
                    format!("audio-fade-{label}"),
                    &format!("Add {label} ({duration_ms} ms)"),
                    disabled,
                    palette,
                )
                .h(30.0)
                .on_press(move |state: &mut State| {
                    state.submit(TimelineEdit::AddTransition { kind, duration_ms })
                })
            });
        }
    }
    if mode == ClipInspectorMode::Audio {
        return clip_inspector_root(
            header,
            content.child(audio_controls).child(clip_media_controls(
                clip,
                state,
                disabled,
                palette,
                &remove_label,
            )),
        );
    }
    content = content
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
            button(
                "apply-trim",
                "Apply trim",
                disabled
                    || (state.source_in.text.trim().parse::<u64>() == Ok(clip.source_in_ms)
                        && state.source_out.text.trim().parse::<u64>() == Ok(clip.source_out_ms)),
                palette,
            )
            .w_full()
            .on_press(State::apply_trim),
        )
        .child(
            text("Playhead edits · no ripple")
                .font(type_::SECTION)
                .color(palette.text),
        )
        .child(
            row()
                .w_full()
                .gap(4.0)
                .child(
                    button(
                        "split-clip",
                        "Split",
                        disabled || state.split_time().is_none(),
                        palette,
                    )
                    .grow(1.0)
                    .px(6.0)
                    .h(30.0)
                    .label("Split at playhead")
                    .help("Place the playhead inside the clip to split (S).")
                    .on_press(State::split_at_playhead),
                )
                .child(
                    button(
                        "trim-start-playhead",
                        "Set start",
                        disabled
                            || state.playhead_ms() == clip.start_ms
                            || state.playhead_ms() >= clip.start_ms + clip.duration_ms,
                        palette,
                    )
                    .grow(1.0)
                    .px(6.0)
                    .h(30.0)
                    .label("Trim clip start to playhead")
                    .help("Move start edge to playhead, no ripple.")
                    .on_press(|s: &mut State| s.trim_edge_at_playhead(ClipEdge::Start)),
                )
                .child(
                    button(
                        "trim-end-playhead",
                        "Set end",
                        disabled
                            || state.playhead_ms() <= clip.start_ms
                            || state.playhead_ms() == clip.start_ms + clip.duration_ms,
                        palette,
                    )
                    .grow(1.0)
                    .px(6.0)
                    .h(30.0)
                    .label("Trim clip end to playhead")
                    .help("Move end edge to playhead, no ripple.")
                    .on_press(|s: &mut State| s.trim_edge_at_playhead(ClipEdge::End)),
                ),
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
                .child(placement_track_field(state, project, disabled, palette))
                .child(number_field(
                    "timeline-start",
                    "Start (ms)",
                    &state.timeline_start,
                    |s| &mut s.timeline_start,
                    disabled,
                    palette,
                )),
        )
        .child(if state.placement_choosing {
            let mut choices = col()
                .key("placement-track-options")
                .w_full()
                .gap(4.0)
                .max_h(120.0)
                .scroll(ScrollSpec::default());
            for track in &project.tracks {
                let id = track.id;
                choices = choices.child(
                    button(
                        format!("placement-track-{id}"),
                        &crate::importer::track_name(state, id),
                        disabled,
                        palette,
                    )
                    .w_full()
                    .h(28.0)
                    .checked(state.target_track.text.trim().parse::<u64>() == Ok(id))
                    .on_press(move |s: &mut State| {
                        s.target_track = TextEdit::new(id.to_string());
                        s.placement_choosing = false;
                    }),
                );
            }
            col().w_full().gap(5.0).child(choices)
        } else {
            rune::el()
        })
        .child(
            button(
                "apply-placement",
                "Move clip",
                disabled
                    || (state.target_track.text.trim().parse::<u64>() == Ok(clip.track_id)
                        && state.timeline_start.text.trim().parse::<u64>() == Ok(clip.start_ms)),
                palette,
            )
            .w_full()
            .on_press(State::apply_placement),
        );
    if project
        .tracks
        .iter()
        .any(|track| track.id == clip.track_id && track.layout == TrackLayout::Ripple)
    {
        content = content
            .child(ripple_controls(clip, project, disabled, palette).key("clip-ripple-controls"));
    }
    content = content.child(clip_media_controls(
        clip,
        state,
        disabled,
        palette,
        &remove_label,
    ));
    clip_inspector_root(header, content)
}

fn clip_media_controls(
    clip: &Clip,
    state: &State,
    disabled: bool,
    palette: &Theme,
    remove_label: &str,
) -> El {
    col()
        .key("clip-media-controls")
        .w_full()
        .gap(6.0)
        .child(text("Media").font(type_::SECTION).color(palette.text))
        .child(message(
            "selected-clip-source",
            &clip.path.display().to_string(),
            palette,
        ))
        .child(
            button(
                "relink-media",
                "Relink media…",
                disabled
                    || state.media_dialog_open
                    || state.document_dialog_open
                    || state.export.choosing(),
                palette,
            )
            .w_full()
            .help("Choose a replacement local file. The timeline placement and trim remain unchanged.")
            .on_press_tx({
                let id = clip.id;
                move |state: &mut State, tx| state.relink_media(id, tx)
            }),
        )
        .child(
            col()
                .w_full()
                .padding(8.0)
                .border_sides([1.0, 0.0, 0.0, 0.0], palette.separator)
                .child(
                    button("remove-clip", remove_label, disabled, palette)
                        .w_full()
                        .help("Remove this clip and its attached transitions. Source media stays on disk. Undo restores the clip.")
                        .on_press({ let clip_id = clip.id; move |state: &mut State| state.submit(TimelineEdit::RemoveClip { clip_id }) }),
                ),
        )
}

fn clip_inspector_root(header: El, body: El) -> El {
    col()
        .key("clip-controls")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(7.0)
        .child(header)
        .child(body)
}

pub(super) fn effective_clip_inspector_mode(
    clip: &Clip,
    project: &Project,
    state: &State,
) -> ClipInspectorMode {
    state.clip_inspector_mode.unwrap_or_else(|| {
        if project
            .tracks
            .iter()
            .any(|track| track.id == clip.track_id && track.kind == TrackKind::Audio)
        {
            ClipInspectorMode::Audio
        } else {
            ClipInspectorMode::Timing
        }
    })
}

fn placement_track_field(state: &State, project: &Project, disabled: bool, palette: &Theme) -> El {
    let label = state
        .target_track
        .text
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|id| project.tracks.iter().any(|t| t.id == *id))
        .map(|id| crate::importer::track_name(state, id))
        .unwrap_or_else(|| "Choose track".into());
    col()
        .grow(1.0)
        .min_w(0.0)
        .gap(4.0)
        .child(
            text("Target track")
                .font(type_::LABEL)
                .color(palette.text_secondary),
        )
        .child(
            button("placement-target", &format!("{label} ▾"), disabled, palette)
                .h(36.0)
                .w_full()
                .px(5.0)
                .expanded(state.placement_choosing)
                .label(format!("Target track: {label}"))
                .on_press(|s: &mut State| s.placement_choosing = !s.placement_choosing),
        )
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

#[cfg(test)]
mod tests {
    use super::*;
    use ave::model::Editor;
    use ave::rpc::TimelineSnapshot;
    use rune::{Cx, Env, Key, KeyEvent, Mods, Runtime};

    #[test]
    fn empty_audio_track_can_open_its_own_import_staging() {
        let root = std::env::temp_dir().join(format!(
            "ave-import-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("project.ave.json");
        let mut editor = Editor::default();
        editor.create(&path).unwrap();
        let project = editor.add_track(TrackKind::Audio).unwrap();
        let mut state = State::new();
        state.snapshot = Some(TimelineSnapshot {
            project,
            path: Some(path),
            document_id: Some("test-document".into()),
            revision: "test-1".into(),
            can_undo: false,
            can_redo: false,
        });
        fn view(state: &State, _: &mut Cx<State>) -> El {
            track_order(
                &state.snapshot.as_ref().unwrap().project,
                state,
                &rune::tok::theme(true),
            )
        }
        let mut rt = Runtime::new(state, view, (284.0, 400.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("track-import-2").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        assert!(rt.state.importer.open);
        assert_eq!(rt.state.importer.target(), 2);
        assert!(rt.file_dialog().is_none());
        assert!(!rt.state.busy);
        assert!(!rt.state.media_dialog_open);
        drop(rt);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clip_inspector_switches_to_audio_and_keeps_clip_actions_available() {
        let root = std::env::temp_dir().join(format!(
            "ave-clip-inspector-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("project.ave.json");
        let mut editor = Editor::default();
        let mut project = editor.create(&path).unwrap();
        project.tracks.push(Track {
            id: 2,
            kind: TrackKind::Audio,
            layout: TrackLayout::Positioned,
            muted: false,
        });
        for id in 1..=2 {
            project.clips.push(Clip {
                id,
                track_id: if id == 1 { 2 } else { 1 },
                path: root.join(format!("source-{id}.mp4")),
                start_ms: (id - 1) * 1_000,
                duration_ms: 1_000,
                source_in_ms: 0,
                source_out_ms: 1_000,
                media_duration_ms: 1_000,
                gain_percent: 100,
                muted: false,
            });
        }
        let mut state = State::new();
        state.client = ave::rpc::Client::new(root.join("inspector-test.sock"));
        state.selected = Some(1);
        state.snapshot = Some(TimelineSnapshot {
            project,
            path: Some(path),
            document_id: Some("test-document".into()),
            revision: "test-1".into(),
            can_undo: false,
            can_redo: false,
        });
        fn view(state: &State, _: &mut Cx<State>) -> El {
            let project = &state.snapshot.as_ref().unwrap().project;
            clip_controls(
                project
                    .clips
                    .iter()
                    .find(|clip| clip.id == state.selected.unwrap())
                    .unwrap(),
                project,
                state,
                &rune::tok::theme(true),
            )
        }
        let mut rt = Runtime::new(state, view, (320.0, 640.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("gain-up").is_some(), "audio clips open on Audio");
        assert!(rt.find("clip-gain-percent").is_some());
        rt.update(|state, tx| {
            state.clip_gain = TextEdit::new("201");
            tx.focus("clip-gain-percent", false);
        });
        rt.frame(0.008);
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods::default(),
        });
        rt.frame(0.016);
        assert!(
            rt.state
                .notice
                .as_deref()
                .is_some_and(|note| note.contains("0 and 200"))
        );
        assert!(!rt.state.busy, "out-of-range gain is not submitted");
        rt.key(KeyEvent {
            key: Key::Escape,
            mods: Mods::default(),
        });
        rt.frame(0.024);
        assert_eq!(rt.state.clip_gain.text, "100", "Escape restores saved gain");
        assert!(
            rt.state.notice.is_none(),
            "Escape clears the gain validation notice"
        );
        assert!(rt.find("audio-fade-Fade in").is_some());
        let (x, y) = rt.find("clip-mode-timing").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        assert_eq!(
            rt.state.clip_inspector_mode,
            Some(ClipInspectorMode::Timing)
        );
        assert!(rt.find("source-in").is_some());
        assert!(rt.find("apply-trim").is_some());
        assert!(rt.find("target-track").is_none());
        let (x, y) = rt.find("placement-target").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.064);
        assert!(rt.find("placement-track-options").is_some());
        assert!(rt.find("target-track").is_none());
        assert!(rt.find("relink-media").is_some());

        let (x, y) = rt.find("clip-mode-audio").expect("audio mode is visible");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.032);
        assert_eq!(rt.state.clip_inspector_mode, Some(ClipInspectorMode::Audio));
        assert!(rt.find("gain-up").is_some());
        assert!(rt.find("clip-mute").is_some());
        assert!(rt.find("audio-fade-Fade in").is_some());
        assert!(rt.find("source-in").is_none());
        assert!(rt.find("relink-media").is_some());
        assert!(rt.find("remove-clip").is_some());

        // The selected object can change without losing the explicit inspector mode.
        rt.state.selected = Some(2);
        rt.frame(0.048);
        assert_eq!(rt.state.clip_inspector_mode, Some(ClipInspectorMode::Audio));
        let (x, y) = rt.find("gain-up").expect("gain action remains reachable");
        assert!(y < 640.0, "gain action is in the initial viewport");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.064);
        assert!(rt.state.busy, "gain click submits an edit");

        drop(rt);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn exact_gain_entry_submits_on_return() {
        let root = std::env::temp_dir().join(format!(
            "ave-exact-gain-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("project.ave.json");
        let mut editor = Editor::default();
        let mut project = editor.create(&path).unwrap();
        project.clips.push(Clip {
            id: 1,
            track_id: 1,
            path: root.join("source.mp4"),
            start_ms: 0,
            duration_ms: 1_000,
            source_in_ms: 0,
            source_out_ms: 1_000,
            media_duration_ms: 1_000,
            gain_percent: 100,
            muted: false,
        });
        let mut state = State::new();
        state.client = ave::rpc::Client::new(root.join("unused.sock"));
        state.selected = Some(1);
        state.clip_inspector_mode = Some(ClipInspectorMode::Audio);
        state.clip_gain = TextEdit::new("73");
        state.snapshot = Some(TimelineSnapshot {
            project,
            path: Some(path),
            document_id: Some("test-document".into()),
            revision: "test-1".into(),
            can_undo: false,
            can_redo: false,
        });
        fn view(state: &State, _: &mut Cx<State>) -> El {
            let project = &state.snapshot.as_ref().unwrap().project;
            clip_controls(&project.clips[0], project, state, &rune::tok::theme(true))
        }
        let mut rt = Runtime::new(state, view, (264.0, 640.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let gain_row = rt.presented("clip-gain-controls").unwrap().0;
        let gain_up = rt.presented("gain-up").unwrap().0;
        assert!(
            gain_up[0] + gain_up[2] <= gain_row[0] + gain_row[2],
            "gain controls fit their row: row={gain_row:?}, button={gain_up:?}"
        );
        rt.update(|_, tx| tx.focus("clip-gain-percent", false));
        rt.frame(0.016);
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods::default(),
        });
        rt.frame(0.032);
        assert!(rt.state.busy, "Return submits the exact gain edit");
        assert_eq!(rt.state.clip_gain.text, "73");
        drop(rt);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }
}
