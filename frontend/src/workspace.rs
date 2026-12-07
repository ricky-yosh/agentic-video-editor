//! The Cut workspace shell and its contextual inspector.

use ave::rpc::TimelineEdit;
use rune::tok::{self, Theme, type_};
use rune::{Cx, El, ScrollSpec, col, el, row, text};

use crate::{
    EditorPanel, State, button, cut_timeline, documents, export, message, preview, section_button,
    settings, titles, tracks, transitions,
};

const WIDE_WORKSPACE: f32 = 850.0;
pub(super) const HEADER_HEIGHT: f32 = 48.0;

pub(super) fn view(state: &State, cx: &mut Cx<State>) -> El {
    #[cfg(not(target_os = "macos"))]
    cx.press_on_return();
    let palette = crate::appearance::palette(cx.system_dark());
    let (width, height) = cx.window_size();
    if state.snapshot.is_none()
        && (!state.export.has_job()
            || (state.export.settled() && state.panel != EditorPanel::Export))
    {
        return welcome(state, cx.titlebar_inset(), width, &palette);
    }
    let narrow = width < WIDE_WORKSPACE;
    let inspector_open = state.inspector_open.unwrap_or(!narrow);
    let editor_width = if inspector_open {
        if state.panel == EditorPanel::Export {
            (width * 0.55).min(480.0)
        } else if matches!(
            state.panel,
            EditorPanel::Project
                | EditorPanel::Titles
                | EditorPanel::Transitions
                | EditorPanel::Settings
        ) {
            (width * 0.65).min(620.0)
        } else {
            if width >= 1400.0 { 318.0 } else { 284.0 }
        }
    } else {
        0.0
    };
    let timeline_height = state.snapshot.as_ref().map_or(72.0, |snapshot| {
        let natural = 40.0 + cut_timeline::natural_height(&snapshot.project, width);
        let target = height
            * if width >= 1400.0 {
                0.385
            } else if width < 850.0 {
                0.45
            } else {
                0.37
            };
        let max = if width >= 1400.0 {
            410.0
        } else if width < 850.0 {
            (height * 0.46).max(150.0)
        } else {
            340.0
        };
        // At minimum height an empty lane area can crowd the inspector's actions
        // out of view. Reserve room for the upper pane before adding spare lanes.
        let preferred = if inspector_open {
            target.min((height - HEADER_HEIGHT - 26.0 - 320.0).max(0.0))
        } else {
            target
        };
        natural.max(preferred).clamp(150.0, max)
    });
    let viewer_width = (width - editor_width).max(0.0);
    let mut upper = row().key("cut-upper").w_full().grow(1.0).min_h(0.0).child(
        preview::view_sized(
            state,
            viewer_width < 420.0,
            &palette,
            viewer_width,
            (height
                - HEADER_HEIGHT
                - 26.0
                - timeline_height
                - if state.notice.is_some() { 28.0 } else { 0.0 })
            .max(80.0),
        )
        .max_w(viewer_width),
    );

    if inspector_open {
        upper = upper.child(inspector(state, editor_width, &palette));
    }

    let mut timeline = col()
        .key("cut-timeline-pane")
        .w_full()
        .h(timeline_height)
        .border_sides([1.0, 0.0, 0.0, 0.0], palette.separator)
        .fill(palette.card);

    if state.snapshot.is_some() {
        timeline = timeline
            .child(tracks::toolbar(state, &palette, width))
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
        .key_layer(State::document_shortcut)
        .on_key(State::undo_redo_shortcut)
        .w_full()
        .h_full()
        .fill(palette.bg)
        .child(header(
            state,
            inspector_open,
            cx.titlebar_inset(),
            width < 850.0,
            width,
            &palette,
        ));
    if let Some(notice) = &state.notice {
        body = body.child(col().px(12.0).py(6.0).child(message(
            "timeline-status",
            notice,
            &palette,
        )));
    }

    let body = body
        .child(upper)
        .child(timeline)
        .child(footer(state, &palette));
    if state.importer.open {
        el().w_full()
            .h_full()
            .child(body)
            .child(crate::importer::overlay(state, width, height, &palette))
    } else {
        body
    }
}

fn welcome(state: &State, titlebar_inset: f32, width: f32, palette: &Theme) -> El {
    let mut top = row()
        .w_full()
        .h(HEADER_HEIGHT)
        .pl(12.0 + titlebar_inset)
        .pr(12.0)
        .items_center()
        .justify_between()
        .fill(palette.card)
        .border_sides([0.0, 0.0, 1.0, 0.0], palette.separator)
        .child(text("AVE").font(type_::TITLE).color(palette.text))
        .child(
            button("refresh", "Refresh", state.busy, palette)
                .h(30.0)
                .on_press(State::refresh),
        );
    if state.export.has_job() {
        top = top.child(
            button("welcome-export", "Export status", false, palette)
                .h(30.0)
                .on_press(|state: &mut State| state.show_panel(EditorPanel::Export)),
        );
    }
    #[cfg(target_os = "macos")]
    let top = top.window_drag();
    let mut center = col().w((width - 64.0).clamp(280.0, 580.0)).max_w(580.0).h_full().min_h(0.0)
        .gap(12.0).px(24.0).pt(45.0).pb(12.0)
        .child(text("Start editing").role("heading").font(tok::TextStyle::new(28.0, 600.0)).color(palette.text))
        .child(text("Create a project or open a saved timeline. AVE keeps human and agent edits in sync.").w_full().wrap_anywhere().font(type_::BODY).color(palette.text_secondary));
    if let Some(notice) = &state.notice {
        if notice != "Create or open a project to get started." {
            center = center.child(message("timeline-status", notice, palette));
        }
    }
    center = center.child(documents::view(state, palette));
    col()
        .key("welcome-workspace")
        .key_layer(State::document_shortcut)
        .on_drop_files(|_: &mut State, _, _| {})
        .accepts_files(|_| false)
        .on_drop_rejected(|s: &mut State, _, _| {
            s.notice = Some("Create or open a project before adding media.".into());
        })
        .w_full()
        .h_full()
        .fill(palette.bg)
        .child(top)
        .child(
            row()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .justify_center()
                .child(center),
        )
        .child(footer(state, palette))
}

fn header(
    state: &State,
    inspector_open: bool,
    titlebar_inset: f32,
    compact: bool,
    width: f32,
    palette: &Theme,
) -> El {
    let disabled = state.busy || state.refresh_required || state.snapshot.is_none();
    let nav = |key, name, panel| {
        let active = inspector_open && state.panel.section() == panel;
        section_button(key, name, active, false, palette)
            .h(30.0)
            .expanded(active)
            .on_press(move |state: &mut State| state.toggle_panel(panel, inspector_open))
    };
    let project_name = state
        .snapshot
        .as_ref()
        .and_then(|s| s.path.as_ref())
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().trim_end_matches(".ave.json").to_owned())
        .unwrap_or_else(|| "Cut".into());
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
    let identity = row().items_center().child(
        text(project_name.clone())
            .key("workspace-project-name")
            .label(project_name.clone())
            .help(project_name)
            .max_w(if compact { 72.0 } else { 220.0 })
            .truncate()
            .role("heading")
            .font(type_::TITLE)
            .color(palette.text),
    );
    let navigation = row()
        .key("editor-navigation")
        .gap(5.0)
        .child(nav("toggle-project", "Project", EditorPanel::Project))
        .child(nav("toggle-inspector", "Inspector", EditorPanel::Clip))
        .child(nav("toggle-titles", "Titles", EditorPanel::Titles))
        .child(
            nav(
                "toggle-transitions",
                "Transitions",
                EditorPanel::Transitions,
            )
            .label("Transitions")
            .help("Edit transitions"),
        )
        .child(nav("toggle-settings", "Settings", EditorPanel::Settings));
    let actions = row()
        .gap(5.0)
        .child(
            button(
                "undo",
                if compact { "↶" } else { "Undo" },
                disabled
                    || state
                        .snapshot
                        .as_ref()
                        .is_none_or(|snapshot| !snapshot.can_undo),
                palette,
            )
            .h(30.0)
            .px(9.0)
            .label("Undo timeline edit")
            .help("Undo the last timeline edit (Cmd/Ctrl+Z)")
            .on_press(|state: &mut State| state.submit(TimelineEdit::Undo)),
        )
        .child(
            button(
                "redo",
                if compact { "↷" } else { "Redo" },
                disabled
                    || state
                        .snapshot
                        .as_ref()
                        .is_none_or(|snapshot| !snapshot.can_redo),
                palette,
            )
            .h(30.0)
            .px(9.0)
            .label("Redo timeline edit")
            .help("Redo the last undone timeline edit (Cmd/Ctrl+Shift+Z)")
            .on_press(|state: &mut State| state.submit(TimelineEdit::Redo)),
        );
    if width >= 1400.0 {
        header.child(navigation).child(actions).child(
            identity
                .absolute((width - 360.0) / 2.0, 0.0)
                .w(360.0)
                .h(HEADER_HEIGHT)
                .justify_center(),
        )
    } else {
        header.child(identity).child(navigation).child(actions)
    }
}

