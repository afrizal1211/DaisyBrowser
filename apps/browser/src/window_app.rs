//! Interactive window wiring (feature `window`): navigation worker
//! thread, app window delegate, and CPU/GPU frame presenters.
//!
//! The worker owns a tokio runtime and performs loads sequentially
//! (one navigation at a time); results travel back over bounded
//! channels as `NavEvent`s plus fully laid-out `LoadedPage`s. Tab ids
//! in the worker are its own allocation space: explicit-tab commands
//! register the UI-provided id on first sight, while tab-less commands
//! resolve against the worker's active tab.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use browser_core::async_rt::{bounded_channel, BoundedReceiver, BoundedSender};
use browser_core::{
    Bookmark, CancellationToken, ContainerId, DomTree, GroupColor, HandoffCommand, HandoffPolicy,
    HistoryEntry, NavEvent, NodeId, Origin, PermissionKind, Rect, ResourceId, ResourceLimits,
    SitePrefs, Size, TabGroupId, TabId, TabIdGenerator, TabMode, UiPreferences, Url,
};
use browser_css::{MediaContext, StyleMap};
use browser_dom::HtmlParser as _;
use browser_js::{
    ControlSnapshot, JsEngine, JsError, JsFetchResponse, JsFetchResult, JsHost, JsHostError,
    JsLimits, QuickJsEngine, StorageKind, WINDOW_EVENT_HANDLE,
};
use browser_layout::LayoutEngine as _;
#[cfg(feature = "backend-cpu")]
use browser_paint::cpu::CpuRenderer;
use browser_paint::DisplayCommand;
use browser_ui::{
    build_chrome_display_list, chrome_geometry, BackendKind, FramePresenter, GpuPreference,
    NavTransport, PageSurfaceData, ScrollState, SmoothScroller, TabSummary, UiAction, UiError,
    UiState, WindowConfig, WindowDelegate,
};
use winit::window::Window;

use super::{collect_img_resources_with, load_stylesheets_with, resolve_local_path, signature_of};

enum WorkerCommand {
    NavigateActive {
        url: Url,
    },
    NavigateTab {
        tab: TabId,
        url: Url,
    },
    GoBackActive,
    GoForwardActive,
    ReloadActive,
    StopActive,
    NewTab {
        tab: TabId,
        url: Option<Url>,
        mode: TabMode,
    },
    CloseTab {
        tab: TabId,
    },
    ActivateTab {
        tab: TabId,
    },
    Download {
        url: Url,
        filename: Option<String>,
    },
    DownloadConfirmed {
        tab: TabId,
        url: Url,
        filename: String,
    },
    Shutdown,
}

struct WorkerTab {
    history: Vec<Url>,
    index: usize,
}

type JsQueues = (
    Arc<Mutex<VecDeque<JsFetchResult>>>,
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<VecDeque<Url>>>,
);

struct HibernatedTab {
    url: Url,
    title: String,
    scroll_y: f32,
    container_id: ContainerId,
}

struct LoadedPage {
    title: String,
    document: Arc<Mutex<browser_dom::Document>>,
    engine: Option<Arc<Mutex<QuickJsEngine>>>,
    js_token: CancellationToken,
    js_pending: Arc<Mutex<VecDeque<JsFetchResult>>>,
    js_nav: Arc<Mutex<VecDeque<Url>>>,
    devtools_console: Arc<Mutex<Vec<String>>>,
    devtools_network: Arc<Mutex<Vec<String>>>,
    styles: StyleMap,
    sheets: Vec<browser_css::Stylesheet>,
    base_url: Url,
    images: super::CollectedImageResources,
    surface: PageSurfaceData,
    layout_tree: browser_layout::LayoutTree,
    viewport: Size,
    js_dirty: bool,
}

fn document_title_text(doc: &browser_dom::Document) -> String {
    let mut stack: Vec<NodeId> = vec![doc.root_id()];
    while let Some(id) = stack.pop() {
        if let Some(node) = doc.node(id) {
            if let browser_dom::NodePayload::Element(data) = &node.payload {
                if data.tag.eq_ignore_ascii_case("title") {
                    return doc.text_content(id).unwrap_or_default().trim().to_owned();
                }
            }
        }
        let mut children = doc.child_ids(id);
        children.reverse();
        stack.extend(children);
    }
    String::new()
}

fn now_ms_pub() -> u64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(elapsed) => u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        Err(_) => 0,
    }
}

/// Forwards download lifecycle events to the UI thread as
/// status-bar lines. `try_send` keeps the observer non-blocking
/// (the net engine requires cheap sinks); a full channel drops
/// progress ticks, never the completion line if it fits later.
struct DownloadForwarder {
    tx: BoundedSender<NavEvent>,
    tab: TabId,
}

impl browser_core::DownloadObserver for DownloadForwarder {
    fn on_event(&mut self, event: &browser_core::DownloadEvent) {
        use browser_core::DownloadEvent;
        let send = |message: String| {
            let _ = self.tx.try_send(NavEvent::DownloadProgress {
                tab: self.tab,
                message,
            });
        };
        match event {
            DownloadEvent::Started { path, .. } => {
                send(format!("Downloading {}", file_name_of(path)));
            }
            DownloadEvent::Progress(progress) => {
                send(format_download_progress(
                    progress.downloaded,
                    progress.total,
                ));
            }
            DownloadEvent::Completed { path, .. } => {
                let _ = self.tx.try_send(NavEvent::DownloadFinished {
                    tab: self.tab,
                    message: format!("Downloaded to {path}"),
                });
            }
            DownloadEvent::Cancelled { .. } => {
                let _ = self.tx.try_send(NavEvent::DownloadFinished {
                    tab: self.tab,
                    message: "Download cancelled".to_owned(),
                });
            }
            DownloadEvent::Failed { message, .. } => {
                let _ = self.tx.try_send(NavEvent::DownloadFinished {
                    tab: self.tab,
                    message: format!("Download failed: {message}"),
                });
            }
        }
    }
}

fn file_name_of(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned())
}

fn format_download_progress(downloaded: u64, total: Option<u64>) -> String {
    match total {
        Some(total) if total > 0 => {
            format!("Downloading {} / {} bytes", downloaded, total)
        }
        _ => format!("Downloading {} bytes", downloaded),
    }
}

/// `~/Downloads` (created by the download engine on demand);
/// falls back to the working directory without a HOME.
fn download_directory() -> String {
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => std::path::Path::new(&home)
            .join("Downloads")
            .to_string_lossy()
            .into_owned(),
        _ => ".".to_owned(),
    }
}

/// Host bridge handed to the JS engine for one page/script turn.
struct AppJsHost {
    client: Arc<browser_net::TabbedNetClient>,
    tab: TabId,
    token: CancellationToken,
    runtime: tokio::runtime::Handle,
    doc: Arc<Mutex<browser_dom::Document>>,
    origin: Url,
    pending: Arc<Mutex<VecDeque<JsFetchResult>>>,
    mutated: Arc<AtomicBool>,
    storage_hub: Arc<StorageHub>,
    devtools_console: Arc<Mutex<Vec<String>>>,
    devtools_network: Arc<Mutex<Vec<String>>>,
    nav_pending: Arc<Mutex<VecDeque<Url>>>,
}

/// Shared web-storage routing (Fase 9): one persistent instance for
/// normal tabs, one ephemeral instance per private tab.
struct StorageHub {
    normal: Arc<browser_storage::OriginStorage>,
    private: Mutex<BTreeMap<TabId, Arc<browser_storage::OriginStorage>>>,
}

impl StorageHub {
    fn new(root: PathBuf) -> Self {
        Self {
            normal: Arc::new(browser_storage::OriginStorage::persistent(
                root,
                browser_storage::StorageQuota::default(),
            )),
            private: Mutex::new(BTreeMap::new()),
        }
    }

    /// RAM-only hub for tests (no disk root).
    #[cfg(test)]
    fn ephemeral_hub() -> Arc<Self> {
        Arc::new(Self {
            normal: Arc::new(browser_storage::OriginStorage::private(
                browser_storage::StorageQuota::default(),
            )),
            private: Mutex::new(BTreeMap::new()),
        })
    }

    /// Storage for `tab` under `mode`; private instances are created
    /// lazily and dropped by [`StorageHub::drop_tab`].
    fn for_tab(&self, tab: TabId, mode: TabMode) -> Arc<browser_storage::OriginStorage> {
        match mode {
            TabMode::Normal => Arc::clone(&self.normal),
            TabMode::Private => {
                let mut instances = match self.private.lock() {
                    Ok(guard) => guard,
                    Err(poison) => poison.into_inner(),
                };
                Arc::clone(instances.entry(tab).or_insert_with(|| {
                    Arc::new(browser_storage::OriginStorage::private(
                        browser_storage::StorageQuota::default(),
                    ))
                }))
            }
        }
    }

    /// Drops all per-tab storage state (session data and, for private
    /// tabs, the whole ephemeral instance).
    fn drop_tab(&self, tab: TabId) {
        let _ = self.normal.close_tab(tab);
        if let Ok(mut instances) = self.private.lock() {
            instances.remove(&tab);
        }
    }
}

/// Default hub rooted under the configured browser storage directory.
fn default_storage_hub() -> Arc<StorageHub> {
    let root = storage_root_path()
        .map(|root| root.join("web-storage"))
        .unwrap_or_else(|_| std::env::temp_dir().join("browser-web-storage"));
    Arc::new(StorageHub::new(root))
}

/// Namespaces a session-storage key by origin. `Origin::key()` is
/// URL-derived and cannot contain the \u{1f} separator, so the split
/// is unambiguous and origins cannot read each other's session data.
fn session_storage_key(origin: &Origin, key: &str) -> String {
    format!("{}\u{1f}{}", origin.key(), key)
}

impl AppJsHost {
    /// Rejects storage calls whose origin is not the document's own
    /// origin (Fase 9 same-origin gate at the host boundary).
    fn checked_origin(&self, origin: &Origin) -> Result<(), JsError> {
        let expected = Origin::from_url(&self.origin)
            .ok_or_else(|| JsError::Host("opaque document origin".to_owned()))?;
        if expected != *origin {
            return Err(JsError::Host("storage origin mismatch".to_owned()));
        }
        Ok(())
    }

    /// Resolves storage per operation so a mid-turn mode switch
    /// takes effect immediately instead of writing through the
    /// mode snapshot captured when the host was built.
    fn storage(&self) -> Arc<browser_storage::OriginStorage> {
        self.storage_hub
            .for_tab(self.tab, self.client.tab_mode(self.tab))
    }

    fn spawn_fetch_request(
        &mut self,
        id: browser_js::FetchId,
        request: browser_core::FetchRequest,
        origin: &Url,
    ) -> Result<(), JsHostError> {
        let url = request.url.clone();
        if self.token.is_cancelled() {
            return Err(JsHostError {
                message: "cancelled".to_owned(),
            });
        }
        let same_origin = url.scheme() == origin.scheme()
            && url.host_str() == origin.host_str()
            && url.port_or_known_default() == origin.port_or_known_default();
        if !same_origin {
            return Err(JsHostError {
                message: "cross-origin fetch blocked".to_owned(),
            });
        }
        let client = Arc::clone(&self.client);
        let pending = Arc::clone(&self.pending);
        let network = Arc::clone(&self.devtools_network);
        let token = self.token.clone();
        let tab = self.tab;
        let origin = origin.clone();
        if let Ok(mut lines) = network.lock() {
            if lines.len() < 500 {
                lines.push(format!("{} {url}", request.method.as_str()));
            }
        }
        self.runtime.spawn(async move {
            let result = client
                .fetch_for_tab_ctx_same_origin(
                    tab,
                    &request,
                    browser_net::client::FetchContext::PageInitiated,
                    &token,
                    &origin,
                )
                .await;
            let js_result = match result {
                Ok(response) => Ok(JsFetchResponse {
                    status: response.status,
                    final_url: response.final_url,
                    headers: response
                        .headers
                        .into_iter()
                        .filter(|(name, _)| !browser_net::is_sensitive_header(name))
                        .collect(),
                    body: response.body,
                }),
                Err(err) => Err(err.to_string()),
            };
            if let Ok(mut lines) = network.lock() {
                if lines.len() < 500 {
                    lines.push(match &js_result {
                        Ok(response) => format!("{} {}", response.status, response.final_url),
                        Err(error) => format!("error {error}"),
                    });
                }
            }
            if let Ok(mut queue) = pending.lock() {
                queue.push_back(JsFetchResult {
                    id,
                    result: js_result,
                });
            }
        });
        Ok(())
    }

    fn lock_doc(&self) -> Result<std::sync::MutexGuard<'_, browser_dom::Document>, JsError> {
        self.doc
            .lock()
            .map_err(|_| JsError::Host("document lock poisoned".to_owned()))
    }
}

impl JsHost for AppJsHost {
    fn now_ms(&self) -> u64 {
        now_ms_pub()
    }

    fn root_node(&self) -> NodeId {
        match self.lock_doc() {
            Ok(doc) => doc.root_id(),
            Err(_) => NodeId::new(1),
        }
    }

    fn document_url(&self) -> Option<Url> {
        Some(self.origin.clone())
    }

    fn node_kind(&self, node: NodeId) -> Option<browser_core::NodeKind> {
        match self.lock_doc() {
            Ok(doc) => doc.node_kind(node),
            Err(_) => None,
        }
    }

    fn node_tag(&self, node: NodeId) -> Option<String> {
        let doc = self.lock_doc().ok()?;
        match doc.node(node).map(|found| &found.payload) {
            Some(browser_dom::NodePayload::Element(data)) => Some(data.tag.clone()),
            _ => None,
        }
    }

    fn node_parent(&self, node: NodeId) -> Option<NodeId> {
        match self.lock_doc() {
            Ok(doc) => doc.parent_id(node),
            Err(_) => None,
        }
    }

    fn node_children(&self, node: NodeId) -> Vec<NodeId> {
        match self.lock_doc() {
            Ok(doc) => doc.child_ids(node),
            Err(_) => Vec::new(),
        }
    }

    fn node_text(&self, node: NodeId) -> Option<String> {
        match self.lock_doc() {
            Ok(doc) => doc.text_content(node),
            Err(_) => None,
        }
    }

    fn node_attributes(&self, node: NodeId) -> Vec<(String, String)> {
        let Ok(doc) = self.lock_doc() else {
            return Vec::new();
        };
        match doc.node(node).map(|found| &found.payload) {
            Some(browser_dom::NodePayload::Element(data)) => data
                .attributes
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn control(&self, node: NodeId) -> Option<ControlSnapshot> {
        let document = self.lock_doc().ok()?;
        let state = document.form_state().control(node);
        Some(ControlSnapshot {
            input_value: state.input_value,
            checked: state.checked,
            selected_index: state.selected_index,
        })
    }

    fn set_control(&mut self, node: NodeId, state: ControlSnapshot) -> Result<(), JsError> {
        let mut document = self.lock_doc()?;
        document.form_state_mut().set_control(
            node,
            browser_core::FormControlState {
                input_value: state.input_value,
                checked: state.checked,
                selected_index: state.selected_index,
            },
        );
        Ok(())
    }

    fn focused_node(&self) -> Option<NodeId> {
        self.lock_doc()
            .ok()
            .and_then(|document| document.form_state().focused_node)
    }

    fn set_focused_node(&mut self, node: Option<NodeId>) -> Result<(), JsError> {
        self.lock_doc()?.form_state_mut().set_focused(node);
        Ok(())
    }

    fn navigate(&mut self, url: &str) {
        if let Ok(absolute) = self.origin.join(url) {
            if let Ok(mut queue) = self.nav_pending.lock() {
                if queue.len() >= 8 {
                    queue.pop_front();
                }
                queue.push_back(absolute);
            }
        }
    }

    fn create_text_node(&mut self, text: &str) -> Result<NodeId, JsError> {
        self.lock_doc()?
            .create_text_node(text)
            .map_err(|err| JsError::Host(err.to_string()))
    }

    fn storage_get(
        &mut self,
        kind: StorageKind,
        origin: &Origin,
        key: &str,
    ) -> Result<Option<String>, JsError> {
        self.checked_origin(origin)?;
        let map_err = |err: browser_storage::OriginStorageError| JsError::Host(err.to_string());
        match kind {
            StorageKind::Local => self.storage().local().get(origin, key).map_err(map_err),
            StorageKind::Session => self
                .storage()
                .session()
                .get(self.tab, &session_storage_key(origin, key))
                .map_err(map_err),
        }
    }

    fn storage_set(
        &mut self,
        kind: StorageKind,
        origin: &Origin,
        key: &str,
        value: &str,
    ) -> Result<(), JsError> {
        self.checked_origin(origin)?;
        let map_err = |err: browser_storage::OriginStorageError| JsError::Host(err.to_string());
        match kind {
            StorageKind::Local => self
                .storage()
                .local()
                .set(origin, key, value)
                .map_err(map_err),
            StorageKind::Session => self
                .storage()
                .session()
                .set(self.tab, &session_storage_key(origin, key), value)
                .map_err(map_err),
        }
    }

    fn storage_remove(
        &mut self,
        kind: StorageKind,
        origin: &Origin,
        key: &str,
    ) -> Result<(), JsError> {
        self.checked_origin(origin)?;
        let map_err = |err: browser_storage::OriginStorageError| JsError::Host(err.to_string());
        match kind {
            StorageKind::Local => {
                let _removed = self
                    .storage()
                    .local()
                    .remove(origin, key)
                    .map_err(map_err)?;
                Ok(())
            }
            StorageKind::Session => {
                let _removed = self
                    .storage()
                    .session()
                    .remove(self.tab, &session_storage_key(origin, key))
                    .map_err(map_err)?;
                Ok(())
            }
        }
    }

    fn storage_clear(&mut self, kind: StorageKind, origin: &Origin) -> Result<(), JsError> {
        self.checked_origin(origin)?;
        let map_err = |err: browser_storage::OriginStorageError| JsError::Host(err.to_string());
        match kind {
            StorageKind::Local => {
                let _cleared = self
                    .storage()
                    .local()
                    .clear_origin(origin)
                    .map_err(map_err)?;
                Ok(())
            }
            StorageKind::Session => {
                let prefix = format!("{}\u{1f}", origin.key());
                let all = self.storage().session().keys(self.tab).map_err(map_err)?;
                for key in all.iter().filter(|key| key.starts_with(&prefix)) {
                    let _removed = self
                        .storage()
                        .session()
                        .remove(self.tab, key)
                        .map_err(map_err)?;
                }
                Ok(())
            }
        }
    }

    fn storage_keys(&mut self, kind: StorageKind, origin: &Origin) -> Result<Vec<String>, JsError> {
        self.checked_origin(origin)?;
        let map_err = |err: browser_storage::OriginStorageError| JsError::Host(err.to_string());
        match kind {
            StorageKind::Local => self.storage().local().keys(origin).map_err(map_err),
            StorageKind::Session => {
                let prefix = format!("{}\u{1f}", origin.key());
                let all = self.storage().session().keys(self.tab).map_err(map_err)?;
                Ok(all
                    .iter()
                    .filter_map(|key| key.strip_prefix(&prefix).map(ToOwned::to_owned))
                    .collect())
            }
        }
    }

    fn create_element(&mut self, tag: &str) -> Result<NodeId, JsError> {
        let result = self
            .lock_doc()?
            .create_element(tag)
            .map_err(|err| JsError::Host(err.to_string()));
        if result.is_ok() {
            self.mutated.store(true, Ordering::Relaxed);
        }
        result
    }

    fn set_text(&mut self, node: NodeId, text: &str) -> Result<(), JsError> {
        let result = self
            .lock_doc()?
            .set_text(node, text)
            .map_err(|err| JsError::Host(err.to_string()));
        if result.is_ok() {
            self.mutated.store(true, Ordering::Relaxed);
        }
        result
    }

    fn set_attribute(&mut self, node: NodeId, name: &str, value: &str) -> Result<(), JsError> {
        let result = self
            .lock_doc()?
            .set_attribute(node, name, value)
            .map_err(|err| JsError::Host(err.to_string()));
        if result.is_ok() {
            self.mutated.store(true, Ordering::Relaxed);
        }
        result
    }

    fn remove_attribute(&mut self, node: NodeId, name: &str) -> Result<(), JsError> {
        let result = self
            .lock_doc()?
            .remove_attribute(node, name)
            .map_err(|err| JsError::Host(err.to_string()));
        if result.is_ok() {
            self.mutated.store(true, Ordering::Relaxed);
        }
        result
    }

    fn append_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), JsError> {
        let result = self
            .lock_doc()?
            .append_existing_child(parent, child)
            .map_err(|err| JsError::Host(err.to_string()));
        if result.is_ok() {
            self.mutated.store(true, Ordering::Relaxed);
        }
        result
    }

    fn remove_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), JsError> {
        let result = self
            .lock_doc()?
            .remove_child(parent, child)
            .map_err(|err| JsError::Host(err.to_string()));
        if result.is_ok() {
            self.mutated.store(true, Ordering::Relaxed);
        }
        result
    }

    fn console(&mut self, level: browser_js::ConsoleLevel, message: &str) -> Result<(), JsError> {
        eprintln!("[js:{level:?}] {message}");
        if let Ok(mut lines) = self.devtools_console.lock() {
            if lines.len() < 500 {
                lines.push(format!("[{level:?}] {message}"));
            }
        }
        Ok(())
    }

    fn request_fetch(
        &mut self,
        id: browser_js::FetchId,
        url: Url,
        origin: &Url,
    ) -> Result<(), JsHostError> {
        self.spawn_fetch_request(id, browser_core::FetchRequest::get(url), origin)
    }

    fn request_fetch_full(
        &mut self,
        id: browser_js::FetchId,
        url: Url,
        origin: &Url,
        method: &str,
        headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
    ) -> Result<(), JsHostError> {
        let method = match method {
            "GET" => browser_core::HttpMethod::Get,
            "HEAD" => browser_core::HttpMethod::Head,
            "POST" => browser_core::HttpMethod::Post,
            "PUT" => browser_core::HttpMethod::Put,
            "DELETE" => browser_core::HttpMethod::Delete,
            other => browser_core::HttpMethod::Other(other.to_owned()),
        };
        // Forbidden header names scripts must not set directly; the
        // client layer owns Cookie/Origin and recomputes them.
        let headers: Vec<(String, String)> = headers
            .into_iter()
            .filter(|(name, _)| {
                !matches!(
                    name.to_ascii_lowercase().as_str(),
                    "host" | "cookie" | "origin" | "content-length" | "connection"
                )
            })
            .collect();
        let request = browser_core::FetchRequest {
            url,
            method,
            headers,
            body,
        };
        self.spawn_fetch_request(id, request, origin)
    }

    fn take_fetch_result(&mut self) -> Option<JsFetchResult> {
        match self.pending.lock() {
            Ok(mut queue) => queue.pop_front(),
            Err(_) => None,
        }
    }

