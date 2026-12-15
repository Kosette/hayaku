use clap::Parser;
use std::process::ExitCode;
use tokio_util::sync::CancellationToken;

use hayaku::cli::{Cli, Commands};
use hayaku::commands;
use hayaku::config::ScoopPaths;
use hayaku::error::HayakuError;
use hayaku::ui;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    ui::init_color(cli.no_color);
    ui::init_verbose(cli.verbose);

    let cancel = CancellationToken::new();
    let cancel_signal = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel_signal.cancel();
        }
    });

    match run(cli, cancel).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(HayakuError::Cancelled) => {
            eprintln!("{}", ui::style_yellow("Cancelled."));
            ExitCode::from(130)
        }
        Err(e) => {
            eprintln!("{} {e}", ui::style_red("ERROR"));
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli, cancel: CancellationToken) -> hayaku::error::Result<()> {
    let paths = ScoopPaths::discover(cli.jobs, cli.hdd)?;
    ui::verbose(&format!(
        "scoop_root={} global_root={} cache={} jobs={} io_threads={} hdd_mode={}",
        paths.root.display(),
        paths.global_root.display(),
        paths.cache.display(),
        paths.max_jobs,
        paths.io_concurrency(),
        paths.hdd_mode
    ));

    match cli.command {
        Commands::List(args) => commands::list::run(&paths, args).await,
        Commands::Search(args) => commands::search::run(&paths, args).await,
        Commands::Cat(args) => commands::cat::run(&paths, args).await,
        Commands::Info(args) => commands::info::run(&paths, args).await,
        Commands::Status(args) => commands::status::run(&paths, args).await,
        Commands::Bucket(args) => commands::bucket::run(&paths, args).await,
        Commands::Install(args) => commands::install::run(&paths, args, cancel).await,
        Commands::Update(args) => commands::update::run(&paths, args, cancel).await,
        Commands::Uninstall(args) => commands::uninstall::run(&paths, args).await,
        Commands::Cleanup(args) => commands::cleanup::run(&paths, args).await,
        Commands::Cache(args) => commands::cache::run(&paths, args).await,
        Commands::Hold(args) => commands::hold::run_hold(&paths, args).await,
        Commands::Unhold(args) => commands::hold::run_unhold(&paths, args).await,
        Commands::Reset(args) => commands::reset::run(&paths, args).await,
        Commands::Which(args) => commands::which::run(&paths, args).await,
        Commands::Prefix(args) => commands::prefix::run(&paths, args).await,
        Commands::External(args) => {
            let cmd = args.first().cloned().unwrap_or_default();
            Err(HayakuError::UnsupportedCommand(cmd))
        }
    }
}
