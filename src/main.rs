use clap::{Args, Parser, Subcommand};
use reqwest::blocking::Client;
use serde::Deserialize;
use std::env;
use std::fs;
use std::fs::File;
use std::io::{Write, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use sysinfo::{System, ProcessesToUpdate};
use uuid::Uuid;
use std::time::{Duration, Instant};
use sevenz_rust::decompress_file;

/// Exit codes
const EXIT_OK: i32 = 0;
const EXIT_OK_NO_UPDATE: i32 = 1;
const EXIT_OK_NEED_UPDATE: i32 = 2;
// const EXIT_UPDATE_FAILED: i32 = 3;
const EXIT_NETWORK_ERROR: i32 = 4;
const EXIT_PARSE_ERROR: i32 = 5;
// const EXIT_FILE_ERROR: i32 = 7;
const EXIT_OTHER_ERROR: i32 = 8;
const EXIT_COPY_SELF_ERROR: i32 = 9;

/// Command line interface
#[derive(Parser, Debug)]
#[command(name = "upscript")]
#[command(about = "A script-driven, language-agnostic application updater (check/update/check-update)")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Check whether an update is available (based on the JSON file at the given URL)
    Check(CheckArgs),

    /// Perform an update (download packages and overwrite the install directory)
    Update(UpdateArgs),

    /// Check first, then update if needed
    CheckUpdate(CheckUpdateArgs),
}

#[derive(Args, Debug)]
struct CheckArgs {
    /// Current version
    #[arg(long)]
    current_version: String,

    /// URL of the version JSON
    #[arg(long)]
    version_url: String,
}

#[derive(Args, Debug)]
struct UpdateArgs {
    /// Install directory of the target application (files are overwritten here)
    #[arg(long)]
    install_path: String,

    /// Main executable path relative to the install directory (launched after update)
    #[arg(long)]
    main_pe_path: String,

    /// One or more package URLs (split volumes are merged in order)
    #[arg(long)]
    package_urls: Vec<String>,

    /// Internal use: marks this process as the self worker
    #[arg(long, hide = true)]
    self_mode: bool,
}

#[derive(Args, Debug)]
struct CheckUpdateArgs {
    /// Current version
    #[arg(long)]
    current_version: String,

    /// URL of the version JSON
    #[arg(long)]
    version_url: String,

    /// Install directory of the target application (files are overwritten here)
    #[arg(long)]
    install_path: String,

    /// Internal use: marks this process as the self worker
    #[arg(long, hide = true)]
    self_mode: bool,
}

/// Server-side version JSON (simplified)
#[derive(Deserialize, Debug)]
struct UpdateInfo {
    version: String,
    package_urls: Vec<String>,
    main_pe_path: String,
}

fn main() {
    let cli = Cli::parse();

    match cli.command {
        Commands::Check(args) => {
            // Check whether an update is needed
            match do_check(&args.current_version, &args.version_url) {
                Ok(need_update) => {
                    if need_update.0 {
                        println!("Need update");
                        std::process::exit(EXIT_OK_NEED_UPDATE);
                    } else {
                        println!("Already up-to-date");
                        std::process::exit(EXIT_OK_NO_UPDATE);
                    }
                }
                Err(e) => {
                    eprintln!("check failed: {:?}", e);
                    std::process::exit(e);
                }
            }
        }
        Commands::Update(args) => {
            // Run the update
            if !args.self_mode {
                // Not the self worker yet: copy ourselves to temp and let the copy do the real update
                if let Err(e) = spawn_self_worker_with_same_args() {
                    eprintln!("failed to spawn self worker: {}", e);
                    std::process::exit(EXIT_COPY_SELF_ERROR);
                }
                // Original process exits and leaves the work to the copied process
                println!("Copied self to temp dir and launched, original process exiting");
                std::process::exit(EXIT_OK);
            } else {
                // Already running as the copied process: perform the update
                match do_update(&args.install_path, &args.main_pe_path, &args.package_urls) {
                    Ok(_) => std::process::exit(EXIT_OK),
                    Err(code) => std::process::exit(code),
                }
            }
        }
        Commands::CheckUpdate(args) => {
            // Check first, then update
            match do_check(&args.current_version, &args.version_url) {
                Ok(need_update) => {
                    if need_update.0 {
                        if !args.self_mode {
                            if let Err(e) = spawn_self_worker_with_same_args() {
                                eprintln!("failed to spawn self worker: {}", e);
                                std::process::exit(EXIT_COPY_SELF_ERROR);
                            }
                            println!("Copied self to temp dir and launched, original process exiting");
                            std::process::exit(EXIT_OK);
                        } else {
                            match do_update(&args.install_path, &need_update.1.main_pe_path, &need_update.1.package_urls) {
                                Ok(_) => std::process::exit(EXIT_OK),
                                Err(code) => std::process::exit(code),
                            }
                        }
                    } else {
                        println!("Already up-to-date");
                        std::process::exit(EXIT_OK_NO_UPDATE);
                    }
                }
                Err(e) => {
                    eprintln!("check failed: {:?}", e);
                    std::process::exit(e);
                }
            }
        }
    };
}

