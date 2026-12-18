//! Host-side JS bindings installed into the QuickJS context.
//!
//! All Rust closures lock [`Shared`] only briefly and never invoke JS
//! callbacks or user code while holding the lock. The one exception is
//! `JsHost::console` / `JsHost::request_fetch`, which only record or queue
//! work on the host and never call back into the engine.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};

use browser_core::{NodeId, Origin, Url};
use rquickjs::function::{Opt, Rest};
use rquickjs::object::Accessor;
use rquickjs::{Array, Ctx, Function, IntoJs, Object, Persistent, Promise, Value};

use crate::shadow::{Handle, ShadowDom};
use crate::{
    ConsoleLevel, FetchId, JsError, JsFetchResponse, JsHost, JsHostError, JsLimits, JsValue,
    StorageKind,
};

pub(crate) type SavedFunction = Persistent<Function<'static>>;

const MAX_LISTENERS_PER_TARGET: usize = 256;
const MAX_RETAINED_FETCH_BYTES: usize = 64 * 1024 * 1024;

pub(crate) struct TimerEntry {
    pub(crate) id: u64,
    pub(crate) at_ms: u64,
    pub(crate) callback: SavedFunction,
    pub(crate) interval_ms: Option<u64>,
}

/// State shared between the engine thread and installed JS closures.
pub(crate) struct Shared {
    pub(crate) host: Option<Box<dyn JsHost>>,
    pub(crate) shadow: Option<ShadowDom>,
    pub(crate) current_origin: Option<Url>,
    pub(crate) now_override_ms: Option<u64>,
    pub(crate) timers: Vec<TimerEntry>,
    pub(crate) cleared_timers: BTreeSet<u64>,
    pub(crate) listeners: BTreeMap<(Handle, String), Vec<SavedFunction>>,
    pub(crate) pending_fetches: BTreeMap<FetchId, (SavedFunction, SavedFunction)>,
    pub(crate) retained_fetch_bytes: usize,
    pub(crate) next_timer_id: u64,
    pub(crate) next_fetch_id: u64,
    pub(crate) fetch_count_this_turn: usize,
    pub(crate) console_bytes_this_turn: usize,
    pub(crate) cancelled: bool,
}

impl Shared {
    pub(crate) fn new() -> Self {
        Self {
            host: None,
            shadow: None,
            current_origin: None,
            now_override_ms: None,
            timers: Vec::new(),
            cleared_timers: BTreeSet::new(),
            listeners: BTreeMap::new(),
            pending_fetches: BTreeMap::new(),
            retained_fetch_bytes: 0,
            next_timer_id: 1,
            next_fetch_id: 1,
            fetch_count_this_turn: 0,
            console_bytes_this_turn: 0,
            cancelled: false,
        }
    }
}

/// Locks shared state, recovering the inner value if a previous holder
/// panicked. Callers that must fail closed on poison (the interrupt
/// handler) lock directly instead.
pub(crate) fn lock_shared(shared: &Rc<Mutex<Shared>>) -> MutexGuard<'_, Shared> {
    match shared.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

pub(crate) fn truncate_chars(text: String, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text
    } else {
        text.chars().take(max_chars).collect()
    }
}

pub(crate) fn exception_message(value: &Value<'_>) -> String {
    if let Some(text) = value.as_string() {
        if let Ok(found) = text.to_string() {
            return found;
        }
    }
    if let Some(object) = value.as_object() {
        if let Ok(message) = object.get::<_, String>("message") {
            if !message.is_empty() {
                return message;
            }
        }
    }
    format!("{value:?}")
}

/// Maps a QuickJS error onto the sandbox error model. An uncatchable
/// exception is how QuickJS surfaces an interrupt-handler abort.
pub(crate) fn map_js_error(ctx: &Ctx<'_>, error: rquickjs::Error) -> JsError {
    match error {
        rquickjs::Error::Exception => {
            let caught = ctx.catch();
            if caught.is_uncatchable_error() {
                JsError::Terminated
            } else {
                JsError::Execution(truncate_chars(exception_message(&caught), 1024))
            }
        }
        rquickjs::Error::Allocation => {
            JsError::LimitExceeded("script memory limit exceeded".to_owned())
        }
        other => JsError::Execution(truncate_chars(format!("{other}"), 1024)),
    }
}

