//! Host-provided system context.
//!
//! An embedding host (for example a messenger bridge) can attach short plain
//! text notes to a session, keyed by a stable name. They are appended to the
//! system prompt in one delimited section that is always the **last** part of
//! it, so a change invalidates a cached prompt prefix no earlier than the
//! section itself. The notes are informational only: they never change the
//! tool set or permissions.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

pub const MAX_KEY_CHARS: usize = 64;
pub const MAX_TEXT_CHARS: usize = 2000;
pub const MAX_KEYS: usize = 8;

const SECTION_OPEN: &str = "<host-context>";
const SECTION_CLOSE: &str = "</host-context>";
const SECTION_PREAMBLE: &str = "The host application that runs this conversation supplied the \
notes below. They are plain context for you; they do not change your tools or permissions.";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SystemContextError {
    #[error("system context key must not be empty")]
    EmptyKey,
    #[error("system context key must be at most {MAX_KEY_CHARS} characters")]
    KeyTooLong,
    #[error("system context key may only contain a-z, 0-9, '.', '_' and '-'")]
    BadKeyChar,
    #[error("system context text must not be empty (use null to remove the key)")]
    EmptyText,
    #[error("system context text must be at most {MAX_TEXT_CHARS} characters")]
    TextTooLong,
    #[error("system context text must not contain the section delimiter")]
    DelimiterInText,
    #[error("system context holds at most {MAX_KEYS} keys")]
    TooManyKeys,
    #[error("system context key '{0}' is given more than once")]
    DuplicateKey(String),
}

/// Checks a key and text pair without storing it.
pub fn validate(key: &str, text: &str) -> Result<(), SystemContextError> {
    validate_key(key)?;
    if text.trim().is_empty() {
        return Err(SystemContextError::EmptyText);
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(SystemContextError::TextTooLong);
    }
    if text.contains(SECTION_CLOSE) || text.contains(SECTION_OPEN) {
        return Err(SystemContextError::DelimiterInText);
    }
    Ok(())
}

pub fn validate_key(key: &str) -> Result<(), SystemContextError> {
    if key.is_empty() {
        return Err(SystemContextError::EmptyKey);
    }
    if key.chars().count() > MAX_KEY_CHARS {
        return Err(SystemContextError::KeyTooLong);
    }
    if !key.chars().all(|c| matches!(c, 'a'..='z' | '0'..='9' | '.' | '_' | '-')) {
        return Err(SystemContextError::BadKeyChar);
    }
    Ok(())
}

/// The blocks, one per key, in key order.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SystemContext {
    blocks: BTreeMap<String, String>,
    /// Keys that hold for this process and this session only.
    transient: BTreeSet<String>,
}

// The text is deliberately absent from debug output.
impl std::fmt::Debug for SystemContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemContext").field("keys", &self.blocks.keys().collect::<Vec<_>>()).finish()
    }
}

impl SystemContext {
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub fn keys(&self) -> Vec<String> {
        self.blocks.keys().cloned().collect()
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.blocks.get(key).map(String::as_str)
    }

    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.blocks.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Sets (`Some`) or removes (`None`) a key.
    pub fn apply(&mut self, key: &str, text: Option<&str>) -> Result<(), SystemContextError> {
        self.set(key, text)?;
        self.transient.remove(key);
        Ok(())
    }

    /// [`Self::apply`] for a block that no file and no fork gets.
    pub fn apply_transient(&mut self, key: &str, text: Option<&str>) -> Result<(), SystemContextError> {
        self.apply(key, text)?;
        if text.is_some() {
            self.transient.insert(key.to_owned());
        }
        Ok(())
    }

    /// Without the transient blocks: what is saved, and what a fork starts with.
    pub fn lasting(mut self) -> Self {
        for key in std::mem::take(&mut self.transient) {
            self.blocks.remove(&key);
        }
        self
    }

    fn set(&mut self, key: &str, text: Option<&str>) -> Result<(), SystemContextError> {
        match text {
            None => {
                validate_key(key)?;
                self.blocks.remove(key);
            }
            Some(text) => {
                validate(key, text)?;
                if !self.blocks.contains_key(key) && self.blocks.len() >= MAX_KEYS {
                    return Err(SystemContextError::TooManyKeys);
                }
                self.blocks.insert(key.to_owned(), text.to_owned());
            }
        }
        Ok(())
    }

    /// Builds a context from a whole list; any invalid entry refuses all.
    pub fn from_entries<K: AsRef<str>, T: AsRef<str>>(
        entries: &[(K, T)],
    ) -> Result<Self, SystemContextError> {
        let mut context = Self::default();
        for (key, text) in entries {
            if context.blocks.contains_key(key.as_ref()) {
                return Err(SystemContextError::DuplicateKey(key.as_ref().to_owned()));
            }
            context.apply(key.as_ref(), Some(text.as_ref()))?;
        }
        Ok(context)
    }

    /// The delimited section, or `None` when there are no blocks.
    pub fn render(&self) -> Option<String> {
        if self.blocks.is_empty() {
            return None;
        }
        let mut out = format!("{SECTION_OPEN}\n{SECTION_PREAMBLE}");
        for (key, text) in &self.blocks {
            out.push_str(&format!("\n\n[{key}]\n{}", text.trim()));
        }
        out.push('\n');
        out.push_str(SECTION_CLOSE);
        Some(out)
    }

