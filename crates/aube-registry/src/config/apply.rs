use base64::Engine as _;
use std::collections::BTreeSet;
use std::path::PathBuf;

use super::env::env_any;
use super::token::sanitize_token_helper;
use super::types::{AuthConfig, NpmConfig, NpmrcSource};
use super::url::{
    is_public_npmjs_url, lookup_by_uri_prefix, normalize_npmrc_uri_key, normalize_registry_url,
    package_scope, registry_uri_key,
};
use super::util::{non_empty, pem_value, proxy_url};

impl NpmConfig {
    /// Register default scope→registry mappings that aube ships with
    /// out of the box. Currently only `@jsr` → <https://npm.jsr.io/>,
    /// which lets `jsr:` specs work without the user touching `.npmrc`.
    /// User-provided `.npmrc` entries win — `apply` has already run by
    /// the time we get here, so we only fill in gaps.
    pub(super) fn apply_builtin_scoped_defaults(&mut self) {
        self.scoped_registries
            .entry(crate::jsr::JSR_NPM_SCOPE.to_string())
            .or_insert_with(|| crate::jsr::JSR_DEFAULT_REGISTRY.to_string());
    }

    /// Fallback-only: populate proxy/no_proxy from the standard
    /// `HTTPS_PROXY` / `HTTP_PROXY` / `NO_PROXY` environment variables
    /// when the `.npmrc` layer didn't already set them. A value from
    /// `.npmrc` wins over env so project configuration stays explicit.
    /// Resolve proxy/no_proxy fields using the same precedence
    /// chain pnpm's config reader applies (see
    /// `config/reader/src/index.ts` lines 559-568 in the pnpm
    /// repo):
    ///
    /// - `httpsProxy` ← `.npmrc httpsProxy` ?? `.npmrc proxy` ??
    ///   env `HTTPS_PROXY`/`https_proxy`
    /// - `httpProxy` ← `.npmrc httpProxy` ?? resolved `httpsProxy`
    ///   ?? env `HTTP_PROXY`/`http_proxy` ?? env `PROXY`/`proxy`
    /// - `noProxy` ← `.npmrc noProxy` ?? env `NO_PROXY`/`no_proxy`
    ///
    /// Note that `httpsProxy` does **not** fall back to
    /// `HTTP_PROXY`: pnpm (and npm) only inherit the HTTP proxy
    /// downward into HTTPS, never upward. The `httpProxy` field
    /// *does* inherit whatever `httpsProxy` resolved to, so a
    /// single `https-proxy=...` line in `.npmrc` configures both.
    pub fn apply_proxy_env(&mut self) {
        if self.https_proxy.is_none() {
            self.https_proxy = match self.npmrc_proxy.as_deref() {
                Some("false") => None,
                Some(_) => self.npmrc_proxy.clone(),
                None => env_any(&["HTTPS_PROXY", "https_proxy"]),
            };
        }
        if self.http_proxy.is_none() {
            self.http_proxy = self.https_proxy.clone();
            if self.http_proxy.is_none() && self.npmrc_proxy.as_deref() != Some("false") {
                self.http_proxy =
                    env_any(&["HTTP_PROXY", "http_proxy"]).or_else(|| env_any(&["PROXY", "proxy"]));
            }
        }
        if self.no_proxy.is_none() {
            self.no_proxy = env_any(&["NO_PROXY", "no_proxy"]);
        }
    }

    /// Get the registry URL for a given package name.
    pub fn registry_for(&self, package_name: &str) -> &str {
        if let Some(scope) = package_scope(package_name)
            && let Some(url) = self.scoped_registries.get(&scope.to_lowercase())
        {
            return url;
        }
        &self.registry
    }

