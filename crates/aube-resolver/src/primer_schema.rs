use rkyv::{Archive, Deserialize as RkyvDeserialize, Serialize as RkyvSerialize};

#[derive(Archive, Clone, RkyvSerialize, RkyvDeserialize, serde::Deserialize)]
pub(crate) struct Seed {
    // Primers before schema 5 also carried the response's etag (`e`) and
    // last-modified (`lm`). A seed holds only the newest releases, so
    // validators for the whole document must not travel with it; serde
    // ignores those keys.
    #[serde(rename = "p")]
    pub(super) packument: PrimerPackument,
}

#[derive(Archive, Clone, RkyvSerialize, RkyvDeserialize, serde::Deserialize)]
pub(super) struct PrimerPackument {
    #[serde(rename = "n")]
    pub(super) name: String,
    #[serde(default, rename = "m")]
    pub(super) modified: Option<String>,
    #[serde(default, rename = "d")]
    pub(super) dist_tags: std::collections::BTreeMap<String, String>,
    #[serde(default, rename = "v")]
    pub(super) versions: Vec<PrimerVersion>,
    /// Every other release the registry listed, without metadata, so the
    /// resolver can tell whether a carried release is the registry's pick.
    /// One newline-separated string rather than a list: each list entry
    /// would add a relative pointer that compresses poorly, about a quarter
    /// of the embedded primer's size for these lists.
    #[serde(default, rename = "o", deserialize_with = "deserialize_lines")]
    pub(super) omitted: String,
    /// Omitted releases the registry marks deprecated, in the same form.
    #[serde(default, rename = "od", deserialize_with = "deserialize_lines")]
    pub(super) omitted_deprecated: String,
    /// For each trust-evidence rank, the earliest release of the package's
    /// whole history that carried it. `versions` holds only the newest
    /// releases, so without these `trustPolicy=no-downgrade` would miss
    /// evidence on the releases the seed leaves out.
    #[serde(default, rename = "tr")]
    pub(super) trust: Option<PrimerTrustAnchors>,
}

/// Indexed by rank minus one: provenance, trusted publisher, staged publish.
#[derive(Archive, Clone, RkyvSerialize, RkyvDeserialize, serde::Deserialize)]
pub(super) struct PrimerTrustAnchors {
    /// Over every release.
    #[serde(default, rename = "a")]
    pub(super) all: Vec<Option<PrimerTrustAnchor>>,
    /// Over stable releases only, which is what a stable pick compares.
    #[serde(default, rename = "s")]
    pub(super) stable: Vec<Option<PrimerTrustAnchor>>,
}

#[derive(Archive, Clone, RkyvSerialize, RkyvDeserialize, serde::Deserialize)]
pub(super) struct PrimerTrustAnchor {
    #[serde(rename = "v")]
    pub(super) version: String,
    #[serde(rename = "t")]
    pub(super) published_at: String,
}

fn deserialize_lines<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let lines = <Vec<String> as serde::Deserialize>::deserialize(deserializer)?;
    if lines
        .iter()
        .any(|line| line.is_empty() || line.contains('\n'))
    {
        return Err(serde::de::Error::custom(
            "release versions must be non-empty single lines",
        ));
    }
    Ok(lines.join("\n"))
}

#[derive(Archive, Clone, RkyvSerialize, RkyvDeserialize, serde::Deserialize)]
pub(super) struct PrimerVersion {
    #[serde(rename = "v")]
    pub(super) version: String,
    #[serde(default, rename = "t")]
    pub(super) published_at: Option<String>,
    #[serde(default, rename = "m")]
    pub(super) metadata: PrimerVersionMetadata,
}

