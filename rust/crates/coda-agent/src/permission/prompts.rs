//! Permission prompt chain: the layered decision logic.
//!
//! The chain is assembled outermost-first. Each layer either makes a final
//! decision or delegates to the next layer inward. With no inner prompt
//! (headless), any `Ask` from a mode or classifier becomes a denial.
//!
//! Composition order (outermost → innermost):
//! 1. `DenyRulesPrompt` — the person's deny rules, before everything else.
//! 2. `LiveBypassClassifierPermissionPrompt` — routes to classifier in bypass
//!    mode, otherwise falls through to `ModePermissionPrompt`.
//! 3. `ModePermissionPrompt` — translates mode to allow/deny/ask; headless
//!    if inner is `None`.
//! 4. `AllowRulesPrompt` — the person's allow rules, where a question would come.
//! 5. Interactive inner prompt (TUI/user) — `None` in headless runs.

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::permission::{
    OwnWork, PermissionDecision, PermissionMode, PermissionModeState, PermissionPrompt,
    ToolActionClassifier, ToolActionVerdict,
};
use crate::permission::policy;
use crate::permission::rules::{PermissionRuleStore, Refused};
use crate::tool::Tool;

// ── ModePermissionPrompt ─────────────────────────────────────────────────────

/// Applies the current mode via `PermissionPolicy`, delegating to the inner
/// prompt only when the decision is `Ask`. With no inner prompt (headless), an
/// `Ask` becomes deny — keeping the fail-closed guarantee.
pub struct ModePermissionPrompt {
    state: Arc<PermissionModeState>,
    inner: Option<Arc<dyn PermissionPrompt>>,
}

impl ModePermissionPrompt {
    pub fn new(mode: PermissionMode, inner: Option<Arc<dyn PermissionPrompt>>) -> Self {
        Self { state: Arc::new(PermissionModeState::new(mode)), inner }
    }

    pub fn new_with_state(
        state: Arc<PermissionModeState>,
        inner: Option<Arc<dyn PermissionPrompt>>,
    ) -> Self {
        Self { state, inner }
    }

    pub fn current_mode(&self) -> PermissionMode {
        self.state.get()
    }
}

#[async_trait]
impl PermissionPrompt for ModePermissionPrompt {
    async fn request(
        &self,
        tool: &dyn Tool,
        input_preview: &str,
        cancel: CancellationToken,
    ) -> bool {
        match policy::decide(self.state.get(), tool) {
            PermissionDecision::Allow => true,
            PermissionDecision::Deny => false,
            PermissionDecision::Ask => match &self.inner {
                Some(inner) => inner.request(tool, input_preview, cancel).await,
                // Headless: no one to ask → deny for safety.
                None => false,
            },
        }
    }
}

// ── DenyRulesPrompt ──────────────────────────────────────────────────────────

/// A call that a deny rule refused.
pub struct Refusal<'a> {
    pub tool_name: &'a str,
    pub input_json: &'a str,
    pub rule: &'a str,
    /// What of a command line the rule matched, when it has a pattern.
    pub part: Option<&'a str>,
}

/// The deny rules, before everything else.
pub struct DenyRulesPrompt {
    rules: Arc<PermissionRuleStore>,
    tell: Box<dyn Fn(&Refusal<'_>) + Send + Sync>,
    inner: Arc<dyn PermissionPrompt>,
}

impl DenyRulesPrompt {
    /// `tell` hears of each refusal.
    pub fn new(
        rules: Arc<PermissionRuleStore>,
        tell: impl Fn(&Refusal<'_>) + Send + Sync + 'static,
        inner: Arc<dyn PermissionPrompt>,
    ) -> Self {
        Self { rules, tell: Box::new(tell), inner }
    }
}

#[async_trait]
impl PermissionPrompt for DenyRulesPrompt {
    fn refusal(&self, tool: &dyn Tool, input_json: &str) -> Option<String> {
        let Refused { rule, part } = self.rules.refused_by(tool.name(), input_json)?;
        (self.tell)(&Refusal { tool_name: tool.name(), input_json, rule: &rule, part: part.as_deref() });
        Some(format!(
            "Permission denied by a rule of the settings (permissions.deny): {rule}. It holds for the whole session, \
             and no approval can lift it. Do not do the same in another way. Go on without it, or say what you could \
             not do."
        ))
    }