/// Check for updates: download the version JSON and compare versions
fn do_check(current: &str, url: &str) -> Result<(bool, UpdateInfo), i32> {
    // 1. Fetch remote version info
    let info = fetch_update_info(url)?; // return early on fetch error

    // 2. Compare versions
    let need = match compare_versions(current, &info.version) {
        Ok(need) => need,
        Err(e) => {
            eprintln!("version parse error: {}", e);
            return Err(EXIT_PARSE_ERROR);
        }
    };

    // Return (whether an update is needed, full UpdateInfo)
    Ok((need, info))
}

/// Download and parse the JSON at the given URL into UpdateInfo
fn fetch_update_info(url: &str) -> Result<UpdateInfo, i32> {
    let client = Client::builder()
        .danger_accept_invalid_certs(false)
        .build()
        .map_err(|_| {
            eprintln!("failed to build http client");
            EXIT_OTHER_ERROR
        })?;

    let resp = client.get(url).send().map_err(|e| {
        eprintln!("network error while fetching update info: {}", e);
        EXIT_NETWORK_ERROR
    })?;

    if !resp.status().is_success() {
        eprintln!("bad status {} when fetching update info", resp.status());
        return Err(EXIT_NETWORK_ERROR);
    }

    let text = resp.text().map_err(|e| {
        eprintln!("failed to read response body: {}", e);
        EXIT_NETWORK_ERROR
    })?;

    let info: UpdateInfo = serde_json::from_str(&text).map_err(|e| {
        eprintln!("json parse error: {}", e);
        EXIT_PARSE_ERROR
    })?;

    Ok(info)
}

/// Compare versions; returns true if an update is needed
fn compare_versions(current: &str, latest: &str) -> Result<bool, String> {
    let cur = parse_version_vec(current)?;
    let lat = parse_version_vec(latest)?;

    // Pad the shorter version with zeros so both have the same length
    let max_len = cur.len().max(lat.len());
    let mut cur_padded = cur.clone();
    let mut lat_padded = lat.clone();

    cur_padded.resize(max_len, 0);
    lat_padded.resize(max_len, 0);

    // Compare component by component
    for (a, b) in lat_padded.iter().zip(cur_padded.iter()) {
        if a > b { return Ok(true); }
        if a < b { return Ok(false); }
    }

    Ok(false) // identical
}

/// Parse a dotted version string into a vector of integers
fn parse_version_vec(v: &str) -> Result<Vec<i32>, String> {
    v.split('.')
        .map(|x| x.parse::<i32>()
            .map_err(|e| format!("invalid version component '{}': {}", x, e)))
        .collect()
}

