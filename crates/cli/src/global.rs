use clap::{Args, ValueEnum};
use enscrive_docs_core::Config;
use enscrive_docs_render::{Sphere, SphereFilter};
use std::path::PathBuf;

#[derive(Args, Clone, Debug)]
pub struct GlobalArgs {
    /// Path to enscrive-docs.toml. Defaults to the current directory.
    #[arg(long = "config", short = 'c', global = true)]
    pub config_path: Option<PathBuf>,

    /// API key (or set ENSCRIVE_API_KEY)
    #[arg(long = "api-key", env = "ENSCRIVE_API_KEY", global = true)]
    pub api_key: Option<String>,

    /// Base URL of the Enscrive API (default https://api.enscrive.io)
    #[arg(long = "endpoint", env = "ENSCRIVE_BASE_URL", global = true)]
    pub endpoint: Option<String>,

    /// Optional BYOK embedding provider key (X-Embedding-Provider-Key header)
    #[arg(
        long = "embedding-provider-key",
        env = "ENSCRIVE_EMBEDDING_PROVIDER_KEY",
        global = true
    )]
    pub embedding_provider_key: Option<String>,

    /// Named profile from ~/.config/enscrive/profiles.toml (overrides config file)
    #[arg(long = "profile", env = "ENSCRIVE_PROFILE", global = true)]
    pub profile: Option<String>,
}

/// CLI selector for the target visibility sphere tier.
///
/// Cumulative trust boundaries:
/// - `public` (fail-closed default): `["public"]` only
/// - `internal-dev`: `["public", "internal-dev"]`
/// - `operator-enclave`: `["public", "internal-dev", "operator-enclave"]`
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum SphereArg {
    /// Public documentation only (fail-closed default)
    #[value(name = "public")]
    Public,
    /// Public + internal-dev documentation
    #[value(name = "internal-dev")]
    InternalDev,
    /// Public + internal-dev + operator-enclave documentation
    #[value(name = "operator-enclave")]
    OperatorEnclave,
}

impl From<SphereArg> for Sphere {
    fn from(arg: SphereArg) -> Self {
        match arg {
            SphereArg::Public => Self::Public,
            SphereArg::InternalDev => Self::InternalDev,
            SphereArg::OperatorEnclave => Self::OperatorEnclave,
        }
    }
}

/// Resolve the active fail-closed [`SphereFilter`].
///
/// Precedence (highest wins):
/// 1. Explicit CLI `--sphere` (or `ENSCRIVE_DOCS_SPHERE` env var)
/// 2. `[serve] allowed_spheres` in `enscrive-docs.toml`
/// 3. Strict fail-closed default: `["public"]` only
pub fn resolve_sphere_filter(
    cli_sphere: Option<SphereArg>,
    cfg: &Config,
) -> Result<SphereFilter, String> {
    if let Some(sphere_arg) = cli_sphere {
        return Ok(SphereFilter::for_sphere(sphere_arg.into()));
    }
    if let Some(ref allowed) = cfg.serve.allowed_spheres {
        return SphereFilter::parse_allowed_spheres(allowed);
    }
    Ok(SphereFilter::public_only())
}

impl GlobalArgs {
    pub fn resolved_config_path(&self) -> PathBuf {
        match &self.config_path {
            Some(p) => p.clone(),
            None => std::env::current_dir()
                .map(|d| d.join(enscrive_docs_core::config::CONFIG_FILE_NAME))
                .unwrap_or_else(|_| PathBuf::from(enscrive_docs_core::config::CONFIG_FILE_NAME)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_sphere_filter_defaults_strictly_to_public() {
        let cfg = Config::default();
        let filter = resolve_sphere_filter(None, &cfg).unwrap();
        assert_eq!(filter.allowed_spheres(), vec![Sphere::Public]);
        assert!(filter.allows(Sphere::Public));
        assert!(!filter.allows(Sphere::InternalDev));
        assert!(!filter.allows(Sphere::OperatorEnclave));
    }

    #[test]
    fn resolve_sphere_filter_honors_cli_tiers_over_config() {
        let mut cfg = Config::default();
        cfg.serve.allowed_spheres = Some(vec!["public".to_string()]);

        let internal = resolve_sphere_filter(Some(SphereArg::InternalDev), &cfg).unwrap();
        assert_eq!(
            internal.allowed_spheres(),
            vec![Sphere::Public, Sphere::InternalDev]
        );

        let enclave = resolve_sphere_filter(Some(SphereArg::OperatorEnclave), &cfg).unwrap();
        assert_eq!(
            enclave.allowed_spheres(),
            vec![Sphere::Public, Sphere::InternalDev, Sphere::OperatorEnclave]
        );
    }

    #[test]
    fn resolve_sphere_filter_uses_config_allowed_spheres_and_fails_closed_on_invalid() {
        let mut cfg = Config::default();
        cfg.serve.allowed_spheres = Some(vec!["public".to_string(), "internal-dev".to_string()]);
        let filter = resolve_sphere_filter(None, &cfg).unwrap();
        assert_eq!(
            filter.allowed_spheres(),
            vec![Sphere::Public, Sphere::InternalDev]
        );

        cfg.serve.allowed_spheres = Some(vec![]);
        assert!(resolve_sphere_filter(None, &cfg).is_err());

        cfg.serve.allowed_spheres = Some(vec!["public".to_string(), "bogus".to_string()]);
        assert!(resolve_sphere_filter(None, &cfg).is_err());
    }
}