    /// True when `package_name` resolves through the public
    /// `registry.npmjs.org` registry. Used by supply-chain gates
    /// (`crates/aube/src/commands/add_supply_chain.rs`) to skip
    /// public-only signals (OSV `MAL-*` advisories, npmjs weekly
    /// downloads) on packages a private/internal registry is the
    /// source of truth for. The default registry being swapped out
    /// (`registry=https://internal.example/`) or a scoped override
    /// (`@myorg:registry=https://...`) both cause this to return
    /// `false` so internal packages don't trip the gates.
    ///
    /// Debug builds also count the registry named by
    /// `AUBE_TEST_PUBLIC_REGISTRY` as public, so the bats suite can run
    /// these gates against its local Verdaccio. Release builds ignore the
    /// variable, so no setting can make a shipped binary treat a private
    /// registry's packages as public ones.
    pub fn is_public_npmjs(&self, package_name: &str) -> bool {
        let registry = self.registry_for(package_name);
        #[cfg(debug_assertions)]
        if let Ok(test_registry) = std::env::var("AUBE_TEST_PUBLIC_REGISTRY")
            && registry_uri_key(&normalize_registry_url(&test_registry))
                == registry_uri_key(&normalize_registry_url(registry))
        {
            return true;
        }
        is_public_npmjs_url(registry)
    }

    /// Get the auth token for a given registry URL.
    pub fn auth_token_for(&self, registry_url: &str) -> Option<&str> {
        self.registry_config_for(registry_url)
            .and_then(|auth| auth.auth_token.as_deref())
    }

    /// Check authentication without constructing HTTP clients or loading TLS
    /// material. A configured token helper is executed, just as for a request;
    /// a missing, failing, or empty helper does not count as resolved auth.
    pub fn has_resolved_auth_for(&self, registry_url: &str) -> bool {
        self.auth_token_for(registry_url).is_some()
            || self
                .token_helper_for(registry_url)
                .and_then(super::token::run_token_helper)
                .is_some()
            || self.basic_auth_for(registry_url).is_some()
    }

    /// Get the auth token for a package request, preferring
    /// scope-specific credentials when `.npmrc` configured
    /// `//registry/:@scope:_authToken=...`.
    pub fn auth_token_for_package(&self, registry_url: &str, package_name: &str) -> Option<&str> {
        self.registry_config_for_package(registry_url, package_name)
            .and_then(|auth| auth.auth_token.as_deref())
    }

    pub fn token_helper_for(&self, registry_url: &str) -> Option<&str> {
        self.registry_config_for(registry_url)
            .and_then(|auth| auth.token_helper.as_deref())
    }

    /// Get the basic auth (_auth) for a given registry URL.
    pub fn basic_auth_for(&self, registry_url: &str) -> Option<String> {
        self.basic_auth_from_config(self.registry_config_for(registry_url)?)
    }

    pub fn basic_auth_for_package(&self, registry_url: &str, package_name: &str) -> Option<String> {
        self.basic_auth_from_config(self.registry_config_for_package(registry_url, package_name)?)
    }

    fn basic_auth_from_config(&self, auth: &AuthConfig) -> Option<String> {
        if let Some(ref a) = auth.auth {
            return Some(a.clone());
        }
        let username = auth.username.as_ref()?;
        let password = auth.password.as_ref()?;
        let password = base64::engine::general_purpose::STANDARD
            .decode(password)
            .ok()?;
        let mut raw = Vec::with_capacity(username.len() + 1 + password.len());
        raw.extend_from_slice(username.as_bytes());
        raw.push(b':');
        raw.extend_from_slice(&password);
        Some(base64::engine::general_purpose::STANDARD.encode(raw))
    }

    pub fn registry_config_for(&self, registry_url: &str) -> Option<&AuthConfig> {
        let uri_key = registry_uri_key(registry_url);
        lookup_by_uri_prefix(&self.auth_by_uri, &uri_key)
    }

    pub fn registry_config_for_package(
        &self,
        registry_url: &str,
        package_name: &str,
    ) -> Option<&AuthConfig> {
        if let Some((_, _, auth)) =
            self.scoped_config_for_package_matching(registry_url, package_name, |auth| {
                has_credential_material(auth)
            })
        {
            return Some(auth);
        }
        self.registry_config_for(registry_url)
    }

    pub(crate) fn scoped_tls_config_for_package(
        &self,
        registry_url: &str,
        package_name: &str,
    ) -> Option<(&str, &str, &AuthConfig)> {
        self.scoped_config_for_package_matching(
            registry_url,
            package_name,
            AuthConfig::has_tls_material,
        )
    }

