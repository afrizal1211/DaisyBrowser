//! Sandboxed JavaScript engine contracts and the `rquickjs` backend.
//!
//! [`QuickJsEngine`] runs untrusted scripts with a memory cap, a stack cap,
//! an interrupt deadline, bounded timers/fetches/console output, and a
//! capability-based host bridge. It has no filesystem, process,
//! environment, or socket access of its own: network access is only what
//! [`JsHost`] explicitly provides, and the browser host must route it
//! through `browser-net` with a page-initiated context.

#![forbid(unsafe_code)]

mod engine;
mod prelude;
mod shadow;

pub use engine::QuickJsEngine;

use browser_core::{NodeId, NodeKind, Origin, Url};
use thiserror::Error;

/// Errors reported by the script engine.
#[derive(Debug, Error)]
pub enum JsError {
    #[error("script engine not implemented")]
    NotImplemented,
    #[error("script execution failed: {0}")]
    Execution(String),
    #[error("script was terminated")]
    Terminated,
    #[error("script limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("script host bridge failed: {0}")]
    Host(String),
    #[error("invalid script origin: {0}")]
    InvalidOrigin(String),
}

/// Minimal JavaScript value model at the engine boundary.
#[derive(Clone, Debug, PartialEq)]
pub enum JsValue {
    /// `undefined`.
    Undefined,
    /// `null`.
    Null,
    /// Boolean.
    Bool(bool),
    /// Number (IEEE-754 double).
    Number(f64),
    /// String.
    String(String),
    /// Object/array rendered as JSON, bounded by the engine.
    Object(String),
}

/// Listener-registry key for `window` itself (the global object):
/// real shadow handles are small sequential ids, so `u64::MAX`
/// never collides with an element or the document root.
pub const WINDOW_EVENT_HANDLE: u64 = u64::MAX;

/// Hard limits for one sandboxed engine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JsLimits {
    /// QuickJS heap cap in bytes.
    pub max_heap_bytes: usize,
    /// QuickJS stack cap in bytes.
    pub max_stack_bytes: usize,
    /// Wall-clock deadline for one script/timer/event turn.
    pub execution_timeout_ms: u64,
    /// Maximum live timers.
    pub max_timers: usize,
    /// Maximum pending `fetch` requests.
    pub max_pending_fetches: usize,
    /// Maximum console bytes buffered per turn.
    pub max_console_bytes: usize,
    /// Maximum DOM mutations applied per turn.
    pub max_dom_mutations_per_tick: usize,
    /// User prefers a dark color scheme (`prefers-color-scheme`).
    pub prefers_dark: bool,
    /// Viewport width in pixels for `matchMedia`.
    pub viewport_width_px: u32,
    /// Viewport height in pixels for `matchMedia`.
    pub viewport_height_px: u32,
}

impl Default for JsLimits {
    fn default() -> Self {
        Self {
            max_heap_bytes: 64 * 1024 * 1024,
            max_stack_bytes: 1024 * 1024,
            execution_timeout_ms: 250,
            max_timers: 256,
            max_pending_fetches: 16,
            max_console_bytes: 64 * 1024,
            max_dom_mutations_per_tick: 1024,
            prefers_dark: false,
            viewport_width_px: 1280,
            viewport_height_px: 800,
        }
    }
}

impl JsLimits {
    /// Rejects limits that would make the sandbox unbounded or unusable.
    ///
    /// # Errors
    /// Returns [`JsError::LimitExceeded`] when a cap is zero.
    pub fn validate(self) -> Result<Self, JsError> {
        if self.max_heap_bytes == 0
            || self.max_stack_bytes == 0
            || self.execution_timeout_ms == 0
            || self.max_timers == 0
            || self.max_pending_fetches == 0
            || self.max_console_bytes == 0
            || self.max_dom_mutations_per_tick == 0
            || self.viewport_width_px == 0
            || self.viewport_height_px == 0
        {
            return Err(JsError::LimitExceeded(
                "all JsLimits caps must be non-zero".to_owned(),
            ));
        }
        Ok(self)
    }
}

/// Console severity exposed to the host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConsoleLevel {
    /// `console.log`.
    Log,
    /// `console.warn`.
    Warn,
    /// `console.error`.
    Error,
}

/// Identifier for one page-initiated fetch.
pub type FetchId = u64;

/// Bounded response returned to a script.
#[derive(Clone, Debug)]
pub struct JsFetchResponse {
    /// HTTP status.
    pub status: u16,
    /// Final URL after redirects.
    pub final_url: Url,
    /// Response headers in wire order.
    pub headers: Vec<(String, String)>,
    /// Response body, already bounded by the host.
    pub body: Vec<u8>,
}

