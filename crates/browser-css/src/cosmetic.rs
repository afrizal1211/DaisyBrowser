//! Cosmetic filter engine for element-hiding rules.
//!
//! Supported subset: `[domains]##selector`, for example
//! `example.com##.ads-banner`. Domains are comma separated and may be
//! negated with `~`; an empty domain list applies everywhere. Other
//! Adblock-style separators (`#@#`, `#?#`, `#$#`, ...) are ignored.
//!
//! Selectors compile into this engine's own cache, separate from
//! [`crate::resolver::CascadeResolver`], and are bounded so hostile filter
//! lists cannot allocate or recurse without limit.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use browser_core::{ResourceLimits, Url};

use crate::selector::{is_never_matching, matches_complex, parse_complex, ComplexSelector};
use crate::user_css::{host_matches, normalize_domain};
use crate::{CssError, ElementSignature};

/// Maximum bytes kept for one cosmetic selector.
pub const MAX_COSMETIC_SELECTOR_BYTES: usize = 1024;
/// Maximum domains attached to one rule.
pub const MAX_COSMETIC_DOMAINS: usize = 64;
/// Maximum compounds in one cosmetic selector.
pub const MAX_COSMETIC_COMPOUNDS: usize = 32;
/// Maximum bytes of one filter line.
pub const MAX_COSMETIC_RULE_BYTES: usize = 8 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
struct DomainSpec {
    host: String,
    negated: bool,
}

#[derive(Clone, Debug)]
struct CosmeticRule {
    domains: Vec<DomainSpec>,
    selector: String,
    compiled: Arc<ComplexSelector>,
}

/// Element-hiding engine with a bounded, private selector cache.
#[derive(Debug)]
pub struct CosmeticFilterEngine {
    rules: Vec<CosmeticRule>,
    selector_cache: Mutex<BTreeMap<String, Arc<ComplexSelector>>>,
    max_rules: usize,
}

impl Default for CosmeticFilterEngine {
    fn default() -> Self {
        Self::new(ResourceLimits::default().max_filter_rules)
    }
}

impl CosmeticFilterEngine {
    /// Creates an engine holding at most `max_rules` rules.
    #[must_use]
    pub fn new(max_rules: usize) -> Self {
        Self {
            rules: Vec::new(),
            selector_cache: Mutex::new(BTreeMap::new()),
            max_rules,
        }
    }

    /// Creates an engine bounded by `limits.max_filter_rules`.
    #[must_use]
    pub fn from_limits(limits: &ResourceLimits) -> Self {
        Self::new(limits.max_filter_rules)
    }

    /// Number of accepted rules.
    #[must_use]
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Parses one filter line.
    ///
    /// Returns `Ok(false)` for blank lines, comments, and unsupported
    /// filter syntax. Returns an error for a malformed selector/domain or
    /// when `max_rules` is reached.
    ///
    /// # Errors
    /// [`CssError::Parse`] for rejected syntax, [`CssError::LimitExceeded`]
    /// for the rule or domain cap.
    pub fn add_rule(&mut self, text: &str) -> Result<bool, CssError> {
        if text.len() > MAX_COSMETIC_RULE_BYTES {
            return Err(CssError::Parse("cosmetic rule too long".to_owned()));
        }
        let trimmed = text.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('!')
            || trimmed.starts_with('[')
            || trimmed.contains("#@#")
            || trimmed.contains("#?#")
            || trimmed.contains("#$#")
            || trimmed.contains("#%#")
        {
            return Ok(false);
        }
        let Some((domain_text, selector_text)) = trimmed.split_once("##") else {
            return Ok(false);
        };
        let selector = selector_text.trim();
        if selector.is_empty() || selector.len() > MAX_COSMETIC_SELECTOR_BYTES {
            return Err(CssError::Parse("cosmetic selector rejected".to_owned()));
        }
        if self.rules.len() >= self.max_rules {
            return Err(CssError::LimitExceeded {
                limit: "max_filter_rules",
                max: self.max_rules,
            });
        }
        let domains = parse_domains(domain_text)?;
        let Some(compiled) = self.compile(selector) else {
            return Err(CssError::Parse(format!(
                "invalid cosmetic selector: {selector}"
            )));
        };
        self.rules.push(CosmeticRule {
            domains,
            selector: selector.to_owned(),
            compiled,
        });
        Ok(true)
    }

