//! Project lifecycle controls. The backend owns all project writes.
use std::path::PathBuf;

use rune::tok::{Theme, type_};
use rune::{El, FileDialogOptions, ScrollSpec, Tx, col, row, text, text_input};

use crate::{State, button, message};

#[derive(Clone, Copy)]
enum Action {
    New,
    Open,
    SaveAs,
}

impl State {
    pub(super) fn document_shortcut(&mut self, key: &rune::KeyEvent, tx: &mut Tx) -> bool {
        if !key.mods.cmd
            || key.mods.alt
            || (cfg!(target_os = "macos") && key.mods.ctrl)
            || (!cfg!(target_os = "macos") && key.mods.logo)
            || self.importer.open
        {
            return false;
        }
        let action = if !key.mods.shift && key.is_command('o') {
            Action::Open
        } else if !key.mods.shift && key.is_command('n') {
            Action::New
        } else if key.mods.shift && key.is_command('s') && self.snapshot.is_some() {
            Action::SaveAs
        } else {
            return false;
        };
        if !tx.key_repeat() {
            self.pick_document(action, tx);
        }
        true
    }

    fn document_action(&mut self, action: Action) {
        let path = PathBuf::from(&self.document_path.text);
        self.document_action_path(action, path);
    }

    fn document_action_path(&mut self, action: Action, path: PathBuf) {
        if self.busy
            || self.document_dialog_open
            || self.media_dialog_open
            || self.export.choosing()
            || (self.refresh_required && self.snapshot.is_some())
        {
            return;
        }
        if !path.is_absolute() {
            self.notice = Some("Enter an absolute project file path.".into());
            return;
        }
        if matches!(action, Action::SaveAs) && (self.snapshot.is_none() || self.refresh_required) {
            return;
        }
        let revision = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.revision.clone());
        self.busy = true;
        self.automatic_sync = false;
        self.document_operation = true;
        self.preview.pause();
        self.notice = None;
        self.pending.request(
            (self.client.clone(), action, path, revision),
            |(client, action, path, revision)| {
                let revision = match revision {
                    Some(revision) => revision,
                    None => {
                        let info = client.session_info()?;
                        if info.project.is_some() {
                            return Err(ave::rpc::ClientError::Server {
                                code: -32005,
                                message: "A project was opened by another client. Refresh before switching.".into(),
                            });
                        }
                        info.revision
                    },
                };
                match action {
                    Action::New => client.activate_project(&path, true, Some(&revision)),
                    Action::Open => client.activate_project(&path, false, Some(&revision)),
                    Action::SaveAs => client.save_as(&path, Some(&revision)),
                }
                .map(Some)
            },
        );
    }
    fn close_document(&mut self) {
        if self.busy
            || self.refresh_required
            || self.document_dialog_open
            || self.media_dialog_open
            || self.export.choosing()
        {
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        self.busy = true;
        self.automatic_sync = false;
        self.document_operation = true;
        self.preview.pause();
        self.notice = None;
        self.pending.request(
            (self.client.clone(), snapshot.revision.clone()),
            |(client, revision)| client.close_project(Some(&revision)).map(|_| None),
        );
    }

    fn pick_document(&mut self, action: Action, tx: &mut Tx) {
        if self.busy
            || self.document_dialog_open
            || self.media_dialog_open
            || self.export.choosing()
            || (self.refresh_required && self.snapshot.is_some())
        {
            return;
        }
        let revision = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.revision.clone());
        let directory = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.path.as_ref())
            .and_then(|path| path.parent())
            .map(std::path::Path::to_owned)
            .or_else(|| {
                std::env::home_dir().map(|home| {
                    let documents = home.join("Documents");
                    if documents.is_dir() { documents } else { home }
                })
            });
        let (title, file_name) = match action {
            Action::New => ("New AVE project", Some("Untitled.ave.json".into())),
            Action::Open => ("Open AVE project", None),
            Action::SaveAs => (
                "Save AVE project as a new copy",
                Some("Copy.ave.json".into()),
            ),
        };
        let options = FileDialogOptions {
            title: title.into(),
            directory,
            file_name,
            ..Default::default()
        }
        .filter("AVE project", &["json"]);
        self.document_dialog_open = true;
        let answer = move |state: &mut State, result: rune::FileDialogResult, _: &mut Tx| {
            state.document_dialog_open = false;
            match result {
                Ok(Some(path)) => {
                    if state.snapshot.as_ref().map(|snapshot| &snapshot.revision)
                        != revision.as_ref()
                    {
                        state.notice = Some(
                            "The project changed while the picker was open. Choose again.".into(),
                        );
                        return;
                    }
                    state.document_path = rune::TextEdit::new(path.to_string_lossy().into_owned());
                    state.document_action_path(action, path);
                }
                Ok(None) => {}
                Err(error) => {
                    state.document_advanced = true;
                    if state.snapshot.is_some() {
                        state.show_panel(crate::EditorPanel::Project);
                    }
                    state.notice = Some(format!(
                        "File picker unavailable: {error}. Enter the absolute path below."
                    ))
                }
            }
        };
        match action {
            Action::Open => tx.open_file(options, answer),
            Action::New | Action::SaveAs => tx.save_file(options, answer),
        }
    }
}