#[derive(Archive, Clone, Default, RkyvSerialize, RkyvDeserialize, serde::Deserialize)]
pub(super) struct PrimerVersionMetadata {
    #[serde(default, rename = "d")]
    pub(super) dependencies: std::collections::BTreeMap<String, String>,
    #[serde(default, rename = "p")]
    pub(super) peer_dependencies: std::collections::BTreeMap<String, String>,
    #[serde(default, rename = "pm")]
    pub(super) peer_dependencies_meta: std::collections::BTreeMap<String, PrimerPeerDepMeta>,
    #[serde(default, rename = "o")]
    pub(super) optional_dependencies: std::collections::BTreeMap<String, String>,
    #[serde(default, rename = "b")]
    pub(super) bundled_dependencies: Option<PrimerBundledDependencies>,
    #[serde(default, rename = "dt")]
    pub(super) dist: Option<PrimerDist>,
    #[serde(default)]
    pub(super) os: Vec<String>,
    #[serde(default)]
    pub(super) cpu: Vec<String>,
    #[serde(default)]
    pub(super) libc: Vec<String>,
    #[serde(default, rename = "e")]
    pub(super) engines: std::collections::BTreeMap<String, String>,
    #[serde(default, rename = "l")]
    pub(super) license: Option<String>,
    #[serde(default, rename = "f")]
    pub(super) funding_url: Option<String>,
    #[serde(default)]
    pub(super) bin: std::collections::BTreeMap<String, String>,
    #[serde(default, rename = "h")]
    pub(super) has_install_script: bool,
    #[serde(default, rename = "x")]
    pub(super) deprecated: Option<String>,
    #[serde(default, rename = "u")]
    pub(super) trusted_publisher: bool,
    /// `_npmUser.approver` was set: a staged publish, the strongest trust
    /// evidence `trustPolicy=no-downgrade` compares.
    #[serde(default, rename = "ap")]
    pub(super) approver: bool,
}

#[derive(Archive, Clone, RkyvSerialize, RkyvDeserialize, serde::Deserialize)]
pub(super) struct PrimerPeerDepMeta {
    #[serde(default)]
    pub(super) optional: bool,
}

#[derive(Archive, Clone, RkyvSerialize, RkyvDeserialize, serde::Deserialize)]
#[serde(untagged)]
pub(super) enum PrimerBundledDependencies {
    List(Vec<String>),
    All(bool),
}

#[derive(Archive, Clone, RkyvSerialize, RkyvDeserialize, serde::Deserialize)]
pub(super) struct PrimerDist {
    /// `None` for npm publishes whose tarball URL matches the
    /// deterministic `{registry}/{name}/-/{unscoped}-{version}.tgz`
    /// pattern (the generator omits the field). Carried explicitly
    /// only for the legacy outliers (e.g. `handlebars@1.0.2-beta`
    /// publishes as `handlebars-1.0.2beta.tgz`) that diverge.
    #[serde(default, rename = "t")]
    pub(super) tarball: Option<String>,
    #[serde(default, rename = "i")]
    pub(super) integrity: Option<String>,
    /// SHA-1 digest behind `dist.shasum`, kept as raw bytes: hex text
    /// would cost ~35% more in the embedded blob, since a digest does
    /// not compress. The generator emits it as 40 hex characters.
    #[serde(default, rename = "s", deserialize_with = "deserialize_sha1_hex")]
    pub(super) shasum: Option<[u8; 20]>,
    #[serde(default, rename = "a")]
    pub(super) provenance: bool,
}

fn deserialize_sha1_hex<'de, D>(deserializer: D) -> Result<Option<[u8; 20]>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(hex) = <Option<String> as serde::Deserialize>::deserialize(deserializer)? else {
        return Ok(None);
    };
    if hex.len() != 40 {
        return Err(serde::de::Error::custom("shasum must be 40 hex characters"));
    }
    let mut digest = [0_u8; 20];
    for (i, out) in digest.iter_mut().enumerate() {
        *out = hex
            .get(i * 2..i * 2 + 2)
            .and_then(|pair| u8::from_str_radix(pair, 16).ok())
            .ok_or_else(|| serde::de::Error::custom("shasum must be hex"))?;
    }
    Ok(Some(digest))
}
