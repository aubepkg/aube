//! `aube config` — read/write settings in aube config and `.npmrc`.
//!
//! The command's known setting surface is derived from
//! [`aube_settings::meta::SETTINGS`], generated at build time from
//! `settings.toml`. Known aube-owned user/global settings are written
//! to `~/.config/aube/config.toml`; unknown and registry/auth keys are
//! still accepted verbatim because `.npmrc` is free-form and includes
//! auth-token entries such as `//registry.npmjs.org/:_authToken`.

mod aube_config;
mod delete;
mod explain;
mod find;
#[path = "get.rs"]
mod get_cmd;
mod list;
#[path = "set.rs"]
mod set_cmd;
#[cfg(feature = "config-tui")]
mod tui;

use crate::commands::npmrc::{NpmrcEdit, user_npmrc_path};
use aube_settings::meta as settings_meta;
use miette::miette;
use std::path::{Path, PathBuf};

#[derive(Debug, usage_rs::Args)]
pub struct ConfigArgs {
    #[usage(flatten)]
    pub list: list::ListArgs,

    #[usage(subcommand)]
    pub command: Option<ConfigCommand>,
}

#[derive(Debug, usage_rs::Subcommands)]
pub enum ConfigCommand {
    /// Delete a key from aube config or the selected `.npmrc` file
    #[usage(alias("rm", "remove", "unset"))]
    Delete(delete::DeleteArgs),
    /// Explain a known setting, including defaults and supported config sources
    Explain(explain::ExplainArgs),
    /// Search known settings by name, source key, or description
    #[usage(alias = "search")]
    Find(find::FindArgs),
    /// Print the effective value of a key
    Get(GetArgs),
    /// Print every key/value from aube config and selected `.npmrc` file(s)
    #[usage(alias = "ls")]
    List(list::ListArgs),
    /// Write a key=value pair to aube config or the selected `.npmrc` file
    Set(SetArgs),
    /// Browse known settings in an interactive terminal UI
    Tui,
}

#[derive(Debug, usage_rs::Args)]
pub struct KeyArgs {
    /// The setting key.
    ///
    /// Accepts either a pnpm canonical name (e.g. `autoInstallPeers`)
    /// or an `.npmrc` alias (e.g. `auto-install-peers`).
    pub key: String,

    /// Shortcut for `--location project`.
    #[usage(long, conflicts = "--location")]
    pub local: bool,

    /// Which config location to act on.
    ///
    /// Defaults to `user`. Delete sweeps both aube's own config
    /// (`~/.config/aube/config.toml` at user-scope,
    /// `<cwd>/.config/aube/config.toml` at project-scope) and the
    /// matching `.npmrc`, so the call works regardless of which file
    /// the value was originally written to.
    #[usage(long, value_enum, default_value_t = Location::User, default = "user")]
    pub location: Location,
}

impl KeyArgs {
    pub(super) fn effective_location(&self) -> Location {
        if self.local {
            Location::Project
        } else {
            self.location
        }
    }
}

#[derive(Debug, Clone, Copy, usage_rs::ValueEnum, strum::Display, strum::EnumString)]
#[strum(serialize_all = "kebab-case")]
pub enum Location {
    /// User config (`~/.config/aube/config.toml` for known aube
    /// settings, `~/.npmrc` for registry/auth and unknown keys)
    User,
    /// `<cwd>/.npmrc`
    Project,
    /// Alias for `user` — aube has no separate global config file.
    Global,
}

#[derive(Debug, Clone, Copy, usage_rs::ValueEnum, strum::Display, strum::EnumString)]
#[strum(serialize_all = "kebab-case")]
pub enum ListLocation {
    /// Merge `~/.npmrc`, user aube config, and project `.npmrc`,
    /// last-write-wins (same precedence install uses).
    Merged,
    /// Only user config (`~/.config/aube/config.toml` + `~/.npmrc`)
    User,
    /// Only `<cwd>/.npmrc`
    Project,
    /// Alias for `user`.
    Global,
}

