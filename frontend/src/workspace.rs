//! The Cut workspace shell and its contextual inspector.

use ave::rpc::TimelineEdit;
use rune::tok::{self, Theme, type_};
use rune::{Cx, El, ScrollSpec, col, row, text};

use crate::{
    EditorPanel, State, button, cut_timeline, message, preview, settings, titles, tracks,
    transitions,
};

const WIDE_WORKSPACE: f32 = 850.0;
pub(super) const HEADER_HEIGHT: f32 = 48.0;

pub(super) fn view(state: &State, cx: &mut Cx<State>) -> El {
    let palette = tok::theme(cx.system_dark());
    let (width, height) = cx.window_size();
    let narrow = width < WIDE_WORKSPACE;
    let inspector_open = state.inspector_open.unwrap_or(!narrow);
    let editor_width = if inspector_open {
        if matches!(
            state.panel,
            EditorPanel::Titles | EditorPanel::Transitions | EditorPanel::Settings
        ) {
            (width * 0.65).min(620.0)
        } else {
            284.0
        }
    } else {
        0.0
    };
    let viewer_width = (width - editor_width).max(0.0);
    let mut upper = row()
        .key("cut-upper")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(preview::view(state, viewer_width < 280.0, &palette).max_w(viewer_width));

    if inspector_open {
        upper = upper.child(inspector(state, editor_width, &palette));
    }

    let mut timeline = col()
        .key("cut-timeline-pane")
        .w_full()
        .h((height * 0.33).clamp(150.0, 286.0))
        .border_sides([1.0, 0.0, 0.0, 0.0], palette.separator)
        .fill(palette.card);

    if state.snapshot.is_some() {
        timeline = timeline
            .child(tracks::toolbar(state, &palette))
            .child(cut_timeline::view(state, &palette, width));
    } else {
        let label = if state.busy {
            "Loading timeline…"
        } else {
            "No project open"
        };
        timeline = timeline.child(col().padding(12.0).child(message(
            "timeline-empty",
            label,
            &palette,
        )));
    }

    let mut body = col()
        .key("cut-workspace")
        .w_full()
        .h_full()
        .fill(palette.bg)
        .child(header(state, inspector_open, cx.titlebar_inset(), &palette));
    if let Some(notice) = &state.notice {
        body = body.child(col().px(12.0).py(6.0).child(message(
            "timeline-status",
            notice,
            &palette,
        )));
    }

    body.child(upper)
        .child(timeline)
        .child(footer(state, &palette))
}

fn header(state: &State, inspector_open: bool, titlebar_inset: f32, palette: &Theme) -> El {
    let disabled = state.busy || state.refresh_required || state.snapshot.is_none();
    let nav = |key, name, panel| {
        let active = inspector_open && state.panel == panel;
        let control = button(key, name, false, palette).h(30.0).px(9.0);
        let control = if active {
            control.fill(palette.indicator.mix(palette.card, 0.55))
        } else {
            control
        };
        control
            .expanded(active)
            .on_press(move |state: &mut State| state.toggle_panel(panel, inspector_open))
    };
    let header = row()
        .key("workspace-header")
        .w_full()
        .h(HEADER_HEIGHT)
        .px(12.0)
        .pl(12.0 + titlebar_inset)
        .gap(8.0)
        .items_center()
        .justify_between()
        .fill(palette.card)
        .border_sides([0.0, 0.0, 1.0, 0.0], palette.separator);
    #[cfg(target_os = "macos")]
    let header = header.window_drag();
    header
        .child(
            row()
                .gap(10.0)
                .items_center()
                .child(
                    text("AVE")
                        .font(type_::SECTION)
                        .color(palette.text_secondary),
                )
                .child(
                    text("Cut")
                        .role("heading")
                        .font(type_::TITLE)
                        .color(palette.text),
                ),
        )
        .child(
            row()
                .key("editor-navigation")
                .gap(5.0)
                .child(nav("toggle-inspector", "Inspector", EditorPanel::Clip))
                .child(nav("toggle-titles", "Titles", EditorPanel::Titles))
                .child(nav(
                    "toggle-transitions",
                    "Transitions",
                    EditorPanel::Transitions,
                ))
                .child(nav("toggle-settings", "Settings", EditorPanel::Settings)),
        )
        .child(
            row()
                .gap(5.0)
                .child(
                    button("undo", "Undo", disabled, palette)
                        .h(30.0)
                        .px(9.0)
                        .label("Undo timeline edit")
                        .on_press(|state: &mut State| state.submit(TimelineEdit::Undo)),
                )
                .child(
                    button("refresh", "Refresh", state.busy, palette)
                        .h(30.0)
                        .px(9.0)
                        .label("Refresh timeline")
                        .on_press(State::refresh),
                ),
        )
}

