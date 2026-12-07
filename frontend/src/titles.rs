//! Rune editor for timeline titles and solid title cards.

use std::str::FromStr;

use ave::model::Project;
use ave::rpc::TimelineEdit;
use ave::title::{Rgb, Title, TitleAlignment, TitleBackground, TitlePatch, TitleSpec, TitleWeight};
use rune::tok::{Theme, type_};
use rune::{Align, El, ScrollSpec, TextEdit, col, el, row, text, text_input};

use crate::{State, button, button_content};

#[derive(Default)]
pub(super) struct TitleEditor {
    pub(super) adding: bool,
    selected: Option<u64>,
    draft: TitleDraft,
}

impl TitleEditor {
    pub(super) fn is_selected(&self, id: u64) -> bool {
        self.selected == Some(id)
    }

    pub(super) fn reset(&mut self) {
        self.selected = None;
        self.draft = TitleDraft::default();
    }

    pub(super) fn sync(&mut self, previous: Option<&Project>, project: &Project, added: bool) {
        if added && let Some(title) = project.titles.last() {
            self.load(title);
            return;
        }
        let Some(id) = self.selected else {
            return;
        };
        let Some(title) = project.titles.iter().find(|title| title.id == id) else {
            self.reset();
            return;
        };
        let old = previous.and_then(|project| project.titles.iter().find(|title| title.id == id));
        if old != Some(title) {
            self.load(title);
        }
    }

    /// Preserve an unaffected draft; detach a conflicting dirty draft instead of overwriting
    /// another client's edit to the same title.
    pub(super) fn sync_after_refresh(
        &mut self,
        previous: Option<&Project>,
        project: &Project,
    ) -> bool {
        let Some(id) = self.selected else {
            return false;
        };
        let old = previous.and_then(|project| project.titles.iter().find(|title| title.id == id));
        let new = project.titles.iter().find(|title| title.id == id);
        if old == new {
            return false;
        }
        if let Some(old) = old
            && self.draft.spec().map_or(true, |draft| draft != old.spec)
        {
            self.selected = None;
            return true;
        }
        if let Some(new) = new {
            self.load(new);
        } else {
            self.reset();
        }
        false
    }

    fn load(&mut self, title: &Title) {
        self.selected = Some(title.id);
        self.draft = TitleDraft::from_spec(&title.spec);
    }
}

struct TitleDraft {
    text: TextEdit,
    start: TextEdit,
    duration: TextEdit,
    x: TextEdit,
    y: TextEdit,
    size: TextEdit,
    color: TextEdit,
    background: TextEdit,
    alignment: TitleAlignment,
    weight: TitleWeight,
    solid: bool,
}

impl Default for TitleDraft {
    fn default() -> Self {
        Self::from_spec(&TitleSpec::default())
    }
}

impl TitleDraft {
    fn from_spec(spec: &TitleSpec) -> Self {
        let (solid, background) = match spec.background {
            TitleBackground::Transparent => (false, "#000000".to_owned()),
            TitleBackground::Solid(rgb) => (true, rgb.to_string()),
        };
        Self {
            text: TextEdit::new(spec.text.clone()),
            start: TextEdit::new(spec.start_ms.to_string()),
            duration: TextEdit::new(spec.duration_ms.to_string()),
            x: TextEdit::new(spec.x_percent.to_string()),
            y: TextEdit::new(spec.y_percent.to_string()),
            size: TextEdit::new(spec.size_px.to_string()),
            color: TextEdit::new(spec.color.to_string()),
            background: TextEdit::new(background),
            alignment: spec.alignment,
            weight: spec.weight,
            solid,
        }
    }

