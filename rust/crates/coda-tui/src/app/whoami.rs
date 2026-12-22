//! `/whoami` (alias `/account`) — the connection this session is using and the
//! account behind it.
//!
//! Two sources, never mixed: the *session's* provider and model come from what
//! the engine reported (so a `--provider` flag, a `/provider` or `/model`
//! switch shows up, and saved defaults do not), and the *account* is read from
//! this machine's profile for exactly that provider. Nothing here writes, and
//! no credential is ever formatted: the only values printed are a provider
//! label, a model id and an account name.

use coda_auth::service::{AccountResolution, ProviderIdentity, UnknownAccount};
use coda_boot::auth_cli::sanitize;

use super::App;
use crate::local::auth::Opening;

/// What `/whoami` knows about the session before the account is resolved.
#[derive(Debug, Clone)]
struct Session {
    provider: Option<String>,
    model: Option<String>,
    connected: bool,
}

/// What is known about the account.
enum Account<'a> {
    /// Resolved from this machine's profile.
    Resolved(&'a AccountResolution),
    /// The engine runs elsewhere; its credentials are not this machine's to read.
    EngineHost,
    /// There was no provider to look an account up for.
    Nothing,
}

const BOUND: usize = 120;

/// The four lines `/whoami` prints.
fn render(session: &Session, account: Account<'_>) -> String {
    let provider = match (&session.provider, session.connected) {
        (_, false) => "none (this session is disconnected)".to_owned(),
        (Some(id), true) => match ProviderIdentity::parse(id) {
            Some(identity) => identity.label().to_owned(),
            None => sanitize(id, BOUND),
        },
        (None, true) => "unknown (the engine has not reported one)".to_owned(),
    };
    let model = session.model.as_deref().map_or_else(|| "unknown".to_owned(), |m| sanitize(m, BOUND));

    let (who, signed_in) = if !session.connected {
        ("none".to_owned(), "no".to_owned())
    } else {
        match account {
            Account::Nothing => ("unknown".to_owned(), "unknown".to_owned()),
            Account::EngineHost => (
                "unknown (the engine host is another machine; its credentials are not read here)"
                    .to_owned(),
                "unknown".to_owned(),
            ),
            Account::Resolved(AccountResolution::Named(name)) => {
                (sanitize(name, BOUND), "yes".to_owned())
            }
            Account::Resolved(AccountResolution::ApiKey) => ("API key".to_owned(), "yes".to_owned()),
            Account::Resolved(AccountResolution::NotSignedIn) => (
                "none".to_owned(),
                "no (nothing is stored on this machine; /login connects an account)".to_owned(),
            ),
            Account::Resolved(AccountResolution::Unknown(why)) => (
                format!("unknown ({})", why.reason()),
                match why {
                    UnknownAccount::NoNameStored | UnknownAccount::Malformed => "yes".to_owned(),
                    UnknownAccount::Rejected => "no (/login signs in again)".to_owned(),
                    UnknownAccount::Unreachable
                    | UnknownAccount::Unreadable
                    | UnknownAccount::Unsupported => "unknown".to_owned(),
                },
            ),
        }
    };

    format!("Provider:   {provider}\nAccount:    {who}\nModel:      {model}\nSigned in:  {signed_in}")
}