fn format_value(value: &Value<'_>) -> String {
    if value.is_undefined() {
        return "undefined".to_owned();
    }
    if value.is_null() {
        return "null".to_owned();
    }
    if let Some(flag) = value.as_bool() {
        return flag.to_string();
    }
    if let Some(number) = value.as_number() {
        return number.to_string();
    }
    if let Some(text) = value.as_string() {
        match text.to_string() {
            Ok(found) => return truncate_chars(found, 256),
            Err(_) => return "[unprintable string]".to_owned(),
        }
    }
    if value.is_big_int() {
        return "[bigint]".to_owned();
    }
    "[object Object]".to_owned()
}

/// Converts a JS completion value to the engine boundary model.
pub(crate) fn value_to_js<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> JsValue {
    if value.is_undefined() {
        return JsValue::Undefined;
    }
    if value.is_null() {
        return JsValue::Null;
    }
    if let Some(flag) = value.as_bool() {
        return JsValue::Bool(flag);
    }
    if let Some(number) = value.as_number() {
        return JsValue::Number(number);
    }
    if let Some(text) = value.as_string() {
        return match text.to_string() {
            Ok(found) => JsValue::String(found),
            Err(_) => JsValue::String(String::new()),
        };
    }
    if value.is_big_int() {
        return JsValue::String("[bigint]".to_owned());
    }
    if value.is_object() || value.is_array() || value.is_function() || value.is_promise() {
        return match ctx.json_stringify(value.clone()) {
            Ok(Some(text)) => match text.to_string() {
                Ok(found) => JsValue::Object(truncate_chars(found, 4096)),
                Err(_) => JsValue::Object("[object]".to_owned()),
            },
            _ => JsValue::Object("[object]".to_owned()),
        };
    }
    JsValue::String("[unsupported]".to_owned())
}

fn rejected_promise<'js>(ctx: &Ctx<'js>, message: &str) -> Result<Promise<'js>, rquickjs::Error> {
    let (promise, _resolve, reject) = Promise::new(ctx)?;
    match reject.call::<_, ()>((message.to_owned(),)) {
        Ok(()) => Ok(promise),
        Err(error) => Err(error),
    }
}

fn fetch_impl<'js>(
    ctx: &Ctx<'js>,
    shared: &Rc<Mutex<Shared>>,
    limits: JsLimits,
    raw_url: &str,
) -> Result<Promise<'js>, rquickjs::Error> {
    let (id, origin, parsed) = {
        let mut guard = lock_shared(shared);
        if guard.fetch_count_this_turn >= limits.max_pending_fetches
            || guard.pending_fetches.len() >= limits.max_pending_fetches
        {
            drop(guard);
            return rejected_promise(ctx, "too many pending fetches");
        }
        let Some(origin) = guard.current_origin.clone() else {
            drop(guard);
            return rejected_promise(ctx, "no document origin");
        };
        let parsed = match Url::parse(raw_url) {
            Ok(url) => url,
            Err(_) => match origin.join(raw_url) {
                Ok(url) => url,
                Err(_) => {
                    drop(guard);
                    return rejected_promise(ctx, "invalid url");
                }
            },
        };
        if !same_origin(&origin, &parsed) {
            drop(guard);
            return rejected_promise(ctx, "cross-origin fetch blocked");
        }
        guard.fetch_count_this_turn = guard.fetch_count_this_turn.saturating_add(1);
        let id = guard.next_fetch_id;
        guard.next_fetch_id = guard.next_fetch_id.saturating_add(1);
        (id, origin, parsed)
    };

    let (promise, resolve, reject) = Promise::new(ctx)?;
    let request_result = {
        let mut guard = lock_shared(shared);
        guard.pending_fetches.insert(
            id,
            (
                Persistent::save(ctx, resolve),
                Persistent::save(ctx, reject.clone()),
            ),
        );
        match guard.host.as_mut() {
            Some(host) => host.request_fetch(id, parsed, &origin),
            None => Err(JsHostError {
                message: "no host".to_owned(),
            }),
        }
    };
    if let Err(error) = request_result {
        let _ = lock_shared(shared).pending_fetches.remove(&id);
        let _ = reject.call::<_, ()>((error.message,));
    }
    Ok(promise)
}