/// Update flow: download all package URLs in order, merge, extract, and overwrite install_path
fn do_update(install_path: &str, main_pe_path : &str, package_urls: &[String]) -> Result<(), i32> {
    println!("Starting update. install_path={}, package_urls={:?}", install_path, package_urls);

    // Ensure package_urls is not empty
    if package_urls.is_empty() {
        eprintln!("no package urls provided");
        return Err(EXIT_OTHER_ERROR);
    }

    // Create the install directory if it does not exist
    if let Err(e) = fs::create_dir_all(install_path) {
        eprintln!("failed to create install directory: {}", e);
        return Err(EXIT_OTHER_ERROR);
    }

    // Kill all processes running from the install directory
    match kill_all_process_in_dir(install_path) {
        Ok(()) => {}
        Err(e) => {
            eprintln!("{}", e);
            return Err(EXIT_OTHER_ERROR);
        }
    }

    // Create a work directory under temp; it is removed automatically when `work_dir`
    // is dropped, so every early return (`?`) and panic also cleans it up
    let work_dir = WorkDir::create()?;
    let work_path = work_dir.path().to_path_buf();

    // Download all volumes
    let mut download_paths: Vec<PathBuf> = Vec::new();
    for url in package_urls {
        let filename = url.split('/').last().unwrap();
        let out_path = work_path.join(filename);
        download_paths.push(out_path.clone());
        download_with_progress(url, &out_path)?;
    }

    // Derive the base name
    let first_name = package_urls[0].split('/').last().unwrap();
    let base_name = first_name
        .rsplitn(2, '.')   // split into 2 parts from the right
        .nth(1)            // take the part before the last '.'
        .unwrap_or(first_name);  // no '.' found: use the whole file name

    // Merge volumes
    let merged_zip = merge_zip_parts(&work_path, base_name, download_paths);

    // Extract to a directory
    let unzip_dir = work_path.join("unzipped");
    unzip_file(&merged_zip, &unzip_dir)?;

    // Overwrite the install directory
    overwrite_dir(&unzip_dir, &PathBuf::from(install_path))?;

    println!("Update complete");

    // Clean up the work directory now, before launching the main executable
    drop(work_dir);

    // Launch the main executable
    let main_pe_full_path = PathBuf::from(install_path).join(main_pe_path).to_str().unwrap().to_string();
    launch_exe(&main_pe_full_path);
    
    Ok(())
}

/// Download a URL to the given file path
fn download_with_progress(url: &str, out_path: &PathBuf) -> Result<(), i32> {
    println!("Downloading: {}", url);

    let client = Client::builder()
        .timeout(Duration::from_secs(60)) // total timeout
        .build()
        .map_err(|e| {
            eprintln!("failed to build http client: {}", e);
            EXIT_OTHER_ERROR
        })?;

    let mut resp = client
        .get(url)
        .send()
        .map_err(|e| {
            eprintln!("network error while downloading {}: {}", url, e);
            EXIT_NETWORK_ERROR
        })?;

    if !resp.status().is_success() {
        eprintln!("bad status {} when downloading {}", resp.status(), url);
        return Err(EXIT_NETWORK_ERROR);
    }

    let total = resp.content_length().unwrap_or(0);
    let mut file = File::create(out_path).map_err(|e| {
            eprintln!("failed to create file {:?}: {}", out_path, e);
            EXIT_OTHER_ERROR
        })?;

    let mut downloaded: u64 = 0;
    let mut buffer = [0u8; 8192];
    let mut next_report = 10;

    // ---- Enhanced network safety ----
    let mut last_progress_time = Instant::now();
    let mut last_downloaded = 0;

    let stall_timeout = Duration::from_secs(200); // no progress for 200s => fail
    let read_timeout = Duration::from_secs(100);  // a single read must not exceed 100s

    loop {
        // enforce per-read timeout
        let before = Instant::now();
        let n = match resp.read(&mut buffer) {
            Ok(n) => n,
            Err(e) => {
                eprintln!("network error while reading response from {}: {}", url, e);
                return Err(EXIT_NETWORK_ERROR);
            }
        };
        let after = Instant::now();

        // read timeout detection
        if after.duration_since(before) > read_timeout {
            eprintln!("read timed out while downloading {}", url);
            return Err(EXIT_NETWORK_ERROR);
        }

        if n == 0 {
            break; // done
        }

        file.write_all(&buffer[..n]).map_err(|e| {
            eprintln!("failed to write file {:?}: {}", out_path, e);
            EXIT_OTHER_ERROR
        })?;
        downloaded += n as u64;

        // ---- Stall detection ----
        if downloaded == last_downloaded {
            if last_progress_time.elapsed() > stall_timeout {
                eprintln!("download stalled: no progress for {:?} ({})", stall_timeout, url);
                return Err(EXIT_NETWORK_ERROR);
            }
        } else {
            last_downloaded = downloaded;
            last_progress_time = Instant::now();
        }

        // ---- progress printing every 10% ----
        if total > 0 {
            let percent = (downloaded * 100 / total) as i32;
            if percent >= next_report {
                println!("Download progress: {}%", percent);
                next_report += 10;
            }
        }
    }

    println!("Download complete: {:?}", out_path);
    Ok(())
}