pub(crate) use aube_config::{
    load_managed_entries as load_managed_aube_config_entries,
    load_project_entries as load_project_aube_config_entries,
    load_user_entries as load_user_aube_config_entries,
};
pub(crate) use get_cmd::GetArgs;
pub(crate) use set_cmd::SetArgs;

impl Location {
    pub(super) fn path(self) -> miette::Result<PathBuf> {
        match self {
            Location::User | Location::Global => user_npmrc_path(),
            Location::Project => Ok(crate::dirs::project_root_or_cwd()?.join(".npmrc")),
        }
    }
}

pub async fn run(args: ConfigArgs) -> miette::Result<()> {
    match args.command {
        Some(ConfigCommand::Get(a)) => {
            reject_parent_list_args(&args.list, "get")?;
            get(a)
        }
        Some(ConfigCommand::Set(a)) => {
            reject_parent_list_args(&args.list, "set")?;
            set(a)
        }
        Some(ConfigCommand::Delete(a)) => {
            reject_parent_list_args(&args.list, "delete")?;
            delete::run(a)
        }
        Some(ConfigCommand::Explain(a)) => {
            reject_parent_list_args(&args.list, "explain")?;
            explain::run(a)
        }
        Some(ConfigCommand::Find(a)) => {
            reject_parent_list_args(&args.list, "find")?;
            find::run(a)
        }
        Some(ConfigCommand::List(mut a)) => {
            a.apply_parent(args.list);
            list::run(a)
        }
        Some(ConfigCommand::Tui) => {
            reject_parent_list_args(&args.list, "tui")?;
            tui::run()
        }
        None => list::run(args.list),
    }
}

fn reject_parent_list_args(args: &list::ListArgs, subcommand: &str) -> miette::Result<()> {
    if args.has_parent_overrides() {
        Err(miette!(
            "`{}` list flags must be used with `{}` or `{}`, not `{} {subcommand}`",
            aube_util::cmd("config"),
            aube_util::cmd("config"),
            aube_util::cmd("config list"),
            aube_util::cmd("config")
        ))
    } else {
        Ok(())
    }
}

#[cfg(not(feature = "config-tui"))]
mod tui {
    use miette::miette;

    pub fn run() -> miette::Result<()> {
        Err(miette!(
            "`{}` was not enabled in this build; rebuild with the `config-tui` feature",
            aube_util::cmd("config tui")
        ))
    }
}

pub(crate) fn get(args: GetArgs) -> miette::Result<()> {
    get_cmd::run(args)
}

pub(crate) fn set(args: SetArgs) -> miette::Result<()> {
    set_cmd::run(args)
}

/// True for entries in `SettingMeta::npmrc_keys` that are real, literal
/// `.npmrc` keys — not pattern templates like `@scope:registry` or
/// `//host/:_authToken`.
fn is_literal_alias(key: &str) -> bool {
    !key.starts_with("//") && !key.contains(':')
}

/// Expand a user-supplied key into the full set of `.npmrc` aliases it
/// covers. Pattern-template entries in `npmrc_keys` (e.g.
/// `@scope:registry`) are filtered out — see [`is_literal_alias`].
pub(super) fn resolve_aliases(key: &str) -> Vec<String> {
    if let Some(meta) = settings_meta::find(key) {
        let literals = literal_aliases(meta.npmrc_keys);
        if !literals.is_empty() {
            return literals;
        }
    }
    for meta in settings_meta::all() {
        let literals = literal_aliases(meta.npmrc_keys);
        if literals.iter().any(|a| a == key) {
            return literals;
        }
    }
    vec![key.to_string()]
}

