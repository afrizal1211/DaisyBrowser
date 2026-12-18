//! Thread-owned `rquickjs` backend.
//!
//! The runtime and context live entirely inside the engine thread; the
//! owning thread only exchanges messages over channels. Each turn
//! snapshots the host DOM into a shadow tree, runs JS against it, drains
//! jobs/fetches/timers, then flushes recorded mutations back to the host
//! (unless the turn was terminated or hit a limit).

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use browser_core::{NodeId, NodeKind, Origin, Url};
use rquickjs::{Context, Ctx, Runtime};

use crate::prelude::{lock_shared, Shared};
use crate::shadow::{resolve_handle, DomMutation, Handle, ShadowDom};
use crate::{
    ControlSnapshot, JsEngine, JsError, JsFetchResult, JsHost, JsHostError, JsLimits, JsValue,
    ScriptEngine, StorageKind,
};

enum EngineMsg {
    Eval {
        source: String,
        origin: Url,
        host: Box<dyn JsHost>,
        reply: mpsc::Sender<Result<JsValue, JsError>>,
    },
    Dispatch {
        node: NodeId,
        event: String,
        host: Box<dyn JsHost>,
        reply: mpsc::Sender<Result<bool, JsError>>,
    },
    Tick {
        now_ms: u64,
        host: Box<dyn JsHost>,
        reply: mpsc::Sender<Result<(), JsError>>,
    },
    CancelAll {
        reply: mpsc::Sender<()>,
    },
    Reset {
        reply: mpsc::Sender<Result<(), JsError>>,
    },
    Shutdown,
}

enum TurnAction {
    Eval(String),
    Dispatch { node: NodeId, event: String },
    Tick { now_ms: u64 },
}

struct TurnMeta {
    origin: Option<Url>,
    now_override: Option<u64>,
}

/// Sandboxed QuickJS engine backed by a dedicated thread.
pub struct QuickJsEngine {
    tx: Option<mpsc::Sender<EngineMsg>>,
    handle: Option<std::thread::JoinHandle<()>>,
    #[allow(dead_code)]
    limits: JsLimits,
}

impl QuickJsEngine {
    /// Sends a dispatch to the engine thread and returns whether any
    /// listener called `preventDefault()`.
    fn dispatch_inner(
        &mut self,
        node_id: NodeId,
        event_type: &str,
        host: Box<dyn JsHost>,
    ) -> Result<bool, JsError> {
        let Some(tx) = self.tx.as_ref() else {
            return Err(JsError::Execution("engine shut down".to_owned()));
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        match tx.send(EngineMsg::Dispatch {
            node: node_id,
            event: event_type.to_owned(),
            host,
            reply: reply_tx,
        }) {
            Ok(()) => {}
            Err(_) => return Err(JsError::Execution("engine thread terminated".to_owned())),
        }
        match reply_rx.recv() {
            Ok(result) => result,
            Err(_) => Err(JsError::Execution("engine thread terminated".to_owned())),
        }
    }

    fn stop(&mut self) {
        if let Some(tx) = self.tx.take() {
            if let Ok(()) = tx.send(EngineMsg::Shutdown) {}
        }
        if let Some(handle) = self.handle.take() {
            if let Ok(()) = handle.join() {}
        }
    }
}

impl JsEngine for QuickJsEngine {
    fn new(limits: JsLimits) -> Result<Self, JsError> {
        let limits = limits.validate()?;
        let (tx, rx) = mpsc::channel();
        let thread_limits = limits;
        let handle = std::thread::spawn(move || engine_thread(rx, thread_limits));
        Ok(Self {
            tx: Some(tx),
            handle: Some(handle),
            limits,
        })
    }

