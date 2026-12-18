//! Filesystem-safe name sanitization shared by storage registries.
//!
//! Backend keys become file names under the browser data directory, so
//! every caller-controlled component must survive Windows and POSIX
//! rules: no path separators, no `..`, no NUL, no reserved device
//! names (`CON`, `NUL`, `COM1`, ...), no trailing dot or space.
//!
//! Sanitization is deterministic and collision-resistant in practice:
//! when the input is changed or truncated, a short non-cryptographic
//! digest of the original is appended, so `a/b` and `a?b` do not map
//! to the same component.

/// Default maximum component length in characters.
pub const MAX_COMPONENT_CHARS: usize = 64;

/// Upper bound accepted by [`sanitize_component_with_max`].
pub const MAX_COMPONENT_LIMIT: usize = 200;

/// FNV-1a 64-bit hash. Used only to disambiguate sanitized names, not
/// for any security property.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn short_digest(raw: &str) -> String {
    format!("{:08x}", (fnv1a64(raw.as_bytes()) & 0xffff_ffff) as u32)
}

/// True for Windows device names, including `NAME.ext` forms.
#[must_use]
pub fn is_windows_reserved(name: &str) -> bool {
    let base = match name.split('.').next() {
        Some(base) => base.to_ascii_uppercase(),
        None => name.to_ascii_uppercase(),
    };
    matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CLOCK$"
            | "CONIN$"
            | "CONOUT$"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Sanitizes one path component with [`MAX_COMPONENT_CHARS`].
#[must_use]
pub fn sanitize_component(raw: &str) -> String {
    sanitize_component_with_max(raw, MAX_COMPONENT_CHARS)
}

/// Sanitizes one path component to at most `max_chars` characters.
///
/// The result contains only `[a-z0-9._-]`, never starts or ends with a
/// dot, never contains `..`, is never empty, and is never a Windows
/// reserved device name.
#[must_use]
pub fn sanitize_component_with_max(raw: &str, max_chars: usize) -> String {
    let max_chars = max_chars.clamp(1, MAX_COMPONENT_LIMIT);
    let mut cleaned = String::with_capacity(max_chars.min(raw.len()) + 10);
    let mut count = 0usize;
    let mut truncated = false;
    for ch in raw.chars() {
        if count >= max_chars {
            truncated = true;
            break;
        }
        let mapped = if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            ch.to_ascii_lowercase()
        } else {
            '-'
        };
        // Collapse dot runs so the component can never contain "..".
        if mapped == '.' && cleaned.ends_with('.') {
            continue;
        }
        cleaned.push(mapped);
        count += 1;
    }

    let trimmed = cleaned.trim_matches(|ch: char| ch == '.' || ch == ' ');
    let mut result = if trimmed.is_empty() {
        "item".to_owned()
    } else {
        trimmed.to_owned()
    };

    let normalized_raw = raw.to_ascii_lowercase();
    let mut changed = truncated || result != normalized_raw;
    if is_windows_reserved(&result) {
        result.insert(0, '_');
        changed = true;
    }
    if changed {
        result.push('-');
        result.push_str(&short_digest(raw));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_traversal_and_separators() {
        for raw in ["../evil", "..", "a/b", "a\\b", "a\0b", ".hidden"] {
            let safe = sanitize_component(raw);
            assert!(!safe.contains('/'));
            assert!(!safe.contains('\\'));
            assert!(!safe.contains('\0'));
            assert!(!safe.contains(".."));
            assert!(!safe.starts_with('.'));
            assert!(!safe.ends_with('.'));
            assert!(!safe.is_empty());
        }
    }

    #[test]
    fn neutralizes_windows_reserved_names() {
        for raw in ["CON", "con.txt", "NUL", "COM1", "lpt9.log", "clock$"] {
            let safe = sanitize_component(raw);
            assert!(!is_windows_reserved(&safe), "{raw} -> {safe}");
        }
    }

    #[test]
    fn collisions_are_disambiguated_and_output_is_idempotent() {
        assert_ne!(sanitize_component("a/b"), sanitize_component("a?b"));
        assert_eq!(sanitize_component("plain-id_1.2"), "plain-id_1.2");
        let once = sanitize_component("MiXeD/Name");
        assert_eq!(sanitize_component(&once), once);
    }

    #[test]
    fn length_is_bounded() {
        let long = "x".repeat(10_000);
        let safe = sanitize_component_with_max(&long, 32);
        assert!(safe.chars().count() <= 32 + 1 + 8);
        assert_ne!(safe, sanitize_component_with_max(&"y".repeat(10_000), 32));
    }
}
