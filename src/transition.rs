//! Clip transitions and their resolved timeline placement.

use serde::{Deserialize, Serialize};

/// A clip transition with an absolute placement on its track's timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transition {
    /// Stable transition identifier within the project.
    pub id: u64,
    /// Inclusive timeline start, derived from the attached clips.
    pub start_ms: u64,
    /// Length of the half-open transition interval in milliseconds.
    pub duration_ms: u64,
    /// Composition rule and clip bindings.
    #[serde(flatten)]
    pub kind: TransitionKind,
}

/// The clip edges and composition rule used by a transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TransitionKind {
    /// Blend across a same-track cut using the unused source on either side.
    CrossDissolve {
        /// The clip immediately before the cut.
        from_clip_id: u64,
        /// The clip immediately after the cut.
        to_clip_id: u64,
    },
    /// Fade a clip in from black and silence at its beginning.
    FadeIn {
        /// The clip containing the fade.
        clip_id: u64,
    },
    /// Fade a clip out to black and silence at its end.
    FadeOut {
        /// The clip containing the fade.
        clip_id: u64,
    },
}