pub(super) fn view(state: &State, palette: &Theme) -> El {
    let active = state
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.path.as_ref());
    let active_path = active.map_or_else(
        || "Project path unavailable".to_owned(),
        |path| path.display().to_string(),
    );
    let blocked = state.busy
        || state.document_dialog_open
        || state.media_dialog_open
        || state.export.choosing()
        || (state.refresh_required && state.snapshot.is_some());
    let save_blocked = blocked || state.refresh_required || state.snapshot.is_none();
    let mut panel = col()
        .gap(10.0)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default());
    if state.snapshot.is_some() {
        panel = panel
            .child(
                text("Active project")
                    .font(type_::SECTION)
                    .color(palette.text),
            )
            .child(message("active-project-path", &active_path, palette))
            .child(message(
                "project-autosave",
                "Edits are saved automatically. Save As creates a new copy and keeps the original.",
                palette,
            ));
    }
    panel = panel
        .child(
            row()
                .gap(6.0)
                .child(
                    crate::importer::add_button(
                        "project-pick-new",
                        "New project…",
                        blocked,
                        palette,
                    )
                    .help("New project (Cmd/Ctrl+N)")
                    .on_press_tx(|state: &mut State, tx| state.pick_document(Action::New, tx)),
                )
                .child(
                    button("project-pick-open", "Open project…", blocked, palette)
                        .help("Open project (Cmd/Ctrl+O)")
                        .on_press_tx(|state: &mut State, tx| state.pick_document(Action::Open, tx)),
                )
                .child(if state.snapshot.is_some() {
                    button("project-pick-save-as", "Save As…", save_blocked, palette)
                        .help("Save As (Cmd/Ctrl+Shift+S)")
                        .on_press_tx(|state: &mut State, tx| {
                            state.pick_document(Action::SaveAs, tx)
                        })
                } else {
                    rune::el()
                }),
        )
        .child(if state.snapshot.is_some() {
            button("project-close", "Close project", save_blocked, palette)
                .w_full()
                .help(
                    "Close the saved document and release its lock. Source files remain untouched.",
                )
                .on_press(State::close_document)
        } else {
            rune::el()
        });
    panel = panel.child(
        text("Recent projects")
            .font(type_::SECTION)
            .color(palette.text),
    );
    if let Some(error) = &state.recent_error {
        panel = panel.child(message("recent-project-warning", error, palette));
    }
    if state.recent_projects.paths().is_empty() {
        panel = panel.child(message(
            "recent-project-empty",
            "No recently opened projects.",
            palette,
        ));
    }
    for (index, path) in state.recent_projects.paths().iter().enumerate() {
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        let label = path.display().to_string();
        let current = active.is_some_and(|p| p == path);
        let path = path.clone();
        panel = panel.child(
            crate::button_content(
                format!("recent-project-{index}"),
                blocked || current,
                palette,
            )
            .w_full()
            .h(48.0)
            .child(
                col()
                    .w_full()
                    .gap(3.0)
                    .child(
                        text(if current {
                            format!("{name} · Current")
                        } else {
                            name.into_owned()
                        })
                        .font(type_::LABEL)
                        .color(palette.text)
                        .truncate(),
                    )
                    .child(
                        text(
                            path.parent()
                                .map_or_else(String::new, |parent| parent.display().to_string()),
                        )
                        .font(type_::LABEL)
                        .color(palette.text_secondary)
                        .truncate(),
                    ),
            )
            .label(format!("Open recent project {label}"))
            .help(label)
            .on_press(move |state: &mut State| {
                state.document_action_path(Action::Open, path.clone())
            }),
        );
    }
    panel = panel.child(
        button(
            "project-path-disclosure",
            if state.document_advanced {
                "Hide manual path ▾"
            } else {
                "Enter path manually ▸"
            },
            blocked,
            palette,
        )
        .h(30.0)
        .expanded(state.document_advanced)
        .on_press(|s: &mut State| s.document_advanced = !s.document_advanced),
    );
    if state.document_advanced {
        panel = panel
            .child(
                text("Or enter an absolute path")
                    .font(type_::LABEL)
                    .color(palette.text_secondary),
            )
            .child(
                text_input(&state.document_path, type_::BODY)
                    .key("project-path")
                    .label("Project file path")
                    .single_line()
                    .h(36.0)
                    .w_full()
                    .px(10.0)
                    .radius(6.0)
                    .fill(palette.bg)
                    .border(1.0, palette.card_border)
                    .color(palette.text)
                    .caret(palette.text, palette.text.alpha(0.25))
                    .focus_ring(2.0, 2.0, palette.text_secondary)
                    .disabled(blocked)
                    .read_only(blocked)
                    .on_edit(|state: &mut State| &mut state.document_path),
            )
            .child(
                row()
                    .gap(6.0)
                    .child(
                        button("project-new", "New at path", blocked, palette)
                            .on_press(|state: &mut State| state.document_action(Action::New)),
                    )
                    .child(
                        button("project-open", "Open path", blocked, palette)
                            .on_press(|state: &mut State| state.document_action(Action::Open)),
                    )
                    .child(if state.snapshot.is_some() {
                        button("project-save-as", "Save As path", save_blocked, palette)
                            .on_press(|state: &mut State| state.document_action(Action::SaveAs))
                    } else {
                        rune::el()
                    }),
            );
    }
    panel
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Cx, Env, Runtime};

    #[test]
    fn project_picker_cancellation_preserves_path_and_never_submits() {
        fn view(state: &State, _: &mut Cx<State>) -> El {
            super::view(state, &rune::tok::theme(true))
        }
        let mut state = State::new();
        state.document_path = rune::TextEdit::new("/existing/path.ave.json");
        let mut rt = Runtime::new(state, view, (620.0, 480.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("project-pick-new").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        let (kind, options) = rt.file_dialog().expect("save dialog");
        assert_eq!(kind, rune::FileDialogKind::Save);
        assert_eq!(options.file_name.as_deref(), Some("Untitled.ave.json"));
        assert!(rt.state.document_dialog_open);
        rt.resolve_file_dialog(None).unwrap();
        rt.frame(0.016);
        assert!(!rt.state.document_dialog_open);
        assert!(!rt.state.busy);
        assert_eq!(rt.state.document_path.text, "/existing/path.ave.json");
        let (x, y) = rt.find("project-pick-open").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        assert_eq!(rt.file_dialog().unwrap().0, rune::FileDialogKind::Open);
        rt.resolve_file_dialog(None).unwrap();
        rt.frame(0.016);
        assert!(!rt.state.busy);
    }
}