    fn request_wakeup(&mut self, _at_ms: u64) {}

    fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }
}

/// Fetched document: body, final URL, status, response headers.
type FetchedPage = Result<(Vec<u8>, Url, u16, Vec<(String, String)>), String>;

struct Worker {
    tabs: BTreeMap<TabId, WorkerTab>,
    active: Option<TabId>,
    next_tab: TabIdGenerator,
    limits: ResourceLimits,
    client: Arc<browser_net::TabbedNetClient>,
    runtime: tokio::runtime::Runtime,
    cmd_rx: BoundedReceiver<WorkerCommand>,
    pending: VecDeque<WorkerCommand>,
    current_cancel: Option<(TabId, CancellationToken)>,
    event_tx: BoundedSender<NavEvent>,
    frame_tx: BoundedSender<LoadedPage>,
    storage_hub: Arc<StorageHub>,
    meta_refresh_hops: BTreeMap<TabId, u32>,
    prefers_dark: bool,
}

impl Worker {
    fn register_tab(&mut self, tab: TabId) {
        self.next_tab.observe(tab);
        self.tabs.entry(tab).or_insert(WorkerTab {
            history: Vec::new(),
            index: 0,
        });
    }

    fn send_event(&self, event: NavEvent) {
        let _ = self.event_tx.blocking_send(event);
    }

    /// Runs an approved download on the worker runtime, forwarding
    /// throttled progress to the UI thread as status-bar lines.
    fn run_download(&mut self, tab: TabId, url: &Url, filename: &str) {
        if url.scheme() != "http" && url.scheme() != "https" {
            self.send_event(NavEvent::DownloadFinished {
                tab,
                message: format!("Download failed: unsupported URL scheme: {}", url.scheme()),
            });
            return;
        }
        let directory = download_directory();
        let request = browser_core::DownloadRequest {
            url: url.clone(),
            suggested_name: browser_core::sanitize_download_filename(filename),
            directory,
        };
        let token = CancellationToken::new();
        self.current_cancel = Some((tab, token.clone()));
        let mut observer = DownloadForwarder {
            tx: self.event_tx.clone(),
            tab,
        };
        let client = Arc::clone(&self.client);
        let result =
            self.runtime
                .block_on(client.download_for_tab(tab, &request, &mut observer, &token));
        self.current_cancel = None;
        // download_loop emits Completed itself on success; errors are
        // emitted by download_for_tab_ctx. Nothing else to forward.
        let _ = result;
    }

    fn fetch_url(&self, tab: TabId, url: &Url) -> FetchedPage {
        if url.scheme() == "file" {
            let path = resolve_local_path(url)?;
            let bytes = super::read_bounded_bytes(&path, self.limits.max_response_bytes)?;
            return Ok((bytes, url.clone(), 200, Vec::new()));
        }
        if url.scheme() == "http" || url.scheme() == "https" {
            let request = browser_core::FetchRequest::get(url.clone());
            let response = self
                .runtime
                .block_on(self.client.fetch_for_tab(tab, &request))
                .map_err(|err| err.to_string())?;
            return Ok((
                response.body,
                response.final_url,
                response.status,
                response.headers,
            ));
        }
        Err(format!("unsupported URL scheme: {}", url.scheme()))
    }

    fn next_command(&mut self) -> Option<WorkerCommand> {
        match self.pending.pop_front() {
            Some(command) => Some(command),
            None => self.cmd_rx.blocking_recv(),
        }
    }

    /// Drains every currently-queued command (pending stash first,
    /// then the channel) looking for `StopActive`. Non-stop commands
    /// are restored to `pending` in FIFO order. Returns true when a
    /// stop was consumed. Polling the stash alone would starve stops
    /// arriving later on the channel behind a rotating pending entry.
    fn poll_stop(&mut self) -> bool {
        let mut queued: VecDeque<WorkerCommand> = std::mem::take(&mut self.pending);
        while let Ok(command) = self.cmd_rx.try_recv() {
            queued.push_back(command);
        }
        let mut saw_stop = false;
        let mut keep: VecDeque<WorkerCommand> = VecDeque::new();
        for command in queued {
            if matches!(command, WorkerCommand::StopActive) {
                saw_stop = true;
            } else {
                keep.push_back(command);
            }
        }
        self.pending = keep;
        saw_stop
    }

    /// Fetches an http(s) URL as a cancellable task: polls completion
    /// every 10ms so a queued `StopActive` cancels the token and aborts
    /// the task; other commands received mid-flight are stashed in
    /// `pending` and processed after this navigation settles.
    fn fetch_remote_cancellable(&mut self, tab: TabId, url: &Url) -> FetchedPage {
        let token = CancellationToken::new();
        self.current_cancel = Some((tab, token.clone()));
        let client = Arc::clone(&self.client);
        let request = browser_core::FetchRequest::get(url.clone());
        let task_token = token.clone();
        let handle = self.runtime.spawn(async move {
            client
                .fetch_for_tab_ctx(
                    tab,
                    &request,
                    browser_net::client::FetchContext::UserInitiated,
                    &task_token,
                )
                .await
        });

        loop {
            if handle.is_finished() {
                self.current_cancel = None;
                let joined = self.runtime.block_on(handle);
                return match joined {
                    Ok(Ok(response)) => Ok((
                        response.body,
                        response.final_url,
                        response.status,
                        response.headers,
                    )),
                    Ok(Err(err)) => Err(err.to_string()),
                    Err(join_err) => Err(format!("fetch task ended: {join_err}")),
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            if token.is_cancelled() {
                handle.abort();
                self.current_cancel = None;
                return Err("cancelled by user".to_owned());
            }
            if self.poll_stop() {
                token.cancel();
                handle.abort();
                self.current_cancel = None;
                return Err("cancelled by user".to_owned());
            }
        }
    }

    /// Collects inline and external `<script>` sources in document
    /// order (bounded counts/sizes; external fetches are
    /// page-initiated). Returns sources paired with the final URL.
    fn collect_scripts(
        &self,
        doc: &browser_dom::Document,
        base: &Url,
        tab: TabId,
        token: &CancellationToken,
    ) -> Vec<(String, Url)> {
        const MAX_SCRIPTS: usize = 64;
        const MAX_SCRIPT_BYTES: usize = 2 * 1024 * 1024;
        const MAX_TOTAL_SCRIPT_BYTES: usize = 8 * 1024 * 1024;
        let mut sources: Vec<(String, Url)> = Vec::new();
        let mut total_bytes: usize = 0;
        // Fase 9: CSP captured from the navigation response gates
        // script loads (connect-src is enforced in the net client).
        let csp_data = self.client.csp_for_tab(tab);
        let doc_origin = Origin::from_url(base);
        let mut stack: Vec<NodeId> = vec![doc.root_id()];
        while let Some(id) = stack.pop() {
            if sources.len() >= MAX_SCRIPTS || token.is_cancelled() {
                break;
            }
            let mut inert = false;
            if let Some(node) = doc.node(id) {
                if let browser_dom::NodePayload::Element(data) = &node.payload {
                    if data.tag.eq_ignore_ascii_case("template") {
                        inert = true;
                    }
                    if data.tag.eq_ignore_ascii_case("script") {
                        let script_type = data.get_attribute("type").unwrap_or("text/javascript");
                        let is_classic = script_type.is_empty()
                            || script_type.eq_ignore_ascii_case("text/javascript")
                            || script_type.eq_ignore_ascii_case("application/javascript");
                        if !is_classic {
                            continue;
                        }
                        if let Some(src) = data.get_attribute("src") {
                            if !src.is_empty() {
                                if let Ok(resolved) = base.join(src) {
                                    if let Some((csp_origin, policies)) = &csp_data {
                                        if doc_origin.as_ref() == Some(csp_origin) {
                                            let checker = browser_net::csp::CspChecker::new(
                                                policies, csp_origin,
                                            );
                                            if !checker.allows_external_script(&resolved) {
                                                continue;
                                            }
                                        }
                                    }
                                    let request = browser_core::FetchRequest::get(resolved);
                                    if let Ok(response) =
                                        self.runtime.block_on(self.client.fetch_for_tab_ctx(
                                            tab,
                                            &request,
                                            browser_net::client::FetchContext::PageInitiated,
                                            token,
                                        ))
                                    {
                                        // Redirects may land on a URL the
                                        // policy never allowed; re-check
                                        // the final URL before executing.
                                        let final_allowed = match &csp_data {
                                            Some((csp_origin, policies))
                                                if doc_origin.as_ref() == Some(csp_origin) =>
                                            {
                                                browser_net::csp::CspChecker::new(
                                                    policies, csp_origin,
                                                )
                                                .allows_external_script(&response.final_url)
                                            }
                                            _ => true,
                                        };
                                        if final_allowed
                                            && response.body.len() <= MAX_SCRIPT_BYTES
                                            && total_bytes + response.body.len()
                                                <= MAX_TOTAL_SCRIPT_BYTES
                                        {
                                            total_bytes += response.body.len();
                                            sources.push((
                                                String::from_utf8_lossy(&response.body)
                                                    .into_owned(),
                                                response.final_url,
                                            ));
                                        }
                                    }
                                }
                            }
                        } else if let Some(text) = doc.text_content(id) {
                            let inline_allowed = match &csp_data {
                                Some((csp_origin, policies))
                                    if doc_origin.as_ref() == Some(csp_origin) =>
                                {
                                    browser_net::csp::CspChecker::new(policies, csp_origin)
                                        .allows_inline_script(data.get_attribute("nonce"))
                                }
                                _ => true,
                            };
                            if inline_allowed
                                && !text.trim().is_empty()
                                && text.len() <= MAX_SCRIPT_BYTES
                                && total_bytes + text.len() <= MAX_TOTAL_SCRIPT_BYTES
                            {
                                total_bytes += text.len();
                                sources.push((text, base.clone()));
                            }
                        }
                    }
                }
            }
            if !inert {
                let mut children = doc.child_ids(id);
                children.reverse();
                stack.extend(children);
            }
        }
        sources
    }

    /// Runs page scripts against a shared document arc. Returns the
    /// engine (kept alive for timers/listeners) when scripts ran.
    fn run_page_scripts(
        &self,
        doc_arc: &Arc<Mutex<browser_dom::Document>>,
        base: &Url,
        tab: TabId,
        token: &CancellationToken,
        queues: JsQueues,
    ) -> Option<Arc<Mutex<QuickJsEngine>>> {
        let (pending, devtools_console, devtools_network, nav_pending) = queues;
        let scripts = {
            let doc = match doc_arc.lock() {
                Ok(guard) => guard,
                Err(poison) => poison.into_inner(),
            };
            self.collect_scripts(&doc, base, tab, token)
        };
        if scripts.is_empty() {
            return None;
        }
        let js_limits = JsLimits {
            prefers_dark: self.prefers_dark,
            ..JsLimits::default()
        };
        let mut engine = match QuickJsEngine::new(js_limits) {
            Ok(engine) => engine,
            Err(err) => {
                eprintln!("browser: JS engine unavailable, skipping scripts: {err}");
                return None;
            }
        };
        let mutated = Arc::new(AtomicBool::new(false));
        let make_host = || AppJsHost {
            client: Arc::clone(&self.client),
            tab,
            token: token.clone(),
            runtime: self.runtime.handle().clone(),
            doc: Arc::clone(doc_arc),
            origin: base.clone(),
            pending: Arc::clone(&pending),
            mutated: Arc::clone(&mutated),
            storage_hub: Arc::clone(&self.storage_hub),
            devtools_console: Arc::clone(&devtools_console),
            devtools_network: Arc::clone(&devtools_network),
            nav_pending: Arc::clone(&nav_pending),
        };
        let mut ran_any = false;
        for (source, _script_origin) in &scripts {
            if token.is_cancelled() {
                break;
            }
            ran_any = true;
            let host = make_host();
            if let Err(err) = engine.eval_script(source, base, Box::new(host)) {
                eprintln!("script error: {err}");
            }
        }
        // DOMContentLoaded: document first, then window (bubbling
        // order), so startup handlers run before the first frame.
        let doc_root = match doc_arc.lock() {
            Ok(guard) => guard.root_id(),
            Err(poison) => poison.into_inner().root_id(),
        };
        for (node, event_type) in [
            (doc_root, "DOMContentLoaded"),
            (NodeId::new(WINDOW_EVENT_HANDLE), "DOMContentLoaded"),
        ] {
            if token.is_cancelled() {
                break;
            }
            if let Err(err) = engine.dispatch_event(node, event_type, Box::new(make_host())) {
                eprintln!("script error: {err}");
            }
        }
        // Drain timers/fetches registered by the scripts a few turns.
        for _ in 0..3 {
            let host = make_host();
            if let Err(err) = engine.tick_timers(now_ms_pub(), Box::new(host)) {
                eprintln!("script timer error: {err}");
                break;
            }
        }
        if !token.is_cancelled() {
            if let Err(err) = engine.dispatch_event(
                NodeId::new(WINDOW_EVENT_HANDLE),
                "load",
                Box::new(make_host()),
            ) {
                eprintln!("script error: {err}");
            }
        }
        if ran_any {
            Some(Arc::new(Mutex::new(engine)))
        } else {
            None
        }
    }

    fn navigate(&mut self, tab: TabId, url: Url, push_history: bool) {
        let started = std::time::Instant::now();
        self.register_tab(tab);
        self.active = Some(tab);
        self.send_event(NavEvent::Started {
            tab,
            url: url.clone(),
        });

        let failed = |worker: &Worker, message: String| {
            worker.send_event(NavEvent::Failed {
                tab,
                url: url.clone(),
                message,
            });
        };

        let fetched = if url.scheme() == "http" || url.scheme() == "https" {
            self.fetch_remote_cancellable(tab, &url)
        } else {
            self.fetch_url(tab, &url)
        };
        let (bytes, final_url, status, headers) = match fetched {
            Ok(fetched) => fetched,
            Err(message) => {
                failed(self, message);
                return;
            }
        };
        if started.elapsed() > std::time::Duration::from_secs(60) {
            failed(
                self,
                "navigation deadline exceeded before parsing".to_owned(),
            );
            return;
        }
        // Downloadable response (attachment disposition or a
        // non-HTML content type): ask permission instead of
        // parsing binary garbage as markup. The current page and
        // history stay untouched; Finished clears the spinner.
        {
            let content_type = header_value(&headers, "content-type");
            let disposition = header_value(&headers, "content-disposition");
            if is_download_response(content_type.as_deref(), disposition.as_deref()) {
                let filename = disposition
                    .as_deref()
                    .and_then(disposition_filename)
                    .or_else(|| url_last_segment(&final_url))
                    .unwrap_or_else(|| "download".to_owned());
                self.send_event(NavEvent::DownloadRequested {
                    tab,
                    url: final_url.clone(),
                    filename,
                });
                self.send_event(NavEvent::Finished {
                    tab,
                    url: final_url,
                });
                return;
            }
        }
        let html = String::from_utf8_lossy(&bytes).into_owned();
        let doc = match browser_dom::Html5Parser::new().parse(
            &html,
            Some(final_url.clone()),
            &self.limits,
        ) {
            Ok(parsed) => parsed,
            Err(err) => {
                failed(self, format!("HTML parse failed: {err}"));
                return;
            }
        };
        let title = document_title_text(&doc);
        // Follow a meta-refresh redirect (bounded hops per tab);
        // refreshes without a URL (same-page reload) are ignored.
        if let Some(target) = meta_refresh_target(&doc, &final_url) {
            let hops = self.meta_refresh_hops.entry(tab).or_insert(0);
            if *hops < 3 {
                *hops += 1;
                self.navigate(tab, target, false);
                return;
            }
            eprintln!("browser: meta refresh hop limit reached for {tab}");
        }
        self.meta_refresh_hops.remove(&tab);
        // Execute page scripts before style resolution/layout so DOM
        // mutations are reflected in the first frame. The script token
        // is registered as the current cancellation token so Stop
        // during script execution interrupts via the host check.
        let script_token = CancellationToken::new();
        self.current_cancel = Some((tab, script_token.clone()));
        let doc_arc = Arc::new(Mutex::new(doc));
        let js_pending: Arc<Mutex<VecDeque<JsFetchResult>>> = Arc::new(Mutex::new(VecDeque::new()));
        let js_nav: Arc<Mutex<VecDeque<Url>>> = Arc::new(Mutex::new(VecDeque::new()));
        let devtools_console: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let devtools_network: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let engine_arc = self.run_page_scripts(
            &doc_arc,
            &final_url,
            tab,
            &script_token,
            (
                Arc::clone(&js_pending),
                Arc::clone(&devtools_console),
                Arc::clone(&devtools_network),
                Arc::clone(&js_nav),
            ),
        );
        self.current_cancel = None;
        // Scripts may have requested navigation (location.href=...);
        // honor the first request instead of laying out this page.
        if let Ok(mut queue) = js_nav.lock() {
            if let Some(target) = queue.pop_front() {
                if file_navigation_allowed(&final_url, &target) {
                    self.navigate(tab, target, true);
                    return;
                }
                eprintln!("browser: script navigation blocked: {target}");
            }
        }
        let doc = match Arc::try_unwrap(doc_arc) {
            Ok(mutex) => match mutex.into_inner() {
                Ok(document) => document,
                Err(poison) => poison.into_inner(),
            },
            Err(arc) => match arc.lock() {
                Ok(guard) => guard.clone(),
                Err(poison) => poison.into_inner().clone(),
            },
        };
        // Subresources (stylesheets/images) load page-initiated so
        // SSRF/CSP/blocker gates apply; bounded by the client limits.
        let fetcher = |url: &Url| -> Option<Vec<u8>> {
            let token = CancellationToken::new();
            self.runtime
                .block_on(self.client.fetch_for_tab_ctx(
                    tab,
                    &browser_core::FetchRequest::get(url.clone()),
                    browser_net::client::FetchContext::PageInitiated,
                    &token,
                ))
                .ok()
                .map(|response| response.body)
        };
        let sheets = load_stylesheets_with(&doc, &final_url, &self.limits, Some(&fetcher))
            .unwrap_or_default();
        let mut ctx = MediaContext::new(800.0, 600.0);
        ctx.prefers_dark = self.prefers_dark;
        let styles = browser_css::CascadeResolver::new().resolve_tree(
            &doc,
            &|id| signature_of(&doc, id),
            &sheets,
            &ctx,
        );
        let collected =
            collect_img_resources_with(&doc, &self.limits, Some(&fetcher), Some(&styles));
        let img_map = Arc::new(collected.resources.clone());
        let engine = browser_layout::TaffyLayoutEngine::new_with_img_resource(
            self.limits,
            Arc::new(move |id| img_map.get(&id).copied()),
        );
        let viewport = Size::new(800.0, 600.0);
        let mut input = browser_layout::LayoutInput::new(doc.root_id(), viewport, styles.clone());
        input.background_resources = collected.backgrounds.clone();
        input.background_dims = collected
            .decoded
            .iter()
            .map(|(id, image)| (*id, (image.width, image.height)))
            .collect();
        if started.elapsed() > std::time::Duration::from_secs(60) {
            failed(
                self,
                "navigation deadline exceeded before layout".to_owned(),
            );
            return;
        }
        let frame = match engine.layout(&doc, &input) {
            Ok(laid_out) => laid_out,
            Err(err) => {
                failed(self, format!("layout failed: {err}"));
                return;
            }
        };
        let content_height = frame
            .tree
            .boxes()
            .values()
            .map(|layout_box| layout_box.rect.bottom())
            .fold(0.0f32, f32::max);
        let surface = PageSurfaceData {
            tab,
            display_list: frame.display_list.clone(),
            scroll: ScrollState::new(0.0, viewport.height, content_height),
            images: collected.decoded.clone(),
        };

        if push_history {
            if let Some(entry) = self.tabs.get_mut(&tab) {
                entry.history.truncate(entry.index + 1);
                entry.history.push(final_url.clone());
                entry.index = entry.history.len() - 1;
            }
        }

        self.send_event(NavEvent::Committed {
            tab,
            url: final_url.clone(),
            status,
        });
        if !title.is_empty() {
            self.send_event(NavEvent::TitleChanged {
                tab,
                title: title.clone(),
            });
        }
        let loaded = LoadedPage {
            title,
            document: Arc::new(Mutex::new(doc)),
            engine: engine_arc,
            js_token: script_token,
            js_pending,
            js_nav,
            devtools_console,
            devtools_network,
            styles,
            sheets,
            base_url: final_url.clone(),
            images: collected,
            surface,
            layout_tree: frame.tree,
            viewport,
            js_dirty: false,
        };
        let _ = self.frame_tx.blocking_send(loaded);
        self.send_event(NavEvent::Finished {
            tab,
            url: final_url,
        });
    }

    fn navigate_history(&mut self, tab: TabId, delta: i32) {
        let target: Option<Url> = self.tabs.get(&tab).and_then(|entry| {
            let next = entry.index as i32 + delta;
            if next < 0 {
                None
            } else {
                entry.history.get(next as usize).cloned()
            }
        });
        let Some(url) = target else {
            return;
        };
        if let Some(entry) = self.tabs.get_mut(&tab) {
            let next = entry.index as i32 + delta;
            if next >= 0 && (next as usize) < entry.history.len() {
                entry.index = next as usize;
            }
        }
        self.navigate(tab, url, false);
    }

    fn active_tab(&mut self) -> TabId {
        match self.active {
            Some(tab) => tab,
            None => {
                let tab = self.next_tab.next_id();
                self.register_tab(tab);
                self.active = Some(tab);
                tab
            }
        }
    }
}

fn worker_loop(
    client: Arc<browser_net::TabbedNetClient>,
    runtime: tokio::runtime::Runtime,
    cmd_rx: BoundedReceiver<WorkerCommand>,
    event_tx: BoundedSender<NavEvent>,
    frame_tx: BoundedSender<LoadedPage>,
    storage_hub: Arc<StorageHub>,
) {
    let limits = ResourceLimits::default();
    let mut worker = Worker {
        tabs: BTreeMap::new(),
        active: None,
        next_tab: TabIdGenerator::new(),
        limits,
        client,
        runtime,
        cmd_rx,
        pending: VecDeque::new(),
        current_cancel: None,
        event_tx,
        frame_tx,
        storage_hub,
        meta_refresh_hops: BTreeMap::new(),
        prefers_dark: super::system_prefers_dark(),
    };

    while let Some(command) = worker.next_command() {
        if matches!(command, WorkerCommand::Shutdown) {
            break;
        }
        let tab_hint = worker.active;
        // One tab's parse/layout/JS failure must not take down the worker or
        // the window. Panics are contained here and reported as a failed
        // navigation so the UI can offer Reload.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match command {
            WorkerCommand::Shutdown => {}
            WorkerCommand::NavigateActive { url } => {
                let tab = worker.active_tab();
                worker.navigate(tab, url, true);
            }
            WorkerCommand::NavigateTab { tab, url } => {
                worker.navigate(tab, url, true);
            }
            WorkerCommand::GoBackActive => {
                let tab = worker.active_tab();
                worker.navigate_history(tab, -1);
            }
            WorkerCommand::GoForwardActive => {
                let tab = worker.active_tab();
                worker.navigate_history(tab, 1);
            }
            WorkerCommand::ReloadActive => {
                let tab = worker.active_tab();
                let current = worker
                    .tabs
                    .get(&tab)
                    .and_then(|entry| entry.history.get(entry.index).cloned());
                if let Some(url) = current {
                    worker.navigate(tab, url, false);
                }
            }
            WorkerCommand::StopActive => {
                // In-flight fetches poll the command channel themselves
                // (see fetch_remote_cancellable); a Stop reaching the
                // main loop cancels the active token if one is live.
                if let Some((_, token)) = &worker.current_cancel {
                    token.cancel();
                }
            }
            WorkerCommand::NewTab { tab, url, mode } => {
                worker.register_tab(tab);
                worker.client.open_tab(tab, mode);
                worker.active = Some(tab);
                if let Some(url) = url {
                    worker.navigate(tab, url, true);
                }
            }
            WorkerCommand::CloseTab { tab } => {
                if let Some((cancel_tab, token)) = &worker.current_cancel {
                    if *cancel_tab == tab {
                        token.cancel();
                    }
                }
                worker.tabs.remove(&tab);
                worker.client.close_tab(tab);
                worker.storage_hub.drop_tab(tab);
                if worker.active == Some(tab) {
                    worker.active = worker.tabs.keys().next().copied();
                }
            }
            WorkerCommand::ActivateTab { tab } => {
                worker.register_tab(tab);
                worker.active = Some(tab);
            }
            WorkerCommand::Download { url, filename } => {
                let tab = worker.active_tab();
                let name = filename
                    .filter(|name| !name.trim().is_empty())
                    .or_else(|| url_last_segment(&url))
                    .unwrap_or_else(|| "download".to_owned());
                worker.send_event(NavEvent::DownloadRequested {
                    tab,
                    url,
                    filename: name,
                });
            }
            WorkerCommand::DownloadConfirmed { tab, url, filename } => {
                worker.run_download(tab, &url, &filename);
            }
        }));
        if outcome.is_err() {
            if let Some((_, token)) = &worker.current_cancel {
                token.cancel();
            }
            worker.current_cancel = None;
            let tab = worker.active.or(tab_hint).unwrap_or_else(|| TabId::new(0));
            let url = worker
                .tabs
                .get(&tab)
                .and_then(|entry| entry.history.get(entry.index).cloned())
                .or_else(|| Url::parse("about:blank").ok());
            if let Some(url) = url {
                worker.send_event(NavEvent::Failed {
                    tab,
                    url,
                    message: "Tab crashed - Reload".to_owned(),
                });
            }
        }
    }
}