    fn scoped_config_for_package_matching(
        &self,
        registry_url: &str,
        package_name: &str,
        matches: impl Fn(&AuthConfig) -> bool,
    ) -> Option<(&str, &str, &AuthConfig)> {
        if let Some(scope) = package_scope(package_name) {
            let scope = scope.to_lowercase();
            let uri_key = registry_uri_key(registry_url);
            if let Some((_, prefix, scope, auth)) = self
                .scoped_auth_by_uri
                .iter()
                .filter_map(|(prefix, auth_by_scope)| {
                    if uri_key_matches_prefix(&uri_key, prefix) {
                        auth_by_scope.get_key_value(&scope).map(|(scope, auth)| {
                            (prefix.len(), prefix.as_str(), scope.as_str(), auth)
                        })
                    } else {
                        None
                    }
                })
                .filter(|(_, _, _, auth)| matches(auth))
                .max_by_key(|(prefix_len, _, _, _)| *prefix_len)
            {
                return Some((prefix, scope, auth));
            }
        }
        None
    }

    /// Test-only compatibility shim. Production code must go through
    /// `apply_tagged` with real source tags so the subprocess-settings
    /// gate fires correctly. Tests that legitimately emulate a
    /// user-scope-only environment can use this helper to avoid
    /// rewriting every fixture.
    #[cfg(test)]
    pub(super) fn apply(&mut self, entries: Vec<(String, String)>) {
        self.apply_tagged(
            entries
                .into_iter()
                .map(|(k, v)| (NpmrcSource::User, k, v))
                .collect(),
        );
    }