/// Merge split archive volumes into a single file
fn merge_zip_parts(work_dir: &PathBuf, base_name: &str, parts: Vec<PathBuf>) -> PathBuf {
    println!("Merging parts...");

    let merged = work_dir.join(base_name);
    let mut out = File::create(&merged).expect("cannot create merged zip");
    
    for part_path in parts {
        let mut part = File::open(&part_path)
            .unwrap_or_else(|_| panic!("missing part {:?}", part_path));

        let mut buf = Vec::new();
        part.read_to_end(&mut buf).unwrap();
        out.write_all(&buf).unwrap();
    }

    println!("Merge complete: {:?}", merged);
    merged
}

/// Extract an archive (7z) into the target directory
fn unzip_file(archive_path: &PathBuf, out_dir: &PathBuf) -> Result<(), i32> {
   println!("Extracting: {:?}", archive_path);

    // Make sure the output directory exists
    if let Err(e) = std::fs::create_dir_all(out_dir) {
        eprintln!("failed to create output directory {:?}: {}", out_dir, e);
        return Err(EXIT_OTHER_ERROR);
    }

    // Extract with sevenz_rust
    if let Err(e) = decompress_file(archive_path, out_dir) {
        eprintln!("Extract failed: {}", e);
        return Err(EXIT_OTHER_ERROR);
    }

    println!("Extraction complete.");
    Ok(())
}

/// Recursively copy directory contents (overwriting existing files)
fn overwrite_dir(src: &PathBuf, dst: &PathBuf) -> Result<(), i32> {
    println!("Overwriting files to install dir...");

    for entry in walkdir::WalkDir::new(src) {
        let entry = entry.map_err(|e| {
            eprintln!("failed to walk directory {:?}: {}", src, e);
            EXIT_OTHER_ERROR
        })?;
        let path = entry.path();
        let rel = path.strip_prefix(src).unwrap();
        let target = dst.join(rel);

        if path.is_dir() {
            fs::create_dir_all(&target).map_err(|e| {
                eprintln!("failed to create directory {:?}: {}", target, e);
                EXIT_OTHER_ERROR
            })?;
        } else {
            fs::copy(path, &target).map_err(|e| {
                eprintln!("failed to copy {:?} to {:?}: {}", path, target, e);
                EXIT_OTHER_ERROR
            })?;
            println!("Copied {}", rel.display());
        }
    }

    println!("Overwrite complete.");
    Ok(())
}

/// Launch an executable
fn launch_exe(exe: &str) {
    println!("Launching: {}", exe);

    let _ = Command::new(exe).spawn()
        .map_err(|e| println!("Failed to launch main exe: {}", e));
}

/// Root directory (under the system temp dir) that holds self worker copies
const WORKERS_DIR_NAME: &str = "upscript-workers";

/// Worker directories older than this are considered stale and removed
const STALE_WORKER_AGE: Duration = Duration::from_secs(60 * 60);

/// Root directory (under the system temp dir) that holds per-run work directories
const WORK_DIR_NAME: &str = "upscript-work";

/// Work directories older than this are considered stale and removed.
/// Kept generous because a large download can run for a long time without
/// changing the directory's modification time.
const STALE_WORK_DIR_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Copy the current executable to temp and run it with --self-mode (avoids file locks on itself)
///
/// Each run gets its own UUID directory, so concurrent updates (e.g. two different
/// applications using upscript at the same time) never interfere with each other.
/// The directory is intentionally not removed here: the worker is running from it.
/// Leftover directories are cleaned up by later runs via `cleanup_stale_dirs`.
fn spawn_self_worker_with_same_args() -> Result<(), String> {
    let current_path = env::current_exe().map_err(|e| format!("current_exe failed: {}", e))?;
    let file_name = current_path
        .file_name()
        .ok_or("invalid current exe filename")?;

    let workers_root = env::temp_dir().join(WORKERS_DIR_NAME);

    // Best-effort removal of worker copies left behind by previous runs
    cleanup_stale_dirs(&workers_root, STALE_WORKER_AGE);

    // Target path = <temp>/upscript-workers/<uuid>/<original file name>
    let worker_dir = workers_root.join(Uuid::new_v4().to_string());
    fs::create_dir_all(&worker_dir)
        .map_err(|e| format!("failed to create worker dir {:?}: {}", worker_dir, e))?;
    let worker_path = worker_dir.join(file_name);

    // Copy ourselves
    fs::copy(&current_path, &worker_path).map_err(|e| format!("copy self failed: {}", e))?;

    // Forward the same command line arguments (skip the program name)
    let args: Vec<String> = env::args().skip(1).collect();

    // Append --self-mode so the new process knows it is the worker
    let mut cmd = Command::new(&worker_path);
    cmd.args(&args);
    cmd.arg("--self-mode");

    // Start the worker without waiting for it
    cmd.spawn().map_err(|e| format!("spawn worker failed: {}", e))?;
    Ok(())
}

