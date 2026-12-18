#![no_main]
//! Evaluates arbitrary bytes as a classic script inside a tightly bounded
//! QuickJS sandbox with a one-node DOM and no network capability.

use std::collections::BTreeMap;

use browser_core::{NodeId, NodeKind, Origin, Url};
use browser_js::{
    ConsoleLevel, ControlSnapshot, FetchId, JsEngine, JsError, JsFetchResult, JsHost,
    JsHostError, JsLimits, QuickJsEngine, StorageKind,
};
use libfuzzer_sys::fuzz_target;

struct FuzzHost {
    root: NodeId,
    next: u64,
    nodes: BTreeMap<NodeId, (Option<NodeId>, String)>,
}

impl FuzzHost {
    fn new() -> Self {
        let root = NodeId::new(1);
        let mut nodes = BTreeMap::new();
        nodes.insert(root, (None, "document".to_owned()));
        Self {
            root,
            next: 2,
            nodes,
        }
    }
}

impl JsHost for FuzzHost {
    fn now_ms(&self) -> u64 {
        0
    }

    fn root_node(&self) -> NodeId {
        self.root
    }

    fn document_url(&self) -> Option<Url> {
        None
    }

    fn node_kind(&self, node: NodeId) -> Option<NodeKind> {
        self.nodes.get(&node).map(|_| NodeKind::Element)
    }

    fn node_tag(&self, node: NodeId) -> Option<String> {
        self.nodes.get(&node).map(|(_, tag)| tag.clone())
    }

    fn node_parent(&self, node: NodeId) -> Option<NodeId> {
        self.nodes.get(&node).and_then(|(parent, _)| *parent)
    }

    fn node_children(&self, _node: NodeId) -> Vec<NodeId> {
        Vec::new()
    }

    fn node_text(&self, _node: NodeId) -> Option<String> {
        Some(String::new())
    }

    fn node_attributes(&self, _node: NodeId) -> Vec<(String, String)> {
        Vec::new()
    }

    fn control(&self, _node: NodeId) -> Option<ControlSnapshot> {
        None
    }

    fn set_control(
        &mut self,
        _node: NodeId,
        _state: ControlSnapshot,
    ) -> Result<(), JsError> {
        Ok(())
    }

    fn focused_node(&self) -> Option<NodeId> {
        None
    }

    fn set_focused_node(&mut self, _node: Option<NodeId>) -> Result<(), JsError> {
        Ok(())
    }

    fn storage_get(
        &mut self,
        _kind: StorageKind,
        _origin: &Origin,
        _key: &str,
    ) -> Result<Option<String>, JsError> {
        Ok(None)
    }

    fn storage_set(
        &mut self,
        _kind: StorageKind,
        _origin: &Origin,
        _key: &str,
        _value: &str,
    ) -> Result<(), JsError> {
        Ok(())
    }

    fn storage_remove(
        &mut self,
        _kind: StorageKind,
        _origin: &Origin,
        _key: &str,
    ) -> Result<(), JsError> {
        Ok(())
    }

    fn storage_clear(&mut self, _kind: StorageKind, _origin: &Origin) -> Result<(), JsError> {
        Ok(())
    }

    fn storage_keys(
        &mut self,
        _kind: StorageKind,
        _origin: &Origin,
    ) -> Result<Vec<String>, JsError> {
        Ok(Vec::new())
    }

    fn create_element(&mut self, tag: &str) -> Result<NodeId, JsError> {
        if self.nodes.len() >= 32 {
            return Err(JsError::Host("fuzz node cap".to_owned()));
        }
        let id = NodeId::new(self.next);
        self.next = self.next.saturating_add(1);
        self.nodes.insert(id, (None, tag.to_owned()));
        Ok(id)
    }

    fn set_text(&mut self, _node: NodeId, _text: &str) -> Result<(), JsError> {
        Ok(())
    }

    fn set_attribute(&mut self, _node: NodeId, _name: &str, _value: &str) -> Result<(), JsError> {
        Ok(())
    }

    fn remove_attribute(&mut self, _node: NodeId, _name: &str) -> Result<(), JsError> {
        Ok(())
    }

    fn append_child(&mut self, _parent: NodeId, _child: NodeId) -> Result<(), JsError> {
        Ok(())
    }

    fn remove_child(&mut self, _parent: NodeId, _child: NodeId) -> Result<(), JsError> {
        Ok(())
    }

    fn console(&mut self, _level: ConsoleLevel, _message: &str) -> Result<(), JsError> {
        Ok(())
    }

    fn request_fetch(
        &mut self,
        _id: FetchId,
        _url: Url,
        _origin: &Url,
    ) -> Result<(), JsHostError> {
        Err(JsHostError {
            message: "no network in fuzz host".to_owned(),
        })
    }

    fn take_fetch_result(&mut self) -> Option<JsFetchResult> {
        None
    }

    fn request_wakeup(&mut self, _at_ms: u64) {}

    fn is_cancelled(&self) -> bool {
        false
    }
}

fn limits() -> JsLimits {
    JsLimits {
        max_heap_bytes: 1024 * 1024,
        max_stack_bytes: 128 * 1024,
        execution_timeout_ms: 10,
        max_timers: 8,
        max_pending_fetches: 2,
        max_console_bytes: 1024,
        max_dom_mutations_per_tick: 16,
    }
}

fuzz_target!(|data: &[u8]| {
    let source = String::from_utf8_lossy(data);
    let Ok(mut engine) = QuickJsEngine::new(limits()) else {
        return;
    };
    let Ok(origin) = Url::parse("https://fuzz.invalid/") else {
        return;
    };
    let host = FuzzHost::new();
    let _ = engine.eval_script(&source, &origin, Box::new(host));
});