fn inspector(state: &State, width: f32, palette: &Theme) -> El {
    let title = match state.panel {
        EditorPanel::Export => "Export",
        EditorPanel::Project => "Project",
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
        EditorPanel::Export
            | EditorPanel::Project
            | EditorPanel::Titles
            | EditorPanel::Transitions
            | EditorPanel::Settings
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
        header = header
            .child(
                text(title)
                    .grow(1.0)
                    .font(type_::SECTION)
                    .color(palette.text),
            )
            .child(
                button("close-inspector", "×", false, palette)
                    .h(28.0)
                    .px(9.0)
                    .label("Close inspector")
                    .help("Close inspector")
                    .on_press(|state: &mut State| {
                        if state.snapshot.is_none() && state.export.settled() {
                            state.show_panel(EditorPanel::Project);
                        }
                        state.inspector_open = Some(false);
                    }),
            );
    } else {
        for (key, label, panel) in [
            ("inspect-clip", "Clip", EditorPanel::Clip),
            ("inspect-clips", "Clips", EditorPanel::Clips),
            ("inspect-tracks", "Tracks", EditorPanel::Tracks),
            ("inspect-activity", "Activity", EditorPanel::Activity),
        ] {
            let active = state.panel == panel;
            header = header.child(
                section_button(key, label, active, false, palette)
                    .checked(active)
                    .on_press(move |state: &mut State| state.show_panel(panel)),
            );
        }
    }

    let content = match (&state.snapshot, state.panel) {
        (_, EditorPanel::Project) => documents::view(state, palette),
        (_, EditorPanel::Export) => export::view(state, palette),
        (_, EditorPanel::Activity) => activity_view(state, palette),
        (Some(snapshot), EditorPanel::Clip) => {
            if let Some(clip) = state.selected_clip() {
                tracks::clip_controls(clip, &snapshot.project, state, palette)
            } else {
                message(
                    "inspector-empty",
                    "Select a clip to edit it. Choose a track header to set the media destination.",
                    palette,
                )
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
        .child(
            if state.panel == EditorPanel::Clip
                && state.selected_clip().is_some_and(|clip| {
                    state.snapshot.as_ref().is_some_and(|snapshot| {
                        tracks::effective_clip_inspector_mode(clip, &snapshot.project, state)
                            == tracks::ClipInspectorMode::Timing
                    })
                })
            {
                text("Scroll for more controls ↓")
                    .w_full()
                    .px(10.0)
                    .h(18.0)
                    .font(type_::LABEL)
                    .color(palette.text_secondary)
            } else {
                el()
            },
        )
}

fn refresh_button(state: &State, palette: &Theme) -> El {
    button("refresh", "Refresh timeline", state.busy, palette)
        .h(24.0)
        .on_press(State::refresh)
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
            text("Session activity")
                .font(type_::SECTION)
                .color(palette.text_secondary),
        );
    if !state.refresh_required {
        list = list.child(refresh_button(state, palette));
    }
    if state.activity.is_empty() {
        list = list.child(message(
            "activity-empty",
            "No timeline changes observed yet.",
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
            let clips = project.clips.len();
            let tracks = project.tracks.len();
            format!(
                "{clips} clip{} · {tracks} track{} · {} × {} · {} fps",
                if clips == 1 { "" } else { "s" },
                if tracks == 1 { "" } else { "s" },
                project.settings.width,
                project.settings.height,
                project.settings.fps
            )
        })
        .unwrap_or_default();
    let gesture = state
        .clip_drag
        .as_ref()
        .and_then(|drag| drag.feedback())
        .or_else(|| state.gain_drag.as_ref().map(|drag| drag.feedback.as_str()));
    let status = if let Some(feedback) = gesture {
        feedback
    } else if state.busy {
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
            text(if gesture.is_some() {
                String::new()
            } else {
                details
            })
            .font(type_::LABEL)
            .color(palette.text_secondary),
        )
        .child(if state.refresh_required && state.snapshot.is_some() {
            refresh_button(state, palette)
        } else {
            text(status)
                .key("timeline-gesture-feedback")
                .truncate()
                .font(type_::LABEL)
                .color(palette.text_secondary)
        })
}

/// Describe the net change between observations, even when several agent edits
/// landed between polls. The backend does not attribute edits to a named user.
pub(super) fn synced_edit_summary(old: &ave::model::Project, new: &ave::model::Project) -> String {
    let mut details = Vec::new();
    if old.clips != new.clips {
        let mut remaining: std::collections::HashMap<_, _> =
            old.clips.iter().map(|clip| (clip.id, clip)).collect();
        let (mut added, mut updated) = (0, 0);
        for clip in &new.clips {
            match remaining.remove(&clip.id) {
                None => added += 1,
                Some(previous) if previous != clip => updated += 1,
                _ => {}
            }
        }
        for (count, verb) in [
            (added, "added"),
            (updated, "changed"),
            (remaining.len(), "removed"),
        ] {
            if count > 0 {
                let noun = if count == 1 { "clip" } else { "clips" };
                details.push(format!("{count} {noun} {verb}"));
            }
        }
    }
    for (changed, label) in [
        (old.tracks != new.tracks, "tracks changed"),
        (old.titles != new.titles, "titles changed"),
        (old.transitions != new.transitions, "transitions changed"),
        (old.settings != new.settings, "settings changed"),
    ] {
        if changed {
            details.push(label.to_owned());
        }
    }
    if details.is_empty() {
        "Timeline synced from another client".into()
    } else {
        format!("Another client · {}", details.join(", "))
    }
}

pub(super) fn edit_summary(edit: &TimelineEdit) -> String {
    match edit {
        TimelineEdit::AppendClip { .. } => "Imported media".into(),
        TimelineEdit::AppendClips { paths, track_id } => {
            format!("Added {} clips to track {track_id} · Undo", paths.len())
        }
        TimelineEdit::RelinkClip { clip_id, .. } => format!("Relinked clip {clip_id}"),
        TimelineEdit::SplitClip { clip_id, .. } => format!("Split clip {clip_id}"),
        TimelineEdit::RemoveClip { clip_id } => format!("Removed clip {clip_id}"),
        TimelineEdit::SetSettings { .. } => "Updated project settings".into(),
        TimelineEdit::Trim { clip_id, .. } | TimelineEdit::TrimEdge { clip_id, .. } => {
            format!("Trimmed clip {clip_id}")
        }
        TimelineEdit::Reorder { clip_id, .. } | TimelineEdit::MoveClip { clip_id, .. } => {
            format!("Moved clip {clip_id}")
        }
        TimelineEdit::SetClipAudio { clip_id, .. } => format!("Updated audio for clip {clip_id}"),
        TimelineEdit::SetTrackMute { track_id, .. } => format!("Updated mute for track {track_id}"),
        TimelineEdit::RemoveTrack { track_id } => format!("Removed track {track_id}"),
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
        TimelineEdit::Redo => "Redid the previous edit".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn inspector_toggle_restores_the_open_subpanel() {
        let mut state = State::new();
        state.show_panel(EditorPanel::Tracks);

        state.toggle_panel(EditorPanel::Clip, true);
        assert_eq!(state.inspector_open, Some(false));

        state.toggle_panel(EditorPanel::Clip, false);
        assert_eq!(state.inspector_open, Some(true));
        assert!(state.panel == EditorPanel::Tracks);
    }

    #[test]
    fn compact_long_project_header_keeps_critical_controls_in_window() {
        use ave::{model::Editor, rpc::TimelineSnapshot};
        let dir = std::env::temp_dir().join(format!(
            "ave-header-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("Extremely-long-project-name-to-check-header.ave.json");
        let mut editor = Editor::default();
        let project = editor.create(&path).unwrap();
        let mut state = State::new();
        state.snapshot = Some(TimelineSnapshot {
            project,
            path: Some(path),
            document_id: Some("test".into()),
            revision: "test-1".into(),
            can_undo: false,
            can_redo: false,
        });
        let mut rt = Runtime::new(state, view, (620.0, 480.0), Env::new(true, 1.0));
        rt.frame(0.0);
        for key in [
            "toggle-project",
            "toggle-settings",
            "toggle-transitions",
            "import-media",
            "add-video-track",
            "add-audio-track",
        ] {
            let (bounds, _) = rt.presented(key).unwrap_or_else(|| panic!("missing {key}"));
            assert!(
                bounds[0] >= 0.0 && bounds[0] + bounds[2] <= 620.0,
                "{key}: {bounds:?}"
            );
        }
        drop(rt);
        drop(editor);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn document_shortcuts_work_on_arrival_and_cancel_without_editing() {
        let mut rt = Runtime::new(State::new(), view, (620.0, 480.0), Env::new(true, 1.0));
        rt.frame(0.0);
        for (key, dialog) in [
            ('o', rune::FileDialogKind::Open),
            ('n', rune::FileDialogKind::Save),
        ] {
            rt.key(rune::KeyEvent {
                key: rune::Key::Command(key),
                mods: rune::Mods {
                    cmd: true,
                    ..Default::default()
                },
            });
            rt.frame(0.016);
            assert_eq!(rt.file_dialog().map(|request| request.0), Some(dialog));
            rt.resolve_file_dialog(None).unwrap();
            rt.frame(0.032);
            assert!(!rt.state.busy);
        }
    }

    #[test]
    fn welcome_keeps_new_open_and_manual_path_accessible_at_minimum_width() {
        let mut rt = Runtime::new(State::new(), view, (620.0, 480.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("welcome-workspace").is_some());
        assert!(rt.find("preview-panel").is_none());
        let (x, y) = rt.find("project-path-disclosure").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        assert!(rt.find("project-path").is_some());
        let (x, y) = rt.find("project-pick-open").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        assert_eq!(rt.file_dialog().unwrap().0, rune::FileDialogKind::Open);
        rt.resolve_file_dialog(None).unwrap();
        rt.frame(0.016);
        assert!(!rt.state.busy);
        assert!(rt.find("welcome-workspace").is_some());
    }
}