    async fn request(&self, tool: &dyn Tool, input_preview: &str, cancel: CancellationToken) -> bool {
        self.inner.request(tool, input_preview, cancel).await
    }
}

// ── AllowRulesPrompt ─────────────────────────────────────────────────────────

/// The allow rules for one run. They count as long as it is the person's own work.
#[derive(Clone)]
pub struct AllowRules {
    rules: Arc<PermissionRuleStore>,
    work: OwnWork,
}

impl AllowRules {
    pub fn new(rules: Arc<PermissionRuleStore>, work: OwnWork) -> Self {
        Self { rules, work }
    }

    fn allow(&self, tool_name: &str, input_json: &str) -> bool {
        self.work.is_own() && self.rules.allows(tool_name, input_json)
    }
}

/// Answers a question that an allow rule covers. It belongs directly before the prompt that asks, so
/// that the mode has decided by then.
pub struct AllowRulesPrompt {
    rules: AllowRules,
    inner: Arc<dyn PermissionPrompt>,
}

impl AllowRulesPrompt {
    pub fn new(rules: AllowRules, inner: Arc<dyn PermissionPrompt>) -> Self {
        Self { rules, inner }
    }
}

#[async_trait]
impl PermissionPrompt for AllowRulesPrompt {
    async fn request(&self, tool: &dyn Tool, input_preview: &str, cancel: CancellationToken) -> bool {
        self.rules.allow(tool.name(), input_preview) || self.inner.request(tool, input_preview, cancel).await
    }
}

/// The same for a run that asks a classifier instead of a person.
pub struct AllowRulesClassifier {
    rules: AllowRules,
    inner: Arc<dyn ToolActionClassifier>,
}

impl AllowRulesClassifier {
    pub fn new(rules: AllowRules, inner: Arc<dyn ToolActionClassifier>) -> Self {
        Self { rules, inner }
    }
}

#[async_trait]
impl ToolActionClassifier for AllowRulesClassifier {
    async fn classify(&self, tool_name: &str, input: &str, cancel: CancellationToken) -> ToolActionVerdict {
        if self.rules.allow(tool_name, input) {
            return ToolActionVerdict::allow();
        }
        self.inner.classify(tool_name, input, cancel).await
    }
}

// ── ClassifierPermissionPrompt ───────────────────────────────────────────────

/// Classifies each action via the LLM safety classifier. Safe actions allow
/// automatically; risky ones escalate to the inner prompt (or deny headless).
pub struct ClassifierPermissionPrompt {
    classifier: Arc<dyn ToolActionClassifier>,
    inner: Option<Arc<dyn PermissionPrompt>>,
}

impl ClassifierPermissionPrompt {
    pub fn new(
        classifier: Arc<dyn ToolActionClassifier>,
        inner: Option<Arc<dyn PermissionPrompt>>,
    ) -> Self {
        Self { classifier, inner }
    }
}

#[async_trait]
impl PermissionPrompt for ClassifierPermissionPrompt {
    async fn request(
        &self,
        tool: &dyn Tool,
        input_preview: &str,
        cancel: CancellationToken,
    ) -> bool {
        let verdict = self.classifier.classify(tool.name(), input_preview, cancel.clone()).await;
        match verdict.decision {
            PermissionDecision::Allow => true,
            PermissionDecision::Deny => false,
            PermissionDecision::Ask => match &self.inner {
                Some(inner) => inner.request(tool, input_preview, cancel).await,
                None => false,
            },
        }
    }
}

// ── LiveBypassClassifierPermissionPrompt ─────────────────────────────────────

/// Dispatches per request based on the live mode.
///
/// - `BypassPermissions` → route to `ClassifierPermissionPrompt` (auto-allow
///   safe, confirm risky).
/// - Any other mode → route to `ModePermissionPrompt` (mode policy + inner).
///
/// The mode is re-read on **every** request so a mid-run switch from
/// `Default → Bypass` is reflected immediately on the very next call.
pub struct LiveBypassClassifierPermissionPrompt {
    state: Arc<PermissionModeState>,
    bypass_prompt: ClassifierPermissionPrompt,
    mode_prompt: ModePermissionPrompt,
}

impl LiveBypassClassifierPermissionPrompt {
    pub fn new(
        state: Arc<PermissionModeState>,
        classifier: Arc<dyn ToolActionClassifier>,
        inner: Option<Arc<dyn PermissionPrompt>>,
    ) -> Self {
        Self {
            bypass_prompt: ClassifierPermissionPrompt::new(
                Arc::clone(&classifier),
                inner.clone(),
            ),
            mode_prompt: ModePermissionPrompt::new_with_state(Arc::clone(&state), inner),
            state,
        }
    }

