/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Accessibility bridge (`accesskit` -> `silica.ui.A11y`) for ServoShell on Silica.
//!
//! Translates `egui`'s AccessKit tree (plus active WebView document metadata and
//! any Servo AccessKit subtree updates) into `silica_sdk::A11yTree` and serves
//! `silica.ui.A11y` (`snapshot` / `perform`) on an owned kernel `Endpoint` in a
//! dedicated background thread.
//!
//! Security invariant: the four window controls (`Minimize`, `Split`, `Expand`,
//! `Close`) are matched strictly by their AccessKit `NodeId` recorded when the
//! chrome renders them, NEVER by accessible name string. Web content nodes
//! cannot spoof window controls by naming an element "Close Window".

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::thread;

use accesskit::{Action as AkAction, ActionRequest, Node as AkNode, NodeId, Role as AkRole, TreeId, TreeUpdate};
use servo::EventLoopWaker;
use silica_idl_rt::{CapList, Capability};
use silica_native::{CapHandle, ObjectType, OwnedObject};
use silica_protocols::ui::a11y::{Action as A11yAction, Error as A11yError, Role as A11yRole};
use silica_sdk::surface::{A11yServer, answer_a11y};
use silica_sdk::{A11yNode, A11yTree, HeaderControl, Rect};

/// Semantic action dispatched back to Servo's main event loop from `silica.ui.A11y::perform`.
#[derive(Clone, Debug)]
pub enum A11yCommand {
    /// Window control button activated (identified strictly by AccessKit NodeId).
    WindowControl(HeaderControl),
    /// Action targeting an `egui` chrome widget.
    EguiAction(ActionRequest),
    /// Focus the active webview content area.
    FocusWebView,
}

#[derive(Clone, Debug)]
enum NodeTarget {
    WindowControl(HeaderControl),
    Egui(NodeId),
    WebDocument,
}

struct SharedState {
    tree: A11yTree,
    targets: HashMap<u32, NodeTarget>,
    commands: Vec<A11yCommand>,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            tree: A11yTree::new(),
            targets: HashMap::new(),
            commands: Vec::new(),
        }
    }
}

/// Live `silica.ui.A11y` provider backed by `accesskit` updates from `egui` and Servo.
pub struct SilicaA11yBridge {
    endpoint: OwnedObject,
    shared: Arc<Mutex<SharedState>>,
    egui_nodes: BTreeMap<NodeId, AkNode>,
    egui_root: Option<NodeId>,
    egui_focus: Option<NodeId>,
    webview_nodes: BTreeMap<NodeId, AkNode>,
    webview_root: Option<NodeId>,
    control_ids: [(HeaderControl, NodeId); 4],
    has_control_ids: bool,
}

impl SilicaA11yBridge {
    /// Allocate a kernel `Endpoint` and spawn a background thread serving `silica.ui.A11y`.
    pub fn start(waker: Box<dyn EventLoopWaker>) -> Option<Self> {
        let endpoint = OwnedObject::new(ObjectType::Endpoint, 0)?;
        let ep_slot = endpoint.slot();
        let shared = Arc::new(Mutex::new(SharedState::default()));
        let bg_shared = Arc::clone(&shared);

        let _ = thread::Builder::new()
            .name("silica-a11y".into())
            .spawn(move || {
                struct BridgeServer {
                    shared: Arc<Mutex<SharedState>>,
                    waker: Box<dyn EventLoopWaker>,
                    empty: A11yTree,
                }
                impl BridgeServer {
                    fn handle(
                        &mut self,
                        request: &[u8],
                        caps: CapList<CapHandle>,
                        reply: &mut [u8],
                        reply_caps: &mut CapList<CapHandle>,
                    ) -> usize {
                        let mut wake_main = false;
                        let len = {
                            let mut guard = match self.shared.lock() {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                            struct GuardServer<'a> {
                                state: &'a mut SharedState,
                                wake: &'a mut bool,
                            }
                            impl A11yServer for GuardServer<'_> {
                                fn tree(&self) -> &A11yTree {
                                    &self.state.tree
                                }
                                fn perform(&mut self, node: u32, action: A11yAction) -> Result<(), A11yError> {
                                    let target = self.state.targets.get(&node).cloned().ok_or(A11yError::UnknownNode)?;
                                    match (target, action) {
                                        (NodeTarget::WindowControl(ctrl), A11yAction::Activate) => {
                                            self.state.commands.push(A11yCommand::WindowControl(ctrl));
                                            *self.wake = true;
                                            Ok(())
                                        },
                                        (NodeTarget::WindowControl(_), A11yAction::Focus) => Ok(()),
                                        (NodeTarget::Egui(ak_id), act) => {
                                            let ak_action = match act {
                                                A11yAction::Activate => AkAction::Click,
                                                A11yAction::Focus => AkAction::Focus,
                                                A11yAction::Increment => AkAction::Increment,
                                                A11yAction::Decrement => AkAction::Decrement,
                                                _ => return Err(A11yError::UnsupportedAction),
                                            };
                                            self.state.commands.push(A11yCommand::EguiAction(ActionRequest {
                                                action: ak_action,
                                                target_tree: TreeId::ROOT,
                                                target_node: ak_id,
                                                data: None,
                                            }));
                                            *self.wake = true;
                                            Ok(())
                                        },
                                        (NodeTarget::WebDocument, A11yAction::Focus | A11yAction::Activate) => {
                                            self.state.commands.push(A11yCommand::FocusWebView);
                                            *self.wake = true;
                                            Ok(())
                                        },
                                        _ => Err(A11yError::UnsupportedAction),
                                    }
                                }
                            }
                            let mut srv = GuardServer {
                                state: &mut guard,
                                wake: &mut wake_main,
                            };
                            answer_a11y(request, caps, reply, reply_caps, &mut srv)
                        };
                        if wake_main {
                            self.waker.wake();
                        }
                        let _ = &self.empty;
                        len
                    }
                }

                let mut srv = BridgeServer {
                    shared: bg_shared,
                    waker,
                    empty: A11yTree::new(),
                };
                #[cfg(target_os = "silica")]
                {
                    silica_native::serve(ep_slot, move |_badge, req, caps, rep, rep_caps| {
                        srv.handle(req, caps, rep, rep_caps)
                    });
                }
                #[cfg(not(target_os = "silica"))]
                {
                    let _ = (ep_slot, &mut srv);
                }
            });