    fn spec(&self) -> Result<TitleSpec, String> {
        let parse_color = |field: &TextEdit, name: &str| {
            field
                .text
                .trim()
                .parse::<Rgb>()
                .map_err(|_| format!("Enter {name} as #RRGGBB."))
        };
        let background = if self.solid {
            TitleBackground::Solid(parse_color(&self.background, "the background color")?)
        } else {
            TitleBackground::Transparent
        };
        Ok(TitleSpec {
            text: self.text.text.clone(),
            start_ms: number(&self.start, "Start")?,
            duration_ms: number(&self.duration, "Duration")?,
            x_percent: number(&self.x, "X position")?,
            y_percent: number(&self.y, "Y position")?,
            size_px: number(&self.size, "Size")?,
            color: parse_color(&self.color, "the text color")?,
            alignment: self.alignment,
            weight: self.weight,
            background,
        })
    }
}

fn number<T: FromStr>(field: &TextEdit, name: &str) -> Result<T, String> {
    field
        .text
        .trim()
        .parse()
        .map_err(|_| format!("{name} needs a whole number."))
}

impl State {
    fn new_title(&mut self) {
        if !self.busy && !self.refresh_required {
            self.notice = None;
            self.titles.reset();
            self.titles.draft.start = TextEdit::new(self.playhead_ms().to_string());
        }
    }

    pub(super) fn select_title(&mut self, id: u64) {
        if !self.busy
            && self.titles.selected != Some(id)
            && let Some(title) = self
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.project.titles.iter().find(|title| title.id == id))
        {
            self.notice = None;
            self.titles.load(title);
        }
    }

    fn save_title(&mut self) {
        if self.busy || self.refresh_required {
            return;
        }
        let title = match self.titles.draft.spec() {
            Ok(title) => title,
            Err(error) => {
                self.notice = Some(error);
                return;
            }
        };
        let edit = match self.titles.selected {
            Some(title_id) => TimelineEdit::EditTitle {
                title_id,
                changes: TitlePatch {
                    text: Some(title.text),
                    start_ms: Some(title.start_ms),
                    duration_ms: Some(title.duration_ms),
                    x_percent: Some(title.x_percent),
                    y_percent: Some(title.y_percent),
                    size_px: Some(title.size_px),
                    color: Some(title.color),
                    alignment: Some(title.alignment),
                    weight: Some(title.weight),
                    background: Some(title.background),
                },
            },
            None => TimelineEdit::AddTitle { title },
        };
        self.submit(edit);
    }

    fn remove_title(&mut self) {
        if let Some(title_id) = self.titles.selected {
            self.submit(TimelineEdit::RemoveTitle { title_id });
        }
    }

    fn cycle_title_alignment(&mut self) {
        let alignment = &mut self.titles.draft.alignment;
        *alignment = match alignment {
            TitleAlignment::Left => TitleAlignment::Center,
            TitleAlignment::Center => TitleAlignment::Right,
            TitleAlignment::Right => TitleAlignment::Left,
        };
    }

    fn toggle_title_weight(&mut self) {
        let weight = &mut self.titles.draft.weight;
        *weight = match weight {
            TitleWeight::Regular => TitleWeight::Semibold,
            TitleWeight::Semibold => TitleWeight::Regular,
        };
    }

    fn toggle_title_background(&mut self) {
        self.titles.draft.solid = !self.titles.draft.solid;
    }
}

