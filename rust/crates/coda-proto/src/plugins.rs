//! Wire types for host-side plugin and marketplace management.
//!
//! These are the params and results of the plugin management service: the
//! inventory of installed plugins and registered marketplaces, and the
//! outcome of every mutating operation (install, enable, update, approve, …).

use serde::{Deserialize, Serialize};

use crate::messages::WirePluginComponents;

/// Why a plugin operation failed; carried as `data.kind` on errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum PluginErrorKind {
    InvalidParams,
    UnknownPlugin,
    UnknownMarketplace,
    InvalidCatalog,
    UnsupportedSource,
    Git,
    Conflict,
    NotAuthorized,
    Unsupported,
    ApprovalChanged,
    Io,
}

/// The `data` of a plugin operation error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PluginErrorData {
    pub kind: PluginErrorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// How a mutating operation handles executable components needing approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum ApprovalMode {
    /// Report pending components (`status: "approvalRequired"`).
    #[default]
    None,
    /// Ask the user through a reverse request.
    Prompt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum ApprovalDecision {
    #[default]
    Approve,
    Deny,
    Prompt,
}

/// An executable component waiting for approval.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PendingComponent {
    /// `kind:name`.
    pub label: String,
    /// `mcpServer`, `lspServer` or `hook`.
    pub kind: String,
    pub name: String,
    /// The approval key; `plugins/approve` must echo it.
    pub key: String,
    /// The definition as written.
    pub definition: serde_json::Value,
}

/// Where an installed plugin came from.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PluginOrigin {
    /// `git`, `path`, `marketplace`, `user` or `project`.
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subdir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marketplace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
}

/// One installed (discovered) plugin as the host sees it on disk.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PluginStatus {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `user`, `project`, `path` or `marketplace:<id>`.
    pub source: String,
    pub root: String,
    pub enabled: bool,
    /// `notRequired`, `approved`, `partial` or `pending`.
    pub trust: String,
    pub pending_approval: Vec<PendingComponent>,
    pub components: WirePluginComponents,
    /// Manifest features Coda does not support yet.
    pub unsupported: Vec<String>,
    pub errors: Vec<String>,
    pub notes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<PluginOrigin>,
    /// Loaded by the running engine.
    pub loaded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loaded_version: Option<String>,
    /// The on-disk state differs from what the running engine loaded.
    pub requires_new_engine: bool,
}

/// One entry of a marketplace catalog.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CatalogEntryStatus {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `relative`, `github`, `url`, `git-subdir`, `git` or `unsupported:<type>`.
    pub source_kind: String,
    pub supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub installed: bool,
}

/// A registered marketplace.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MarketplaceStatus {
    pub id: String,
    /// `directory`, `git` or `legacy`.
    pub kind: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The catalog directory exists (a git marketplace may not be cloned yet).
    pub available: bool,
    pub plugins: Vec<CatalogEntryStatus>,
    pub errors: Vec<String>,
    /// Read from the legacy top-level `marketplaces` settings key.
    pub legacy: bool,
}

/// Whether a change needs a new engine to take effect.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ReloadAdvice {
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub how: Option<String>,
}

/// The approval part of an operation result.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ApprovalOutcome {
    /// `notRequired`, `approved`, `partial`, `pending`, `denied` or `cancelled`.
    pub state: String,
    pub pending: Vec<PendingComponent>,
    /// Labels approved by this operation.
    pub approved: Vec<String>,
}

/// The result of every mutating plugin or marketplace operation.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PluginOpResult {
    pub operation: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<PluginStatus>,
    pub plugins: Vec<PluginStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marketplace: Option<MarketplaceStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<ApprovalOutcome>,
    pub warnings: Vec<String>,
    /// Legacy settings migrated before this operation.
    pub migrated: Vec<String>,
    pub reload: ReloadAdvice,
}

/// Whether the host allows plugin management.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ManagementPolicy {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Everything installed and registered on the host.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PluginInventoryResult {
    pub plugins: Vec<PluginStatus>,
    pub marketplaces: Vec<MarketplaceStatus>,
    pub errors: Vec<String>,
    pub management: ManagementPolicy,
    /// What the next mutating operation would migrate from legacy settings.
    pub migrations_pending: Vec<String>,
}

/// The result of `marketplaces/list`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MarketplaceListResult {
    pub marketplaces: Vec<MarketplaceStatus>,
}

/// How a marketplace source is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum MarketplaceSourceKind {
    /// An existing local directory, read in place (never cloned).
    Directory,
    /// A git repository (URL, GitHub `owner/repo` or local repository path),
    /// cloned under the host's marketplaces directory.
    Git,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MarketplaceAddParams {
    /// A directory, a git URL or a GitHub `owner/repo`.
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    /// How to read `source`; detected from its shape when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<MarketplaceSourceKind>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MarketplaceIdParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PluginInstallParams {
    /// A directory, a git URL (`url[#ref]`) or `name@marketplace`.
    pub source: String,
    pub approval: ApprovalMode,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PluginNameParams {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PluginUpdateParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub approval: ApprovalMode,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PluginApproveParams {
    pub name: String,
    pub decision: ApprovalDecision,
    /// The approval keys the user was shown; required for `approve`.
    pub keys: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_ref_key_is_spelled_ref() {
        let params: MarketplaceAddParams =
            serde_json::from_value(json!({"source": "o/r", "ref": "v1"})).unwrap();
        assert_eq!(params.git_ref.as_deref(), Some("v1"));
        assert_eq!(params.kind, None);
        let params: MarketplaceAddParams =
            serde_json::from_value(json!({"source": "D:/m", "kind": "directory"})).unwrap();
        assert_eq!(params.kind, Some(MarketplaceSourceKind::Directory));
        assert_eq!(
            serde_json::to_value(MarketplaceSourceKind::Git).unwrap(),
            json!("git")
        );
        let origin = PluginOrigin {
            kind: "git".into(),
            git_ref: Some("main".into()),
            ..Default::default()
        };
        let v = serde_json::to_value(&origin).unwrap();
        assert_eq!(v, json!({"kind": "git", "ref": "main"}));
    }

    #[test]
    fn empty_objects_parse_into_results() {
        let r: PluginOpResult = serde_json::from_value(json!({})).unwrap();
        assert!(!r.reload.required);
        let inv: PluginInventoryResult = serde_json::from_value(json!({})).unwrap();
        assert!(inv.plugins.is_empty());
        let s: PluginStatus = serde_json::from_value(json!({})).unwrap();
        assert!(!s.requires_new_engine);
    }

    #[test]
    fn enums_use_camel_case() {
        assert_eq!(
            serde_json::to_value(PluginErrorKind::ApprovalChanged).unwrap(),
            json!("approvalChanged")
        );
        assert_eq!(
            serde_json::to_value(ApprovalMode::default()).unwrap(),
            json!("none")
        );
        let p: PluginInstallParams =
            serde_json::from_value(json!({"source": "a@m", "approval": "prompt"})).unwrap();
        assert_eq!(p.approval, ApprovalMode::Prompt);
        let a: PluginApproveParams = serde_json::from_value(json!({"name": "a"})).unwrap();
        assert_eq!(a.decision, ApprovalDecision::Approve);
        let s = serde_json::to_value(PluginStatus {
            pending_approval: vec![PendingComponent::default()],
            ..Default::default()
        })
        .unwrap();
        assert!(s.get("pendingApproval").is_some());
        assert!(s.get("requiresNewEngine").is_some());
    }
}
