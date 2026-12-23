//! The update flow: dispatching the sub commands, preparing an update (download, verify,
//! extract) and applying it (stop the application, swap the files, roll back on failure).

use crate::defs::*;
use reqwest::blocking::Client;
use sevenz_rust::{decompress_file_with_extract_fn, default_entry_extract_fn};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use sysinfo::{ProcessesToUpdate, System};
use uuid::Uuid;

static SILENT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

fn silent() -> bool {
    SILENT.get().copied().unwrap_or(false)
}

macro_rules! status {
    ($($arg:tt)*) => {
        if !silent() { println!($($arg)*); }
    };
}

/// Run the requested sub command and return the process exit code
pub fn run(cli: Cli) -> i32 {
    let _ = SILENT.set(cli.silent);
    match cli.command {
        Commands::Check(args) => match do_check(&args.current_version, &args.version_url) {
            Ok((true, _)) => {
                status!("Need update");
                EXIT_OK_NEED_UPDATE
            }
            Ok((false, _)) => {
                status!("Already up-to-date");
                EXIT_OK_NO_UPDATE
            }
            Err(code) => {
                eprintln!("check failed (exit code {})", code);
                code
            }
        },
        Commands::Update(args) => run_update(
            &args.install_path,
            &args.main_pe_path,
            &args.package_urls,
            args.sha256.as_deref(),
            args.copy_self,
            None,
        ),
        Commands::CheckUpdate(args) => {
            status!("Checking for updates (current version {})...", args.current_version);
            let code = match do_check(&args.current_version, &args.version_url) {
                Ok((true, info)) => {
                    status!("Updating {} -> {}", args.current_version, info.version);
                    run_update(
                        &args.install_path,
                        &info.main_pe_path,
                        &info.package_urls,
                        info.sha256.as_deref(),
                        args.copy_self,
                        args.restart_on_failure.as_deref(),
                    )
                }
                Ok((false, _)) => {
                    status!("Already up-to-date");
                    EXIT_OK_NO_UPDATE
                }
                Err(code) => code,
            };
            if code != EXIT_OK && code != EXIT_HANDOFF {
                restore_caller(args.restart_on_failure.as_deref(), code);
            }
            code
        }
        Commands::Apply(args) => {
            // Takes over the work directory prepared by the original process
            let work_dir = WorkDir::adopt(args.work_dir);
            let mut restart = args.restart_on_failure.as_deref();
            match apply_update(&args.install_path, &args.main_pe_path, work_dir, &mut restart) {
                Ok(()) => EXIT_OK,
                Err(code) => {
                    if args.restart_on_failure.is_some() {
                        restore_caller(restart, code);
                    }
                    code
                }
            }
        }
    }
}