    pub(super) fn apply_tagged(&mut self, entries: Vec<(NpmrcSource, String, String)>) {
        let mut user_registry = "https://registry.npmjs.org/".to_string();
        let mut pnpm_auth_registry = "https://registry.npmjs.org/".to_string();
        let mut project_registry = "https://registry.npmjs.org/".to_string();
        let mut npmrc_auth_file_registry = "https://registry.npmjs.org/".to_string();
        let mut env_registry = "https://registry.npmjs.org/".to_string();

        for (source, key, value) in &entries {
            if key == "registry" {
                *source_registry_mut(
                    *source,
                    &mut user_registry,
                    &mut pnpm_auth_registry,
                    &mut project_registry,
                    &mut npmrc_auth_file_registry,
                    &mut env_registry,
                ) = normalize_registry_url(value);
            }
        }

        let mut explicit_uri_fields = BTreeSet::new();
        for (source, key, value) in entries {
            if source.is_project_controlled() && auth_entry_contains_env_ref(&key, &value) {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_UNTRUSTED_AUTH_ENV,
                    "ignoring auth setting {key:?} from untrusted source {source:?}: project-controlled `.npmrc` cannot expand environment variables in auth config"
                );
                continue;
            }
            if key == "registry" {
                self.registry = normalize_registry_url(&value);
            } else if key == "_authToken" {
                let registry = source_registry(
                    source,
                    &user_registry,
                    &pnpm_auth_registry,
                    &project_registry,
                    &npmrc_auth_file_registry,
                    &env_registry,
                );
                self.rescope_unscoped_registry_setting(
                    source,
                    registry,
                    "_authToken",
                    explicit_uri_fields.contains(&(
                        registry_uri_key(registry),
                        canonical_rescoped_suffix("_authToken").unwrap_or("_authToken"),
                    )),
                    |auth| auth.auth_token = Some(value),
                );
            } else if key == "_auth" {
                let registry = source_registry(
                    source,
                    &user_registry,
                    &pnpm_auth_registry,
                    &project_registry,
                    &npmrc_auth_file_registry,
                    &env_registry,
                );
                self.rescope_unscoped_registry_setting(
                    source,
                    registry,
                    "_auth",
                    explicit_uri_fields.contains(&(
                        registry_uri_key(registry),
                        canonical_rescoped_suffix("_auth").unwrap_or("_auth"),
                    )),
                    |auth| auth.auth = Some(value),
                );
            } else if key == "username" {
                let registry = source_registry(
                    source,
                    &user_registry,
                    &pnpm_auth_registry,
                    &project_registry,
                    &npmrc_auth_file_registry,
                    &env_registry,
                );
                self.rescope_unscoped_registry_setting(
                    source,
                    registry,
                    "username",
                    explicit_uri_fields.contains(&(
                        registry_uri_key(registry),
                        canonical_rescoped_suffix("username").unwrap_or("username"),
                    )),
                    |auth| auth.username = Some(value),
                );
            } else if key == "_password" {
                let registry = source_registry(
                    source,
                    &user_registry,
                    &pnpm_auth_registry,
                    &project_registry,
                    &npmrc_auth_file_registry,
                    &env_registry,
                );
                self.rescope_unscoped_registry_setting(
                    source,
                    registry,
                    "_password",
                    explicit_uri_fields.contains(&(
                        registry_uri_key(registry),
                        canonical_rescoped_suffix("_password").unwrap_or("_password"),
                    )),
                    |auth| auth.password = Some(value),
                );
            } else if matches!(key.as_str(), "cert" | "key") {
                let suffix = key.clone();
                let registry = source_registry(
                    source,
                    &user_registry,
                    &pnpm_auth_registry,
                    &project_registry,
                    &npmrc_auth_file_registry,
                    &env_registry,
                );
                let explicit_uri_field = explicit_uri_fields.contains(&(
                    registry_uri_key(registry),
                    canonical_rescoped_suffix(&suffix).unwrap_or(suffix.as_str()),
                ));
                self.rescope_unscoped_registry_setting(
                    source,
                    registry,
                    &suffix,
                    explicit_uri_field,
                    |auth| {
                        if suffix == "cert" {
                            auth.tls.cert = Some(pem_value(value));
                        } else {
                            auth.tls.key = Some(pem_value(value));
                        }
                    },
                );
            } else if matches!(key.as_str(), "tokenHelper" | "token-helper") {
                if !source.is_trusted_for_subprocess_settings() {
                    tracing::warn!(
                        code = aube_codes::warnings::WARN_AUBE_UNTRUSTED_TOKEN_HELPER,
                        "ignoring tokenHelper from untrusted source {source:?}: committed `.npmrc` cannot set this"
                    );
                    continue;
                }
                let Some(sanitized) = sanitize_token_helper(&value) else {
                    tracing::warn!(
                        code = aube_codes::warnings::WARN_AUBE_INVALID_TOKEN_HELPER,
                        "ignoring tokenHelper: value is not a bare absolute path: {value:?}"
                    );
                    continue;
                };
                let registry = source_registry(
                    source,
                    &user_registry,
                    &pnpm_auth_registry,
                    &project_registry,
                    &npmrc_auth_file_registry,
                    &env_registry,
                );
                self.rescope_unscoped_registry_setting(
                    source,
                    registry,
                    "tokenHelper",
                    explicit_uri_fields.contains(&(
                        registry_uri_key(registry),
                        canonical_rescoped_suffix("tokenHelper").unwrap_or("tokenHelper"),
                    )),
                    |auth| auth.token_helper = Some(sanitized),
                );
            } else if matches!(
                key.as_str(),
                "https-proxy"
                    | "httpsProxy"
                    | "http-proxy"
                    | "httpProxy"
                    | "proxy"
                    | "noproxy"
                    | "noProxy"
                    | "no-proxy"
            ) {
                // Proxies redirect every registry request through a
                // third party for the rest of the process. A
                // project-committed `.npmrc` must not be able to set
                // that for everyone who clones the repository, same
                // trust gate `strict-ssl` and `tokenHelper` already
                // apply.
                if !source.is_trusted_for_subprocess_settings() {
                    tracing::warn!(
                        code = aube_codes::warnings::WARN_AUBE_UNTRUSTED_PROXY,
                        "ignoring {key} from untrusted source {source:?}: committed `.npmrc` cannot set registry proxies"
                    );
                } else {
                    match key.as_str() {
                        "https-proxy" | "httpsProxy" => {
                            self.https_proxy = proxy_url(value);
                        }
                        "http-proxy" | "httpProxy" => {
                            self.http_proxy = proxy_url(value);
                        }
                        "proxy" => {
                            // pnpm treats `.npmrc proxy=` as the
                            // fallback source for `httpsProxy` (and,
                            // transitively, `httpProxy`) — not as a
                            // direct alias for `httpProxy`. See the
                            // `apply_proxy_env` resolution chain.
                            self.npmrc_proxy = non_empty(value);
                        }
                        _ => {
                            self.no_proxy = proxy_url(value);
                        }
                    }
                }
            } else if matches!(key.as_str(), "strict-ssl" | "strictSsl") {
                if let Some(b) = aube_settings::parse_bool(&value) {
                    // strict-ssl=false kills TLS cert validation for
                    // the whole client. A project-committed .npmrc
                    // must never flip this for the whole install. Only
                    // user or global scope can disable validation.
                    // Same trust gate tokenHelper already uses.
                    if !b && !source.is_trusted_for_subprocess_settings() {
                        tracing::warn!(
                            code = aube_codes::warnings::WARN_AUBE_UNTRUSTED_STRICT_SSL_DISABLE,
                            "ignoring strict-ssl=false: {source:?} source is not trusted (committed `.npmrc` cannot disable TLS validation)"
                        );
                    } else {
                        self.strict_ssl = b;
                    }
                }
            } else if matches!(key.as_str(), "local-address" | "localAddress") {
                match value.trim().parse::<std::net::IpAddr>() {
                    Ok(ip) => self.local_address = Some(ip),
                    Err(e) => tracing::warn!(
                        code = aube_codes::warnings::WARN_AUBE_INVALID_LOCAL_ADDRESS,
                        "ignoring invalid local-address {value:?}: {e}"
                    ),
                }
            } else if key == "maxsockets" {
                match value.trim().parse::<usize>() {
                    Ok(n) if n > 0 => self.max_sockets = Some(n),
                    Ok(_) => tracing::warn!(
                        code = aube_codes::warnings::WARN_AUBE_INVALID_MAXSOCKETS,
                        "ignoring maxsockets=0"
                    ),
                    Err(e) => tracing::warn!(
                        code = aube_codes::warnings::WARN_AUBE_INVALID_MAXSOCKETS,
                        "ignoring invalid maxsockets {value:?}: {e}"
                    ),
                }
            } else if matches!(key.as_str(), "cafile" | "caFile") {
                // Top-level (unscoped) cafile — applies to all registries.
                // Diverges from the URI-scoped form in the `//` block
                // below; both can coexist and stack additively.
                self.cafile = Some(PathBuf::from(value));
            } else if matches!(key.as_str(), "ca" | "ca[]") {
                // Top-level inline PEM, single or array form. npm/pnpm
                // accept repeated `ca[]=...` lines to build up a list;
                // mirror that by pushing instead of replacing.
                self.ca.push(pem_value(value));
            } else if let Some(scope) = key.strip_suffix(":registry") {
                if scope.starts_with('@') {
                    self.scoped_registries
                        .insert(scope.to_lowercase(), normalize_registry_url(&value));
                }
            } else if key.starts_with("//") {
                // URI-specific config: //registry.url/:_authToken=TOKEN
                if let Some((uri, suffix)) = key.rsplit_once(':') {
                    let (uri, scope) = split_uri_scope_key(uri);
                    // Normalize so `//host:443/x/` and `//host/x/` collapse
                    // to the same key — matches what `registry_uri_key`
                    // produces on the lookup side after stripping the
                    // scheme's default port.
                    let uri_key = normalize_npmrc_uri_key(uri);
                    match suffix {
                        "_authToken" => {
                            let entry = auth_entry_for_uri(
                                &mut self.auth_by_uri,
                                &mut self.scoped_auth_by_uri,
                                &uri_key,
                                scope,
                            );
                            entry.auth_token = Some(value);
                            if scope.is_none() {
                                explicit_uri_fields.insert((uri_key, "_authToken"));
                            }
                        }
                        "_auth" => {
                            let entry = auth_entry_for_uri(
                                &mut self.auth_by_uri,
                                &mut self.scoped_auth_by_uri,
                                &uri_key,
                                scope,
                            );
                            entry.auth = Some(value);
                            if scope.is_none() {
                                explicit_uri_fields.insert((uri_key, "_auth"));
                            }
                        }
                        "username" => {
                            let entry = auth_entry_for_uri(
                                &mut self.auth_by_uri,
                                &mut self.scoped_auth_by_uri,
                                &uri_key,
                                scope,
                            );
                            entry.username = Some(value);
                            if scope.is_none() {
                                explicit_uri_fields.insert((uri_key, "username"));
                            }
                        }
                        "_password" => {
                            let entry = auth_entry_for_uri(
                                &mut self.auth_by_uri,
                                &mut self.scoped_auth_by_uri,
                                &uri_key,
                                scope,
                            );
                            entry.password = Some(value);
                            if scope.is_none() {
                                explicit_uri_fields.insert((uri_key, "_password"));
                            }
                        }
                        "tokenHelper" | "token-helper" => {
                            // CVE-2025-69262 (pnpm GHSA-2phv-j68v-wwqx)
                            // class: `tokenHelper` is spawned as
                            // `sh -c <value>` on unix or `cmd /C
                            // <value>` on Windows at the next authed
                            // registry request. Accept only from
                            // trusted sources and only when the
                            // value parses as a sanitized absolute
                            // path to an interpreter.
                            if !source.is_trusted_for_subprocess_settings() {
                                tracing::warn!(
                                    code = aube_codes::warnings::WARN_AUBE_UNTRUSTED_TOKEN_HELPER,
                                    "ignoring tokenHelper for {uri}: {source:?} source is not trusted for subprocess settings (committed `.npmrc` cannot set this)"
                                );
                                continue;
                            }
                            let Some(sanitized) = sanitize_token_helper(&value) else {
                                tracing::warn!(
                                    code = aube_codes::warnings::WARN_AUBE_INVALID_TOKEN_HELPER,
                                    "ignoring tokenHelper for {uri}: value is not a bare absolute path: {value:?}"
                                );
                                continue;
                            };
                            let entry = auth_entry_for_uri(
                                &mut self.auth_by_uri,
                                &mut self.scoped_auth_by_uri,
                                &uri_key,
                                scope,
                            );
                            entry.token_helper = Some(sanitized);
                            if scope.is_none() {
                                explicit_uri_fields.insert((uri_key, "tokenHelper"));
                            }
                        }
                        "ca" | "ca[]" => {
                            let entry = auth_entry_for_uri(
                                &mut self.auth_by_uri,
                                &mut self.scoped_auth_by_uri,
                                &uri_key,
                                scope,
                            );
                            entry.tls.ca.push(pem_value(value));
                        }
                        "cafile" | "caFile" => {
                            let entry = auth_entry_for_uri(
                                &mut self.auth_by_uri,
                                &mut self.scoped_auth_by_uri,
                                &uri_key,
                                scope,
                            );
                            entry.tls.cafile = Some(PathBuf::from(value));
                        }
                        "cert" => {
                            let entry = auth_entry_for_uri(
                                &mut self.auth_by_uri,
                                &mut self.scoped_auth_by_uri,
                                &uri_key,
                                scope,
                            );
                            entry.tls.cert = Some(pem_value(value));
                            if scope.is_none() {
                                explicit_uri_fields.insert((uri_key, "cert"));
                            }
                        }
                        "key" => {
                            let entry = auth_entry_for_uri(
                                &mut self.auth_by_uri,
                                &mut self.scoped_auth_by_uri,
                                &uri_key,
                                scope,
                            );
                            entry.tls.key = Some(pem_value(value));
                            if scope.is_none() {
                                explicit_uri_fields.insert((uri_key, "key"));
                            }
                        }
                        _ => {} // Ignore unknown suffixes for now
                    }
                }
            }
            // Generic pnpm settings (`auto-install-peers`, etc) are NOT
            // matched here — they're resolved by aube's settings
            // module against the raw entries, using the canonical
            // source list from settings.toml. Add a new branch here
            // only if the key maps to a registry-client concept.
        }
    }

    fn rescope_unscoped_registry_setting(
        &mut self,
        source: NpmrcSource,
        registry: &str,
        suffix: &str,
        explicit_uri_field_exists: bool,
        apply: impl FnOnce(&mut AuthConfig),
    ) {
        if explicit_uri_field_exists {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_UNSCOPED_AUTH_RESCOPED,
                "ignoring unscoped {suffix} from {source:?}: URI-scoped `{}:{suffix}` is already configured",
                registry_uri_key(registry)
            );
            return;
        }
        if matches!(source, NpmrcSource::Env | NpmrcSource::PnpmAuth) {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_UNSCOPED_AUTH_RESCOPED,
                "unscoped {suffix} from {source:?} was pinned to {registry}"
            );
        } else {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_UNSCOPED_AUTH_RESCOPED,
                "unscoped {suffix} from {source:?} was pinned to {registry}; write `{}:{suffix}=...` instead",
                registry_uri_key(registry)
            );
        }
        let entry = self
            .auth_by_uri
            .entry(registry_uri_key(registry))
            .or_default();
        apply(entry);
    }
}

