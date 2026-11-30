mod chainstate;
mod config;
mod logs;
mod upgrade;
mod utils;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use colored::Colorize;

#[derive(Parser)]
#[command(
    name = "stacksup",
    version,
    about = "Run and manage a Stacks node stack (bitcoind, stacks-node, signer, APIs, Postgres)"
)]
struct Cli {
    /// Path to the stack config: a stacks.toml file or a directory containing
    /// one [default: ./stacks.toml]
    #[arg(short, long, global = true, default_value = "stacks.toml")]
    config: PathBuf,

    /// Where the stack lives on disk: rendered configs, the compose file, and
    /// all service data (chainstate, Postgres, ...) go under this directory
    #[arg(long, global = true, default_value = ".")]
    data_dir: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Manage the stack's configuration (stacks.toml and rendered files)
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Validate config, render service configs, and start enabled services
    Start {
        /// Single service to start (e.g. stacks-node); omit to start all
        service: Option<String>,
        /// Start from the existing rendered/ configs without re-rendering
        #[arg(long)]
        no_render: bool,
    },
    /// Stop enabled services (external services are never touched)
    Stop {
        /// Single service to stop (e.g. stacks-node); omit to stop all
        service: Option<String>,
        /// Also remove containers and the network (deletes container logs)
        #[arg(long)]
        destroy: bool,
    },
    /// Restart enabled services (re-renders config so changes take effect)
    Restart {
        /// Single service to restart (e.g. stacks-node); omit to restart all
        service: Option<String>,
        /// Restart from the existing rendered/ configs without re-rendering
        #[arg(long)]
        no_render: bool,
    },
    /// Pull the latest images for every enabled service
    Pull,
    /// Check registries for newer image versions and print upgrade guidance
    /// (suggestions only — never applies anything)
    Upgrade {
        /// Single service to check; omit for all enabled services
        service: Option<String>,
    },
    /// Show the state of every service in the stack
    Status,
    /// Tail logs from managed services
    Logs {
        /// Service name (e.g. stacks-node); omit for all
        service: Option<String>,
        #[command(subcommand)]
        command: Option<LogsCommand>,
    },
    /// Operations on the stack's on-disk state
    Chainstate {
        #[command(subcommand)]
        command: ChainstateCommand,
    },
}