    /// Parses many filter lines.
    ///
    /// Malformed individual lines are skipped; limit errors stop loading.
    ///
    /// # Errors
    /// Propagates [`CssError::LimitExceeded`].
    pub fn load_rules(&mut self, text: &str) -> Result<usize, CssError> {
        let mut added = 0usize;
        for line in text.lines() {
            match self.add_rule(line) {
                Ok(true) => added = added.saturating_add(1),
                Ok(false) => {}
                Err(error @ CssError::LimitExceeded { .. }) => return Err(error),
                Err(_) => {}
            }
        }
        Ok(added)
    }

    fn compile(&self, selector: &str) -> Option<Arc<ComplexSelector>> {
        if let Ok(cache) = self.selector_cache.lock() {
            if let Some(found) = cache.get(selector) {
                return Some(Arc::clone(found));
            }
        }
        let complex = parse_complex(selector)?;
        if complex.compound_count() > MAX_COSMETIC_COMPOUNDS || is_never_matching(&complex) {
            return None;
        }
        let complex = Arc::new(complex);
        if let Ok(mut cache) = self.selector_cache.lock() {
            if cache.len() < self.max_rules {
                cache.insert(selector.to_owned(), Arc::clone(&complex));
            }
        }
        Some(complex)
    }

    /// Returns true when a rule hides `element`.
    ///
    /// `ancestors` is ordered root..parent, as expected by
    /// [`crate::selector::matches_complex`].
    #[must_use]
    pub fn hides(
        &self,
        url: &Url,
        element: &ElementSignature,
        ancestors: &[ElementSignature],
    ) -> bool {
        let host = url.host_str().unwrap_or_default();
        self.rules.iter().any(|rule| {
            domains_match(&rule.domains, host)
                && matches_complex(&rule.compiled, element, ancestors)
        })
    }

    /// Selector texts of matching rules, in rule order.
    #[must_use]
    pub fn matching_selectors(
        &self,
        url: &Url,
        element: &ElementSignature,
        ancestors: &[ElementSignature],
    ) -> Vec<&str> {
        let host = url.host_str().unwrap_or_default();
        self.rules
            .iter()
            .filter(|rule| {
                domains_match(&rule.domains, host)
                    && matches_complex(&rule.compiled, element, ancestors)
            })
            .map(|rule| rule.selector.as_str())
            .collect()
    }
}

fn parse_domains(text: &str) -> Result<Vec<DomainSpec>, CssError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut domains = Vec::new();
    for part in trimmed.split(',') {
        if domains.len() >= MAX_COSMETIC_DOMAINS {
            return Err(CssError::LimitExceeded {
                limit: "max_cosmetic_domains",
                max: MAX_COSMETIC_DOMAINS,
            });
        }
        let part = part.trim();
        if part.is_empty() {
            return Err(CssError::Parse("empty cosmetic domain".to_owned()));
        }
        let (negated, raw) = match part.strip_prefix('~') {
            Some(rest) => (true, rest.trim()),
            None => (false, part),
        };
        let Some(host) = normalize_domain(raw) else {
            return Err(CssError::Parse(format!("invalid cosmetic domain: {raw}")));
        };
        domains.push(DomainSpec { host, negated });
    }
    Ok(domains)
}