fn has_credential_material(auth: &AuthConfig) -> bool {
    auth.auth_token.is_some()
        || auth.auth.is_some()
        || auth.token_helper.is_some()
        || (auth.username.is_some() && auth.password.is_some())
}

fn uri_key_matches_prefix(uri_key: &str, prefix: &str) -> bool {
    if uri_key == prefix || (uri_key.starts_with(prefix) && prefix.ends_with('/')) {
        return true;
    }
    uri_key
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn auth_entry_for_uri<'a>(
    auth_by_uri: &'a mut std::collections::BTreeMap<String, AuthConfig>,
    scoped_auth_by_uri: &'a mut std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, AuthConfig>,
    >,
    uri_key: &str,
    scope: Option<&str>,
) -> &'a mut AuthConfig {
    if let Some(scope) = scope {
        scoped_auth_by_uri
            .entry(uri_key.to_string())
            .or_default()
            .entry(scope.to_lowercase())
            .or_default()
    } else {
        auth_by_uri.entry(uri_key.to_string()).or_default()
    }
}

fn split_uri_scope_key(uri: &str) -> (&str, Option<&str>) {
    if let Some((base, scope)) = uri.rsplit_once(':')
        && scope.starts_with('@')
        && scope.len() > 1
        && !scope.contains('/')
    {
        return (base, Some(scope));
    }
    (uri, None)
}