#[derive(Subcommand)]
enum LogsCommand {
    /// Export logs (and diagnostics) into a shareable, redacted bundle
    Export {
        /// Single service to export (e.g. stacks-node); omit for all
        service: Option<String>,
        /// How far back to collect logs (docker duration, e.g. 2h, 30m)
        #[arg(long, default_value = "24h")]
        since: String,
        /// Only logs — skip versions, configs, and diagnostic reports
        #[arg(long)]
        logs_only: bool,
        /// Output path (default: stacks-support-<network>-<timestamp>.tar.gz,
        /// or <service>-<timestamp>.log for single-service --logs-only)
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Create a stacks.toml in the current directory
    Init {
        /// Overwrite an existing stacks.toml
        #[arg(long)]
        force: bool,
    },
    /// Render all service configs (compose file, node TOML, API env) without starting anything
    Render,
    /// Check config coherence and connectivity to every service
    Check,
}

#[derive(Subcommand)]
enum ChainstateCommand {
    /// Permanently delete on-disk chainstate, asks for confirmation first
    Wipe {
        /// Single service's state to wipe (bitcoind, stacks-node, stacks-signer, postgres); omit to
        /// wipe everything
        service: Option<String>,
        /// Skip the confirmation prompt (for scripts)
        #[arg(long)]
        yes: bool,
    },
    /// Show each service's chain tip (stacks + bitcoin heights) and whether they agree
    Status,
    /// Download and restore chainstate from the Hiro Archive (resumable)
    Download {
        /// Which service's archive to fetch
        #[arg(long, value_enum, default_value_t = ServiceArg::All)]
        service: ServiceArg,
        /// Specific archive: a filename (resolved against the network's archive path), a full URL,
        /// or a local file path. Requires --service node or --service api.
        #[arg(long)]
        archive: Option<String>,
        /// Print the plan (sizes, versions, disk) and exit
        #[arg(long)]
        check_only: bool,
        /// Skip the confirmation prompt (for scripts / nohup)
        #[arg(long)]
        yes: bool,
        /// Skip sha256 verification of downloaded archives
        #[arg(long)]
        no_verify: bool,
        /// Proceed even if the archive version is newer than the configured version
        #[arg(long)]
        skip_version_check: bool,
        /// Keep downloaded archives after a successful restore
        #[arg(long)]
        keep_archives: bool,
        /// Start the deployment (render + `stacksup start`) once the chainstate is restored
        #[arg(long)]
        start: bool,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ServiceArg {
    Node,
    Api,
    All,
}

fn main() {
    utils::interrupt::install();
    if let Err(e) = run() {
        // `{e:#}` renders the whole context chain on one line; colored degrades to plain text when
        // stderr isn't a terminal.
        eprintln!("{}", format!("Error: {e:#}").red());
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Config { command } => match command {
            ConfigCommand::Init { force } => config::init(force),
            ConfigCommand::Render => {
                let deployment = config::load(&cli.config)?;
                let dir = config::render::render(&deployment, &cli.data_dir)?;
                println!("Rendered service configs to {}/", dir.display());
                Ok(())
            }
            ConfigCommand::Check => {
                let deployment = config::load(&cli.config)?;
                config::check::run(&deployment)
            }
        },
        Command::Logs { service, command } => match command {
            Some(LogsCommand::Export {
                service,
                since,
                logs_only,
                out,
            }) => {
                let deployment = config::load(&cli.config)?;
                logs::export::run(
                    &deployment,
                    &cli.config,
                    &cli.data_dir,
                    logs::export::Opts {
                        service,
                        since,
                        logs_only,
                        out,
                    },
                )
            }
            None => {
                let deployment = config::load(&cli.config)?;
                utils::docker::logs(&deployment, &cli.data_dir, service.as_deref())
            }
        },
        Command::Start { service, no_render } => {
            let deployment = config::load(&cli.config)?;
            if !no_render {
                config::render::render(&deployment, &cli.data_dir)?;
            }
            utils::docker::start(&deployment, &cli.data_dir, service.as_deref())
        }
        Command::Stop { service, destroy } => {
            let deployment = config::load(&cli.config)?;
            utils::docker::stop(&deployment, &cli.data_dir, service.as_deref(), destroy)
        }
        Command::Restart { service, no_render } => {
            let deployment = config::load(&cli.config)?;
            if !no_render {
                config::render::render(&deployment, &cli.data_dir)?;
            }
            utils::docker::restart(&deployment, &cli.data_dir, service.as_deref())
        }
        Command::Pull => {
            let deployment = config::load(&cli.config)?;
            config::render::render(&deployment, &cli.data_dir)?;
            utils::docker::pull(&deployment, &cli.data_dir)
        }
        Command::Upgrade { service } => {
            let deployment = config::load(&cli.config)?;
            upgrade::run(&deployment, service.as_deref())
        }
        Command::Status => {
            let deployment = config::load(&cli.config)?;
            utils::docker::status(&deployment, &cli.data_dir)
        }
        Command::Chainstate { command } => match command {
            ChainstateCommand::Wipe { service, yes } => {
                chainstate::wipe(&cli.data_dir, service.as_deref(), yes)
            }
            ChainstateCommand::Status => {
                let deployment = config::load(&cli.config)?;
                chainstate::status(&deployment, &cli.data_dir)
            }
            ChainstateCommand::Download {
                service,
                archive,
                check_only,
                yes,
                no_verify,
                skip_version_check,
                keep_archives,
                start,
            } => {
                let service = match service {
                    ServiceArg::Node => chainstate::download::ServiceSel::Node,
                    ServiceArg::Api => chainstate::download::ServiceSel::Api,
                    ServiceArg::All => chainstate::download::ServiceSel::All,
                };
                if archive.is_some() && matches!(service, chainstate::download::ServiceSel::All) {
                    anyhow::bail!(
                        "--archive requires exactly one service: --service node or --service api"
                    );
                }
                if start && check_only {
                    anyhow::bail!("--start cannot be combined with --check-only");
                }
                let deployment = config::load(&cli.config)?;
                if start {
                    // Render BEFORE the restore: the API restore runs
                    // pg_restore through the compose postgres service, which
                    // needs rendered/docker-compose.yml — on a fresh setup
                    // nothing has rendered it yet.
                    config::render::render(&deployment, &cli.data_dir)?;
                }
                let restored = chainstate::download::run(
                    &deployment,
                    &cli.data_dir,
                    chainstate::download::Opts {
                        service,
                        archive,
                        check_only,
                        yes,
                        no_verify,
                        skip_version_check,
                        keep_archives,
                        start,
                    },
                )?;
                if start && restored {
                    println!("\nStarting the deployment.");
                    utils::docker::start(&deployment, &cli.data_dir, None)?;
                }
                Ok(())
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// clap's built-in validation of the whole CLI definition: conflicting flags, bad defaults,
    /// ambiguous subcommands all panic here.
    #[test]
    fn cli_definition_is_coherent() {
        Cli::command().debug_assert();
    }
}
