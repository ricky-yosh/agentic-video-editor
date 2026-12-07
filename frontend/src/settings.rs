//! Rune controls for the active project's render defaults.

use ave::rpc::TimelineEdit;
use ave::settings::{RenderSettings, SettingsPatch};
use rune::tok::{Theme, type_};
use rune::{Align, El, TextEdit, col, row, text, text_input};

use crate::{State, button, message};

pub(super) struct SettingsEditor {
    pub(super) saving: bool,
    current: RenderSettings,
    width: TextEdit,
    height: TextEdit,
    fps: TextEdit,
    review: bool,
}

impl Default for SettingsEditor {
    fn default() -> Self {
        let current = RenderSettings::default();
        Self {
            saving: false,
            current,
            width: edit(current.width),
            height: edit(current.height),
            fps: edit(current.fps),
            review: false,
        }
    }
}

impl SettingsEditor {
    pub(super) fn load(&mut self, current: RenderSettings) {
        self.current = current;
        self.width = edit(current.width);
        self.height = edit(current.height);
        self.fps = edit(current.fps);
        self.review = false;
    }

    pub(super) fn sync(&mut self, current: RenderSettings) {
        let previous = self.current;
        if previous == current {
            return;
        }
        rebase_field(&mut self.width, previous.width, current.width);
        rebase_field(&mut self.height, previous.height, current.height);
        rebase_field(&mut self.fps, previous.fps, current.fps);
        self.current = current;
        self.review &= self.is_dirty();
    }

    pub(super) fn review_draft(&mut self) {
        self.review = self.is_dirty();
    }

    fn is_dirty(&self) -> bool {
        value(&self.width) != Some(self.current.width)
            || value(&self.height) != Some(self.current.height)
            || value(&self.fps) != Some(self.current.fps)
    }

    fn patch(&self) -> Result<SettingsPatch, String> {
        let integer = |field: &TextEdit, label: &str| {
            value(field).ok_or_else(|| format!("Enter a whole number for {label}."))
        };
        let width = integer(&self.width, "width")?;
        let height = integer(&self.height, "height")?;
        let fps = integer(&self.fps, "frame rate")?;
        RenderSettings { width, height, fps }
            .validate()
            .map_err(|error| error.to_string())?;
        Ok(SettingsPatch {
            width: (width != self.current.width).then_some(width),
            height: (height != self.current.height).then_some(height),
            fps: (fps != self.current.fps).then_some(fps),
        })
    }
}

fn rebase_field(field: &mut TextEdit, previous: u32, current: u32) {
    if previous != current && value(field) == Some(previous) {
        *field = edit(current);
    }
}

fn edit(value: u32) -> TextEdit {
    TextEdit::new(value.to_string())
}

fn value(field: &TextEdit) -> Option<u32> {
    field.text.trim().parse().ok()
}

impl State {
    fn draft_1080p60(&mut self) {
        self.settings.width = edit(1920);
        self.settings.height = edit(1080);
        self.settings.fps = edit(60);
        self.notice = None;
    }

    fn reset_settings(&mut self) {
        self.settings.load(self.settings.current);
        self.notice = None;
    }

    fn save_settings(&mut self) {
        if self.busy || self.refresh_required || !self.settings.is_dirty() {
            return;
        }
        let Ok(settings) = self.settings.patch() else {
            return;
        };
        self.submit(TimelineEdit::SetSettings { settings });
    }
}

pub(super) fn view(state: &State, palette: &Theme) -> El {
    let editor = &state.settings;
    let disabled = state.busy || state.refresh_required;
    let dirty = editor.is_dirty();
    let validation = editor.patch().err();
    let current = editor.current;
    let saved = format!(
        "Current project · {} × {} at {} fps",
        current.width, current.height, current.fps
    );
    col()
        .key("settings-content")
        .w_full()
        .gap(16.0)
        .child(message("current-settings", &saved, palette))
        .child(
            text(validation.as_deref().unwrap_or(if editor.review {
                "The timeline changed. Review your settings before applying."
            } else if dirty {
                "Unapplied changes"
            } else {
                "Settings are up to date"
            }))
            .key("settings-draft-status")
            .role("status")
            .font(type_::BODY)
            .color(palette.text_secondary),
        )
        .child(
            row()
                .w_full()
                .gap(10.0)
                .child(field(
                    "settings-width",
                    "Width (px)",
                    &editor.width,
                    |editor| &mut editor.width,
                    disabled,
                    palette,
                ))
                .child(field(
                    "settings-height",
                    "Height (px)",
                    &editor.height,
                    |editor| &mut editor.height,
                    disabled,
                    palette,
                ))
                .child(field(
                    "settings-fps",
                    "Frame rate (fps)",
                    &editor.fps,
                    |editor| &mut editor.fps,
                    disabled,
                    palette,
                )),
        )
        .child(
            row()
                .gap(10.0)
                .child(
                    button("preset-1080p60", "1920 × 1080 · 60 fps", disabled, palette)
                        .on_press(State::draft_1080p60),
                )
                .child(
                    button(
                        "save-settings",
                        "Apply settings",
                        disabled || !dirty || validation.is_some(),
                        palette,
                    )
                    .on_press(State::save_settings),
                )
                .child(
                    button("reset-settings", "Revert", state.busy || !dirty, palette)
                        .on_press(State::reset_settings),
                ),
        )
}

fn field(
    key: &str,
    label: &str,
    edit: &TextEdit,
    access: fn(&mut SettingsEditor) -> &mut TextEdit,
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
                .key(key)
                .label(label)
                .single_line()
                .disabled(disabled)
                .w_full()
                .h(36.0)
                .px(10.0)
                .align_y(Align::Center)
                .radius(6.0)
                .fill(palette.control_off)
                .color(palette.text)
                .caret(palette.text, palette.text.alpha(0.25))
                .focus_ring(2.0, 2.0, palette.text_secondary)
                .on_edit(move |state: &mut State| access(&mut state.settings)),
        )
}
