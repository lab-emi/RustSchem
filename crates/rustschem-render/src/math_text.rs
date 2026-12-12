// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Razavi-style mathematical typography parser (`M1` -> italic `M` + subscript `1`,
//! `V_DD` -> italic `V` + upright subscript `DD`, `C_L` -> italic `C` + italic subscript `L`,
//! `V_in+` -> italic `V` + sub `in` + sup `+`, plus SI unit pretty-printing).

use serde::{Deserialize, Serialize};

/// Script vertical offset category for a math text fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptPos {
    Normal,
    Sub,
    Sup,
}

/// One styled span inside a formatted schematic label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MathSpan {
    pub text: String,
    pub italic: bool,
    pub script: ScriptPos,
}

/// Parsed mathematical rich text run ready for SVG `<tspan>`, PDF vector paths, or SDF strokes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MathTextRun {
    pub spans: Vec<MathSpan>,
}

impl MathTextRun {
    /// Parse a single schematic identifier (`M1`, `M12a`, `V_DD`, `V_in+`, `C_L`, `g_m`, `I_bias`, `R_deg`).
    #[must_use]
    pub fn parse_identifier(raw: &str, italic_leading: bool) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self { spans: Vec::new() };
        }

        // Handle trailing polarity sign `+` or `-` as superscript (e.g. `V_in+`, `V_out-`).
        let (core, trailing_sup) = if let Some(prefix) = trimmed.strip_suffix('+') {
            if !prefix.is_empty() {
                (prefix, Some("+"))
            } else {
                (trimmed, None)
            }
        } else if let Some(prefix) = trimmed.strip_suffix(['-', '−']) {
            if !prefix.is_empty() && !prefix.ends_with('_') {
                (prefix, Some("−"))
            } else {
                (trimmed, None)
            }
        } else {
            (trimmed, None)
        };

        let mut spans = Vec::new();
        if let Some((base, sub)) = core.split_once('_') {
            if !base.is_empty() && !sub.is_empty() {
                let base_italic = italic_leading
                    && base.chars().all(|c| c.is_ascii_alphabetic())
                    && base.len() <= 2;
                spans.push(MathSpan {
                    text: base.to_owned(),
                    italic: base_italic,
                    script: ScriptPos::Normal,
                });
                let sub_italic = sub.len() == 1 && sub.chars().all(|c| c.is_ascii_alphabetic());
                spans.push(MathSpan {
                    text: sub.to_owned(),
                    italic: sub_italic,
                    script: ScriptPos::Sub,
                });
            } else {
                spans.push(MathSpan {
                    text: core.to_owned(),
                    italic: false,
                    script: ScriptPos::Normal,
                });
            }
        } else {
            // Check Razavi refdes pattern: single leading letter followed by digits/suffix (e.g. `M1`, `M12a`, `R3`, `C2`).
            let mut chars = core.chars();
            if let Some(first) = chars.next() {
                let rest = chars.as_str();
                if first.is_ascii_alphabetic()
                    && !rest.is_empty()
                    && rest.chars().next().is_some_and(|c| c.is_ascii_digit())
                {
                    spans.push(MathSpan {
                        text: first.to_string(),
                        italic: italic_leading,
                        script: ScriptPos::Normal,
                    });
                    spans.push(MathSpan {
                        text: rest.to_owned(),
                        italic: false,
                        script: ScriptPos::Sub,
                    });
                } else {
                    spans.push(MathSpan {
                        text: core.to_owned(),
                        italic: false,
                        script: ScriptPos::Normal,
                    });
                }
            }
        }

        if let Some(sup) = trailing_sup {
            spans.push(MathSpan {
                text: sup.to_owned(),
                italic: false,
                script: ScriptPos::Sup,
            });
        }

        Self { spans }
    }

    /// Plain upright text run (for parameter lines, badges, and notes).
    #[must_use]
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            spans: vec![MathSpan {
                text: text.into(),
                italic: false,
                script: ScriptPos::Normal,
            }],
        }
    }

    /// Plain-text fallback string (for width estimation or SVG title/accessibility).
    #[must_use]
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for s in &self.spans {
            out.push_str(&s.text);
        }
        out
    }
}

/// Format an engineering SI parameter string cleanly for schematic display (e.g., `10u` + `m` -> `10 µm`,
/// `10k` + `Ω` -> `10 kΩ`).
#[must_use]
pub fn format_si_display(raw: &str, unit_hint: Option<&str>) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Check if value ends with a bare SI prefix letter after digits.
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 {
        let last = trimmed.chars().last().unwrap_or('\0');
        let prev = trimmed[..trimmed.len() - last.len_utf8()].trim_end();
        let prev_is_num = !prev.is_empty()
            && prev
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | '+' | '-'));
        if prev_is_num {
            let prefix = match last {
                'f' => Some("f"),
                'p' => Some("p"),
                'n' => Some("n"),
                'u' | 'µ' | 'μ' => Some("µ"),
                'm' => Some("m"),
                'k' | 'K' => Some("k"),
                'g' | 'G' => Some("G"),
                't' | 'T' => Some("T"),
                _ => None,
            };
            if let Some(pfx) = prefix {
                if let Some(u) = unit_hint {
                    return format!("{prev} {pfx}{u}");
                }
                return format!("{prev}{pfx}");
            }
        }
    }
    if let Some(u) = unit_hint {
        if trimmed
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | '+' | '-'))
        {
            return format!("{trimmed} {u}");
        }
    }
    trimmed.to_owned()
}