    pub fn current_mode(&self) -> PermissionMode {
        self.state.get()
    }
}

#[async_trait]
impl PermissionPrompt for LiveBypassClassifierPermissionPrompt {
    async fn request(
        &self,
        tool: &dyn Tool,
        input_preview: &str,
        cancel: CancellationToken,
    ) -> bool {
        if self.state.get() == PermissionMode::BypassPermissions {
            self.bypass_prompt.request(tool, input_preview, cancel).await
        } else {
            self.mode_prompt.request(tool, input_preview, cancel).await
        }
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::permission::{PermissionMode::*, ToolActionVerdict};
    use crate::permission::rules::PermissionRule;
    use crate::tool::{ToolContext, ToolOutcome, ToolResult};

    // ── Shared test helpers ──────────────────────────────────────────────────

    struct MockTool {
        name: &'static str,
        read_only: bool,
    }

    #[async_trait]
    impl crate::tool::Tool for MockTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            ""
        }
        fn input_schema_json(&self) -> &str {
            "{}"
        }
        fn is_read_only(&self) -> bool {
            self.read_only
        }
        async fn execute(
            &self,
            _: &serde_json::Value,
            _: &ToolContext,
            _: CancellationToken,
        ) -> ToolOutcome {
            ToolResult::ok("")
        }
    }

    fn mutating(name: &'static str) -> MockTool {
        MockTool { name, read_only: false }
    }

    fn read_only(name: &'static str) -> MockTool {
        MockTool { name, read_only: true }
    }

    /// A prompt that panics if it is ever called; used to verify inner is not consulted.
    struct PanicPrompt;

    #[async_trait]
    impl PermissionPrompt for PanicPrompt {
        async fn request(&self, _: &dyn Tool, _: &str, _: CancellationToken) -> bool {
            panic!("inner prompt must not be consulted");
        }
    }

    /// A prompt that always returns a fixed value.
    struct ConstPrompt(bool);

    #[async_trait]
    impl PermissionPrompt for ConstPrompt {
        async fn request(&self, _: &dyn Tool, _: &str, _: CancellationToken) -> bool {
            self.0
        }
    }

    /// A classifier that records whether it was called and returns a fixed verdict.
    struct TrackingClassifier {
        called: AtomicBool,
        verdict: ToolActionVerdict,
    }