impl App {
    /// `/whoami`, `/account` — read-only.
    pub(super) fn cmd_whoami(&mut self) {
        let session = Session {
            provider: self.connected_provider.clone(),
            model: self.state.model.clone(),
            connected: self.engine_connected,
        };
        // Only a local engine shares this machine's credentials; another
        // host's are neither read nor guessed at.
        if !session.connected || session.provider.is_none() {
            self.output(render(&session, Account::Nothing));
            return;
        }
        if !self.access_mode.allows_local_maintenance() {
            self.output(render(&session, Account::EngineHost));
            return;
        }
        let Some(identity) = session.provider.as_deref().and_then(ProviderIdentity::parse) else {
            self.output(render(&session, Account::Nothing));
            return;
        };
        if let Some((cached, resolution)) = &self.auth.account_cache {
            if *cached == identity {
                self.output(render(&session, Account::Resolved(resolution)));
                return;
            }
        }

        let port = self.auth_port.clone();
        self.spawn_report(async move {
            let resolution = match port.open(Opening::Degraded).await {
                Ok(service) => service.resolve_account(identity).await,
                Err(_) => AccountResolution::Unknown(UnknownAccount::Unreadable),
            };
            let text = render(&session, Account::Resolved(&resolution));
            // Only a name is worth keeping: anything else may be fixed by the
            // next call (back online, signed in elsewhere).
            let determined =
                matches!(resolution, AccountResolution::Named(_) | AccountResolution::ApiKey);
            (text, determined.then_some((identity, resolution)))
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use coda_auth::service::ProviderIdentity;
    use coda_auth::store::CredentialStore;
    use serde_json::{json, Value};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use crate::app::serve::tests::{app_with, outputs, Harness};
    use crate::local::AccessMode;

    const GITHUB_TOKEN: &str = "ghu_WHOAMISECRETDURABLE";
    const COPILOT_TOKEN: &str = "tid=WHOAMISECRETSHORTLIVED";
    const CLAUDE_TOKEN: &str = "sk-ant-oat-WHOAMISECRETACCESS";
    const CLAUDE_REFRESH: &str = "sk-ant-ort-WHOAMISECRETREFRESH";
    const API_KEY: &str = "sk-ant-api03-WHOAMISECRETKEY";
    const SECRETS: [&str; 5] = [GITHUB_TOKEN, COPILOT_TOKEN, CLAUDE_TOKEN, CLAUDE_REFRESH, API_KEY];

    fn ok(_method: &str, _params: &Value) -> Value {
        json!({ "ok": true })
    }

    /// A GitHub that answers `/user` for as long as the test runs and counts
    /// the requests it gets.
    async fn github(login: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                counted.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 8192];
                let _ = socket.read(&mut buf).await;
                let body = format!(r#"{{"login":"{login}"}}"#);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        (format!("http://127.0.0.1:{port}/copilot_internal/v2/token"), hits)
    }

    async fn dead_endpoint() -> String {
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        format!("http://127.0.0.1:{port}/copilot_internal/v2/token")
    }

    async fn seed(dir: &std::path::Path, identity: ProviderIdentity, credential: Value) {
        let storage =
            coda_auth::store::open_profile_storage(&coda_auth::store::Profile::isolated(dir))
                .expect("profile");
        storage
            .profile
            .set(&identity.store_key(), &credential.to_string())
            .await
            .expect("seeded");
    }

    async fn seed_copilot(dir: &std::path::Path) {
        seed(
            dir,
            ProviderIdentity::GithubCopilot,
            json!({
                "providerId": "github-copilot", "kind": "OAuth",
                "accessToken": COPILOT_TOKEN, "refreshToken": GITHUB_TOKEN,
            }),
        )
        .await;
    }

    async fn seed_claude(dir: &std::path::Path, email: Option<&str>) {
        let mut credential = json!({
            "providerId": "claude-ai", "kind": "OAuth",
            "accessToken": CLAUDE_TOKEN, "refreshToken": CLAUDE_REFRESH,
        });
        if let Some(email) = email {
            credential["account"] = json!({ "email_address": email });
        }
        seed(dir, ProviderIdentity::ClaudeAi, credential).await;
    }

    async fn seed_api_key(dir: &std::path::Path) {
        seed(
            dir,
            ProviderIdentity::AnthropicApiKey,
            json!({ "providerId": "anthropic-api-key", "kind": "ApiKey", "apiKey": API_KEY }),
        )
        .await;
    }

    /// A session over an isolated profile whose Copilot endpoints (when given)
    /// point at the test's GitHub.
    fn session(
        mode: AccessMode,
        dir: &std::path::Path,
        provider: Option<&str>,
        model: Option<&str>,
        token_url: Option<&str>,
    ) -> Harness {
        let mut harness = app_with(mode, ok);
        let environment = token_url
            .map(|url| vec![("GH_COPILOT_COPILOT_TOKEN_URL".to_owned(), url.to_owned())])
            .unwrap_or_default();
        harness.app.set_auth_port(crate::local::auth::AuthPort::isolated(dir, environment));
        harness.app.paths = crate::config::Paths {
            user_root: dir.to_path_buf(),
            project_root: dir.to_path_buf(),
        };
        harness.app.connected_provider = provider.map(str::to_owned);
        if let Some(model) = model {
            harness.app.state.model = Some(model.to_owned());
        }
        harness
    }

    /// Runs a command line the way the composer would and returns what it
    /// printed, waiting for the background lookup when one was started.
    async fn say(
        harness: &mut Harness,
        events: &mut tokio::sync::mpsc::UnboundedReceiver<crate::app::auth::AuthEvent>,
        line: &str,
    ) -> String {
        let before = outputs(&harness.app).len();
        harness
            .app
            .run_command(crate::commands::parse(line).expect("a command line"))
            .await;
        if outputs(&harness.app).len() == before {
            let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
                .await
                .expect("the lookup answered")
                .expect("the channel is open");
            harness.app.on_auth_event(event).await;
        }
        let all = outputs(&harness.app);
        assert_eq!(all.len(), before + 1, "exactly one answer: {all:?}");
        all.last().cloned().unwrap()
    }

    fn field<'a>(text: &'a str, label: &str) -> &'a str {
        text.lines()
            .find_map(|line| line.strip_prefix(label))
            .unwrap_or_else(|| panic!("no {label} line in {text:?}"))
            .trim()
    }

    #[tokio::test]
    async fn a_copilot_session_names_the_github_account_provider_and_model() {
        let dir = tempfile::tempdir().unwrap();
        seed_copilot(dir.path()).await;
        let (url, _) = github("yuri-opolev").await;
        let mut h = session(AccessMode::TrustedLocal, dir.path(), Some("github-copilot"), Some("gpt-5"), Some(&url));
        let mut events = h.app.auth.take_events();

        let text = say(&mut h, &mut events, "/whoami").await;

        assert_eq!(
            text,
            "Provider:   GitHub Copilot\nAccount:    yuri-opolev\nModel:      gpt-5\nSigned in:  yes"
        );
    }

    #[tokio::test]
    async fn a_claude_subscription_session_names_its_email() {
        let dir = tempfile::tempdir().unwrap();
        seed_claude(dir.path(), Some("me@example.com")).await;
        let mut h = session(AccessMode::TrustedLocal, dir.path(), Some("claude-ai"), Some("claude-opus-5"), None);
        let mut events = h.app.auth.take_events();

        let text = say(&mut h, &mut events, "/whoami").await;

        assert_eq!(field(&text, "Provider:"), "Claude.ai subscription");
        assert_eq!(field(&text, "Account:"), "me@example.com");
        assert_eq!(field(&text, "Model:"), "claude-opus-5");
        assert_eq!(field(&text, "Signed in:"), "yes");
    }

    #[tokio::test]
    async fn an_api_key_session_says_api_key_and_has_no_user_account() {
        let dir = tempfile::tempdir().unwrap();
        seed_api_key(dir.path()).await;
        let mut h = session(AccessMode::TrustedLocal, dir.path(), Some("anthropic"), Some("claude-sonnet-5"), None);
        let mut events = h.app.auth.take_events();

        let text = say(&mut h, &mut events, "/whoami").await;

        assert_eq!(field(&text, "Provider:"), "Anthropic API key");
        assert_eq!(field(&text, "Account:"), "API key");
        assert_eq!(field(&text, "Signed in:"), "yes");
    }

    #[tokio::test]
    async fn the_session_wins_over_the_saved_default_and_other_stored_logins() {
        // Saved default and a stored Copilot login both say Copilot; the
        // session was started (or switched) onto the API key.
        let dir = tempfile::tempdir().unwrap();
        seed_copilot(dir.path()).await;
        seed_api_key(dir.path()).await;
        std::fs::write(
            dir.path().join("settings.json"),
            json!({
                "defaultProvider": "github-copilot",
                "modelByProvider": { "github-copilot": "saved-copilot-model" },
            })
            .to_string(),
        )
        .unwrap();
        let (url, hits) = github("saved-default-user").await;
        let mut h = session(AccessMode::TrustedLocal, dir.path(), Some("anthropic"), Some("override-model"), Some(&url));
        let mut events = h.app.auth.take_events();

        let text = say(&mut h, &mut events, "/whoami").await;

        assert_eq!(field(&text, "Provider:"), "Anthropic API key");
        assert_eq!(field(&text, "Account:"), "API key");
        assert_eq!(field(&text, "Model:"), "override-model");
        assert!(!text.contains("saved-default-user") && !text.contains("saved-copilot-model"), "{text}");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "an unrelated account was looked up");
    }

