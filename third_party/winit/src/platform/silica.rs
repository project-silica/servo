use silica_sdk::ui::a11y::A11yNode;

use crate::window::Window;

pub trait WindowExtSilica {
    fn accessibility_publisher(&self) -> Box<dyn Fn(Vec<A11yNode>)>;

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
