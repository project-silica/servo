// Copyright 2026 The AccessKit Authors. All rights reserved.
// Licensed under the Apache License, Version 2.0 (found in
// the LICENSE-APACHE file).

//! Silica: every window publishes its tree (`silica.ui.A11y`), all the time.
//! It is how assistive technology and automation alike see and use a program,
//! so the adapter is active from the start.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use accesskit::{
    Action, ActionHandler, ActionRequest, ActivationHandler, DeactivationHandler, Live, NodeId,
    Role, Toggled, TreeId, TreeUpdate,
};
use accesskit_consumer::{common_filter, FullNodeId, NodeRef, Tree, TreeChangeHandler};
use silica_sdk::{
    ui::a11y::{self, Role as NativeRole},
    A11yAction, A11yNode, Rect,
};
use winit::{
    event::WindowEvent, event_loop::ActiveEventLoop, platform::silica::WindowExtSilica,
    window::Window,
};

/// Deepest nesting published; anything below is left out.
const MAX_DEPTH: usize = 256;

/// What each published id stands for.
type Targets = HashMap<u32, (NodeId, TreeId)>;

/// The adapter compares whole published trees instead of following changes.
struct Unfollowed;

impl TreeChangeHandler for Unfollowed {
    fn node_added(&mut self, _: &NodeRef) {}
    fn node_updated(&mut self, _: &NodeRef, _: &NodeRef) {}
    fn focus_moved(&mut self, _: Option<&NodeRef>, _: Option<&NodeRef>) {}
    fn node_removed(&mut self, _: &NodeRef) {}
}

pub struct Adapter {
    tree: Option<Tree>,
    focused: bool,
    /// Published ids; a node keeps its own for as long as it is there.
    ids: HashMap<FullNodeId, u32>,
    next_id: u32,
    targets: Arc<Mutex<Targets>>,
    /// The tree to publish at the next chance to reach the window.
    published: Vec<A11yNode>,
    window: WindowLink,
}

/// Where the tree goes: [`Adapter::update_if_active`] is not given the window.
type WindowLink = Box<dyn Fn(Vec<A11yNode>)>;

impl Adapter {
    pub fn new(
        _event_loop: &ActiveEventLoop,
        window: &Window,
        mut activation_handler: impl 'static + ActivationHandler,
        action_handler: impl 'static + ActionHandler + Send,
        _deactivation_handler: impl 'static + DeactivationHandler,
    ) -> Self {
        let targets = Arc::new(Mutex::new(Targets::new()));
        let asked = targets.clone();
        let action_handler = Mutex::new(action_handler);
        window.set_accessibility_handler(Box::new(move |id, action| {
            let target = asked.lock().unwrap_or_else(PoisonError::into_inner).get(&id).copied();
            let (Some((target_node, target_tree)), Some(action)) = (target, requested(action)) else {
                return;
            };
            let request = ActionRequest { action, target_tree, target_node, data: None };
            action_handler.lock().unwrap_or_else(PoisonError::into_inner).do_action(request);
        }));
        let mut adapter = Self {
            tree: None,
            focused: false,
            ids: HashMap::new(),
            next_id: 1,
            targets,
            published: Vec::new(),
            window: window.accessibility_publisher(),
        };
        if let Some(initial) = activation_handler.request_initial_tree() {
            adapter.update(initial);
        }
        adapter
    }

    pub fn update_if_active(&mut self, updater: impl FnOnce() -> TreeUpdate) {
        self.update(updater());
    }

    pub fn process_event(&mut self, _window: &Window, event: &WindowEvent) {
        if let WindowEvent::Focused(focused) = event {
            self.focused = *focused;
            if let Some(tree) = &mut self.tree {
                tree.update_host_focus_state_and_process_changes(*focused, &mut Unfollowed);
                self.publish();
            }
        }
    }

    fn update(&mut self, update: TreeUpdate) {
        match &mut self.tree {
            Some(tree) => tree.update_and_process_changes(update, &mut Unfollowed),
            None if update.tree.is_some() && update.tree_id == TreeId::ROOT => {
                self.tree = Some(Tree::new(update, self.focused));
            }
            // A change to a tree not seen yet.
            None => return,
        }
        self.publish();
    }

    fn publish(&mut self) {
        let Some(tree) = &self.tree else { return };
        let mut walk = Walk {
            before: &self.ids,
            ids: HashMap::with_capacity(self.ids.len()),
            next_id: self.next_id,
            targets: Targets::new(),
            nodes: Vec::with_capacity(self.published.len()),
        };
        walk.visit(tree.state().root(), 0, 0);
        let Walk { ids, next_id, targets, nodes, .. } = walk;
        (self.ids, self.next_id) = (ids, next_id);
        *self.targets.lock().unwrap_or_else(PoisonError::into_inner) = targets;
        if self.published != nodes {
            (self.window)(nodes.clone());
            self.published = nodes;
        }
    }
}

/// One walk over the tree, parents before children.
struct Walk<'a> {
    before: &'a HashMap<FullNodeId, u32>,
    ids: HashMap<FullNodeId, u32>,
    next_id: u32,
    targets: Targets,
    nodes: Vec<A11yNode>,
}