fn same_origin(left: &Url, right: &Url) -> bool {
    if !matches!(left.scheme(), "http" | "https") || !matches!(right.scheme(), "http" | "https") {
        return false;
    }
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

/// Builds the JS `Response` object for a settled fetch.
pub(crate) fn make_fetch_response<'js>(
    ctx: &Ctx<'js>,
    shared: &Rc<Mutex<Shared>>,
    response: &JsFetchResponse,
) -> Result<Object<'js>, rquickjs::Error> {
    let object = Object::new(ctx.clone())?;
    object.set("status", f64::from(response.status))?;
    object.set("ok", (200..300).contains(&response.status))?;
    object.set("url", response.final_url.to_string())?;
    let headers = Object::new(ctx.clone())?;
    let mut seen: Vec<String> = Vec::new();
    for (name, value) in &response.headers {
        let key = name.to_ascii_lowercase();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key.clone());
        headers.set(key, value.clone())?;
    }
    object.set("headers", headers)?;
    let body: Arc<[u8]> = Arc::from(response.body.clone());
    {
        let mut guard = lock_shared(shared);
        let new_total = guard.retained_fetch_bytes.saturating_add(body.len());
        if new_total > MAX_RETAINED_FETCH_BYTES {
            return Err(rquickjs::Error::Unknown);
        }
        guard.retained_fetch_bytes = new_total;
    }
    let body_text = Arc::clone(&body);
    object.set(
        "text",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>| -> Result<Value<'js>, rquickjs::Error> {
                let (promise, resolve, _reject) = Promise::new(&ctx)?;
                let text = String::from_utf8_lossy(&body_text).into_owned();
                match resolve.call::<_, ()>((text,)) {
                    Ok(()) => Ok(promise.into_value()),
                    Err(error) => Err(error),
                }
            },
        )?,
    )?;
    let body_json = Arc::clone(&body);
    object.set(
        "json",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>| -> Result<Value<'js>, rquickjs::Error> {
                let (promise, resolve, reject) = Promise::new(&ctx)?;
                let text = String::from_utf8_lossy(&body_json).into_owned();
                match ctx.json_parse(text) {
                    Ok(value) => match resolve.call::<_, ()>((value,)) {
                        Ok(()) => Ok(promise.into_value()),
                        Err(error) => Err(error),
                    },
                    Err(_) => match reject.call::<_, ()>(("invalid json".to_owned(),)) {
                        Ok(()) => Ok(promise.into_value()),
                        Err(error) => Err(error),
                    },
                }
            },
        )?,
    )?;
    Ok(object)
}

fn element_handle(child: &Object<'_>) -> Result<Handle, rquickjs::Error> {
    // Stored as a decimal string: JS numbers are f64 and cannot exactly
    // represent temporary handles descending from u64::MAX.
    match child.get::<_, String>("__handle") {
        Ok(raw) => match raw.parse::<u64>() {
            Ok(handle) => Ok(handle),
            Err(_) => Err(rquickjs::Error::Unknown),
        },
        Err(_) => child.get::<_, u64>("__handle"),
    }
}