pub(super) fn literal_aliases(keys: &[&'static str]) -> Vec<String> {
    keys.iter()
        .filter(|k| is_literal_alias(k))
        .map(|s| s.to_string())
        .collect()
}

/// True when `key` belongs to the npm-shared `.npmrc` surface: npm,
/// pnpm, and yarn read it from `.npmrc` so `aube config set` keeps
/// the value there for cross-tool visibility. The two pattern checks
/// cover per-host auth/cert templates (`//host/:_authToken`, etc.)
/// and scoped registries (`@scope:registry`); everything else is
/// driven by the `npmShared` flag on each entry in `settings.toml`,
/// so the answer for any specific key lives next to that setting's
/// other metadata rather than in a hardcoded list here.
pub(super) fn is_npm_shared_key(key: &str) -> bool {
    if key.starts_with("//") {
        return true;
    }
    if let Some(rest) = key.strip_prefix('@')
        && rest.ends_with(":registry")
    {
        return true;
    }
    setting_for_key(key).is_some_and(|meta| meta.npm_shared)
}

/// Redact credentials before config values cross the command-output boundary.
///
/// This follows npm's deliberately broad treatment of underscore-prefixed
/// authentication fields and also covers the inline TLS private-key spelling
/// accepted by aube's registry configuration. Non-secret URLs still pass
/// through [`aube_util::url::redact_url`] so embedded userinfo is not echoed.
pub(super) fn display_config_value(key: &str, value: &str) -> String {
    let lower = key.to_ascii_lowercase();
    let suffix = lower.rsplit_once(':').map_or(lower.as_str(), |(_, v)| v);
    let is_protected_name = |name| {
        matches!(
            name,
            "auth"
                | "authtoken"
                | "certfile"
                | "email"
                | "key"
                | "keyfile"
                | "password"
                | "username"
        )
    };
    if lower.starts_with('_')
        || is_protected_name(&lower)
        || (lower.starts_with("//") && (suffix.starts_with('_') || is_protected_name(suffix)))
    {
        "(protected)".to_string()
    } else {
        aube_util::url::redact_url(value)
    }
}

pub(super) fn setting_for_key(key: &str) -> Option<&'static settings_meta::SettingMeta> {
    settings_meta::find(key).or_else(|| {
        settings_meta::all().iter().find(|meta| {
            meta.npmrc_keys.iter().any(|candidate| candidate == &key)
                || meta
                    .workspace_yaml_keys
                    .iter()
                    .any(|candidate| candidate == &key)
                || meta.env_vars.iter().any(|candidate| candidate == &key)
                || meta.cli_flags.iter().any(|candidate| candidate == &key)
        })
    })
}

/// True when an entry read from `.npmrc` is a source install actually
/// consumes for that setting. Unknown keys remain visible so free-form
/// config still round-trips through `config get`; known settings are only
/// surfaced when their metadata declares the matching `.npmrc` alias.
fn npmrc_entry_is_supported(key: &str) -> bool {
    // `allow-builds` was auto-generated from the old `allowBuilds` metadata,
    // so keep that historical spelling hidden after removing the unsupported
    // `.npmrc` source. Do not normalize arbitrary keys here: unknown
    // free-form entries must continue to round-trip.
    if key == "allow-builds" {
        return false;
    }
    setting_for_key(key)
        .is_none_or(|meta| meta.npmrc_keys.iter().any(|candidate| candidate == &key))
}

pub(super) fn setting_default_value(meta: &settings_meta::SettingMeta) -> Option<String> {
    if meta.default == "undefined" || meta.default == "null" {
        return None;
    }
    let doc = format!("value = {}", meta.default);
    let value = toml::from_str::<toml::Table>(&doc).ok()?.remove("value")?;
    match value {
        toml::Value::String(s) => Some(s),
        toml::Value::Integer(n) => Some(n.to_string()),
        toml::Value::Boolean(b) => Some(b.to_string()),
        toml::Value::Array(items) => {
            let out: Vec<String> = items
                .into_iter()
                .filter_map(|item| match item {
                    toml::Value::String(s) => Some(s),
                    toml::Value::Integer(n) => Some(n.to_string()),
                    toml::Value::Boolean(b) => Some(b.to_string()),
                    _ => None,
                })
                .collect();
            Some(out.join(","))
        }
        _ => None,
    }
}

pub(super) fn setting_search_score(meta: &settings_meta::SettingMeta, terms: &[String]) -> usize {
    let names = setting_search_text(&[
        &[meta.name],
        meta.cli_flags,
        meta.env_vars,
        meta.npmrc_keys,
        meta.workspace_yaml_keys,
    ]);
    let summary = setting_search_text(&[&[meta.description]]);
    let body = setting_search_text(&[&[meta.docs], meta.examples]);

    terms
        .iter()
        .map(|term| {
            usize::from(search_text_matches(&names, term)) * 4
                + usize::from(search_text_matches(&summary, term)) * 2
                + usize::from(search_text_matches(&body, term))
        })
        .sum()
}

