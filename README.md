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

### `check`

Fetches the version manifest and compares it against the current version.

```sh
upscript check --current-version 1.2.0 --version-url https://example.com/version.json
```

### `update`

Downloads the given packages, extracts them, overwrites the install directory, and launches the main executable.

```sh
upscript update \
  --install-path /path/to/app \
  --main-pe-path app.exe \
  --package-urls https://example.com/app.7z.001 \
  --package-urls https://example.com/app.7z.002
```

- `--main-pe-path` is relative to `--install-path`.
- Multiple `--package-urls` are treated as split volumes and concatenated in the given order before extraction.
- Packages must be 7z archives.

### `check-update`

Runs `check`, then `update` using the package information from the manifest if an update is needed.

```sh
upscript check-update \
  --current-version 1.2.0 \
  --version-url https://example.com/version.json \
  --install-path /path/to/app
```

## Version manifest

```json
{
  "version": "1.3.0",
  "package_urls": ["https://example.com/app.7z.001", "https://example.com/app.7z.002"],
  "main_pe_path": "app.exe"
}
```

Versions are dot-separated integers (e.g. `1.3.0` or `1.3.0.12`). Missing components are treated as `0`.

## How updating works

Before updating, upscript copies itself to `<temp>/upscript-workers/<uuid>/` and re-launches from there, so the install directory (which may contain upscript itself) can be overwritten safely. The copy then:

1. Terminates any running process whose executable lives under the install directory
2. Downloads and merges the packages into a temporary work directory
3. Extracts the archive and overwrites the install directory
4. Launches the main executable

The work directory (`<temp>/upscript-work/<uuid>/`) is removed when the update finishes, whether it succeeds or fails. Leftovers from runs that were killed outright are removed on later runs: worker copies after one hour, work directories after 24 hours.

Note that the original process exits as soon as the worker starts, so callers currently cannot wait for the update to finish by waiting on the process.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | No update needed |
| 2 | Update available (`check` only) |
| 4 | Network error |
| 5 | Parse error (manifest or version) |
| 8 | Other error |
| 9 | Failed to spawn the self worker |
