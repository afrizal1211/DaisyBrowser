//! Host-side JS bindings installed into the QuickJS context.
//!
//! All Rust closures lock [`Shared`] only briefly and never invoke JS
//! callbacks or user code while holding the lock. The one exception is
//! `JsHost::console` / `JsHost::request_fetch`, which only record or queue
//! work on the host and never call back into the engine.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};

use browser_core::{DomTree as _, NodeId, Origin, Url};
use browser_dom::HtmlParser as _;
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

/// Pure-JS compatibility globals with no host bridge behind them. Every
/// entry here is a bounded, inert stub: construction and property access
/// must never throw, but callbacks are never dispatched (observers,
/// animation-frame listeners are the exception: they ride the real timer
/// machinery via `setTimeout`), no network/DOM/geometry work happens, and
/// stored data (`FormData`, `URLSearchParams`, `Blob` parts) lives only in
/// the JS object. `TextEncoder`/`TextDecoder` are real for UTF-8 text.
const COMPAT_JS: &str = r##"
(function () {
  function pctDecode(text) {
    var value = String(text);
    try { return decodeURIComponent(value.replace(/\+/g, " ")); } catch (e) { return value; }
  }
  function pctEncode(text) {
    var value = String(text);
    try { return encodeURIComponent(value).replace(/%20/g, "+"); } catch (e) { return value; }
  }
  function utf8ByteLength(text) {
    var s = String(text);
    var count = 0;
    for (var i = 0; i < s.length; i++) {
      var cp = s.codePointAt(i);
      if (cp > 0xffff) i++;
      if (cp < 0x80) count += 1;
      else if (cp < 0x800) count += 2;
      else if (cp < 0x10000) count += 3;
      else count += 4;
    }
    return count;
  }
  function trim(text) { return String(text).replace(/^\s+|\s+$/g, ""); }

  globalThis.Event = class Event {
    constructor(type, options) {
      var opts = options || {};
      this.type = type === undefined ? "" : String(type);
      this.bubbles = !!opts.bubbles;
      this.cancelable = !!opts.cancelable;
      this.composed = !!opts.composed;
      this.defaultPrevented = false;
      this.target = null;
      this.currentTarget = null;
      this.eventPhase = 0;
    }
    preventDefault() { this.defaultPrevented = true; }
    stopPropagation() {}
    stopImmediatePropagation() {}
    composedPath() { return []; }
  };

  globalThis.CustomEvent = class CustomEvent extends Event {
    constructor(type, options) {
      super(type, options);
      this.detail = options && options.detail !== undefined ? options.detail : null;
    }
  };

  globalThis.UIEvent = class UIEvent extends Event {
    constructor(type, options) {
      super(type, options);
      var opts = options || {};
      this.view = opts.view !== undefined ? opts.view : null;
      this.detail = opts.detail !== undefined ? opts.detail : 0;
    }
  };

  globalThis.MouseEvent = class MouseEvent extends UIEvent {
    constructor(type, options) {
      super(type, options);
      var opts = options || {};
      this.screenX = opts.screenX || 0;
      this.screenY = opts.screenY || 0;
      this.clientX = opts.clientX || 0;
      this.clientY = opts.clientY || 0;
      this.button = opts.button || 0;
      this.buttons = opts.buttons || 0;
      this.altKey = !!opts.altKey;
      this.shiftKey = !!opts.shiftKey;
      this.ctrlKey = !!opts.ctrlKey;
      this.metaKey = !!opts.metaKey;
      this.relatedTarget = opts.relatedTarget !== undefined ? opts.relatedTarget : null;
    }
    getModifierState() { return false; }
  };

  globalThis.KeyboardEvent = class KeyboardEvent extends UIEvent {
    constructor(type, options) {
      super(type, options);
      var opts = options || {};
      this.key = opts.key !== undefined ? String(opts.key) : "";
      this.code = opts.code !== undefined ? String(opts.code) : "";
      this.location = opts.location || 0;
      this.altKey = !!opts.altKey;
      this.shiftKey = !!opts.shiftKey;
      this.ctrlKey = !!opts.ctrlKey;
      this.metaKey = !!opts.metaKey;
      this.repeat = !!opts.repeat;
      this.isComposing = !!opts.isComposing;
    }
    getModifierState() { return false; }
  };

  globalThis.FocusEvent = class FocusEvent extends UIEvent {
    constructor(type, options) {
      super(type, options);
      var opts = options || {};
      this.relatedTarget = opts.relatedTarget !== undefined ? opts.relatedTarget : null;
    }
  };

  // Inert observers: the callback is stored but never invoked, because
  // there is no host mutation/layout bridge to observe.
  globalThis.MutationObserver = class MutationObserver {
    constructor(callback) { this._callback = typeof callback === "function" ? callback : null; }
    observe() {}
    disconnect() {}
    takeRecords() { return []; }
  };

  globalThis.IntersectionObserver = class IntersectionObserver {
    constructor(callback, options) {
      var opts = options || {};
      this._callback = typeof callback === "function" ? callback : null;
      this.root = opts.root !== undefined ? opts.root : null;
      this.rootMargin = opts.rootMargin !== undefined ? String(opts.rootMargin) : "0px";
      var threshold = opts.threshold !== undefined ? opts.threshold : [0];
      this.thresholds = Array.isArray(threshold) ? threshold.slice() : [threshold];
      this.threshold = this.thresholds.length > 0 ? this.thresholds[0] : 0;
    }
    observe() {}
    unobserve() {}
    disconnect() {}
    takeRecords() { return []; }
  };

  globalThis.ResizeObserver = class ResizeObserver {
    constructor(callback) { this._callback = typeof callback === "function" ? callback : null; }
    observe() {}
    unobserve() {}
    disconnect() {}
  };

  globalThis.AbortController = class AbortController {
    constructor() {
      this.signal = {
        aborted: false,
        reason: undefined,
        onabort: null,
        _listeners: [],
        addEventListener: function (type, listener) {
          if (typeof listener !== "function") return;
          if (!this._listeners) this._listeners = [];
          this._listeners.push({ type: String(type), listener: listener });
        },
        removeEventListener: function (type, listener) {
          if (!this._listeners) return;
          var wanted = String(type);
          this._listeners = this._listeners.filter(function (entry) {
            return entry.type !== wanted || entry.listener !== listener;
          });
        },
        throwIfAborted: function () { if (this.aborted) throw this.reason; }
      };
    }
    abort(reason) {
      var signal = this.signal;
      if (!signal || signal.aborted) return;
      signal.aborted = true;
      signal.reason = reason;
      var event = { type: "abort", target: signal, currentTarget: signal };
      var listeners = (signal._listeners || []).slice();
      for (var i = 0; i < listeners.length; i++) {
        if (listeners[i].type === "abort") {
          try { listeners[i].listener.call(signal, event); } catch (e) {}
        }
      }
      if (typeof signal.onabort === "function") {
        try { signal.onabort.call(signal, event); } catch (e) {}
      }
    }
  };

  globalThis.TextEncoder = class TextEncoder {
    constructor() { this.encoding = "utf-8"; }
    encode(input) {
      var s = input === undefined || input === null ? "" : String(input);
      var bytes = [];
      for (var i = 0; i < s.length; i++) {
        var cp = s.codePointAt(i);
        if (cp > 0xffff) i++;
        if (cp >= 0xd800 && cp <= 0xdfff) cp = 0xfffd;
        if (cp < 0x80) bytes.push(cp);
        else if (cp < 0x800) bytes.push(0xc0 | (cp >> 6), 0x80 | (cp & 63));
        else if (cp < 0x10000) bytes.push(0xe0 | (cp >> 12), 0x80 | ((cp >> 6) & 63), 0x80 | (cp & 63));
        else bytes.push(0xf0 | (cp >> 18), 0x80 | ((cp >> 12) & 63), 0x80 | ((cp >> 6) & 63), 0x80 | (cp & 63));
      }
      if (typeof Uint8Array !== "undefined") return new Uint8Array(bytes);
      return bytes;
    }
  };

  globalThis.TextDecoder = class TextDecoder {
    constructor(label) {
      this.encoding = "utf-8";
      this.fatal = false;
      this.ignoreBOM = false;
    }
    decode(input) {
      if (input === undefined || input === null) return "";
      if (typeof input === "string") return input;
      var bytes = input;
      if (typeof ArrayBuffer !== "undefined" && ArrayBuffer.isView && ArrayBuffer.isView(input)) {
        bytes = new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
      } else if (typeof ArrayBuffer !== "undefined" && input instanceof ArrayBuffer) {
        bytes = new Uint8Array(input);
      }
      var length = bytes && typeof bytes.length === "number" ? bytes.length : 0;
      var out = "";
      var i = 0;
      while (i < length) {
        var first = bytes[i] & 255;
        var cp = 0;
        var extra = 0;
        if (first < 0x80) { cp = first; extra = 0; }
        else if (first >= 0xc2 && first < 0xe0) { cp = first & 31; extra = 1; }
        else if (first >= 0xe0 && first < 0xf0) { cp = first & 15; extra = 2; }
        else if (first >= 0xf0 && first < 0xf5) { cp = first & 7; extra = 3; }
        else { out += "\ufffd"; i += 1; continue; }
        var valid = true;
        for (var j = 1; j <= extra; j++) {
          if (i + j >= length || (bytes[i + j] & 192) !== 128) { valid = false; break; }
          cp = (cp << 6) | (bytes[i + j] & 63);
        }
        if (!valid) { out += "\ufffd"; i += 1; continue; }
        if (cp > 0x10ffff || (cp >= 0xd800 && cp <= 0xdfff)) cp = 0xfffd;
        out += String.fromCodePoint(cp);
        i += extra + 1;
      }
      return out;
    }
  };

  globalThis.Blob = class Blob {
    constructor(parts, options) {
      var opts = options || {};
      var list = [];
      if (parts !== undefined && parts !== null) {
        if (Array.isArray(parts)) list = parts.slice();
        else if (typeof ArrayBuffer !== "undefined" && ArrayBuffer.isView(parts)) {
          list = [new Uint8Array(parts.buffer, parts.byteOffset, parts.byteLength)];
        } else list = [parts];
      }
      this._parts = list;
      var size = 0;
      for (var i = 0; i < list.length; i++) {
        var part = list[i];
        if (typeof part === "string") size += utf8ByteLength(part);
        else if (part instanceof Blob) size += part.size;
        else if (typeof ArrayBuffer !== "undefined" && ArrayBuffer.isView(part)) size += part.byteLength;
        else if (typeof ArrayBuffer !== "undefined" && part instanceof ArrayBuffer) size += part.byteLength;
        else if (Array.isArray(part)) size += part.length;
        else size += utf8ByteLength(String(part));
      }
      this.size = size;
      this.type = opts.type !== undefined ? String(opts.type) : "";
    }
    slice(start, end, contentType) {
      return new Blob([], { type: contentType ? String(contentType) : this.type });
    }
    text() {
      var out = "";
      for (var i = 0; i < this._parts.length; i++) {
        var part = this._parts[i];
        if (typeof part === "string") out += part;
        else if (part instanceof Blob) { /* nested blobs stay inert */ }
        else if (typeof TextDecoder !== "undefined") {
          try { out += new TextDecoder().decode(part); } catch (e) {}
        }
      }
      return Promise.resolve(out);
    }
    arrayBuffer() {
      return this.text().then(function (text) {
        if (typeof TextEncoder !== "undefined" && typeof ArrayBuffer !== "undefined") {
          var bytes = new TextEncoder().encode(text);
          if (bytes && bytes.buffer) return bytes.buffer;
        }
        return new ArrayBuffer(0);
      });
    }
  };

  globalThis.FormData = class FormData {
    constructor(form) { this._entries = []; }
    append(name, value) { this._entries.push([String(name), value]); }
    set(name, value) {
      var key = String(name);
      var replaced = false;
      var next = [];
      for (var i = 0; i < this._entries.length; i++) {
        var entry = this._entries[i];
        if (entry[0] === key) {
          if (!replaced) { next.push([key, value]); replaced = true; }
        } else next.push(entry);
      }
      if (!replaced) next.push([key, value]);
      this._entries = next;
    }
    get(name) {
      var key = String(name);
      for (var i = 0; i < this._entries.length; i++) {
        if (this._entries[i][0] === key) return this._entries[i][1];
      }
      return null;
    }
    getAll(name) {
      var key = String(name);
      var out = [];
      for (var i = 0; i < this._entries.length; i++) {
        if (this._entries[i][0] === key) out.push(this._entries[i][1]);
      }
      return out;
    }
    has(name) {
      var key = String(name);
      for (var i = 0; i < this._entries.length; i++) {
        if (this._entries[i][0] === key) return true;
      }
      return false;
    }
    delete(name) {
      var key = String(name);
      this._entries = this._entries.filter(function (entry) { return entry[0] !== key; });
    }
    entries() {
      return this._entries.map(function (entry) { return [entry[0], entry[1]]; })[Symbol.iterator]();
    }
    keys() {
      return this._entries.map(function (entry) { return entry[0]; })[Symbol.iterator]();
    }
    values() {
      return this._entries.map(function (entry) { return entry[1]; })[Symbol.iterator]();
    }
    forEach(callback, thisArg) {
      if (typeof callback !== "function") return;
      var self = thisArg !== undefined ? thisArg : this;
      for (var i = 0; i < this._entries.length; i++) {
        callback.call(self, this._entries[i][1], this._entries[i][0], this);
      }
    }
    [Symbol.iterator]() { return this.entries(); }
  };

  globalThis.URLSearchParams = class URLSearchParams {
    constructor(init) {
      this._pairs = [];
      if (init === undefined || init === null) return;
      if (typeof init === "string") {
        var source = init;
        if (source.charAt(0) === "?") source = source.slice(1);
        if (source === "") return;
        var parts = source.split("&");
        for (var i = 0; i < parts.length; i++) {
          if (parts[i] === "") continue;
          var eq = parts[i].indexOf("=");
          if (eq < 0) this._pairs.push([pctDecode(parts[i]), ""]);
          else this._pairs.push([pctDecode(parts[i].slice(0, eq)), pctDecode(parts[i].slice(eq + 1))]);
        }
      } else if (Array.isArray(init)) {
        for (var j = 0; j < init.length; j++) {
          var pair = init[j];
          if (pair && pair.length >= 2) this._pairs.push([String(pair[0]), String(pair[1])]);
          else if (pair) this._pairs.push([String(pair[0]), ""]);
        }
      } else if (typeof init === "object") {
        if (typeof init.entries === "function") {
          var iterator = init.entries();
          var step = iterator.next();
          while (!step.done) {
            this._pairs.push([String(step.value[0]), String(step.value[1])]);
            step = iterator.next();
          }
        } else {
          for (var key in init) {
            if (Object.prototype.hasOwnProperty.call(init, key)) {
              var value = init[key];
              if (Array.isArray(value)) {
                for (var k = 0; k < value.length; k++) this._pairs.push([String(key), String(value[k])]);
              } else this._pairs.push([String(key), String(value)]);
            }
          }
        }
      }
    }
    get size() { return this._pairs.length; }
    append(name, value) { this._pairs.push([String(name), String(value)]); }
    set(name, value) {
      var key = String(name);
      var replaced = false;
      var next = [];
      for (var i = 0; i < this._pairs.length; i++) {
        var pair = this._pairs[i];
        if (pair[0] === key) {
          if (!replaced) { next.push([key, String(value)]); replaced = true; }
        } else next.push(pair);
      }
      if (!replaced) next.push([key, String(value)]);
      this._pairs = next;
    }
    get(name) {
      var key = String(name);
      for (var i = 0; i < this._pairs.length; i++) {
        if (this._pairs[i][0] === key) return this._pairs[i][1];
      }
      return null;
    }
    getAll(name) {
      var key = String(name);
      var out = [];
      for (var i = 0; i < this._pairs.length; i++) {
        if (this._pairs[i][0] === key) out.push(this._pairs[i][1]);
      }
      return out;
    }
    has(name) {
      var key = String(name);
      for (var i = 0; i < this._pairs.length; i++) {
        if (this._pairs[i][0] === key) return true;
      }
      return false;
    }
    delete(name) {
      var key = String(name);
      this._pairs = this._pairs.filter(function (pair) { return pair[0] !== key; });
    }
    sort() {}
    entries() {
      return this._pairs.map(function (pair) { return [pair[0], pair[1]]; })[Symbol.iterator]();
    }
    keys() {
      return this._pairs.map(function (pair) { return pair[0]; })[Symbol.iterator]();
    }
    values() {
      return this._pairs.map(function (pair) { return pair[1]; })[Symbol.iterator]();
    }
    forEach(callback, thisArg) {
      if (typeof callback !== "function") return;
      var self = thisArg !== undefined ? thisArg : this;
      for (var i = 0; i < this._pairs.length; i++) {
        callback.call(self, this._pairs[i][1], this._pairs[i][0], this);
      }
    }
    toString() {
      var parts = [];
      for (var i = 0; i < this._pairs.length; i++) {
        parts.push(pctEncode(this._pairs[i][0]) + "=" + pctEncode(this._pairs[i][1]));
      }
      return parts.join("&");
    }
    [Symbol.iterator]() { return this.entries(); }
  };

  // Inert XHR: no network bridge exists yet, so `send()` never fires
  // `onreadystatechange`/load events. Shells that wait on it stay empty
  // rather than crashing on a missing constructor.
  globalThis.XMLHttpRequest = class XMLHttpRequest {
    constructor() {
      this.readyState = 0;
      this.status = 0;
      this.statusText = "";
      this.responseText = "";
      this.response = "";
      this.timeout = 0;
      this.onreadystatechange = null;
      this.onload = null;
      this.onerror = null;
      this.onabort = null;
      this.ontimeout = null;
      this._method = "";
      this._url = "";
      this._headers = {};
    }
    open(method, url) {
      this._method = String(method);
      this._url = String(url);
      this.readyState = 1;
    }
    setRequestHeader(name, value) { this._headers[String(name)] = String(value); }
    send(body) {}
    abort() {}
    addEventListener() {}
    removeEventListener() {}
    getResponseHeader(name) { return null; }
    getAllResponseHeaders() { return ""; }
    overrideMimeType(mimeType) {}
  };
  var xhrProto = globalThis.XMLHttpRequest.prototype;
  globalThis.XMLHttpRequest.UNSENT = 0;
  globalThis.XMLHttpRequest.OPENED = 1;
  globalThis.XMLHttpRequest.HEADERS_RECEIVED = 2;
  globalThis.XMLHttpRequest.LOADING = 3;
  globalThis.XMLHttpRequest.DONE = 4;
  xhrProto.UNSENT = 0;
  xhrProto.OPENED = 1;
  xhrProto.HEADERS_RECEIVED = 2;
  xhrProto.LOADING = 3;
  xhrProto.DONE = 4;

  globalThis.matchMedia = function (query) {
    var media = query === undefined || query === null ? "" : String(query);
    var matches = true;
    var mmDark = globalThis.__daisyMediaDark === true;
    var mmW = globalThis.__daisyMediaW > 0 ? globalThis.__daisyMediaW : 1280;
    var mmH = globalThis.__daisyMediaH > 0 ? globalThis.__daisyMediaH : 800;
    var parts = media.toLowerCase().split(/\s+and\s+/);
    for (var i = 0; i < parts.length; i++) {
      var part = trim(parts[i]);
      if (part === "" || part === "all" || part === "screen") continue;
      if (part.charAt(0) === "(" && part.charAt(part.length - 1) === ")") {
        part = trim(part.slice(1, part.length - 1));
      }
      var colon = part.indexOf(":");
      if (colon < 0) { matches = false; continue; }
      var feature = trim(part.slice(0, colon));
      var value = trim(part.slice(colon + 1));
      var px = parseFloat(value);
      if (feature === "prefers-color-scheme") { if ((value === "dark") !== mmDark) matches = false; }
      else if (feature === "prefers-reduced-motion") { if (value !== "no-preference") matches = false; }
      else if (feature === "min-width") { if (!(mmW >= px)) matches = false; }
      else if (feature === "max-width") { if (!(mmW <= px)) matches = false; }
      else if (feature === "min-height") { if (!(mmH >= px)) matches = false; }
      else if (feature === "max-height") { if (!(mmH <= px)) matches = false; }
      else if (feature === "width") { if (mmW !== px) matches = false; }
      else if (feature === "height") { if (mmH !== px) matches = false; }
      else if (feature === "orientation") { if ((value === "landscape") !== (mmW >= mmH)) matches = false; }
      else matches = false;
    }
    return {
      matches: matches,
      media: media,
      onchange: null,
      addEventListener: function () {},
      removeEventListener: function () {},
      addListener: function () {},
      removeListener: function () {},
      dispatchEvent: function () { return true; }
    };
  };

  globalThis.NodeFilter = { SHOW_ALL: 4294967295, SHOW_ELEMENT: 1, SHOW_ATTRIBUTE: 2, SHOW_TEXT: 4, SHOW_CDATA_SECTION: 8, SHOW_ENTITY_REFERENCE: 16, SHOW_ENTITY: 32, SHOW_PROCESSING_INSTRUCTION: 64, SHOW_COMMENT: 128, SHOW_DOCUMENT: 256, SHOW_DOCUMENT_TYPE: 512, SHOW_DOCUMENT_FRAGMENT: 1024, SHOW_NOTATION: 2048, FILTER_ACCEPT: 1, FILTER_REJECT: 2, FILTER_SKIP: 3 };
  if (typeof globalThis.queueMicrotask !== "function") {
    globalThis.queueMicrotask = function (fn) { Promise.resolve().then(fn); };
  }
  try { Object.defineProperty(globalThis, "scrollY", { get: function () { return 0; }, configurable: true }); } catch (e) {}
  try { Object.defineProperty(globalThis, "pageYOffset", { get: function () { return 0; }, configurable: true }); } catch (e) {}
  try { Object.defineProperty(globalThis, "innerWidth", { get: function () { return globalThis.__daisyMediaW > 0 ? globalThis.__daisyMediaW : 1280; }, configurable: true }); } catch (e) {}
  try { Object.defineProperty(globalThis, "innerHeight", { get: function () { return globalThis.__daisyMediaH > 0 ? globalThis.__daisyMediaH : 800; }, configurable: true }); } catch (e) {}
  globalThis.MessagePort = function () { this.onmessage = null; this.onmessageerror = null; };
  globalThis.MessagePort.prototype.postMessage = function () {};
  globalThis.MessagePort.prototype.start = function () {};
  globalThis.MessagePort.prototype.close = function () {};
  globalThis.MessagePort.prototype.addEventListener = function () {};
  globalThis.MessagePort.prototype.removeEventListener = function () {};
  globalThis.MessageChannel = function () {
    this.port1 = new globalThis.MessagePort();
    this.port2 = new globalThis.MessagePort();
  };
  globalThis.Headers = function (init) {
    this._map = {};
    if (init) {
      var self = this;
      try {
        if (typeof init.forEach === "function") {
          init.forEach(function (v, k) { self._map[String(k).toLowerCase()] = String(v); });
        } else if (typeof init === "object") {
          for (var k in init) { if (Object.prototype.hasOwnProperty.call(init, k)) this._map[k.toLowerCase()] = String(init[k]); }
        }
      } catch (e) {}
    }
  };
  globalThis.Headers.prototype.append = function (n, v) { var k = String(n).toLowerCase(); this._map[k] = this._map[k] ? this._map[k] + ", " + String(v) : String(v); };
  globalThis.Headers.prototype.get = function (n) { var v = this._map[String(n).toLowerCase()]; return v === undefined ? null : v; };
  globalThis.Headers.prototype.has = function (n) { return Object.prototype.hasOwnProperty.call(this._map, String(n).toLowerCase()); };
  globalThis.Headers.prototype.set = function (n, v) { this._map[String(n).toLowerCase()] = String(v); };
  globalThis.Headers.prototype.delete = function (n) { delete this._map[String(n).toLowerCase()]; };
  globalThis.Headers.prototype.forEach = function (cb) { var self = this; Object.keys(this._map).forEach(function (k) { cb(self._map[k], k, self); }); };
  document.createTreeWalker = function (root, whatToShow, filter) {
    return {
      root: root || null, currentNode: root || null,
      whatToShow: whatToShow === undefined ? 4294967295 : whatToShow,
      filter: filter || null,
      nextNode: function () { return null; },
      previousNode: function () { return null; },
      parentNode: function () { return null; },
      firstChild: function () { return null; },
      lastChild: function () { return null; },
      nextSibling: function () { return null; },
      previousSibling: function () { return null; }
    };
  };
  document.implementation = {
    hasFeature: function () { return false; },
    createHTMLDocument: function (title) {
      try {
        return new DOMParser().parseFromString("<!doctype html><html><head><title>" + String(title || "") + "</title></head><body></body></html>", "text/html");
      } catch (e) { return document; }
    },
    createDocument: function () { return document; }
  };
  try {
    if (typeof navigator !== "undefined" && navigator && typeof navigator.sendBeacon !== "function") {
      navigator.sendBeacon = function () { return false; };
    }
  } catch (e) {}
  globalThis.getComputedStyle = function (element) {
    return {
      cssText: "",
      length: 0,
      getPropertyValue: function (property) { return ""; },
      getPropertyPriority: function (property) { return ""; },
      item: function (index) { return ""; },
      setProperty: function () {},
      removeProperty: function () { return ""; }
    };
  };

  // Timers only invoke zero-argument callbacks, so the timestamp is
  // injected here while still riding the shared `setTimeout` machinery
  // (16 ms frame budget, cancelable through `clearTimeout`).
  globalThis.requestAnimationFrame = function (callback) {
    if (typeof callback !== "function") return 0;
    return globalThis.setTimeout(function () {
      var timestamp = 0;
      try {
        if (globalThis.performance && typeof globalThis.performance.now === "function") {
          timestamp = globalThis.performance.now();
        }
      } catch (e) {}
      callback(timestamp);
    }, 16);
  };
  globalThis.cancelAnimationFrame = function (id) {
    if (typeof globalThis.clearTimeout === "function") globalThis.clearTimeout(id);
  };

})();
globalThis.Node = class Node {};
globalThis.Element = class Element extends Node {};
globalThis.HTMLElement = class HTMLElement extends Element {};
globalThis.HTMLInputElement = class HTMLInputElement extends HTMLElement {};
globalThis.HTMLAnchorElement = class HTMLAnchorElement extends HTMLElement {};
globalThis.HTMLImageElement = class HTMLImageElement extends HTMLElement {};
globalThis.HTMLFormElement = class HTMLFormElement extends HTMLElement {};
globalThis.SVGElement = class SVGElement extends Element {};
globalThis.fetch = function (input, init) {
  init = init || {};
  var headers = [];
  var h = init.headers;
  if (h) {
    if (Array.isArray(h)) { for (var p of h) headers.push([String(p[0]), String(p[1])]); }
    else if (typeof h.forEach === "function" && typeof h.get === "function") { h.forEach(function (v, k) { headers.push([k, v]); }); }
    else { for (var k of Object.keys(h)) headers.push([k, String(h[k])]); }
  }
  var body = null;
  if (init.body != null) {
    if (typeof init.body === "string") body = init.body;
    else if (typeof URLSearchParams !== "undefined" && init.body instanceof URLSearchParams) body = init.body.toString();
    else if (typeof FormData !== "undefined" && init.body instanceof FormData) {
      var usp = new URLSearchParams();
      init.body.forEach(function (v, k) { usp.append(k, String(v)); });
      body = usp.toString();
    }
  }
  return __daisyFetch(String(input), String(init.method || "GET").toUpperCase(), headers, body);
};
globalThis.XMLHttpRequest = class XMLHttpRequest {
  constructor() {
    this.readyState = 0; this.status = 0; this.statusText = "";
    this.responseText = ""; this.responseURL = ""; this.timeout = 0;
    this.withCredentials = false; this.responseType = "";
    this.onreadystatechange = null; this.onload = null;
    this.onerror = null; this.onabort = null; this.onloadend = null;
    this._method = "GET"; this._url = ""; this._headers = [];
    this._respHeaders = null; this._aborted = false;
    Object.defineProperty(this, "response", { get: function () {
      if (this.responseType === "json") { try { return JSON.parse(this.responseText); } catch (e) { return null; } }
      return this.responseText;
    } });
  }
  _fire(name) { var fn = this[name]; if (typeof fn === "function") fn.call(this); }
  open(method, url) {
    this._method = String(method || "GET").toUpperCase(); this._url = String(url);
    this._aborted = false; this.readyState = 1; this._fire("onreadystatechange");
  }
  setRequestHeader(name, value) { this._headers.push([String(name), String(value)]); }
  getResponseHeader(name) {
    if (!this._respHeaders) return null;
    var v = this._respHeaders[String(name).toLowerCase()];
    return v === undefined ? null : v;
  }
  getAllResponseHeaders() {
    if (!this._respHeaders) return "";
    var self = this;
    return Object.keys(this._respHeaders).map(function (k) { return k + ": " + self._respHeaders[k]; }).join("\r\n");
  }
  abort() {
    this._aborted = true; this.readyState = 4;
    this._fire("onabort"); this._fire("onloadend");
  }
  send(body) {
    var self = this;
    var hdrs = {};
    for (var p of this._headers) hdrs[p[0]] = p[1];
    var init = { method: this._method, headers: hdrs };
    if (body != null) init.body = typeof body === "string" ? body : String(body);
    fetch(this._url, init).then(function (resp) {
      return resp.text().then(function (text) {
        if (self._aborted) return;
        self.status = resp.status; self.responseURL = resp.url;
        self._respHeaders = resp.headers;
        self.responseText = text; self.readyState = 4;
        self._fire("onreadystatechange");
        self._fire("onload");
        self._fire("onloadend");
      });
    }).catch(function () {
      if (self._aborted) return;
      self.readyState = 4;
      self._fire("onreadystatechange");
      self._fire("onerror");
      self._fire("onloadend");
    });
  }
};
XMLHttpRequest.UNSENT = 0; XMLHttpRequest.OPENED = 1;
XMLHttpRequest.HEADERS_RECEIVED = 2; XMLHttpRequest.LOADING = 3;
XMLHttpRequest.DONE = 4;
XMLHttpRequest.prototype.UNSENT = 0; XMLHttpRequest.prototype.OPENED = 1;
XMLHttpRequest.prototype.HEADERS_RECEIVED = 2; XMLHttpRequest.prototype.LOADING = 3;
XMLHttpRequest.prototype.DONE = 4;
globalThis.DOMParser = class DOMParser {
  parseFromString(html, type) { return __daisyParseHTML(String(html)); }
};
"##;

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
    method: &str,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
) -> Result<Promise<'js>, rquickjs::Error> {
    // Bound method/headers/body before any host work (script input).
    let method_ok = !method.is_empty()
        && method.len() <= 32
        && method
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!-#$%&'*+.^_`|~".contains(&b));
    if !method_ok {
        return rejected_promise(ctx, "invalid fetch method");
    }
    if body.as_ref().is_some_and(|bytes| bytes.len() > 1_048_576) {
        return rejected_promise(ctx, "fetch body too large");
    }
    let headers: Vec<(String, String)> = headers
        .into_iter()
        .filter(|(name, value)| name.len() <= 128 && value.len() <= 8192)
        .take(64)
        .collect();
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
            Some(host) => host.request_fetch_full(id, parsed, &origin, method, headers, body),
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

