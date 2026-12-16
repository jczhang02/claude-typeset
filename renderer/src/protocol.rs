//! The request the hooks send on stdin and the answer printed on stdout.
//!
//! Request:
//!     {"items": [{"latex": str, "display": bool, "kind": "tikz" | "diagram"?,
//!                 "engine": "tex"?, "ratexError": str?}, ...],
//!      "options": {"fg": "auto" | "#rrggbb", "cell": "auto" | "WxH",
//!                  "baseline": 0.773, "ptPx": "auto" | 3.4, "minShrink": 0.8,
//!                  "thicken": 1.8, "maxColumns": 255, "cjkFont": str,
//!                  "packages": [str, ...], "macros": str,
//!                  "texFallback": true, "deferTex": false}}
//!
//! An item with "kind": "tikz" is the body of a ```tikz block (a whole
//! tikzpicture or its inside), drawn as a picture of at most 80 rows;
//! an item with "kind": "diagram" is the source of a ```mermaid block (a
//! mindmap, or a flowchart that may be a tree), drawn as lines of text in at
//! most maxColumns columns and 80 rows (see diagram.rs); without "kind" it
//! is a formula, as before.
//!
//! With "deferTex", a formula that needs TeX (RaTeX refused it and the
//! fallback is on, or a tikz-cd diagram) is not typeset in this call: its
//! result is {"deferred": true}, with "ratexError" saying why RaTeX refused
//! it. The hooks send it again in a call of its own with "engine": "tex"
//! and that "ratexError", and it goes straight to TeX, RaTeX not tried; the
//! RaTeX formulas of the first call never wait for TeX. A formula whose
//! TeX picture is on disk already is answered at once rather than deferred.
//! A ```tikz block is never deferred: the hooks send it alone anyway.
//! Without "deferTex" (the hooks before it, or a renderer older than it
//! ignoring it) every result comes in the one call, as before.
//!
//! Answer (results in item order; the exit status is 0 even when items fail):
//!     {"cell": {"width", "height"}, "fg": "#rrggbb",
//!      "results": [{"png", "columns", "rows", "textRow", "engine"}
//!                  | {"lines", "columns"} | {"error"}
//!                  | {"deferred": true, "ratexError"?}, ...]}
//!
//! "engine" says who typeset a picture: "ratex", or "tex" for the TeX fallback.
//! "lines" is a diagram's drawing, one string per terminal row, "columns"
//! its widest row in terminal cells.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_BOX: u32 = 255; // columns and rows of an Image element
pub const MIN_SCALE: f64 = 0.25; // smaller than this and a formula is "too large"
pub const MAX_LATEX: usize = 4000;
pub const MAX_TIKZ: usize = 16000; // characters of a ```tikz block (a pgfplots table is long)
const MAX_USER_PACKAGES: usize = 64;
const MAX_MACROS: usize = 64 * 1024;
const MAX_RATEX_ERROR: usize = 1000; // characters of a "ratexError" sent back
// 3.4 px/pt matches a 12 pt font in 42 px cells; scaling with the cell keeps
// formulas at the font's size when the cell changes with the screen or font.
const AUTO_PT_PX_PER_CELL_PX: f64 = 3.4 / 42.0;
const PT_PX_RANGE: (f64, f64) = (0.5, 20.0);

#[derive(Debug, Clone)]
pub struct Options {
    pub fg: String,
    pub cell: String,
    pub baseline: f64,
    pub pt_px: f64,
    pub pt_px_auto: bool,
    pub min_shrink: f64,
    pub thicken: f64,
    pub max_columns: u32,
    pub cjk_font: String,
    pub packages: Vec<String>,
    pub bad_packages: Vec<String>,
    pub macros: String,
    pub tex_fallback: bool,
    pub defer_tex: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Formula,
    Tikz,
    Diagram,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub latex: String,
    pub display: bool,
    pub kind: Kind,
    /// Sent back after a deferral ("engine": "tex"): TeX typesets it.
    pub to_tex: bool,
    /// Why RaTeX refused it, as the deferral said.
    pub ratex_error: String,
}

fn number(raw: &Value, name: &str, default: f64, low: f64, high: f64) -> f64 {
    match raw.get(name) {
        Some(Value::Number(n)) => match n.as_f64() {
            Some(v) if (low..=high).contains(&v) => v,
            _ => default,
        },
        _ => default,
    }
}