/// Result of one fetch, delivered back to the engine.
#[derive(Clone, Debug)]
pub struct JsFetchResult {
    /// Request identifier.
    pub id: FetchId,
    /// Response or a sanitized error string.
    pub result: Result<JsFetchResponse, String>,
}

/// Web storage area exposed to scripts.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum StorageKind {
    /// Persistent `localStorage`.
    Local,
    /// Per-tab `sessionStorage`.
    Session,
}

/// Snapshot of one form control at the sandbox boundary.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ControlSnapshot {
    /// Current text/value.
    pub input_value: String,
    /// Checkbox/radio state.
    pub checked: bool,
    /// Selected option index for a `select`.
    pub selected_index: Option<usize>,
}

/// Safe bridge between the sandbox and the browser host.
///
/// The engine only calls this while no JavaScript is executing. Every DOM
/// mutation is bounded by [`JsLimits::max_dom_mutations_per_tick`], and the
/// host is responsible for enforcing its own document limits.
pub trait JsHost: Send {
    /// Monotonic milliseconds used by timers.
    fn now_ms(&self) -> u64;
    /// Root document node.
    fn root_node(&self) -> NodeId;
    /// Current document URL, if any.
    fn document_url(&self) -> Option<Url>;
    /// Kind of a node.
    fn node_kind(&self, node: NodeId) -> Option<NodeKind>;
    /// Tag name for an element node.
    fn node_tag(&self, node: NodeId) -> Option<String>;
    /// Parent node.
    fn node_parent(&self, node: NodeId) -> Option<NodeId>;
    /// Direct children in document order.
    fn node_children(&self, node: NodeId) -> Vec<NodeId>;
    /// Concatenated text content.
    fn node_text(&self, node: NodeId) -> Option<String>;
    /// All attributes of one node.
    fn node_attributes(&self, node: NodeId) -> Vec<(String, String)>;

    /// Form-control snapshot, when `node` is a control.
    fn control(&self, node: NodeId) -> Option<ControlSnapshot>;
    /// Updates one form control.
    fn set_control(&mut self, node: NodeId, state: ControlSnapshot) -> Result<(), JsError>;
    /// Currently focused form control.
    fn focused_node(&self) -> Option<NodeId>;
    /// Changes focus; `None` clears it.
    fn set_focused_node(&mut self, node: Option<NodeId>) -> Result<(), JsError>;

    /// Requests navigation to `url` (from `location.assign`, `location.replace`,
    /// or assignment to `location.href`). Hosts that can navigate
    /// override this; the default ignores the request.
    fn navigate(&mut self, _url: &str) {}

    /// Creates a detached text node (for `createTextNode` / fragment import).
    /// Default: unsupported.
    fn create_text_node(&mut self, _text: &str) -> Result<NodeId, JsError> {
        Err(JsError::Host("create_text_node not supported".to_owned()))
    }

    /// Reads one web-storage key for `origin`.
    fn storage_get(
        &mut self,
        kind: StorageKind,
        origin: &Origin,
        key: &str,
    ) -> Result<Option<String>, JsError>;
    /// Writes one web-storage key for `origin`.
    fn storage_set(
        &mut self,
        kind: StorageKind,
        origin: &Origin,
        key: &str,
        value: &str,
    ) -> Result<(), JsError>;
    /// Removes one web-storage key for `origin`.
    fn storage_remove(
        &mut self,
        kind: StorageKind,
        origin: &Origin,
        key: &str,
    ) -> Result<(), JsError>;
    /// Clears one storage area for `origin`.
    fn storage_clear(&mut self, kind: StorageKind, origin: &Origin) -> Result<(), JsError>;
    /// Lists keys in deterministic order.
    fn storage_keys(&mut self, kind: StorageKind, origin: &Origin) -> Result<Vec<String>, JsError>;

