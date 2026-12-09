//! No screen: lets the crate build and test on the desktop. Frames are dropped.

pub(crate) fn wait_for_surface() {}
pub(crate) fn pump() {}
pub(crate) fn present(_buf: &[u32], _w: usize, _h: usize, _mode: super::ScaleMode) {}
pub(crate) fn keyboard(_show: bool) {}