fn setting_search_text(groups: &[&[&str]]) -> String {
    let mut out = String::new();
    for value in groups.iter().copied().flatten().copied() {
        out.push(' ');
        out.push_str(value);
    }
    out.to_ascii_lowercase()
}

fn search_text_matches(haystack: &str, term: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word.starts_with(term))
}

/// Walk every config source in low-to-high precedence order so a later
/// duplicate wins. Mirrors the chain the install pipeline applies via
/// [`aube_settings::resolved`]:
/// `userNpmrc < userAubeConfig < workspaceYaml < projectNpmrc <
/// projectAubeConfig`. `workspaceYaml` sits above user-scope sources
/// because it lives at the project root (scope locality); a workspace
/// package gets the workspace root's file. Per-setting
/// `precedence` overrides in `settings.toml` can reorder file sources
/// (e.g. `minimumReleaseAge` puts `workspaceYaml` first); `aube config
/// get` shows the default-precedence view, which is accurate for the
/// common cases.
pub(super) fn read_merged(cwd: &Path) -> miette::Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    if let Ok(user) = user_npmrc_path() {
        out.extend(read_single(&user)?);
    }
    out.extend(aube_config::load_user_entries());
    out.extend(flatten_workspace_yaml(
        &crate::commands::load_root_workspace_yaml(cwd),
    ));
    out.extend(read_single(&cwd.join(".npmrc"))?);
    out.extend(aube_config::load_project_entries(cwd));
    Ok(out)
}

/// Surface flat scalar entries from the project's workspace yaml so
/// `aube config get/list` can report values aube actually reads from
/// there (`autoInstallPeers`, `nodeLinker`, `minimumReleaseAge`, …).
/// Nested mappings (`updateConfig.ignoreDependencies`, `catalog`,
/// `allowBuilds`) are skipped — they don't round-trip through a simple
/// `(key, raw)` view and aren't what `config get <bare-key>` asks for.
pub(super) fn read_workspace_yaml_flat(cwd: &Path) -> Vec<(String, String)> {
    aube_manifest::workspace::load_raw(cwd)
        .map(|map| flatten_workspace_yaml(&map))
        .unwrap_or_default()
}

fn flatten_workspace_yaml(
    map: &std::collections::BTreeMap<String, yaml_serde::Value>,
) -> Vec<(String, String)> {
    map.iter()
        .filter_map(|(k, v)| yaml_scalar_string(v).map(|raw| (k.clone(), raw)))
        .collect()
}

fn yaml_scalar_string(value: &yaml_serde::Value) -> Option<String> {
    match value {
        yaml_serde::Value::String(s) => Some(s.clone()),
        yaml_serde::Value::Number(n) => Some(n.to_string()),
        yaml_serde::Value::Bool(b) => Some(b.to_string()),
        yaml_serde::Value::Sequence(items) => {
            let parts: Vec<String> = items.iter().filter_map(yaml_scalar_string).collect();
            (!parts.is_empty()).then(|| parts.join(","))
        }
        _ => None,
    }
}