struct ChannelNavTransport {
    tx: BoundedSender<WorkerCommand>,
    private_next: Arc<AtomicBool>,
}

impl ChannelNavTransport {
    fn send(&self, command: WorkerCommand) -> Result<(), UiError> {
        self.tx
            .blocking_send(command)
            .map_err(|err| UiError::Dispatch(format!("worker channel: {err}")))
    }

    fn shutdown(&self) {
        let _ = self.tx.blocking_send(WorkerCommand::Shutdown);
    }
}

impl NavTransport for ChannelNavTransport {
    fn dispatch(&self, action: &UiAction) -> Result<(), UiError> {
        match action {
            UiAction::Navigate { url } => {
                self.send(WorkerCommand::NavigateActive { url: url.clone() })
            }
            UiAction::NavigateTab { tab, url } => self.send(WorkerCommand::NavigateTab {
                tab: *tab,
                url: url.clone(),
            }),
            UiAction::GoBack => self.send(WorkerCommand::GoBackActive),
            UiAction::GoForward => self.send(WorkerCommand::GoForwardActive),
            UiAction::Reload => self.send(WorkerCommand::ReloadActive),
            UiAction::Download { url, filename } => self.send(WorkerCommand::Download {
                url: url.clone(),
                filename: filename.clone(),
            }),
            UiAction::DownloadConfirmed { tab, url, filename } => {
                self.send(WorkerCommand::DownloadConfirmed {
                    tab: *tab,
                    url: url.clone(),
                    filename: filename.clone(),
                })
            }
            UiAction::Stop => self.send(WorkerCommand::StopActive),
            UiAction::NewTab { tab, url } => self.send(WorkerCommand::NewTab {
                tab: *tab,
                url: url.clone(),
                mode: if self.private_next.load(Ordering::Relaxed) {
                    TabMode::Private
                } else {
                    TabMode::Normal
                },
            }),
            UiAction::CloseTab { tab } => self.send(WorkerCommand::CloseTab { tab: *tab }),
            UiAction::ActivateTab { tab } => self.send(WorkerCommand::ActivateTab { tab: *tab }),
            UiAction::SetBackend { .. }
            | UiAction::ToggleTheme
            | UiAction::ContentClick { .. }
            | UiAction::ToggleBlocker
            | UiAction::TogglePrivate
            | UiAction::ToggleVerticalTabs
            | UiAction::ToggleSplitView
            | UiAction::SwapSplitPanes
            | UiAction::PermissionDecision { .. }
            | UiAction::ReloadCrashedTab
            | UiAction::ZoomIn
            | UiAction::ZoomOut
            | UiAction::ZoomReset
            | UiAction::ToggleHistory
            | UiAction::ToggleBookmarks
            | UiAction::BookmarkActivePage
            | UiAction::ToggleReader
            | UiAction::FindNext
            | UiAction::FindPrevious
            | UiAction::FindClose
            | UiAction::ExportScreenshot
            | UiAction::ToggleDevTools
            | UiAction::DevToolsSelectNode { .. }
            | UiAction::DevToolsTab { .. } => Ok(()),
        }
    }
}

/// Scales page commands by `zoom` and shifts them below the
/// chrome (`dy`). Every variant is transformed — radii, border
/// widths, and shadow blur scale with the geometry; text scales
/// by font size so shaped glyphs re-rasterize at the zoom level.
#[allow(unreachable_patterns)]
fn translate_commands(
    commands: &[DisplayCommand],
    dx: f32,
    dy: f32,
    zoom: f32,
) -> Vec<DisplayCommand> {
    fn scaled_rect(rect: browser_core::Rect, dx: f32, dy: f32, zoom: f32) -> browser_core::Rect {
        browser_core::Rect::new(
            rect.x * zoom + dx,
            rect.y * zoom + dy,
            rect.width * zoom,
            rect.height * zoom,
        )
    }
    commands
        .iter()
        .map(|command| match command {
            DisplayCommand::RoundedRect {
                rect,
                radius,
                color,
            } => DisplayCommand::RoundedRect {
                rect: scaled_rect(*rect, dx, dy, zoom),
                radius: radius * zoom,
                color: *color,
            },
            DisplayCommand::RoundedRectRadii { rect, radii, color } => {
                DisplayCommand::RoundedRectRadii {
                    rect: scaled_rect(*rect, dx, dy, zoom),
                    radii: radii.map(|r| r * zoom),
                    color: *color,
                }
            }
            DisplayCommand::BorderSides {
                rect,
                widths,
                colors,
                radii,
            } => DisplayCommand::BorderSides {
                rect: scaled_rect(*rect, dx, dy, zoom),
                widths: widths.map(|w| w * zoom),
                colors: *colors,
                radii: radii.map(|r| r * zoom),
            },
            DisplayCommand::BoxShadow {
                rect,
                radius,
                blur,
                color,
            } => DisplayCommand::BoxShadow {
                rect: scaled_rect(*rect, dx, dy, zoom),
                radius: radius * zoom,
                blur: blur * zoom,
                color: *color,
            },
            DisplayCommand::TextRun {
                x,
                y,
                text,
                color,
                font_size,
            } => DisplayCommand::TextRun {
                x: x * zoom + dx,
                y: y * zoom + dy,
                text: text.clone(),
                color: *color,
                font_size: font_size * zoom,
            },
            DisplayCommand::Image {
                dest,
                resource,
                opacity,
            } => DisplayCommand::Image {
                dest: scaled_rect(*dest, dx, dy, zoom),
                resource: *resource,
                opacity: *opacity,
            },
            DisplayCommand::PushClip { rect } => DisplayCommand::PushClip {
                rect: scaled_rect(*rect, dx, dy, zoom),
            },
            DisplayCommand::PopClip => DisplayCommand::PopClip,
            // DisplayCommand is #[non_exhaustive]: future variants
            // pass through unscaled rather than failing to compile.
            other => other.clone(),
        })
        .collect()
}

/// Zoom factor from the daily-driver percent, clamped to the
/// range the zoom shortcuts can produce (with headroom).
fn zoom_factor(state: &UiState) -> f32 {
    (state.daily().zoom_percent as f32 / 100.0).clamp(0.25, 5.0)
}

fn element_tag(doc: &browser_dom::Document, node: NodeId) -> Option<String> {
    match doc.node(node).map(|found| &found.payload) {
        Some(browser_dom::NodePayload::Element(data)) => Some(data.tag.to_ascii_lowercase()),
        _ => None,
    }
}

fn element_attribute(doc: &browser_dom::Document, node: NodeId, name: &str) -> Option<String> {
    match doc.node(node).map(|found| &found.payload) {
        Some(browser_dom::NodePayload::Element(data)) => {
            data.get_attribute(name).map(ToOwned::to_owned)
        }
        _ => None,
    }
}

fn form_controls(doc: &browser_dom::Document) -> Vec<NodeId> {
    let mut controls = Vec::new();
    let mut stack = vec![doc.root_id()];
    while let Some(id) = stack.pop() {
        if matches!(
            element_tag(doc, id).as_deref(),
            Some("input" | "textarea" | "button" | "select")
        ) {
            controls.push(id);
        }
        let mut children = doc.child_ids(id);
        children.reverse();
        stack.extend(children);
    }
    controls
}

fn form_ancestor(doc: &browser_dom::Document, node: NodeId) -> Option<NodeId> {
    let mut current = Some(node);
    let mut hops = 0usize;
    while let Some(id) = current {
        if element_tag(doc, id).as_deref() == Some("form") {
            return Some(id);
        }
        hops = hops.saturating_add(1);
        if hops > doc.node_count() {
            return None;
        }
        current = doc.parent_id(id);
    }
    None
}

/// Percent-encodes one form component (`application/x-www-form-urlencoded`).
fn form_urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'.' | b'_' | b'-' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push_str(&format!("{byte:02X}"));
            }
        }
    }
    out
}

/// Target URL of the first `<meta http-equiv=refresh content="...;url=...">`
/// in document order, resolved against `base`. Refreshes without a
/// URL (same-page reload) yield None.
fn meta_refresh_target(doc: &browser_dom::Document, base: &Url) -> Option<Url> {
    let mut stack: Vec<NodeId> = vec![doc.root_id()];
    let mut visited: usize = 0;
    let limit = doc.node_count();
    while let Some(id) = stack.pop() {
        visited = visited.saturating_add(1);
        if visited > limit {
            return None;
        }
        if element_tag(doc, id).as_deref() == Some("meta") {
            let equiv = element_attribute(doc, id, "http-equiv").unwrap_or_default();
            if equiv.eq_ignore_ascii_case("refresh") {
                let content = element_attribute(doc, id, "content").unwrap_or_default();
                let lowered = content.to_ascii_lowercase();
                let position = lowered.find("url=")?;
                let raw = content[position + 4..].trim().trim_matches(['\'', '"']);
                if raw.is_empty() {
                    return None;
                }
                return base.join(raw).ok();
            }
        }
        let mut children = doc.child_ids(id);
        children.reverse();
        stack.extend(children);
    }
    None
}

/// Builds the GET submission URL for `form`: action resolved against
/// `base` plus successful controls in document order (named, enabled;
/// checkbox/radio only when checked; live form state wins over the
/// `value` attribute). Returns None for non-GET methods.
fn build_form_get_url(doc: &browser_dom::Document, form: NodeId, base: &Url) -> Option<Url> {
    let method = element_attribute(doc, form, "method").unwrap_or_default();
    if !method.is_empty() && !method.eq_ignore_ascii_case("get") {
        return None;
    }
    let action = element_attribute(doc, form, "action")
        .filter(|action| !action.is_empty())
        .and_then(|action| base.join(&action).ok())
        .unwrap_or_else(|| base.clone());
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut stack: Vec<NodeId> = doc.child_ids(form);
    stack.reverse();
    while let Some(id) = stack.pop() {
        if pairs.len() >= 256 {
            break;
        }
        match element_tag(doc, id).as_deref() {
            Some("input") => {
                let name = match element_attribute(doc, id, "name") {
                    Some(found) if !found.is_empty() => found,
                    _ => String::new(),
                };
                let kind = element_attribute(doc, id, "type")
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if !name.is_empty()
                    && element_attribute(doc, id, "disabled").is_none()
                    && !matches!(
                        kind.as_str(),
                        "submit" | "button" | "reset" | "image" | "file"
                    )
                {
                    let live = doc.form_state().controls.get(&id).cloned();
                    if kind == "checkbox" || kind == "radio" {
                        let checked = live.as_ref().map_or_else(
                            || element_attribute(doc, id, "checked").is_some(),
                            |control| control.checked,
                        );
                        if checked {
                            let value = element_attribute(doc, id, "value")
                                .unwrap_or_else(|| "on".to_owned());
                            pairs.push((name, value));
                        }
                    } else {
                        let value = live.map_or_else(
                            || element_attribute(doc, id, "value").unwrap_or_default(),
                            |control| control.input_value,
                        );
                        pairs.push((name, value));
                    }
                }
            }
            Some("textarea") => {
                if let Some(name) = element_attribute(doc, id, "name").filter(|n| !n.is_empty()) {
                    if element_attribute(doc, id, "disabled").is_none() {
                        let value = doc.form_state().controls.get(&id).map_or_else(
                            || doc.text_content(id).unwrap_or_default(),
                            |control| control.input_value.clone(),
                        );
                        pairs.push((name, value));
                    }
                }
            }
            Some("select") => {
                if let Some(name) = element_attribute(doc, id, "name").filter(|n| !n.is_empty()) {
                    if element_attribute(doc, id, "disabled").is_none() {
                        let selected_index = doc
                            .form_state()
                            .controls
                            .get(&id)
                            .and_then(|control| control.selected_index)
                            .unwrap_or(0);
                        let options: Vec<NodeId> = doc
                            .child_ids(id)
                            .into_iter()
                            .filter(|child| element_tag(doc, *child).as_deref() == Some("option"))
                            .collect();
                        if let Some(option) = options.get(selected_index).copied() {
                            let value =
                                element_attribute(doc, option, "value").unwrap_or_else(|| {
                                    doc.text_content(option)
                                        .unwrap_or_default()
                                        .trim()
                                        .to_owned()
                                });
                            pairs.push((name, value));
                        }
                    }
                }
            }
            _ => {}
        }
        let mut children = doc.child_ids(id);
        children.reverse();
        stack.extend(children);
    }
    let mut url = action;
    if !pairs.is_empty() {
        let query = pairs
            .iter()
            .map(|(name, value)| format!("{}={}", form_urlencode(name), form_urlencode(value)))
            .collect::<Vec<_>>()
            .join("&");
        url.set_query(Some(&query));
    }
    Some(url)
}

fn is_media_url(url: &Url) -> bool {
    let extension = url
        .path()
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase());
    matches!(
        extension.as_deref(),
        Some("mp4" | "webm" | "mkv" | "mp3" | "m4a" | "ogg" | "wav" | "mov" | "avi")
    )
}

fn handoff_argv(command: &HandoffCommand, url: &Url) -> Vec<String> {
    let mut argv = Vec::new();
    argv.push(command.executable.to_string_lossy().into_owned());
    argv.extend(command.args.iter().cloned());
    argv.push("--".to_owned());
    argv.push(url.to_string());
    argv
}

fn file_navigation_allowed(document_url: &Url, target: &Url) -> bool {
    target.scheme() != "file" || document_url.scheme() == "file"
}

/// First value of a response header, matched case-insensitively.
fn header_value(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
}

/// True when a document response should download instead of
/// rendering: an `attachment` disposition, or a content type that
/// is not HTML/text and not absent (absent keeps legacy parsing).
fn is_download_response(content_type: Option<&str>, disposition: Option<&str>) -> bool {
    if let Some(disposition) = disposition {
        let kind = disposition
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if kind == "attachment" {
            return true;
        }
    }
    let Some(content_type) = content_type else {
        return false;
    };
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if essence.is_empty() {
        return false;
    }
    !matches!(
        essence.as_str(),
        "text/html"
            | "application/xhtml+xml"
            | "text/plain"
            | "application/xml"
            | "text/xml"
            | "application/json"
            | "text/json"
            | "application/javascript"
            | "text/javascript"
            | "application/ecmascript"
            | "text/css"
    )
}

/// Extracts `filename=`/`filename*=` (quoted or bare) from a
/// Content-Disposition value. Bounded to 200 chars, unquoted;
/// RFC 5987 charset prefix dropped and percent-decoding applied.
fn disposition_filename(disposition: &str) -> Option<String> {
    let lowered = disposition.to_ascii_lowercase();
    let (start, starred) = match lowered.find("filename*=") {
        Some(start) => (start, true),
        None => (lowered.find("filename=")?, false),
    };
    let rest = disposition[start..]
        .split_once('=')
        .map(|(_, v)| v)
        .unwrap_or("")
        .trim();
    let value = if let Some(quoted) = rest.strip_prefix('"') {
        quoted.split('"').next().unwrap_or("").to_owned()
    } else {
        rest.split(';').next().unwrap_or("").trim().to_owned()
    };
    let value = if starred {
        let tail = value.rsplit('\'').next().unwrap_or(&value).to_owned();
        percent_decode_bounded(&tail)
    } else {
        value
    };
    let bounded: String = value.chars().take(200).collect();
    let bounded = bounded.trim().to_owned();
    if bounded.is_empty() {
        None
    } else {
        Some(bounded)
    }
}

