//! Rune controls for clip transitions.

use ave::model::{Clip, Project};
use ave::rpc::TimelineEdit;
use ave::transition::{Transition, TransitionKind};
use rune::tok::{Theme, type_};
use rune::{Align, El, ScrollSpec, TextEdit, col, row, text, text_input};

use crate::{State, button, button_content, message};

#[derive(Default)]
pub(super) struct TransitionEditor {
    pub(super) adding: bool,
    selected: Option<u64>,
    draft: TransitionDraft,
}

impl TransitionEditor {
    pub(super) fn sync(&mut self, previous: Option<&Project>, project: &Project, added: bool) {
        if added && let Some(transition) = project.transitions.last() {
            self.load(transition);
            return;
        }
        let Some(id) = self.selected else {
            return;
        };
        let Some(transition) = by_id(project, id) else {
            self.reset();
            return;
        };
        if previous
            .and_then(|project| by_id(project, id))
            .is_none_or(|old| {
                old.kind != transition.kind || old.duration_ms != transition.duration_ms
            })
        {
            self.load(transition);
        }
    }

    pub(super) fn detach_after_refresh(&mut self, previous: Option<&Project>) -> bool {
        if let Some(id) = self.selected.take()
            && previous
                .and_then(|project| by_id(project, id))
                .is_some_and(|old| {
                    self.draft.duration.text.trim().parse::<u64>() == Ok(old.duration_ms)
                })
        {
            self.draft = TransitionDraft::default();
        }
        let had_clip_ids = !self.draft.from.text.is_empty() || !self.draft.to.text.is_empty();
        self.draft.from = TextEdit::default();
        self.draft.to = TextEdit::default();
        had_clip_ids
    }

    fn reset(&mut self) {
        self.selected = None;
        self.draft = TransitionDraft::default();
    }

    fn load(&mut self, transition: &Transition) {
        self.selected = Some(transition.id);
        let (kind, from, to) = match transition.kind {
            TransitionKind::CrossDissolve {
                from_clip_id,
                to_clip_id,
            } => (Choice::CrossDissolve, from_clip_id, Some(to_clip_id)),
            TransitionKind::FadeIn { clip_id } => (Choice::FadeIn, clip_id, None),
            TransitionKind::FadeOut { clip_id } => (Choice::FadeOut, clip_id, None),
        };
        self.draft = TransitionDraft {
            kind,
            from: TextEdit::new(from.to_string()),
            to: TextEdit::new(to.map_or_else(String::new, |id| id.to_string())),
            duration: TextEdit::new(transition.duration_ms.to_string()),
        };
    }
}

struct TransitionDraft {
    kind: Choice,
    from: TextEdit,
    to: TextEdit,
    duration: TextEdit,
}

impl Default for TransitionDraft {
    fn default() -> Self {
        Self {
            kind: Choice::CrossDissolve,
            from: TextEdit::default(),
            to: TextEdit::default(),
            duration: TextEdit::new("400"),
        }
    }
}

