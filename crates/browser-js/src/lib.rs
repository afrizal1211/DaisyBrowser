//! Sandboxed JavaScript engine contracts.
//!
//! Phase 0 stub only: a real engine binding arrives in Phase 5. Until
//! then [`NullScriptEngine`] executes nothing and reports
//! [`JsError::NotImplemented`] for non-empty scripts.

#![forbid(unsafe_code)]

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
}

/// Minimal JavaScript value model for the stub boundary.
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
}

/// Object-safe sandboxed script engine interface.
///
/// Contract for the real engine: no host access (no DOM, network, or
/// filesystem) unless explicitly granted by a future capability passed
/// at construction. Evaluation must be terminable by the caller.
pub trait ScriptEngine: Send + Sync {
    /// Evaluates a script in the sandbox and returns its completion value.
    fn evaluate(&self, source: &str) -> Result<JsValue, JsError>;

    /// Returns true when this engine runs without host capabilities.
    fn is_sandboxed(&self) -> bool {
        true
    }

    /// Releases engine resources. must be safe to call more than once.
    fn shutdown(&mut self);
}

/// Stub engine: empty scripts yield `undefined`, anything else is
/// reported as not implemented. Holds no state.
#[derive(Clone, Copy, Debug, Default)]
pub struct NullScriptEngine;

impl ScriptEngine for NullScriptEngine {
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
}