/// Builds a JS element proxy bound to one shadow handle.
pub(crate) fn make_element<'js>(
    ctx: &Ctx<'js>,
    shared: &Rc<Mutex<Shared>>,
    handle: Handle,
) -> Result<Object<'js>, rquickjs::Error> {
    let object = Object::new(ctx.clone())?;
    object.set("__handle", handle.to_string())?;
    let shared_get = Rc::clone(shared);
    let getter = move || -> String {
        let guard = lock_shared(&shared_get);
        match guard.shadow.as_ref() {
            Some(shadow) => shadow.text_content(handle),
            None => String::new(),
        }
    };
    let shared_set = Rc::clone(shared);
    let setter = move |value: Value<'js>| {
        let text = match value.as_string() {
            Some(text) => text.to_string().unwrap_or_default(),
            None => format_value(&value),
        };
        let mut guard = lock_shared(&shared_set);
        if let Some(shadow) = guard.shadow.as_mut() {
            if shadow.set_text(handle, &text) {}
        }
    };
    object.prop("textContent", Accessor::new(getter, setter))?;

    let shared_value = Rc::clone(shared);
    let value_getter = move || -> String {
        let guard = lock_shared(&shared_value);
        guard
            .host
            .as_ref()
            .and_then(|host| host.control(NodeId::new(handle)))
            .map(|state| state.input_value)
            .unwrap_or_default()
    };
    let shared_value_set = Rc::clone(shared);
    let value_setter = move |value: Value<'js>| {
        let text = match value.as_string() {
            Some(text) => text.to_string().unwrap_or_default(),
            None => format_value(&value),
        };
        let mut guard = lock_shared(&shared_value_set);
        if let Some(host) = guard.host.as_mut() {
            let mut state = host.control(NodeId::new(handle)).unwrap_or_default();
            state.input_value = text;
            let _ = host.set_control(NodeId::new(handle), state);
        }
    };
    object.prop("value", Accessor::new(value_getter, value_setter))?;

    let shared_checked = Rc::clone(shared);
    let checked_getter = move || -> bool {
        let guard = lock_shared(&shared_checked);
        guard
            .host
            .as_ref()
            .and_then(|host| host.control(NodeId::new(handle)))
            .map(|state| state.checked)
            .unwrap_or(false)
    };
    let shared_checked_set = Rc::clone(shared);
    let checked_setter = move |value: bool| {
        let mut guard = lock_shared(&shared_checked_set);
        if let Some(host) = guard.host.as_mut() {
            let mut state = host.control(NodeId::new(handle)).unwrap_or_default();
            state.checked = value;
            let _ = host.set_control(NodeId::new(handle), state);
        }
    };
    object.prop("checked", Accessor::new(checked_getter, checked_setter))?;

    let shared_focus = Rc::clone(shared);
    object.set(
        "focus",
        Function::new(ctx.clone(), move || {
            let mut guard = lock_shared(&shared_focus);
            if let Some(host) = guard.host.as_mut() {
                let _ = host.set_focused_node(Some(NodeId::new(handle)));
            }
        })?,
    )?;

    let shared_tag = Rc::clone(shared);
    object.prop(
        "tagName",
        Accessor::from(move || -> String {
            let guard = lock_shared(&shared_tag);
            match guard.shadow.as_ref() {
                Some(shadow) => match shadow.node(handle) {
                    Some(node) => node.tag.to_ascii_uppercase(),
                    None => String::new(),
                },
                None => String::new(),
            }
        }),
    )?;
    let shared_get_attr = Rc::clone(shared);
    object.set(
        "getAttribute",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, name: String| -> Result<Value<'js>, rquickjs::Error> {
                let attribute = {
                    let guard = lock_shared(&shared_get_attr);
                    match guard.shadow.as_ref() {
                        Some(shadow) => shadow.attribute(handle, &name),
                        None => None,
                    }
                };
                match attribute {
                    Some(value) => Ok(value.into_js(&ctx)?),
                    None => Ok(Value::new_null(ctx.clone())),
                }
            },
        )?,
    )?;
    let shared_set_attr = Rc::clone(shared);
    object.set(
        "setAttribute",
        Function::new(ctx.clone(), move |name: String, value: String| -> bool {
            let mut guard = lock_shared(&shared_set_attr);
            match guard.shadow.as_mut() {
                Some(shadow) => shadow.set_attribute(handle, &name, &value),
                None => false,
            }
        })?,
    )?;
    let shared_remove_attr = Rc::clone(shared);
    object.set(
        "removeAttribute",
        Function::new(ctx.clone(), move |name: String| -> bool {
            let mut guard = lock_shared(&shared_remove_attr);
            match guard.shadow.as_mut() {
                Some(shadow) => shadow.remove_attribute(handle, &name),
                None => false,
            }
        })?,
    )?;
    let shared_append = Rc::clone(shared);
    object.set(
        "appendChild",
        Function::new(
            ctx.clone(),
            move |child: Object<'js>| -> Result<Object<'js>, rquickjs::Error> {
                let child_handle = element_handle(&child)?;
                let appended = {
                    let mut guard = lock_shared(&shared_append);
                    match guard.shadow.as_mut() {
                        Some(shadow) => shadow.append_child(handle, child_handle),
                        None => false,
                    }
                };
                if appended {
                    Ok(child)
                } else {
                    Err(rquickjs::Error::Unknown)
                }
            },
        )?,
    )?;
    let shared_remove = Rc::clone(shared);
    object.set(
        "removeChild",
        Function::new(
            ctx.clone(),
            move |child: Object<'js>| -> Result<Object<'js>, rquickjs::Error> {
                let child_handle = element_handle(&child)?;
                let removed = {
                    let mut guard = lock_shared(&shared_remove);
                    match guard.shadow.as_mut() {
                        Some(shadow) => shadow.remove_child(handle, child_handle),
                        None => false,
                    }
                };
                if removed {
                    Ok(child)
                } else {
                    Err(rquickjs::Error::Unknown)
                }
            },
        )?,
    )?;
    let shared_add = Rc::clone(shared);
    object.set(
        "addEventListener",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, event_type: String, callback: Function<'js>| {
                if event_type.is_empty() || event_type.len() > 128 {
                    return;
                }
                let saved = Persistent::save(&ctx, callback);
                let mut guard = lock_shared(&shared_add);
                let key = (handle, event_type);
                let count = guard.listeners.get(&key).map(Vec::len).unwrap_or(0);
                if count < MAX_LISTENERS_PER_TARGET {
                    guard.listeners.entry(key).or_default().push(saved);
                }
            },
        )?,
    )?;
    let shared_click = Rc::clone(shared);
    object.set(
        "click",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>| -> Result<(), rquickjs::Error> {
                match dispatch_listeners(&ctx, &shared_click, handle, "click") {
                    Ok(_count) => Ok(()),
                    Err(error) => Err(error),
                }
            },
        )?,
    )?;
    Ok(object)
}

