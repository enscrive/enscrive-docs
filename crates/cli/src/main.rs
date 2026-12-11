mod commands;
mod global;
mod version;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use global::GlobalArgs;

#[derive(Parser)]
#[command(
    name = "enscrive-docs",
    about = "Retrieval-native documentation backed by Enscrive neural search"
)]
struct Cli {
    #[command(flatten)]
    global: GlobalArgs,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Launch Unified Enscrive Studio (defaults to --slice docs; native GUI or headless WASM URL)
    Studio(commands::studio::StudioArgs),

    /// Scaffold an enscrive-docs.toml in the current directory
    Init(commands::init::InitArgs),

    /// Idempotently create voices + corpora from config, then first ingest
    Bootstrap(commands::bootstrap::BootstrapArgs),

    /// Push the configured markdown directories into Enscrive corpora
    Ingest(commands::ingest::IngestArgs),

    /// Serve the docs as HTML + JSON search + /llms.txt
    Serve(commands::serve::ServeArgs),

    /// Serve + watch markdown files; auto-reload the browser on save
    Watch(commands::watch::WatchArgs),

    /// One-shot neural search against the configured corpora
    Search(commands::search::SearchArgs),

    /// Voice administration (tune, …)
    Voice(commands::voice::VoiceArgs),

    /// Delete and recreate configured corpora (destructive, --yes required)
    Reset(commands::reset::ResetArgs),

    /// Inspect the resolved configuration
    Config(commands::config::ConfigArgs),
}

#[tokio::main]
async fn main() {
    let matches = Cli::command().version(version::VERSION).get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let result = match cli.command {
        Command::Studio(args) => commands::studio::run(cli.global, args).await,
        Command::Init(args) => commands::init::run(cli.global, args).await,
        Command::Bootstrap(args) => commands::bootstrap::run(cli.global, args).await,
        Command::Ingest(args) => commands::ingest::run(cli.global, args).await,
        Command::Serve(args) => commands::serve::run(cli.global, args).await,
        Command::Watch(args) => commands::watch::run(cli.global, args).await,
        Command::Search(args) => commands::search::run(cli.global, args).await,
        Command::Voice(args) => commands::voice::run(cli.global, args).await,
        Command::Reset(args) => commands::reset::run(cli.global, args).await,
        Command::Config(args) => commands::config::run(cli.global, args).await,
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::global::SphereArg;

    #[test]
    fn cli_parses_sphere_flag_values_and_defaults_to_none() {
        let default_serve = Cli::try_parse_from(["enscrive-docs", "serve"]).unwrap();
        match default_serve.command {
            Command::Serve(args) => assert_eq!(args.sphere, None),
            _ => panic!("expected serve command"),
        }

        let internal_serve =
            Cli::try_parse_from(["enscrive-docs", "serve", "--sphere", "internal-dev"]).unwrap();
        match internal_serve.command {
            Command::Serve(args) => assert_eq!(args.sphere, Some(SphereArg::InternalDev)),
            _ => panic!("expected serve command"),
        }

        let enclave_ingest =
            Cli::try_parse_from(["enscrive-docs", "ingest", "--sphere", "operator-enclave"])
                .unwrap();
        match enclave_ingest.command {
            Command::Ingest(args) => assert_eq!(args.sphere, Some(SphereArg::OperatorEnclave)),
            _ => panic!("expected ingest command"),
        }

        assert!(Cli::try_parse_from(["enscrive-docs", "serve", "--sphere", "unknown"]).is_err());
    }

    #[test]
    fn cli_parses_studio_subcommand_with_docs_default_slice() {
        use commands::studio::{DEFAULT_STUDIO_URL, StudioSlice};

        let default_studio = Cli::try_parse_from(["enscrive-docs", "studio"]).unwrap();
        match default_studio.command {
            Command::Studio(args) => {
                assert_eq!(args.path, None);
                assert_eq!(args.slice, StudioSlice::Docs);
                assert_eq!(args.lens, None);
                assert_eq!(args.url, DEFAULT_STUDIO_URL);
                assert!(!args.no_splash);
            }
            _ => panic!("expected studio command"),
        }

        let explicit = Cli::try_parse_from([
            "enscrive-docs",
            "studio",
            "./docs",
            "--slice",
            "code",
            "--lens",
            "voice",
            "--url",
            "http://127.0.0.1:4195",
            "--no-splash",
        ])
        .unwrap();
        match explicit.command {
            Command::Studio(args) => {
                assert_eq!(args.path, Some(std::path::PathBuf::from("./docs")));
                assert_eq!(args.slice, StudioSlice::Code);
                assert_eq!(args.lens.as_deref(), Some("voice"));
                assert_eq!(args.url, "http://127.0.0.1:4195");
                assert!(args.no_splash);
            }
            _ => panic!("expected studio command"),
        }
    }
}