/// Reads the `class` attribute of one shadow node as tokens. The lock is
/// released before any JS runs.
fn class_tokens(shared: &Rc<Mutex<Shared>>, handle: Handle) -> Vec<String> {
    let guard = lock_shared(shared);
    match guard.shadow.as_ref() {
        Some(shadow) => match shadow.attribute(handle, "class") {
            Some(value) => value.split_whitespace().map(str::to_owned).collect(),
            None => Vec::new(),
        },
        None => Vec::new(),
    }
}

fn store_class_tokens(shared: &Rc<Mutex<Shared>>, handle: Handle, tokens: &[String]) {
    let value = tokens.join(" ");
    let mut guard = lock_shared(shared);
    if let Some(shadow) = guard.shadow.as_mut() {
        let _stored = shadow.set_attribute(handle, "class", &value);
    }
}

/// Maps a `data-*` attribute name to its `dataset` key (`data-foo-bar`
/// becomes `fooBar`), or `None` for non-data attributes.
fn dataset_key(attribute: &str) -> Option<String> {
    let rest = attribute.strip_prefix("data-")?;
    if rest.is_empty() {
        return None;
    }
    let mut key = String::new();
    for (index, segment) in rest.split('-').enumerate() {
        if index == 0 {
            key.push_str(segment);
        } else if let Some(first) = segment.chars().next() {
            key.push(first.to_ascii_uppercase());
            key.push_str(&segment[first.len_utf8()..]);
        }
    }
    if key.is_empty() {
        None
    } else {
        Some(key)
    }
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
/// Escapes text content for HTML serialization.
fn escape_html_text_into(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

/// Escapes a double-quoted attribute value for serialization.
fn escape_html_attr_into(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
}

const HTML_VOID_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

fn serialize_shadow_node(shadow: &ShadowDom, handle: Handle, out: &mut String, budget: &mut usize) {
    if *budget == 0 {
        return;
    }
    *budget -= 1;
    let Some(node) = shadow.node(handle) else {
        return;
    };
    match node.kind {
        browser_core::NodeKind::Text => escape_html_text_into(out, &node.text),
        browser_core::NodeKind::Element => {
            out.push('<');
            out.push_str(&node.tag);
            for (name, value) in &node.attributes {
                out.push(' ');
                out.push_str(name);
                out.push_str("=\"");
                escape_html_attr_into(out, value);
                out.push('"');
            }
            out.push('>');
            if !HTML_VOID_TAGS.contains(&node.tag.as_str()) {
                for child in node.children.clone() {
                    serialize_shadow_node(shadow, child, out, budget);
                }
                out.push_str("</");
                out.push_str(&node.tag);
                out.push('>');
            }
        }
        _ => {}
    }
}

fn serialize_children_html(shadow: &ShadowDom, handle: Handle) -> String {
    let mut out = String::new();
    if let Some(node) = shadow.node(handle) {
        let children = node.children.clone();
        let mut budget: usize = 8192;
        for child in children {
            serialize_shadow_node(shadow, child, &mut out, &mut budget);
        }
    }
    if out.len() > 1_048_576 {
        out.truncate(1_048_576);
    }
    out
}

/// Parses HTML with the browser DOM parser under a hard input cap.
fn parse_html_bounded(html: &str) -> Option<browser_dom::Document> {
    if html.len() > 1_048_576 {
        return None;
    }
    browser_dom::Html5Parser::new()
        .parse(html, None, &browser_core::ResourceLimits::default())
        .ok()
}

/// First element with `tag` at or under `root` in document order.
fn find_first_tag_in_doc(doc: &browser_dom::Document, root: NodeId, tag: &str) -> Option<NodeId> {
    let mut stack: Vec<NodeId> = vec![root];
    while let Some(id) = stack.pop() {
        match doc.node(id).map(|node| &node.payload) {
            Some(browser_dom::NodePayload::Element(data)) if data.tag == tag => {
                return Some(id);
            }
            _ => {}
        }
        let mut children = doc.child_ids(id);
        children.reverse();
        stack.extend(children);
    }
    None
}

/// Imports a parsed DOM subtree into the shadow tree. Returns the
/// new shadow handle, or None when caps reject the subtree root.
fn import_into_shadow(
    shadow: &mut ShadowDom,
    src: &browser_dom::Document,
    src_id: NodeId,
    depth: usize,
) -> Option<Handle> {
    if depth > 256 {
        return None;
    }
    let payload = src.node(src_id)?.payload.clone();
    match payload {
        browser_dom::NodePayload::Element(data) => {
            let handle = shadow.create_element(&data.tag);
            if handle == 0 {
                return None;
            }
            for (name, value) in &data.attributes {
                let _applied = shadow.set_attribute(handle, name, value);
            }
            for child in src.child_ids(src_id) {
                if let Some(child_handle) = import_into_shadow(shadow, src, child, depth + 1) {
                    let _appended = shadow.append_child(handle, child_handle);
                }
            }
            Some(handle)
        }
        browser_dom::NodePayload::Text(text) => {
            let handle = shadow.create_text_node(&text);
            if handle == 0 {
                None
            } else {
                Some(handle)
            }
        }
        browser_dom::NodePayload::Document => {
            // Fragment parses have no <html> wrapper: the first
            // element child becomes the imported root.
            for child in src.child_ids(src_id) {
                if let Some(handle) = import_into_shadow(shadow, src, child, depth + 1) {
                    return Some(handle);
                }
            }
            None
        }
        _ => None,
    }
}

/// Replaces an element's children with the parsed fragment.
fn set_inner_html(shared: &Rc<Mutex<Shared>>, handle: Handle, html: &str) {
    let Some(doc) = parse_html_bounded(&format!("<body>{html}</body>")) else {
        return;
    };
    let body = find_first_tag_in_doc(&doc, doc.root_id(), "body").unwrap_or_else(|| doc.root_id());
    let children: Vec<NodeId> = doc.child_ids(body);
    let mut guard = lock_shared(shared);
    let Some(shadow) = guard.shadow.as_mut() else {
        return;
    };
    let old_children = shadow
        .node(handle)
        .map_or_else(Vec::new, |node| node.children.clone());
    for child in old_children {
        let _removed = shadow.remove_child(handle, child);
    }
    for child in children {
        if let Some(imported) = import_into_shadow(shadow, &doc, child, 0) {
            let _appended = shadow.append_child(handle, imported);
        }
    }
}

fn find_shadow_tag(shadow: &ShadowDom, root: Handle, tag: &str) -> Option<Handle> {
    let mut stack: Vec<Handle> = vec![root];
    while let Some(id) = stack.pop() {
        let Some(node) = shadow.node(id) else {
            continue;
        };
        if node.kind == browser_core::NodeKind::Element && node.tag == tag {
            return Some(id);
        }
        let mut children = node.children.clone();
        children.reverse();
        stack.extend(children);
    }
    None
}

/// Preorder handles of the subtree rooted at `root` (inclusive).
fn shadow_subtree_handles(shadow: &ShadowDom, root: Handle) -> Vec<Handle> {
    let mut out = Vec::new();
    let mut stack: Vec<Handle> = vec![root];
    while let Some(id) = stack.pop() {
        out.push(id);
        if let Some(node) = shadow.node(id) {
            let mut children = node.children.clone();
            children.reverse();
            stack.extend(children);
        }
        if out.len() > 8192 {
            break;
        }
    }
    out
}

/// Minimal selector match for detached-document queries:
/// `tag`, `.class`, `#id`, and `tag.class` / `tag#id` compounds.
fn shadow_matches_simple(shadow: &ShadowDom, handle: Handle, selector: &str) -> bool {
    let Some(node) = shadow.node(handle) else {
        return false;
    };
    if node.kind != browser_core::NodeKind::Element {
        return false;
    }
    let selector = selector.trim();
    if selector.is_empty() {
        return false;
    }
    let (tag_part, class_part, id_part) = if let Some(stripped) = selector.strip_prefix('.') {
        ("", Some(stripped), None)
    } else if let Some(stripped) = selector.strip_prefix('#') {
        ("", None, Some(stripped))
    } else if let Some(pos) = selector.find(['.', '#']) {
        let (tag, rest) = selector.split_at(pos);
        if let Some(class) = rest.strip_prefix('.') {
            (tag, Some(class), None)
        } else if let Some(id) = rest.strip_prefix('#') {
            (tag, None, Some(id))
        } else {
            (tag, None, None)
        }
    } else {
        (selector, None, None)
    };
    if !tag_part.is_empty() && node.tag != tag_part.to_ascii_lowercase() {
        return false;
    }
    if let Some(class) = class_part {
        let matched = node
            .attributes
            .get("class")
            .is_some_and(|value| value.split_whitespace().any(|c| c == class));
        if !matched {
            return false;
        }
    }
    if let Some(id) = id_part {
        if node.attributes.get("id").map(String::as_str) != Some(id) {
            return false;
        }
    }
    true
}

/// Document object for a detached parsed tree (`DOMParser` result):
/// queries are scoped to the imported subtree.
fn make_detached_document<'js>(
    ctx: &Ctx<'js>,
    shared: &Rc<Mutex<Shared>>,
    root: Handle,
) -> Result<Object<'js>, rquickjs::Error> {
    let doc = Object::new(ctx.clone())?;
    doc.set("documentElement", make_element(ctx, shared, root)?)?;
    let (body, head) = {
        let guard = lock_shared(shared);
        match guard.shadow.as_ref() {
            Some(shadow) => (
                find_shadow_tag(shadow, root, "body"),
                find_shadow_tag(shadow, root, "head"),
            ),
            None => (None, None),
        }
    };
    doc.set(
        "body",
        match body {
            Some(found) => make_element(ctx, shared, found)?.into_value(),
            None => Value::new_null(ctx.clone()),
        },
    )?;
    doc.set(
        "head",
        match head {
            Some(found) => make_element(ctx, shared, found)?.into_value(),
            None => Value::new_null(ctx.clone()),
        },
    )?;
    let shared_query = Rc::clone(shared);
    doc.set(
        "querySelector",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, selector: String| -> Result<Value<'js>, rquickjs::Error> {
                let found = {
                    let guard = lock_shared(&shared_query);
                    guard.shadow.as_ref().and_then(|shadow| {
                        shadow_subtree_handles(shadow, root)
                            .into_iter()
                            .find(|candidate| shadow_matches_simple(shadow, *candidate, &selector))
                    })
                };
                match found {
                    Some(handle) => Ok(make_element(&ctx, &shared_query, handle)?.into_value()),
                    None => Ok(Value::new_null(ctx.clone())),
                }
            },
        )?,
    )?;
    let shared_query_all = Rc::clone(shared);
    doc.set(
        "querySelectorAll",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, selector: String| -> Result<Object<'js>, rquickjs::Error> {
                let handles: Vec<Handle> = {
                    let guard = lock_shared(&shared_query_all);
                    match guard.shadow.as_ref() {
                        Some(shadow) => shadow_subtree_handles(shadow, root)
                            .into_iter()
                            .filter(|candidate| {
                                shadow_matches_simple(shadow, *candidate, &selector)
                            })
                            .collect(),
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
    doc.set(
        "getElementById",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, id: String| -> Result<Value<'js>, rquickjs::Error> {
                let found = {
                    let guard = lock_shared(&shared_by_id);
                    guard.shadow.as_ref().and_then(|shadow| {
                        shadow_subtree_handles(shadow, root)
                            .into_iter()
                            .find(|candidate| {
                                shadow
                                    .node(*candidate)
                                    .and_then(|node| node.attributes.get("id"))
                                    .is_some_and(|value| value == &id)
                            })
                    })
                };
                match found {
                    Some(handle) => Ok(make_element(&ctx, &shared_by_id, handle)?.into_value()),
                    None => Ok(Value::new_null(ctx.clone())),
                }
            },
        )?,
    )?;
    let shared_create = Rc::clone(shared);
    doc.set(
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
    let shared_text = Rc::clone(shared);
    doc.set(
        "createTextNode",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, text: String| -> Result<Object<'js>, rquickjs::Error> {
                let handle = {
                    let mut guard = lock_shared(&shared_text);
                    match guard.shadow.as_mut() {
                        Some(shadow) => shadow.create_text_node(&text),
                        None => return Err(rquickjs::Error::Unknown),
                    }
                };
                if handle == 0 {
                    return Err(rquickjs::Error::Unknown);
                }
                make_element(&ctx, &shared_text, handle)
            },
        )?,
    )?;
    Ok(doc)
}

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
    let shared_html_get = Rc::clone(shared);
    let html_getter = move || -> String {
        let guard = lock_shared(&shared_html_get);
        match guard.shadow.as_ref() {
            Some(shadow) => serialize_children_html(shadow, handle),
            None => String::new(),
        }
    };
    let shared_html_set = Rc::clone(shared);
    let html_setter = move |value: Value<'js>| {
        let html = match value.as_string() {
            Some(text) => text.to_string().unwrap_or_default(),
            None => format_value(&value),
        };
        set_inner_html(&shared_html_set, handle, &html);
    };
    object.prop("innerHTML", Accessor::new(html_getter, html_setter))?;
    // `src` reflects the attribute (empty string when absent) so
    // script/image loaders doing `el.src.startsWith(...)` on script
    // elements do not throw on a null/undefined property.
    let shared_src = Rc::clone(shared);
    let src_getter = move || -> String {
        let guard = lock_shared(&shared_src);
        match guard.shadow.as_ref() {
            Some(shadow) => shadow.attribute(handle, "src").unwrap_or_default(),
            None => String::new(),
        }
    };
    object.prop("src", Accessor::new(src_getter, |_value: Value<'js>| {}))?;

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
    {
        let shared_dispatch = Rc::clone(shared);
        object.set(
            "dispatchEvent",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, event: Object<'js>| -> Result<bool, rquickjs::Error> {
                    let event_type: String = event.get("type").unwrap_or_default();
                    if event_type.is_empty() || event_type.len() > 128 {
                        return Ok(true);
                    }
                    dispatch_listeners(&ctx, &shared_dispatch, handle, &event_type)?;
                    Ok(true)
                },
            )?,
        )?;
        object.set(
            "removeEventListener",
            Function::new(ctx.clone(), move |_args: Rest<Value<'js>>| {})?,
        )?;
    }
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

    // Compatibility extensions. Element proxies are rebuilt on every
    // access, so `style`/`dataset` live on this JS object itself (they
    // persist for the proxy's lifetime, not across re-queries), while
    // `classList`/`className` are backed by the real `class` attribute
    // in the shadow DOM. There is no geometry bridge, so layout reads
    // are inert zeros and never throw.
    let style = Object::new(ctx.clone())?;
    style.set(
        "setProperty",
        Function::new(ctx.clone(), move |_args: Rest<Value<'js>>| {})?,
    )?;
    style.set(
        "getPropertyValue",
        Function::new(ctx.clone(), move |_args: Rest<Value<'js>>| -> String {
            String::new()
        })?,
    )?;
    style.set(
        "removeProperty",
        Function::new(ctx.clone(), move |_args: Rest<Value<'js>>| -> String {
            String::new()
        })?,
    )?;
    object.set("style", style)?;
    let dataset = Object::new(ctx.clone())?;
    let dataset_entries: Vec<(String, String)> = {
        let guard = lock_shared(shared);
        match guard.shadow.as_ref() {
            Some(shadow) => match shadow.node(handle) {
                Some(node) => node
                    .attributes
                    .iter()
                    .filter_map(|(name, value)| dataset_key(name).map(|key| (key, value.clone())))
                    .collect(),
                None => Vec::new(),
            },
            None => Vec::new(),
        }
    };
    for (key, value) in dataset_entries {
        dataset.set(key, value)?;
    }
    object.set("dataset", dataset)?;

    let class_list = Object::new(ctx.clone())?;
    let shared_class_add = Rc::clone(shared);
    class_list.set(
        "add",
        Function::new(ctx.clone(), move |tokens: Rest<String>| {
            if tokens.0.is_empty() {
                return;
            }
            let mut current = class_tokens(&shared_class_add, handle);
            for token in &tokens.0 {
                if !token.is_empty() && !current.contains(token) {
                    current.push(token.clone());
                }
            }
            store_class_tokens(&shared_class_add, handle, &current);
        })?,
    )?;
    let shared_class_remove = Rc::clone(shared);
    class_list.set(
        "remove",
        Function::new(ctx.clone(), move |tokens: Rest<String>| {
            if tokens.0.is_empty() {
                return;
            }
            let mut current = class_tokens(&shared_class_remove, handle);
            current.retain(|token| !tokens.0.contains(token));
            store_class_tokens(&shared_class_remove, handle, &current);
        })?,
    )?;
    let shared_class_contains = Rc::clone(shared);
    class_list.set(
        "contains",
        Function::new(ctx.clone(), move |token: String| -> bool {
            class_tokens(&shared_class_contains, handle).contains(&token)
        })?,
    )?;
    let shared_class_toggle = Rc::clone(shared);
    class_list.set(
        "toggle",
        Function::new(
            ctx.clone(),
            move |token: String, force: Opt<bool>| -> bool {
                if token.is_empty() {
                    return false;
                }
                let mut current = class_tokens(&shared_class_toggle, handle);
                let present = current.contains(&token);
                let wanted = force.0.unwrap_or(!present);
                if wanted && !present {
                    current.push(token.clone());
                } else if !wanted && present {
                    current.retain(|entry| entry.as_str() != token.as_str());
                }
                store_class_tokens(&shared_class_toggle, handle, &current);
                wanted
            },
        )?,
    )?;
    let shared_class_length = Rc::clone(shared);
    class_list.prop(
        "length",
        Accessor::from(move || -> usize { class_tokens(&shared_class_length, handle).len() }),
    )?;
    let shared_class_string = Rc::clone(shared);
    class_list.set(
        "toString",
        Function::new(ctx.clone(), move || -> String {
            class_tokens(&shared_class_string, handle).join(" ")
        })?,
    )?;
    object.set("classList", class_list)?;

    let shared_class_name = Rc::clone(shared);
    let class_name_getter = move || -> String {
        let guard = lock_shared(&shared_class_name);
        match guard.shadow.as_ref() {
            Some(shadow) => shadow.attribute(handle, "class").unwrap_or_default(),
            None => String::new(),
        }
    };
    let shared_class_name_set = Rc::clone(shared);
    let class_name_setter = move |value: Value<'js>| {
        let text = match value.as_string() {
            Some(text) => text.to_string().unwrap_or_default(),
            None => format_value(&value),
        };
        let mut guard = lock_shared(&shared_class_name_set);
        if let Some(shadow) = guard.shadow.as_mut() {
            let _stored = shadow.set_attribute(handle, "class", &text);
        }
    };
    object.prop(
        "className",
        Accessor::new(class_name_getter, class_name_setter),
    )?;

    object.set(
        "getBoundingClientRect",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>| -> Result<Object<'js>, rquickjs::Error> {
                let rect = Object::new(ctx)?;
                for name in [
                    "x", "y", "width", "height", "top", "right", "bottom", "left",
                ] {
                    rect.set(name, 0.0)?;
                }
                Ok(rect)
            },
        )?,
    )?;
    object.set(
        "scrollIntoView",
        Function::new(ctx.clone(), move |_args: Rest<Value<'js>>| {})?,
    )?;
    let shared_blur = Rc::clone(shared);
    object.set(
        "blur",
        Function::new(ctx.clone(), move || {
            let mut guard = lock_shared(&shared_blur);
            if let Some(host) = guard.host.as_mut() {
                if host.focused_node() == Some(NodeId::new(handle)) {
                    let _cleared = host.set_focused_node(None);
                }
            }
        })?,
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
) -> Result<(usize, bool), rquickjs::Error> {
    let callbacks: Vec<SavedFunction> = {
        let guard = lock_shared(shared);
        match guard.listeners.get(&(handle, event_type.to_owned())) {
            Some(found) => found.clone(),
            None => Vec::new(),
        }
    };
    let count = callbacks.len();
    let mut prevented = false;
    for callback in callbacks {
        let function = callback.restore(ctx)?;
        let event: Object<'js> = ctx.eval(
            "({ type: '', target: null, defaultPrevented: false,              preventDefault() { this.defaultPrevented = true; } })",
        )?;
        event.set("type", event_type.to_owned())?;
        if handle == crate::WINDOW_EVENT_HANDLE {
            event.set("target", ctx.globals())?;
        } else {
            event.set("target", make_element(ctx, shared, handle)?)?;
        }
        function.call::<_, ()>((event.clone(),))?;
        if event.get::<_, bool>("defaultPrevented").unwrap_or(false) {
            prevented = true;
        }
    }
    Ok((count, prevented))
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
    let shared_text = Rc::clone(shared);
    document.set(
        "createTextNode",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, text: String| -> Result<Object<'js>, rquickjs::Error> {
                let handle = {
                    let mut guard = lock_shared(&shared_text);
                    match guard.shadow.as_mut() {
                        Some(shadow) => shadow.create_text_node(&text),
                        None => return Err(rquickjs::Error::Unknown),
                    }
                };
                if handle == 0 {
                    return Err(rquickjs::Error::Unknown);
                }
                make_element(&ctx, &shared_text, handle)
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
    let shared_tag = Rc::clone(shared);
    document.set(
        "getElementsByTagName",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, tag: String| -> Result<Object<'js>, rquickjs::Error> {
                let handles = if tag.is_empty() {
                    Vec::new()
                } else {
                    let guard = lock_shared(&shared_tag);
                    match guard.shadow.as_ref() {
                        Some(shadow) => shadow.query_selector_all(&tag),
                        None => Vec::new(),
                    }
                };
                let array = Array::new(ctx.clone())?;
                for (index, handle) in handles.into_iter().enumerate() {
                    array.set(index, make_element(&ctx, &shared_tag, handle)?)?;
                }
                Ok(array.into_object())
            },
        )?,
    )?;
    document.prop(
        "readyState",
        Accessor::new(|| "complete".to_owned(), |_value: Value<'js>| {}),
    )?;
    document.prop(
        "cookie",
        Accessor::new(String::new, |_value: Value<'js>| {}),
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

/// URL field values for the `location` object (empty when opaque).
#[allow(clippy::too_many_arguments)]
fn location_fields(
    location_url: &Option<Url>,
) -> (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
) {
    match location_url {
        Some(url) => {
            let host_name = url.host_str().unwrap_or_default().to_owned();
            let host_with_port = match url.port() {
                Some(found) => format!("{host_name}:{found}"),
                None => host_name.clone(),
            };
            let origin_value = format!("{}://{host_with_port}", url.scheme());
            (
                url.to_string(),
                format!("{}:", url.scheme()),
                host_with_port,
                host_name,
                url.port()
                    .map_or_else(String::new, |found| found.to_string()),
                url.path().to_owned(),
                url.query()
                    .map_or_else(String::new, |found| format!("?{found}")),
                url.fragment()
                    .map_or_else(String::new, |found| format!("#{found}")),
                origin_value,
            )
        }
        None => (
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ),
    }
}

/// Re-points the JS `location` object at the shared current origin.
/// Called at the start of every engine turn because install runs
/// once at engine creation, before any document origin is known.
pub(crate) fn refresh_location(
    ctx: &Ctx<'_>,
    shared: &Rc<Mutex<Shared>>,
) -> Result<(), rquickjs::Error> {
    let location_url = {
        let guard = lock_shared(shared);
        guard.current_origin.clone()
    };
    let (href, protocol, host_value, hostname, port, pathname, search, hash, origin_text) =
        location_fields(&location_url);
    let location: Object<'_> = ctx.globals().get("location")?;
    location.set("_href", href)?;
    location.set("_protocol", protocol)?;
    location.set("_host", host_value)?;
    location.set("_hostname", hostname)?;
    location.set("_port", port)?;
    location.set("_pathname", pathname)?;
    location.set("_search", search)?;
    location.set("_hash", hash)?;
    location.set("_origin", origin_text)?;
    Ok(())
}

fn install_inner<'js>(
    ctx: &Ctx<'js>,
    shared: Rc<Mutex<Shared>>,
    limits: JsLimits,
) -> Result<(), rquickjs::Error> {
    let globals = ctx.globals();
    globals.set("console", make_console(ctx, &shared, limits)?)?;
    globals.set("document", make_document(ctx, &shared)?)?;
    globals.set("window", globals.clone())?;
    globals.set("self", globals.clone())?;
    // Real window listener registry (keyed by WINDOW_EVENT_HANDLE),
    // replacing the old inert compat stub: scripts commonly gate
    // startup on DOMContentLoaded/load and resize/scroll handlers.
    {
        let shared_window_add = Rc::clone(&shared);
        globals.set(
            "addEventListener",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, event_type: String, callback: Function<'js>| {
                    if event_type.is_empty() || event_type.len() > 128 {
                        return;
                    }
                    let saved = Persistent::save(&ctx, callback);
                    let mut guard = lock_shared(&shared_window_add);
                    let key = (crate::WINDOW_EVENT_HANDLE, event_type);
                    let count = guard.listeners.get(&key).map(Vec::len).unwrap_or(0);
                    if count < MAX_LISTENERS_PER_TARGET {
                        guard.listeners.entry(key).or_default().push(saved);
                    }
                },
            )?,
        )?;
        globals.set(
            "removeEventListener",
            Function::new(ctx.clone(), move |_args: Rest<Value<'js>>| {})?,
        )?;
        let shared_window_dispatch = Rc::clone(&shared);
        globals.set(
            "dispatchEvent",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, event: Object<'js>| -> Result<bool, rquickjs::Error> {
                    let event_type: String = event.get("type").unwrap_or_default();
                    if event_type.is_empty() || event_type.len() > 128 {
                        return Ok(true);
                    }
                    dispatch_listeners(
                        &ctx,
                        &shared_window_dispatch,
                        crate::WINDOW_EVENT_HANDLE,
                        &event_type,
                    )?;
                    Ok(true)
                },
            )?,
        )?;
    }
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
            let guard = lock_shared(&shared_perf);
            guard.host.as_ref().map_or(0.0, |host| {
                #[allow(clippy::cast_precision_loss)]
                let value = host.now_ms() as f64;
                value
            })
        })?,
    )?;
    globals.set("performance", performance)?;

    let shared_nav = Rc::clone(&shared);
    globals.set(
        "__daisyNavigate",
        Function::new(ctx.clone(), move |url: String| {
            let mut guard = lock_shared(&shared_nav);
            if let Some(host) = guard.host.as_mut() {
                host.navigate(&url);
            }
        })?,
    )?;
    let location: Object<'js> = ctx.eval(
        "new (class Location {
            get href() { return this._href; }
            set href(v) { this._href = String(v); __daisyNavigate(String(v)); }
            get protocol() { return this._protocol; }
            get host() { return this._host; }
            get hostname() { return this._hostname; }
            get port() { return this._port; }
            get pathname() { return this._pathname; }
            get search() { return this._search; }
            get hash() { return this._hash; }
            get origin() { return this._origin; }
            assign(url) { __daisyNavigate(String(url)); }
            replace(url) { __daisyNavigate(String(url)); }
            reload() { __daisyNavigate(this._href); }
            toString() { return this._href; }
            valueOf() { return this._href; }
        })()",
    )?;
    globals.set("location", location)?;
    refresh_location(ctx, &shared)?;

    let history = Object::new(ctx.clone())?;
    history.set("length", 1usize)?;
    history.set("state", Value::new_null(ctx.clone()))?;
    for name in ["pushState", "replaceState", "back", "forward", "go"] {
        history.set(
            name,
            Function::new(ctx.clone(), move |_args: Rest<Value<'js>>| {})?,
        )?;
    }
    globals.set("history", history)?;

    let screen = Object::new(ctx.clone())?;
    screen.set("width", limits.viewport_width_px)?;
    screen.set("height", limits.viewport_height_px)?;
    screen.set("availWidth", limits.viewport_width_px)?;
    screen.set("availHeight", limits.viewport_height_px)?;
    screen.set("colorDepth", 24usize)?;
    screen.set("pixelDepth", 24usize)?;
    globals.set("screen", screen)?;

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
        "__daisyFetch",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  url: String,
                  method: String,
                  headers: Vec<Vec<String>>,
                  body: Opt<String>|
                  -> Result<Value<'js>, rquickjs::Error> {
                let pairs: Vec<(String, String)> = headers
                    .into_iter()
                    .filter_map(|pair| {
                        let mut iter = pair.into_iter();
                        match (iter.next(), iter.next()) {
                            (Some(name), Some(value)) => Some((name, value)),
                            _ => None,
                        }
                    })
                    .collect();
                match fetch_impl(
                    &ctx,
                    &shared_fetch,
                    limits,
                    &url,
                    &method,
                    pairs,
                    body.0.map(String::into_bytes),
                ) {
                    Ok(promise) => Ok(promise.into_value()),
                    Err(error) => Err(error),
                }
            },
        )?,
    )?;
    // Compatibility constructors/globals (Event, observers,
    // AbortController, TextEncoder/TextDecoder, Blob, FormData,
    // URLSearchParams, XMLHttpRequest, matchMedia, getComputedStyle,
    // requestAnimationFrame, inert window listeners). Installed last so
    // `requestAnimationFrame` can ride the timers registered above.
    let shared_parse = Rc::clone(&shared);
    globals.set(
        "__daisyParseHTML",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, html: String| -> Result<Value<'js>, rquickjs::Error> {
                if html.len() > 1_048_576 {
                    return Err(rquickjs::Error::new_from_js_message(
                        "DOMParser",
                        "String",
                        "DOMParser input too large",
                    ));
                }
                let Some(doc) = parse_html_bounded(&html) else {
                    return Err(rquickjs::Error::new_from_js_message(
                        "DOMParser",
                        "String",
                        "DOMParser parse failed",
                    ));
                };
                let src_root = find_first_tag_in_doc(&doc, doc.root_id(), "html")
                    .unwrap_or_else(|| doc.root_id());
                let root_handle = {
                    let mut guard = lock_shared(&shared_parse);
                    match guard.shadow.as_mut() {
                        Some(shadow) => import_into_shadow(shadow, &doc, src_root, 0),
                        None => None,
                    }
                };
                match root_handle {
                    Some(handle) => {
                        Ok(make_detached_document(&ctx, &shared_parse, handle)?.into_value())
                    }
                    None => Err(rquickjs::Error::new_from_js_message(
                        "DOMParser",
                        "String",
                        "DOMParser import failed",
                    )),
                }
            },
        )?,
    )?;
    let media_setup = format!(
        "globalThis.__daisyMediaDark = {}; globalThis.__daisyMediaW = {}; globalThis.__daisyMediaH = {};",
        limits.prefers_dark, limits.viewport_width_px, limits.viewport_height_px
    );
    let _: () = ctx.eval(media_setup.as_str())?;
    let _: () = ctx.eval(COMPAT_JS)?;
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