    #[tokio::test]
    async fn a_provider_switch_is_reflected_on_the_next_call() {
        let dir = tempfile::tempdir().unwrap();
        seed_copilot(dir.path()).await;
        seed_api_key(dir.path()).await;
        let (url, _) = github("yuri-opolev").await;
        let mut h = session(AccessMode::TrustedLocal, dir.path(), Some("github-copilot"), Some("m1"), Some(&url));
        let mut events = h.app.auth.take_events();
        assert_eq!(field(&say(&mut h, &mut events, "/whoami").await, "Account:"), "yuri-opolev");

        h.app.connected_provider = Some("anthropic".into());
        h.app.state.model = Some("m2".into());
        let text = say(&mut h, &mut events, "/whoami").await;

        assert_eq!(field(&text, "Account:"), "API key");
        assert_eq!(field(&text, "Model:"), "m2");
    }

    #[tokio::test]
    async fn an_unreachable_github_is_said_plainly_and_provider_and_model_still_show() {
        let dir = tempfile::tempdir().unwrap();
        seed_copilot(dir.path()).await;
        let url = dead_endpoint().await;
        let mut h = session(AccessMode::TrustedLocal, dir.path(), Some("github-copilot"), Some("gpt-5"), Some(&url));
        let mut events = h.app.auth.take_events();

        let text = say(&mut h, &mut events, "/whoami").await;

        assert_eq!(field(&text, "Provider:"), "GitHub Copilot");
        assert_eq!(field(&text, "Model:"), "gpt-5");
        let account = field(&text, "Account:");
        assert!(account.starts_with("unknown"), "{text}");
        assert!(account.contains("could not be reached"), "{text}");
        assert_eq!(field(&text, "Signed in:"), "unknown");
    }

