//! AVE's semantic graphite palette. Keep status, track identity and focus distinct.
use rune::{
    Color,
    color::hex,
    tok::{self, Theme},
};
fn rgb(value: &str) -> Color {
    hex(value).expect("valid appearance token")
}
pub(super) fn palette(dark: bool) -> Theme {
    let mut p = tok::theme(dark);
    if dark {
        p.bg = rgb("#171A1D");
        p.card = rgb("#202326");
        p.card_border = rgb("#383E42");
        p.separator = rgb("#383E42");
        p.text = rgb("#EDF0F1");
        p.text_secondary = rgb("#B1B9BD");
        p.control_track = rgb("#272B2E");
        p.control_off = rgb("#303438");
        p.indicator = rgb("#43C6BA");
    } else {
        p.indicator = rgb("#126D67");
    }
    p
}
fn is_dark(p: &Theme) -> bool {
    p.bg.r + p.bg.g + p.bg.b < 1.2
}
pub(super) fn accent(p: &Theme) -> Color {
    if is_dark(p) {
        rgb("#43C6BA")
    } else {
        rgb("#126D67")
    }
}
pub(super) fn accent_ink(p: &Theme) -> Color {
    if is_dark(p) {
        rgb("#112E2D")
    } else {
        Color::WHITE
    }
}
pub(super) fn selected(p: &Theme) -> Color {
    p.card.mix(accent(p), if is_dark(p) { 0.13 } else { 0.15 })
}
pub(super) fn aperture(p: &Theme) -> Color {
    if is_dark(p) { rgb("#101315") } else { p.bg }
}
pub(super) fn sheet(p: &Theme) -> Color {
    if is_dark(p) { rgb("#292D30") } else { p.card }
}
pub(super) fn video(p: &Theme) -> Color {
    if is_dark(p) {
        rgb("#486984")
    } else {
        rgb("#577E9D")
    }
}
pub(super) fn audio(p: &Theme) -> Color {
    if is_dark(p) {
        rgb("#477A66")
    } else {
        rgb("#52866D")
    }
}
pub(super) fn title(p: &Theme) -> Color {
    if is_dark(p) {
        rgb("#735D88")
    } else {
        rgb("#806497")
    }
}
pub(super) fn waveform(p: &Theme) -> Color {
    if is_dark(p) {
        rgb("#80BC9B")
    } else {
        rgb("#356F59")
    }
}
pub(super) fn ready(p: &Theme) -> Color {
    if is_dark(p) {
        rgb("#9DD4B1")
    } else {
        rgb("#286342")
    }
}
pub(super) fn warning(p: &Theme) -> Color {
    if is_dark(p) {
        rgb("#E5AD59")
    } else {
        rgb("#81571A")
    }
}
pub(super) fn error(p: &Theme) -> Color {
    if is_dark(p) {
        rgb("#ED928D")
    } else {
        rgb("#9B3734")
    }
}