// Only callers that explicitly handed over their lifecycle are restarted.
fn restore_caller(exe: Option<&Path>, code: i32) {
    if let Some(path) = exe {
        status!("Reopening the application...");
        let _ = launch_exe(path, true);
    }
    if !silent() && code != EXIT_OK_NO_UPDATE && io::stdin().is_terminal() {
        eprintln!("Update failed (exit code {code}). Press Enter to close.");
        let _ = io::stdin().read_line(&mut String::new());
    }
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
        .map_err(|e| {
            eprintln!("failed to build http client: {}", e);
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

/// Run the whole update and return the process exit code
fn run_update(
    install_path: &str,
    main_pe_path: &str,
    package_urls: &[String],
    sha256: Option<&str>,
    copy_self: bool,
    restart: Option<&Path>,
) -> i32 {
    match prepare_and_apply(install_path, main_pe_path, package_urls, sha256, copy_self, restart) {
        Ok(code) => code,
        Err(code) => code,
    }
}

/// Update flow.
///
/// Phase A (this process, install directory untouched, application keeps running):
///   download -> verify -> extract into a staging directory.
/// Phase B (`apply_update`): place new files, stop the application, swap files, clean up.
///
/// Phase B runs from a temporary copy of upscript when requested via `--copy-self` or when
/// upscript itself lives inside the install directory (it would otherwise be killed and its own
/// file would be locked). In that case this process returns `EXIT_HANDOFF` right after starting
/// the copy; the exit code of the copy cannot be observed by the caller.
fn prepare_and_apply(
    install_path: &str,
    main_pe_path: &str,
    package_urls: &[String],
    sha256: Option<&str>,
    copy_self: bool,
    restart: Option<&Path>,
) -> Result<i32, i32> {
    status!("Starting update. install_path={}, package_urls={:?}", install_path, package_urls);

    if package_urls.is_empty() {
        eprintln!("no package urls provided");
        return Err(EXIT_OTHER_ERROR);
    }

    let expected_sha256 = match sha256 {
        Some(value) => Some(normalize_sha256(value)?),
        None => None,
    };

    // An absolute (but not canonicalized) path: it is handed to the worker and used to launch the
    // main executable, and the `\\?\` form produced by canonicalize does not work for those
    let install_dir = std::path::absolute(install_path).map_err(|e| {
        eprintln!("invalid install path {:?}: {}", install_path, e);
        EXIT_OTHER_ERROR
    })?;

    // Create the install directory if it does not exist
    fs::create_dir_all(&install_dir).map_err(|e| {
        eprintln!("failed to create install directory {:?}: {}", install_dir, e);
        EXIT_FILE_ERROR
    })?;

    // Removed automatically when `work_dir` is dropped, so every early return also cleans it up
    let work_dir = WorkDir::create()?;

    // Phase A: download, verify, extract
    let archive_path = work_dir.path().join(ARCHIVE_FILE_NAME);
    download_packages(package_urls, &archive_path, expected_sha256.as_deref())?;

    let staging_dir = work_dir.path().join(STAGING_DIR_NAME);
    extract_archive(&archive_path, &staging_dir)?;
    let _ = fs::remove_file(&archive_path); // free disk space early

    // Phase B: apply, possibly from a temporary copy of ourselves
    if restart.is_some() || copy_self || current_exe_inside(&install_dir) {
        status!("Applying the update from a temporary copy of upscript");
        // The worker takes over the work directory and removes it when it is done
        let work_path = work_dir.keep();
        match spawn_apply_worker(&install_dir, main_pe_path, &work_path, restart) {
            Ok(()) => {
                status!("Update prepared, handing over to the temporary copy");
                Ok(EXIT_HANDOFF)
            }
            Err(e) => {
                eprintln!("failed to spawn apply worker: {}", e);
                drop(WorkDir::adopt(work_path)); // nobody else will clean it up
                Err(EXIT_COPY_SELF_ERROR)
            }
        }
    } else {
        apply_update(&install_dir, main_pe_path, work_dir, &mut None)?;
        Ok(EXIT_OK)
    }
}

/// Validate and normalize a hex encoded SHA-256
fn normalize_sha256(value: &str) -> Result<String, i32> {
    let normalized = value.trim().to_ascii_lowercase();
    if normalized.len() == 64 && normalized.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(normalized)
    } else {
        eprintln!("invalid sha256 value: expected 64 hexadecimal characters");
        Err(EXIT_PARSE_ERROR)
    }
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Download all volumes in order, appending them to a single archive file while hashing the bytes
fn download_packages(
    urls: &[String],
    archive_path: &Path,
    expected_sha256: Option<&str>,
) -> Result<(), i32> {
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30 * 60)) // total per volume, including slow links
        .build()
        .map_err(|e| {
            eprintln!("failed to build http client: {}", e);
            EXIT_OTHER_ERROR
        })?;

    let mut archive = File::create(archive_path).map_err(|e| {
        eprintln!("failed to create file {:?}: {}", archive_path, e);
        EXIT_FILE_ERROR
    })?;
    let mut hasher = Sha256::new();

    for (index, url) in urls.iter().enumerate() {
        status!("Downloading [{}/{}]: {}", index + 1, urls.len(), url);
        download_append(&client, url, &mut archive, &mut hasher)?;
    }

    archive.flush().map_err(|e| {
        eprintln!("failed to write file {:?}: {}", archive_path, e);
        EXIT_FILE_ERROR
    })?;

    status!("Verifying SHA-256...");
    let actual = to_hex(&hasher.finalize());
    match expected_sha256 {
        Some(expected) if expected == actual => status!("Checksum OK (sha256 {})", actual),
        Some(expected) => {
            eprintln!("checksum mismatch: expected sha256 {}, got {}", expected, actual);
            return Err(EXIT_CHECKSUM_ERROR);
        }
        None => eprintln!(
            "warning: no sha256 provided, package integrity is NOT verified (computed sha256: {})",
            actual
        ),
    }

    Ok(())
}

/// Download one URL and append its content to `out`, feeding every byte to `hasher`
fn download_append(
    client: &Client,
    url: &str,
    out: &mut File,
    hasher: &mut Sha256,
) -> Result<(), i32> {
    let mut resp = client.get(url).send().map_err(|e| {
        eprintln!("network error while downloading {}: {}", url, e);
        EXIT_NETWORK_ERROR
    })?;

    if !resp.status().is_success() {
        eprintln!("bad status {} when downloading {}", resp.status(), url);
        return Err(EXIT_NETWORK_ERROR);
    }

    let total = resp.content_length();
    let mut downloaded: u64 = 0;
    let mut buffer = vec![0u8; DOWNLOAD_BUFFER_SIZE];
    let started = Instant::now();
    let mut last_report = started;
    let interactive = !silent() && io::stdout().is_terminal();
    let read_timeout = Duration::from_secs(100); // a single read must not exceed 100s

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

        if before.elapsed() > read_timeout {
            eprintln!("read timed out while downloading {}", url);
            return Err(EXIT_NETWORK_ERROR);
        }

        if n == 0 {
            break; // done
        }

        out.write_all(&buffer[..n]).map_err(|e| {
            eprintln!("failed to write downloaded data: {}", e);
            EXIT_FILE_ERROR
        })?;
        hasher.update(&buffer[..n]);
        downloaded += n as u64;

        if last_report.elapsed() >= Duration::from_millis(500) || total == Some(downloaded) {
            last_report = Instant::now();
            let mib = downloaded as f64 / 1048576.0;
            let speed = mib / started.elapsed().as_secs_f64().max(0.001);
            let status = match total.filter(|&size| size > 0) {
                Some(size) => {
                    let full = size as f64 / 1048576.0;
                    let percent = 100.0 * mib / full;
                    let eta = ((full - mib) / speed).ceil() as u64;
                    format!("{percent:5.1}%  {mib:.2}/{full:.2} MiB  {speed:.2} MiB/s  ETA {}:{:02}", eta / 60, eta % 60)
                }
                None => format!("{mib:.2} MiB  {speed:.2} MiB/s"),
            };
            if interactive {
                print!("\r{status:<74}");
                let _ = io::stdout().flush();
            } else {
                status!("{status}");
            }
        }
    }
    if interactive { status!(); }

    // A connection that closes early looks like a normal end of stream, so compare sizes
    if let Some(total) = total {
        if downloaded != total {
            eprintln!(
                "incomplete download of {}: received {} of {} bytes",
                url, downloaded, total
            );
            return Err(EXIT_NETWORK_ERROR);
        }
    }

    status!("Download complete: {} ({} bytes)", url, downloaded);
    Ok(())
}

