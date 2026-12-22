//! Who a stored credential belongs to — the one question `/whoami` and
//! `coda auth status` share.
//!
//! The answer is a name or an honest "unknown", never a credential. Every
//! string in [`AccountResolution`] is either provider-supplied account text
//! (an email address, a GitHub login) or a fixed phrase from this file, so it
//! is safe to print; hosts still pass the name through their sanitizer because
//! it came off the wire.
//!
//! Only Copilot needs the network: GitHub does not record the login in the
//! credential, so it is asked (`GET /user`, short timeout, no redirects, the
//! token's own tenant only). A failure degrades to [`AccountResolution::Unknown`]
//! rather than an error, because an offline machine is still a signed-in one.

use std::time::Duration;

use crate::credential::Credential;
use crate::provider::copilot::{lookup_github_login, CopilotConfig, LoginLookupError};
use crate::service::identity::ProviderIdentity;
use crate::store::{CredentialStore, ProfileCredentialStore};

/// How long a lookup may take before the account is reported as unknown.
pub const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// Why a signed-in credential's account could not be named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownAccount {
    /// The credential is stored without an account name.
    NoNameStored,
    /// The stored credential could not be read.
    Unreadable,
    /// The provider could not be reached in time.
    Unreachable,
    /// The provider refused the stored login; it may have expired.
    Rejected,
    /// The provider's answer carried no account name.
    Malformed,
    /// This build has no safe way to ask.
    Unsupported,
}

impl UnknownAccount {
    /// A fixed, user-facing phrase.
    pub fn reason(self) -> &'static str {
        match self {
            Self::NoNameStored => "the stored login does not record an account name",
            Self::Unreadable => "the stored credential could not be read",
            Self::Unreachable => "the provider could not be reached",
            Self::Rejected => "the provider rejected the stored login; it may have expired",
            Self::Malformed => "the provider did not report an account name",
            Self::Unsupported => "no account lookup is available for this deployment",
        }
    }
}

/// Whose credential this is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountResolution {
    /// A user account, by display name.
    Named(String),
    /// An API key: no user account, and no organization name obtainable
    /// without sending the key somewhere.
    ApiKey,
    /// Nothing is stored (and no ambient key applies).
    NotSignedIn,
    /// Signed in, but the account's name is not known.
    Unknown(UnknownAccount),
}

