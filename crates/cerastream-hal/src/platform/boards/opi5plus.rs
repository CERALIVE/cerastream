use super::super::BoardLayer;

/// Board-only policy; measured qualification rows are not part of selection.
pub static LAYER: BoardLayer = BoardLayer {
    id: "opi5plus",
    quirks: &[],
};