/// Remove subdirectories of `root` left by previous runs that are older than `max_age`.
///
/// Errors are ignored on purpose: a directory still in use (e.g. a running worker) cannot be
/// deleted on Windows, and recent directories are skipped so an in-flight update is never touched.
fn cleanup_stale_dirs(root: &Path, max_age: Duration) {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return, // root does not exist yet
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        let is_stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .map(|age| age > max_age)
            .unwrap_or(false);

        if is_stale {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// Check whether a process executable is located under the given directory
fn is_process_in_directory(process_path: &Path, target_dir: &Path) -> bool {
    // Resolve the canonical path of the process executable
    if let Ok(canonical_exe) = fs::canonicalize(process_path) {
        // Check whether it starts with the target directory
        canonical_exe.starts_with(target_dir)
    } else {
        // Canonicalization failed: fall back to a plain path comparison
        process_path.starts_with(target_dir)
    }
}

/// Get the executable path of a process
fn get_process_exe_path(process: &sysinfo::Process) -> Option<PathBuf> {
    // Try the executable path first
    process.exe().map(PathBuf::from).or_else(|| {
        // Fall back to the first command line argument
        process.cmd().get(0).map(|s| PathBuf::from(s))
    })
}

/// Kill all processes whose executable lives under the target directory
fn kill_all_process_in_dir(target_dir: &str) -> Result<(), String> {
    let target_dir_ = Path::new(target_dir);
    
    // Make sure the path exists
    if !target_dir_.exists() {
        return Err(format!("Path does not exist: {}", target_dir));
    }
    
    if !target_dir_.is_dir() {
        return Err(format!("Target path is not a directory: {}", target_dir));
    }

    // Resolve the canonical path of the target directory
    let canonical_path = fs::canonicalize(target_dir)
        .map_err(|e| format!("Failed to get canonical path: {}", e))?;
    
    // Initialize system info
    let mut sys = System::new_all();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    
    let mut killed_count = 0;
    
    // Iterate over all processes
    for (pid, process) in sys.processes() {
        // Get the process executable path
        if let Some(exe_path) = get_process_exe_path(process) {
            // Check whether the process lives under the target directory
            if is_process_in_directory(&exe_path, &canonical_path) {
                println!(
                    "Process in install dir is running, attempting to kill: PID={}, Name={:?}, Path={}",
                    pid,
                    process.name(),
                    exe_path.display()
                );
                
                // Try to kill the process
                if process.kill() {
                    killed_count += 1;
                } else {
                    // Could not kill the process: report and abort
                    return Err(format!("Failed to kill process PID={}", pid));
                }
            }
        }
    }
    
    println!("Successfully killed {} process(es)", killed_count);
    Ok(())
}

/// Per-run temporary work directory at `<temp>/upscript-work/<uuid>`.
///
/// The directory is removed when this value is dropped, which covers normal completion,
/// early returns on error, and panics (unwinding). Directories left behind by a process
/// that was killed outright are removed by later runs via `cleanup_stale_dirs`.
struct WorkDir {
    path: PathBuf,
}

impl WorkDir {
    fn create() -> Result<Self, i32> {
        // e.g. C:\Users\xx\AppData\Local\Temp\upscript-work
        let root = env::temp_dir().join(WORK_DIR_NAME);

        // Best-effort removal of work directories left behind by previous runs
        cleanup_stale_dirs(&root, STALE_WORK_DIR_AGE);

        let path = root.join(Uuid::new_v4().to_string());
        fs::create_dir_all(&path).map_err(|e| {
            eprintln!("failed to create work dir {:?}: {}", path, e);
            EXIT_OTHER_ERROR
        })?;

        println!("Work dir created: {:?}", path);
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        println!("Cleaning up work dir {:?}", self.path);
        if let Err(e) = fs::remove_dir_all(&self.path) {
            eprintln!("warning: failed to remove work dir {:?}: {}", self.path, e);
        }
    }
}
