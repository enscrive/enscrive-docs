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
}
