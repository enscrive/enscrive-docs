//! Trust sphere definitions and fail-closed visibility filtering for Organic
//! Enscrive Docs.
//!
//! Documents exported from Enscrive Canvas declare a `sphere` in YAML
//! frontmatter (`public` | `internal-dev` | `operator-enclave`) and optional
//! `required_capabilities` (e.g. `["docs:read", "ops:enclave"]`).
//!
//! Enforcement is **fail-closed**:
//! - [`SphereFilter::default()`] strictly allows only [`Sphere::Public`].
//! - Any document with an unrecognized `sphere` or malformed frontmatter block
//!   records a `sphere_error` and is rejected by every filter.

use crate::markdown::Frontmatter;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

/// Trust-demark visibility sphere for a documentation page or portal build.
///
/// Ordered from least restricted (`Public`) to most restricted
/// (`OperatorEnclave`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum Sphere {
    #[default]
    Public,
    InternalDev,
    OperatorEnclave,
}

impl Sphere {
    /// Parse a canonical sphere name (`public`, `internal-dev`,
    /// `operator-enclave`). Trims whitespace and matches ASCII
    /// case-insensitively. Rejects all other values (fail-closed).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "public" => Ok(Self::Public),
            "internal-dev" => Ok(Self::InternalDev),
            "operator-enclave" => Ok(Self::OperatorEnclave),
            other => Err(format!(
                "unknown sphere \"{other}\" (expected one of: public, internal-dev, operator-enclave)"
            )),
        }
    }

    /// Canonical kebab-case identifier matching YAML frontmatter and CLI flags.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::InternalDev => "internal-dev",
            Self::OperatorEnclave => "operator-enclave",
        }
    }

    /// Human-readable label rendered on portal sphere badges.
    pub fn label(self) -> &'static str {
        match self {
            Self::Public => "Public",
            Self::InternalDev => "Internal Dev",
            Self::OperatorEnclave => "Operator Enclave",
        }
    }

    /// Cumulative visibility set for a portal built at this sphere tier:
    /// - `Public` → `[Public]`
    /// - `InternalDev` → `[Public, InternalDev]`
    /// - `OperatorEnclave` → `[Public, InternalDev, OperatorEnclave]`
    pub fn visible_spheres(self) -> Vec<Sphere> {
        match self {
            Self::Public => vec![Self::Public],
            Self::InternalDev => vec![Self::Public, Self::InternalDev],
            Self::OperatorEnclave => {
                vec![Self::Public, Self::InternalDev, Self::OperatorEnclave]
            }
        }
    }
}

impl fmt::Display for Sphere {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Sphere {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Fail-closed allowlist controlling which trust spheres are admitted into a
/// rendered portal, search index, or ingest batch.
///
/// [`SphereFilter::default()`] strictly admits only [`Sphere::Public`] so
/// `internal-dev` and `operator-enclave` pages never leak into a public site
/// by accident.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SphereFilter {
    allowed: BTreeSet<Sphere>,
}

impl Default for SphereFilter {
    fn default() -> Self {
        Self::public_only()
    }
}

impl SphereFilter {
    /// Strict fail-closed default: allows only `Sphere::Public`.
    pub fn public_only() -> Self {
        let mut allowed = BTreeSet::new();
        allowed.insert(Sphere::Public);
        Self { allowed }
    }

    /// Cumulative tier filter for a portal targeting `max_sphere`:
    /// - `public` → `{public}`
    /// - `internal-dev` → `{public, internal-dev}`
    /// - `operator-enclave` → `{public, internal-dev, operator-enclave}`
    pub fn for_sphere(max_sphere: Sphere) -> Self {
        Self {
            allowed: max_sphere.visible_spheres().into_iter().collect(),
        }
    }

    /// Construct from an explicit set of allowed spheres.
    pub fn from_allowed_spheres<I: IntoIterator<Item = Sphere>>(spheres: I) -> Self {
        Self {
            allowed: spheres.into_iter().collect(),
        }
    }

    /// Parse an explicit list of sphere names (`["public", "internal-dev"]`).
    /// Fails closed on an empty list or any unrecognized sphere name.
    pub fn parse_allowed_spheres<S: AsRef<str>>(names: &[S]) -> Result<Self, String> {
        if names.is_empty() {
            return Err(
                "allowed_spheres must not be empty (expected one or more of: public, internal-dev, operator-enclave)"
                    .to_string(),
            );
        }
        let mut allowed = BTreeSet::new();
        for name in names {
            allowed.insert(Sphere::parse(name.as_ref())?);
        }
        Ok(Self { allowed })
    }