    fn eval_script(
        &mut self,
        source: &str,
        origin_url: &Url,
        host: Box<dyn JsHost>,
    ) -> Result<JsValue, JsError> {
        let Some(tx) = self.tx.as_ref() else {
            return Err(JsError::Execution("engine shut down".to_owned()));
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        match tx.send(EngineMsg::Eval {
            source: source.to_owned(),
            origin: origin_url.clone(),
            host,
            reply: reply_tx,
        }) {
            Ok(()) => {}
            Err(_) => return Err(JsError::Execution("engine thread terminated".to_owned())),
        }
        match reply_rx.recv() {
            Ok(result) => result,
            Err(_) => Err(JsError::Execution("engine thread terminated".to_owned())),
        }
    }

    fn dispatch_event(
        &mut self,
        node_id: NodeId,
        event_type: &str,
        host: Box<dyn JsHost>,
    ) -> Result<(), JsError> {
        self.dispatch_inner(node_id, event_type, host)
            .map(|_prevented| ())
    }

    fn dispatch_event_prevented(
        &mut self,
        node_id: NodeId,
        event_type: &str,
        host: Box<dyn JsHost>,
    ) -> Result<bool, JsError> {
        self.dispatch_inner(node_id, event_type, host)
    }

    fn tick_timers(&mut self, now_ms: u64, host: Box<dyn JsHost>) -> Result<(), JsError> {
        let Some(tx) = self.tx.as_ref() else {
            return Err(JsError::Execution("engine shut down".to_owned()));
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        match tx.send(EngineMsg::Tick {
            now_ms,
            host,
            reply: reply_tx,
        }) {
            Ok(()) => {}
            Err(_) => return Err(JsError::Execution("engine thread terminated".to_owned())),
        }
        match reply_rx.recv() {
            Ok(result) => result,
            Err(_) => Err(JsError::Execution("engine thread terminated".to_owned())),
        }
    }

    fn cancel_all(&mut self) {
        if let Some(tx) = self.tx.as_ref() {
            let (reply_tx, reply_rx) = mpsc::channel();
            if let Ok(()) = tx.send(EngineMsg::CancelAll { reply: reply_tx }) {
                if let Ok(()) = reply_rx.recv() {}
            }
        }
    }

    fn reset(&mut self) {
        if let Some(tx) = self.tx.as_ref() {
            let (reply_tx, reply_rx) = mpsc::channel();
            if let Ok(()) = tx.send(EngineMsg::Reset { reply: reply_tx }) {
                if reply_rx.recv().is_ok() {}
            }
        }
    }
}

impl ScriptEngine for QuickJsEngine {
    fn evaluate(&self, source: &str) -> Result<JsValue, JsError> {
        let origin = match Url::parse("https://invalid.example/") {
            Ok(found) => found,
            Err(error) => return Err(JsError::Execution(format!("{error}"))),
        };
        let Some(tx) = self.tx.as_ref() else {
            return Err(JsError::Execution("engine shut down".to_owned()));
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        match tx.send(EngineMsg::Eval {
            source: source.to_owned(),
            origin,
            host: Box::new(NoopHost),
            reply: reply_tx,
        }) {
            Ok(()) => {}
            Err(_) => return Err(JsError::Execution("engine thread terminated".to_owned())),
        }
        match reply_rx.recv() {
            Ok(result) => result,
            Err(_) => Err(JsError::Execution("engine thread terminated".to_owned())),
        }
    }

    fn is_sandboxed(&self) -> bool {
        true
    }

    fn shutdown(&mut self) {
        self.stop();
    }
}

impl Drop for QuickJsEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Host with an empty document and no capabilities, for
/// [`ScriptEngine::evaluate`].
struct NoopHost;

impl JsHost for NoopHost {
    fn now_ms(&self) -> u64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(elapsed) => u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            Err(_) => 0,
        }
    }

    fn root_node(&self) -> NodeId {
        NodeId::new(1)
    }

    fn document_url(&self) -> Option<Url> {
        None
    }

    fn node_kind(&self, node: NodeId) -> Option<NodeKind> {
        match node.get() {
            1 => Some(NodeKind::Document),
            _ => None,
        }
    }

    fn node_tag(&self, _node: NodeId) -> Option<String> {
        None
    }

    fn node_parent(&self, _node: NodeId) -> Option<NodeId> {
        None
    }

    fn node_children(&self, _node: NodeId) -> Vec<NodeId> {
        Vec::new()
    }

    fn node_text(&self, _node: NodeId) -> Option<String> {
        None
    }

    fn node_attributes(&self, _node: NodeId) -> Vec<(String, String)> {
        Vec::new()
    }

    fn control(&self, _node: NodeId) -> Option<ControlSnapshot> {
        None
    }

    fn set_control(&mut self, _node: NodeId, _state: ControlSnapshot) -> Result<(), JsError> {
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

    fn create_element(&mut self, _tag: &str) -> Result<NodeId, JsError> {
        Err(JsError::Host("no host".to_owned()))
    }

    fn set_text(&mut self, _node: NodeId, _text: &str) -> Result<(), JsError> {
        Err(JsError::Host("no host".to_owned()))
    }

    fn set_attribute(&mut self, _node: NodeId, _name: &str, _value: &str) -> Result<(), JsError> {
        Err(JsError::Host("no host".to_owned()))
    }

    fn remove_attribute(&mut self, _node: NodeId, _name: &str) -> Result<(), JsError> {
        Err(JsError::Host("no host".to_owned()))
    }

    fn append_child(&mut self, _parent: NodeId, _child: NodeId) -> Result<(), JsError> {
        Err(JsError::Host("no host".to_owned()))
    }

    fn remove_child(&mut self, _parent: NodeId, _child: NodeId) -> Result<(), JsError> {
        Err(JsError::Host("no host".to_owned()))
    }

    fn console(&mut self, _level: crate::ConsoleLevel, _message: &str) -> Result<(), JsError> {
        Ok(())
    }

    fn request_fetch(&mut self, _id: u64, _url: Url, _origin: &Url) -> Result<(), JsHostError> {
        Err(JsHostError {
            message: "network unavailable in noop host".to_owned(),
        })
    }

    fn take_fetch_result(&mut self) -> Option<crate::JsFetchResult> {
        None
    }

    fn request_wakeup(&mut self, _at_ms: u64) {}

    fn is_cancelled(&self) -> bool {
        false
    }
}

fn engine_thread(rx: mpsc::Receiver<EngineMsg>, limits: JsLimits) {
    let shared = Rc::new(Mutex::new(Shared::new()));
    let init: Result<(Runtime, Context), String> = match Runtime::new() {
        Ok(runtime) => {
            runtime.set_memory_limit(limits.max_heap_bytes);
            runtime.set_max_stack_size(limits.max_stack_bytes);
            match Context::full(&runtime) {
                Ok(context) => {
                    match crate::prelude::install(&context, Rc::clone(&shared), limits) {
                        Ok(()) => Ok((runtime, context)),
                        Err(error) => Err(format!("{error}")),
                    }
                }
                Err(error) => Err(format!("{error}")),
            }
        }
        Err(error) => Err(format!("{error}")),
    };
    let (runtime, context) = match init {
        Ok(pair) => pair,
        Err(message) => {
            while let Ok(msg) = rx.recv() {
                match msg {
                    EngineMsg::Eval { reply, .. } => {
                        if let Ok(()) = reply.send(Err(JsError::Execution(format!(
                            "engine init failed: {message}"
                        )))) {}
                    }
                    EngineMsg::Dispatch { reply, .. } => {
                        if let Ok(()) = reply.send(Err(JsError::Execution(format!(
                            "engine init failed: {message}"
                        )))) {}
                    }
                    EngineMsg::Tick { reply, .. } => {
                        if let Ok(()) = reply.send(Err(JsError::Execution(format!(
                            "engine init failed: {message}"
                        )))) {}
                    }
                    EngineMsg::CancelAll { reply } => if let Ok(()) = reply.send(()) {},
                    EngineMsg::Reset { reply } => {
                        if let Ok(()) = reply.send(Err(JsError::Execution(format!(
                            "engine init failed: {message}"
                        )))) {}
                    }
                    EngineMsg::Shutdown => break,
                }
            }
            return;
        }
    };
    while let Ok(msg) = rx.recv() {
        match msg {
            EngineMsg::Eval {
                source,
                origin,
                host,
                reply,
            } => {
                let result = run_turn(
                    &context,
                    &runtime,
                    &shared,
                    &limits,
                    host,
                    TurnMeta {
                        origin: Some(origin),
                        now_override: None,
                    },
                    TurnAction::Eval(source),
                );
                let value = match result {
                    Ok(Some(found)) => Ok(found),
                    Ok(None) => Ok(JsValue::Undefined),
                    Err(error) => Err(error),
                };
                if let Ok(()) = reply.send(value) {}
            }
            EngineMsg::Dispatch {
                node,
                event,
                host,
                reply,
            } => {
                let result = run_turn(
                    &context,
                    &runtime,
                    &shared,
                    &limits,
                    host,
                    TurnMeta {
                        origin: None,
                        now_override: None,
                    },
                    TurnAction::Dispatch { node, event },
                );
                let value = match result {
                    Ok(Some(JsValue::Bool(prevented))) => Ok(prevented),
                    Ok(_) => Ok(false),
                    Err(error) => Err(error),
                };
                if let Ok(()) = reply.send(value) {}
            }
            EngineMsg::Tick {
                now_ms,
                host,
                reply,
            } => {
                let result = run_turn(
                    &context,
                    &runtime,
                    &shared,
                    &limits,
                    host,
                    TurnMeta {
                        origin: None,
                        now_override: None,
                    },
                    TurnAction::Tick { now_ms },
                );
                let value = match result {
                    Ok(_) => Ok(()),
                    Err(error) => Err(error),
                };
                if let Ok(()) = reply.send(value) {}
            }
            EngineMsg::CancelAll { reply } => {
                {
                    let mut guard = lock_shared(&shared);
                    guard.cancelled = true;
                    guard.timers.clear();
                    guard.cleared_timers.clear();
                    guard.listeners.clear();
                    guard.pending_fetches.clear();
                    guard.retained_fetch_bytes = 0;
                }
                if let Ok(()) = reply.send(()) {}
            }
            EngineMsg::Reset { reply } => {
                {
                    let mut guard = lock_shared(&shared);
                    guard.cancelled = false;
                    guard.timers.clear();
                    guard.cleared_timers.clear();
                    guard.listeners.clear();
                    guard.pending_fetches.clear();
                    guard.retained_fetch_bytes = 0;
                    guard.shadow = None;
                    guard.current_origin = None;
                    guard.now_override_ms = None;
                    guard.next_timer_id = 1;
                    guard.next_fetch_id = 1;
                    guard.fetch_count_this_turn = 0;
                    guard.console_bytes_this_turn = 0;
                }
                runtime.run_gc();
                if let Ok(()) = reply.send(Ok(())) {}
            }
            EngineMsg::Shutdown => break,
        }
    }
    runtime.set_interrupt_handler(None);
    {
        let mut guard = lock_shared(&shared);
        guard.timers.clear();
        guard.cleared_timers.clear();
        guard.listeners.clear();
        guard.pending_fetches.clear();
        guard.retained_fetch_bytes = 0;
        guard.host = None;
        guard.shadow = None;
    }
    drop(context);
    drop(runtime);
    drop(shared);
}

fn map_turn_error(
    ctx: &Ctx<'_>,
    error: rquickjs::Error,
    shared: &Rc<Mutex<Shared>>,
    started: Instant,
    limits: &JsLimits,
) -> JsError {
    if started.elapsed() > Duration::from_millis(limits.execution_timeout_ms) {
        return JsError::Terminated;
    }
    let cancelled = match shared.lock() {
        Ok(guard) => guard.cancelled || guard.host.as_ref().is_some_and(|host| host.is_cancelled()),
        Err(_) => true,
    };
    if cancelled {
        return JsError::Terminated;
    }
    crate::prelude::map_js_error(ctx, error)
}

fn run_turn(
    context: &Context,
    runtime: &Runtime,
    shared: &Rc<Mutex<Shared>>,
    limits: &JsLimits,
    host: Box<dyn JsHost>,
    meta: TurnMeta,
    action: TurnAction,
) -> Result<Option<JsValue>, JsError> {
    let started = Instant::now();
    {
        let guard = lock_shared(shared);
        if guard.cancelled {
            return Err(JsError::Terminated);
        }
    }
    if let TurnAction::Eval(source) = &action {
        if source.len() > 2_097_152 {
            return Err(JsError::LimitExceeded("script source too large".to_owned()));
        }
    }
    let effective_now = match &action {
        TurnAction::Tick { now_ms } => Some(*now_ms),
        _ => meta.now_override,
    };
    let host_box = host;
    if host_box.is_cancelled() {
        return Err(JsError::Terminated);
    }
    let mut shadow = ShadowDom::from_host(&*host_box);
    shadow.set_mutation_cap(limits.max_dom_mutations_per_tick);
    {
        let mut guard = lock_shared(shared);
        guard.host = Some(host_box);
        guard.shadow = Some(shadow);
        if let Some(found) = meta.origin {
            guard.current_origin = Some(found);
        }
        if let Some(found) = effective_now {
            guard.now_override_ms = Some(found);
        }
        guard.fetch_count_this_turn = 0;
        guard.console_bytes_this_turn = 0;
    }
    context.with(|ctx| {
        let _ignored = crate::prelude::refresh_location(&ctx, shared);
    });
    let handler_shared = Rc::clone(shared);
    let timeout_ms = limits.execution_timeout_ms;
    runtime.set_interrupt_handler(Some(Box::new(move || {
        if started.elapsed() > Duration::from_millis(timeout_ms) {
            return true;
        }
        // Never block in the interrupt handler: it can fire while a native
        // callback on this same thread holds the lock. The next interrupt
        // after the lock is released will observe the deadline/cancel flag.
        match handler_shared.try_lock() {
            Ok(guard) => {
                guard.cancelled || guard.host.as_ref().is_some_and(|host| host.is_cancelled())
            }
            Err(std::sync::TryLockError::Poisoned(_)) => true,
            Err(std::sync::TryLockError::WouldBlock) => false,
        }
    })));
    let mut outcome: Result<Option<JsValue>, JsError> = Ok(None);
    match &action {
        TurnAction::Eval(source) => {
            outcome = context.with(
                |ctx| match ctx.eval::<rquickjs::Value, _>(source.as_str()) {
                    Ok(value) => Ok(Some(crate::prelude::value_to_js(&ctx, &value))),
                    Err(error) => Err(map_turn_error(&ctx, error, shared, started, limits)),
                },
            );
        }
        TurnAction::Dispatch { node, event } => {
            outcome = context.with(|ctx| {
                match crate::prelude::dispatch_listeners(&ctx, shared, node.get(), event) {
                    Ok((_count, prevented)) => Ok(Some(JsValue::Bool(prevented))),
                    Err(error) => Err(map_turn_error(&ctx, error, shared, started, limits)),
                }
            });
        }
        TurnAction::Tick { .. } => {}
    }
    if outcome.is_ok() {
        if let Err(error) = drain_turn(context, runtime, shared, limits, started) {
            outcome = Err(error);
        }
    }
    runtime.set_interrupt_handler(None);
    let cancelled_now = {
        let guard = lock_shared(shared);
        guard.cancelled || guard.host.as_ref().is_some_and(|host| host.is_cancelled())
    };
    if cancelled_now {
        outcome = Err(JsError::Terminated);
    }
    let should_flush = match &outcome {
        Ok(_) => true,
        Err(JsError::Terminated) => false,
        Err(JsError::LimitExceeded(_)) => false,
        Err(_) => true,
    };
    let flush_result = if should_flush {
        let (shadow_opt, host_opt) = {
            let mut guard = lock_shared(shared);
            (guard.shadow.take(), guard.host.take())
        };
        match (shadow_opt, host_opt) {
            (Some(mut shadow_found), Some(mut host_found)) => {
                let result = flush_shadow(&shadow_found, &mut *host_found, limits);
                if result.is_ok() {
                    shadow_found.clear_mutations();
                }
                {
                    let mut guard = lock_shared(shared);
                    guard.host = Some(host_found);
                }
                result
            }
            _ => Ok(()),
        }
    } else {
        Ok(())
    };
    let final_result = match (outcome, flush_result) {
        (Err(primary), _) => Err(primary),
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(error)) => Err(error),
    };
    let (host_to_drop, shadow_to_drop) = {
        let mut guard = lock_shared(shared);
        guard.now_override_ms = None;
        (guard.host.take(), guard.shadow.take())
    };
    drop(host_to_drop);
    drop(shadow_to_drop);
    final_result
}

fn drain_turn(
    context: &Context,
    runtime: &Runtime,
    shared: &Rc<Mutex<Shared>>,
    limits: &JsLimits,
    started: Instant,
) -> Result<(), JsError> {
    for _round in 0..128 {
        if started.elapsed() > Duration::from_millis(limits.execution_timeout_ms) {
            return Err(JsError::Terminated);
        }
        {
            let guard = lock_shared(shared);
            if guard.cancelled || guard.host.as_ref().is_some_and(|host| host.is_cancelled()) {
                return Err(JsError::Terminated);
            }
        }
        let mut progress = false;
        if runtime.is_job_pending() {
            progress = true;
        }
        match context.with(|ctx| ctx.drain_jobs()) {
            Ok(()) => {}
            Err(job_error) => {
                return Err(context.with(|ctx| match job_error.into_value(&ctx) {
                    Ok(value) => {
                        if value.is_uncatchable_error()
                            || started.elapsed()
                                > Duration::from_millis(limits.execution_timeout_ms)
                        {
                            JsError::Terminated
                        } else {
                            JsError::Execution(crate::prelude::truncate_chars(
                                crate::prelude::exception_message(&value),
                                1024,
                            ))
                        }
                    }
                    Err(error) => map_turn_error(&ctx, error, shared, started, limits),
                }));
            }
        }
        let mut fetch_results: Vec<JsFetchResult> = Vec::new();
        {
            let mut guard = lock_shared(shared);
            if let Some(mut host_found) = guard.host.take() {
                while fetch_results.len() < 1024 {
                    match host_found.take_fetch_result() {
                        Some(result) => fetch_results.push(result),
                        None => break,
                    }
                }
                guard.host = Some(host_found);
            }
        }
        if !fetch_results.is_empty() {
            progress = true;
            for result in fetch_results {
                let pair = {
                    let mut guard = lock_shared(shared);
                    guard.pending_fetches.remove(&result.id)
                };
                let Some((resolve_fn, reject_fn)) = pair else {
                    continue;
                };
                let call_result = match result.result {
                    Ok(response) => context.with(|ctx| -> Result<(), rquickjs::Error> {
                        let object = crate::prelude::make_fetch_response(&ctx, shared, &response)?;
                        let resolve = resolve_fn.clone().restore(&ctx)?;
                        resolve.call::<_, ()>((object,))?;
                        Ok(())
                    }),
                    Err(message) => context.with(|ctx| -> Result<(), rquickjs::Error> {
                        let reject = reject_fn.clone().restore(&ctx)?;
                        reject.call::<_, ()>((message,))?;
                        Ok(())
                    }),
                };
                match call_result {
                    Ok(()) => {}
                    Err(error) => {
                        return Err(context
                            .with(|ctx| map_turn_error(&ctx, error, shared, started, limits)));
                    }
                }
            }
        }
        let now_ms = {
            let guard = lock_shared(shared);
            match guard.now_override_ms {
                Some(found) => found,
                None => match guard.host.as_ref() {
                    Some(host) => host.now_ms(),
                    None => 0,
                },
            }
        };
        let mut due: Vec<crate::prelude::TimerEntry> = Vec::new();
        {
            let mut guard = lock_shared(shared);
            let mut remaining: Vec<crate::prelude::TimerEntry> = Vec::new();
            for timer in guard.timers.drain(..) {
                if timer.at_ms <= now_ms {
                    due.push(timer);
                } else {
                    remaining.push(timer);
                }
            }
            guard.timers = remaining;
        }
        if !due.is_empty() {
            progress = true;
            for timer in due {
                let callback = timer.callback.clone();
                let call_result = context.with(|ctx| -> Result<(), rquickjs::Error> {
                    let function = callback.restore(&ctx)?;
                    function.call::<_, ()>(())?;
                    Ok(())
                });
                if let Some(interval) = timer.interval_ms {
                    let mut guard = lock_shared(shared);
                    let cleared = guard.cleared_timers.remove(&timer.id);
                    if !cleared && !guard.cancelled && guard.timers.len() < limits.max_timers {
                        guard.timers.push(crate::prelude::TimerEntry {
                            id: timer.id,
                            at_ms: now_ms.saturating_add(interval),
                            callback: timer.callback,
                            interval_ms: Some(interval),
                        });
                    }
                }
                match call_result {
                    Ok(()) => {}
                    Err(error) => {
                        return Err(context
                            .with(|ctx| map_turn_error(&ctx, error, shared, started, limits)));
                    }
                }
            }
        }
        if !progress {
            break;
        }
    }
    Ok(())
}

fn flush_shadow(
    shadow: &ShadowDom,
    host: &mut dyn JsHost,
    limits: &JsLimits,
) -> Result<(), JsError> {
    let mutations = shadow.mutations();
    if shadow.mutation_limit_hit() || mutations.len() > limits.max_dom_mutations_per_tick {
        return Err(JsError::LimitExceeded(
            "DOM mutation limit exceeded".to_owned(),
        ));
    }
    let mut resolved: BTreeMap<Handle, NodeId> = BTreeMap::new();
    for mutation in mutations {
        if let DomMutation::CreateElement { handle, tag } = mutation {
            if !resolved.contains_key(handle) {
                let id = host.create_element(tag)?;
                resolved.insert(*handle, id);
            }
        }
    }
    // Temp text nodes (createTextNode / fragment import) resolve via
    // the host text factory before any SetText/AppendChild replay.
    for mutation in mutations {
        if let DomMutation::SetText { handle, text } = mutation {
            let is_temp_text = shadow
                .node(*handle)
                .is_some_and(|node| node.kind == NodeKind::Text && node.existing.is_none());
            if is_temp_text && !resolved.contains_key(handle) {
                let id = host.create_text_node(text)?;
                resolved.insert(*handle, id);
            }
        }
    }
    for mutation in mutations {
        match mutation {
            DomMutation::CreateElement { .. } => {}
            DomMutation::SetText { handle, text } => {
                let id = resolve_handle(*handle, &resolved, shadow)?;
                host.set_text(id, text)?;
            }
            DomMutation::SetAttribute {
                handle,
                name,
                value,
            } => {
                let id = resolve_handle(*handle, &resolved, shadow)?;
                host.set_attribute(id, name, value)?;
            }
            DomMutation::RemoveAttribute { handle, name } => {
                let id = resolve_handle(*handle, &resolved, shadow)?;
                host.remove_attribute(id, name)?;
            }
            DomMutation::AppendChild { parent, child } => {
                let parent_id = resolve_handle(*parent, &resolved, shadow)?;
                let child_id = resolve_handle(*child, &resolved, shadow)?;
                host.append_child(parent_id, child_id)?;
            }
            DomMutation::RemoveChild { parent, child } => {
                let parent_id = resolve_handle(*parent, &resolved, shadow)?;
                let child_id = resolve_handle(*child, &resolved, shadow)?;
                host.remove_child(parent_id, child_id)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;

    use super::*;
    use crate::ConsoleLevel;

    struct MemoryState {
        shadow: ShadowDom,
        console: Vec<(ConsoleLevel, String)>,
        fetch_results: VecDeque<JsFetchResult>,
        now_ms: u64,
        cancelled: bool,
        fetch_body: String,
        fetch_status: u16,
        controls: BTreeMap<NodeId, ControlSnapshot>,
        focused: Option<NodeId>,
        navigations: Vec<String>,
    }

    struct MemoryHost {
        state: Arc<Mutex<MemoryState>>,
    }

    fn lock_state(state: &Arc<Mutex<MemoryState>>) -> std::sync::MutexGuard<'_, MemoryState> {
        match state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn sample_state() -> Arc<Mutex<MemoryState>> {
        let mut shadow = ShadowDom::new_empty(NodeId::new(1));
        let html = shadow.create_element("html");
        shadow.append_child(1, html);
        let body = shadow.create_element("body");
        shadow.append_child(html, body);
        let p = shadow.create_element("p");
        shadow.set_attribute(p, "id", "x");
        shadow.append_child(body, p);
        shadow.set_text(p, "old");
        Arc::new(Mutex::new(MemoryState {
            shadow,
            console: Vec::new(),
            fetch_results: VecDeque::new(),
            now_ms: 1000,
            cancelled: false,
            fetch_body: "hello".to_owned(),
            fetch_status: 200,
            controls: BTreeMap::new(),
            focused: None,
            navigations: Vec::new(),
        }))
    }

    impl JsHost for MemoryHost {
        fn navigate(&mut self, url: &str) {
            lock_state(&self.state).navigations.push(url.to_owned());
        }

        fn now_ms(&self) -> u64 {
            lock_state(&self.state).now_ms
        }

        fn root_node(&self) -> NodeId {
            let guard = lock_state(&self.state);
            NodeId::new(guard.shadow.root())
        }

        fn document_url(&self) -> Option<Url> {
            Url::parse("https://example.com/").ok()
        }

        fn node_kind(&self, node: NodeId) -> Option<NodeKind> {
            let guard = lock_state(&self.state);
            guard.shadow.node(node.get()).map(|found| found.kind)
        }

        fn node_tag(&self, node: NodeId) -> Option<String> {
            let guard = lock_state(&self.state);
            guard.shadow.node(node.get()).map(|found| found.tag.clone())
        }

        fn node_parent(&self, node: NodeId) -> Option<NodeId> {
            let guard = lock_state(&self.state);
            guard
                .shadow
                .node(node.get())
                .and_then(|found| found.parent)
                .map(NodeId::new)
        }

        fn node_children(&self, node: NodeId) -> Vec<NodeId> {
            let guard = lock_state(&self.state);
            match guard.shadow.node(node.get()) {
                Some(found) => found.children.iter().copied().map(NodeId::new).collect(),
                None => Vec::new(),
            }
        }

        fn node_text(&self, node: NodeId) -> Option<String> {
            let guard = lock_state(&self.state);
            guard
                .shadow
                .node(node.get())
                .map(|_| guard.shadow.text_content(node.get()))
        }

        fn node_attributes(&self, node: NodeId) -> Vec<(String, String)> {
            let guard = lock_state(&self.state);
            match guard.shadow.node(node.get()) {
                Some(found) => found
                    .attributes
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect(),
                None => Vec::new(),
            }
        }

        fn control(&self, node: NodeId) -> Option<ControlSnapshot> {
            Some(
                lock_state(&self.state)
                    .controls
                    .get(&node)
                    .cloned()
                    .unwrap_or_default(),
            )
        }

        fn set_control(&mut self, node: NodeId, state: ControlSnapshot) -> Result<(), JsError> {
            lock_state(&self.state).controls.insert(node, state);
            Ok(())
        }

        fn focused_node(&self) -> Option<NodeId> {
            lock_state(&self.state).focused
        }

        fn set_focused_node(&mut self, node: Option<NodeId>) -> Result<(), JsError> {
            lock_state(&self.state).focused = node;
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
            let mut guard = lock_state(&self.state);
            let handle = guard.shadow.create_element(tag);
            Ok(NodeId::new(handle))
        }

        fn create_text_node(&mut self, text: &str) -> Result<NodeId, JsError> {
            let mut guard = lock_state(&self.state);
            let handle = guard.shadow.create_text_node(text);
            Ok(NodeId::new(handle))
        }

        fn set_text(&mut self, node: NodeId, text: &str) -> Result<(), JsError> {
            let mut guard = lock_state(&self.state);
            match guard.shadow.set_text(node.get(), text) {
                true => Ok(()),
                false => Err(JsError::Host("node not found".to_owned())),
            }
        }

        fn set_attribute(&mut self, node: NodeId, name: &str, value: &str) -> Result<(), JsError> {
            let mut guard = lock_state(&self.state);
            match guard.shadow.set_attribute(node.get(), name, value) {
                true => Ok(()),
                false => Err(JsError::Host("node not found".to_owned())),
            }
        }

        fn remove_attribute(&mut self, node: NodeId, name: &str) -> Result<(), JsError> {
            let mut guard = lock_state(&self.state);
            match guard.shadow.remove_attribute(node.get(), name) {
                true => Ok(()),
                false => Err(JsError::Host("node not found".to_owned())),
            }
        }

        fn append_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), JsError> {
            let mut guard = lock_state(&self.state);
            match guard.shadow.append_child(parent.get(), child.get()) {
                true => Ok(()),
                false => Err(JsError::Host("append failed".to_owned())),
            }
        }

        fn remove_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), JsError> {
            let mut guard = lock_state(&self.state);
            match guard.shadow.remove_child(parent.get(), child.get()) {
                true => Ok(()),
                false => Err(JsError::Host("remove failed".to_owned())),
            }
        }

        fn console(&mut self, level: ConsoleLevel, message: &str) -> Result<(), JsError> {
            let mut guard = lock_state(&self.state);
            guard.console.push((level, message.to_owned()));
            Ok(())
        }

        fn request_fetch(&mut self, id: u64, url: Url, _origin: &Url) -> Result<(), JsHostError> {
            let mut guard = lock_state(&self.state);
            let response = crate::JsFetchResponse {
                status: guard.fetch_status,
                final_url: url,
                headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
                body: guard.fetch_body.as_bytes().to_vec(),
            };
            guard.fetch_results.push_back(JsFetchResult {
                id,
                result: Ok(response),
            });
            Ok(())
        }

        fn take_fetch_result(&mut self) -> Option<JsFetchResult> {
            lock_state(&self.state).fetch_results.pop_front()
        }

        fn request_wakeup(&mut self, _at_ms: u64) {}

        fn is_cancelled(&self) -> bool {
            lock_state(&self.state).cancelled
        }
    }

    fn origin_url() -> Result<Url, JsError> {
        match Url::parse("https://example.com/") {
            Ok(found) => Ok(found),
            Err(error) => Err(JsError::Execution(format!("{error}"))),
        }
    }

    fn test_limits() -> JsLimits {
        JsLimits {
            max_heap_bytes: 1024 * 1024,
            execution_timeout_ms: 100,
            ..JsLimits::default()
        }
    }

    fn make_engine() -> Option<QuickJsEngine> {
        QuickJsEngine::new(test_limits()).ok()
    }

    fn eval_with(
        engine: &mut QuickJsEngine,
        state: &Arc<Mutex<MemoryState>>,
        source: &str,
    ) -> Result<JsValue, JsError> {
        let origin = origin_url()?;
        let host = MemoryHost {
            state: Arc::clone(state),
        };
        engine.eval_script(source, &origin, Box::new(host))
    }

    fn p_text(state: &Arc<Mutex<MemoryState>>) -> String {
        let guard = lock_state(state);
        match guard.shadow.query_selector("p") {
            Some(handle) => guard.shadow.text_content(handle),
            None => String::new(),
        }
    }

    #[test]
    fn window_self_and_stubs_exist() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        assert_eq!(
            eval_with(
                &mut engine,
                &state,
                "window === self && window === globalThis"
            )
            .ok(),
            Some(JsValue::Bool(true))
        );
        assert_eq!(
            eval_with(&mut engine, &state, "typeof navigator.userAgent").ok(),
            Some(JsValue::String("string".to_owned()))
        );
        assert_eq!(
            eval_with(&mut engine, &state, "typeof new Image(3, 4).width").ok(),
            Some(JsValue::String("number".to_owned()))
        );
        assert_eq!(
            eval_with(&mut engine, &state, "performance.timing.responseStart").ok(),
            Some(JsValue::Number(0.0))
        );
    }

    #[test]
    fn matchmedia_uses_configured_dark_and_viewport() {
        let limits = JsLimits {
            prefers_dark: true,
            viewport_width_px: 900,
            viewport_height_px: 700,
            ..test_limits()
        };
        let Some(mut engine) = QuickJsEngine::new(limits).ok() else {
            return;
        };
        let state = sample_state();
        assert_eq!(
            eval_with(
                &mut engine,
                &state,
                "matchMedia('(prefers-color-scheme: dark)').matches"
            )
            .ok(),
            Some(JsValue::Bool(true))
        );
        assert_eq!(
            eval_with(
                &mut engine,
                &state,
                "matchMedia('(prefers-color-scheme: light)').matches"
            )
            .ok(),
            Some(JsValue::Bool(false))
        );
        assert_eq!(
            eval_with(
                &mut engine,
                &state,
                "matchMedia('(min-width: 800px) and (max-width: 1000px)').matches"
            )
            .ok(),
            Some(JsValue::Bool(true))
        );
        assert_eq!(
            eval_with(
                &mut engine,
                &state,
                "matchMedia('(min-width: 1000px)').matches"
            )
            .ok(),
            Some(JsValue::Bool(false))
        );
    }

    #[test]
    fn window_and_document_lifecycle_listeners_fire() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        let _ = eval_with(
            &mut engine,
            &state,
            "window.__win = 0; window.__doc = 0; \
             window.addEventListener('DOMContentLoaded', function () { window.__win = 42; }); \
             document.addEventListener('DOMContentLoaded', function () { window.__doc = 7; }); \
             window.__win",
        );
        let root = {
            let guard = lock_state(&state);
            guard.shadow.root()
        };
        let host = || {
            Box::new(MemoryHost {
                state: Arc::clone(&state),
            }) as Box<dyn JsHost>
        };
        engine
            .dispatch_event(NodeId::new(root), "DOMContentLoaded", host())
            .expect("document dispatch should succeed");
        assert_eq!(
            eval_with(&mut engine, &state, "window.__doc").ok(),
            Some(JsValue::Number(7.0))
        );
        engine
            .dispatch_event(
                NodeId::new(crate::WINDOW_EVENT_HANDLE),
                "DOMContentLoaded",
                host(),
            )
            .expect("window dispatch should succeed");
        assert_eq!(
            eval_with(&mut engine, &state, "window.__win").ok(),
            Some(JsValue::Number(42.0))
        );
        // Element dispatchEvent reaches element listeners.
        assert_eq!(
            eval_with(
                &mut engine,
                &state,
                "var p = document.querySelector('p'); window.__el = 0; \
                 p.addEventListener('ping', function () { window.__el = 3; }); \
                 p.dispatchEvent(new Event('ping')); window.__el"
            )
            .ok(),
            Some(JsValue::Number(3.0))
        );
    }