    #[tokio::test]
    async fn nothing_stored_is_not_signed_in() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = session(AccessMode::TrustedLocal, dir.path(), Some("github-copilot"), Some("gpt-5"), None);
        let mut events = h.app.auth.take_events();

        let text = say(&mut h, &mut events, "/whoami").await;

        assert_eq!(field(&text, "Account:"), "none");
        assert!(field(&text, "Signed in:").starts_with("no"), "{text}");
        assert_eq!(field(&text, "Model:"), "gpt-5");
    }

    #[tokio::test]
    async fn a_session_that_was_never_told_its_provider_still_answers() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = session(AccessMode::TrustedLocal, dir.path(), None, None, None);
        let mut events = h.app.auth.take_events();

        let text = say(&mut h, &mut events, "/whoami").await;

        assert!(field(&text, "Provider:").starts_with("unknown"), "{text}");
        assert!(field(&text, "Account:").starts_with("unknown"), "{text}");
        assert_eq!(field(&text, "Model:"), "unknown");
        assert_eq!(h.app.auth_port().opens(), 0, "there was nothing to look up");
    }

    #[tokio::test]
    async fn a_disconnected_session_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = session(AccessMode::TrustedLocal, dir.path(), Some("github-copilot"), Some("gpt-5"), None);
        h.app.engine_connected = false;
        let mut events = h.app.auth.take_events();

        let text = say(&mut h, &mut events, "/whoami").await;

        assert!(field(&text, "Provider:").contains("disconnected"), "{text}");
        assert!(field(&text, "Signed in:").starts_with("no"), "{text}");
        assert_eq!(h.app.auth_port().opens(), 0);
    }

    #[tokio::test]
    async fn an_api_only_session_never_reads_this_machines_credentials() {
        let dir = tempfile::tempdir().unwrap();
        seed_copilot(dir.path()).await;
        let (url, hits) = github("local-user").await;
        let mut h = session(AccessMode::ApiOnly, dir.path(), Some("github-copilot"), Some("gpt-5"), Some(&url));
        let mut events = h.app.auth.take_events();

        let text = say(&mut h, &mut events, "/whoami").await;

        assert_eq!(field(&text, "Provider:"), "GitHub Copilot");
        assert_eq!(field(&text, "Model:"), "gpt-5");
        assert!(field(&text, "Account:").contains("engine host"), "{text}");
        assert!(!text.contains("local-user"), "{text}");
        assert_eq!(h.app.auth_port().opens(), 0, "the credential store was opened");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn no_credential_ever_reaches_the_output_for_any_provider() {
        let dir = tempfile::tempdir().unwrap();
        seed_copilot(dir.path()).await;
        seed_claude(dir.path(), Some("me@example.com")).await;
        seed_api_key(dir.path()).await;
        let (url, _) = github("yuri-opolev").await;
        let dead = dead_endpoint().await;
        let mut seen = Vec::new();
        for (provider, token_url) in [
            (Some("github-copilot"), &url),
            (Some("github-copilot"), &dead),
            (Some("claude-ai"), &url),
            (Some("anthropic"), &url),
            (None, &url),
        ] {
            let mut h = session(AccessMode::TrustedLocal, dir.path(), provider, Some("m"), Some(token_url));
            let mut events = h.app.auth.take_events();
            seen.push(say(&mut h, &mut events, "/whoami").await);
        }

        for text in &seen {
            for secret in SECRETS {
                assert!(!text.contains(secret), "{secret} leaked into {text:?}");
            }
            // Not even a fragment of one.
            for fragment in ["WHOAMISECRET", "ghu_", "tid=", "sk-ant-"] {
                assert!(!text.contains(fragment), "{fragment} leaked into {text:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_hostile_account_name_cannot_repaint_the_terminal() {
        let dir = tempfile::tempdir().unwrap();
        seed_claude(dir.path(), Some("a\u{1b}[2J\r\nSigned in:  forged")).await;
        let mut h = session(AccessMode::TrustedLocal, dir.path(), Some("claude-ai"), Some("m"), None);
        let mut events = h.app.auth.take_events();

        let text = say(&mut h, &mut events, "/whoami").await;

        assert!(!text.contains('\u{1b}') && !text.contains('\r'), "{text:?}");
        assert_eq!(text.lines().count(), 4, "{text:?}");
    }

    #[tokio::test]
    async fn account_is_an_alias_and_prints_the_same_thing() {
        assert_eq!(crate::commands::lookup("account").expect("alias").name, "whoami");
        let dir = tempfile::tempdir().unwrap();
        seed_claude(dir.path(), Some("me@example.com")).await;
        let mut h = session(AccessMode::TrustedLocal, dir.path(), Some("claude-ai"), Some("m"), None);
        let mut events = h.app.auth.take_events();

        let first = say(&mut h, &mut events, "/whoami").await;
        let second = say(&mut h, &mut events, "/account").await;

        assert_eq!(first, second);
    }

    #[tokio::test]
    async fn a_known_account_is_asked_for_once_per_session() {
        let dir = tempfile::tempdir().unwrap();
        seed_copilot(dir.path()).await;
        let (url, hits) = github("yuri-opolev").await;
        let mut h = session(AccessMode::TrustedLocal, dir.path(), Some("github-copilot"), Some("m"), Some(&url));
        let mut events = h.app.auth.take_events();

        say(&mut h, &mut events, "/whoami").await;
        let again = say(&mut h, &mut events, "/whoami").await;

        assert_eq!(field(&again, "Account:"), "yuri-opolev");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "the second call went to the network");
    }

    #[tokio::test]
    async fn a_failed_lookup_is_retried_rather_than_cached() {
        let dir = tempfile::tempdir().unwrap();
        seed_copilot(dir.path()).await;
        let url = dead_endpoint().await;
        let mut h = session(AccessMode::TrustedLocal, dir.path(), Some("github-copilot"), Some("m"), Some(&url));
        let mut events = h.app.auth.take_events();

        say(&mut h, &mut events, "/whoami").await;
        say(&mut h, &mut events, "/whoami").await;

        assert_eq!(h.app.auth_port().opens(), 2);
    }

    #[tokio::test]
    async fn whoami_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        seed_copilot(dir.path()).await;
        let (url, _) = github("yuri-opolev").await;
        let mut h = session(AccessMode::TrustedLocal, dir.path(), Some("github-copilot"), Some("m"), Some(&url));
        let mut events = h.app.auth.take_events();
        let snapshot = |root: &std::path::Path| {
            // Coordination lock files are empty and created by merely opening
            // a profile; what matters is that no stored content changes.
            let mut files: Vec<_> = walk(root)
                .into_iter()
                .filter(|path| path.extension().map_or(true, |ext| ext != "lock"))
                .map(|path| (path.clone(), std::fs::read(&path).unwrap()))
                .collect();
            files.sort();
            files
        };
        let before = snapshot(dir.path());

        say(&mut h, &mut events, "/whoami").await;

        assert_eq!(snapshot(dir.path()), before, "a read-only command wrote to the profile");
        assert!(h.app.surfaces.is_empty());
    }

    fn walk(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(root).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
        out
    }

    #[test]
    fn the_command_is_listed_in_help_and_completion() {
        let spec = crate::commands::lookup("whoami").expect("registered");
        assert!(spec.aliases.contains(&"account"));
        assert!(crate::commands::help(None).contains("/whoami"));
        assert!(crate::commands::complete("/acc").iter().any(|s| s.name == "whoami"));
        assert!(crate::commands::help(Some("account")).contains("/whoami"));
    }
}