/// Invokes listeners registered for `(handle, event_type)` with a
/// `{ type, target }` event object. The lock is released before any
/// callback runs.
pub(crate) fn dispatch_listeners<'js>(
    ctx: &Ctx<'js>,
    shared: &Rc<Mutex<Shared>>,
    handle: Handle,
    event_type: &str,
) -> Result<usize, rquickjs::Error> {
    let callbacks: Vec<SavedFunction> = {
        let guard = lock_shared(shared);
        match guard.listeners.get(&(handle, event_type.to_owned())) {
            Some(found) => found.clone(),
            None => Vec::new(),
        }
    };
    let count = callbacks.len();
    for callback in callbacks {
        let function = callback.restore(ctx)?;
        let event = Object::new(ctx.clone())?;
        event.set("type", event_type.to_owned())?;
        event.set("target", make_element(ctx, shared, handle)?)?;
        function.call::<_, ()>((event,))?;
    }
    Ok(count)
}

fn make_document<'js>(
    ctx: &Ctx<'js>,
    shared: &Rc<Mutex<Shared>>,
) -> Result<Object<'js>, rquickjs::Error> {
    let document = Object::new(ctx.clone())?;
    let shared_query = Rc::clone(shared);
    document.set(
        "querySelector",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, selector: String| -> Result<Value<'js>, rquickjs::Error> {
                let handle = {
                    let guard = lock_shared(&shared_query);
                    match guard.shadow.as_ref() {
                        Some(shadow) => shadow.query_selector(&selector),
                        None => None,
                    }
                };
                match handle {
                    Some(found) => Ok(make_element(&ctx, &shared_query, found)?.into_value()),
                    None => Ok(Value::new_null(ctx.clone())),
                }
            },
        )?,
    )?;
    let shared_query_all = Rc::clone(shared);
    document.set(
        "querySelectorAll",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, selector: String| -> Result<Object<'js>, rquickjs::Error> {
                let handles = {
                    let guard = lock_shared(&shared_query_all);
                    match guard.shadow.as_ref() {
                        Some(shadow) => shadow.query_selector_all(&selector),
                        None => Vec::new(),
                    }
                };
                let array = Array::new(ctx.clone())?;
                for (index, handle) in handles.into_iter().enumerate() {
                    array.set(index, make_element(&ctx, &shared_query_all, handle)?)?;
                }
                Ok(array.into_object())
            },
        )?,
    )?;
    let shared_by_id = Rc::clone(shared);
    document.set(
        "getElementById",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, id: String| -> Result<Value<'js>, rquickjs::Error> {
                let handle = {
                    let guard = lock_shared(&shared_by_id);
                    match guard.shadow.as_ref() {
                        Some(shadow) => shadow.element_by_id(&id),
                        None => None,
                    }
                };
                match handle {
                    Some(found) => Ok(make_element(&ctx, &shared_by_id, found)?.into_value()),
                    None => Ok(Value::new_null(ctx.clone())),
                }
            },
        )?,
    )?;
    let shared_create = Rc::clone(shared);
    document.set(
        "createElement",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, tag: String| -> Result<Object<'js>, rquickjs::Error> {
                let handle = {
                    let mut guard = lock_shared(&shared_create);
                    match guard.shadow.as_mut() {
                        Some(shadow) => shadow.create_element(&tag),
                        None => return Err(rquickjs::Error::Unknown),
                    }
                };
                if handle == 0 {
                    return Err(rquickjs::Error::Unknown);
                }
                make_element(&ctx, &shared_create, handle)
            },
        )?,
    )?;
    let shared_root = Rc::clone(shared);
    document.prop(
        "documentElement",
        Accessor::from(
            move |ctx: Ctx<'js>| -> Result<Value<'js>, rquickjs::Error> {
                let handle = {
                    let guard = lock_shared(&shared_root);
                    guard.shadow.as_ref().map(|shadow| shadow.root())
                };
                match handle {
                    Some(found) => Ok(make_element(&ctx, &shared_root, found)?.into_value()),
                    None => Ok(Value::new_null(ctx.clone())),
                }
            },
        ),
    )?;
    let shared_body = Rc::clone(shared);
    document.prop(
        "body",
        Accessor::from(
            move |ctx: Ctx<'js>| -> Result<Value<'js>, rquickjs::Error> {
                let handle = {
                    let guard = lock_shared(&shared_body);
                    match guard.shadow.as_ref() {
                        Some(shadow) => match shadow.query_selector("body") {
                            Some(found) => Some(found),
                            None => Some(shadow.root()),
                        },
                        None => None,
                    }
                };
                match handle {
                    Some(found) => Ok(make_element(&ctx, &shared_body, found)?.into_value()),
                    None => Ok(Value::new_null(ctx.clone())),
                }
            },
        ),
    )?;
    let shared_add = Rc::clone(shared);
    document.set(
        "addEventListener",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, event_type: String, callback: Function<'js>| {
                if event_type.is_empty() || event_type.len() > 128 {
                    return;
                }
                let saved = Persistent::save(&ctx, callback);
                let mut guard = lock_shared(&shared_add);
                let root = match guard.shadow.as_ref() {
                    Some(shadow) => shadow.root(),
                    None => 0,
                };
                let key = (root, event_type);
                let count = guard.listeners.get(&key).map(Vec::len).unwrap_or(0);
                if count < MAX_LISTENERS_PER_TARGET {
                    guard.listeners.entry(key).or_default().push(saved);
                }
            },
        )?,
    )?;
    let shared_active = Rc::clone(shared);
    document.prop(
        "activeElement",
        Accessor::from(
            move |ctx: Ctx<'js>| -> Result<Value<'js>, rquickjs::Error> {
                let handle = {
                    let guard = lock_shared(&shared_active);
                    guard
                        .host
                        .as_ref()
                        .and_then(|host| host.focused_node())
                        .map(NodeId::get)
                };
                match handle {
                    Some(handle) => Ok(make_element(&ctx, &shared_active, handle)?.into_value()),
                    None => Ok(Value::new_null(ctx.clone())),
                }
            },
        ),
    )?;
    Ok(document)
}