/// Percent-decodes `%XX` sequences (invalid sequences stay literal).
fn percent_decode_bounded(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        let decoded = if bytes[index] == b'%' && index + 2 < bytes.len() {
            std::str::from_utf8(&bytes[index + 1..index + 3])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        } else {
            None
        };
        match decoded {
            Some(byte) => {
                out.push(byte);
                index += 3;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Last non-empty path segment of a URL (raw, still encoded).
fn url_last_segment(url: &Url) -> Option<String> {
    url.path_segments()?
        .rev()
        .find(|segment| !segment.is_empty())
        .map(ToOwned::to_owned)
}

/// Suggested name from an `<a download>` ancestor, when present:
/// the attribute value (possibly empty) for any anchor in the
/// click's ancestor chain carrying a `download` attribute.
fn resolve_download_attr(doc: &browser_dom::Document, node: NodeId) -> Option<String> {
    let mut current = Some(node);
    while let Some(id) = current {
        if let Some(found) = doc.node(id) {
            if let browser_dom::NodePayload::Element(data) = &found.payload {
                if data.tag.eq_ignore_ascii_case("a") {
                    if let Some(value) = data.get_attribute("download") {
                        return Some(value.to_owned());
                    }
                }
            }
        }
        current = doc.parent_id(id);
    }
    None
}

/// Text nodes between `anchor` and `focus` (inclusive) in document
/// order. Element endpoints map to their first/last text descendant.
fn selection_text_nodes(
    doc: &browser_dom::Document,
    anchor: NodeId,
    focus: NodeId,
) -> std::collections::BTreeSet<NodeId> {
    fn collect_text(doc: &browser_dom::Document, root: NodeId, out: &mut Vec<NodeId>) {
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if matches!(doc.node_kind(id), Some(browser_core::NodeKind::Text)) {
                out.push(id);
            }
            let mut children = doc.child_ids(id);
            children.reverse();
            stack.extend(children);
        }
    }
    fn endpoint_index(
        doc: &browser_dom::Document,
        order: &[NodeId],
        node: NodeId,
        first: bool,
    ) -> Option<usize> {
        if let Some(pos) = order.iter().position(|id| *id == node) {
            return Some(pos);
        }
        let mut mine = Vec::new();
        collect_text(doc, node, &mut mine);
        let target = if first { mine.first() } else { mine.last() }?;
        order.iter().position(|id| id == target)
    }
    let mut order = Vec::new();
    collect_text(doc, doc.root_id(), &mut order);
    let Some(a) = endpoint_index(doc, &order, anchor, true) else {
        return Default::default();
    };
    let Some(b) = endpoint_index(doc, &order, focus, false) else {
        return Default::default();
    };
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    order[lo..=hi].iter().copied().collect()
}

/// Joins the raw text of the selected nodes in document order.
fn selection_text(
    doc: &browser_dom::Document,
    selection: &std::collections::BTreeSet<NodeId>,
) -> String {
    let mut out = String::new();
    let mut stack = vec![doc.root_id()];
    while let Some(id) = stack.pop() {
        if selection.contains(&id) {
            out.push_str(&doc.text_content(id).unwrap_or_default());
        }
        let mut children = doc.child_ids(id);
        children.reverse();
        stack.extend(children);
    }
    out
}

fn resolve_href(doc: &browser_dom::Document, node: NodeId, base: &Url) -> Option<Url> {
    let mut current = Some(node);
    while let Some(id) = current {
        if let Some(found) = doc.node(id) {
            if let browser_dom::NodePayload::Element(data) = &found.payload {
                if let Some(href) = data.get_attribute("href") {
                    if !href.is_empty() {
                        return base.join(href).ok();
                    }
                }
            }
        }
        current = doc.parent_id(id);
    }
    None
}

/// Two-pane split view (max two panes, distinct live tabs).
/// The focused pane is always the current/active tab; clicking
/// the other pane activates its tab. Not persisted.
#[derive(Clone, Debug)]
struct SplitState {
    /// Left/top pane tab.
    left: TabId,
    /// Right/bottom pane tab.
    right: TabId,
    /// Left/top share of the page rect, bounded `0.25..=0.75`.
    ratio: f32,
    /// True while a divider drag is in progress.
    divider_drag: bool,
}

impl SplitState {
    fn tabs(&self) -> [TabId; 2] {
        [self.left, self.right]
    }
    fn contains(&self, tab: TabId) -> bool {
        tab == self.left || tab == self.right
    }
}

/// Pane rects inside `page_rect` for `ratio`: side-by-side at
/// 640px wide or more, stacked at 480px tall or more, else `None`
/// (caller renders a single pane). Panes stay 160-200px on the split
/// axis so neither collapses to zero/negative size.
fn split_pane_rects(page_rect: Rect, ratio: f32) -> Option<(Rect, Rect, bool)> {
    let ratio = if ratio.is_finite() {
        ratio.clamp(0.25, 0.75)
    } else {
        0.5
    };
    if page_rect.width >= 640.0 {
        let share = ratio.clamp(200.0 / page_rect.width, 1.0 - 200.0 / page_rect.width);
        let left_w = page_rect.width * share;
        Some((
            Rect::new(page_rect.x, page_rect.y, left_w, page_rect.height),
            Rect::new(
                page_rect.x + left_w,
                page_rect.y,
                page_rect.width - left_w,
                page_rect.height,
            ),
            false,
        ))
    } else if page_rect.height >= 480.0 {
        let share = ratio.clamp(160.0 / page_rect.height, 1.0 - 160.0 / page_rect.height);
        let top_h = page_rect.height * share;
        Some((
            Rect::new(page_rect.x, page_rect.y, page_rect.width, top_h),
            Rect::new(
                page_rect.x,
                page_rect.y + top_h,
                page_rect.width,
                page_rect.height - top_h,
            ),
            true,
        ))
    } else {
        None
    }
}

/// Remaps image resource ids through `map` (pane-2 merge).
fn remap_image_commands(
    commands: &mut [DisplayCommand],
    map: &std::collections::BTreeMap<ResourceId, ResourceId>,
) {
    for command in commands.iter_mut() {
        if let DisplayCommand::Image { resource, .. } = command {
            if let Some(next) = map.get(resource) {
                *resource = *next;
            }
        }
    }
}

struct AppDelegate {
    transport: Arc<dyn NavTransport>,
    event_rx: BoundedReceiver<NavEvent>,
    frame_rx: BoundedReceiver<LoadedPage>,
    js_client: Arc<browser_net::TabbedNetClient>,
    js_runtime: tokio::runtime::Handle,
    pages: BTreeMap<TabId, LoadedPage>,
    current_tab: Option<TabId>,
    clock: browser_ui::SystemClock,
    titles: BTreeMap<TabId, String>,
    skip_next_commit: bool,
    scroller: SmoothScroller,
    storage: Option<Arc<browser_storage::JsonStore<browser_storage::FsStorageBackend>>>,
    history: Vec<HistoryEntry>,
    #[allow(dead_code)]
    bookmarks: Vec<Bookmark>,
    clipboard: String,
    os_clipboard: Option<arboard::Clipboard>,
    storage_hub: Arc<StorageHub>,
    private_next: Arc<AtomicBool>,
    preferences: UiPreferences,
    last_session: Vec<String>,
    last_session_active: usize,
    last_session_groups: Vec<browser_storage::StoredTabGroup>,
    last_session_group_ids: Vec<Option<u64>>,
    last_synced_active: Option<TabId>,
    /// Every tab id ever closed this session (monotonic ids are
    /// never reused, so late events for these stay dropped even
    /// when the strip is otherwise empty).
    closed_tabs: std::collections::BTreeSet<TabId>,
    split: Option<SplitState>,
    last_find_query: String,
    last_find_active: usize,
    find_matches: Vec<NodeId>,
    private_tabs: BTreeSet<TabId>,
    last_active: BTreeMap<TabId, std::time::Instant>,
    hibernated: BTreeMap<TabId, HibernatedTab>,
    pending_restore_scroll: Option<(TabId, Url, f32)>,
    pending_handoff: Option<Url>,
    pending_download: Option<(TabId, Url, String)>,
    selection_anchor: Option<(NodeId, f32, f32)>,
    selection: std::collections::BTreeSet<NodeId>,
    last_selection_relayout: Option<std::time::Instant>,
    handoff_policy: HandoffPolicy,
    site_prefs: BTreeMap<Origin, SitePrefs>,
    worker_pending: BTreeSet<TabId>,
    prefers_dark: bool,
}

impl AppDelegate {
    fn new(
        transport: Arc<dyn NavTransport>,
        event_rx: BoundedReceiver<NavEvent>,
        frame_rx: BoundedReceiver<LoadedPage>,
        storage: Option<Arc<browser_storage::JsonStore<browser_storage::FsStorageBackend>>>,
        js_client: Arc<browser_net::TabbedNetClient>,
        js_runtime: tokio::runtime::Handle,
    ) -> Self {
        Self {
            transport,
            event_rx,
            frame_rx,
            js_client,
            js_runtime,
            pages: BTreeMap::new(),
            current_tab: None,
            clock: browser_ui::SystemClock,
            titles: BTreeMap::new(),
            skip_next_commit: false,
            scroller: SmoothScroller::new(0.0),
            storage,
            history: Vec::new(),
            bookmarks: Vec::new(),
            clipboard: String::new(),
            os_clipboard: None,
            // Replaced with the persistent hub by the caller.
            storage_hub: Arc::new(StorageHub {
                normal: Arc::new(browser_storage::OriginStorage::private(
                    browser_storage::StorageQuota::default(),
                )),
                private: Mutex::new(BTreeMap::new()),
            }),
            private_next: Arc::new(AtomicBool::new(false)),
            preferences: UiPreferences::default(),
            last_session: Vec::new(),
            last_session_active: 0,
            last_session_groups: Vec::new(),
            last_session_group_ids: Vec::new(),
            last_synced_active: None,
            closed_tabs: std::collections::BTreeSet::new(),
            split: None,
            last_find_query: String::new(),
            last_find_active: 0,
            find_matches: Vec::new(),
            private_tabs: BTreeSet::new(),
            last_active: BTreeMap::new(),
            hibernated: BTreeMap::new(),
            pending_restore_scroll: None,
            pending_handoff: None,
            pending_download: None,
            selection_anchor: None,
            selection: std::collections::BTreeSet::new(),
            last_selection_relayout: None,
            handoff_policy: HandoffPolicy::default(),
            site_prefs: BTreeMap::new(),
            worker_pending: BTreeSet::new(),
            prefers_dark: false,
        }
    }

    /// Hit-tests window coordinates against the current page,
    /// returning the tab and deepest node under the point.
    /// Live split + pane rects for immutable routing helpers.
    fn split_for(
        &self,
        state: &UiState,
        page_rect: Rect,
    ) -> Option<(SplitState, (Rect, Rect, bool))> {
        if !self.preferences.split_view_enabled {
            return None;
        }
        let split = self.split.clone()?;
        let live = split
            .tabs()
            .iter()
            .all(|tab| state.tabs().any(|summary| summary.id == *tab));
        if !live || split.left == split.right {
            return None;
        }
        split_pane_rects(page_rect, split.ratio).map(|rects| (split, rects))
    }

    /// Pane tab + pane rect containing a page point (single-pane
    /// mode: the current tab and the full page rect).
    fn pane_at(
        &self,
        state: &UiState,
        _viewport: Size,
        page_rect: Rect,
        x: f32,
        y: f32,
    ) -> Option<(TabId, Rect)> {
        match self.split_for(state, page_rect) {
            Some((split, (left_rect, right_rect, _))) => {
                if right_rect.contains(x, y) {
                    Some((split.right, right_rect))
                } else if left_rect.contains(x, y) {
                    Some((split.left, left_rect))
                } else {
                    None
                }
            }
            None => self.current_tab.map(|tab| (tab, page_rect)),
        }
    }

    fn page_hit_node(
        &self,
        state: &UiState,
        viewport: Size,
        x: f32,
        y: f32,
    ) -> Option<(TabId, NodeId)> {
        let zoom = zoom_factor(state);
        // Same page rect build_frame paints into (rail-aware), so
        // clicks land on the painted content even in tiny windows.
        // Points over chrome/rail never reach the page hit test.
        let geometry = chrome_geometry(state, viewport);
        let page_rect = geometry.page_rect;
        if !page_rect.contains(x, y) {
            return None;
        }
        let (tab, pane_rect) = self.pane_at(state, viewport, page_rect, x, y)?;
        let page = self.pages.get(&tab)?;
        let scroll = if self.current_tab == Some(tab) {
            self.scroller.offset()
        } else {
            page.surface.scroll.offset_y
        };
        let doc_x = (x - pane_rect.x) / zoom;
        let doc_y = (y - pane_rect.y) / zoom + scroll;
        let node = page.layout_tree.hit_test(doc_x, doc_y)?;
        Some((tab, node))
    }

    /// Focuses the pane tab under a page point (clicking the
    /// unfocused pane activates its tab). Divider proximity
    /// starts a divider drag instead and returns true.
    fn split_press(&mut self, state: &UiState, viewport: Size, x: f32, y: f32) -> bool {
        let page_rect = chrome_geometry(state, viewport).page_rect;
        let Some((_split, (left_rect, right_rect, stacked))) = self.split_for(state, page_rect)
        else {
            return false;
        };
        let near_divider = if stacked {
            (y - right_rect.y).abs() <= 6.0 && page_rect.contains(x, y)
        } else {
            (x - right_rect.x).abs() <= 6.0 && page_rect.contains(x, y)
        };
        if near_divider {
            if let Some(active) = self.split.as_mut() {
                active.divider_drag = true;
            }
            return true;
        }
        let _ = (left_rect, right_rect, stacked);
        false
    }

    /// Updates the split ratio during a divider drag.
    fn split_drag(&mut self, state: &UiState, viewport: Size, x: f32, y: f32) -> bool {
        if !self.split.as_ref().is_some_and(|split| split.divider_drag) {
            return false;
        }
        let page_rect = chrome_geometry(state, viewport).page_rect;
        if let Some((_, (_, _, stacked))) = self.split_for(state, page_rect) {
            if let Some(split) = self.split.as_mut() {
                split.ratio = if stacked {
                    ((y - page_rect.y) / page_rect.height).clamp(0.25, 0.75)
                } else {
                    ((x - page_rect.x) / page_rect.width).clamp(0.25, 0.75)
                };
            }
        }
        true
    }

    fn current_page_mut(&mut self) -> Option<&mut LoadedPage> {
        let tab = self.current_tab?;
        self.pages.get_mut(&tab)
    }

    fn current_page(&self) -> Option<&LoadedPage> {
        let tab = self.current_tab?;
        self.pages.get(&tab)
    }

    fn sync_security_from_active_tab(&mut self, state: &mut UiState) {
        let (private, blocker) = match state.active_tab_id() {
            Some(tab) => (
                self.js_client.tab_mode(tab) == TabMode::Private,
                self.js_client.blocker_enabled_for(tab),
            ),
            None => (false, false),
        };
        state.security_mut().private = private;
        state.security_mut().blocker_enabled = blocker;
        self.private_next.store(private, Ordering::Relaxed);
        // Indicators belong to the displayed tab: recompute secure/
        // loading from it and drop crash/error leftovers from other
        // tabs — but only when the active tab actually changed, so
        // an unrelated sync never wipes this tab's own error state.
        let active = state.active_tab_id();
        if self.last_synced_active != active {
            self.last_synced_active = active;
            let (tls_secure, loading, crashed, load_error) = match state.active_tab() {
                Some(tab) => (
                    tab.url.as_ref().is_some_and(|u| u.scheme() == "https"),
                    tab.loading,
                    tab.crashed,
                    tab.load_error.clone(),
                ),
                None => (false, false, false, None),
            };
            let security = state.security_mut();
            security.tls_secure = tls_secure;
            security.loading = loading;
            security.tab_crashed = crashed;
            security.load_error = load_error;
        }
    }

    fn commit_control(
        &mut self,
        tab: TabId,
        node: NodeId,
        control: browser_core::FormControlState,
        events: &[&str],
    ) {
        let Some(page) = self.pages.get(&tab) else {
            return;
        };
        let document = Arc::clone(&page.document);
        if let Ok(mut doc) = document.lock() {
            doc.form_state_mut().set_control(node, control);
        }
        if let Some(page) = self.pages.get_mut(&tab) {
            page.js_dirty = true;
        }
        for event in events {
            self.dispatch_js_event(tab, node, event);
        }
    }

    /// Executes one queued script navigation request for `tab`
    /// (from `location.href = ...` / `location.assign(...)`),
    /// honoring the same file-navigation gate as link clicks.
    fn drain_js_nav(&mut self, tab: TabId) {
        let Some(page) = self.pages.get(&tab) else {
            return;
        };
        let queue = Arc::clone(&page.js_nav);
        let base = page.base_url.clone();
        let url = queue
            .lock()
            .ok()
            .and_then(|mut pending| pending.pop_front());
        let Some(url) = url else {
            return;
        };
        if !file_navigation_allowed(&base, &url) {
            eprintln!("browser: script navigation blocked: {url}");
            return;
        }
        if let Err(err) = self.transport.dispatch(&UiAction::Navigate { url }) {
            eprintln!("browser: script navigation dispatch failed: {err}");
        }
    }

    /// Dispatches a script event; returns true when a listener
    /// called `preventDefault()` (or the dispatch was contained).
    /// Performs the default GET form submission: builds the
    /// successful-control query and navigates to the form action.
    /// POST forms are left to script handlers (no navigation).
    fn submit_form_get(&mut self, tab: TabId, form: NodeId) {
        let Some(page) = self.pages.get(&tab) else {
            return;
        };
        let doc_arc = Arc::clone(&page.document);
        let base = page.base_url.clone();
        let url = match doc_arc.lock() {
            Ok(doc) => build_form_get_url(&doc, form, &base),
            Err(poison) => build_form_get_url(&poison.into_inner(), form, &base),
        };
        if let Some(url) = url {
            if let Err(err) = self.transport.dispatch(&UiAction::Navigate { url }) {
                eprintln!("browser: form submit dispatch failed: {err}");
            }
        }
    }

    fn dispatch_js_event(&mut self, tab: TabId, node: NodeId, event_type: &str) -> bool {
        let Some(page) = self.pages.get(&tab) else {
            return false;
        };
        if !self.js_enabled_for(&page.base_url) {
            return false;
        }
        let Some(engine_arc) = page.engine.as_ref().map(Arc::clone) else {
            return false;
        };
        let document = Arc::clone(&page.document);
        let token = page.js_token.clone();
        let base_url = page.base_url.clone();
        let pending = Arc::clone(&page.js_pending);
        let devtools_console = Arc::clone(&page.devtools_console);
        let devtools_network = Arc::clone(&page.devtools_network);
        let mutated = Arc::new(AtomicBool::new(false));
        let nav_pending = Arc::clone(&page.js_nav);
        let host = AppJsHost {
            client: Arc::clone(&self.js_client),
            tab,
            token,
            runtime: self.js_runtime.clone(),
            doc: document,
            origin: base_url,
            pending,
            mutated: Arc::clone(&mutated),
            storage_hub: Arc::clone(&self.storage_hub),
            devtools_console,
            devtools_network,
            nav_pending,
        };
        // Fase 9: a panic in script dispatch must not take down the
        // window; contain it like the worker loop does.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Ok(mut engine) = engine_arc.lock() {
                return engine.dispatch_event_prevented(node, event_type, Box::new(host));
            }
            Ok(false)
        }));
        let prevented = match outcome {
            Ok(Ok(prevented)) => {
                if mutated.load(Ordering::Relaxed) {
                    if let Some(page) = self.pages.get_mut(&tab) {
                        page.js_dirty = true;
                    }
                }
                prevented
            }
            Ok(Err(err)) => {
                eprintln!("browser: script {event_type} dispatch error: {err}");
                false
            }
            Err(_) => {
                eprintln!("browser: script {event_type} dispatch panic contained");
                if let Some(page) = self.pages.get_mut(&tab) {
                    page.js_dirty = true;
                }
                false
            }
        };
        self.drain_js_nav(tab);
        prevented
    }

    fn relayout_tab(
        &mut self,
        tab: TabId,
        viewport: Size,
        scroll_y: f32,
        selection: std::collections::BTreeSet<NodeId>,
    ) {
        let Some(mut page) = self.pages.remove(&tab) else {
            return;
        };
        // A layout panic (attacker DOM) must neither kill the window
        // nor lose the page: contain it and always reinsert below.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let doc_guard = match page.document.lock() {
                Ok(guard) => guard,
                Err(poison) => poison.into_inner(),
            };
            let img_map = Arc::new(page.images.resources.clone());
            let engine = browser_layout::TaffyLayoutEngine::new_with_img_resource(
                ResourceLimits::default(),
                Arc::new(move |id| img_map.get(&id).copied()),
            );
            // Re-resolve styles against the real viewport and color
            // scheme: the worker resolved them once at 800x600, so
            // media queries would otherwise never track window size.
            let media_ctx = browser_css::MediaContext {
                viewport_width: viewport.width,
                viewport_height: viewport.height,
                prefers_dark: self.prefers_dark,
                reduced_motion: false,
            };
            let styles = browser_css::CascadeResolver::new().resolve_tree(
                &*doc_guard,
                &|id| signature_of(&doc_guard, id),
                &page.sheets,
                &media_ctx,
            );
            let mut input =
                browser_layout::LayoutInput::new(doc_guard.root_id(), viewport, styles.clone());
            input.scroll_y = scroll_y;
            input.selection = selection;
            input.background_resources = page.images.backgrounds.clone();
            input.background_dims = page
                .images
                .decoded
                .iter()
                .map(|(id, image)| (*id, (image.width, image.height)))
                .collect();
            let frame = engine.layout(&*doc_guard, &input).ok()?;
            let content_height = frame
                .tree
                .boxes()
                .values()
                .map(|layout_box| layout_box.rect.bottom())
                .fold(0.0f32, f32::max);
            Some((frame, content_height, styles))
        }));
        match outcome {
            Ok(Some((frame, content_height, styles))) => {
                page.styles = styles;
                let scroll = if self.current_tab == Some(tab) {
                    self.scroller
                        .set_max_offset((content_height - viewport.height).max(0.0));
                    self.scroller.to_scroll_state(viewport.height)
                } else {
                    ScrollState::new(scroll_y, viewport.height, content_height)
                };
                page.surface = PageSurfaceData {
                    tab: page.surface.tab,
                    display_list: frame.display_list,
                    scroll,
                    images: page.images.decoded.clone(),
                };
                page.layout_tree = frame.tree;
                page.viewport = viewport;
                page.js_dirty = false;
            }
            Ok(None) => {}
            Err(_) => eprintln!("browser: layout panic contained"),
        }
        self.pages.insert(tab, page);
    }

    fn ensure_layout(&mut self, viewport: Size) {
        let scroll_y = self.scroller.offset();
        if let Some(tab) = self.current_tab {
            self.ensure_layout_for(tab, viewport, scroll_y, true);
        }
    }

    /// Per-tab layout check: relayout when dirty, viewport differs,
    /// or the page's stored scroll differs from `scroll_y`. Only
    /// the focused pane carries the shared selection/scroller.
    fn ensure_layout_for(&mut self, tab: TabId, viewport: Size, scroll_y: f32, focused: bool) {
        let needs = match self.pages.get(&tab) {
            Some(page) => {
                page.js_dirty
                    || page.viewport != viewport
                    || (page.surface.scroll.offset_y - scroll_y).abs() > 0.001
            }
            None => false,
        };
        if needs {
            let selection = if focused {
                self.selection.clone()
            } else {
                std::collections::BTreeSet::new()
            };
            self.relayout_tab(tab, viewport, scroll_y, selection);
        }
    }

    /// Drops split state whose pane tabs are gone (closed or in
    /// another profile); returns the surviving pair rects.
    fn live_split(&mut self, state: &UiState) -> Option<SplitState> {
        if !self.preferences.split_view_enabled {
            self.split = None;
            return None;
        }
        let split = self.split.clone()?;
        let live = split
            .tabs()
            .iter()
            .all(|tab| state.tabs().any(|summary| summary.id == *tab));
        if live && split.left != split.right {
            Some(split)
        } else {
            self.split = None;
            None
        }
    }

    fn js_enabled_for(&self, url: &Url) -> bool {
        match Origin::from_url(url) {
            Some(origin) => self
                .site_prefs
                .get(&origin)
                .map(|prefs| prefs.js_enabled)
                .unwrap_or(true),
            None => true,
        }
    }

    fn hibernate_idle_tabs(&mut self, state: &UiState) {
        let idle = std::time::Duration::from_secs(self.preferences.hibernation_idle_secs.max(5));
        let now = std::time::Instant::now();
        if state.security().permission.is_some() || state.daily().download_status.is_some() {
            return;
        }
        let candidates: Vec<TabId> = self
            .pages
            .keys()
            .copied()
            .filter(|tab| {
                Some(*tab) != self.current_tab
                    && !self
                        .split
                        .as_ref()
                        .is_some_and(|split| split.contains(*tab))
            })
            .collect();
        for tab in candidates {
            let idle_enough = self
                .last_active
                .get(&tab)
                .map(|last| now.duration_since(*last) >= idle)
                .unwrap_or(true);
            if !idle_enough {
                continue;
            }
            let dirty_form = match self.pages.get(&tab) {
                Some(page) => match page.document.lock() {
                    Ok(doc) => doc
                        .form_state()
                        .controls
                        .values()
                        .any(|control| !control.input_value.is_empty() || control.checked),
                    Err(poison) => poison
                        .into_inner()
                        .form_state()
                        .controls
                        .values()
                        .any(|control| !control.input_value.is_empty() || control.checked),
                },
                None => false,
            };
            if dirty_form {
                continue;
            }
            if let Some(page) = self.pages.remove(&tab) {
                page.js_token.cancel();
                self.hibernated.insert(
                    tab,
                    HibernatedTab {
                        url: page.base_url,
                        title: page.title,
                        scroll_y: page.surface.scroll.offset_y,
                        container_id: ContainerId::DEFAULT,
                    },
                );
            }
        }
    }

    fn handoff(&self, url: &Url) -> Result<(), String> {
        if !self
            .handoff_policy
            .allowed_schemes
            .iter()
            .any(|scheme| scheme.eq_ignore_ascii_case(url.scheme()))
        {
            return Err(format!("scheme not allowed: {}", url.scheme()));
        }
        let Some(command) = self.handoff_policy.commands.first() else {
            return Err("no handoff command configured".to_owned());
        };
        let argv = handoff_argv(command, url);
        let Some((executable, args)) = argv.split_first() else {
            return Err("empty handoff command".to_owned());
        };
        std::process::Command::new(executable)
            .args(args)
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("handoff failed: {err}"))
    }

    fn mark_current_dirty(&mut self) {
        if let Some(tab) = self.current_tab {
            if let Some(page) = self.pages.get_mut(&tab) {
                page.js_dirty = true;
            }
        }
    }

    #[cfg(feature = "backend-cpu")]
    fn export_screenshot(&mut self, state: &mut UiState) {
        use browser_paint::cpu::CpuRenderer;

        let Some(page) = self.current_page() else {
            return;
        };
        // Logical (CSS-pixel) size by design: exports render the
        // layout viewport, not the physical HiDPI buffer.
        let width = page.viewport.width.round().clamp(1.0, 8192.0) as u32;
        let height = page.viewport.height.round().clamp(1.0, 8192.0) as u32;
        if u64::from(width).saturating_mul(u64::from(height)) > 16_000_000 {
            state.daily_mut().download_status =
                Some("screenshot too large (16M pixel cap)".to_owned());
            return;
        }
        let list = page.surface.display_list.clone();
        let dir = download_root(&self.preferences);
        let stamp = browser_net::now_unix_ms().max(0);
        let result = (|| -> Result<std::path::PathBuf, String> {
            use std::io::Write;

            std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
            let mut renderer = CpuRenderer::new(width, height).map_err(|err| err.to_string())?;
            let _ = renderer.load_system_font();
            for (resource, image) in &page.images.decoded {
                renderer.register_image(*resource, image.clone());
            }
            let pixmap = renderer
                .render_to_owned_pixmap(&list)
                .map_err(|err| err.to_string())?;
            let png = pixmap.encode_png().map_err(|err| err.to_string())?;
            let mut chosen = None;
            for suffix in 0..1000u32 {
                let candidate = dir.join(format!("screenshot-{stamp}-{suffix}.png"));
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&candidate)
                {
                    Ok(file) => {
                        chosen = Some((candidate, file));
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(err) => return Err(err.to_string()),
                }
            }
            let Some((path, mut file)) = chosen else {
                return Err("cannot allocate a screenshot file name".to_owned());
            };
            file.write_all(&png).map_err(|err| err.to_string())?;
            Ok(path)
        })();
        state.daily_mut().download_status = Some(match result {
            Ok(path) => format!("screenshot saved: {}", path.display()),
            Err(err) => format!("screenshot failed: {err}"),
        });
    }

    fn devtools_dom_lines(&self) -> Vec<String> {
        let Some(page) = self.current_page() else {
            return Vec::new();
        };
        let doc = match page.document.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        let mut lines = Vec::new();
        let mut stack = vec![(doc.root_id(), 0usize)];
        while let Some((id, depth)) = stack.pop() {
            if lines.len() >= 500 {
                break;
            }
            if let Some(node) = doc.node(id) {
                let label = match &node.payload {
                    browser_dom::NodePayload::Element(data) => format!("<{}>", data.tag),
                    browser_dom::NodePayload::Text(text) => {
                        let text: String =
                            text.chars().filter(|c| !c.is_control()).take(40).collect();
                        format!("\"{text}\"")
                    }
                    browser_dom::NodePayload::Comment(_) => "<!-- -->".to_owned(),
                    browser_dom::NodePayload::Document => "#document".to_owned(),
                };
                lines.push(format!(
                    "{} {}{}",
                    id.get(),
                    "  ".repeat(depth.min(20)),
                    label
                ));
            }
            let mut children = doc.child_ids(id);
            children.reverse();
            for child in children {
                stack.push((child, depth.saturating_add(1)));
            }
        }
        lines
    }

    fn devtools_style_summary(&self, node: NodeId) -> Option<String> {
        let page = self.current_page()?;
        let doc = match page.document.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        let found = doc.node(node)?;
        let label = match &found.payload {
            browser_dom::NodePayload::Element(data) => {
                let id = data.get_attribute("id").unwrap_or("");
                let class = data.get_attribute("class").unwrap_or("");
                format!("<{}> id={id} class={class}", data.tag)
            }
            browser_dom::NodePayload::Text(text) => {
                format!("text {:?}", text.chars().take(40).collect::<String>())
            }
            browser_dom::NodePayload::Comment(_) => "comment".to_owned(),
            browser_dom::NodePayload::Document => "#document".to_owned(),
        };
        let style = match page.styles.get(&node) {
            Some(style) => format!("{style:?}"),
            None => "no computed style".to_owned(),
        };
        Some(format!("{label}\n{style}").chars().take(2000).collect())
    }

    fn populate_devtools(&mut self, state: &mut UiState) {
        let lines = self.devtools_dom_lines();
        let selected = state.daily().devtools_node.or_else(|| {
            let page = self.current_page()?;
            let doc = page.document.lock().ok()?;
            Some(doc.root_id())
        });
        let style = selected.and_then(|node| self.devtools_style_summary(node));
        state.daily_mut().devtools_dom = lines;
        state.daily_mut().devtools_node = selected;
        state.daily_mut().devtools_style = style;
    }

    fn drain_devtools(&mut self, state: &mut UiState) {
        let Some(tab) = self.current_tab else {
            return;
        };
        let (console, network) = match self.pages.get(&tab) {
            Some(page) => {
                let console = match page.devtools_console.lock() {
                    Ok(mut lines) => std::mem::take(&mut *lines),
                    Err(_) => Vec::new(),
                };
                let network = match page.devtools_network.lock() {
                    Ok(mut lines) => std::mem::take(&mut *lines),
                    Err(_) => Vec::new(),
                };
                (console, network)
            }
            None => return,
        };
        for line in console {
            push_devtools_line(&mut state.daily_mut().devtools_console, line);
        }
        for line in network {
            push_devtools_line(&mut state.daily_mut().devtools_network, line);
        }
    }

    fn refresh_find(&mut self, state: &mut UiState) {
        let find = state.daily().find.clone();
        if !find.visible || find.query.is_empty() {
            if !self.find_matches.is_empty() {
                self.find_matches.clear();
                state.daily_mut().find.matches = 0;
                state.daily_mut().find.active = 0;
            }
            self.last_find_query.clear();
            self.last_find_active = 0;
            return;
        }
        let mut should_scroll = false;
        if find.query != self.last_find_query {
            self.last_find_query = find.query.clone();
            let needle = find.query.to_lowercase();
            let mut matches = Vec::new();
            if let Some(page) = self.current_page() {
                let doc = match page.document.lock() {
                    Ok(guard) => guard,
                    Err(poison) => poison.into_inner(),
                };
                let mut stack = vec![doc.root_id()];
                while let Some(id) = stack.pop() {
                    if matches!(
                        doc.node(id).map(|node| &node.payload),
                        Some(browser_dom::NodePayload::Text(_))
                    ) {
                        if let Some(text) = doc.text_content(id) {
                            if text.to_lowercase().contains(&needle) {
                                matches.push(id);
                                if matches.len() >= 1000 {
                                    break;
                                }
                            }
                        }
                    }
                    let mut children = doc.child_ids(id);
                    children.reverse();
                    stack.extend(children);
                }
            }
            self.find_matches = matches;
            state.daily_mut().find.matches = self.find_matches.len();
            state.daily_mut().find.active = 0;
            self.last_find_active = 0;
            should_scroll = true;
        }
        if find.active != self.last_find_active {
            self.last_find_active = find.active;
            should_scroll = true;
        }
        if should_scroll {
            if let Some(node) = self.find_matches.get(find.active).copied() {
                let target = self.current_page().and_then(|page| {
                    page.layout_tree
                        .get(node)
                        .map(|layout_box| layout_box.rect.y)
                });
                if let Some(target) = target {
                    self.scroller.scroll_to(target);
                }
            }
        }
    }

    fn persist_session(&mut self, state: &UiState) {
        if !self.preferences.restore_session {
            return;
        }
        let mut urls = Vec::new();
        let mut group_ids: Vec<Option<u64>> = Vec::new();
        let mut persisted_tabs: Vec<TabId> = Vec::new();
        let mut active_index = 0usize;
        for tab in state.tabs() {
            if self.private_tabs.contains(&tab.id)
                || self.js_client.tab_mode(tab.id) != TabMode::Normal
            {
                continue;
            }
            if let Some(url) = &tab.url {
                if state.active_tab_id() == Some(tab.id) {
                    active_index = urls.len();
                }
                urls.push(url.to_string());
                group_ids.push(state.tab_group_of(tab.id).map(|g| g.get()));
                persisted_tabs.push(tab.id);
            }
        }
        // Group metadata only for groups with >= 1 persisted
        // member: private-only groups never serialize (not even
        // their name/color), so their existence cannot leak.
        let tab_groups: Vec<browser_storage::StoredTabGroup> = state
            .tab_groups()
            .filter(|group| {
                persisted_tabs
                    .iter()
                    .any(|tab| state.tab_group_of(*tab) == Some(group.id))
            })
            .map(|group| browser_storage::StoredTabGroup {
                id: group.id.get(),
                name: group.name.clone(),
                color: group.color.as_str().to_owned(),
                collapsed: group.collapsed,
            })
            .collect();
        if urls == self.last_session
            && active_index == self.last_session_active
            && tab_groups == self.last_session_groups
            && group_ids == self.last_session_group_ids
        {
            return;
        }
        self.last_session = urls.clone();
        self.last_session_active = active_index;
        self.last_session_groups = tab_groups.clone();
        self.last_session_group_ids = group_ids.clone();
        if let Some(store) = &self.storage {
            let session = browser_storage::StoredSession {
                open_urls: urls,
                active_index,
                tab_groups,
                tab_group_ids: group_ids,
            };
            if let Err(err) = store.save_session(&session) {
                eprintln!("browser: cannot save session: {err}");
            }
        }
    }

    fn refresh_bookmark_rows(&self, state: &mut UiState) {
        let rows = self
            .bookmarks
            .iter()
            .map(|bookmark| {
                let label = if bookmark.title.is_empty() {
                    bookmark.url.to_string()
                } else {
                    bookmark.title.clone()
                };
                (label, bookmark.url.to_string())
            })
            .collect();
        state.daily_mut().bookmark_rows = rows;
    }

    /// Recomputes omnibox suggestions from history + bookmarks for
    /// the text currently being edited (empty when not editing).
    fn refresh_omnibox_suggestions(&self, state: &mut UiState) {
        let query = if state.focus() == browser_ui::ChromeFocus::AddressBar {
            state.address_bar_text().trim().to_owned()
        } else {
            String::new()
        };
        let mut out: Vec<String> = Vec::new();
        if !query.is_empty() {
            let needle = query.to_ascii_lowercase();
            let push_match = |haystacks: &mut Vec<String>, url: String, title: &str| {
                if haystacks.len() < 6
                    && !haystacks.contains(&url)
                    && (url.to_ascii_lowercase().contains(&needle)
                        || title.to_ascii_lowercase().contains(&needle))
                {
                    haystacks.push(url);
                }
            };
            for entry in self.history.iter().rev().take(1000) {
                push_match(&mut out, entry.url.to_string(), &entry.title);
                if out.len() >= 6 {
                    break;
                }
            }
            if out.len() < 6 {
                for bookmark in &self.bookmarks {
                    push_match(&mut out, bookmark.url.to_string(), &bookmark.title);
                    if out.len() >= 6 {
                        break;
                    }
                }
            }
        }
        if state.daily().omnibox_suggestions != out {
            state.daily_mut().omnibox_suggestions = out;
        }
    }

    /// Reads the OS clipboard, falling back to the in-process one.
    fn clipboard_get_os(&mut self) -> Option<String> {
        if self.os_clipboard.is_none() {
            self.os_clipboard = arboard::Clipboard::new().ok();
        }
        if let Some(clipboard) = self.os_clipboard.as_mut() {
            if let Ok(text) = clipboard.get_text() {
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
        if self.clipboard.is_empty() {
            None
        } else {
            Some(self.clipboard.clone())
        }
    }

    /// Writes both the OS clipboard (when available) and the
    /// in-process fallback, so copy/paste works headless too.
    fn clipboard_set_os(&mut self, text: &str) {
        self.clipboard = text.to_owned();
        if self.os_clipboard.is_none() {
            self.os_clipboard = arboard::Clipboard::new().ok();
        }
        if let Some(clipboard) = self.os_clipboard.as_mut() {
            let _ = clipboard.set_text(text.to_owned());
        }
    }

    fn save_prefs(&self, state: &UiState) {
        if let Some(store) = &self.storage {
            let theme = state.theme();
            let mut prefs = self.preferences.clone();
            prefs.dark_theme = theme.dark;
            prefs.glass_opacity = theme.glass_opacity;
            prefs.reduce_transparency = theme.reduce_transparency;
            prefs.blocker_enabled = state.security().blocker_enabled;
            prefs.search_engine_template = state.daily().search_engine_template.clone();
            prefs.vertical_tabs = state.vertical_tabs();
            if let Err(err) = store.save_preferences(&prefs) {
                eprintln!("browser: cannot save preferences: {err}");
            }
            if let Err(err) = store.save_bookmarks(&self.bookmarks) {
                eprintln!("browser: cannot save bookmarks: {err}");
            }
        }
    }

    /// Translated display commands for one pane tab at its own
    /// viewport (focused pane uses the shared scroller/selection,
    /// the other pane uses its stored surface scroll).
    fn pane_commands(&mut self, tab: TabId, rect: Rect, zoom: f32) -> Vec<DisplayCommand> {
        let focused = self.current_tab == Some(tab);
        let scroll_y = if focused {
            self.scroller.offset()
        } else {
            self.pages
                .get(&tab)
                .map_or(0.0, |page| page.surface.scroll.offset_y)
        };
        let viewport = Size::new((rect.width / zoom).max(0.0), (rect.height / zoom).max(0.0));
        self.ensure_layout_for(tab, viewport, scroll_y, focused);
        match self.pages.get(&tab) {
            Some(page) => {
                translate_commands(page.surface.display_list.commands(), rect.x, rect.y, zoom)
            }
            None => Vec::new(),
        }
    }
}

impl WindowDelegate for AppDelegate {
    fn build_frame(&mut self, state: &UiState, viewport: Size) -> PageSurfaceData {
        let geometry = chrome_geometry(state, viewport);
        let page_rect = geometry.page_rect;
        let dx = page_rect.x;
        let dy = page_rect.y;
        let page_viewport = Size::new(page_rect.width, page_rect.height);
        let zoom = zoom_factor(state);
        let layout_viewport = Size::new(page_viewport.width / zoom, page_viewport.height / zoom);
        // Page first, chrome last: the chrome bars and permission/crash
        // overlays must paint above page content.
        let mut list = browser_paint::DisplayList::new();
        let split_panes = self
            .live_split(state)
            .and_then(|split| split_pane_rects(page_rect, split.ratio).map(|rects| (split, rects)));
        let (tab, scroll, frame_images) =
            if let Some((split, (left_rect, right_rect, stacked))) = split_panes {
                // Two independent panes: each lays out at its own
                // viewport; pane-2 image ids are remapped because
                // every page allocates ResourceIds from 1.
                let mut images: std::collections::BTreeMap<ResourceId, browser_core::DecodedImage> =
                    std::collections::BTreeMap::new();
                if left_rect.width > 0.0 && left_rect.height > 0.0 {
                    list.push(DisplayCommand::PushClip { rect: left_rect });
                    for command in self.pane_commands(split.left, left_rect, zoom) {
                        list.push(command);
                    }
                    list.push(DisplayCommand::PopClip);
                }
                if let Some(page) = self.pages.get(&split.left) {
                    images.extend(
                        page.images
                            .decoded
                            .iter()
                            .map(|(id, img)| (*id, img.clone())),
                    );
                }
                if right_rect.width > 0.0 && right_rect.height > 0.0 {
                    let mut commands = self.pane_commands(split.right, right_rect, zoom);
                    let mut next_id = images.keys().map(|id| id.get()).max().unwrap_or(0) + 1;
                    let mut remap: std::collections::BTreeMap<ResourceId, ResourceId> =
                        std::collections::BTreeMap::new();
                    if let Some(page) = self.pages.get(&split.right) {
                        for (old, image) in &page.images.decoded {
                            let fresh = ResourceId::new(next_id);
                            next_id += 1;
                            remap.insert(*old, fresh);
                            images.insert(fresh, image.clone());
                        }
                    }
                    remap_image_commands(&mut commands, &remap);
                    list.push(DisplayCommand::PushClip { rect: right_rect });
                    for command in commands {
                        list.push(command);
                    }
                    list.push(DisplayCommand::PopClip);
                }
                // Divider.
                let divider = if stacked {
                    Rect::new(page_rect.x, right_rect.y - 2.0, page_rect.width, 4.0)
                } else {
                    Rect::new(right_rect.x - 2.0, page_rect.y, 4.0, page_rect.height)
                };
                let accent = state.theme().accent;
                list.push(DisplayCommand::RoundedRect {
                    rect: divider,
                    radius: 2.0,
                    color: accent,
                });
                // Returned surface identity follows the focused pane.
                let focus_tab = if self.current_tab == Some(split.right) {
                    split.right
                } else {
                    split.left
                };
                let focus_scroll = self
                    .pages
                    .get(&focus_tab)
                    .map(|page| page.surface.scroll)
                    .unwrap_or_else(|| self.scroller.to_scroll_state(layout_viewport.height));
                (focus_tab, focus_scroll, images)
            } else {
                self.ensure_layout(layout_viewport);
                match self.current_page() {
                    Some(page) => {
                        let clipped = page_viewport.height > 0.0 && page_viewport.width > 0.0;
                        if clipped {
                            list.push(DisplayCommand::PushClip { rect: page_rect });
                        }
                        for command in
                            translate_commands(page.surface.display_list.commands(), dx, dy, zoom)
                        {
                            list.push(command);
                        }
                        if clipped {
                            list.push(DisplayCommand::PopClip);
                        }
                        (
                            page.surface.tab,
                            page.surface.scroll,
                            page.images.decoded.clone(),
                        )
                    }
                    None => (
                        state.active_tab_id().unwrap_or_else(|| TabId::new(0)),
                        self.scroller.to_scroll_state(layout_viewport.height),
                        std::collections::BTreeMap::new(),
                    ),
                }
            };
        for command in build_chrome_display_list(state, viewport).commands() {
            list.push(command.clone());
        }
        PageSurfaceData {
            tab,
            display_list: list,
            scroll,
            images: frame_images,
        }
    }

    fn content_click(&mut self, state: &UiState, viewport: Size, x: f32, y: f32) {
        let Some((tab, node)) = self.page_hit_node(state, viewport, x, y) else {
            return;
        };
        let Some(page) = self.pages.get(&tab) else {
            return;
        };
        let doc_arc = Arc::clone(&page.document);
        let base_url = page.base_url.clone();
        let (tag, input_type) = match doc_arc.lock() {
            Ok(doc) => (
                element_tag(&doc, node),
                element_attribute(&doc, node, "type"),
            ),
            Err(poison) => {
                let doc = poison.into_inner();
                (
                    element_tag(&doc, node),
                    element_attribute(&doc, node, "type"),
                )
            }
        };
        let is_control = matches!(
            tag.as_deref(),
            Some("input" | "textarea" | "button" | "select")
        );
        if is_control {
            if let Ok(mut doc) = doc_arc.lock() {
                doc.form_state_mut().set_focused(Some(node));
            }
            if let Some(page) = self.pages.get_mut(&tab) {
                page.js_dirty = true;
            }
        }
        // Script listeners run first; they may mutate the DOM or control
        // state. Form value changes then dispatch input/change.
        let is_submit_control = (tag.as_deref() == Some("button")
            && !input_type.as_deref().is_some_and(|kind| {
                kind.eq_ignore_ascii_case("button") || kind.eq_ignore_ascii_case("reset")
            }))
            || (tag.as_deref() == Some("input")
                && input_type
                    .as_deref()
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("submit")));
        let click_prevented = self.dispatch_js_event(tab, node, "click");
        if tag.as_deref() == Some("input") {
            let kind = input_type.unwrap_or_else(|| "text".to_owned());
            if kind.eq_ignore_ascii_case("checkbox") || kind.eq_ignore_ascii_case("radio") {
                if let Ok(mut doc) = doc_arc.lock() {
                    let mut control = doc.form_state().control(node);
                    if kind.eq_ignore_ascii_case("checkbox") {
                        control.checked = !control.checked;
                    } else {
                        control.checked = true;
                    }
                    doc.form_state_mut().set_control(node, control);
                }
                self.dispatch_js_event(tab, node, "input");
                self.dispatch_js_event(tab, node, "change");
            }
        }
        if is_submit_control && !click_prevented {
            let submit_form = match doc_arc.lock() {
                Ok(doc) => form_ancestor(&doc, node),
                Err(poison) => form_ancestor(&poison.into_inner(), node),
            };
            if let Some(form) = submit_form {
                if !self.dispatch_js_event(tab, form, "submit") {
                    self.submit_form_get(tab, form);
                }
                return;
            }
        }
        let doc_guard = match doc_arc.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        let Some(url) = resolve_href(&doc_guard, node, &base_url) else {
            return;
        };
        // Web content may not pivot into the local filesystem. Address-bar
        // navigation stays user-initiated and a file:// document may keep
        // navigating within file://.
        if !file_navigation_allowed(&base_url, &url) {
            return;
        }
        // `<a download>` (click not prevented above): download
        // instead of navigating. Suggested name from the attribute.
        if !click_prevented {
            if let Some(suggested) = resolve_download_attr(&doc_guard, node) {
                let filename = if suggested.is_empty() {
                    None
                } else {
                    Some(suggested)
                };
                if let Err(err) = self.transport.dispatch(&UiAction::Download {
                    url: url.clone(),
                    filename,
                }) {
                    eprintln!("browser: download dispatch failed: {err}");
                }
                return;
            }
        }
        let handoff_scheme = self
            .handoff_policy
            .allowed_schemes
            .iter()
            .any(|scheme| scheme.eq_ignore_ascii_case(url.scheme()));
        if is_media_url(&url)
            && handoff_scheme
            && !self.handoff_policy.commands.is_empty()
            && self.pending_handoff.is_none()
        {
            self.pending_handoff = Some(url);
            return;
        }
        self.worker_pending.insert(tab);
        if let Err(err) = self.transport.dispatch(&UiAction::Navigate { url }) {
            eprintln!("browser: navigation dispatch failed: {err}");
        }
    }

    fn content_key(
        &mut self,
        _state: &UiState,
        key: &str,
        ctrl: bool,
        alt: bool,
        _shift: bool,
    ) -> bool {
        let Some(tab) = self.current_tab else {
            return false;
        };
        let Some(page) = self.pages.get(&tab) else {
            return false;
        };
        let doc_arc = Arc::clone(&page.document);
        let focused = match doc_arc.lock() {
            Ok(doc) => doc.form_state().focused_node,
            Err(poison) => poison.into_inner().form_state().focused_node,
        };

        if key.eq_ignore_ascii_case("tab") {
            let controls = match doc_arc.lock() {
                Ok(doc) => form_controls(&doc),
                Err(poison) => form_controls(&poison.into_inner()),
            };
            if controls.is_empty() {
                return false;
            }
            let index =
                focused.and_then(|node| controls.iter().position(|candidate| *candidate == node));
            let next = match index {
                Some(index) if _shift => (index + controls.len() - 1) % controls.len(),
                Some(index) => (index + 1) % controls.len(),
                None => 0,
            };
            if let Some(node) = controls.get(next).copied() {
                if let Ok(mut doc) = doc_arc.lock() {
                    doc.form_state_mut().set_focused(Some(node));
                }
                if let Some(page) = self.pages.get_mut(&tab) {
                    page.js_dirty = true;
                }
                return true;
            }
            return false;
        }

        // Page selection copy/escape (no focused text control).
        let focused_is_text = focused.is_some_and(|node| {
            let doc = match doc_arc.lock() {
                Ok(guard) => guard,
                Err(poison) => poison.into_inner(),
            };
            matches!(
                element_tag(&doc, node).as_deref(),
                Some("input" | "textarea")
            )
        });
        if !focused_is_text && ctrl && key.eq_ignore_ascii_case("c") && !self.selection.is_empty() {
            let text = {
                let doc = match doc_arc.lock() {
                    Ok(guard) => guard,
                    Err(poison) => poison.into_inner(),
                };
                selection_text(&doc, &self.selection)
            };
            if !text.is_empty() {
                self.clipboard_set_os(&text);
                return true;
            }
        }
        if key.eq_ignore_ascii_case("escape") && !self.selection.is_empty() {
            self.selection.clear();
            if let Some(page) = self.pages.get_mut(&tab) {
                page.js_dirty = true;
            }
            return true;
        }

        let Some(node) = focused else {
            return false;
        };
        let (tag, input_type, mut control) = match doc_arc.lock() {
            Ok(doc) => (
                element_tag(&doc, node),
                element_attribute(&doc, node, "type"),
                doc.form_state().control(node),
            ),
            Err(poison) => {
                let doc = poison.into_inner();
                (
                    element_tag(&doc, node),
                    element_attribute(&doc, node, "type"),
                    doc.form_state().control(node),
                )
            }
        };
        let is_text = matches!(tag.as_deref(), Some("input" | "textarea"))
            && !matches!(
                input_type.as_deref(),
                Some("checkbox" | "radio" | "button" | "submit")
            );

        if ctrl {
            match key.to_ascii_lowercase().as_str() {
                "a" => {
                    // No selection model yet: keep the value and report the
                    // key as handled so it does not leak into the page.
                    return true;
                }
                "c" => {
                    // Never copy a password value out of its field.
                    if input_type
                        .as_deref()
                        .is_some_and(|kind| kind.eq_ignore_ascii_case("password"))
                    {
                        return true;
                    }
                    let value = control.input_value.clone();
                    self.clipboard_set_os(&value);
                    return true;
                }
                "x" => {
                    if input_type
                        .as_deref()
                        .is_some_and(|kind| kind.eq_ignore_ascii_case("password"))
                    {
                        return true;
                    }
                    let cut = std::mem::take(&mut control.input_value);
                    self.clipboard_set_os(&cut);
                    self.commit_control(tab, node, control, &["input", "change"]);
                    return true;
                }
                "v" => {
                    let pasted = self.clipboard_get_os().unwrap_or_default();
                    let bounded: String = pasted.chars().take(8192).collect();
                    control.input_value.push_str(&bounded);
                    self.commit_control(tab, node, control, &["input"]);
                    return true;
                }
                _ => return false,
            }
        }
        if alt {
            return false;
        }
        match key {
            "Backspace" if is_text => {
                control.input_value.pop();
                self.commit_control(tab, node, control, &["input"]);
                true
            }
            "Enter" if is_text => {
                if tag.as_deref() == Some("textarea") {
                    control.input_value.push('\n');
                    self.commit_control(tab, node, control, &["input"]);
                } else {
                    let form = match doc_arc.lock() {
                        Ok(doc) => form_ancestor(&doc, node),
                        Err(poison) => form_ancestor(&poison.into_inner(), node),
                    };
                    if let Some(form) = form {
                        if !self.dispatch_js_event(tab, form, "submit") {
                            self.submit_form_get(tab, form);
                        }
                    }
                }
                true
            }
            " " if matches!(tag.as_deref(), Some("input")) => {
                if input_type.as_deref() == Some("checkbox") {
                    control.checked = !control.checked;
                } else if input_type.as_deref() == Some("radio") {
                    control.checked = true;
                } else {
                    control.input_value.push(' ');
                }
                self.commit_control(tab, node, control, &["input", "change"]);
                true
            }
            _ if !ctrl && !alt && key.chars().count() == 1 => {
                if let Some(ch) = key.chars().next() {
                    if is_text {
                        control.input_value.push(ch);
                        self.commit_control(tab, node, control, &["input"]);
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn scroll(&mut self, state: &UiState, delta: f32) {
        self.scroller.scroll_by(delta / zoom_factor(state));
    }

    fn action(&mut self, state: &mut UiState, action: &UiAction) {
        match action {
            UiAction::Navigate { url } => {
                if let Some(tab) = state.active_tab_id() {
                    self.worker_pending.insert(tab);
                }
                state.set_address_bar_text(url.to_string());
            }
            UiAction::NavigateTab { tab, .. } => {
                self.worker_pending.insert(*tab);
            }
            UiAction::NewTab { tab, url } => {
                // A fresh tab becomes active and is never a pane
                // member: unsplit so both panes stay displayed.
                self.split = None;
                if url.is_some() {
                    self.worker_pending.insert(*tab);
                }
                if self.private_next.load(Ordering::Relaxed) {
                    self.private_tabs.insert(*tab);
                }
                state.sync_address_bar_to_active();
            }
            UiAction::ToggleTheme => {
                self.save_prefs(state);
            }
            UiAction::Reload | UiAction::GoBack | UiAction::GoForward => {
                if let Some(tab) = state.active_tab_id() {
                    self.worker_pending.insert(tab);
                }
                self.skip_next_commit = true;
            }
            UiAction::CloseTab { tab } => {
                // Closing either split pane unsplits; the other
                // pane tab stays open and intact.
                if self
                    .split
                    .as_ref()
                    .is_some_and(|split| split.contains(*tab))
                {
                    self.split = None;
                }
                self.closed_tabs.insert(*tab);
                // Cancel first: in-flight JS fetches poll this token
                // per hop and must not resurrect closed-tab state.
                if let Some(page) = self.pages.get(tab) {
                    page.js_token.cancel();
                }
                self.js_client.close_tab(*tab);
                self.storage_hub.drop_tab(*tab);
                self.private_tabs.remove(tab);
                self.hibernated.remove(tab);
                self.last_active.remove(tab);
                let _removed = self.pages.remove(tab);
                self.worker_pending.remove(tab);
                self.titles.remove(tab);
                if self
                    .pending_restore_scroll
                    .as_ref()
                    .is_some_and(|(pending_tab, _, _)| pending_tab == tab)
                {
                    self.pending_restore_scroll = None;
                }
                if self
                    .pending_download
                    .as_ref()
                    .is_some_and(|(pending_tab, _, _)| pending_tab == tab)
                {
                    self.pending_download = None;
                    if state.security().permission == Some(PermissionKind::Download) {
                        state.security_mut().permission = None;
                    }
                }
                if self.current_tab == Some(*tab) || self.current_tab != state.active_tab_id() {
                    // The window handler already picked the visual
                    // replacement in UiState. Activate it through the
                    // normal delegate path (selection clear, scroller
                    // restore, hibernation wake) and mirror it to the
                    // worker so its active tab never diverges. The
                    // second disjunct covers a stale current_tab
                    // (fresh tab closed before its first frame).
                    if let Some(replacement) = state.active_tab_id() {
                        self.action(state, &UiAction::ActivateTab { tab: replacement });
                        let action = UiAction::ActivateTab { tab: replacement };
                        if let Err(err) = self.transport.dispatch(&action) {
                            eprintln!("browser: replacement activation failed: {err}");
                        }
                    } else {
                        self.current_tab = None;
                    }
                }
                self.sync_security_from_active_tab(state);
            }
            UiAction::ToggleBlocker => {
                let enabled = state.security().blocker_enabled;
                if let Some(tab) = state.active_tab().map(|tab| tab.id) {
                    self.js_client.set_blocker_tab_enabled(tab, !enabled);
                }
                state.security_mut().blocker_enabled = !enabled;
                self.save_prefs(state);
            }
            UiAction::TogglePrivate => {
                clear_devtools(state);
                let active = state.active_tab().map(|tab| tab.id);
                let current = match active {
                    Some(tab) => self.js_client.tab_mode(tab) == TabMode::Private,
                    None => state.security().private,
                };
                let now_private = !current;
                let mode = if now_private {
                    TabMode::Private
                } else {
                    TabMode::Normal
                };
                if let Some(tab) = active {
                    // Mode change breaks the same-mode pairing
                    // policy: unsplit before flipping modes.
                    if self.split.as_ref().is_some_and(|split| split.contains(tab)) {
                        self.split = None;
                    }
                    if now_private {
                        // Private tabs never carry group membership
                        // (session persist also filters them).
                        state.clear_tab_group(tab);
                    }
                    self.js_client.open_tab(tab, mode);
                    self.storage_hub.drop_tab(tab);
                    if now_private {
                        self.private_tabs.insert(tab);
                    } else {
                        self.private_tabs.remove(&tab);
                    }
                }
                state.security_mut().private = now_private;
                self.private_next.store(now_private, Ordering::Relaxed);
            }
            UiAction::ToggleSplitView => {
                if self.split.is_some() {
                    self.split = None;
                } else {
                    // Enable the persisted gate on first use, then
                    // pair the active tab with the next eligible tab
                    // (same privacy mode; distinct; still open).
                    self.preferences.split_view_enabled = true;
                    self.save_prefs(state);
                    if let Some(active) = state.active_tab_id() {
                        // Synchronous registry: the worker-async
                        // tab_mode defaults unregistered tabs to
                        // Normal, so also consult private_tabs.
                        let is_private = |tab: TabId| {
                            self.private_tabs.contains(&tab)
                                || self.js_client.tab_mode(tab) == TabMode::Private
                        };
                        let active_private = is_private(active);
                        let tabs: Vec<TabId> = state.tabs().map(|tab| tab.id).collect();
                        let start = tabs.iter().position(|tab| *tab == active).unwrap_or(0);
                        let partner = (1..tabs.len())
                            .filter_map(|offset| tabs.get((start + offset) % tabs.len()))
                            .copied()
                            .find(|tab| *tab != active && is_private(*tab) == active_private);
                        if let Some(partner) = partner {
                            self.split = Some(SplitState {
                                left: active,
                                right: partner,
                                ratio: 0.5,
                                divider_drag: false,
                            });
                            // Wake a hibernated secondary now so
                            // its pane renders instead of blank.
                            if let Some(meta) = self.hibernated.remove(&partner) {
                                self.worker_pending.insert(partner);
                                if let Err(err) = self.transport.dispatch(&UiAction::NavigateTab {
                                    tab: partner,
                                    url: meta.url,
                                }) {
                                    eprintln!("browser: split partner restore failed: {err}");
                                }
                            }
                        }
                    }
                }
            }
            UiAction::SwapSplitPanes => {
                if let Some(split) = self.split.as_mut() {
                    std::mem::swap(&mut split.left, &mut split.right);
                }
            }
            UiAction::ToggleVerticalTabs => {
                // Orientation already flipped in the window
                // handler; persist it here.
                self.save_prefs(state);
            }
            UiAction::PermissionDecision { kind, allow } => {
                if state.security().permission == Some(*kind) {
                    state.security_mut().permission = None;
                }
                if *kind == PermissionKind::ExternalScheme {
                    let pending = self.pending_handoff.take();
                    if *allow {
                        if let Some(url) = pending {
                            if let Err(err) = self.handoff(&url) {
                                eprintln!("browser: external handoff failed: {err}");
                            }
                        }
                    }
                }
                if *kind == PermissionKind::Download {
                    let pending = self.pending_download.take();
                    if *allow {
                        if let Some((tab, url, filename)) = pending {
                            let action = UiAction::DownloadConfirmed { tab, url, filename };
                            if let Err(err) = self.transport.dispatch(&action) {
                                eprintln!("browser: download dispatch failed: {err}");
                            }
                        }
                    }
                }
            }
            UiAction::ReloadCrashedTab => {
                state.security_mut().tab_crashed = false;
                state.security_mut().load_error = None;
                state.security_mut().loading = true;
                if let Some(tab) = state.active_tab_id() {
                    state.set_tab_loading(tab, true);
                    state.set_tab_crash(tab, false, None);
                }
                let crashed = state
                    .active_tab()
                    .and_then(|tab| tab.url.clone().map(|url| (tab.id, url)));
                match crashed {
                    Some((tab, url)) => {
                        self.worker_pending.insert(tab);
                        if let Err(err) = self.transport.dispatch(&UiAction::Navigate { url }) {
                            eprintln!("browser: crashed-tab reload failed: {err}");
                        }
                    }
                    None => {
                        if let Err(err) = self.transport.dispatch(&UiAction::Reload) {
                            eprintln!("browser: crashed-tab reload failed: {err}");
                        }
                    }
                }
            }
            UiAction::ActivateTab { tab } => {
                if self
                    .split
                    .as_ref()
                    .is_some_and(|split| !split.contains(*tab))
                {
                    self.split = None;
                }
                self.selection.clear();
                self.selection_anchor = None;
                self.last_active.insert(*tab, std::time::Instant::now());
                clear_devtools(state);
                let address = state
                    .active_tab()
                    .and_then(|summary| summary.url.as_ref())
                    .map(ToString::to_string)
                    .unwrap_or_default();
                state.set_address_bar_text(address);
                self.current_tab = Some(*tab);
                if let Some(page) = self.pages.get(tab) {
                    let max = (page.surface.scroll.content_height - page.viewport.height).max(0.0);
                    self.scroller.set_max_offset(max);
                    self.scroller.set_offset(page.surface.scroll.offset_y);
                }
                if let Some(meta) = self.hibernated.remove(tab) {
                    self.pending_restore_scroll = Some((*tab, meta.url.clone(), meta.scroll_y));
                    state.set_tab_title(*tab, meta.title);
                    eprintln!(
                        "browser: restoring tab {tab} from container {}",
                        meta.container_id
                    );
                    self.worker_pending.insert(*tab);
                    if let Err(err) = self.transport.dispatch(&UiAction::NavigateTab {
                        tab: *tab,
                        url: meta.url,
                    }) {
                        eprintln!("browser: hibernated tab restore failed: {err}");
                    }
                }
                self.sync_security_from_active_tab(state);
            }
            UiAction::ZoomIn => {
                let zoom = state.daily().zoom_percent.saturating_add(10).min(300);
                state.daily_mut().zoom_percent = zoom;
                self.mark_current_dirty();
            }
            UiAction::ZoomOut => {
                let zoom = state.daily().zoom_percent.saturating_sub(10).max(50);
                state.daily_mut().zoom_percent = zoom;
                self.mark_current_dirty();
            }
            UiAction::ZoomReset => {
                state.daily_mut().zoom_percent = 100;
                self.mark_current_dirty();
            }
            UiAction::ToggleHistory => {
                let open = state.daily().history_open;
                state.daily_mut().history_open = !open;
                if !open {
                    let rows = self
                        .history
                        .iter()
                        .rev()
                        .take(50)
                        .map(|entry| {
                            let label = if entry.title.is_empty() {
                                entry.url.to_string()
                            } else {
                                entry.title.clone()
                            };
                            (label, entry.url.to_string())
                        })
                        .collect();
                    state.daily_mut().history_rows = rows;
                }
            }
            UiAction::ToggleBookmarks => {
                let open = state.daily().bookmarks_open;
                state.daily_mut().bookmarks_open = !open;
                if !open {
                    self.refresh_bookmark_rows(state);
                }
            }
            UiAction::BookmarkActivePage => {
                let active = state
                    .active_tab()
                    .and_then(|tab| tab.url.clone().map(|url| (tab.id, url, tab.title.clone())));
                if let Some((tab, url, title)) = active {
                    let private = self.js_client.tab_mode(tab) == TabMode::Private;
                    if !private {
                        if let Some(position) = self.bookmarks.iter().position(|b| b.url == url) {
                            self.bookmarks.remove(position);
                        } else {
                            let next_id =
                                self.bookmarks.iter().map(|b| b.id.get()).max().unwrap_or(0) + 1;
                            self.bookmarks.push(browser_core::Bookmark {
                                id: browser_core::ResourceId::new(next_id),
                                title: if title.is_empty() {
                                    url.to_string()
                                } else {
                                    title
                                },
                                url,
                                created_at_unix_ms: browser_net::now_unix_ms(),
                                tags: Vec::new(),
                            });
                        }
                        self.refresh_bookmark_rows(state);
                        self.save_prefs(state);
                    }
                }
            }
            UiAction::ToggleReader => {
                let reader = state.daily().reader_mode;
                state.daily_mut().reader_mode = !reader;
                self.mark_current_dirty();
            }
            UiAction::FindNext => {
                state.daily_mut().find.next();
            }
            UiAction::FindPrevious => {
                state.daily_mut().find.previous();
            }
            UiAction::FindClose => {
                state.daily_mut().find.close();
            }
            UiAction::ToggleDevTools => {
                let open = state.daily().devtools_open;
                state.daily_mut().devtools_open = !open;
                if !open {
                    self.populate_devtools(state);
                }
            }
            UiAction::DevToolsTab { tab } => {
                state.daily_mut().devtools_tab = *tab;
            }
            UiAction::DevToolsSelectNode { node } => {
                state.daily_mut().devtools_node = Some(*node);
                state.daily_mut().devtools_style = self.devtools_style_summary(*node);
            }
            UiAction::ExportScreenshot => {
                #[cfg(feature = "backend-cpu")]
                self.export_screenshot(state);
                #[cfg(not(feature = "backend-cpu"))]
                state
                    .daily_mut()
                    .download_status
                    .replace("screenshot requires the CPU backend".to_owned());
            }
            _ => {}
        }
    }

    fn clipboard_get(&mut self) -> Option<String> {
        self.clipboard_get_os()
    }

    fn clipboard_set(&mut self, text: &str) {
        self.clipboard_set_os(text);
    }

    fn page_focus_tab(&self, state: &UiState, viewport: Size, x: f32, y: f32) -> Option<TabId> {
        let page_rect = chrome_geometry(state, viewport).page_rect;
        if !page_rect.contains(x, y) {
            return None;
        }
        // Divider presses drag the divider, they do not focus.
        if let Some((_, (left_rect, right_rect, stacked))) = self.split_for(state, page_rect) {
            let near_divider = if stacked {
                (y - right_rect.y).abs() <= 6.0
            } else {
                (x - right_rect.x).abs() <= 6.0
            };
            if near_divider {
                return None;
            }
            let _ = left_rect;
        }
        self.pane_at(state, viewport, page_rect, x, y)
            .map(|(tab, _)| tab)
    }

    fn page_press(&mut self, state: &UiState, viewport: Size, x: f32, y: f32) {
        if self.split_press(state, viewport, x, y) {
            return;
        }
        self.selection.clear();
        self.selection_anchor = self
            .page_hit_node(state, viewport, x, y)
            .map(|(_, node)| (node, x, y));
        self.last_selection_relayout = None;
    }

    fn page_drag(&mut self, state: &UiState, viewport: Size, x: f32, y: f32) {
        if self.split_drag(state, viewport, x, y) {
            return;
        }
        let Some((anchor, _, _)) = self.selection_anchor else {
            return;
        };
        let Some((hit_tab, focus)) = self.page_hit_node(state, viewport, x, y) else {
            return;
        };
        // Selection never crosses panes/tabs.
        if self.current_tab != Some(hit_tab) {
            return;
        }
        let Some(page) = self.current_page() else {
            return;
        };
        let doc_arc = Arc::clone(&page.document);
        let next = {
            let doc = match doc_arc.lock() {
                Ok(guard) => guard,
                Err(poison) => poison.into_inner(),
            };
            selection_text_nodes(&doc, anchor, focus)
        };
        if next != self.selection {
            self.selection = next;
            let due = self
                .last_selection_relayout
                .is_none_or(|at| at.elapsed() >= std::time::Duration::from_millis(80));
            if due {
                self.last_selection_relayout = Some(std::time::Instant::now());
                if let Some(page) = self.current_page_mut() {
                    page.js_dirty = true;
                }
            }
        }
    }

    fn page_release(&mut self, state: &UiState, viewport: Size, x: f32, y: f32) {
        if self.split.as_ref().is_some_and(|split| split.divider_drag) {
            if let Some(split) = self.split.as_mut() {
                split.divider_drag = false;
            }
            return;
        }
        let Some((_, press_x, press_y)) = self.selection_anchor.take() else {
            return;
        };
        let dragged = (x - press_x).abs() + (y - press_y).abs() > 6.0;
        if dragged {
            if let Some(page) = self.current_page_mut() {
                page.js_dirty = true;
            }
        } else {
            self.selection.clear();
            self.content_click(state, viewport, x, y);
        }
    }

    fn wants_redraw(&self) -> bool {
        !self.worker_pending.is_empty()
            || self.scroller.velocity().abs() > 0.0
            || self.pending_handoff.is_some()
            || self
                .current_page()
                .is_some_and(|page| page.js_dirty || page.engine.is_some())
            || self.split.as_ref().is_some_and(|split| {
                split.tabs().iter().any(|tab| {
                    self.pages
                        .get(tab)
                        .is_some_and(|page| page.js_dirty || page.engine.is_some())
                })
            })
    }

    fn tick(&mut self, state: &mut UiState) {
        self.refresh_omnibox_suggestions(state);
        self.scroller.tick(&self.clock);
        if self.pending_handoff.is_some() && state.security().permission.is_none() {
            state.security_mut().permission = Some(PermissionKind::ExternalScheme);
        }
        loop {
            match self.event_rx.try_recv() {
                Ok(NavEvent::Committed { tab, url, .. }) => {
                    // Late commits for closed tabs are dropped; only
                    // the active tab may touch security indicators or
                    // consume the reload/back/forward skip flag. The
                    // empty-state rescue applies only to ids that
                    // were never closed.
                    if self.closed_tabs.contains(&tab)
                        || (state.tab_count() > 0 && !state.tabs().any(|summary| summary.id == tab))
                    {
                        continue;
                    }
                    self.selection.clear();
                    self.selection_anchor = None;
                    state.set_tab_url(tab, url.clone());
                    if state.active_tab_id() == Some(tab) {
                        state.set_tab_crash(tab, false, None);
                        state.security_mut().tab_crashed = false;
                        state.security_mut().tls_secure = url.scheme() == "https";
                    }
                    // Private navigations never persist to disk history.
                    let private = self.js_client.tab_mode(tab) == TabMode::Private;
                    if state.active_tab_id() == Some(tab) && self.skip_next_commit {
                        self.skip_next_commit = false;
                    } else if !private {
                        self.history.push(HistoryEntry {
                            url,
                            title: self.titles.get(&tab).cloned().unwrap_or_default(),
                            visited_at_unix_ms: browser_net::now_unix_ms(),
                            tab: Some(tab),
                        });
                        if let Some(store) = &self.storage {
                            if let Err(err) = store.save_history(&self.history) {
                                eprintln!("browser: cannot save history: {err}");
                            }
                        }
                    }
                }
                Ok(NavEvent::TitleChanged { tab, title }) => {
                    if self.closed_tabs.contains(&tab)
                        || (state.tab_count() > 0 && !state.tabs().any(|summary| summary.id == tab))
                    {
                        continue;
                    }
                    if !title.is_empty() {
                        state.set_tab_title(tab, title.clone());
                        if let Some(entry) =
                            self.history.iter_mut().rev().find(|e| e.tab == Some(tab))
                        {
                            entry.title.clone_from(&title);
                        }
                        if let Some(store) = &self.storage {
                            if let Err(err) = store.save_history(&self.history) {
                                eprintln!("browser: cannot save history: {err}");
                            }
                        }
                    }
                    self.titles.insert(tab, title);
                }
                Ok(NavEvent::Started { tab, .. }) => {
                    state.set_tab_loading(tab, true);
                    state.set_tab_crash(tab, false, None);
                    if self.current_tab == Some(tab) {
                        state.security_mut().loading = true;
                        state.security_mut().load_error = None;
                    }
                }
                Ok(NavEvent::Finished { tab, .. }) => {
                    self.worker_pending.remove(&tab);
                    state.set_tab_loading(tab, false);
                    if self.current_tab == Some(tab) {
                        state.security_mut().loading = false;
                        state.security_mut().load_error = None;
                    }
                }
                Ok(NavEvent::Failed { tab, message, .. }) => {
                    self.worker_pending.remove(&tab);
                    state.set_tab_loading(tab, false);
                    state.set_tab_crash(tab, true, Some(message.clone()));
                    if self.current_tab == Some(tab) {
                        state.security_mut().loading = false;
                        state.security_mut().load_error = Some(message);
                        state.security_mut().tab_crashed = false;
                    }
                    // Background/closed-tab failures never mark the
                    // displayed tab crashed (per-tab crash state is
                    // not stored; the message is dropped).
                }
                Ok(NavEvent::DownloadRequested { tab, url, filename }) => {
                    if self.closed_tabs.contains(&tab)
                        || (state.tab_count() > 0 && !state.tabs().any(|summary| summary.id == tab))
                    {
                        continue;
                    }
                    self.pending_download = Some((tab, url, filename));
                    if state.security().permission.is_none() {
                        state.security_mut().permission = Some(PermissionKind::Download);
                    }
                }
                Ok(NavEvent::DownloadProgress { tab, message }) => {
                    if self.current_tab == Some(tab) {
                        state.daily_mut().download_status = Some(message);
                    }
                }
                Ok(NavEvent::DownloadFinished { tab, message }) => {
                    if self.current_tab == Some(tab) {
                        state.daily_mut().download_status = Some(message);
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        while let Ok(page) = self.frame_rx.try_recv() {
            let tab = page.surface.tab;
            self.worker_pending.remove(&tab);
            // Late frames for closed tabs are dropped BEFORE any
            // shared-state side effects (scroller, activity times,
            // restore-scroll): they must never resurrect the tab,
            // steal activation, or jump the displayed scroll.
            // Rescue exception: an empty UiState (first navigation
            // from a fresh window) adopts the worker-allocated tab —
            // unless that id was already closed this session, which
            // distinguishes a fresh worker tab from a late frame of
            // the sole closed tab.
            let exists = state.tabs().any(|summary| summary.id == tab);
            let rescue = !exists && state.tab_count() == 0 && !self.closed_tabs.contains(&tab);
            let is_active = rescue || state.active_tab_id() == Some(tab);
            if !exists && !is_active {
                continue;
            }
            self.last_active.insert(tab, std::time::Instant::now());
            // Shared scroller state belongs to the displayed page:
            // background frames must not clamp/move it.
            if is_active {
                let max = (page.surface.scroll.content_height - page.viewport.height).max(0.0);
                self.scroller.set_max_offset(max);
                if let Some((pending_tab, pending_url, offset)) = &self.pending_restore_scroll {
                    if *pending_tab == tab && *pending_url == page.base_url {
                        let offset = *offset;
                        self.pending_restore_scroll = None;
                        self.scroller.scroll_to(offset);
                    }
                }
            }
            if !exists {
                state.add_tab(TabSummary {
                    id: tab,
                    title: page.title.clone(),
                    url: Some(page.base_url.clone()),
                    loading: false,
                    favicon: None,
                    crashed: false,
                    load_error: None,
                });
            }
            if is_active {
                let _ = state.activate_tab(tab);
                self.current_tab = Some(tab);
            }
            state.set_tab_url(tab, page.base_url.clone());
            if self.js_client.tab_mode(tab) == TabMode::Private {
                self.private_tabs.insert(tab);
            }
            self.pages.insert(tab, page);
            if is_active {
                self.sync_security_from_active_tab(state);
                if state.daily().devtools_open {
                    self.populate_devtools(state);
                }
            }
        }
        // Drive timers/fetch completions for the current page.
        // Tick the focused pane plus the split secondary (its
        // timers/fetches stay live; background tabs still stall
        // as before).
        let mut tick_tabs: Vec<TabId> = Vec::new();
        if let Some(tab) = self.current_tab {
            tick_tabs.push(tab);
        }
        if let Some(split) = &self.split {
            for tab in split.tabs() {
                if !tick_tabs.contains(&tab) {
                    tick_tabs.push(tab);
                }
            }
        }
        for tick_tab in tick_tabs {
            let js_work = self.pages.get(&tick_tab).and_then(|page| {
                page.engine.as_ref().map(|engine_arc| {
                    (
                        Arc::clone(engine_arc),
                        Arc::clone(&page.document),
                        page.js_token.clone(),
                        Arc::clone(&page.js_pending),
                        Arc::clone(&page.devtools_console),
                        Arc::clone(&page.devtools_network),
                        page.base_url.clone(),
                        page.surface.tab,
                    )
                })
            });
            if let Some((
                engine_arc,
                doc_arc,
                token,
                pending,
                devtools_console,
                devtools_network,
                base_url,
                tab,
            )) = js_work
            {
                let mutated = Arc::new(AtomicBool::new(false));
                let nav_pending = self.pages.get(&tab).map_or_else(
                    || Arc::new(Mutex::new(VecDeque::new())),
                    |page| Arc::clone(&page.js_nav),
                );
                let host = AppJsHost {
                    client: Arc::clone(&self.js_client),
                    tab,
                    token,
                    runtime: self.js_runtime.clone(),
                    doc: doc_arc,
                    origin: base_url,
                    pending: Arc::clone(&pending),
                    mutated: Arc::clone(&mutated),
                    storage_hub: Arc::clone(&self.storage_hub),
                    devtools_console: Arc::clone(&devtools_console),
                    devtools_network: Arc::clone(&devtools_network),
                    nav_pending,
                };
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if let Ok(mut engine) = engine_arc.lock() {
                        return engine.tick_timers(now_ms_pub(), Box::new(host));
                    }
                    Ok(())
                }));
                match outcome {
                    Ok(Ok(())) => {
                        if mutated.load(Ordering::Relaxed) {
                            if let Some(page) = self.pages.get_mut(&tab) {
                                page.js_dirty = true;
                            }
                        }
                    }
                    Ok(Err(err)) => eprintln!("browser: js tick error: {err}"),
                    Err(_) => eprintln!("browser: js tick panic contained"),
                }
                self.drain_js_nav(tab);
            }
        }
        self.drain_devtools(state);
        self.hibernate_idle_tabs(state);
        self.refresh_find(state);
        self.persist_session(state);
    }
}

fn clear_devtools(state: &mut UiState) {
    let daily = state.daily_mut();
    daily.devtools_dom.clear();
    daily.devtools_console.clear();
    daily.devtools_network.clear();
    daily.devtools_node = None;
    daily.devtools_style = None;
}

fn push_devtools_line(lines: &mut Vec<String>, line: String) {
    if lines.len() >= 500 {
        lines.remove(0);
    }
    lines.push(line);
}

fn download_root(preferences: &UiPreferences) -> PathBuf {
    if !preferences.download_dir.is_empty() {
        return PathBuf::from(&preferences.download_dir);
    }
    if let Ok(dir) = std::env::var("XDG_DOWNLOAD_DIR") {
        let path = PathBuf::from(dir);
        if path.is_absolute() {
            return path;
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join("Downloads");
        }
    }
    match std::env::current_dir() {
        Ok(dir) => dir,
        Err(_) => PathBuf::from("."),
    }
}

fn storage_root_path() -> Result<PathBuf, String> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        // Per XDG spec, relative paths are invalid and must be ignored.
        let xdg_path = PathBuf::from(&xdg);
        if xdg_path.is_absolute() {
            return Ok(xdg_path.join("browser"));
        }
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.is_empty() {
            return Ok(PathBuf::from(appdata).join("browser"));
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.is_empty() {
            return Ok(PathBuf::from(profile)
                .join("AppData")
                .join("Roaming")
                .join("browser"));
        }
    }
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_owned())?;
    if home.is_empty() {
        return Err("HOME is empty".to_owned());
    }
    Ok(PathBuf::from(home).join(".config").join("browser"))
}

fn open_storage() -> Option<Arc<browser_storage::JsonStore<browser_storage::FsStorageBackend>>> {
    match storage_root_path() {
        Ok(root) => Some(Arc::new(browser_storage::JsonStore::new(
            browser_storage::FsStorageBackend::new(root),
        ))),
        Err(err) => {
            eprintln!("browser: storage unavailable ({err}); running without persistence");
            None
        }
    }
}

#[cfg(feature = "backend-cpu")]
struct CpuPresenter {
    surface: std::sync::Mutex<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    inner: std::sync::Mutex<CpuInner>,
    // Kept alive until after the surface drops (declared last).
    #[allow(dead_code)]
    context: softbuffer::Context<Arc<Window>>,
}

#[cfg(feature = "backend-cpu")]
struct CpuInner {
    renderer: CpuRenderer,
    width: u32,
    height: u32,
}

#[cfg(feature = "backend-cpu")]
impl CpuPresenter {
    fn new(window: Arc<Window>, width: u32, height: u32) -> Result<Self, UiError> {
        let context = softbuffer::Context::new(Arc::clone(&window))
            .map_err(|err| UiError::Present(format!("softbuffer context: {err}")))?;
        let mut surface = softbuffer::Surface::new(&context, window)
            .map_err(|err| UiError::Present(format!("softbuffer surface: {err}")))?;
        let nonzero = |value: u32| {
            std::num::NonZeroU32::new(value)
                .ok_or_else(|| UiError::Present("zero surface dimension".to_owned()))
        };
        surface
            .resize(nonzero(width)?, nonzero(height)?)
            .map_err(|err| UiError::Present(format!("softbuffer resize: {err}")))?;
        let mut renderer =
            CpuRenderer::new(width, height).map_err(|err| UiError::Paint(err.to_string()))?;
        let _ = renderer.load_system_font();
        Ok(Self {
            context,
            surface: std::sync::Mutex::new(surface),
            inner: std::sync::Mutex::new(CpuInner {
                renderer,
                width,
                height,
            }),
        })
    }
}

#[cfg(feature = "backend-cpu")]
impl FramePresenter for CpuPresenter {
    fn present(&self, surface: &PageSurfaceData) -> Result<browser_paint::FrameStatus, UiError> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| UiError::Present("presenter lock poisoned".to_owned()))?;
        for (resource, image) in &surface.images {
            inner.renderer.register_image(*resource, image.clone());
        }
        let pixmap = inner
            .renderer
            .render_to_owned_pixmap(&surface.display_list)
            .map_err(|err| UiError::Paint(err.to_string()))?;
        let pixels = pixmap.data().to_vec();
        drop(inner);

        let mut buffer_surface = self
            .surface
            .lock()
            .map_err(|_| UiError::Present("surface lock poisoned".to_owned()))?;
        let mut buffer = buffer_surface
            .buffer_mut()
            .map_err(|err| UiError::Present(format!("softbuffer buffer: {err}")))?;
        for (index, dst) in buffer.iter_mut().enumerate() {
            let Some(src) = pixels.get(index * 4..index * 4 + 4) else {
                continue;
            };
            // softbuffer expects ABGR in the u32 value on this
            // platform; RGBA source bytes must swap R and B or every
            // blue renders red (observed on real pages).
            *dst = ((u32::from(src[3])) << 24)
                | ((u32::from(src[2])) << 16)
                | ((u32::from(src[1])) << 8)
                | u32::from(src[0]);
        }
        buffer
            .present()
            .map_err(|err| UiError::Present(format!("softbuffer present: {err}")))?;
        Ok(browser_paint::FrameStatus::Presented)
    }

    fn resize(&self, width: u32, height: u32) -> Result<browser_paint::FrameStatus, UiError> {
        if width == 0 || height == 0 {
            return Ok(browser_paint::FrameStatus::Skipped);
        }
        let nonzero = |value: u32| {
            std::num::NonZeroU32::new(value)
                .ok_or_else(|| UiError::Present("zero surface dimension".to_owned()))
        };
        {
            let mut buffer_surface = self
                .surface
                .lock()
                .map_err(|_| UiError::Present("surface lock poisoned".to_owned()))?;
            buffer_surface
                .resize(nonzero(width)?, nonzero(height)?)
                .map_err(|err| UiError::Present(format!("softbuffer resize: {err}")))?;
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| UiError::Present("presenter lock poisoned".to_owned()))?;
        inner
            .renderer
            .resize(width, height)
            .map_err(|err| UiError::Paint(err.to_string()))?;
        inner.width = width;
        inner.height = height;
        Ok(browser_paint::FrameStatus::Reconfigured)
    }
}

#[cfg(feature = "backend-gpu")]
struct GpuPresenter {
    // Drop order is declaration order: the renderer (holding the
    // surface) drops FIRST, and _window/_instance drop last, so the
    // native window outlives the surface it backs (safety contract of
    // create_surface_from_raw).
    inner: std::sync::Mutex<GpuInner>,
    _instance: wgpu::Instance,
    _window: Arc<Window>,
}

#[cfg(feature = "backend-gpu")]
struct GpuInner {
    renderer: browser_paint::gpu::GpuRenderer,
    #[allow(dead_code)]
    width: u32,
    #[allow(dead_code)]
    height: u32,
}

#[cfg(feature = "backend-gpu")]
impl GpuPresenter {
    fn new(window: Arc<Window>, width: u32, height: u32, high_perf: bool) -> Result<Self, UiError> {
        use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let display = window
            .display_handle()
            .map_err(|err| UiError::Present(format!("display handle: {err}")))?;
        let window_handle = window
            .window_handle()
            .map_err(|err| UiError::Present(format!("window handle: {err}")))?;
        // SAFETY: the Arc<Window> is kept alive in this presenter for
        // as long as the surface exists (the `_window` field).
        let surface = unsafe {
            browser_paint::gpu::GpuRenderer::create_surface_from_raw(
                &instance,
                display.as_raw(),
                window_handle.as_raw(),
            )
        }
        .map_err(|err| UiError::Present(err.to_string()))?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_io()
            .enable_time()
            .build()
            .map_err(|err| UiError::Present(format!("tokio runtime: {err}")))?;
        let mut renderer = runtime
            .block_on(browser_paint::gpu::GpuRenderer::new_with_config(
                &instance,
                surface,
                width,
                height,
                browser_paint::gpu::GpuConfig {
                    high_perf,
                    transparent_surface: true,
                },
            ))
            .map_err(|err| UiError::Present(err.to_string()))?;
        // GPU text staging needs a font (backend-cpu feature); without
        // it TextRun commands are ignored and all text disappears.
        #[cfg(feature = "backend-cpu")]
        let _ = renderer.load_system_font();
        Ok(Self {
            _window: window,
            _instance: instance,
            inner: std::sync::Mutex::new(GpuInner {
                renderer,
                width,
                height,
            }),
        })
    }
}

#[cfg(feature = "backend-gpu")]
impl FramePresenter for GpuPresenter {
    fn present(&self, surface: &PageSurfaceData) -> Result<browser_paint::FrameStatus, UiError> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| UiError::Present("presenter lock poisoned".to_owned()))?;
        for (resource, image) in &surface.images {
            if !inner.renderer.has_image(*resource) {
                let _registered = inner.renderer.register_image(*resource, image.clone());
            }
        }
        inner
            .renderer
            .render(&surface.display_list)
            .map_err(|err| UiError::Paint(err.to_string()))
    }

    fn resize(&self, width: u32, height: u32) -> Result<browser_paint::FrameStatus, UiError> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| UiError::Present("presenter lock poisoned".to_owned()))?;
        let status = inner.renderer.resize(width, height);
        inner.width = width;
        inner.height = height;
        Ok(status)
    }
}

