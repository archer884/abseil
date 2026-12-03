# Abseil

An easy app storage provider for Rust.

## Overview

Abseil provides a simple API to persist application state to platform-specific data directories, with atomic writes and optional cross-process locking.

## Features

- **Simple API**: `Provider::builder("app").build()?.store(state)` / `provider.load()`
- **Platform-aware**: Uses OS-specific data directories via the `directories` crate
- **Configurable**: Custom filenames, pretty or compact output, config vs data directory, explicit paths
- **Format support**: JSON (default) and/or TOML, chosen per provider
- **Display**: `Provider` and `Location` implement `Display` for easy path printing
- **Optional locking**: Advisory cross-process file locking via the opt-in `locking` feature

## Usage

```rust,no_run
use abseil::Provider;

# use serde::{Deserialize, Serialize};
#
# #[derive(Default, Serialize, Deserialize)]
# struct MyState { count: u32 }
#
# let my_state = MyState { count: 1 };
#
// Create a provider
let provider = Provider::builder("my-app").build()?;

// Store state
provider.store(&my_state)?;

// Load state (errors if no saved state exists)
let state: MyState = provider.load()?;

// Or load with a default fallback
let state: MyState = provider.load_or_default()?;
#
# Ok::<(), Box<dyn std::error::Error>>(())
```

### Builder Pattern

```rust,no_run
# use abseil::Provider;
#
// Standard platform-specific storage
let provider = Provider::builder("my-app")
    .with_qualifier("com")
    .with_organization("example")
    .pretty()
    .with_filename("config.json")
    .use_config_dir()
    .build()?;

// Or use an explicit path (bypasses platform resolution)
let provider = Provider::builder("my-app")
    .with_path("/custom/storage/path")
    .build()?;
#
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Serialization Formats

- **JSON** (`json` feature, on by default): `serde_json`, stored as `storage.json`
- **TOML** (`toml` feature): `toml`, stored as `storage.toml`

Enable either or both. JSON is the default format when the `json` feature is
on; otherwise TOML is. With both enabled, choose per provider:

```rust
# #[cfg(feature = "toml")]
# fn toml_provider() -> abseil::Result<()> {
use abseil::Provider;

let provider = Provider::builder("my-app")
    .toml()
    .build()?;
# Ok(())
# }
```

For a TOML-only build, use `default-features = false, features = ["toml"]`.
At least one of the two features must be enabled.

## Changing Your State Type

Adding a field to a saved struct is the most common way app state changes, and
by default it breaks every file saved before the change: serde reports the new
field as missing. Put `#[serde(default)]` on the struct (it needs a `Default`
impl) so that fields absent from an older file are filled in from
`Default::default()`:

```rust
# use serde::{Deserialize, Serialize};
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    volume: u8,
    // Added later: older files don't have it, so it comes from Settings::default().
    theme: String,
}
```

`load_or_default()` falls back to the default **only when there is no storage
file**. A file that exists but can't be parsed returns `Error::Serialization`,
so a careless change to the state type never quietly replaces a user's saved
settings. To recover deliberately, match on that error:

```rust,no_run
use abseil::{Error, Provider};
# use serde::{Deserialize, Serialize};
#
# #[derive(Default, Serialize, Deserialize)]
# #[serde(default)]
# struct Settings { volume: u8 }

let provider = Provider::builder("my-app").build()?;
let settings: Settings = match provider.load_or_default() {
    Ok(settings) => settings,
    Err(Error::Serialization { path, source }) => {
        // Keep the unreadable file for the user instead of overwriting it.
        std::fs::rename(&path, path.with_extension("bak"))?;
        eprintln!("saved settings could not be read ({source}); using defaults");
        Settings::default()
    }
    Err(e) => return Err(e.into()),
};
#
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Concurrent Access

By default, `load()` and `store()` are unsynchronized: two processes sharing a
storage location can race, and the last write silently wins. The opt-in
`locking` feature (no additional dependencies, requires Rust 1.89+) adds
advisory cross-process file locking so cooperating writers can serialize
load-modify-store cycles:

```rust
# use abseil::Provider;
# use serde::{Deserialize, Serialize};
#
# #[derive(Default, Serialize, Deserialize)]
# struct Count { total: u32 }
#
# #[cfg(feature = "locking")]
# fn lock_and_update(provider: &Provider) -> abseil::Result<()> {
#
// Atomic read-modify-write under the lock:
let state: Count = provider.update(|c: &mut Count| {
    c.total += 1;
    Ok(())
})?;

