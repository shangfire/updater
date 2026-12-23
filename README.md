# upscript

A script-driven, language-agnostic application updater.

upscript is a standalone executable that checks for, downloads, and installs updates for another application. Integration is done purely through the command line, exit codes, and stdout, so it works with any language or toolchain.

> **Status:** early development. The current version uses a fixed JSON manifest for version checks. Script-driven checks and lifecycle hooks are being designed and the CLI may change.

## Build

```sh
cargo build --release
```

The binary is written to `target/release/upscript(.exe)`.

## Usage

On Windows, commands use the existing console or allocate one if launched without a console.
The internal apply worker inherits the update console. Pass `--silent` to suppress console
creation, normal output and interactive prompts. Exit codes and stderr remain available.
For example, use `upscript check --silent --current-version 1.2.0 --version-url https://example.com/version.json`
for background checks.

### `check`

Fetches the version manifest and compares it against the current version.

```sh
upscript check --current-version 1.2.0 --version-url https://example.com/version.json
```

### `update`

Downloads the given packages, verifies them, extracts them, swaps the files into the install directory, and launches the main executable.

```sh
upscript update \
  --install-path /path/to/app \
  --main-pe-path app.exe \
  --package-urls https://example.com/app.7z.001 \
  --package-urls https://example.com/app.7z.002 \
  --sha256 <sha256 of the complete app.7z>
```

- `--main-pe-path` is relative to `--install-path`.
- Multiple `--package-urls` are treated as split volumes and concatenated in the given order.
- Packages must be 7z archives.
- `--sha256` is the SHA-256 (hex) of the complete archive, i.e. all volumes concatenated. On mismatch the update is aborted with exit code 6 before anything is touched. If it is omitted a warning is printed together with the computed hash.
- `--copy-self` applies the update from a temporary copy of upscript (see below). This is done automatically when upscript lives inside the install directory.

### `check-update`

Runs `check`, then `update` using the package information from the manifest if an update is needed.

```sh
upscript check-update \
  --current-version 1.2.0 \
  --version-url https://example.com/version.json \
  --install-path /path/to/app
```

### Applications that exit before downloading

For a GUI that closes after starting the updater, launch `check-update` with
`--restart-on-failure <absolute-path-to-current-executable>`. Only exit the GUI if process creation
succeeds. The updater shows transfer progress, verification, extraction and installation in that
console. A temporary worker inherits the console and handles the file swap.

If the second check finds no update, or preparation fails, the current application is reopened.
A successful rollback also reopens the application. If rollback is incomplete, the updater leaves
the installation stopped. A restored application receives `UPSCRIPT_RESTORED=1` so it can skip
one automatic check. On errors the interactive console waits for Enter. A forced termination of
the updater cannot perform this recovery.

## Version manifest

```json
{
  "version": "1.3.0",
  "package_urls": ["https://example.com/app.7z.001", "https://example.com/app.7z.002"],
  "main_pe_path": "app.exe",
  "sha256": "<sha256 of the complete app.7z>"
}
```

`sha256` is optional. Versions are dot-separated integers (e.g. `1.3.0` or `1.3.0.12`). Missing components are treated as `0`.

## How updating works

The update runs in two phases.

**Phase A: prepare.** The install directory is not touched and the application keeps running.

1. Download all volumes, appending them to one archive file in a temporary work directory (`<temp>/upscript-work/<uuid>/`) while hashing the bytes. The size of every volume is compared to its `Content-Length`.
2. Verify the SHA-256 of the complete archive.
3. Extract the archive into a staging directory.

**Phase B: apply.**

1. Place every new file next to its target as `<name>.upscript-new`.
2. Kill every process whose executable lives under the install directory and wait until they are gone.
3. Swap file by file: `x` is renamed to `x.upscript-old`, then `x.upscript-new` is renamed to `x`. A rename that fails (for example because another process still holds the file) aborts the swap.
4. On failure every swapped file is restored, new files and directories are removed, and the previous version of the application is started again. On success the `.upscript-old` backups are deleted and the main executable is launched with the install directory as its working directory.

Only files contained in the package are replaced. Everything else in the install directory (configuration, user data, ...) is left alone, and files that exist in the old version but not in the package are not removed.

The swap consists of renames only, so the time the install directory is inconsistent is short, but it is not atomic: a crash or power loss in the middle of the swap can leave a mix of old and new files.

### Self copy

If upscript itself lives inside the install directory it would be killed together with the application and its own file would be replaced while running. In that case (or with `--copy-self`) phase B is run by a temporary copy of upscript in `<temp>/upscript-workers/<uuid>/`. The original process returns exit code 10 as soon as the copy has been started, and the copy takes over the work directory and removes it when it is done.

Because the original process exits early, the caller cannot observe the result of phase B in this mode. Exit code 10 only means that download, verification and extraction succeeded.

The work directory is removed when the update finishes, whether it succeeds or fails. Leftovers from runs that were killed outright are removed on later runs: worker copies after one hour, work directories after 24 hours.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | No update needed |
| 2 | Update available (`check` only) |
| 3 | Applying the update failed; the install directory was rolled back (or never touched) |
| 4 | Network error |
| 5 | Parse error (manifest, version or `--sha256` value) |
| 6 | Checksum mismatch |
| 7 | File error (disk, extraction, ...) |
| 8 | Other error |
| 9 | Failed to start the temporary copy of upscript |
| 10 | Update prepared, the temporary copy is applying it (see "Self copy") |