    /// Creates a detached element.
    fn create_element(&mut self, tag: &str) -> Result<NodeId, JsError>;
    /// Replaces a node's text content.
    fn set_text(&mut self, node: NodeId, text: &str) -> Result<(), JsError>;
    /// Sets an attribute.
    fn set_attribute(&mut self, node: NodeId, name: &str, value: &str) -> Result<(), JsError>;
    /// Removes an attribute.
    fn remove_attribute(&mut self, node: NodeId, name: &str) -> Result<(), JsError>;
    /// Attaches an existing node under a parent.
    fn append_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), JsError>;
    /// Detaches a child from a parent.
    fn remove_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), JsError>;

    /// Receives bounded console output.
    fn console(&mut self, level: ConsoleLevel, message: &str) -> Result<(), JsError>;
    /// Starts a page-initiated fetch. The host must apply SSRF and CORS
    /// policy and honour its cancellation token.
    fn request_fetch(&mut self, id: FetchId, url: Url, origin: &Url) -> Result<(), JsHostError>;

    /// Full fetch with method/headers/body (used by `fetch()` init
    /// and `XMLHttpRequest`). Default delegates to the GET-only
    /// [`JsHost::request_fetch`] so existing hosts keep compiling.
    fn request_fetch_full(
        &mut self,
        id: FetchId,
        url: Url,
        origin: &Url,
        _method: &str,
        _headers: Vec<(String, String)>,
        _body: Option<Vec<u8>>,
    ) -> Result<(), JsHostError> {
        self.request_fetch(id, url, origin)
    }
    /// Non-blocking fetch completion poll.
    fn take_fetch_result(&mut self) -> Option<JsFetchResult>;
    /// Requests that the host wake the event loop at `at_ms`.
    fn request_wakeup(&mut self, at_ms: u64);
    /// True when the tab/load was stopped or closed.
    fn is_cancelled(&self) -> bool;
}

/// Host-side fetch rejection that is safe to surface to a script.
#[derive(Clone, Debug)]
pub struct JsHostError {
    /// Short sanitized reason.
    pub message: String,
}

/// Object-safe engine contract for the sandboxed event loop.
pub trait JsEngine {
    /// Creates an engine with validated limits.
    fn new(limits: JsLimits) -> Result<Self, JsError>
    where
        Self: Sized;

    /// Evaluates one script in `origin_url`'s origin.
    fn eval_script(
        &mut self,
        source: &str,
        origin_url: &Url,
        host: Box<dyn JsHost>,
    ) -> Result<JsValue, JsError>;

    /// Dispatches a DOM event to listeners registered on `node_id`.
    fn dispatch_event(
        &mut self,
        node_id: NodeId,
        event_type: &str,
        host: Box<dyn JsHost>,
    ) -> Result<(), JsError>;

    /// Like [`JsEngine::dispatch_event`], but reports whether any
    /// listener called `preventDefault()` on the event object.
    /// Default implementation never reports prevention.
    fn dispatch_event_prevented(
        &mut self,
        node_id: NodeId,
        event_type: &str,
        host: Box<dyn JsHost>,
    ) -> Result<bool, JsError> {
        self.dispatch_event(node_id, event_type, host)
            .map(|()| false)
    }

    /// Runs due timers and pending promise jobs.
    fn tick_timers(&mut self, now_ms: u64, host: Box<dyn JsHost>) -> Result<(), JsError>;

    /// Drops timers, listeners, pending fetches, and marks the engine
    /// cancelled until [`JsEngine::reset`].
    fn cancel_all(&mut self);

    /// Clears sandbox state and allows the engine to be reused.
    fn reset(&mut self);
}

/// Object-safe sandboxed script engine interface kept for the Phase 0 API.
///
/// New code should use [`JsEngine`] and [`QuickJsEngine`].
pub trait ScriptEngine: Send + Sync {
    /// Evaluates a script in the sandbox and returns its completion value.
    fn evaluate(&self, source: &str) -> Result<JsValue, JsError>;

    /// Returns true when this engine runs without host capabilities.
    /// Required (no default): every implementation must state its
    /// sandbox posture explicitly.
    fn is_sandboxed(&self) -> bool;

    /// Releases engine resources. Must be safe to call more than once.
    fn shutdown(&mut self);
}

/// Stub engine: empty scripts yield `undefined`, anything else is
/// reported as not implemented. Holds no state.
#[derive(Clone, Copy, Debug, Default)]
pub struct NullScriptEngine;

impl ScriptEngine for NullScriptEngine {
    fn is_sandboxed(&self) -> bool {
        true
    }

    fn evaluate(&self, source: &str) -> Result<JsValue, JsError> {
        if source.trim().is_empty() {
            Ok(JsValue::Undefined)
        } else {
            Err(JsError::NotImplemented)
        }
    }

    fn shutdown(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_engine_is_sandboxed_stub() {
        let mut engine = NullScriptEngine;
        assert!(engine.is_sandboxed());
        assert_eq!(engine.evaluate("").ok(), Some(JsValue::Undefined));
        assert!(matches!(
            engine.evaluate("1 + 1"),
            Err(JsError::NotImplemented)
        ));
        engine.shutdown();
    }

    #[test]
    fn zero_limits_are_rejected() {
        let limits = JsLimits {
            max_heap_bytes: 0,
            ..JsLimits::default()
        };
        assert!(limits.validate().is_err());
    }
}