#[cfg(feature = "backend-cpu")]
fn make_cpu_presenter(
    window: Arc<Window>,
    width: u32,
    height: u32,
) -> Result<Box<dyn FramePresenter>, UiError> {
    Ok(Box::new(CpuPresenter::new(window, width, height)?))
}

#[cfg(not(feature = "backend-cpu"))]
fn make_cpu_presenter(
    _window: Arc<Window>,
    _width: u32,
    _height: u32,
) -> Result<Box<dyn FramePresenter>, UiError> {
    Err(UiError::BackendUnavailable(
        "cpu presenter requires backend-cpu feature".to_owned(),
    ))
}

#[cfg(feature = "backend-gpu")]
fn make_gpu_presenter(
    window: Arc<Window>,
    width: u32,
    height: u32,
    high_perf: bool,
) -> Result<Box<dyn FramePresenter>, UiError> {
    Ok(Box::new(GpuPresenter::new(
        window, width, height, high_perf,
    )?))
}

#[cfg(not(feature = "backend-gpu"))]
fn make_gpu_presenter(
    _window: Arc<Window>,
    _width: u32,
    _height: u32,
    _high_perf: bool,
) -> Result<Box<dyn FramePresenter>, UiError> {
    Err(UiError::BackendUnavailable(
        "gpu presenter requires backend-gpu feature".to_owned(),
    ))
}