pub(super) fn read_single(path: &std::path::Path) -> miette::Result<Vec<(String, String)>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let edit = NpmrcEdit::load(path)?;
    Ok(edit
        .entries()
        .into_iter()
        .filter(|(key, _)| npmrc_entry_is_supported(key))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_list_key_collapses_alias_to_primary() {
        assert_eq!(
            list::canonical_list_key("autoInstallPeers"),
            "auto-install-peers"
        );
        assert_eq!(
            list::canonical_list_key("auto-install-peers"),
            "auto-install-peers"
        );
    }

    #[test]
    fn canonical_list_key_collapses_workspace_only_alias_to_setting_name() {
        assert_eq!(
            list::canonical_list_key("jailBuildPermissions"),
            "jailBuildPermissions"
        );
    }

    #[test]
    fn canonical_list_key_collapses_workspace_alias_to_npmrc_primary() {
        assert_eq!(
            list::canonical_list_key("preferFrozenLockfile"),
            "prefer-frozen-lockfile"
        );
    }

    #[test]
    fn canonical_list_key_passthrough_for_unknown_key() {
        assert_eq!(
            list::canonical_list_key("//registry.example.com/:_authToken"),
            "//registry.example.com/:_authToken"
        );
    }

    #[test]
    fn display_config_value_protects_credentials_and_redacts_urls() {
        for key in [
            "_authToken",
            "//registry.example.com/:_authToken",
            "//registry.example.com/:username",
            "//registry.example.com/:_password",
            "//registry.example.com/:key",
            "email",
        ] {
            assert_eq!(display_config_value(key, "secret"), "(protected)");
        }
        assert_eq!(
            display_config_value("registry", "https://example.com"),
            "https://example.com"
        );
        assert_eq!(
            display_config_value("proxy", "https://user:secret@example.com"),
            "https://***@example.com"
        );
    }

    #[test]
    fn resolve_aliases_canonical_name() {
        let aliases = resolve_aliases("autoInstallPeers");
        assert!(aliases.iter().any(|a| a == "auto-install-peers"));
        assert!(aliases.iter().any(|a| a == "autoInstallPeers"));
    }

    #[test]
    fn npmrc_entries_only_surface_declared_sources() {
        assert!(!npmrc_entry_is_supported("allowBuilds"));
        assert!(!npmrc_entry_is_supported("allow-builds"));
        assert!(npmrc_entry_is_supported("autoInstallPeers"));
        assert!(npmrc_entry_is_supported("auto-install-peers"));
        assert!(npmrc_entry_is_supported("some-experimental-flag"));
        assert!(npmrc_entry_is_supported("hoistworkspacepackages"));
    }

    #[test]
    fn resolve_aliases_from_alias() {
        let aliases = resolve_aliases("auto-install-peers");
        assert!(aliases.iter().any(|a| a == "auto-install-peers"));
        assert!(aliases.iter().any(|a| a == "autoInstallPeers"));
    }

    #[test]
    fn resolve_aliases_registry_excludes_template_keys() {
        let aliases = resolve_aliases("registry");
        assert_eq!(aliases, vec!["registry".to_string()]);
        for a in &aliases {
            assert!(is_literal_alias(a), "leaked template alias: {a}");
        }
    }

    #[test]
    fn resolve_aliases_template_input_is_identity() {
        for template in [
            "@scope:registry",
            "//registry.example.com/:_authToken",
            "//registry.example.com/:_auth",
        ] {
            assert_eq!(
                resolve_aliases(template),
                vec![template.to_string()],
                "{template} should be identity, not registries-grouped"
            );
        }
    }

    #[test]
    fn is_literal_alias_recognizes_templates() {
        assert!(is_literal_alias("registry"));
        assert!(is_literal_alias("auto-install-peers"));
        assert!(!is_literal_alias("@scope:registry"));
        assert!(!is_literal_alias("//host/:_authToken"));
        assert!(!is_literal_alias("//host/:_auth"));
    }

    #[test]
    fn resolve_aliases_unknown_key_is_identity() {
        let aliases = resolve_aliases("//registry.example.com/:_authToken");
        assert_eq!(
            aliases,
            vec!["//registry.example.com/:_authToken".to_string()]
        );
    }

    #[test]
    fn preferred_write_key_keeps_user_typed_alias() {
        let aliases = vec![
            "auto-install-peers".to_string(),
            "autoInstallPeers".to_string(),
        ];
        assert_eq!(
            set_cmd::preferred_write_key("autoInstallPeers", &aliases),
            "autoInstallPeers"
        );
        assert_eq!(
            set_cmd::preferred_write_key("auto-install-peers", &aliases),
            "auto-install-peers"
        );
    }

    #[test]
    fn preferred_write_key_falls_back_to_first_alias() {
        let aliases = vec![
            "auto-install-peers".to_string(),
            "autoInstallPeers".to_string(),
        ];
        assert_eq!(
            set_cmd::preferred_write_key("something-else", &aliases),
            "auto-install-peers"
        );
    }
}