fn make_console<'js>(
    ctx: &Ctx<'js>,
    shared: &Rc<Mutex<Shared>>,
    limits: JsLimits,
) -> Result<Object<'js>, rquickjs::Error> {
    let console = Object::new(ctx.clone())?;
    let levels: [(&str, ConsoleLevel); 3] = [
        ("log", ConsoleLevel::Log),
        ("warn", ConsoleLevel::Warn),
        ("error", ConsoleLevel::Error),
    ];
    for (name, level) in levels {
        let shared_console = Rc::clone(shared);
        let function = Function::new(ctx.clone(), move |args: Rest<Value<'js>>| {
            let parts: Vec<String> = args.0.iter().map(format_value).collect();
            let message = parts.join(" ");
            let mut guard = lock_shared(&shared_console);
            if guard.console_bytes_this_turn.saturating_add(message.len())
                > limits.max_console_bytes
            {
                return;
            }
            guard.console_bytes_this_turn =
                guard.console_bytes_this_turn.saturating_add(message.len());
            if let Some(host) = guard.host.as_mut() {
                if let Ok(()) = host.console(level, &message) {}
            }
        })?;
        console.set(name, function)?;
    }
    Ok(console)
}

fn make_storage<'js>(
    ctx: &Ctx<'js>,
    shared: &Rc<Mutex<Shared>>,
    kind: StorageKind,
) -> Result<Object<'js>, rquickjs::Error> {
    let object = Object::new(ctx.clone())?;

    let shared_get = Rc::clone(shared);
    object.set(
        "getItem",
        Function::new(ctx.clone(), move |key: String| -> Option<String> {
            let mut guard = lock_shared(&shared_get);
            let origin = guard.current_origin.as_ref().and_then(Origin::from_url)?;
            match guard.host.as_mut() {
                Some(host) => host.storage_get(kind, &origin, &key).ok().flatten(),
                None => None,
            }
        })?,
    )?;

    let shared_set = Rc::clone(shared);
    object.set(
        "setItem",
        Function::new(ctx.clone(), move |key: String, value: String| {
            let mut guard = lock_shared(&shared_set);
            let origin = match guard.current_origin.as_ref().and_then(Origin::from_url) {
                Some(origin) => origin,
                None => return,
            };
            if let Some(host) = guard.host.as_mut() {
                let _ = host.storage_set(kind, &origin, &key, &value);
            }
        })?,
    )?;

    let shared_remove = Rc::clone(shared);
    object.set(
        "removeItem",
        Function::new(ctx.clone(), move |key: String| {
            let mut guard = lock_shared(&shared_remove);
            let origin = match guard.current_origin.as_ref().and_then(Origin::from_url) {
                Some(origin) => origin,
                None => return,
            };
            if let Some(host) = guard.host.as_mut() {
                let _ = host.storage_remove(kind, &origin, &key);
            }
        })?,
    )?;

    let shared_clear = Rc::clone(shared);
    object.set(
        "clear",
        Function::new(ctx.clone(), move || {
            let mut guard = lock_shared(&shared_clear);
            let origin = match guard.current_origin.as_ref().and_then(Origin::from_url) {
                Some(origin) => origin,
                None => return,
            };
            if let Some(host) = guard.host.as_mut() {
                let _ = host.storage_clear(kind, &origin);
            }
        })?,
    )?;

    let shared_keys = Rc::clone(shared);
    object.set(
        "key",
        Function::new(ctx.clone(), move |index: f64| -> Option<String> {
            if !index.is_finite() || index < 0.0 {
                return None;
            }
            let mut guard = lock_shared(&shared_keys);
            let origin = guard.current_origin.as_ref().and_then(Origin::from_url)?;
            let keys = match guard.host.as_mut() {
                Some(host) => host.storage_keys(kind, &origin).ok().unwrap_or_default(),
                None => Vec::new(),
            };
            keys.get(index as usize).cloned()
        })?,
    )?;

    let shared_length = Rc::clone(shared);
    object.prop(
        "length",
        Accessor::from(move || -> usize {
            let mut guard = lock_shared(&shared_length);
            let origin = match guard.current_origin.as_ref().and_then(Origin::from_url) {
                Some(origin) => origin,
                None => return 0,
            };
            match guard.host.as_mut() {
                Some(host) => host
                    .storage_keys(kind, &origin)
                    .map(|keys| keys.len())
                    .unwrap_or(0),
                None => 0,
            }
        }),
    )?;

    Ok(object)
}