fn domains_match(domains: &[DomainSpec], host: &str) -> bool {
    if domains.is_empty() {
        return true;
    }
    let mut has_positive = false;
    let mut positive_match = false;
    for domain in domains {
        let matched = host_matches(host, &domain.host);
        if domain.negated {
            if matched {
                return false;
            }
        } else {
            has_positive = true;
            if matched {
                positive_match = true;
            }
        }
    }
    !has_positive || positive_match
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Option<Url> {
        Url::parse(text).ok()
    }

    fn element(classes: &[&str]) -> ElementSignature {
        ElementSignature {
            tag: "div".to_owned(),
            classes: classes.iter().map(|class| (*class).to_owned()).collect(),
            ..ElementSignature::default()
        }
    }

    fn added(engine: &mut CosmeticFilterEngine, rule: &str) -> bool {
        matches!(engine.add_rule(rule), Ok(true))
    }

    #[test]
    fn domain_rule_hides_on_domain_and_subdomains() {
        let mut engine = CosmeticFilterEngine::new(10);
        assert!(added(&mut engine, "example.com##.ads-banner"));
        let ad = element(&["ads-banner"]);
        let Some(page) = url("https://example.com/") else {
            return;
        };
        let Some(sub) = url("https://news.example.com/") else {
            return;
        };
        let Some(other) = url("https://badexample.com/") else {
            return;
        };
        assert!(engine.hides(&page, &ad, &[]));
        assert!(engine.hides(&sub, &ad, &[]));
        assert!(!engine.hides(&other, &ad, &[]));
    }

    #[test]
    fn global_and_negated_domains() {
        let mut engine = CosmeticFilterEngine::new(10);
        assert!(added(&mut engine, "##.ad"));
        assert!(added(&mut engine, "example.com,~shop.example.com##.promo"));
        let ad = element(&["ad"]);
        let promo = element(&["promo"]);
        let Some(any) = url("https://other.test/") else {
            return;
        };
        assert!(engine.hides(&any, &ad, &[]));

        let Some(shop) = url("https://shop.example.com/") else {
            return;
        };
        let Some(main) = url("https://example.com/") else {
            return;
        };
        assert!(!engine.hides(&shop, &promo, &[]));
        assert!(engine.hides(&main, &promo, &[]));
    }

    #[test]
    fn descendent_selector_uses_ancestors() {
        let mut engine = CosmeticFilterEngine::new(10);
        assert!(added(&mut engine, "example.com##section .banner"));
        let Some(page) = url("https://example.com/") else {
            return;
        };
        let section = ElementSignature {
            tag: "section".to_owned(),
            ..ElementSignature::default()
        };
        let banner = element(&["banner"]);
        assert!(engine.hides(&page, &banner, &[section]));
        assert!(!engine.hides(&page, &banner, &[]));
    }

    #[test]
    fn malformed_and_extreme_rules_are_rejected() {
        let mut engine = CosmeticFilterEngine::new(10);
        assert!(matches!(
            engine.add_rule("example.com##"),
            Err(CssError::Parse(_))
        ));
        assert!(matches!(engine.add_rule("##.ad"), Ok(true)));
        assert!(matches!(
            engine.add_rule("example.com##a + b"),
            Err(CssError::Parse(_))
        ));
        assert!(matches!(
            engine.add_rule("example.com##a::before"),
            Err(CssError::Parse(_))
        ));
        assert!(matches!(engine.add_rule("example.com#@#.ad"), Ok(false)));
        assert!(matches!(engine.add_rule("! comment"), Ok(false)));
        let long_selector = "a".repeat(MAX_COSMETIC_SELECTOR_BYTES + 1);
        assert!(matches!(
            engine.add_rule(&format!("example.com##{long_selector}")),
            Err(CssError::Parse(_))
        ));
        let deep_selector = "a ".repeat(MAX_COSMETIC_COMPOUNDS + 1) + "b";
        assert!(matches!(
            engine.add_rule(&format!("example.com##{deep_selector}")),
            Err(CssError::Parse(_))
        ));
    }

    #[test]
    fn rule_limit_enforced() {
        let mut engine = CosmeticFilterEngine::new(1);
        assert!(added(&mut engine, "a.test##.one"));
        assert!(matches!(
            engine.add_rule("b.test##.two"),
            Err(CssError::LimitExceeded {
                limit: "max_filter_rules",
                max: 1
            })
        ));
    }

    #[test]
    fn selector_cache_is_separate_and_reused() {
        let mut engine = CosmeticFilterEngine::new(10);
        assert!(added(&mut engine, "a.test##.one"));
        assert!(added(&mut engine, "b.test##.one"));
        let cached = match engine.selector_cache.lock() {
            Ok(cache) => cache.contains_key(".one"),
            Err(_) => false,
        };
        assert!(cached);
        assert_eq!(engine.rule_count(), 2);
    }

    #[test]
    fn hostile_lines_do_not_panic() {
        let mut engine = CosmeticFilterEngine::new(5);
        let long = "a".repeat(MAX_COSMETIC_RULE_BYTES + 1);
        let lines = [
            "",
            "##",
            "###",
            "a##b##c",
            "a, ,b##.x",
            "~##.x",
            "example.com##[",
            "example.com##:",
            long.as_str(),
        ];
        for line in lines {
            let _ = engine.add_rule(line);
        }
        let _ = engine.load_rules("a##.x\nb##.y\n");
    }
}
