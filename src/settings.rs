//! Project video dimensions and the output frame rate.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The video settings used by the project and by exports without overrides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RenderSettings {
    /// Output width in pixels.
    pub width: u32,
    /// Output height in pixels.
    pub height: u32,
    /// Output frames per second.
    pub fps: u32,
}

impl Default for RenderSettings {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 30,
        }
    }
}

impl RenderSettings {
    /// Checks the supported project and export video settings.
    ///
    /// # Errors
    /// Returns an error for an unsupported dimension or frame rate.
    pub fn validate(self) -> Result<(), SettingsError> {
        if !self.width.is_multiple_of(2) || !(160..=3840).contains(&self.width) {
            return Err(SettingsError::Width(self.width));
        }
        if !self.height.is_multiple_of(2) || !(120..=2160).contains(&self.height) {
            return Err(SettingsError::Height(self.height));
        }
        if !matches!(self.fps, 24 | 25 | 30 | 50 | 60) {
            return Err(SettingsError::FrameRate(self.fps));
        }
        Ok(())
    }

    /// Fits validated settings within 640 by 360 pixels at the project frame rate.
    #[must_use]
    pub fn preview(self) -> Self {
        const MAX_WIDTH: u64 = 640;
        const MAX_HEIGHT: u64 = 360;
        let width = u64::from(self.width);
        let height = u64::from(self.height);
        if width <= MAX_WIDTH && height <= MAX_HEIGHT {
            return self;
        }

        let (width, height) = if width * MAX_HEIGHT >= height * MAX_WIDTH {
            (MAX_WIDTH, height * MAX_WIDTH / width)
        } else {
            (width * MAX_HEIGHT / height, MAX_HEIGHT)
        };
        // Even dimensions are required by the render's 4:2:0 pixel format.
        let even = |dimension: u64| {
            u32::try_from((dimension & !1).max(2))
                .expect("preview dimensions fit within 640 pixels")
        };
        Self {
            width: even(width),
            height: even(height),
            fps: self.fps,
        }
    }
}

/// Optional changes to the project settings or to a single export.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    /// Replacement width in pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Replacement height in pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Replacement frame rate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
}

impl SettingsPatch {
    /// Replaces the specified settings and leaves the other values intact.
    #[must_use]
    pub fn apply_to(self, settings: RenderSettings) -> RenderSettings {
        RenderSettings {
            width: self.width.unwrap_or(settings.width),
            height: self.height.unwrap_or(settings.height),
            fps: self.fps.unwrap_or(settings.fps),
        }
    }
}

/// An unsupported video setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum SettingsError {
    /// The width is odd or outside the supported range.
    #[error("width must be even and between 160 and 3840 pixels (got {0})")]
    Width(u32),
    /// The height is odd or outside the supported range.
    #[error("height must be even and between 120 and 2160 pixels (got {0})")]
    Height(u32),
    /// The frame rate is outside the supported set.
    #[error("frame rate must be 24, 25, 30, 50, or 60 fps (got {0} fps)")]
    FrameRate(u32),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_rate_and_dimensions_are_checked() {
        let settings = RenderSettings::default();
        assert_eq!(settings.validate(), Ok(()));
        for fps in [24, 25, 30, 50, 60] {
            assert_eq!(RenderSettings { fps, ..settings }.validate(), Ok(()));
        }
        assert_eq!(
            RenderSettings {
                fps: 59,
                ..settings
            }
            .validate(),
            Err(SettingsError::FrameRate(59))
        );
        assert_eq!(
            RenderSettings {
                width: 1921,
                ..settings
            }
            .validate(),
            Err(SettingsError::Width(1921))
        );
        assert_eq!(
            RenderSettings {
                height: 2162,
                ..settings
            }
            .validate(),
            Err(SettingsError::Height(2162))
        );
    }

    #[test]
    fn preview_downscales_evenly_without_changing_the_frame_rate() {
        for ((width, height), expected) in [
            ((1920, 1080), (640, 360)),
            ((1080, 1920), (202, 360)),
            ((2560, 1080), (640, 270)),
            ((640, 480), (480, 360)),
            ((3840, 120), (640, 20)),
            ((320, 180), (320, 180)),
        ] {
            let settings = RenderSettings {
                width,
                height,
                fps: 60,
            };
            let preview = settings.preview();
            assert_eq!((preview.width, preview.height), expected, "{settings:?}");
            assert_eq!(preview.fps, 60);
        }
    }

    #[test]
    fn patches_preserve_omitted_fields() {
        let settings = RenderSettings::default();
        let patch: SettingsPatch = serde_json::from_str(r#"{"fps":60}"#).unwrap();
        assert_eq!(
            patch.apply_to(settings),
            RenderSettings {
                fps: 60,
                ..settings
            }
        );
        assert_eq!(serde_json::to_string(&patch).unwrap(), r#"{"fps":60}"#);
        assert!(serde_json::from_str::<SettingsPatch>(r#"{"rate":60}"#).is_err());
    }
}
