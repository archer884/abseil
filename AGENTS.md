# AGENTS.md

## Project Overview

**abseil** is a Rust library crate for application state persistence. It provides a simple API to serialize application state to platform-specific data directories.

**Repository**: https://github.com/archer884/abseil  
**License**: MIT/Apache-2.0 dual license

## Essential Commands

```bash
cargo check          # Type check without building
cargo build          # Build the library
cargo test           # Run tests (27 unit tests + 6 README doctests)
cargo test --features locking          # Also run locking tests (33 unit tests + 7 doctests)
cargo test --no-default-features --features toml  # Test a TOML-only build
cargo test --all-features              # Both formats + locking (34 unit tests + 7 doctests)
cargo fmt            # Format code
cargo fmt -- --check # Verify formatting
cargo clippy         # Lint (if clippy is installed)
```

**Note**: No CI configuration exists. No custom rustfmt.toml or clippy.toml—uses defaults.

## Architecture

Two-file library: `src/lib.rs` (~1150 lines) and `src/location.rs` (~150 lines). No binaries, no examples. Unit tests inline in `lib.rs` and `location.rs`: 27 by default, 33 with `locking`, 34 with all features. Note: README.md is included as crate docs via `#![doc = include_str!("../README.md")]`, so its Rust code blocks run as doctests—keep them compiling and passing.

### Core Components

1. **`Provider`** - Main entry point. Created via `Provider::builder(app).build()` (returns `Result<Provider>`). Holds a resolved `Location` internally. Methods:
   - `load<T>()` → Reads and deserializes the storage file. Missing file → `Error::NotFound`; unparseable file → `Error::Serialization`; other read failures → `Error::IO`.
   - `load_or_default<T>()` → Same as `load()` but returns `Default::default()` instead of `Error::NotFound`. Parse errors are still errors—never silently replaced by the default.
   - `store(state)` → Serializes and writes state to storage file
   - `location()` → Returns `&Location` with the resolved storage directory
   - `file_path()` → Full path of the storage file (location + filename)
   - `builder(app)` → Returns `ProviderBuilder` for configuration
   - `lock()` / `try_lock()` → Acquire exclusive advisory lock returning `ProviderGuard` (`locking` feature only)
   - `update(f)` → Atomic read-modify-write cycle under the lock (`locking` feature only)

2. **`Location`** (in `location.rs`, re-exported as `abseil::Location`) - Holds the resolved storage directory as a `PathBuf`. Implements `Display` (shows path). Public methods:
   - `path()` → Returns `&Path` to the resolved directory

3. **`ProviderBuilder`** - Fluent builder for `Provider`. Owns configuration fields (including a `RootLazy` root selector); resolves `Location` at build time via `RootLazy::resolve`. Methods:
   - `with_qualifier(s)` / `with_organization(s)` → Set reverse-domain qualifiers
   - `pretty()` / `compact()` → Choose output style (stored as `Option<bool>`; default is pretty for `use_config_dir()`, compact otherwise)
   - `json()` / `toml()` → Choose the format; each exists only with its feature (default: JSON if the `json` feature is on, else TOML)
   - `with_filename(s)` → Set custom filename (default comes from `Format::default_filename()`: `storage.json` or `storage.toml`)
   - `use_config_dir()` → Store in config directory instead of data directory (on macOS: `~/.config/<app>`, not Application Support; see Gotcha 10)
   - `with_path(path)` → Use an explicit directory, bypassing platform-specific resolution entirely
   - `build()` → Resolves `ProjectDirs`, returns `Result<Provider>`

4. **`ProviderGuard<'a>`** (`locking` feature only) - RAII guard returned by `lock()`/`try_lock()`. Derefs to `Provider` so load-modify-store cycles run under the lock. Lock lives on a sidecar `<filename>.lock` file, is advisory, and is released on drop or process death. Reentrant acquisition on the same thread blocks indefinitely (deadlocks).

5. **`Format`** - `pub(crate)` enum (users pick via `json()`/`toml()`, so they need no extra import) with feature-gated variants `Json` / `Toml`. `Default` is `Json` when the `json` feature is on, else `Toml`. `default_filename()` gives `storage.json` / `storage.toml`.

6. **`Error`** - Unified error type: `AppData(String)` | `IO { path, source: io::Error }` | `NotFound` | `Serialization { path, source: Box<dyn std::error::Error + Send + Sync> }`. Build `IO`/`Serialization` internally with `map_err(Error::io(path))` / `map_err(Error::serialization(path))`—every I/O and format error must carry the path it concerns.

7. **`stringify` module** - Internal abstraction over serialization formats (see Features below)

### Module Structure

- **`location.rs`** - Contains the `RootLazy` enum, the `Location` struct, and path resolution
  - `RootLazy` (`pub(crate)`: `PlatformData` | `PlatformConfig` | `Path(PathBuf)`) has `resolve()`, returning `Resolved { location, legacy_dir }`. `legacy_dir` is only set for the macOS config dir.
  - `unix_config_dir(xdg, home, app)` is a pure function (unit-tested on every platform) computing `$XDG_CONFIG_HOME/<app>` or `~/.config/<app>`
  - `Location` is `pub` with public `path()` method and `Display` impl

### Serialization Format Abstraction

The `stringify` module has `to_string(format, value, pretty)` and `from_str(format, s)`, which `match` on `Format` with `#[cfg]`-gated arms. Its error type is `Box<dyn std::error::Error + Send + Sync>`, which becomes `Error::Serialization`. Both features can be enabled at once; the format is picked at runtime per provider.