    impl TrackingClassifier {
        fn new(verdict: ToolActionVerdict) -> Self {
            Self { called: AtomicBool::new(false), verdict }
        }
        fn was_called(&self) -> bool {
            self.called.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ToolActionClassifier for TrackingClassifier {
        async fn classify(
            &self,
            _: &str,
            _: &str,
            _: CancellationToken,
        ) -> ToolActionVerdict {
            self.called.store(true, Ordering::SeqCst);
            self.verdict.clone()
        }
    }

    // ── ModePermissionPrompt tests ───────────────────────────────────────────

    // Spec §8 item 9: read-only tools never reach the inner prompt.
    #[tokio::test]
    async fn read_only_tool_bypasses_inner_prompt() {
        let inner = Arc::new(PanicPrompt);
        let prompt = ModePermissionPrompt::new(Default, Some(inner));
        // read_only = true → PermissionPolicy returns Allow → inner never called.
        assert!(prompt.request(&read_only("read_file"), "{}", CancellationToken::new()).await);
    }

    // Spec §8 item 14: headless Ask → deny.
    #[tokio::test]
    async fn headless_ask_becomes_deny() {
        // Default mode → Ask for mutating tools → no inner → deny.
        let prompt = ModePermissionPrompt::new(Default, None);
        assert!(!prompt.request(&mutating("run_command"), "{}", CancellationToken::new()).await);
    }

    #[tokio::test]
    async fn bypass_mode_allows_without_inner() {
        let prompt = ModePermissionPrompt::new(BypassPermissions, None);
        assert!(prompt.request(&mutating("anything"), "{}", CancellationToken::new()).await);
    }

    #[tokio::test]
    async fn plan_mode_denies_without_inner() {
        let prompt = ModePermissionPrompt::new(Plan, None);
        assert!(!prompt.request(&mutating("edit_file"), "{}", CancellationToken::new()).await);
    }

    #[tokio::test]
    async fn ask_delegates_to_inner_when_present() {
        let inner = Arc::new(ConstPrompt(true));
        let prompt = ModePermissionPrompt::new(Default, Some(inner));
        // Default → Ask → inner returns true.
        assert!(prompt.request(&mutating("run_cmd"), "{}", CancellationToken::new()).await);
    }

    // ── Rules ────────────────────────────────────────────────────────────────

    fn store(allow: &[&str], deny: &[&str]) -> Arc<PermissionRuleStore> {
        let rules = |texts: &[&str]| texts.iter().map(|text| PermissionRule::parse(text).unwrap()).collect::<Vec<_>>();
        Arc::new(PermissionRuleStore::new(rules(allow), rules(deny)))
    }

    #[test]
    fn a_deny_rule_refuses_also_what_only_reads_and_tells_it_once() {
        let told = Arc::new(std::sync::Mutex::new(Vec::new()));
        let hears = Arc::clone(&told);
        let tell = move |refusal: &Refusal<'_>| {
            hears.lock().unwrap().push(format!("{} {} {}", refusal.tool_name, refusal.input_json, refusal.rule));
        };
        let prompt = DenyRulesPrompt::new(store(&["web_*"], &["web_*"]), tell, Arc::new(PanicPrompt));
        let refusal = prompt.refusal(&read_only("web_fetch"), "{}").expect("refused");
        for part in ["Permission denied", "web_*", "whole session"] {
            assert!(refusal.contains(part), "{refusal}");
        }
        assert_eq!(prompt.refusal(&mutating("write_file"), "{}"), None);
        assert_eq!(*told.lock().unwrap(), ["web_fetch {} web_*"]);
    }

    #[tokio::test]
    async fn an_allow_rule_answers_only_where_a_question_would_come() {
        for (mode, tool, is_own, runs) in [
            (Default, "deploy", true, true),
            (AcceptEdits, "deploy", true, true),
            (Plan, "deploy", true, false),
            (Default, "other", true, false),
            (Default, "deploy", false, false),
        ] {
            let work = if is_own { OwnWork::of_the_person() } else { OwnWork::default() };
            let allow = AllowRules::new(store(&["deploy"], &[]), work);
            let asks = AllowRulesPrompt::new(allow, Arc::new(ConstPrompt(false)));
            let prompt = ModePermissionPrompt::new(mode, Some(Arc::new(asks)));
            let allowed = prompt.request(&mutating(tool), "{}", CancellationToken::new()).await;
            assert_eq!(allowed, runs, "{mode:?} {tool} {is_own}");
        }
    }