/// Extract an archive (7z) into the target directory
fn extract_archive(archive_path: &Path, out_dir: &Path) -> Result<(), i32> {
    status!("Extracting: {:?}", archive_path);

    // Make sure the output directory exists
    if let Err(e) = fs::create_dir_all(out_dir) {
        eprintln!("failed to create output directory {:?}: {}", out_dir, e);
        return Err(EXIT_FILE_ERROR);
    }

    // Extract with sevenz_rust
    let mut count = 0;
    let result = decompress_file_with_extract_fn(archive_path, out_dir, |entry, reader, path| {
        if !entry.is_directory() {
            count += 1;
            status!("Extracting [{count}] {}", entry.name());
        }
        default_entry_extract_fn(entry, reader, path)
    });
    if let Err(e) = result {
        eprintln!("Extract failed: {}", e);
        return Err(EXIT_FILE_ERROR);
    }

    status!("Extraction complete.");
    Ok(())
}

/// Phase B: replace the files in `install_dir` with the extracted ones.
///
/// 1. Place every new file next to its target as `<name>.upscript-new` (application still running)
/// 2. Kill all processes running from the install directory and wait until they are gone
/// 3. Swap file by file: `x` -> `x.upscript-old`, `x.upscript-new` -> `x`
/// 4. On any failure restore the old files; on success delete the `.upscript-old` backups
///
/// Renames never copy data, so the window in which the install directory is inconsistent is short.
/// A rename also fails if another process still holds the file, which makes it the lock check.
fn apply_update(
    install_dir: &Path,
    main_pe_path: &str,
    work_dir: WorkDir,
    restart: &mut Option<&Path>,
) -> Result<(), i32> {
    let staging_dir = work_dir.path().join(STAGING_DIR_NAME);
    if !staging_dir.is_dir() {
        eprintln!("staging directory {:?} does not exist", staging_dir);
        return Err(EXIT_FILE_ERROR);
    }
    let main_exe = install_dir.join(main_pe_path);

    // Step 1: nothing in the install directory changes except for the extra `.upscript-new` files
    let mut plan = UpdatePlan::default();
    status!("Preparing new files...");
    if let Err(e) = plan.place_new_files(&staging_dir, install_dir) {
        eprintln!("failed to prepare update: {}", e);
        plan.discard();
        return Err(EXIT_FILE_ERROR);
    }
    status!("Prepared {} file(s)", plan.swaps.len());

    // Step 2: stop the application only now, right before the swap
    let killed = match kill_all_process_in_dir(install_dir) {
        Ok(killed) => killed,
        Err(e) => {
            eprintln!("{}", e);
            plan.discard();
            return Err(EXIT_UPDATE_FAILED);
        }
    };

    // Step 3 + 4
    status!("Swapping files...");
    if let Err(e) = plan.commit() {
        eprintln!("update failed: {}", e);
        eprintln!("Rolling back...");
        let rolled_back = plan.rollback();
        plan.discard();
        if rolled_back {
            status!("Rollback complete, previous version restored");
            if killed > 0 && restart.is_none() {
                // The application was running before the update: bring it back
                let _ = launch_exe(&main_exe, true);
            }
        } else {
            *restart = None; // Never run a partially restored application.
            eprintln!("warning: rollback incomplete, the install directory may be inconsistent");
        }
        return Err(EXIT_UPDATE_FAILED);
    }
    plan.finish();

    status!("Update complete");

    // Clean up the work directory now, before launching the main executable
    drop(work_dir);

    *restart = None; // The old version has been replaced.
    launch_exe(&main_exe, false)
}