fn is_package_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The request options, with defaults for missing or bad values.
pub fn parse_options(raw: &Value) -> Options {
    let empty = Value::Object(Default::default());
    let raw = if raw.is_object() { raw } else { &empty };
    let text = |name: &str, default: &str| raw.get(name).and_then(Value::as_str).unwrap_or(default).to_string();
    let mut packages = Vec::new();
    let mut bad_packages = Vec::new();
    if let Some(Value::Array(names)) = raw.get("packages") {
        for name in names {
            match name.as_str().map(str::trim) {
                Some(n) if is_package_name(n) && packages.len() < MAX_USER_PACKAGES => {
                    if !packages.iter().any(|p| p == n) {
                        packages.push(n.to_string());
                    }
                }
                _ => bad_packages.push(name.to_string().chars().take(40).collect()),
            }
        }
    }
    let macros = raw.get("macros").and_then(Value::as_str).unwrap_or("");
    let macros = if macros.len() <= MAX_MACROS {
        macros.trim().to_string()
    } else {
        String::new()
    };

    Options {
        fg: text("fg", "auto"),
        cell: text("cell", "auto"),
        baseline: number(raw, "baseline", 0.773, 0.05, 0.95),
        pt_px: number(raw, "ptPx", 3.4, PT_PX_RANGE.0, PT_PX_RANGE.1),
        // Absent (or a bad value) is 'auto' too: hooks before it always sent a number.
        pt_px_auto: !matches!(raw.get("ptPx"), Some(Value::Number(n))
            if n.as_f64().is_some_and(|v| (PT_PX_RANGE.0..=PT_PX_RANGE.1).contains(&v))),
        min_shrink: number(raw, "minShrink", 0.8, MIN_SCALE, 1.0),
        thicken: number(raw, "thicken", 1.8, 1.0, 4.0),
        max_columns: number(raw, "maxColumns", f64::from(MAX_BOX), 1.0, f64::from(MAX_BOX)) as u32,
        cjk_font: text("cjkFont", "").trim().to_string(),
        packages,
        bad_packages,
        macros,
        tex_fallback: raw.get("texFallback").and_then(Value::as_bool).unwrap_or(true),
        defer_tex: raw.get("deferTex").and_then(Value::as_bool).unwrap_or(false),
    }
}

impl Options {
    pub fn fit_to_cell(&mut self, cell: Cell) {
        if !self.pt_px_auto {
            return;
        }
        self.pt_px = (AUTO_PT_PX_PER_CELL_PX * f64::from(cell.height)).clamp(PT_PX_RANGE.0, PT_PX_RANGE.1);
    }
}

pub fn parse_items(raw: &Value) -> Vec<Item> {
    let Some(Value::Array(items)) = raw.get("items") else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| Item {
            latex: item.get("latex").and_then(Value::as_str).unwrap_or("").to_string(),
            display: item.get("display").and_then(Value::as_bool).unwrap_or(false),
            kind: match item.get("kind").and_then(Value::as_str) {
                Some("tikz") => Kind::Tikz,
                Some("diagram") => Kind::Diagram,
                _ => Kind::Formula,
            },
            to_tex: item.get("engine").and_then(Value::as_str) == Some("tex"),
            ratex_error: item
                .get("ratexError")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(MAX_RATEX_ERROR)
                .collect(),
        })
        .collect()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Cell {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ItemResult {
    Picture {
        png: String,
        columns: u32,
        rows: u32,
        #[serde(rename = "textRow")]
        text_row: u32,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        engine: String,
    },
    Drawing {
        lines: Vec<String>,
        columns: u32,
    },
    Failure {
        error: String,
    },
    /// Left for a call of its own (see "deferTex").
    Deferred {
        deferred: bool,
        #[serde(rename = "ratexError", default, skip_serializing_if = "String::is_empty")]
        ratex_error: String,
    },
}

/// `text` without control characters (but tab and newline), bidi controls
/// and noncharacters: an error may quote what a tool printed, and the
/// hooks draw it in the terminal, where such a character could act.
pub fn printable(text: &str) -> String {
    text.chars()
        .filter(|&c| {
            let code = c as u32;
            !(c.is_control() && c != '\n' && c != '\t'
                || matches!(code, 0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069)
                || matches!(code, 0xFDD0..=0xFDEF)
                || code & 0xFFFE == 0xFFFE)
        })
        .collect()
}

impl ItemResult {
    pub fn failure(error: impl Into<String>) -> Self {
        ItemResult::Failure {
            error: printable(&error.into()),
        }
    }

    pub fn deferred(ratex_error: impl Into<String>) -> Self {
        ItemResult::Deferred {
            deferred: true,
            ratex_error: ratex_error.into(),
        }
    }

    /// The picture marked as typeset by `name`; a failure as it is.
    pub fn by(mut self, name: &str) -> Self {
        if let ItemResult::Picture { engine, .. } = &mut self {
            *engine = name.to_string();
        }
        self
    }
}

#[derive(Debug, Serialize)]
pub struct Answer {
    pub cell: Cell,
    pub fg: String,
    pub results: Vec<ItemResult>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_keeps_no_character_that_acts_in_a_terminal() {
        let raw = "gs: \u{1b}]52;c;aGk=\u{7}bad\u{9b}31m \u{202e}x\u{fffe}\tend\nnext";
        assert_eq!(printable(raw), "gs: ]52;c;aGk=bad31m x\tend\nnext");
        let ItemResult::Failure { error } = ItemResult::failure(raw) else {
            unreachable!()
        };
        assert_eq!(error, printable(raw));
    }

    #[test]
    fn an_auto_pt_px_follows_the_cell_height() {
        let cell = |height| Cell { width: 12, height };
        for raw in [
            serde_json::json!({ "ptPx": "auto" }),
            serde_json::json!({}),
            serde_json::json!({ "ptPx": 99 }),
        ] {
            let mut cfg = parse_options(&raw);
            cfg.fit_to_cell(cell(42));
            assert!((cfg.pt_px - 3.4).abs() < 1e-9, "{raw}");
            cfg.fit_to_cell(cell(26));
            assert!((cfg.pt_px - 3.4 * 26.0 / 42.0).abs() < 1e-9, "{raw}");
        }
        let mut cfg = parse_options(&serde_json::json!({ "ptPx": 2.5 }));
        cfg.fit_to_cell(cell(26));
        assert_eq!(cfg.pt_px, 2.5);
    }
}