    #[tokio::test]
    async fn an_allow_rule_comes_before_the_classifier() {
        let unsure = ToolActionVerdict { decision: PermissionDecision::Ask, reason: None };
        let inner = Arc::new(TrackingClassifier::new(unsure));
        let allow = AllowRules::new(store(&["deploy"], &[]), OwnWork::of_the_person());
        let classifier = AllowRulesClassifier::new(allow, Arc::clone(&inner) as Arc<dyn ToolActionClassifier>);
        let verdict = classifier.classify("deploy", "{}", CancellationToken::new()).await;
        assert_eq!(verdict.decision, PermissionDecision::Allow);
        assert!(!inner.was_called());
        let verdict = classifier.classify("other", "{}", CancellationToken::new()).await;
        assert_eq!(verdict.decision, PermissionDecision::Ask);
    }

    // ── ClassifierPermissionPrompt tests ─────────────────────────────────────

    #[tokio::test]
    async fn classifier_allow_permits_without_inner() {
        let classifier = Arc::new(TrackingClassifier::new(ToolActionVerdict::allow()));
        let prompt = ClassifierPermissionPrompt::new(classifier, None);
        assert!(prompt.request(&mutating("tool"), "{}", CancellationToken::new()).await);
    }

    // Spec §8 item 14: classifier Ask + headless → deny.
    #[tokio::test]
    async fn classifier_ask_headless_denies() {
        let classifier = Arc::new(TrackingClassifier::new(
            ToolActionVerdict::ask("risky"),
        ));
        let prompt = ClassifierPermissionPrompt::new(classifier, None);
        assert!(!prompt.request(&mutating("tool"), "{}", CancellationToken::new()).await);
    }

    #[tokio::test]
    async fn classifier_ask_with_inner_delegates() {
        let classifier = Arc::new(TrackingClassifier::new(
            ToolActionVerdict::ask("needs confirm"),
        ));
        let inner = Arc::new(ConstPrompt(true));
        let prompt = ClassifierPermissionPrompt::new(classifier, Some(inner));
        assert!(prompt.request(&mutating("tool"), "{}", CancellationToken::new()).await);
    }

    // ── LiveBypassClassifierPermissionPrompt tests ───────────────────────────

    // Spec §8 item 16: switching mode routes the next decision through classifier.
    #[tokio::test]
    async fn default_mode_does_not_call_classifier() {
        let state = Arc::new(PermissionModeState::new(Default));
        let classifier = Arc::new(TrackingClassifier::new(ToolActionVerdict::allow()));
        let prompt = LiveBypassClassifierPermissionPrompt::new(
            Arc::clone(&state),
            classifier.clone() as Arc<dyn ToolActionClassifier>,
            None,
        );
        // Default mode → ModePermissionPrompt (Ask → headless → deny). Classifier not called.
        let _ = prompt.request(&mutating("cmd"), "{}", CancellationToken::new()).await;
        assert!(!classifier.was_called(), "classifier must not be called outside bypass mode");
    }

    #[tokio::test]
    async fn bypass_mode_routes_through_classifier() {
        let state = Arc::new(PermissionModeState::new(BypassPermissions));
        let classifier = Arc::new(TrackingClassifier::new(ToolActionVerdict::allow()));
        let prompt = LiveBypassClassifierPermissionPrompt::new(
            Arc::clone(&state),
            classifier.clone() as Arc<dyn ToolActionClassifier>,
            None,
        );
        let _ = prompt.request(&mutating("cmd"), "{}", CancellationToken::new()).await;
        assert!(classifier.was_called());
    }

    #[tokio::test]
    async fn live_mode_switch_from_default_to_bypass_calls_classifier_on_next_request() {
        let state = Arc::new(PermissionModeState::new(Default));
        let classifier = Arc::new(TrackingClassifier::new(ToolActionVerdict::allow()));
        let prompt = LiveBypassClassifierPermissionPrompt::new(
            Arc::clone(&state),
            classifier.clone() as Arc<dyn ToolActionClassifier>,
            None,
        );

        // First request in Default mode: classifier NOT called.
        let _ = prompt.request(&mutating("cmd"), "{}", CancellationToken::new()).await;
        assert!(!classifier.was_called());

        // Switch to Bypass.
        state.set(BypassPermissions);

        // Second request: classifier IS called.
        let _ = prompt.request(&mutating("cmd"), "{}", CancellationToken::new()).await;
        assert!(classifier.was_called());
    }
}
