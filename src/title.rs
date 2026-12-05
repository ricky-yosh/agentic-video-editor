//! Editable title items and their presentation settings.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

const MAX_TEXT_BYTES: usize = 4096;
const MAX_TEXT_LINES: usize = 32;

/// A title or card in the visual layer above the video tracks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Title {
    /// The title's stable one-based identifier within the project.
    pub id: u64,
    /// The text, timing, and visual appearance of this item.
    #[serde(flatten)]
    pub spec: TitleSpec,
}

/// The editable content and presentation of a title.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleSpec {
    /// Literal text, with line feeds delimiting lines.
    pub text: String,
    /// The inclusive timeline start in milliseconds.
    pub start_ms: u64,
    /// The duration in milliseconds.
    pub duration_ms: u64,
    /// Horizontal anchor as a percentage of the canvas width.
    pub x_percent: u8,
    /// Vertical center as a percentage of the canvas height.
    pub y_percent: u8,
    /// The horizontal alignment of each text line relative to the anchor.
    pub alignment: TitleAlignment,
    /// Font size in pixels on the reference 720-pixel-tall canvas.
    pub size_px: u16,
    /// The chosen font weight.
    pub weight: TitleWeight,
    /// The text color.
    pub color: Rgb,
    /// A transparent overlay or full-canvas title card.
    pub background: TitleBackground,
}

impl Default for TitleSpec {
    fn default() -> Self {
        Self {
            text: String::new(),
            start_ms: 0,
            duration_ms: 2000,
            x_percent: 50,
            y_percent: 50,
            alignment: TitleAlignment::Center,
            size_px: 56,
            weight: TitleWeight::Regular,
            color: Rgb {
                r: 255,
                g: 255,
                b: 255,
            },
            background: TitleBackground::Transparent,
        }
    }
}

impl TitleSpec {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.text.len() > MAX_TEXT_BYTES
            || self
                .text
                .as_bytes()
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count()
                >= MAX_TEXT_LINES
        {
            return Err("title text is limited to 4096 UTF-8 bytes and 32 lines");
        }
        if self.text.chars().any(|c| c.is_control() && c != '\n') {
            return Err("title text permits line feeds but no other control characters");
        }
        if self.text.trim().is_empty() {
            return Err("title text must contain a non-whitespace character");
        }
        if self.duration_ms == 0 {
            return Err("title duration must be at least one millisecond");
        }
        if self.start_ms.checked_add(self.duration_ms).is_none() {
            return Err("title timeline end overflows milliseconds");
        }
        if self.x_percent > 100 || self.y_percent > 100 {
            return Err("title position must be within 0–100 percent on both axes");
        }
        if !(8..=192).contains(&self.size_px) {
            return Err("title font size must be within 8–192 pixels");
        }
        Ok(())
    }
}

/// Changes selected title properties without replacing unspecified fields.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TitlePatch {
    /// Replacement literal text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Replacement timeline start in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_ms: Option<u64>,
    /// Replacement duration in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Replacement horizontal anchor percentage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x_percent: Option<u8>,
    /// Replacement vertical center percentage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y_percent: Option<u8>,
    /// Replacement horizontal text alignment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alignment: Option<TitleAlignment>,
    /// Replacement font size at the reference resolution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_px: Option<u16>,
    /// Replacement font weight.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight: Option<TitleWeight>,
    /// Replacement text color.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<Rgb>,
    /// Replacement background, including an explicit transparent setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<TitleBackground>,
}

impl TitlePatch {
    /// Replaces the specified fields in a draft title specification.
    pub fn apply_to(self, spec: &mut TitleSpec) {
        if let Some(text) = self.text {
            spec.text = text;
        }
        spec.start_ms = self.start_ms.unwrap_or(spec.start_ms);
        spec.duration_ms = self.duration_ms.unwrap_or(spec.duration_ms);
        spec.x_percent = self.x_percent.unwrap_or(spec.x_percent);
        spec.y_percent = self.y_percent.unwrap_or(spec.y_percent);
        spec.alignment = self.alignment.unwrap_or(spec.alignment);
        spec.size_px = self.size_px.unwrap_or(spec.size_px);
        spec.weight = self.weight.unwrap_or(spec.weight);
        spec.color = self.color.unwrap_or(spec.color);
        spec.background = self.background.unwrap_or(spec.background);
    }
}

/// Horizontal alignment of a title line relative to its anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleAlignment {
    /// Place the left edge at the anchor.
    Left,
    /// Center the line on the anchor.
    Center,
    /// Place the right edge at the anchor.
    Right,
}

/// Available weights of the bundled title font.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleWeight {
    /// Draw using the regular face.
    Regular,
    /// Draw using the semibold face.
    Semibold,
}

/// Background treatment for a title.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleBackground {
    /// Leave the media behind the text visible.
    Transparent,
    /// Cover the full video canvas with a solid color.
    Solid(Rgb),
}

/// An opaque color with separate eight-bit red, green, and blue components.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rgb {
    /// Red component.
    pub r: u8,
    /// Green component.
    pub g: u8,
    /// Blue component.
    pub b: u8,
}

impl fmt::Display for Rgb {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }
}

impl FromStr for Rgb {
    type Err = ParseRgbError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let hex = value.strip_prefix('#').ok_or(ParseRgbError)?;
        if hex.len() != 6 || !hex.as_bytes().iter().all(u8::is_ascii_hexdigit) {
            return Err(ParseRgbError);
        }
        let [_, r, g, b] = u32::from_str_radix(hex, 16)
            .map_err(|_| ParseRgbError)?
            .to_be_bytes();
        Ok(Self { r, g, b })
    }
}

/// A color string that is not six hexadecimal digits prefixed by a hash.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
#[error("expected a color in #RRGGBB form")]
pub struct ParseRgbError;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_parses_a_complete_hex_color() {
        let color: Rgb = "#0abCFF".parse().unwrap();
        assert_eq!(
            color,
            Rgb {
                r: 10,
                g: 188,
                b: 255
            }
        );
        assert_eq!(color.to_string(), "#0ABCFF");
        for invalid in [
            "0abcff",
            "#abc",
            "#+0abcd",
            "#éabcd",
            "#abcdez",
            "#01234567",
        ] {
            assert!(invalid.parse::<Rgb>().is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn validation_preserves_literal_text_and_bounds_invalid_inputs() {
        let title = TitleSpec {
            text: "Café: 100% \\ [a] 'quote' \"quote\"\nΔ❄".to_owned(),
            ..TitleSpec::default()
        };
        assert_eq!(title.validate(), Ok(()));
        for invalid in [
            TitleSpec {
                text: "\n  ".to_owned(),
                ..title.clone()
            },
            TitleSpec {
                text: "a\tb".to_owned(),
                ..title.clone()
            },
            TitleSpec {
                text: "a\0b".to_owned(),
                ..title.clone()
            },
            TitleSpec {
                text: "é".repeat(2049),
                ..title.clone()
            },
            TitleSpec {
                text: "a\n".repeat(32),
                ..title.clone()
            },
            TitleSpec {
                duration_ms: 0,
                ..title.clone()
            },
            TitleSpec {
                start_ms: u64::MAX,
                ..title.clone()
            },
            TitleSpec {
                x_percent: 101,
                ..title.clone()
            },
            TitleSpec {
                y_percent: 101,
                ..title.clone()
            },
            TitleSpec {
                size_px: 7,
                ..title.clone()
            },
            TitleSpec {
                size_px: 193,
                ..title
            },
        ] {
            assert!(invalid.validate().is_err(), "{invalid:?}");
        }
    }
}