        Some(Self {
            endpoint,
            shared,
            egui_nodes: BTreeMap::new(),
            egui_root: None,
            egui_focus: None,
            webview_nodes: BTreeMap::new(),
            webview_root: None,
            control_ids: [
                (HeaderControl::Minimize, NodeId(0)),
                (HeaderControl::Split, NodeId(0)),
                (HeaderControl::Expand, NodeId(0)),
                (HeaderControl::Close, NodeId(0)),
            ],
            has_control_ids: false,
        })
    }

    /// Endpoint slot to pass to `NativeSurface::connect(Some(slot))`.
    pub fn endpoint_slot(&self) -> u64 {
        self.endpoint.slot()
    }

    /// Record the AccessKit `NodeId`s for the four window controls rendered in the tab strip.
    pub fn set_window_control_ids(&mut self, ids: [(HeaderControl, NodeId); 4]) {
        self.control_ids = ids;
        self.has_control_ids = true;
    }

    /// Apply an AccessKit update from Servo's active webview, if available.
    pub fn apply_webview_update(&mut self, update: &TreeUpdate) {
        for (id, node) in &update.nodes {
            self.webview_nodes.insert(*id, node.clone());
        }
        if let Some(tree) = &update.tree {
            self.webview_root = Some(tree.root);
        }
    }

    /// Apply an `egui` AccessKit update and rebuild the published `silica.ui.A11y` tree.
    pub fn update(
        &mut self,
        egui_update: Option<&TreeUpdate>,
        window_title: &str,
        page_title: &str,
        page_url: &str,
        win_w: u32,
        win_h: u32,
        toolbar_h: u32,
        scale: f32,
    ) {
        if let Some(upd) = egui_update {
            for (id, node) in &upd.nodes {
                self.egui_nodes.insert(*id, node.clone());
            }
            if let Some(tree) = &upd.tree {
                self.egui_root = Some(tree.root);
            }
            self.egui_focus = Some(upd.focus);
        }

        let mut tree = A11yTree::new();
        let mut targets = HashMap::new();
        let root_bounds = Rect::new(0, 0, win_w, win_h);
        let root_id = tree.push(A11yNode::new(0, A11yRole::Window, window_title, "", root_bounds));

        // Walk egui AccessKit nodes from root (bounded to 192 nodes so snapshot stays fast).
        if let Some(ak_root) = self.egui_root {
            let mut visited = 0usize;
            self.emit_ak_subtree(
                &self.egui_nodes,
                ak_root,
                root_id,
                scale,
                0,
                0,
                true,
                &mut visited,
                &mut tree,
                &mut targets,
            );
        }

        // WebView document node (title + URL) + any Servo webview AccessKit children.
        let vp_h = win_h.saturating_sub(toolbar_h).max(1);
        let doc_bounds = Rect::new(0, toolbar_h as i32, win_w, vp_h);
        let doc_label = if page_title.trim().is_empty() { "Web Content" } else { page_title };
        let doc_node = A11yNode::new(root_id, A11yRole::Panel, doc_label, page_url, doc_bounds)
            .with_actions(1 << 1); // ACTION_FOCUS
        let doc_id = tree.push(doc_node);
        targets.insert(doc_id, NodeTarget::WebDocument);

        if let Some(wv_root) = self.webview_root {
            let mut visited = 0usize;
            self.emit_ak_subtree(
                &self.webview_nodes,
                wv_root,
                doc_id,
                scale,
                0,
                toolbar_h as i32,
                false,
                &mut visited,
                &mut tree,
                &mut targets,
            );
        }

        let mut guard = match self.shared.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.tree = tree;
        guard.targets = targets;
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_ak_subtree(
        &self,
        nodes: &BTreeMap<NodeId, AkNode>,
        ak_id: NodeId,
        parent_id: u32,
        scale: f32,
        off_x: i32,
        off_y: i32,
        is_chrome: bool,
        visited: &mut usize,
        tree: &mut A11yTree,
        targets: &mut HashMap<u32, NodeTarget>,
    ) {
        if *visited >= 192 {
            return;
        }
        let Some(ak) = nodes.get(&ak_id) else {
            return;
        };
        *visited += 1;

        let ctrl_match = if is_chrome && self.has_control_ids {
            self.control_ids.iter().find(|(_, id)| *id == ak_id).map(|(c, _)| *c)
        } else {
            None
        };

        let label = ak.label().unwrap_or("");
        let value = ak.value().unwrap_or("");
        let role = map_role(ak.role());
        let has_content = !label.is_empty() || !value.is_empty() || ctrl_match.is_some();

        let next_parent = if has_content && ak.role() != AkRole::Window {
            let bounds = ak
                .bounds()
                .map(|b| {
                    let x = (b.x0 as f32 * scale).round() as i32 + off_x;
                    let y = (b.y0 as f32 * scale).round() as i32 + off_y;
                    let w = ((b.x1 - b.x0).max(0.0) as f32 * scale).round() as u32;
                    let h = ((b.y1 - b.y0).max(0.0) as f32 * scale).round() as u32;
                    Rect::new(x, y, w, h)
                })
                .unwrap_or(Rect::EMPTY);
            let mut state_flags = 0u32;
            if is_chrome && self.egui_focus == Some(ak_id) {
                state_flags |= 1 << 0; // STATE_FOCUSED
            }
            if ak.is_disabled() {
                state_flags |= 1 << 3; // STATE_DISABLED
            }
            let actions = if ctrl_match.is_some() || role == A11yRole::Button || role == A11yRole::Tab {
                (1 << 0) | (1 << 1) // ACTION_ACTIVATE | ACTION_FOCUS
            } else {
                1 << 1 // ACTION_FOCUS
            };
            let n = A11yNode::new(parent_id, role, label, value, bounds)
                .with_state(state_flags)
                .with_actions(actions);
            let sid = tree.push(n);
            if let Some(ctrl) = ctrl_match {
                targets.insert(sid, NodeTarget::WindowControl(ctrl));
            } else if is_chrome {
                targets.insert(sid, NodeTarget::Egui(ak_id));
            }
            sid
        } else {
            parent_id
        };

        for &child in ak.children() {
            self.emit_ak_subtree(
                nodes,
                child,
                next_parent,
                scale,
                off_x,
                off_y,
                is_chrome,
                visited,
                tree,
                targets,
            );
        }
    }

    /// Drain pending actions invoked by assistive technology or tests via `silica.ui.A11y::perform`.
    pub fn drain_commands(&self, out: &mut Vec<A11yCommand>) {
        let mut guard = match self.shared.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        out.append(&mut guard.commands);
    }
}

fn map_role(role: AkRole) -> A11yRole {
    match role {
        AkRole::Window => A11yRole::Window,
        AkRole::Button => A11yRole::Button,
        AkRole::TextInput | AkRole::MultilineTextInput | AkRole::SearchInput => A11yRole::TextInput,
        AkRole::Label | AkRole::TextRun => A11yRole::Label,
        AkRole::CheckBox | AkRole::Switch => A11yRole::Toggle,
        AkRole::Slider => A11yRole::Slider,
        AkRole::List => A11yRole::List,
        AkRole::ListItem => A11yRole::ListItem,
        AkRole::Tab => A11yRole::Tab,
        AkRole::TabList => A11yRole::TabList,
        AkRole::Dialog | AkRole::AlertDialog => A11yRole::Dialog,
        AkRole::Menu => A11yRole::Popover,
        AkRole::MenuItem => A11yRole::Button,
        _ => A11yRole::Panel,
    }
}