fn inspector(state: &State, width: f32, palette: &Theme) -> El {
    let title = match state.panel {
        EditorPanel::Clip => "Clip inspector",
        EditorPanel::Clips => "Clip list",
        EditorPanel::Tracks => "Track order",
        EditorPanel::Activity => "Activity",
        EditorPanel::Titles => "Titles",
        EditorPanel::Transitions => "Transitions",
        EditorPanel::Settings => "Project settings",
    };
    let wide_editor = matches!(
        state.panel,
        EditorPanel::Titles | EditorPanel::Transitions | EditorPanel::Settings
    );
    let mut header = row()
        .key("inspector-header")
        .w_full()
        .h(42.0)
        .px(10.0)
        .gap(5.0)
        .items_center()
        .border_sides([0.0, 0.0, 1.0, 0.0], palette.separator);
    if wide_editor {
        header = header.child(text(title).font(type_::SECTION).color(palette.text));
    } else {
        for (key, label, panel) in [
            ("inspect-clip", "Clip", EditorPanel::Clip),
            ("inspect-clips", "Clips", EditorPanel::Clips),
            ("inspect-tracks", "Tracks", EditorPanel::Tracks),
            ("inspect-activity", "Activity", EditorPanel::Activity),
        ] {
            let tab = button(key, label, false, palette).h(28.0).px(8.0);
            let tab = if state.panel == panel {
                tab.fill(palette.indicator.mix(palette.card, 0.55))
            } else {
                tab
            };
            header = header.child(
                tab.checked(state.panel == panel)
                    .on_press(move |state: &mut State| state.show_panel(panel)),
            );
        }
    }

    let content = match (&state.snapshot, state.panel) {
        (_, EditorPanel::Activity) => activity_view(state, palette),
        (Some(snapshot), EditorPanel::Clip) => {
            if let Some(clip) = state.selected_clip() {
                tracks::clip_controls(clip, &snapshot.project, state, palette)
            } else {
                message("inspector-empty", "Select a clip on the timeline.", palette)
            }
        }
        (Some(snapshot), EditorPanel::Clips) => {
            tracks::clip_list(&snapshot.project, state, palette)
        }
        (Some(snapshot), EditorPanel::Tracks) => {
            tracks::track_order(&snapshot.project, state, palette)
        }
        (Some(snapshot), EditorPanel::Titles) => titles::view(&snapshot.project, state, palette),
        (Some(snapshot), EditorPanel::Transitions) => {
            transitions::view(&snapshot.project, state, palette)
        }
        (Some(_), EditorPanel::Settings) => col()
            .w_full()
            .h_full()
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(settings::view(state, palette)),
        (None, _) => message("inspector-empty", "Open a project to edit it.", palette),
    };

    col()
        .key("cut-inspector")
        .label(title)
        .w(width)
        .h_full()
        .min_h(0.0)
        .fill(palette.card)
        .border_sides([0.0, 0.0, 0.0, 1.0], palette.separator)
        .child(header)
        .child(
            col()
                .key("inspector-body")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .padding(10.0)
                .child(content),
        )
}

fn activity_view(state: &State, palette: &Theme) -> El {
    let mut list = col()
        .key("local-activity")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(8.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(
            text("This window")
                .font(type_::SECTION)
                .color(palette.text_secondary),
        );
    if state.activity.is_empty() {
        list = list.child(message(
            "activity-empty",
            "No edits from this window yet.",
            palette,
        ));
    }
    for item in &state.activity {
        list = list.child(
            col()
                .w_full()
                .py(4.0)
                .border_sides([0.0, 0.0, 1.0, 0.0], palette.separator)
                .child(message("activity-summary", item, palette)),
        );
    }
    list
}

fn footer(state: &State, palette: &Theme) -> El {
    let details = state
        .snapshot
        .as_ref()
        .map(|snapshot| {
            let project = &snapshot.project;
            format!(
                "{} clips   ·   {} tracks   ·   {} × {}   ·   {} fps",
                project.clips.len(),
                project.tracks.len(),
                project.settings.width,
                project.settings.height,
                project.settings.fps
            )
        })
        .unwrap_or_default();
    let status = if state.busy {
        "Updating…"
    } else if state.refresh_required {
        "Refresh required"
    } else if state.snapshot.is_some() {
        "Saved"
    } else {
        "No active project"
    };

    row()
        .key("workspace-footer")
        .w_full()
        .h(26.0)
        .px(12.0)
        .items_center()
        .justify_between()
        .border_sides([1.0, 0.0, 0.0, 0.0], palette.separator)
        .child(
            text(details)
                .font(type_::MONO_CAPTION.mono())
                .color(palette.text_secondary),
        )
        .child(
            text(status)
                .font(type_::LABEL)
                .color(palette.text_secondary),
        )
}

pub(super) fn edit_summary(edit: &TimelineEdit) -> String {
    match edit {
        TimelineEdit::SetSettings { .. } => "Updated project settings".into(),
        TimelineEdit::Trim { clip_id, .. } => format!("Trimmed clip {clip_id}"),
        TimelineEdit::Reorder { clip_id, .. } | TimelineEdit::MoveClip { clip_id, .. } => {
            format!("Moved clip {clip_id}")
        }
        TimelineEdit::AddTrack { .. } => "Added a track".into(),
        TimelineEdit::ReorderTrack { track_id, .. } => format!("Reordered track {track_id}"),
        TimelineEdit::AddTitle { .. } => "Added a title".into(),
        TimelineEdit::EditTitle { title_id, .. } => format!("Edited title {title_id}"),
        TimelineEdit::RemoveTitle { title_id } => format!("Removed title {title_id}"),
        TimelineEdit::AddTransition { .. } => "Added a transition".into(),
        TimelineEdit::ResizeTransition { transition_id, .. } => {
            format!("Resized transition {transition_id}")
        }
        TimelineEdit::RemoveTransition { transition_id } => {
            format!("Removed transition {transition_id}")
        }
        TimelineEdit::Undo => "Undid the previous edit".into(),
    }
}
