/// Which watermark colour to use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum ColorMode {
    /// Pick black or white from the brightness under the signature.
    #[default]
    Auto,
    White,
    Black,
}

/// Geometry and colour rules. Sizes are percentages of the image's SHORT edge and apply
/// to the whole PNG canvas (transparent padding included), the way Lightroom does it.
///
/// Defaults were fitted to Lightroom Classic exports (template correlation 0.94-0.99).
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Width of the PNG canvas, % of the short edge.
    pub size_pct: f32,
    /// Gap between the PNG canvas and the right edge, % of the short edge.
    pub inset_x_pct: f32,
    /// Gap between the PNG canvas and the bottom edge, % of the short edge.
    pub inset_y_pct: f32,
    pub color: ColorMode,
    /// Background grey level (0-255) above which black is used. `None` = the level where
    /// white and black ink have equal contrast (about 119 for the bundled signatures).
    pub threshold: Option<f32>,
    /// Always use the exact (libjpeg) re-quantisation instead of the faster splice, which may
    /// nudge a few coefficients under the signature (by at most ~2 levels RMS per 8x8 block)
    /// to fit the file's Huffman tables.
    pub exact: bool,
}

impl Settings {
    pub const LIGHTROOM_SIZE: f32 = 21.54;
    pub const LIGHTROOM_INSET_X: f32 = 0.62;
    pub const LIGHTROOM_INSET_Y: f32 = 1.10;
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            size_pct: Self::LIGHTROOM_SIZE,
            inset_x_pct: Self::LIGHTROOM_INSET_X,
            inset_y_pct: Self::LIGHTROOM_INSET_Y,
            color: ColorMode::Auto,
            threshold: None,
            exact: false,
        }
    }
}
