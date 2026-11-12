use super::Quirk;

/// Board identity, separate from the chip identity and its providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardId {
    OrangePi5Plus,
}

/// A board can declare quirks, never providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoardLayer {
    pub id: &'static str,
    pub quirks: &'static [Quirk],
}

/// Match the complete board token among device-tree NUL-separated identifiers.
#[must_use]
pub fn board_from_compatible(ids: &str) -> Option<BoardId> {
    ids.split('\0')
        .any(|id| id == "xunlong,orangepi-5-plus")
        .then_some(BoardId::OrangePi5Plus)
}
