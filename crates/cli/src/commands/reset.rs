//! `enscrive-docs reset` — delete-and-rebuild a documentation corpus.
//!
//! `/v1` has no bulk "delete all documents" endpoint, so reset is implemented
//! as a full corpus delete followed by a recreate (via the same bootstrap
//! path). This is destructive; `--yes` is required.

use crate::global::{GlobalArgs, SphereArg};
use clap::Args;
use enscrive_docs_core::redact::redact_excerpt;
use enscrive_docs_core::{Config, EnscriveClient};

#[derive(Args, Clone, Debug)]
pub struct ResetArgs {
    /// Limit to a single corpus by name. Default: reset every corpus
    /// in the config.
    #[arg(long)]
    pub corpus: Option<String>,

    /// Skip the re-ingest step after the corpus is recreated
    #[arg(long)]
    pub skip_ingest: bool,

    /// Target visibility sphere (`public` | `internal-dev` | `operator-enclave`)
    /// forwarded to bootstrap/re-ingest. Fail-closed default: `public`.
    #[arg(long, value_enum, env = "ENSCRIVE_DOCS_SPHERE")]
    pub sphere: Option<SphereArg>,

    /// Confirm destructive action. Required.
    #[arg(long)]
    pub yes: bool,
}

pub async fn run(global: GlobalArgs, args: ResetArgs) -> Result<(), String> {
    if !args.yes {
        return Err(
            "`reset` deletes and recreates corpora (embeddings are lost). \
             Re-run with --yes to proceed."
                .to_string(),
        );
    }

    let config_path = global.resolved_config_path();
    let cfg = Config::load(&config_path).map_err(|e| e.to_string())?;

    if cfg.corpora.is_empty() {
        return Err(format!(
            "no [[corpora]] defined in {}",
            config_path.display()
        ));
    }

    let api_key = cfg
        .resolved_api_key(global.api_key.as_deref())
        .map_err(|e| e.to_string())?;
    let endpoint = cfg.resolved_endpoint(global.endpoint.as_deref());
    let provider_key = cfg.resolved_provider_key(global.embedding_provider_key.as_deref());
    let live_credentials = [api_key.clone(), provider_key.clone().unwrap_or_default()];
    let client = EnscriveClient::with_provider_key(endpoint, api_key, provider_key);
    let credentials = live_credentials
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();

    let existing = client.list_corpora().await.map_err(|e| e.to_string())?;

    let mut targeted = 0usize;
    for corpus_cfg in &cfg.corpora {
        if let Some(only) = args.corpus.as_deref()
            && corpus_cfg.name != only
        {
            continue;
        }
        targeted += 1;
        let Some(existing_entry) = existing.iter().find(|c| c.name == corpus_cfg.name) else {
            println!(
                "[{}] not present in tenant; nothing to delete",
                corpus_cfg.name
            );
            continue;
        };
        println!(
            "[{}] deleting corpus {}…",
            corpus_cfg.name,
            redact_excerpt(&existing_entry.id, &credentials, 200)
        );
        let resp = client
            .delete_corpus(&existing_entry.id)
            .await
            .map_err(|e| {
                format!(
                    "delete corpus \"{}\": {}",
                    corpus_cfg.name,
                    redact_excerpt(&e.to_string(), &credentials, 200)
                )
            })?;
        if !resp.deleted {
            return Err(format!(
                "delete corpus \"{}\" returned deleted=false",
                corpus_cfg.name
            ));
        }
        println!("[{}] deleted", corpus_cfg.name);
    }

    if let Some(only) = args.corpus.as_deref()
        && targeted == 0
    {
        return Err(format!("--corpus \"{only}\" not found in [[corpora]]"));
    }

    // Recreate + (optionally) re-ingest via bootstrap. Idempotent either way.
    println!("reset: re-running bootstrap to recreate corpora");
    crate::commands::bootstrap::run(
        global,
        crate::commands::bootstrap::BootstrapArgs {
            skip_ingest: args.skip_ingest,
            sphere: args.sphere,
        },
    )
    .await?;

    Ok(())
}