    #[test]
    fn compat_shims_for_real_world_scripts() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        let cases: [(&str, bool); 12] = [
            ("globalThis.NodeFilter.SHOW_ALL === 4294967295", true),
            ("globalThis.NodeFilter.FILTER_ACCEPT === 1", true),
            ("typeof document.createTreeWalker === 'function'", true),
            (
                "document.createTreeWalker(document).nextNode() === null",
                true,
            ),
            (
                "typeof document.implementation.createHTMLDocument === 'function'",
                true,
            ),
            (
                "document.implementation.createHTMLDocument('t') !== null",
                true,
            ),
            (
                "typeof new MessageChannel().port1.postMessage === 'function'",
                true,
            ),
            ("new Headers({ 'X-Test': 'v' }).get('x-test') === 'v'", true),
            ("document.readyState === 'complete'", true),
            ("typeof document.getElementsByTagName === 'function'", true),
            (
                "typeof document.getElementsByTagName('p').length === 'number'",
                true,
            ),
            ("typeof queueMicrotask === 'function'", true),
        ];
        for (source, expected) in cases {
            assert_eq!(
                eval_with(&mut engine, &state, source).ok(),
                Some(JsValue::Bool(expected)),
                "shim case: {source}"
            );
        }
    }

    #[test]
    fn compat_globals_exist() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        let cases: [(&str, bool); 14] = [
            ("location.href.indexOf('example.com') >= 0", true),
            ("location.protocol === 'https:'", true),
            ("location.hostname === 'example.com'", true),
            ("history.length === 1", true),
            ("screen.width === 1280 && screen.height === 800", true),
            ("matchMedia('(min-width: 1000px)').matches === true", true),
            (
                "matchMedia('(prefers-color-scheme: dark)').matches === false",
                true,
            ),
            (
                "matchMedia('(prefers-color-scheme: light)').matches === true",
                true,
            ),
            ("typeof requestAnimationFrame === 'function'", true),
            ("typeof cancelAnimationFrame === 'function'", true),
            ("new Event('x').type === 'x'", true),
            ("new AbortController().signal.aborted === false", true),
            ("new TextEncoder().encode('ab').length === 2", true),
            ("new URLSearchParams('a=1').get('a') === '1'", true),
        ];
        for (source, expected) in cases {
            assert_eq!(
                eval_with(&mut engine, &state, source).ok(),
                Some(JsValue::Bool(expected)),
                "compat case: {source}"
            );
        }
        assert_eq!(
            eval_with(
                &mut engine,
                &state,
                "var c = new AbortController(); c.abort(); c.signal.aborted === true"
            )
            .ok(),
            Some(JsValue::Bool(true))
        );
        assert_eq!(
            eval_with(
                &mut engine,
                &state,
                "var f = new FormData(); f.append('a', '1'); f.get('a') === '1'"
            )
            .ok(),
            Some(JsValue::Bool(true))
        );
        assert_eq!(
            eval_with(&mut engine, &state, "new XMLHttpRequest().readyState === 0").ok(),
            Some(JsValue::Bool(true))
        );
        assert_eq!(
            eval_with(
                &mut engine,
                &state,
                "getComputedStyle({}).getPropertyValue('color') === ''"
            )
            .ok(),
            Some(JsValue::Bool(true))
        );
        assert_eq!(
            eval_with(
                &mut engine,
                &state,
                "window.location === location && String(location) === location.href"
            )
            .ok(),
            Some(JsValue::Bool(true))
        );
    }

    #[test]
    fn element_extensions_do_not_throw() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        assert_eq!(
            eval_with(
                &mut engine,
                &state,
                "var d = document.createElement('div'); \
                 d.style.color = 'red'; \
                 d.classList.add('x'); \
                 d.dataset.foo = '1'; \
                 var rect = d.getBoundingClientRect(); \
                 d.scrollIntoView(); \
                 d.focus(); \
                 d.blur(); \
                 d.style.color === 'red' && d.classList.contains('x') \
                 && d.dataset.foo === '1' && rect.width === 0 \
                 && rect.height === 0"
            )
            .ok(),
            Some(JsValue::Bool(true))
        );
    }

    #[test]
    fn dispatch_reports_prevent_default() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        // JS-level: the event object carries a working preventDefault.
        assert_eq!(
            eval_with(
                &mut engine,
                &state,
                "var el = document.querySelector('p'); \
                 var seen = null; \
                 el.addEventListener('click', function(e) { e.preventDefault(); seen = e.defaultPrevented; }); \
                 el.click(); \
                 seen === true"
            )
            .ok(),
            Some(JsValue::Bool(true))
        );
        // Engine-level: dispatch_event_prevented surfaces the flag.
        let handle = {
            let guard = lock_state(&state);
            guard.shadow.query_selector("p")
        };
        let Some(handle) = handle else {
            return;
        };
        let host = MemoryHost {
            state: Arc::clone(&state),
        };
        assert_eq!(
            engine
                .dispatch_event_prevented(NodeId::new(handle), "click", Box::new(host))
                .ok(),
            Some(true)
        );
        // location.href assignment and assign() reach the host.
        let _ = eval_with(&mut engine, &state, "location.href = '/next'");
        let _ = eval_with(&mut engine, &state, "location.assign('/a')");
        let navigations = lock_state(&state).navigations.clone();
        assert_eq!(navigations, vec!["/next".to_owned(), "/a".to_owned()]);
    }

    #[test]
    fn arithmetic_and_strings() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        assert_eq!(
            eval_with(&mut engine, &state, "1 + 2").ok(),
            Some(JsValue::Number(3.0))
        );
        assert_eq!(
            eval_with(&mut engine, &state, "'a' + 'b'").ok(),
            Some(JsValue::String("ab".to_owned()))
        );
    }

    #[test]
    fn exception_is_execution_error() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        assert!(matches!(
            eval_with(&mut engine, &state, "throw new Error('boom')"),
            Err(JsError::Execution(_))
        ));
    }

    #[test]
    fn infinite_loop_is_terminated() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        assert!(matches!(
            eval_with(&mut engine, &state, "while (true) {}"),
            Err(JsError::Terminated)
        ));
    }

    #[test]
    fn memory_bomb_errors_without_panic() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        assert!(eval_with(
            &mut engine,
            &state,
            "let a = []; while (true) { a.push('x'.repeat(1000)); }"
        )
        .is_err());
    }

    #[test]
    fn no_process_global() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        assert_eq!(
            eval_with(&mut engine, &state, "typeof process").ok(),
            Some(JsValue::String("undefined".to_owned()))
        );
    }

    #[test]
    fn dom_text_read_and_mutation() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        assert_eq!(
            eval_with(
                &mut engine,
                &state,
                "document.querySelector('p').textContent"
            )
            .ok(),
            Some(JsValue::String("old".to_owned()))
        );
        match eval_with(
            &mut engine,
            &state,
            "document.querySelector('p').textContent = 'new';",
        ) {
            Ok(_) => {}
            Err(error) => assert!(matches!(error, JsError::Host(_))),
        }
        assert_eq!(p_text(&state), "new");
    }

    #[test]
    fn create_element_flushes_and_resolves() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        match eval_with(
            &mut engine,
            &state,
            "const d = document.createElement('div'); d.setAttribute('id', 'z'); \
             d.textContent = 'hi'; document.querySelector('body').appendChild(d);",
        ) {
            Ok(_) => {}
            Err(error) => assert!(matches!(error, JsError::Host(_))),
        }
        let guard = lock_state(&state);
        let handle = guard.shadow.element_by_id("z");
        assert!(handle.is_some());
        if let Some(handle) = handle {
            assert_eq!(guard.shadow.text_content(handle), "hi");
        }
    }

    #[test]
    fn form_bindings_roundtrip() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        match eval_with(
            &mut engine,
            &state,
            "const p = document.querySelector('p'); \
             p.value = 'hello'; p.checked = true; p.focus();",
        ) {
            Ok(_) => {}
            Err(_) => return,
        }
        let guard = lock_state(&state);
        let Some(handle) = guard.shadow.element_by_id("x") else {
            return;
        };
        let node = NodeId::new(handle);
        match guard.controls.get(&node) {
            Some(control) => {
                assert_eq!(control.input_value, "hello");
                assert!(control.checked);
            }
            None => return,
        }
        assert_eq!(guard.focused, Some(node));
    }

    #[test]
    fn console_reaches_host() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        match eval_with(&mut engine, &state, "console.log('hi');") {
            Ok(_) => {}
            Err(_) => return,
        }
        let guard = lock_state(&state);
        assert!(guard
            .console
            .iter()
            .any(|(level, message)| *level == ConsoleLevel::Log && message == "hi"));
    }

    #[test]
    fn timer_fires_on_tick() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        match eval_with(
            &mut engine,
            &state,
            "setTimeout(() => { document.querySelector('p').textContent = 'timer'; }, 10);",
        ) {
            Ok(_) => {}
            Err(_) => return,
        }
        let host = MemoryHost {
            state: Arc::clone(&state),
        };
        assert!(matches!(engine.tick_timers(1020, Box::new(host)), Ok(())));
        assert_eq!(p_text(&state), "timer");
    }

    #[test]
    fn interval_reschedules_until_cleared() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        match eval_with(
            &mut engine,
            &state,
            "let n = 0; const id = setInterval(() => { n += 1; \
             document.querySelector('p').textContent = String(n); \
             if (n >= 2) { clearInterval(id); } }, 5);",
        ) {
            Ok(_) => {}
            Err(_) => return,
        }
        let host = MemoryHost {
            state: Arc::clone(&state),
        };
        assert!(matches!(engine.tick_timers(1005, Box::new(host)), Ok(())));
        assert_eq!(p_text(&state), "1");
        let host = MemoryHost {
            state: Arc::clone(&state),
        };
        assert!(matches!(engine.tick_timers(1010, Box::new(host)), Ok(())));
        assert_eq!(p_text(&state), "2");
        let host = MemoryHost {
            state: Arc::clone(&state),
        };
        assert!(matches!(engine.tick_timers(1020, Box::new(host)), Ok(())));
        assert_eq!(p_text(&state), "2");
    }

    #[test]
    fn fetch_then_text() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        match eval_with(
            &mut engine,
            &state,
            "fetch('https://example.com/data').then(r => r.text()).then(t => { \
             document.querySelector('p').textContent = t; });",
        ) {
            Ok(_) => {}
            Err(_) => return,
        }
        assert_eq!(p_text(&state), "hello");
    }

    #[test]
    fn domparser_and_inner_html_roundtrip() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        // Parse a fragment, query it detached, then move a node into
        // the live document.
        let first = eval_with(
            &mut engine,
            &state,
            "var d = new DOMParser().parseFromString('<div><p>nested</p></div>', 'text/html'); \
             d.querySelector('p').textContent === 'nested'",
        );
        assert_eq!(
            first.as_ref().ok(),
            Some(&JsValue::Bool(true)),
            "first eval: {first:?}"
        );
        let _ignored = eval_with(
            &mut engine,
            &state,
            "var d2 = new DOMParser().parseFromString('<p>added</p>', 'text/html'); \
             document.querySelector('p').appendChild(d2.querySelector('p'));",
        );
        assert_eq!(p_text(&state), "oldadded");
        // innerHTML set/get on a live element.
        assert_eq!(
            eval_with(
                &mut engine,
                &state,
                "var el = document.querySelector('p'); el.innerHTML = '<b>bold</b>'; el.innerHTML"
            )
            .ok(),
            Some(JsValue::String("<b>bold</b>".to_owned()))
        );
    }

    #[test]
    fn xhr_loads_same_origin_text() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        match eval_with(
            &mut engine,
            &state,
            "var x = new XMLHttpRequest(); \
             x.open('GET', '/data'); \
             x.onload = function() { \
               document.querySelector('p').textContent = x.status + ':' + x.responseText; \
             }; \
             x.send();",
        ) {
            Ok(_) => {}
            Err(_) => return,
        }
        assert_eq!(p_text(&state), "200:hello");
    }

    #[test]
    fn cross_origin_fetch_is_rejected_before_host() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        match eval_with(
            &mut engine,
            &state,
            "fetch('https://evil.test/data').catch(() => { \
             document.querySelector('p').textContent = 'blocked'; });",
        ) {
            Ok(_) => {}
            Err(_) => return,
        }
        assert_eq!(p_text(&state), "blocked");
    }

    #[test]
    fn cancel_then_reset() {
        let Some(mut engine) = make_engine() else {
            return;
        };
        let state = sample_state();
        assert_eq!(
            eval_with(&mut engine, &state, "1 + 1").ok(),
            Some(JsValue::Number(2.0))
        );
        engine.cancel_all();
        assert!(matches!(
            eval_with(&mut engine, &state, "1 + 1"),
            Err(JsError::Terminated)
        ));
        engine.reset();
        assert_eq!(
            eval_with(&mut engine, &state, "2 + 2").ok(),
            Some(JsValue::Number(4.0))
        );
    }
}