fn canonical_rescoped_suffix(suffix: &str) -> Option<&'static str> {
    match suffix {
        "_authToken" => Some("_authToken"),
        "_auth" => Some("_auth"),
        "username" => Some("username"),
        "_password" => Some("_password"),
        "cert" => Some("cert"),
        "key" => Some("key"),
        "tokenHelper" | "token-helper" => Some("tokenHelper"),
        _ => None,
    }
}

fn source_registry<'a>(
    source: NpmrcSource,
    user: &'a str,
    pnpm_auth: &'a str,
    project: &'a str,
    npmrc_auth_file: &'a str,
    env: &'a str,
) -> &'a str {
    match source {
        NpmrcSource::User => user,
        NpmrcSource::PnpmAuth => pnpm_auth,
        NpmrcSource::Project => project,
        NpmrcSource::UserNpmrcAuthFile | NpmrcSource::ProjectNpmrcAuthFile => npmrc_auth_file,
        NpmrcSource::Env => env,
    }
}

fn source_registry_mut<'a>(
    source: NpmrcSource,
    user: &'a mut String,
    pnpm_auth: &'a mut String,
    project: &'a mut String,
    npmrc_auth_file: &'a mut String,
    env: &'a mut String,
) -> &'a mut String {
    match source {
        NpmrcSource::User => user,
        NpmrcSource::PnpmAuth => pnpm_auth,
        NpmrcSource::Project => project,
        NpmrcSource::UserNpmrcAuthFile | NpmrcSource::ProjectNpmrcAuthFile => npmrc_auth_file,
        NpmrcSource::Env => env,
    }
}

fn auth_entry_contains_env_ref(key: &str, value: &str) -> bool {
    auth_suffix(key).is_some_and(|suffix| {
        matches!(
            suffix,
            "_authToken" | "_auth" | "username" | "_password" | "cert" | "key"
        ) && (contains_env_ref(key) || contains_env_ref(value))
    })
}

fn auth_suffix(key: &str) -> Option<&str> {
    if matches!(
        key,
        "_authToken" | "_auth" | "username" | "_password" | "cert" | "key"
    ) {
        return Some(key);
    }
    key.rsplit_once(':').map(|(_, suffix)| suffix)
}

fn contains_env_ref(value: &str) -> bool {
    value.contains("${")
        && value
            .split_once("${")
            .is_some_and(|(_, rest)| rest.contains('}'))
}