// Or hold a lock guard manually:
let guard = provider.lock()?;          // or try_lock()? for non-blocking
let mut state: Count = guard.load_or_default()?;
state.total += 1;
guard.store(&state)?;
#
# Ok(())
# }
#
# #[cfg(feature = "locking")]
# {
#     let dir = tempfile::tempdir().unwrap();
#     let provider = Provider::builder("my-app").with_path(dir.path()).build().unwrap();
#     lock_and_update(&provider).unwrap();
# }
```

Locks are taken on a sidecar `<filename>.lock` file, released on drop or
process death, and advisory—writers that don't take the lock are unaffected.

## Platform Directories

Most paths come from the [`directories`](https://docs.rs/directories) crate. For
`Provider::builder("My App").with_qualifier("com").with_organization("Example")`:

| OS      | Data directory (default)                              | Config directory (`use_config_dir()`)                   |
|---------|-------------------------------------------------------|---------------------------------------------------------|
| Linux   | `~/.local/share/myapp/`                               | `~/.config/myapp/`                                      |
| macOS   | `~/Library/Application Support/com.Example.My-App/`   | `~/.config/myapp/`                                      |
| Windows | `C:\Users\{user}\AppData\Roaming\Example\My App\data\` | `C:\Users\{user}\AppData\Roaming\Example\My App\config\` |

- **Linux** uses only the application name, lowercased with whitespace removed
  (`My App` → `myapp`), and honors `$XDG_DATA_HOME` / `$XDG_CONFIG_HOME`.
- **macOS** config follows the Linux convention—`~/.config/myapp/`, or
  `$XDG_CONFIG_HOME/myapp/` when that is set—so config files live where
  command-line users expect them, with no spaces in the path. The data directory
  joins the non-empty parts with dots and replaces spaces in the organization
  and application with hyphens.
- **Windows** uses the organization and application (no qualifier), under
  `AppData\Roaming`, with `data` and `config` subdirectories.

`provider.location()` and `provider.file_path()` report the resolved paths at runtime.

Output is pretty-printed by default in the config directory, since config files
are meant to be read and edited, and compact everywhere else. Call `.pretty()`
or `.compact()` on the builder to choose explicitly.

## Changes in 0.6.0

### Breaking changes

- **The legacy `persist.json` fallback is gone**, along with support for the
  wrapped `{"state": ...}` payloads that 0.4 and earlier wrote. `load()` reads
  only the configured storage file. To upgrade from 0.4 or earlier, load and
  store once with 0.5, or rename `persist.json` and unwrap its `state` field.
- `load()` reports a storage file that can't be parsed as
  `Error::Serialization` (previously `Error::IO` with kind `InvalidData`), and
  the error describes the actual problem rather than a missing `state` field.
  Converting to `io::Error` still yields `InvalidData`.
- Errors name the file they're about: `Error::IO` and `Error::Serialization`
  are now `{ path, source }` struct variants, and display as
  `<path>: <message>`. `Error::Serialization`'s `source` is a
  `Box<dyn std::error::Error + Send + Sync>`; use `downcast_ref` to reach
  `serde_json::Error` or the `toml` error types. The `From<io::Error>` and
  `From<serde_json::Error>` impls for `Error` were removed. Converting an
  `Error` to `io::Error` keeps the kind and the path in the message.
- The format is chosen at runtime. Enabling both `json` and `toml` is now
  supported (select with `.json()` / `.toml()` on the builder) instead of
  silently meaning JSON.
  Building with neither is a clear compile error.
- **On macOS, `use_config_dir()` now means `~/.config/<app>/`** (or
  `$XDG_CONFIG_HOME/<app>/`) instead of `~/Library/Application Support/<id>/`,
  where `<app>` is the application name lowercased with whitespace removed.
  Existing files are migrated automatically: on the next `load()` or
  `store()`, the old file is moved to the new location, its `.lock` sidecar is
  deleted, and the old directory is removed if that leaves it empty. Migration
  is best effort and never fails a call; if the file can't be moved, `load()`
  reads it from the old location. This migration will be removed in a future
  release (0.7 or 0.8).
- `use_config_dir()` now defaults to pretty output; other providers remain
  compact. Use `.compact()` to opt out.
- Declares `rust-version = "1.85"` (the `locking` feature needs 1.89).

### New features

- `ProviderBuilder::json()` and `ProviderBuilder::toml()` select the format.
- `ProviderBuilder::compact()`, the counterpart to `pretty()`.
- `Location` is now exported as `abseil::Location`.
- `Provider::file_path()` returns the full path of the storage file.
- `Error` implements `source()`, so error reporters can follow the cause chain.

## Changes in 0.5

### Breaking changes

- `load()` now returns `T` directly instead of `Abseil<T>`. A new `load_or_default()` method returns `T::default()` when no persisted state exists.
- `store()` writes `T` directly—state is no longer wrapped in `Abseil<T>`.
- Providers are compact by default. Call `.pretty()` on the builder for human-readable output.
- `PersistBuilder` renamed to `ProviderBuilder`.
- `Provider::new()` removed—use `Provider::builder()` instead.
- `Error::AppData` now holds a `String` instead of a `Provider`.
- Default storage filename is now `storage.json` (or `storage.toml`) instead of `persist.json`.
- Updated `directories` from v5 to v6; updated `toml` from v0.8 to v1.1.
- Dropped `chrono` and `either` dependencies.
- Edition bumped to Rust 2024.

### New features

- `Error::NotFound` variant for missing persisted state.
- `Location` type with a public `path()` method; `Provider::location()` returns `&Location`.
- `with_filename()` builder method to customize the storage filename.
- `with_path()` builder method to use an explicit directory, bypassing platform resolution.
- `use_config_dir()` builder method to store in the config directory instead of the data directory.
- Atomic writes via `tempfile` to prevent corruption on crash.
- `load()` falls back to legacy `persist.json` for backward compatibility with older versions.
- Opt-in `locking` feature (0.5.1): advisory cross-process file locking with `lock()`, `try_lock()`, `update()`, and a `ProviderGuard` (see [Concurrent Access](#concurrent-access)).

## License

MIT/Apache-2.0