pub(super) fn view(project: &Project, state: &State, palette: &Theme) -> El {
    let disabled = state.busy || state.refresh_required;
    let mut list = col()
        .key("title-list")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(6.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    for title in project.titles.iter().rev() {
        let id = title.id;
        let sample = title.spec.text.lines().next().unwrap_or_default();
        let label = sample.to_owned();
        list = list.child(
            button_content(format!("edit-title-{id}"), state.busy, palette)
                .label(format!("Edit title {id}: {sample}"))
                .w_full()
                .fill(if state.titles.selected == Some(id) {
                    palette.control_track
                } else {
                    palette.control_off
                })
                .child(
                    text(label)
                        .w_full()
                        .min_w(0.0)
                        .truncate_middle()
                        .font(type_::LABEL)
                        .color(palette.text),
                )
                .on_press(move |state: &mut State| state.select_title(id)),
        );
    }

    row()
        .key("titles-content")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(10.0)
        .child(
            col()
                .key("title-sidebar")
                .w(116.0)
                .h_full()
                .gap(10.0)
                .child(
                    button("new-title", "New title", disabled, palette)
                        .w_full()
                        .on_press(State::new_title),
                )
                .child(list),
        )
        .child(form(state, disabled, palette))
}

fn form(state: &State, disabled: bool, palette: &Theme) -> El {
    let draft = &state.titles.draft;
    let alignment = match draft.alignment {
        TitleAlignment::Left => "Left",
        TitleAlignment::Center => "Center",
        TitleAlignment::Right => "Right",
    };
    let weight = match draft.weight {
        TitleWeight::Regular => "Regular",
        TitleWeight::Semibold => "Semibold",
    };
    let mode = if draft.solid { "Solid" } else { "Transparent" };
    let label = if state.titles.selected.is_some() {
        "Save title"
    } else {
        "Add title"
    };

    let mut actions = row()
        .key("title-actions")
        .w_full()
        .justify_between()
        .gap(8.0)
        .child(button("save-title", label, disabled, palette).on_press(State::save_title));
    if state.titles.selected.is_some() {
        actions = actions.child(
            button("remove-title", "Remove", disabled, palette)
                .label("Remove title")
                .on_press(State::remove_title),
        );
    }

    let field = |key, label, edit, access| input(key, label, edit, access, disabled, palette);

    col()
        .key("title-form")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .gap(8.0)
        .child(
            col()
                .key("title-fields")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .gap(2.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(field("title-text", "Text", &draft.text, |draft| &mut draft.text).w_full())
                .child(
                    row()
                        .key("title-timing")
                        .w_full()
                        .gap(8.0)
                        .child(field("title-start", "Start (ms)", &draft.start, |draft| {
                            &mut draft.start
                        }))
                        .child(field(
                            "title-duration",
                            "Duration (ms)",
                            &draft.duration,
                            |draft| &mut draft.duration,
                        )),
                )
                .child(
                    row()
                        .key("title-position")
                        .w_full()
                        .gap(8.0)
                        .child(field("title-x", "X position (%)", &draft.x, |draft| {
                            &mut draft.x
                        }))
                        .child(field("title-y", "Y position (%)", &draft.y, |draft| {
                            &mut draft.y
                        }))
                        .child(field("title-size", "Size (px)", &draft.size, |draft| {
                            &mut draft.size
                        })),
                )
                .child(
                    row()
                        .key("title-colors")
                        .w_full()
                        .gap(8.0)
                        .child(
                            row()
                                .grow(1.0)
                                .min_w(0.0)
                                .items_center()
                                .gap(5.0)
                                .child(swatch("text-color-swatch", &draft.color.text, palette))
                                .child(field("title-color", "Text color", &draft.color, |draft| {
                                    &mut draft.color
                                })),
                        )
                        .child(
                            row()
                                .grow(1.0)
                                .min_w(0.0)
                                .items_center()
                                .gap(5.0)
                                .child(swatch(
                                    "background-color-swatch",
                                    if draft.solid {
                                        &draft.background.text
                                    } else {
                                        ""
                                    },
                                    palette,
                                ))
                                .child(input(
                                    "title-background-color",
                                    "Background color",
                                    &draft.background,
                                    |draft| &mut draft.background,
                                    disabled || !draft.solid,
                                    palette,
                                )),
                        ),
                )
                .child(
                    row()
                        .key("title-style")
                        .w_full()
                        .gap(8.0)
                        .child(choice(
                            "title-alignment",
                            "Alignment",
                            alignment,
                            State::cycle_title_alignment,
                            disabled,
                            palette,
                        ))
                        .child(choice(
                            "title-weight",
                            "Weight",
                            weight,
                            State::toggle_title_weight,
                            disabled,
                            palette,
                        ))
                        .child(choice(
                            "title-background",
                            "Background",
                            mode,
                            State::toggle_title_background,
                            disabled,
                            palette,
                        )),
                )
                .child(
                    text("Render preview to see the saved title.")
                        .font(type_::LABEL)
                        .color(palette.text_secondary),
                ),
        )
        .child(
            col()
                .key("title-action-footer")
                .w_full()
                .padding(8.0)
                .fill(palette.card)
                .border_sides([1.0, 0.0, 0.0, 0.0], palette.separator)
                .child(actions),
        )
}

fn swatch(key: &str, value: &str, palette: &Theme) -> El {
    let parsed = Rgb::from_str(value)
        .ok()
        .and_then(|_| rune::color::hex(value));
    el().key(key)
        .size(24.0, 24.0)
        .shrink_by(0.0)
        .radius(4.0)
        .fill(parsed.unwrap_or(palette.bg))
        .border(1.0, palette.text_secondary)
        .label(if parsed.is_some() {
            format!("Color {value}")
        } else {
            "No valid color or transparent".into()
        })
        .help(if parsed.is_some() {
            value.to_owned()
        } else {
            "Transparent or invalid color".into()
        })
}

fn input(
    key: &str,
    label: &str,
    edit: &TextEdit,
    access: fn(&mut TitleDraft) -> &mut TextEdit,
    disabled: bool,
    palette: &Theme,
) -> El {
    let mut control = text_input(edit, type_::BODY)
        .key(key)
        .label(label)
        .disabled(disabled)
        .read_only(disabled)
        .w_full()
        .px(10.0)
        .radius(6.0)
        .fill(palette.bg)
        .border(1.0, palette.card_border)
        .color(palette.text)
        .caret(palette.text, palette.text.alpha(0.25))
        .focus_ring(2.0, 2.0, palette.text_secondary)
        .on_edit(move |state: &mut State| access(&mut state.titles.draft));
    if key == "title-text" {
        control = control
            .h(44.0)
            .align_y(Align::Start)
            .on_submit(|state: &mut State, _| {
                state.titles.draft.text.insert("\n");
            });
    } else {
        control = control.single_line().h(34.0).align_y(Align::Center);
    }
    col()
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(text(label).font(type_::LABEL).color(palette.text_secondary))
        .child(control)
}

fn choice(
    key: &str,
    label: &str,
    value: &str,
    action: fn(&mut State),
    disabled: bool,
    palette: &Theme,
) -> El {
    col()
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(text(label).font(type_::LABEL).color(palette.text_secondary))
        .child(
            button(key, value, disabled, palette)
                .label(format!("{label}: {value}"))
                .w_full()
                .on_press(action),
        )
}

#[cfg(test)]
mod sync_tests {
    use super::*;
    use ave::model::{Editor, TrackKind};

    #[test]
    fn title_draft_only_detaches_when_the_same_title_changes() {
        let root = std::env::temp_dir().join(format!(
            "ave-title-sync-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let mut editor = Editor::default();
        editor.create(&root.join("project.json")).unwrap();
        let before = editor
            .add_title(TitleSpec {
                text: "Original title".into(),
                ..Default::default()
            })
            .unwrap();
        let mut draft = TitleEditor::default();
        draft.load(&before.titles[0]);
        draft.draft.text = TextEdit::new("Local draft");
        let unrelated = editor.add_track(TrackKind::Audio).unwrap();
        assert!(!draft.sync_after_refresh(Some(&before), &unrelated));
        assert_eq!(draft.selected, Some(1));
        assert_eq!(draft.draft.text.text, "Local draft");
        let conflicting = editor
            .edit_title(
                1,
                TitlePatch {
                    text: Some("External edit".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(draft.sync_after_refresh(Some(&unrelated), &conflicting));
        assert_eq!(draft.selected, None);
        assert_eq!(draft.draft.text.text, "Local draft");
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }
}
