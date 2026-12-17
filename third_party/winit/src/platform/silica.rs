//! # Silica
//!
//! A window is a `silica.ui.Surface` of the desktop compositor and wears
//! Silica's window header; a program draws and gets input below it. A program
//! needs the `ui` grant.

use silica_sdk::ui::a11y::A11yNode;

use crate::window::Window;

/// Additional methods on [`Window`] that are specific to Silica.
pub trait WindowExtSilica {
    /// A function that gives the window its accessibility tree
    /// (`silica.ui.A11y`): nodes with physical bounds relative to the content,
    /// parents before children, and ids below `0xFFFF_FF00`. It does nothing
    /// once the window is dropped.
    fn accessibility_publisher(&self) -> Box<dyn Fn(Vec<A11yNode>)>;

    /// Call `handler` with the node id and `silica.ui.A11y` action bits of each
    /// action assistive technology asks of those nodes. It runs on the event
    /// loop's thread and must not call back into the window.
    fn set_accessibility_handler(&self, handler: Box<dyn Fn(u32, u32) + Send>);
}

impl WindowExtSilica for Window {
    fn accessibility_publisher(&self) -> Box<dyn Fn(Vec<A11yNode>)> {
        self.window.accessibility_publisher()
    }

    fn set_accessibility_handler(&self, handler: Box<dyn Fn(u32, u32) + Send>) {
        self.window.set_accessibility_handler(handler);
    }
}
