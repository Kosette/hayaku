use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "hk",
    version,
    about = "hayaku (hk) — Ultra-fast, non-blocking pure-Rust native replacement for Scoop",
    long_about = "hayaku (hk) is a blazing-fast, non-blocking pure-Rust replacement for Scoop.\nDirectly compatible with Scoop's on-disk layout without PowerShell overhead.",
    arg_required_else_help = true
)]
pub struct Cli {
    /// Disable colored output
    #[arg(long, global = true)]
    pub no_color: bool,

    /// Maximum concurrent network/bucket tasks
    #[arg(short = 'j', long, global = true)]
    pub jobs: Option<usize>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// List installed apps
    #[command(visible_alias = "ls")]
    List(ListArgs),

    /// Search available apps across all local buckets
    #[command(visible_alias = "s")]
    Search(SearchArgs),

    /// Show the raw manifest JSON for an app
    Cat(CatArgs),

    /// Display detailed information about an app
    Info(InfoArgs),

    /// Show status and check for new app versions
    Status(StatusArgs),

    /// Manage Scoop buckets
    Bucket(BucketArgs),

    /// Install apps (parallel download, streaming hash, pipelined extraction)
    #[command(visible_alias = "i")]
    Install(InstallArgs),

    /// Update buckets and/or installed apps
    #[command(visible_alias = "u")]
    Update(UpdateArgs),

    /// Uninstall apps safely and in parallel
    #[command(visible_alias = "rm")]
    Uninstall(UninstallArgs),

    /// Remove old versions of installed apps (and optionally download cache)
    Cleanup(CleanupArgs),

    /// Inspect or remove cached download archives
    Cache(CacheArgs),

    /// Catch-all for unimplemented Scoop subcommands (pure-native mode)
    #[command(external_subcommand)]
    External(Vec<String>),
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Optional filter query (substring or regex)
    pub query: Option<String>,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    /// Search query (case-insensitive substring or regex)
    pub query: Option<String>,

    /// Also search inside app descriptions
    #[arg(short = 'd', long)]
    pub desc: bool,

    /// Bypass binary index cache and scan buckets directly
    #[arg(long)]
    pub no_cache: bool,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct CatArgs {
    /// App specification (<app> or <bucket>/<app>)
    pub app: String,

    /// Disable JSON syntax highlighting
    #[arg(long)]
    pub raw: bool,
}

#[derive(Debug, Args)]
pub struct InfoArgs {
    /// App specification (<app> or <bucket>/<app>)
    pub app: String,

    /// Show verbose details (hashes, URLs, scripts)
    #[arg(short, long)]
    pub verbose: bool,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Disable remote bucket check (local buckets only)
    #[arg(short = 'l', long)]
    pub local: bool,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct BucketArgs {
    #[command(subcommand)]
    pub action: BucketAction,
}

#[derive(Debug, Subcommand)]
pub enum BucketAction {
    /// Add a bucket (known name or custom name + git URL)
    Add {
        /// Bucket name (e.g. extras, versions, nerd-fonts)
        name: String,
        /// Optional Git repository URL (required for non-known buckets)
        repo: Option<String>,
        /// Perform full clone instead of shallow --depth=1
        #[arg(long)]
        full: bool,
    },
    /// List installed buckets with manifest count and last update time
    #[command(visible_alias = "ls")]
    List {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove a bucket
    #[command(visible_alias = "remove")]
    Rm {
        /// Bucket name to remove
        name: String,
    },
    /// List known official Scoop buckets
    Known,
}

#[derive(Debug, Args)]
pub struct InstallArgs {
    /// App(s) to install (<app>, <bucket>/<app>, or path/to/manifest.json)
    #[arg(required = true)]
    pub apps: Vec<String>,

    /// Install globally
    #[arg(short = 'g', long)]
    pub global: bool,

    /// Do not install dependencies automatically
    #[arg(short = 'i', long)]
    pub independent: bool,

    /// Do not use download cache
    #[arg(short = 'k', long)]
    pub no_cache: bool,

    /// Skip hash validation (use with caution)
    #[arg(short = 's', long)]
    pub skip: bool,

    /// Force reinstall even if already installed
    #[arg(short = 'f', long)]
    pub force: bool,

    /// Target architecture (64bit, 32bit, arm64)
    #[arg(short = 'a', long)]
    pub arch: Option<String>,

    /// Skip manifest PowerShell lifecycle scripts (pre_install/post_install)
    #[arg(long)]
    pub no_scripts: bool,

    /// Number of parallel range chunks per large download
    #[arg(long, default_value_t = 4)]
    pub chunks: usize,
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Apps to update (empty = update buckets only; `*` or `--all` = update all apps)
    pub apps: Vec<String>,

    /// Update all installed apps
    #[arg(short = 'a', long)]
    pub all: bool,

    /// Force update even if version appears unchanged or held
    #[arg(short = 'f', long)]
    pub force: bool,

    /// Update globally installed apps
    #[arg(short = 'g', long)]
    pub global: bool,

    /// Do not install dependencies automatically
    #[arg(short = 'i', long)]
    pub independent: bool,

    /// Do not use download cache
    #[arg(short = 'k', long)]
    pub no_cache: bool,

    /// Skip hash validation
    #[arg(short = 's', long)]
    pub skip: bool,

    /// Hide extraneous messages
    #[arg(short = 'q', long)]
    pub quiet: bool,

    /// Skip updating buckets before updating apps
    #[arg(long)]
    pub no_buckets: bool,

    /// Skip manifest lifecycle scripts
    #[arg(long)]
    pub no_scripts: bool,

    /// Number of parallel range chunks per large download
    #[arg(long, default_value_t = 4)]
    pub chunks: usize,
}

#[derive(Debug, Args)]
pub struct UninstallArgs {
    /// App(s) to uninstall
    #[arg(required = true)]
    pub apps: Vec<String>,

    /// Uninstall a globally installed app
    #[arg(short = 'g', long)]
    pub global: bool,

    /// Remove all persistent data in persist/<app>
    #[arg(short = 'p', long)]
    pub purge: bool,

    /// Skip manifest lifecycle scripts
    #[arg(long)]
    pub no_scripts: bool,
}

#[derive(Debug, Args)]
pub struct CleanupArgs {
    /// Apps to clean up (`*` or `--all` = clean up all installed apps)
    pub apps: Vec<String>,

    /// Clean up all installed apps
    #[arg(short = 'a', long)]
    pub all: bool,

    /// Clean up globally installed apps
    #[arg(short = 'g', long)]
    pub global: bool,

    /// Also remove outdated download cache files
    #[arg(short = 'k', long)]
    pub cache: bool,
}

#[derive(Debug, Args)]
pub struct CacheArgs {
    #[command(subcommand)]
    pub action: CacheAction,
}

#[derive(Debug, Subcommand)]
pub enum CacheAction {
    /// Show cached download files and total disk usage
    Show {
        /// Optional app name filter (`*` or omitted = all)
        apps: Vec<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove cached download files
    #[command(visible_alias = "remove")]
    Rm {
        /// App name(s) to remove from cache (`*` or `--all` = remove all)
        apps: Vec<String>,
        /// Remove all cached downloads
        #[arg(short = 'a', long)]
        all: bool,
    },
}