/// One file to be replaced: `new` is swapped into `target`, the previous `target` is parked in `old`
struct FileSwap {
    target: PathBuf,
    new: PathBuf,
    old: PathBuf,
    /// `target` has been moved to `old`
    backed_up: bool,
    /// `new` has been moved to `target`
    installed: bool,
}

#[derive(Default)]
struct UpdatePlan {
    swaps: Vec<FileSwap>,
    /// Directories created for the update, in creation order
    created_dirs: Vec<PathBuf>,
}

impl UpdatePlan {
    /// Move (or copy, across volumes) every extracted file next to its target as `<name>.upscript-new`
    fn place_new_files(&mut self, staging_dir: &Path, install_dir: &Path) -> Result<(), String> {
        for entry in walkdir::WalkDir::new(staging_dir).min_depth(1).sort_by_file_name() {
            let entry = entry.map_err(|e| format!("failed to walk {:?}: {}", staging_dir, e))?;
            let rel = entry
                .path()
                .strip_prefix(staging_dir)
                .map_err(|e| format!("unexpected path {:?}: {}", entry.path(), e))?;
            let target = install_dir.join(rel);
            let existing = fs::symlink_metadata(&target).ok();

            if entry.file_type().is_dir() {
                if existing.as_ref().is_some_and(|m| !m.is_dir()) {
                    return Err(format!("{:?} exists but is not a directory", target));
                }
                self.create_dir_tracked(&target)?;
            } else if entry.file_type().is_file() {
                if existing.as_ref().is_some_and(|m| m.is_dir()) {
                    return Err(format!("{:?} exists but is a directory", target));
                }
                if let Some(parent) = target.parent() {
                    self.create_dir_tracked(parent)?;
                }

                let new = with_suffix(&target, NEW_SUFFIX);
                let old = with_suffix(&target, OLD_SUFFIX);
                place_file(entry.path(), &new)?;
                // Registered only after the file really exists, so `discard` never has to guess
                self.swaps.push(FileSwap {
                    target,
                    new,
                    old,
                    backed_up: false,
                    installed: false,
                });
            } else {
                eprintln!("warning: skipping unsupported entry {:?}", rel);
            }
        }
        Ok(())
    }

    /// Create `dir` (and missing parents) and remember what was created, to be able to undo it
    fn create_dir_tracked(&mut self, dir: &Path) -> Result<(), String> {
        let mut missing = Vec::new();
        let mut current = dir;
        while !current.exists() {
            missing.push(current.to_path_buf());
            match current.parent() {
                Some(parent) => current = parent,
                None => break,
            }
        }

        fs::create_dir_all(dir).map_err(|e| format!("failed to create directory {:?}: {}", dir, e))?;

        missing.reverse(); // shallowest first, i.e. creation order
        self.created_dirs.extend(missing);
        Ok(())
    }