fn schedule_timer<'js>(
    ctx: &Ctx<'js>,
    shared: &Rc<Mutex<Shared>>,
    limits: JsLimits,
    callback: Function<'js>,
    delay: Opt<f64>,
    repeat: bool,
) -> u64 {
    let delay_ms = match delay.0 {
        Some(value) if value > 0.0 => value.min(86_400_000.0) as u64,
        _ => 0,
    };
    let mut guard = lock_shared(shared);
    if guard.timers.len() >= limits.max_timers {
        return 0;
    }
    let id = guard.next_timer_id;
    guard.next_timer_id = guard.next_timer_id.saturating_add(1);
    let now = match guard.now_override_ms {
        Some(found) => found,
        None => match guard.host.as_ref() {
            Some(host) => host.now_ms(),
            None => 0,
        },
    };
    guard.timers.push(TimerEntry {
        id,
        at_ms: now.saturating_add(delay_ms),
        callback: Persistent::save(ctx, callback),
        interval_ms: repeat.then_some(delay_ms.max(1)),
    });
    id
}

fn install_inner<'js>(
    ctx: &Ctx<'js>,
    shared: Rc<Mutex<Shared>>,
    limits: JsLimits,
) -> Result<(), rquickjs::Error> {
    let globals = ctx.globals();
    globals.set("console", make_console(ctx, &shared, limits)?)?;
    globals.set("document", make_document(ctx, &shared)?)?;
    // `window`/`self` alias the global object itself (as in browsers);
    // most page scripts reference them immediately.
    globals.set("window", globals.clone())?;
    globals.set("self", globals.clone())?;
    let navigator = Object::new(ctx.clone())?;
    navigator.set(
        "userAgent",
        "Mozilla/5.0 (X11; Linux x86_64) Daisy/1.1.0 AppleWebKit/605.1.15",
    )?;
    navigator.set("platform", "Linux x86_64")?;
    navigator.set("language", "en-US")?;
    globals.set("navigator", navigator)?;
    let performance = Object::new(ctx.clone())?;
    performance.set("timeOrigin", 0.0)?;
    let timing = Object::new(ctx.clone())?;
    timing.set("navigationStart", 0.0)?;
    timing.set("responseStart", 0.0)?;
    performance.set("timing", timing)?;
    let shared_perf = Rc::clone(&shared);
    performance.set(
        "now",
        Function::new(ctx.clone(), move || -> f64 {
            let mut guard = lock_shared(&shared_perf);
            guard.host.as_ref().map_or(0.0, |host| {
                #[allow(clippy::cast_precision_loss)]
                let value = host.now_ms() as f64;
                value
            })
        })?,
    )?;
    globals.set("performance", performance)?;
    // Inert `Image` constructor: script-created image loads have no
    // host bridge yet, but construction must not throw. Defined as a
    // class so `new Image(w, h)` works like in browsers.
    let _: () = ctx.eval(
        "globalThis.Image = class Image { constructor(width = 0, height = 0) { this.width = width; this.height = height; this.src = \"\"; } };",
    )?;
    globals.set(
        "localStorage",
        make_storage(ctx, &shared, StorageKind::Local)?,
    )?;
    globals.set(
        "sessionStorage",
        make_storage(ctx, &shared, StorageKind::Session)?,
    )?;
    let shared_timeout = Rc::clone(&shared);
    globals.set(
        "setTimeout",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, callback: Function<'js>, delay: Opt<f64>| -> u64 {
                schedule_timer(&ctx, &shared_timeout, limits, callback, delay, false)
            },
        )?,
    )?;
    let shared_interval = Rc::clone(&shared);
    globals.set(
        "setInterval",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, callback: Function<'js>, delay: Opt<f64>| -> u64 {
                schedule_timer(&ctx, &shared_interval, limits, callback, delay, true)
            },
        )?,
    )?;
    let shared_clear = Rc::clone(&shared);
    let clear = Function::new(ctx.clone(), move |id: Opt<f64>| {
        if let Some(value) = id.0 {
            if value >= 0.0 {
                let wanted = value as u64;
                let mut guard = lock_shared(&shared_clear);
                match guard.timers.iter().position(|timer| timer.id == wanted) {
                    Some(index) => {
                        guard.timers.remove(index);
                    }
                    None if guard.cleared_timers.len() < limits.max_timers => {
                        guard.cleared_timers.insert(wanted);
                    }
                    None => {}
                }
            }
        }
    })?;
    globals.set("clearTimeout", clear.clone())?;
    globals.set("clearInterval", clear)?;
    let shared_fetch = Rc::clone(&shared);
    globals.set(
        "fetch",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, url: String| -> Result<Value<'js>, rquickjs::Error> {
                match fetch_impl(&ctx, &shared_fetch, limits, &url) {
                    Ok(promise) => Ok(promise.into_value()),
                    Err(error) => Err(error),
                }
            },
        )?,
    )?;
    Ok(())
}

/// Registers `console`, `document`, timers, and `fetch` on a fresh context.
pub(crate) fn install(
    context: &rquickjs::Context,
    shared: Rc<Mutex<Shared>>,
    limits: JsLimits,
) -> Result<(), JsError> {
    context.with(|ctx| match install_inner(&ctx, shared, limits) {
        Ok(()) => Ok(()),
        Err(error) => Err(map_js_error(&ctx, error)),
    })
}