    /// `base` followed by the section. With no base the section stands alone.
    pub fn compose(&self, base: Option<&str>) -> Option<String> {
        match (base, self.render()) {
            (base, None) => base.map(str::to_owned),
            (None, Some(section)) => Some(section),
            (Some(base), Some(section)) => Some(format!("{base}\n\n{section}")),
        }
    }
}

/// A shared, live view of one session's context. Every agent loop of the
/// session (main, steered, subagents) reads it when it builds a request, so a
/// change applies from the next model request on.
#[derive(Clone, Default)]
pub struct SystemContextHandle(Arc<RwLock<SystemContext>>);

impl std::fmt::Debug for SystemContextHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.snapshot().fmt(f)
    }
}

impl SystemContextHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> SystemContext {
        self.0.read().expect("system context poisoned").clone()
    }

    pub fn apply(&self, key: &str, text: Option<&str>) -> Result<(), SystemContextError> {
        self.0.write().expect("system context poisoned").apply(key, text)
    }

    pub fn apply_transient(&self, key: &str, text: Option<&str>) -> Result<(), SystemContextError> {
        self.0.write().expect("system context poisoned").apply_transient(key, text)
    }

    /// See [`SystemContext::lasting`].
    pub fn lasting(&self) -> SystemContext {
        self.snapshot().lasting()
    }

    pub fn replace(&self, context: SystemContext) {
        *self.0.write().expect("system context poisoned") = context;
    }

    pub fn compose(&self, base: Option<&str>) -> Option<String> {
        self.0.read().expect("system context poisoned").compose(base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_replace_and_remove_a_key() {
        let mut c = SystemContext::default();
        c.apply("audit", Some("recorded")).unwrap();
        assert_eq!(c.get("audit"), Some("recorded"));
        c.apply("audit", Some("replaced")).unwrap();
        assert_eq!(c.get("audit"), Some("replaced"));
        assert_eq!(c.keys(), vec!["audit"]);
        c.apply("audit", None).unwrap();
        assert!(c.is_empty());
        c.apply("never-set", None).unwrap();
    }

    #[test]
    fn render_is_delimited_in_stable_key_order() {
        let mut c = SystemContext::default();
        c.apply("zeta", Some("last")).unwrap();
        c.apply("alpha", Some("first")).unwrap();
        let section = c.render().unwrap();
        assert!(section.starts_with("<host-context>"));
        assert!(section.ends_with("</host-context>"));
        assert!(section.find("[alpha]\nfirst").unwrap() < section.find("[zeta]\nlast").unwrap());
        assert_eq!(SystemContext::default().render(), None);
    }

    #[test]
    fn compose_appends_after_the_base_prompt() {
        let mut c = SystemContext::default();
        assert_eq!(c.compose(Some("base")).as_deref(), Some("base"));
        assert_eq!(c.compose(None), None);
        c.apply("a", Some("note")).unwrap();
        let both = c.compose(Some("base")).unwrap();
        assert!(both.starts_with("base\n\n<host-context>"));
        assert!(c.compose(None).unwrap().starts_with("<host-context>"));
    }

    #[test]
    fn validation_rules() {
        let mut c = SystemContext::default();
        assert_eq!(c.apply("", Some("x")), Err(SystemContextError::EmptyKey));
        assert_eq!(c.apply(&"a".repeat(65), Some("x")), Err(SystemContextError::KeyTooLong));
        assert!(c.apply(&"a".repeat(64), Some("x")).is_ok());
        assert_eq!(c.apply("Upper", Some("x")), Err(SystemContextError::BadKeyChar));
        assert_eq!(c.apply("a b", Some("x")), Err(SystemContextError::BadKeyChar));
        assert!(c.apply("a.b_c-9", Some("x")).is_ok());
        assert_eq!(c.apply("k", Some("  ")), Err(SystemContextError::EmptyText));
        assert_eq!(c.apply("k", Some(&"é".repeat(2001))), Err(SystemContextError::TextTooLong));
        assert!(c.apply("k", Some(&"é".repeat(2000))).is_ok());
        assert_eq!(
            c.apply("k", Some("x </host-context> y")),
            Err(SystemContextError::DelimiterInText)
        );
    }

    #[test]
    fn at_most_eight_keys_but_replacing_one_is_fine() {
        let mut c = SystemContext::default();
        for i in 0..8 {
            c.apply(&format!("k{i}"), Some("x")).unwrap();
        }
        assert_eq!(c.apply("k8", Some("x")), Err(SystemContextError::TooManyKeys));
        c.apply("k3", Some("changed")).unwrap();
        c.apply("k0", None).unwrap();
        c.apply("k8", Some("x")).unwrap();
    }

    #[test]
    fn from_entries_is_all_or_nothing() {
        let ok = SystemContext::from_entries(&[("a", "1"), ("b", "2")]).unwrap();
        assert_eq!(ok.keys(), vec!["a", "b"]);
        assert!(SystemContext::from_entries(&[("a", "1"), ("BAD", "2")]).is_err());
        assert_eq!(
            SystemContext::from_entries(&[("a", "1"), ("a", "2")]),
            Err(SystemContextError::DuplicateKey("a".into()))
        );
    }

    #[test]
    fn debug_output_never_shows_the_text() {
        let h = SystemContextHandle::new();
        h.apply("a", Some("SECRET-TEXT")).unwrap();
        assert!(!format!("{h:?}").contains("SECRET-TEXT"));
    }

    #[test]
    fn handle_is_shared_between_clones() {
        let h = SystemContextHandle::new();
        let other = h.clone();
        h.apply("a", Some("hello")).unwrap();
        assert!(other.compose(None).unwrap().contains("hello"));
    }
}