pub(super) fn run_window_path(options: &super::CliOptions) -> Result<(), String> {
    let (cmd_tx, cmd_rx) = bounded_channel::<WorkerCommand>(32);
    let (event_tx, event_rx) = bounded_channel::<NavEvent>(32);
    let (frame_tx, frame_rx) = bounded_channel::<LoadedPage>(8);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_io()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => return Err(format!("cannot start tokio runtime: {err}")),
    };
    let runtime_handle = runtime.handle().clone();
    let transport = match browser_net::ReqwestTransport::new(ResourceLimits::default()) {
        Ok(transport) => transport,
        Err(err) => return Err(format!("cannot build HTTP transport: {err}")),
    };
    let transport = Arc::new(transport);
    let js_client = Arc::new(browser_net::TabbedNetClient::new(
        transport.clone(),
        ResourceLimits::default(),
    ));
    js_client.set_streaming_transport(transport);
    let worker_client = Arc::clone(&js_client);
    let storage_hub = default_storage_hub();
    let private_next = Arc::new(AtomicBool::new(false));
    let worker_storage_hub = Arc::clone(&storage_hub);
    let _worker_thread = std::thread::spawn(move || {
        worker_loop(
            worker_client,
            runtime,
            cmd_rx,
            event_tx,
            frame_tx,
            worker_storage_hub,
        )
    });

    let transport_concrete = Arc::new(ChannelNavTransport {
        tx: cmd_tx,
        private_next: Arc::clone(&private_next),
    });
    let transport: Arc<dyn NavTransport> = transport_concrete.clone();

    let storage = open_storage();
    let mut state = UiState::new();
    state.set_backend(options.backend);
    state.security_mut().blocker_enabled = true;
    state.set_gpu_preference(options.gpu_preference);
    let mut loaded_preferences = UiPreferences::default();
    let mut prefs_were_loaded = false;
    if let Some(store) = &storage {
        if let Ok(Some(prefs)) = store.load_preferences() {
            let mut theme = state.theme();
            theme.dark = prefs.dark_theme;
            theme.glass_opacity = prefs.glass_opacity;
            theme.reduce_transparency = prefs.reduce_transparency;
            state.set_theme(theme);
            state.security_mut().blocker_enabled = prefs.blocker_enabled;
            state.set_vertical_tabs(prefs.vertical_tabs);
            state.daily_mut().search_engine_template = prefs.search_engine_template.clone();
            if prefs.high_perf_gpu && !options.gpu_explicit {
                state.set_gpu_preference(GpuPreference::HighPerformance);
            }
            loaded_preferences = prefs;
            prefs_were_loaded = true;
        }
    }
    if !prefs_were_loaded && super::system_prefers_dark() {
        let mut theme = state.theme();
        theme.dark = true;
        state.set_theme(theme);
    }
    let mut delegate = AppDelegate::new(
        transport.clone(),
        event_rx,
        frame_rx,
        storage.clone(),
        Arc::clone(&js_client),
        runtime_handle,
    );
    delegate.storage_hub = Arc::clone(&storage_hub);
    delegate.private_next = Arc::clone(&private_next);
    delegate.preferences = loaded_preferences.clone();
    delegate.prefers_dark = super::system_prefers_dark() || loaded_preferences.dark_theme;
    if let Some(store) = &storage {
        if let Ok(list) = store.load_history() {
            delegate.history = list;
        }
        if let Ok(list) = store.load_bookmarks() {
            delegate.bookmarks = list;
        }
    }
    if options.url.is_none() && loaded_preferences.restore_session {
        if let Some(store) = &storage {
            if let Ok(Some(session)) = store.load_session() {
                // Parse failures shift indices: remember each
                // restored tab's original position so active_index
                // and group membership map through the same remap.
                let mut tab_ids: Vec<TabId> = Vec::new();
                let mut parsed_indices: Vec<usize> = Vec::new();
                for (index, text) in session.open_urls.iter().take(100).enumerate() {
                    if let Ok(url) = Url::parse(text) {
                        tab_ids.push(state.open_tab(Some(url)));
                        parsed_indices.push(index);
                    }
                }
                // Groups: create in stored order, assign members
                // by original index, then prune groups whose
                // members were all skipped/filtered.
                let mut group_map: std::collections::BTreeMap<u64, TabGroupId> =
                    std::collections::BTreeMap::new();
                for stored in &session.tab_groups {
                    if group_map.contains_key(&stored.id) {
                        continue;
                    }
                    let created = state.create_tab_group(
                        stored.name.clone(),
                        GroupColor::from_name(&stored.color),
                    );
                    let _ = state.set_tab_group_collapsed(created, stored.collapsed);
                    group_map.insert(stored.id, created);
                }
                for (position, tab) in tab_ids.iter().enumerate() {
                    let original = parsed_indices[position];
                    if let Some(Some(stored_id)) = session.tab_group_ids.get(original) {
                        if let Some(group) = group_map.get(stored_id) {
                            let _ = state.assign_tab_to_group(*tab, Some(*group));
                        }
                    }
                }
                state.prune_empty_groups();
                if let Some(position) = parsed_indices
                    .iter()
                    .position(|index| *index == session.active_index)
                {
                    if let Some(active) = tab_ids.get(position).copied() {
                        let _ = state.activate_tab(active);
                    }
                }
                if let Some(url) = state.active_tab().and_then(|tab| tab.url.clone()) {
                    if let Some(tab) = state.active_tab_id() {
                        delegate.worker_pending.insert(tab);
                        let action = UiAction::NavigateTab { tab, url };
                        if let Err(err) = transport.dispatch(&action) {
                            eprintln!("browser: session navigation dispatch failed: {err}");
                        }
                    }
                }
            }
        }
    }
    if let Some(url) = &options.url {
        let tab = state.open_tab(Some(url.clone()));
        delegate.worker_pending.insert(tab);
        let action = UiAction::NavigateTab {
            tab,
            url: url.clone(),
        };
        if let Err(err) = transport.dispatch(&action) {
            eprintln!("browser: initial navigation dispatch failed: {err}");
        }
    }

    let (window_width, window_height) = if options.viewport_explicit {
        (options.viewport_width, options.viewport_height)
    } else {
        (1280.0, 800.0)
    };
    let config = WindowConfig {
        title: "Daisy".to_owned(),
        width: window_width as u32,
        height: window_height as u32,
        transparent: true,
    };
    let backend = options.backend;
    let high_perf = matches!(state.gpu_preference(), GpuPreference::HighPerformance);
    let result = browser_ui::run_window_loop(
        config,
        state,
        transport,
        Box::new(delegate),
        move |window, width, height| match backend {
            BackendKind::Cpu => make_cpu_presenter(window, width, height),
            BackendKind::Gpu => make_gpu_presenter(window, width, height, high_perf),
        },
    );
    transport_concrete.shutdown();
    result.map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use browser_net::{BoxFuture, HttpTransport, RawHttpResponse};

    struct SlowTransport;

    impl HttpTransport for SlowTransport {
        fn fetch<'a>(
            &'a self,
            request: browser_core::FetchRequest,
        ) -> BoxFuture<'a, Result<RawHttpResponse, browser_net::NetError>> {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                Ok(RawHttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: b"slow".to_vec(),
                    final_url: request.url.clone(),
                })
            })
        }
    }

    fn find_by_tag_attr(
        doc: &browser_dom::Document,
        tag: &str,
        attr_name: &str,
        attr_value: &str,
    ) -> Option<NodeId> {
        let mut stack = vec![doc.root_id()];
        while let Some(id) = stack.pop() {
            if element_tag(doc, id).as_deref() == Some(tag)
                && element_attribute(doc, id, attr_name).as_deref() == Some(attr_value)
            {
                return Some(id);
            }
            let mut children = doc.child_ids(id);
            children.reverse();
            stack.extend(children);
        }
        None
    }

    #[test]
    fn meta_refresh_target_resolves_relative_url() {
        let html = "<html><head><meta http-equiv=\"refresh\" \
            content=\"0; url=/next\"></head><body>x</body></html>";
        let Ok(base) = Url::parse("https://example.com/dir/page") else {
            return;
        };
        let Ok(doc) = browser_dom::Html5Parser::new().parse(
            html,
            Some(base.clone()),
            &ResourceLimits::default(),
        ) else {
            return;
        };
        assert_eq!(
            meta_refresh_target(&doc, &base).map(|url| url.to_string()),
            Some("https://example.com/next".to_owned())
        );
    }

    #[test]
    fn form_get_url_collects_successful_controls() {
        let html = "<html><body><form action=\"/search\" method=\"get\">\
            <input name=\"q\" value=\"initial\">\
            <input type=\"hidden\" name=\"ei\" value=\"abc\">\
            <input type=\"checkbox\" name=\"ok\" checked>\
            <input type=\"checkbox\" name=\"no\">\
            <input name=\"skipme\" value=\"x\" disabled>\
            <input type=\"submit\" name=\"go\" value=\"Go\">\
            <textarea name=\"note\">hello</textarea>\
            </form></body></html>";
        let Ok(base) = Url::parse("https://example.com/page") else {
            return;
        };
        let Ok(mut doc) = browser_dom::Html5Parser::new().parse(
            html,
            Some(base.clone()),
            &ResourceLimits::default(),
        ) else {
            return;
        };
        let (Some(form), Some(q)) = (
            find_by_tag_attr(&doc, "form", "action", "/search"),
            find_by_tag_attr(&doc, "input", "name", "q"),
        ) else {
            return;
        };
        doc.form_state_mut().set_control(
            q,
            browser_core::FormControlState {
                input_value: "rust lang".to_owned(),
                checked: false,
                selected_index: None,
            },
        );
        let url = build_form_get_url(&doc, form, &base);
        assert_eq!(
            url.map(|found| found.to_string()),
            Some("https://example.com/search?q=rust+lang&ei=abc&ok=on&note=hello".to_owned())
        );
    }

    #[test]
    fn form_post_url_is_not_submitted_as_get() {
        let html = "<html><body><form method=\"post\" action=\"/x\">\
            <input name=\"q\" value=\"v\"></form></body></html>";
        let Ok(base) = Url::parse("https://example.com/") else {
            return;
        };
        let Ok(doc) = browser_dom::Html5Parser::new().parse(
            html,
            Some(base.clone()),
            &ResourceLimits::default(),
        ) else {
            return;
        };
        let Some(form) = find_by_tag_attr(&doc, "form", "method", "post") else {
            return;
        };
        assert!(build_form_get_url(&doc, form, &base).is_none());
    }

    #[test]
    fn stop_cancels_inflight_fetch() {
        let (cmd_tx, cmd_rx) = bounded_channel::<WorkerCommand>(32);
        let (event_tx, mut event_rx) = bounded_channel::<NavEvent>(32);
        let (frame_tx, mut frame_rx) = bounded_channel::<LoadedPage>(8);
        let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
            .enable_io()
            .enable_time()
            .build()
        else {
            return;
        };
        let limits = ResourceLimits::default();
        let mut worker = Worker {
            tabs: BTreeMap::new(),
            active: None,
            next_tab: TabIdGenerator::new(),
            limits,
            client: Arc::new(browser_net::TabbedNetClient::new(
                Arc::new(SlowTransport),
                limits,
            )),
            runtime,
            cmd_rx,
            pending: VecDeque::new(),
            current_cancel: None,
            event_tx,
            frame_tx,
            storage_hub: StorageHub::ephemeral_hub(),
            meta_refresh_hops: BTreeMap::new(),
            prefers_dark: false,
        };
        let Some(url) = Url::parse("https://example.com/slow").ok() else {
            return;
        };
        let stop_tx = cmd_tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let _ = stop_tx.try_send(WorkerCommand::StopActive);
        });
        let tab = worker.next_tab.next_id();
        let started = std::time::Instant::now();
        worker.navigate(tab, url, true);
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        let mut saw_failed = false;
        while let Ok(event) = event_rx.try_recv() {
            if matches!(event, NavEvent::Failed { .. }) {
                saw_failed = true;
            }
        }
        assert!(saw_failed);
        assert!(frame_rx.try_recv().is_err());
    }

    #[test]
    fn tab_churn_soak_keeps_worker_bounded() {
        let (_cmd_tx, cmd_rx) = bounded_channel::<WorkerCommand>(32);
        let (event_tx, mut event_rx) = bounded_channel::<NavEvent>(2048);
        let (frame_tx, mut frame_rx) = bounded_channel::<LoadedPage>(2048);
        let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
            .enable_io()
            .enable_time()
            .build()
        else {
            return;
        };
        let limits = ResourceLimits::default();
        let mut worker = Worker {
            tabs: BTreeMap::new(),
            active: None,
            next_tab: TabIdGenerator::new(),
            limits,
            client: Arc::new(browser_net::TabbedNetClient::new(
                Arc::new(FastTransport),
                limits,
            )),
            runtime,
            cmd_rx,
            pending: VecDeque::new(),
            current_cancel: None,
            event_tx,
            frame_tx,
            storage_hub: StorageHub::ephemeral_hub(),
            meta_refresh_hops: BTreeMap::new(),
            prefers_dark: false,
        };
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/js_interactive.html");
        let fixture_url = Url::from_file_path(fixture).ok();
        for index in 0..200u64 {
            let tab = worker.next_tab.next_id();
            worker.register_tab(tab);
            let mode = if index % 11 == 0 {
                TabMode::Private
            } else {
                TabMode::Normal
            };
            worker.client.open_tab(tab, mode);
            if index % 10 == 0 {
                let url = if index % 20 == 0 {
                    fixture_url.clone()
                } else {
                    Url::parse(&format!("https://example.com/{index}")).ok()
                };
                if let Some(url) = url {
                    worker.navigate(tab, url, true);
                }
            }
            if index % 3 == 0 {
                worker.tabs.remove(&tab);
                worker.client.close_tab(tab);
                worker.storage_hub.drop_tab(tab);
            }
        }
        let mut frames = 0usize;
        while frame_rx.try_recv().is_ok() {
            frames = frames.saturating_add(1);
        }
        let mut failed = false;
        while let Ok(event) = event_rx.try_recv() {
            if matches!(event, NavEvent::Failed { .. }) {
                failed = true;
            }
        }
        assert!(!failed, "soak produced a navigation failure");
        assert!(frames > 0, "soak produced no frames");
        assert!(worker.tabs.len() <= 200);
    }

    struct FastTransport;

    impl HttpTransport for FastTransport {
        fn fetch<'a>(
            &'a self,
            request: browser_core::FetchRequest,
        ) -> BoxFuture<'a, Result<RawHttpResponse, browser_net::NetError>> {
            Box::pin(async move {
                Ok(RawHttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: b"<html><head><title>Fast</title></head><body>ok</body></html>".to_vec(),
                    final_url: request.url.clone(),
                })
            })
        }
    }

    #[test]
    fn successful_http_navigation_completes() {
        // Regression for the current-thread deadlock: a spawned fetch
        // task must actually run to completion under block_on polling.
        let (cmd_tx, cmd_rx) = bounded_channel::<WorkerCommand>(32);
        let (event_tx, mut event_rx) = bounded_channel::<NavEvent>(32);
        let (frame_tx, mut frame_rx) = bounded_channel::<LoadedPage>(8);
        let _ = cmd_tx;
        let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
            .enable_io()
            .enable_time()
            .build()
        else {
            return;
        };
        let limits = ResourceLimits::default();
        let mut worker = Worker {
            tabs: BTreeMap::new(),
            active: None,
            next_tab: TabIdGenerator::new(),
            limits,
            client: Arc::new(browser_net::TabbedNetClient::new(
                Arc::new(FastTransport),
                limits,
            )),
            runtime,
            cmd_rx,
            pending: VecDeque::new(),
            current_cancel: None,
            event_tx,
            frame_tx,
            storage_hub: StorageHub::ephemeral_hub(),
            meta_refresh_hops: BTreeMap::new(),
            prefers_dark: false,
        };
        let Some(url) = Url::parse("https://example.com/fast").ok() else {
            return;
        };
        let tab = worker.next_tab.next_id();
        let started = std::time::Instant::now();
        worker.navigate(tab, url, true);
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        assert!(frame_rx.try_recv().is_ok());
        let mut saw_finished = false;
        while let Ok(event) = event_rx.try_recv() {
            if matches!(event, NavEvent::Finished { .. }) {
                saw_finished = true;
            }
        }
        assert!(saw_finished);
    }
}