    /// Returns `true` if `sphere` is permitted by this filter.
    pub fn allows(&self, sphere: Sphere) -> bool {
        self.allowed.contains(&sphere)
    }

    /// Returns `true` if a document with `frontmatter` is permitted.
    /// Always returns `false` when frontmatter recorded a `sphere_error`
    /// (fail-closed).
    pub fn allows_frontmatter(&self, frontmatter: &Frontmatter) -> bool {
        if frontmatter.sphere_error.is_some() {
            return false;
        }
        self.allows(frontmatter.sphere)
    }

    /// Ordered list of allowed spheres (from least to most restricted).
    pub fn allowed_spheres(&self) -> Vec<Sphere> {
        self.allowed.iter().copied().collect()
    }

    /// Highest-privilege sphere admitted by this filter.
    pub fn highest_sphere(&self) -> Option<Sphere> {
        self.allowed.iter().next_back().copied()
    }

    /// `true` when this filter admits any non-public sphere (`internal-dev`
    /// or `operator-enclave`), indicating an internal or operator portal where
    /// trust demark badges should always be rendered.
    pub fn is_non_public_portal(&self) -> bool {
        self.allowed.iter().any(|s| *s != Sphere::Public)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_spheres_and_rejects_unknown() {
        assert_eq!(Sphere::parse("public").unwrap(), Sphere::Public);
        assert_eq!(Sphere::parse("INTERNAL-DEV").unwrap(), Sphere::InternalDev);
        assert_eq!(
            Sphere::parse("  operator-enclave \n").unwrap(),
            Sphere::OperatorEnclave
        );
        assert!(Sphere::parse("internal_dev").is_err());
        assert!(Sphere::parse("secret").is_err());
        assert!(Sphere::parse("").is_err());
    }

    #[test]
    fn default_filter_is_strictly_public_only() {
        let filter = SphereFilter::default();
        assert_eq!(filter.allowed_spheres(), vec![Sphere::Public]);
        assert!(filter.allows(Sphere::Public));
        assert!(!filter.allows(Sphere::InternalDev));
        assert!(!filter.allows(Sphere::OperatorEnclave));
        assert!(!filter.is_non_public_portal());
    }

    #[test]
    fn hierarchical_tier_filters_enforce_isolation() {
        let public = SphereFilter::for_sphere(Sphere::Public);
        assert!(public.allows(Sphere::Public));
        assert!(!public.allows(Sphere::InternalDev));
        assert!(!public.allows(Sphere::OperatorEnclave));

        let internal = SphereFilter::for_sphere(Sphere::InternalDev);
        assert!(internal.allows(Sphere::Public));
        assert!(internal.allows(Sphere::InternalDev));
        assert!(!internal.allows(Sphere::OperatorEnclave));
        assert!(internal.is_non_public_portal());

        let enclave = SphereFilter::for_sphere(Sphere::OperatorEnclave);
        assert!(enclave.allows(Sphere::Public));
        assert!(enclave.allows(Sphere::InternalDev));
        assert!(enclave.allows(Sphere::OperatorEnclave));
        assert!(enclave.is_non_public_portal());
    }

    #[test]
    fn parse_allowed_spheres_fails_closed_on_empty_or_invalid() {
        assert!(SphereFilter::parse_allowed_spheres::<&str>(&[]).is_err());
        assert!(SphereFilter::parse_allowed_spheres(&["public", "enclave"]).is_err());
        let parsed = SphereFilter::parse_allowed_spheres(&["public", "internal-dev"]).unwrap();
        assert_eq!(
            parsed.allowed_spheres(),
            vec![Sphere::Public, Sphere::InternalDev]
        );
    }

    #[test]
    fn frontmatter_with_sphere_error_is_rejected_even_in_enclave() {
        let fm = Frontmatter {
            sphere: Sphere::OperatorEnclave,
            sphere_error: Some("unknown sphere".into()),
            ..Default::default()
        };
        assert!(!SphereFilter::for_sphere(Sphere::Public).allows_frontmatter(&fm));
        assert!(!SphereFilter::for_sphere(Sphere::InternalDev).allows_frontmatter(&fm));
        assert!(!SphereFilter::for_sphere(Sphere::OperatorEnclave).allows_frontmatter(&fm));
    }
}