/// Resolves the account behind `identity` in `store`.
///
/// Reads without migrating or refreshing anything. `ambient_api_key` says an
/// exported `ANTHROPIC_API_KEY` exists, which is what an API-key session with
/// no stored credential is running on.
pub async fn resolve_account(
    store: &ProfileCredentialStore,
    identity: ProviderIdentity,
    ambient_api_key: bool,
    copilot: &CopilotConfig,
    timeout: Duration,
) -> AccountResolution {
    let credential = match store.read_only(&identity.store_key()).await {
        Ok(None) => None,
        Ok(Some(raw)) => match serde_json::from_str::<Credential>(&raw) {
            Ok(credential) if credential.provider_id == identity.stored_id() => Some(credential),
            _ => return AccountResolution::Unknown(UnknownAccount::Unreadable),
        },
        Err(_) => return AccountResolution::Unknown(UnknownAccount::Unreadable),
    };

    match (identity, credential) {
        (ProviderIdentity::AnthropicApiKey, Some(_)) => AccountResolution::ApiKey,
        (ProviderIdentity::AnthropicApiKey, None) if ambient_api_key => AccountResolution::ApiKey,
        (_, None) => AccountResolution::NotSignedIn,
        (ProviderIdentity::ClaudeAi, Some(credential)) => {
            match crate::service::status::CredentialSummary::of(&credential).account_label() {
                Some(label) => AccountResolution::Named(label.to_owned()),
                None => AccountResolution::Unknown(UnknownAccount::NoNameStored),
            }
        }
        (ProviderIdentity::GithubCopilot, Some(credential)) => {
            // The durable GitHub token is the refresh token; a credential
            // that never went through the exchange holds it as the access
            // token. A short-lived Copilot token cannot name a user.
            let token = credential
                .refresh_token
                .as_ref()
                .or(credential.access_token.as_ref())
                .map(|token| token.expose().as_str());
            let Some(token) = token else {
                return AccountResolution::Unknown(UnknownAccount::NoNameStored);
            };
            match lookup_github_login(copilot, token, timeout).await {
                Ok(login) => AccountResolution::Named(login),
                Err(LoginLookupError::Unsupported) => {
                    AccountResolution::Unknown(UnknownAccount::Unsupported)
                }
                Err(LoginLookupError::Unreachable) => {
                    AccountResolution::Unknown(UnknownAccount::Unreachable)
                }
                Err(LoginLookupError::Rejected) => {
                    AccountResolution::Unknown(UnknownAccount::Rejected)
                }
                Err(LoginLookupError::Malformed) => {
                    AccountResolution::Unknown(UnknownAccount::Malformed)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential::{AccountInfo, CredentialKind};
    use crate::secret::Secret;
    use crate::store::{open_profile_storage, Profile};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const GITHUB_TOKEN: &str = "ghu_SECRETDURABLETOKEN123";
    const COPILOT_TOKEN: &str = "tid=SECRETSHORTLIVEDCOPILOT";
    const API_KEY: &str = "sk-ant-SECRETAPIKEY999";

    fn credential(provider: &str, kind: CredentialKind) -> Credential {
        Credential {
            provider_id: provider.into(),
            kind,
            access_token: None,
            refresh_token: None,
            api_key: None,
            expires_at: None,
            scopes: Vec::new(),
            account: None,
        }
    }

    async fn store_with(
        root: &std::path::Path,
        identity: ProviderIdentity,
        credential: &Credential,
    ) -> std::sync::Arc<ProfileCredentialStore> {
        let storage = open_profile_storage(&Profile::isolated(root)).expect("profile");
        storage
            .profile
            .set(&identity.store_key(), &serde_json::to_string(credential).unwrap())
            .await
            .expect("stored");
        storage.profile
    }

    async fn empty_store(root: &std::path::Path) -> std::sync::Arc<ProfileCredentialStore> {
        open_profile_storage(&Profile::isolated(root)).expect("profile").profile
    }

    /// Answers one request with `status`/`body`, and hands back what it saw.
    async fn github(
        status: u16,
        body: &'static str,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().unwrap().port();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            let _ = seen_tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
            let reply = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        });
        (format!("http://127.0.0.1:{port}"), seen_rx)
    }

    fn tenant(origin: &str) -> CopilotConfig {
        CopilotConfig {
            copilot_token_url: Some(format!("{origin}/copilot_internal/v2/token")),
            ..CopilotConfig::default_public()
        }
    }

    fn copilot_credential() -> Credential {
        let mut credential = credential("github-copilot", CredentialKind::OAuth);
        credential.access_token = Some(Secret::new(COPILOT_TOKEN.into()));
        credential.refresh_token = Some(Secret::new(GITHUB_TOKEN.into()));
        credential
    }

    const SHORT: Duration = Duration::from_millis(400);

    #[tokio::test]
    async fn a_copilot_login_is_named_by_asking_github_with_the_durable_token() {
        let root = tempfile::tempdir().unwrap();
        let store = store_with(root.path(), ProviderIdentity::GithubCopilot, &copilot_credential()).await;
        let (origin, seen) = github(200, r#"{"login":"yuri-opolev","id":1}"#).await;

        let resolved = resolve_account(&store, ProviderIdentity::GithubCopilot, false, &tenant(&origin), SHORT).await;

        assert_eq!(resolved, AccountResolution::Named("yuri-opolev".into()));
        let request = seen.await.unwrap();
        assert!(request.starts_with("GET /user "), "{request}");
        assert!(request.contains(GITHUB_TOKEN), "the durable token is what authenticates the lookup");
        assert!(!request.contains(COPILOT_TOKEN));
    }

    #[tokio::test]
    async fn a_rejected_copilot_login_is_unknown_not_an_error() {
        let root = tempfile::tempdir().unwrap();
        let store = store_with(root.path(), ProviderIdentity::GithubCopilot, &copilot_credential()).await;
        let (origin, _) = github(401, r#"{"message":"Bad credentials"}"#).await;

        let resolved = resolve_account(&store, ProviderIdentity::GithubCopilot, false, &tenant(&origin), SHORT).await;

        assert_eq!(resolved, AccountResolution::Unknown(UnknownAccount::Rejected));
    }

    #[tokio::test]
    async fn an_unreachable_github_is_unknown() {
        let root = tempfile::tempdir().unwrap();
        let store = store_with(root.path(), ProviderIdentity::GithubCopilot, &copilot_credential()).await;
        // Bound, then dropped: nothing listens on the port any more.
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };

        let resolved = resolve_account(
            &store,
            ProviderIdentity::GithubCopilot,
            false,
            &tenant(&format!("http://127.0.0.1:{port}")),
            SHORT,
        )
        .await;

        assert_eq!(resolved, AccountResolution::Unknown(UnknownAccount::Unreachable));
    }

    #[tokio::test]
    async fn a_github_that_never_answers_is_abandoned_at_the_timeout() {
        let root = tempfile::tempdir().unwrap();
        let store = store_with(root.path(), ProviderIdentity::GithubCopilot, &copilot_credential()).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let started = std::time::Instant::now();
        let resolved = resolve_account(
            &store,
            ProviderIdentity::GithubCopilot,
            false,
            &tenant(&format!("http://127.0.0.1:{port}")),
            Duration::from_millis(300),
        )
        .await;

        assert_eq!(resolved, AccountResolution::Unknown(UnknownAccount::Unreachable));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_token_is_never_sent_to_a_host_it_may_not_go_to() {
        let root = tempfile::tempdir().unwrap();
        let store = store_with(root.path(), ProviderIdentity::GithubCopilot, &copilot_credential()).await;
        let config = CopilotConfig {
            copilot_token_url: Some("http://plaintext.example.com/copilot_internal/v2/token".into()),
            ..CopilotConfig::default_public()
        };

        let resolved = resolve_account(&store, ProviderIdentity::GithubCopilot, false, &config, SHORT).await;

        assert_eq!(resolved, AccountResolution::Unknown(UnknownAccount::Unsupported));
    }

    #[tokio::test]
    async fn a_copilot_credential_that_is_absent_is_not_signed_in() {
        let root = tempfile::tempdir().unwrap();
        let store = empty_store(root.path()).await;

        let resolved = resolve_account(&store, ProviderIdentity::GithubCopilot, false, &CopilotConfig::default_public(), SHORT).await;

        assert_eq!(resolved, AccountResolution::NotSignedIn);
    }

    #[tokio::test]
    async fn a_claude_subscription_is_named_by_its_stored_email() {
        let root = tempfile::tempdir().unwrap();
        let mut stored = credential("claude-ai", CredentialKind::OAuth);
        stored.access_token = Some(Secret::new("sk-ant-oat-SECRET".into()));
        stored.account = Some(AccountInfo {
            account_uuid: Some("uuid-1".into()),
            email_address: Some("me@example.com".into()),
            organization_uuid: None,
        });
        let store = store_with(root.path(), ProviderIdentity::ClaudeAi, &stored).await;

        let resolved = resolve_account(&store, ProviderIdentity::ClaudeAi, false, &CopilotConfig::default_public(), SHORT).await;

        assert_eq!(resolved, AccountResolution::Named("me@example.com".into()));
    }

    #[tokio::test]
    async fn a_claude_subscription_without_a_stored_name_is_unknown() {
        let root = tempfile::tempdir().unwrap();
        let mut stored = credential("claude-ai", CredentialKind::OAuth);
        stored.access_token = Some(Secret::new("sk-ant-oat-SECRET".into()));
        let store = store_with(root.path(), ProviderIdentity::ClaudeAi, &stored).await;

        let resolved = resolve_account(&store, ProviderIdentity::ClaudeAi, false, &CopilotConfig::default_public(), SHORT).await;

        assert_eq!(resolved, AccountResolution::Unknown(UnknownAccount::NoNameStored));
    }

    #[tokio::test]
    async fn an_api_key_is_an_api_key_and_never_the_key() {
        let root = tempfile::tempdir().unwrap();
        let mut stored = credential("anthropic-api-key", CredentialKind::ApiKey);
        stored.api_key = Some(Secret::new(API_KEY.into()));
        let store = store_with(root.path(), ProviderIdentity::AnthropicApiKey, &stored).await;

        let resolved = resolve_account(&store, ProviderIdentity::AnthropicApiKey, false, &CopilotConfig::default_public(), SHORT).await;

        assert_eq!(resolved, AccountResolution::ApiKey);
        assert!(!format!("{resolved:?}").contains(API_KEY));
    }

    #[tokio::test]
    async fn an_exported_key_is_an_api_key_even_with_nothing_stored() {
        let root = tempfile::tempdir().unwrap();
        let store = empty_store(root.path()).await;

        let with = resolve_account(&store, ProviderIdentity::AnthropicApiKey, true, &CopilotConfig::default_public(), SHORT).await;
        let without = resolve_account(&store, ProviderIdentity::AnthropicApiKey, false, &CopilotConfig::default_public(), SHORT).await;

        assert_eq!(with, AccountResolution::ApiKey);
        assert_eq!(without, AccountResolution::NotSignedIn);
    }

    #[tokio::test]
    async fn a_corrupt_credential_is_unreadable_not_signed_out() {
        let root = tempfile::tempdir().unwrap();
        let storage = open_profile_storage(&Profile::isolated(root.path())).expect("profile");
        storage
            .profile
            .set(&ProviderIdentity::GithubCopilot.store_key(), "{not json")
            .await
            .unwrap();

        let resolved = resolve_account(&storage.profile, ProviderIdentity::GithubCopilot, false, &CopilotConfig::default_public(), SHORT).await;

        assert_eq!(resolved, AccountResolution::Unknown(UnknownAccount::Unreadable));
    }

    #[test]
    fn a_user_url_keeps_only_the_tenants_origin() {
        let enterprise = CopilotConfig::for_enterprise("ghe.example.com").unwrap();
        assert_eq!(enterprise.user_url().as_deref(), Some("https://api.ghe.example.com/user"));
        assert_eq!(
            CopilotConfig::default_public().user_url().as_deref(),
            Some("https://api.github.com/user")
        );
        let hostile = CopilotConfig {
            copilot_token_url: Some("https://user:pw@evil.example.com/x".into()),
            ..CopilotConfig::default_public()
        };
        assert_eq!(hostile.user_url(), None);
    }
}