#[cfg(test)]
mod stop_regression_tests {
    use super::*;
    use browser_net::{BoxFuture, HttpTransport, RawHttpResponse};

    struct SlowTransport2;

    impl HttpTransport for SlowTransport2 {
        fn fetch<'a>(
            &'a self,
            request: browser_core::FetchRequest,
        ) -> BoxFuture<'a, Result<RawHttpResponse, browser_net::NetError>> {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                Ok(RawHttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: b"slow".to_vec(),
                    final_url: request.url.clone(),
                })
            })
        }
    }

    #[test]
    fn stop_after_other_command_still_cancels() {
        let (cmd_tx, cmd_rx) = bounded_channel::<WorkerCommand>(32);
        let (event_tx, mut event_rx) = bounded_channel::<NavEvent>(32);
        let (frame_tx, mut frame_rx) = bounded_channel::<LoadedPage>(8);
        let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
            .enable_io()
            .enable_time()
            .build()
        else {
            return;
        };
        let limits = ResourceLimits::default();
        let mut worker = Worker {
            tabs: BTreeMap::new(),
            active: None,
            next_tab: TabIdGenerator::new(),
            limits,
            client: Arc::new(browser_net::TabbedNetClient::new(
                Arc::new(SlowTransport2),
                limits,
            )),
            runtime,
            cmd_rx,
            pending: VecDeque::new(),
            current_cancel: None,
            event_tx,
            frame_tx,
            storage_hub: StorageHub::ephemeral_hub(),
            meta_refresh_hops: BTreeMap::new(),
            prefers_dark: false,
        };
        let Some(url) = Url::parse("https://example.com/slow").ok() else {
            return;
        };
        let reload_tx = cmd_tx.clone();
        let stop_tx = cmd_tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let _ = reload_tx.try_send(WorkerCommand::ReloadActive);
            std::thread::sleep(std::time::Duration::from_millis(200));
            let _ = stop_tx.try_send(WorkerCommand::StopActive);
        });
        let tab = worker.next_tab.next_id();
        let started = std::time::Instant::now();
        worker.navigate(tab, url, true);
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        let mut saw_failed = false;
        while let Ok(event) = event_rx.try_recv() {
            if matches!(event, NavEvent::Failed { .. }) {
                saw_failed = true;
            }
        }
        assert!(saw_failed);
        assert!(frame_rx.try_recv().is_err());
        // The Reload received mid-flight is preserved for later processing.
        assert!(worker
            .pending
            .iter()
            .any(|cmd| matches!(cmd, WorkerCommand::ReloadActive)));
    }

    #[test]
    fn handoff_argv_is_shell_free_and_terminates_flags() {
        let Ok(url) = Url::parse("https://example.com/-rf") else {
            return;
        };
        let command = HandoffCommand {
            executable: PathBuf::from("mpv"),
            args: vec!["--no-config".to_owned()],
        };
        let argv = handoff_argv(&command, &url);
        assert_eq!(argv[0], "mpv");
        assert_eq!(argv[1], "--no-config");
        assert_eq!(argv[2], "--");
        assert_eq!(argv[3], "https://example.com/-rf");
        assert!(!argv.iter().any(|arg| arg == "sh" || arg == "cmd"));
    }

    #[test]
    fn media_url_detection_uses_known_extensions() {
        let Ok(video) = Url::parse("https://example.com/clip.MP4") else {
            return;
        };
        let Ok(page) = Url::parse("https://example.com/index.html") else {
            return;
        };
        assert!(is_media_url(&video));
        assert!(!is_media_url(&page));
    }

    #[test]
    fn split_pane_rects_bounded_and_never_negative() {
        // Side-by-side at desktop widths; ratio clamped.
        let page = Rect::new(232.0, 52.0, 800.0, 528.0);
        let (left, right, stacked) = split_pane_rects(page, 0.5).expect("side-by-side panes");
        assert!(!stacked);
        assert_eq!(left.x, 232.0);
        assert!((left.width + right.width - 800.0).abs() < 0.01);
        assert!(left.width >= 200.0 && right.width >= 200.0);
        assert_eq!(right.right(), page.right());
        // Extreme ratios clamp instead of collapsing a pane.
        let (left, right, _) = split_pane_rects(page, 0.01).expect("clamped");
        assert!(left.width >= 199.9 && right.width >= 199.9);
        let (left, right, _) = split_pane_rects(page, 99.0).expect("clamped");
        assert!(left.width >= 199.9 && right.width >= 199.9);
        // NaN ratio falls back to even split.
        let (left, _, _) = split_pane_rects(page, f32::NAN).expect("nan ratio");
        assert!((left.width - 400.0).abs() < 0.01);

        // Narrow but tall: stacked.
        let tall = Rect::new(0.0, 92.0, 480.0, 600.0);
        let (top, bottom, stacked) = split_pane_rects(tall, 0.5).expect("stacked");
        assert!(stacked);
        assert!(top.height >= 160.0 && bottom.height >= 160.0);
        assert!((top.height + bottom.height - 600.0).abs() < 0.01);

        // Too small both ways: no split (single pane fallback).
        let tiny = Rect::new(0.0, 92.0, 320.0, 200.0);
        assert!(split_pane_rects(tiny, 0.5).is_none());
    }

    #[test]
    fn remap_image_commands_rewrites_resource_ids() {
        let mut commands = vec![
            DisplayCommand::Image {
                dest: Rect::new(0.0, 0.0, 10.0, 10.0),
                resource: ResourceId::new(1),
                opacity: 1.0,
            },
            DisplayCommand::Image {
                dest: Rect::new(0.0, 0.0, 10.0, 10.0),
                resource: ResourceId::new(2),
                opacity: 1.0,
            },
        ];
        let map = std::collections::BTreeMap::from([(ResourceId::new(1), ResourceId::new(41))]);
        remap_image_commands(&mut commands, &map);
        match &commands[0] {
            DisplayCommand::Image { resource, .. } => {
                assert_eq!(*resource, ResourceId::new(41))
            }
            other => panic!("expected image, got {other:?}"),
        }
        match &commands[1] {
            DisplayCommand::Image { resource, .. } => {
                assert_eq!(*resource, ResourceId::new(2), "unmapped ids pass through")
            }
            other => panic!("expected image, got {other:?}"),
        }
    }

    #[test]
    fn translate_commands_scales_every_variant() {
        let color = browser_core::Color::from_rgba(1, 2, 3, 255);
        let commands = vec![
            DisplayCommand::RoundedRect {
                rect: Rect::new(10.0, 20.0, 30.0, 40.0),
                radius: 4.0,
                color,
            },
            DisplayCommand::RoundedRectRadii {
                rect: Rect::new(0.0, 0.0, 10.0, 10.0),
                radii: [1.0, 2.0, 3.0, 4.0],
                color,
            },
            DisplayCommand::BorderSides {
                rect: Rect::new(5.0, 5.0, 20.0, 20.0),
                widths: [1.0, 2.0, 1.0, 2.0],
                colors: [color; 4],
                radii: [2.0; 4],
            },
            DisplayCommand::BoxShadow {
                rect: Rect::new(0.0, 0.0, 8.0, 8.0),
                radius: 2.0,
                blur: 6.0,
                color,
            },
            DisplayCommand::TextRun {
                x: 7.0,
                y: 9.0,
                text: "hi".to_owned(),
                color,
                font_size: 16.0,
            },
            DisplayCommand::PushClip {
                rect: Rect::new(0.0, 0.0, 100.0, 50.0),
            },
            DisplayCommand::PopClip,
        ];
        let out = translate_commands(&commands, 0.0, 100.0, 2.0);
        assert_eq!(
            out[0],
            DisplayCommand::RoundedRect {
                rect: Rect::new(20.0, 140.0, 60.0, 80.0),
                radius: 8.0,
                color,
            }
        );
        assert_eq!(
            out[1],
            DisplayCommand::RoundedRectRadii {
                rect: Rect::new(0.0, 100.0, 20.0, 20.0),
                radii: [2.0, 4.0, 6.0, 8.0],
                color,
            }
        );
        assert_eq!(
            out[2],
            DisplayCommand::BorderSides {
                rect: Rect::new(10.0, 110.0, 40.0, 40.0),
                widths: [2.0, 4.0, 2.0, 4.0],
                colors: [color; 4],
                radii: [4.0; 4],
            }
        );
        assert_eq!(
            out[3],
            DisplayCommand::BoxShadow {
                rect: Rect::new(0.0, 100.0, 16.0, 16.0),
                radius: 4.0,
                blur: 12.0,
                color,
            }
        );
        assert_eq!(
            out[4],
            DisplayCommand::TextRun {
                x: 14.0,
                y: 118.0,
                text: "hi".to_owned(),
                color,
                font_size: 32.0,
            }
        );
        assert_eq!(
            out[5],
            DisplayCommand::PushClip {
                rect: Rect::new(0.0, 100.0, 200.0, 100.0),
            }
        );
        assert_eq!(out[6], DisplayCommand::PopClip);
    }

    #[test]
    fn selection_text_nodes_span_in_document_order() {
        let Ok(base) = Url::parse("https://example.com/") else {
            return;
        };
        let Ok(doc) = browser_dom::Html5Parser::new().parse(
            "<html><body><p>hello <b>wide</b> world</p></body></html>",
            Some(base),
            &ResourceLimits::default(),
        ) else {
            return;
        };
        fn find_text(doc: &browser_dom::Document, needle: &str) -> Option<NodeId> {
            let mut stack = vec![doc.root_id()];
            while let Some(id) = stack.pop() {
                if matches!(doc.node_kind(id), Some(browser_core::NodeKind::Text))
                    && doc
                        .text_content(id)
                        .is_some_and(|text| text.contains(needle))
                {
                    return Some(id);
                }
                let mut children = doc.child_ids(id);
                children.reverse();
                stack.extend(children);
            }
            None
        }
        let (Some(hello), Some(world)) = (find_text(&doc, "hello"), find_text(&doc, "world"))
        else {
            return;
        };
        let selected = selection_text_nodes(&doc, hello, world);
        assert_eq!(selected.len(), 3);
        assert_eq!(selection_text(&doc, &selected), "hello wide world");
        let backwards = selection_text_nodes(&doc, world, hello);
        assert_eq!(backwards, selected);
    }

    #[test]
    fn download_response_detection_and_filename_parsing() {
        assert!(is_download_response(Some("application/pdf"), None));
        assert!(is_download_response(
            Some("text/html"),
            Some("attachment; filename=\"x.zip\"")
        ));
        assert!(is_download_response(Some("application/octet-stream"), None));
        assert!(!is_download_response(
            Some("text/html; charset=utf-8"),
            None
        ));
        assert!(!is_download_response(Some("text/plain"), None));
        assert!(!is_download_response(None, None));
        assert!(!is_download_response(Some(""), Some("inline")));

        assert_eq!(
            disposition_filename("attachment; filename=\"report 2026.pdf\""),
            Some("report 2026.pdf".to_owned())
        );
        assert_eq!(
            disposition_filename("attachment; filename=data.bin"),
            Some("data.bin".to_owned())
        );
        assert_eq!(
            disposition_filename("attachment; filename*=UTF-8''evil.exe"),
            Some("evil.exe".to_owned())
        );
        assert_eq!(disposition_filename("attachment"), None);
        assert_eq!(disposition_filename("attachment; filename=\"\""), None);

        let Ok(url) = Url::parse("https://example.com/a/b/file.zip?x=1") else {
            return;
        };
        assert_eq!(url_last_segment(&url), Some("file.zip".to_owned()));
        let Ok(root) = Url::parse("https://example.com/") else {
            return;
        };
        assert_eq!(url_last_segment(&root), None);
    }

    #[test]
    fn file_navigation_is_limited_to_file_documents() {
        let Ok(web) = Url::parse("https://example.com/") else {
            return;
        };
        let Ok(file) = Url::parse("file:///etc/passwd") else {
            return;
        };
        assert!(!file_navigation_allowed(&web, &file));
        assert!(file_navigation_allowed(&file, &file));
    }
}