impl TransitionDraft {
    fn kind(&self) -> Option<TransitionKind> {
        let clip_id = self.from.text.trim().parse().ok()?;
        Some(match self.kind {
            Choice::CrossDissolve => TransitionKind::CrossDissolve {
                from_clip_id: clip_id,
                to_clip_id: self.to.text.trim().parse().ok()?,
            },
            Choice::FadeIn => TransitionKind::FadeIn { clip_id },
            Choice::FadeOut => TransitionKind::FadeOut { clip_id },
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    CrossDissolve,
    FadeIn,
    FadeOut,
}

fn by_id(project: &Project, id: u64) -> Option<&Transition> {
    project
        .transitions
        .iter()
        .find(|transition| transition.id == id)
}

impl State {
    fn new_transition(&mut self) {
        if !self.busy && !self.refresh_required {
            self.notice = None;
            self.transitions.reset();
        }
    }

    fn select_transition(&mut self, id: u64) {
        if !self.busy
            && self.transitions.selected != Some(id)
            && let Some(transition) = self
                .snapshot
                .as_ref()
                .and_then(|snapshot| by_id(&snapshot.project, id))
        {
            self.notice = None;
            self.transitions.load(transition);
        }
    }

    fn save_transition(&mut self) {
        if self.busy || self.refresh_required {
            return;
        }
        let Ok(duration_ms) = self.transitions.draft.duration.text.trim().parse() else {
            self.notice = Some("Enter a duration in whole milliseconds.".into());
            return;
        };
        let edit = if let Some(transition_id) = self.transitions.selected {
            TimelineEdit::ResizeTransition {
                transition_id,
                duration_ms,
            }
        } else if let Some(kind) = self.transitions.draft.kind() {
            TimelineEdit::AddTransition { kind, duration_ms }
        } else {
            self.notice = Some("Enter the clip IDs shown below.".into());
            return;
        };
        self.submit(edit);
    }

    fn remove_transition(&mut self) {
        if let Some(transition_id) = self.transitions.selected {
            self.submit(TimelineEdit::RemoveTransition { transition_id });
        }
    }
}

pub(super) fn view(project: &Project, state: &State, palette: &Theme) -> El {
    let disabled = state.busy || state.refresh_required;
    let mut list = col()
        .key("transition-list")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(6.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    if project.transitions.is_empty() {
        list = list.child(message("empty-transitions", "No transitions yet.", palette));
    }
    for transition in &project.transitions {
        let id = transition.id;
        let name = kind_name(transition.kind);
        let timing = format!(
            "{} ms · {} ms long",
            transition.start_ms, transition.duration_ms
        );
        list = list.child(
            button_content(format!("edit-transition-{id}"), state.busy, palette)
                .label(format!("Edit transition {id}, {name}, {timing}"))
                .w_full()
                .h(54.0)
                .fill(if state.transitions.selected == Some(id) {
                    palette.control_track
                } else {
                    palette.control_off
                })
                .child(
                    col()
                        .w_full()
                        .min_w(0.0)
                        .gap(3.0)
                        .child(
                            text(format!("#{id} {name}"))
                                .w_full()
                                .truncate()
                                .font(type_::LABEL)
                                .color(palette.text),
                        )
                        .child(
                            text(timing)
                                .w_full()
                                .truncate()
                                .font(type_::LABEL)
                                .color(palette.text_secondary),
                        ),
                )
                .on_press(move |state: &mut State| state.select_transition(id)),
        );
    }

    row()
        .key("transitions-content")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(10.0)
        .child(
            col()
                .key("transition-sidebar")
                .w(120.0)
                .h_full()
                .gap(10.0)
                .child(
                    button("new-transition", "New transition", disabled, palette)
                        .w_full()
                        .on_press(State::new_transition),
                )
                .child(list),
        )
        .child(form(project, state, disabled, palette))
}

fn form(project: &Project, state: &State, disabled: bool, palette: &Theme) -> El {
    let editor = &state.transitions;
    let selected = editor.selected.and_then(|id| by_id(project, id));
    let mut fields = col()
        .key("transition-form")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .gap(10.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    if let Some(transition) = selected {
        let binding = match transition.kind {
            TransitionKind::CrossDissolve {
                from_clip_id,
                to_clip_id,
            } => {
                format!("Clips #{from_clip_id} → #{to_clip_id}")
            }
            TransitionKind::FadeIn { clip_id } | TransitionKind::FadeOut { clip_id } => {
                format!("Clip #{clip_id}")
            }
        };
        fields = fields
            .child(message(
                "transition-selected",
                kind_name(transition.kind),
                palette,
            ))
            .child(message("transition-binding", &binding, palette))
            .child(message(
                "transition-start",
                &format!("Starts at {} ms", transition.start_ms),
                palette,
            ));
    } else {
        fields = fields.child(new_fields(&editor.draft, disabled, palette));
    }

    let label = if selected.is_some() {
        "Save duration"
    } else {
        "Add transition"
    };
    let mut actions = row()
        .key("transition-actions")
        .w_full()
        .gap(8.0)
        .justify_between()
        .child(
            button("save-transition", label, disabled, palette).on_press(State::save_transition),
        );
    if selected.is_some() {
        actions = actions.child(
            button("remove-transition", "Remove", disabled, palette)
                .label("Remove transition")
                .on_press(State::remove_transition),
        );
    }
    fields = fields
        .child(
            field(
                "transition-duration",
                "Duration (ms)",
                &editor.draft.duration,
                |draft| &mut draft.duration,
                disabled,
                palette,
            )
            .grow(0.0),
        )
        .child(actions);
    if selected.is_none() {
        fields = fields.child(clip_ids(&project.clips, palette));
    }
    fields
}

fn new_fields(draft: &TransitionDraft, disabled: bool, palette: &Theme) -> El {
    let mut choices = row().key("transition-kinds").w_full().gap(6.0);
    for (kind, key, label) in [
        (
            Choice::CrossDissolve,
            "transition-cross-dissolve",
            "Cross-dissolve",
        ),
        (Choice::FadeIn, "transition-fade-in", "Fade in"),
        (Choice::FadeOut, "transition-fade-out", "Fade out"),
    ] {
        let selected = !disabled && draft.kind == kind;
        choices = choices.child(
            button(key, label, disabled, palette)
                .label(if selected {
                    format!("{label}, selected")
                } else {
                    label.into()
                })
                .px(8.0)
                .grow(1.0)
                .fill(if selected {
                    palette.control_track
                } else {
                    palette.control_off
                })
                .on_press(move |state: &mut State| state.transitions.draft.kind = kind),
        );
    }
    let cross = draft.kind == Choice::CrossDissolve;
    let mut clips = row()
        .key("transition-clip-inputs")
        .w_full()
        .gap(8.0)
        .child(field(
            "transition-from-clip",
            if cross { "Outgoing clip ID" } else { "Clip ID" },
            &draft.from,
            |draft| &mut draft.from,
            disabled,
            palette,
        ));
    if cross {
        clips = clips.child(field(
            "transition-to-clip",
            "Incoming clip ID",
            &draft.to,
            |draft| &mut draft.to,
            disabled,
            palette,
        ));
    }
    let hint = if cross {
        "Choose adjacent clips on one track. Leave source media after the outgoing trim and before the incoming trim."
    } else {
        "Fades fit inside one clip. Video fades through black and audio through silence."
    };
    col()
        .key("new-transition-fields")
        .w_full()
        .gap(10.0)
        .child(choices)
        .child(clips)
        .child(message("transition-rule", hint, palette))
}

fn field(
    key: &str,
    label: &str,
    edit: &TextEdit,
    access: fn(&mut TransitionDraft) -> &mut TextEdit,
    disabled: bool,
    palette: &Theme,
) -> El {
    col()
        .key(format!("{key}-field"))
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(text(label).font(type_::LABEL).color(palette.text_secondary))
        .child(
            text_input(edit, type_::BODY)
                .key(key)
                .label(label)
                .single_line()
                .disabled(disabled)
                .read_only(disabled)
                .w_full()
                .h(34.0)
                .px(10.0)
                .align_y(Align::Center)
                .radius(6.0)
                .fill(palette.bg)
                .border(1.0, palette.card_border)
                .color(palette.text)
                .caret(palette.text, palette.text.alpha(0.25))
                .focus_ring(2.0, 2.0, palette.text_secondary)
                .on_edit(move |state: &mut State| access(&mut state.transitions.draft)),
        )
}

fn clip_ids(clips: &[Clip], palette: &Theme) -> El {
    if clips.is_empty() {
        return message(
            "transition-empty-clips",
            "Add a clip to the timeline first.",
            palette,
        );
    }
    let mut section = col()
        .key("transition-available-clips")
        .w_full()
        .gap(4.0)
        .child(
            text("Timeline clips")
                .font(type_::LABEL)
                .color(palette.text),
        );
    for clip in clips {
        let name = clip
            .path
            .file_name()
            .unwrap_or(clip.path.as_os_str())
            .to_string_lossy();
        section = section.child(
            row()
                .key(format!("transition-available-clip-{}", clip.id))
                .w_full()
                .gap(8.0)
                .child(
                    text(format!("#{} · Track {} · {name}", clip.id, clip.track_id))
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate_middle()
                        .font(type_::LABEL)
                        .color(palette.text_secondary),
                )
                .child(
                    text(format!(
                        "{}–{} ms",
                        clip.start_ms,
                        clip.start_ms.saturating_add(clip.duration_ms)
                    ))
                    .font(type_::LABEL)
                    .color(palette.text_secondary),
                ),
        );
    }
    section
}

fn kind_name(kind: TransitionKind) -> &'static str {
    match kind {
        TransitionKind::CrossDissolve { .. } => "Cross-dissolve",
        TransitionKind::FadeIn { .. } => "Fade in",
        TransitionKind::FadeOut { .. } => "Fade out",
    }
}