    /// Swap all files. Stops at the first failure and leaves the state for `rollback`
    fn commit(&mut self) -> Result<(), String> {
        let total = self.swaps.len();
        for (index, swap) in self.swaps.iter_mut().enumerate() {
            status!("Installing [{}/{}] {}", index + 1, total, swap.target.display());
            if fs::symlink_metadata(&swap.target).is_ok() {
                rename_with_retry(&swap.target, &swap.old)
                    .map_err(|e| format!("failed to move away {:?}: {}", swap.target, e))?;
                swap.backed_up = true;
            }

            rename_with_retry(&swap.new, &swap.target)
                .map_err(|e| format!("failed to install {:?}: {}", swap.target, e))?;
            swap.installed = true;
        }
        Ok(())
    }

    /// Undo `commit`. Returns false if some file could not be restored
    fn rollback(&mut self) -> bool {
        let mut complete = true;
        for swap in self.swaps.iter_mut().rev() {
            if swap.backed_up {
                // Restoring the old file replaces the new one if it was already installed
                match rename_with_retry(&swap.old, &swap.target) {
                    Ok(()) => {
                        swap.backed_up = false;
                        swap.installed = false;
                    }
                    Err(e) => {
                        eprintln!("failed to restore {:?}: {}", swap.target, e);
                        complete = false;
                    }
                }
            } else if swap.installed {
                // The file did not exist before the update
                match fs::remove_file(&swap.target) {
                    Ok(()) => swap.installed = false,
                    Err(e) => {
                        eprintln!("failed to remove {:?}: {}", swap.target, e);
                        complete = false;
                    }
                }
            }
        }
        complete
    }

    /// Remove leftover `.upscript-new` files and the directories created for the update
    fn discard(&mut self) {
        for swap in &self.swaps {
            let _ = fs::remove_file(&swap.new);
        }
        // Only succeeds for directories that are empty, which is exactly what we want
        for dir in self.created_dirs.iter().rev() {
            let _ = fs::remove_dir(dir);
        }
    }

    /// Delete the backups of the previous version after a successful update
    fn finish(&mut self) {
        for swap in self.swaps.iter().filter(|s| s.backed_up) {
            if let Err(e) = fs::remove_file(&swap.old) {
                eprintln!("warning: could not remove backup {:?}: {}", swap.old, e);
            }
        }
    }
}

/// Append a suffix to the full file name (`a.dll` -> `a.dll.upscript-new`)
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Move a file; fall back to copying when source and destination are on different volumes
fn place_file(src: &Path, dst: &Path) -> Result<(), String> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }

    fs::copy(src, dst).map(|_| ()).map_err(|e| {
        let _ = fs::remove_file(dst); // do not leave a partial file behind
        format!("failed to copy {:?} to {:?}: {}", src, dst, e)
    })
}

/// Rename, retrying for a while because antivirus and the OS may hold a file for a short time
fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 1;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if attempt >= RENAME_RETRIES || e.kind() == std::io::ErrorKind::NotFound => {
                return Err(e);
            }
            Err(_) => {
                attempt += 1;
                thread::sleep(RENAME_RETRY_DELAY);
            }
        }
    }
}

/// Launch an executable (with its own directory as working directory, like a normal start)
fn launch_exe(exe: &Path, restored: bool) -> Result<(), i32> {
    status!("Launching: {}", exe.display());

    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;

        // The application must outlive the updater without keeping its console open.
        const DETACHED_PROCESS: u32 = 0x00000008;
        cmd.creation_flags(DETACHED_PROCESS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    }
    if let Some(dir) = exe.parent() {
        cmd.current_dir(dir);
    }
    if restored {
        cmd.env("UPSCRIPT_RESTORED", "1");
    }
    cmd.spawn().map_err(|e| {
        eprintln!("Failed to launch main exe: {}", e);
        EXIT_UPDATE_FAILED
    })?;
    Ok(())
}

/// Whether the running upscript executable lives inside the install directory.
/// If that cannot be determined, assume it does (the safe answer).
fn current_exe_inside(install_dir: &Path) -> bool {
    let exe = match env::current_exe().and_then(fs::canonicalize) {
        Ok(exe) => exe,
        Err(_) => return true,
    };
    match fs::canonicalize(install_dir) {
        Ok(dir) => exe.starts_with(dir),
        Err(_) => false,
    }
}