## Features

```toml
[features]
default = ["json"]    # JSON by default
json = ["dep:serde_json"]
toml = ["dep:toml"]   # Can be combined with json; select via .json()/.toml() on the builder
locking = []          # Advisory cross-process file locking; no extra deps; needs Rust 1.89+ (stabilized File::lock)
```

At least one of `json`/`toml` must be enabled; otherwise a `compile_error!` fires. `rust-version = "1.85"` is declared in Cargo.toml (edition 2024); `locking` needs 1.89.

## Key Patterns

### File Storage Location
- Uses `directories::ProjectDirs` for platform-specific paths, except the macOS config dir, which abseil computes itself (`~/.config/<app>`)
- `Provider::location()` returns the resolved `Location`
- Default is `data_dir()`, but can be configured to use the config dir via `use_config_dir()`
- Default filename matches format: `storage.json` for JSON, `storage.toml` for TOML (`Format::default_filename()`)
- Custom filename can be set via `with_filename()`

### Error Handling
- `Error` implements `Display`, `std::error::Error`, and `From<Error> for io::Error` (no `From<io::Error>`: there'd be no path)
- Converting to `io::Error` wraps the whole `Error` (so the message keeps the path) with kind: `IO` → the source's kind, `NotFound` → `NotFound`, `Serialization` → `InvalidData`, `AppData` → `Other`
- `IO` and `Serialization` display as `<path>: <source message>`, so `source()` returns the inner error's `source()` (returning the inner error itself would print its message twice)

### Builder Pattern
`Provider::builder(app)` returns `ProviderBuilder` (a standalone struct, not a newtype). Chain methods, then call `.build()` which returns `Result<Provider>` (location resolution happens at build time).

## Dependencies

| Crate | Purpose |
|-------|---------|
| `directories` | Platform-specific data directories |
| `serde` | Serialization framework |
| `serde_json` | JSON format (optional, default) |
| `tempfile` | Atomic file writes (temp file + rename) |
| `toml` | TOML format (optional) |

## Gotchas

1. **Filename matches format**: the default filename follows the provider's `Format`, not the enabled features: `storage.json` or `storage.toml`.

2. **No legacy compatibility**: since 0.6, `persist.json` and wrapped `{"state": ...}` payloads (written by 0.4 and earlier) are not read. Don't reintroduce a fallback parse: a retry that fails replaces the real error with a misleading one.

3. **Dir selection**: Storage uses `data_dir()` by default. Use `use_config_dir()` to store in the config dir instead. `RootLazy::resolve` in `location.rs` controls this behavior.

4. **Feature-gated enum variants**: `Format::Json`/`Format::Toml` exist only with their feature, so code (including tests) that names a variant needs a matching `#[cfg]`. Format-agnostic tests use `Format::default()`.

5. **Trait bounds**: `load<T>()` takes `T: DeserializeOwned` (equivalent to `for<'de> Deserialize<'de>`); `load_or_default<T>()` additionally requires `T: Default`.

6. **Pretty vs. compact**: The default is pretty for `use_config_dir()` and compact otherwise; `pretty()`/`compact()` override it. Don't turn `pretty()` into `pretty(bool)`—existing callers use `.pretty()`.

7. **Tests**: 27 unit tests (33 with `locking`, 34 with all features) covering roundtrip, parse-error reporting, builder config, formats, errors, macOS config migration, and locking (including a multithreaded `update()` race test). All use `tempfile` to avoid polluting real directories. README code blocks run as doctests; the locking example is `#[cfg(feature = "locking")]`-gated so it only runs with that feature enabled.

8. **qualifier/organization are Optional**: `ProjectDirs::from()` receives empty strings for `None` values, not the field names.

9. **Locking is advisory and non-reentrant**: The `locking` feature takes locks on a sidecar `<filename>.lock` file (never replaced by atomic renames, so the lock stays meaningful across writes). Writers that don't take the lock are unaffected. Acquiring the lock reentrantly on the same thread (e.g. calling `update()` or `lock()` while a guard is held) blocks indefinitely. `try_lock()` fails with `Error::IO { source, .. }` where `source.kind()` is `io::ErrorKind::WouldBlock` if the lock is held.

10. **macOS config migration (temporary)**: Before 0.6, the macOS config dir was `~/Library/Application Support/<id>/`. `Provider::retire_legacy_config()` runs at the start of `load()`/`store()`: it moves the old file to the new location, or deletes it if the new file already exists, then deletes the old `.lock` sidecar and `remove_dir`s the old directory (only succeeds if empty—never use `remove_dir_all`). Every failure is ignored; `readable_path()` makes `load()` fall back to the old file if the move failed. Tests set `provider.legacy_dir` directly on a temp dir. Remove `legacy_dir`, `retire_legacy_config`, `readable_path`, and `move_file` in 0.7 or 0.8.

## Conventions

- **Edition**: Rust 2024 (unusual—most crates use 2021)
- **Error types**: Derive `Debug`, implement `Display` and `std::error::Error`
- **Builder pattern**: Standalone `ProviderBuilder` struct with consuming self methods; `build()` returns `Result<Provider>`
- **Module visibility**: `stringify` and `location` modules are private; `Location` is re-exported at the crate root; `RootLazy`/`Resolved`/`Format` are `pub(crate)`
- **Type alias**: `pub type Result<T, E = Error>` for crate-local convenience

## What's Missing (for contributors)

- No examples directory
- No CI/CD configuration
- `rust-version = "1.85"` is declared but not verified by CI
