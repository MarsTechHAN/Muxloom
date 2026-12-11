//! A QR code as a grid of squares, ready to be painted with terminal cells.
//!
//! Kept apart from the drawing so the awkward part — whether a code fits in the
//! room there is, and what is dark where — can be checked without a terminal.

use anyhow::{Context, Result};

/// The blank margin every QR code needs around it. Four modules is what the
/// specification asks for, and a scanner really does refuse a code that is
/// crowded up against the text beside it.
pub const QUIET: usize = 4;

/// One encoded code, quiet zone not included in `width`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Code {
    width: usize,
    dark: Vec<bool>,
}

/// How to paint a [`Code`] into a terminal rectangle.
///
/// Full-cell mode uses two background-coloured spaces per module and zero
/// Unicode block glyphs, so it is immune to font line-height gaps, ambiguous
/// East Asian block widths, and terminal minimum-contrast rewriting. When the
/// viewport cannot fit full-cell rows, half-block mode packs two module rows
/// into each terminal row and steps the quiet zone down before giving up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QrLayout {
    FullCell { quiet: usize },
    HalfBlock { quiet: usize },
}

impl QrLayout {
    pub fn quiet(self) -> usize {
        match self {
            Self::FullCell { quiet } | Self::HalfBlock { quiet } => quiet,
        }
    }
}

/// Encode a link, at the lowest error correction the format allows.
///
/// Low correction on purpose: the code is on a screen a foot from the camera,
/// not printed on a box, and every level up makes it wider — which on a
/// terminal is the difference between fitting and not.
pub fn encode(text: &str) -> Result<Code> {
    let code = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::L)
        .context("that link will not fit in a QR code")?;
    Ok(Code {
        width: code.width(),
        dark: code
            .to_colors()
            .into_iter()
            .map(|color| color == qrcode::Color::Dark)
            .collect(),
    })
}

impl Code {
    /// Raw QR module count along one side, excluding the quiet zone.
    pub fn width(&self) -> usize {
        self.width
    }

    /// Module span along one side with `quiet` light modules on each edge.
    pub fn span(&self, quiet: usize) -> usize {
        self.width + quiet * 2
    }

    /// Terminal columns this needs in half-block mode with the default quiet
    /// zone.
    pub fn columns(&self) -> usize {
        self.span(QUIET)
    }

    /// Terminal rows this needs in half-block mode with the default quiet zone
    /// — two module rows to each row of half blocks.
    pub fn rows(&self) -> usize {
        self.columns().div_ceil(2)
    }

    /// Terminal `(columns, rows)` needed for a specific [`QrLayout`].
    pub fn dimensions(&self, layout: QrLayout) -> (usize, usize) {
        let span = self.span(layout.quiet());
        match layout {
            QrLayout::FullCell { .. } => (span * 2, span),
            QrLayout::HalfBlock { .. } => (span, span.div_ceil(2)),
        }
    }

    /// Pick the cleanest rendering layout that fits inside `max_cols × max_rows`.
    pub fn fit(&self, max_cols: u16, max_rows: u16) -> Option<QrLayout> {
        let max_cols = usize::from(max_cols);
        let max_rows = usize::from(max_rows);
        let candidates = [
            QrLayout::FullCell { quiet: QUIET },
            QrLayout::FullCell { quiet: 2 },
            QrLayout::HalfBlock { quiet: QUIET },
            QrLayout::HalfBlock { quiet: 2 },
            QrLayout::HalfBlock { quiet: 1 },
        ];
        candidates.into_iter().find(|&layout| {
            let (cols, rows) = self.dimensions(layout);
            cols <= max_cols && rows <= max_rows
        })
    }

    /// Whether the module at `(x, y)` is dark, counting from the outside of a
    /// `quiet`-module border. Anything past the edge is light, so the caller
    /// can walk a rectangle without minding where the code stops.
    pub fn dark_with_quiet(&self, x: usize, y: usize, quiet: usize) -> bool {
        let (Some(x), Some(y)) = (x.checked_sub(quiet), y.checked_sub(quiet)) else {
            return false;
        };
        if x >= self.width || y >= self.width {
            return false;
        }
        self.dark[y * self.width + x]
    }

    /// Whether the module at these coordinates is dark, counting from the
    /// outside of the default [`QUIET`] border.
    pub fn dark(&self, x: usize, y: usize) -> bool {
        self.dark_with_quiet(x, y, QUIET)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_square_and_fenced_by_light() {
        let code = encode("https://example.com/muxloom").expect("encodable");
        assert!(code.columns() >= 21 + QUIET * 2);
        assert_eq!(code.rows(), code.columns().div_ceil(2));
        // The whole quiet zone, on every side.
        for step in 0..code.columns() {
            for edge in 0..QUIET {
                assert!(!code.dark(step, edge), "top row {edge} is not clear");
                assert!(!code.dark(edge, step), "left column {edge} is not clear");
                assert!(!code.dark(step, code.columns() - 1 - edge));
                assert!(!code.dark(code.columns() - 1 - edge, step));
            }
        }
        // Reading past the end is a light square rather than a panic: the
        // drawing walks whole terminal rows, and the last one runs over.
        assert!(!code.dark(code.columns() + 99, code.columns() + 99));
    }

    #[test]
    fn the_finder_square_is_where_a_scanner_looks_for_it() {
        let code = encode("muxloom").expect("encodable");
        // Every QR code opens with a 7x7 finder: a filled ring with a filled
        // core. If this is wrong, nothing else about the grid is right either.
        for step in 0..7 {
            assert!(code.dark(QUIET + step, QUIET), "top edge at {step}");
            assert!(code.dark(QUIET, QUIET + step), "left edge at {step}");
        }
        assert!(!code.dark(QUIET + 1, QUIET + 1));
        assert!(code.dark(QUIET + 3, QUIET + 3));
    }

    #[test]
    fn a_link_too_long_to_encode_is_refused_rather_than_drawn_wrong() {
        let far_too_much = "x".repeat(8000);
        assert!(encode(&far_too_much).is_err());
    }

    #[test]
    fn fit_prefers_full_cell_then_steps_down_half_block_and_quiet_zone() {
        let code = encode("https://open.feishu.cn/app").expect("encodable");
        let w = code.width();
        assert_eq!(
            code.fit(((w + 8) * 2) as u16, (w + 8) as u16),
            Some(QrLayout::FullCell { quiet: 4 })
        );
        assert_eq!(
            code.fit(((w + 4) * 2) as u16, (w + 4) as u16),
            Some(QrLayout::FullCell { quiet: 2 })
        );
        assert_eq!(
            code.fit((w + 8) as u16, (w + 8).div_ceil(2) as u16),
            Some(QrLayout::HalfBlock { quiet: 4 })
        );
        assert_eq!(
            code.fit((w + 4) as u16, (w + 4).div_ceil(2) as u16),
            Some(QrLayout::HalfBlock { quiet: 2 })
        );
        assert_eq!(
            code.fit((w + 2) as u16, (w + 2).div_ceil(2) as u16),
            Some(QrLayout::HalfBlock { quiet: 1 })
        );
        assert_eq!(code.fit(w as u16, w.div_ceil(2) as u16), None);
    }
}