/// Copy the current executable to temp and start it with the hidden `apply` subcommand.
///
/// Each run gets its own UUID directory, so concurrent updates (e.g. two different
/// applications using upscript at the same time) never interfere with each other.
/// The directory is intentionally not removed here: the worker is running from it.
/// Leftover directories are cleaned up by later runs via `cleanup_stale_dirs`.
fn spawn_apply_worker(
    install_dir: &Path,
    main_pe_path: &str,
    work_dir: &Path,
    restart: Option<&Path>,
) -> Result<(), String> {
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

    // Start the worker without waiting for it
    // Inherit the current console so the complete update stays in one window.
    let mut worker = Command::new(&worker_path);
    worker.arg("apply");
    if silent() {
        worker.arg("--silent");
    }
    if let Some(exe) = restart {
        worker.arg("--restart-on-failure").arg(exe);
    }
    worker
        .arg("--install-path")
        .arg(install_dir)
        .arg("--main-pe-path")
        .arg(main_pe_path)
        .arg("--work-dir")
        .arg(work_dir)
        .spawn()
        .map_err(|e| format!("spawn worker failed: {}", e))?;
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
        process.cmd().first().map(PathBuf::from)
    })
}

/// The executable path of `process` if it runs from `canonical_dir` (and is not upscript itself)
fn process_exe_in_dir(
    pid: &sysinfo::Pid,
    process: &sysinfo::Process,
    canonical_dir: &Path,
) -> Option<PathBuf> {
    if pid.as_u32() == std::process::id() {
        return None;
    }
    let exe_path = get_process_exe_path(process)?;
    if is_process_in_directory(&exe_path, canonical_dir) {
        Some(exe_path)
    } else {
        None
    }
}

/// Kill all processes whose executable lives under the target directory and wait until they are
/// gone. Returns the number of processes that were killed.
fn kill_all_process_in_dir(target_dir: &Path) -> Result<usize, String> {
    // Make sure the path exists
    if !target_dir.exists() {
        return Err(format!("Path does not exist: {}", target_dir.display()));
    }

    if !target_dir.is_dir() {
        return Err(format!("Target path is not a directory: {}", target_dir.display()));
    }

    // Resolve the canonical path of the target directory
    let canonical_path = fs::canonicalize(target_dir)
        .map_err(|e| format!("Failed to get canonical path: {}", e))?;

    // Initialize system info
    let mut sys = System::new_all();
    let mut killed_pids: HashSet<u32> = HashSet::new();
    let deadline = Instant::now() + PROCESS_EXIT_TIMEOUT;

    // Termination is asynchronous, so keep scanning until nothing is left. This also catches
    // processes that were started in the meantime (e.g. by a watchdog)
    loop {
        sys.refresh_processes(ProcessesToUpdate::All, true);

        let mut remaining = 0;
        for (pid, process) in sys.processes() {
            if let Some(exe_path) = process_exe_in_dir(pid, process, &canonical_path) {
                remaining += 1;

                if killed_pids.insert(pid.as_u32()) {
                    status!(
                        "Process in install dir is running, attempting to kill: PID={}, Name={:?}, Path={}",
                        pid,
                        process.name(),
                        exe_path.display()
                    );

                    // Try to kill the process
                    if !process.kill() {
                        // Could not kill the process: report and abort
                        return Err(format!("Failed to kill process PID={}", pid));
                    }
                }
            }
        }

        if remaining == 0 {
            break;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "{} process(es) still running from the install directory after being killed",
                remaining
            ));
        }
        thread::sleep(Duration::from_millis(200));
    }

    status!("Successfully killed {} process(es)", killed_pids.len());
    Ok(killed_pids.len())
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
            EXIT_FILE_ERROR
        })?;

        status!("Work dir created: {:?}", path);
        Ok(Self { path })
    }

    /// Take ownership of an existing work directory (it is removed when the result is dropped)
    fn adopt(path: PathBuf) -> Self {
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// Give up ownership: the directory is no longer removed on drop and the caller (or another
    /// process via `adopt`) becomes responsible for it
    fn keep(self) -> PathBuf {
        std::mem::ManuallyDrop::new(self).path.clone()
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        status!("Cleaning up work dir {:?}", self.path);
        if let Err(e) = fs::remove_dir_all(&self.path) {
            eprintln!("warning: failed to remove work dir {:?}: {}", self.path, e);
        }
    }
}