impl Walk<'_> {
    fn visit(&mut self, node: NodeRef<'_>, parent: u32, depth: usize) {
        let id = self.before.get(&node.id()).copied().unwrap_or_else(|| {
            self.next_id += 1;
            self.next_id - 1
        });
        self.ids.insert(node.id(), id);
        self.targets.insert(id, node.locate());
        self.nodes.push(published(&node, id, parent));
        if depth < MAX_DEPTH {
            for child in node.filtered_children(common_filter) {
                self.visit(child, id, depth + 1);
            }
        }
    }
}

fn published(node: &NodeRef<'_>, id: u32, parent: u32) -> A11yNode {
    let bounds = node.bounding_box().unwrap_or_default();
    let bounds = Rect::new(
        bounds.x0.round() as i32,
        bounds.y0.round() as i32,
        bounds.width().round() as u32,
        bounds.height().round() as u32,
    );
    let value = if node.is_password_input() {
        // Never out of the program.
        String::new()
    } else {
        node.value()
            .or_else(|| node.numeric_value().map(|v| v.to_string()))
            .unwrap_or_default()
    };
    let mut out = A11yNode::new(parent, role(node.role()), node.label().unwrap_or_default(), value, bounds);
    out.id = id;
    for (set, flag) in [
        (node.is_focused(), a11y::STATE_FOCUSED),
        (node.is_selected() == Some(true), a11y::STATE_SELECTED),
        (matches!(node.toggled(), Some(Toggled::True)), a11y::STATE_CHECKED),
        (node.is_disabled(), a11y::STATE_DISABLED),
        (node.data().is_expanded() == Some(true), a11y::STATE_EXPANDED),
        (node.live() != Live::Off, a11y::STATE_LIVE),
    ] {
        if set {
            out.state_flags |= flag;
        }
    }
    for (native, action) in ACTIONS {
        if node.supports_action(action, &common_filter) {
            out.actions |= a11y::action_bit(native);
        }
    }
    out
}

/// The actions both sides know. `set_value` is not among them: the request a
/// window gets does not carry the value.
const ACTIONS: [(A11yAction, Action); 8] = [
    (A11yAction::Activate, Action::Click),
    (A11yAction::Focus, Action::Focus),
    (A11yAction::ScrollUp, Action::ScrollUp),
    (A11yAction::ScrollDown, Action::ScrollDown),
    (A11yAction::Increment, Action::Increment),
    (A11yAction::Decrement, Action::Decrement),
    (A11yAction::Expand, Action::Expand),
    (A11yAction::Collapse, Action::Collapse),
];

fn requested(raw: u32) -> Option<Action> {
    ACTIONS.iter().find(|(native, _)| native.raw() == raw).map(|&(_, action)| action)
}

fn role(role: Role) -> NativeRole {
    match role {
        Role::Window => NativeRole::Window,
        Role::RootWebArea | Role::Document | Role::Article | Role::WebView => NativeRole::Document,
        Role::Button | Role::DefaultButton | Role::DisclosureTriangle => NativeRole::Button,
        Role::Link => NativeRole::Link,
        Role::TabList => NativeRole::TabList,
        Role::Tab => NativeRole::Tab,
        Role::TextInput
        | Role::MultilineTextInput
        | Role::SearchInput
        | Role::EmailInput
        | Role::NumberInput
        | Role::PasswordInput
        | Role::PhoneNumberInput
        | Role::UrlInput
        | Role::DateInput
        | Role::DateTimeInput
        | Role::WeekInput
        | Role::MonthInput
        | Role::TimeInput => NativeRole::TextInput,
        Role::Terminal => NativeRole::Terminal,
        Role::List | Role::ListBox | Role::DescriptionList | Role::Tree => NativeRole::List,
        Role::ListItem | Role::ListBoxOption | Role::TreeItem => NativeRole::ListItem,
        Role::Table | Role::Grid | Role::TreeGrid => NativeRole::Table,
        Role::Row => NativeRole::Row,
        Role::CheckBox => NativeRole::Checkbox,
        Role::Switch => NativeRole::Toggle,
        Role::RadioButton => NativeRole::Radio,
        Role::ComboBox | Role::EditableComboBox => NativeRole::Combobox,
        Role::Slider | Role::SpinButton | Role::ScrollBar => NativeRole::Slider,
        Role::Menu | Role::MenuBar | Role::MenuListPopup => NativeRole::Menu,
        Role::MenuItem
        | Role::MenuItemCheckBox
        | Role::MenuItemRadio
        | Role::MenuListOption => NativeRole::MenuItem,
        Role::Toolbar => NativeRole::Toolbar,
        Role::Tooltip => NativeRole::Tooltip,
        Role::Dialog | Role::AlertDialog => NativeRole::Dialog,
        Role::Alert => NativeRole::Alert,
        Role::Status | Role::Log | Role::Timer => NativeRole::Status,
        Role::ProgressIndicator | Role::Meter => NativeRole::ProgressBar,
        Role::Heading => NativeRole::Heading,
        Role::Image | Role::Canvas | Role::SvgRoot | Role::Video => NativeRole::Image,
        Role::Navigation => NativeRole::Navigation,
        Role::Main => NativeRole::Main,
        Role::Search => NativeRole::Search,
        Role::Region | Role::Form | Role::Complementary | Role::Banner | Role::ContentInfo => NativeRole::Region,
        Role::Label | Role::Paragraph | Role::Caption | Role::Cell => NativeRole::Label,
        _ => NativeRole::Panel,
    }
}
