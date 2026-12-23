//! Shared definitions: exit codes, constants, the command line interface and the manifest type.

use clap::{Args, Parser, Subcommand};
use serde::Deserialize;
use std::path::PathBuf;
use std::time::Duration;

/// Exit codes
pub const EXIT_OK: i32 = 0;
pub const EXIT_OK_NO_UPDATE: i32 = 1;
pub const EXIT_OK_NEED_UPDATE: i32 = 2;
/// Applying the update failed; the install directory was rolled back (or never touched)
pub const EXIT_UPDATE_FAILED: i32 = 3;
pub const EXIT_NETWORK_ERROR: i32 = 4;
pub const EXIT_PARSE_ERROR: i32 = 5;
pub const EXIT_CHECKSUM_ERROR: i32 = 6;
pub const EXIT_FILE_ERROR: i32 = 7;
pub const EXIT_OTHER_ERROR: i32 = 8;
pub const EXIT_COPY_SELF_ERROR: i32 = 9;
/// Everything up to the file swap succeeded; a temporary copy of upscript is applying the update
pub const EXIT_HANDOFF: i32 = 10;

/// Name of the downloaded (and merged) archive inside the work directory
pub const ARCHIVE_FILE_NAME: &str = "package.7z";
/// Name of the extraction directory inside the work directory
pub const STAGING_DIR_NAME: &str = "staging";

/// Suffix of a new file placed next to its target, waiting to be swapped in
pub const NEW_SUFFIX: &str = ".upscript-new";
/// Suffix of the previous version of a file while an update is being applied
pub const OLD_SUFFIX: &str = ".upscript-old";

/// A rename can fail briefly (e.g. antivirus scanning a freshly written file), so retry a few times
pub const RENAME_RETRIES: u32 = 10;
pub const RENAME_RETRY_DELAY: Duration = Duration::from_millis(300);

/// How long to wait for killed processes to actually disappear
pub const PROCESS_EXIT_TIMEOUT: Duration = Duration::from_secs(10);

pub const DOWNLOAD_BUFFER_SIZE: usize = 64 * 1024;

/// Root directory (under the system temp dir) that holds self worker copies
pub const WORKERS_DIR_NAME: &str = "upscript-workers";

/// Worker directories older than this are considered stale and removed
pub const STALE_WORKER_AGE: Duration = Duration::from_secs(60 * 60);

/// Root directory (under the system temp dir) that holds per-run work directories
pub const WORK_DIR_NAME: &str = "upscript-work";

/// Work directories older than this are considered stale and removed.
/// Kept generous because a large download can run for a long time without
/// changing the directory's modification time.
pub const STALE_WORK_DIR_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Command line interface
#[derive(Parser, Debug)]
#[command(name = "upscript")]
#[command(about = "A script-driven, language-agnostic application updater (check/update/check-update)")]
pub struct Cli {
    /// Do not open a console, print progress or wait for input. Errors still go to stderr.
    #[arg(long, global = true)]
    pub silent: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Check whether an update is available (based on the JSON file at the given URL)
    Check(CheckArgs),

    /// Perform an update (download, verify, extract, then swap files into the install directory)
    Update(UpdateArgs),

    /// Check first, then update if needed
    CheckUpdate(CheckUpdateArgs),

    /// Internal: apply an already prepared update (runs from a temporary copy of upscript)
    #[command(hide = true)]
    Apply(ApplyArgs),
}

#[derive(Args, Debug)]
pub struct CheckArgs {
    /// Current version
    #[arg(long)]
    pub current_version: String,

    /// URL of the version JSON
    #[arg(long)]
    pub version_url: String,
}

#[derive(Args, Debug)]
pub struct UpdateArgs {
    /// Install directory of the target application (files are overwritten here)
    #[arg(long)]
    pub install_path: String,

    /// Main executable path relative to the install directory (launched after update)
    #[arg(long)]
    pub main_pe_path: String,

    /// One or more package URLs (split volumes are concatenated in the given order)
    #[arg(long)]
    pub package_urls: Vec<String>,

    /// Expected SHA-256 (hex) of the complete package; the update is aborted on mismatch
    #[arg(long)]
    pub sha256: Option<String>,

    /// Apply the update from a temporary copy of upscript. This always happens
    /// automatically when upscript itself lives inside the install directory
    #[arg(long)]
    pub copy_self: bool,
}

#[derive(Args, Debug)]
pub struct CheckUpdateArgs {
    /// The calling application exits immediately. Reopen this executable on failure or no update.
    #[arg(long, value_name = "EXE")]
    pub restart_on_failure: Option<PathBuf>,

    /// Current version
    #[arg(long)]
    pub current_version: String,

    /// URL of the version JSON
    #[arg(long)]
    pub version_url: String,

    /// Install directory of the target application (files are overwritten here)
    #[arg(long)]
    pub install_path: String,

    /// Apply the update from a temporary copy of upscript. This always happens
    /// automatically when upscript itself lives inside the install directory
    #[arg(long)]
    pub copy_self: bool,
}

#[derive(Args, Debug)]
pub struct ApplyArgs {
    #[arg(long)]
    pub restart_on_failure: Option<PathBuf>,

    #[arg(long)]
    pub install_path: PathBuf,

    #[arg(long)]
    pub main_pe_path: String,

    /// Work directory prepared by the original process (contains the extracted `staging` dir)
    #[arg(long)]
    pub work_dir: PathBuf,
}

/// Server-side version JSON (simplified)
#[derive(Deserialize, Debug)]
pub struct UpdateInfo {
    pub version: String,
    pub package_urls: Vec<String>,
    pub main_pe_path: String,
    /// SHA-256 (hex) of the complete package (all volumes concatenated)
    #[serde(default)]
    pub sha256: Option<String>,
}
