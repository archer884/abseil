#![doc = include_str!("../README.md")]

#[cfg(not(any(feature = "json", feature = "toml")))]
compile_error!("abseil: enable at least one of the `json` or `toml` features");

mod location;

pub use crate::location::Location;

use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
};

use serde::{Serialize, de::DeserializeOwned};
use tempfile::NamedTempFile;

use crate::location::{Resolved, RootLazy};

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// The serialization format used for the storage file, selected on the builder
/// with [`ProviderBuilder::json`] or [`ProviderBuilder::toml`]. Each variant
/// exists only when its Cargo feature is enabled. The default is JSON when the
/// `json` feature is enabled, otherwise TOML.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    #[cfg(feature = "json")]
    #[default]
    Json,
    #[cfg(feature = "toml")]
    #[cfg_attr(not(feature = "json"), default)]
    Toml,
}

impl Format {
    /// The filename used when none is set via [`ProviderBuilder::with_filename`].
    pub(crate) fn default_filename(self) -> &'static str {
        match self {
            #[cfg(feature = "json")]
            Format::Json => "storage.json",
            #[cfg(feature = "toml")]
            Format::Toml => "storage.toml",
        }
    }
}

/// Errors that can occur when loading or storing application state.
#[derive(Debug)]
pub enum Error {
    /// The platform-specific application data directory could not be determined.
    AppData(String),
    /// An I/O error occurred while accessing `path`: the storage file, its
    /// directory, or (with the `locking` feature) its lock file.
    IO { path: PathBuf, source: io::Error },
    /// No persisted state was found for the application.
    NotFound,
    /// The state could not be serialized, or the storage file at `path` could
    /// not be deserialized (it is malformed, or no longer matches the state type).
    ///
    /// `source` is the format's own error type (`serde_json::Error`,
    /// `toml::de::Error` or `toml::ser::Error`); use
    /// [`downcast_ref`](std::error::Error#method.downcast_ref) to reach it.
    Serialization {
        path: PathBuf,
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

impl Error {
    /// Returns a closure that attaches `path` to an [`io::Error`], for `map_err`.
    fn io(path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Error {
        let path = path.into();
        move |source| Error::IO { path, source }
    }

    /// Returns a closure that attaches `path` to a format error, for `map_err`.
    fn serialization(path: PathBuf) -> impl FnOnce(stringify::Error) -> Error {
        move |source| Error::Serialization { path, source }
    }
}

impl From<Error> for io::Error {
    fn from(value: Error) -> Self {
        // Wrap the whole error (not just the source) so the message keeps the path.
        let kind = match &value {
            Error::IO { source, .. } => source.kind(),
            Error::NotFound => io::ErrorKind::NotFound,
            Error::Serialization { .. } => io::ErrorKind::InvalidData,
            Error::AppData(_) => io::ErrorKind::Other,
        };
        io::Error::new(kind, value)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::AppData(name) => write!(f, "unable to open storage for {name}"),
            Error::IO { path, source } => write!(f, "{}: {source}", path.display()),
            Error::NotFound => write!(f, "no persisted state found"),
            Error::Serialization { path, source } => write!(f, "{}: {source}", path.display()),
        }
    }
}

// `IO` and `Serialization` already include the inner error's message in their
// own (`<path>: <message>`), so `source()` continues from the inner error's own
// source; returning the inner error itself would print its message twice.
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::IO { source, .. } => source.source(),
            Error::Serialization { source, .. } => source.source(),
            Error::AppData(_) | Error::NotFound => None,
        }
    }
}

/// Persists application state to a platform-specific data directory.
///
/// Create a `Provider` via [`Provider::builder`]. Use [`store`](Provider::store) to write
/// state and [`load`](Provider::load) to read it back.
#[derive(Debug, Clone)]
pub struct Provider {
    location: Location,
    filename: Option<String>,
    format: Format,
    pretty: bool,
    /// Where abseil 0.5 and earlier kept this provider's file, if that differs
    /// from `location` (only the macOS config directory). See
    /// [`retire_legacy_config`](Provider::retire_legacy_config).
    // TODO(0.7 or 0.8): remove, along with `retire_legacy_config`.
    legacy_dir: Option<PathBuf>,
}

impl Provider {
    /// Returns a [`ProviderBuilder`] for the given application name.
    pub fn builder(application: impl Into<String>) -> ProviderBuilder {
        ProviderBuilder {
            application: application.into(),
            ..Default::default()
        }
    }

    /// Loads persisted state from storage.
    ///
    /// Returns [`Error::NotFound`] if the storage file does not exist, and
    /// [`Error::Serialization`] if it exists but cannot be deserialized as `T`
    /// (for instance, after a field was added to `T` without a default).
    pub fn load<T: DeserializeOwned>(&self) -> Result<T> {
        self.retire_legacy_config();
        let path = self.readable_path();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Error::NotFound),
            Err(e) => return Err(Error::io(path)(e)),
        };
        stringify::from_str(self.format, &text).map_err(Error::serialization(path))
    }

    /// Loads persisted state from storage, returning `T::default()` if none exists.
    ///
    /// Behaves like [`load`](Provider::load) but returns a default value instead
    /// of [`Error::NotFound`]. A storage file that exists but cannot be parsed is
    /// still an error ([`Error::Serialization`]); it is never silently replaced.
    pub fn load_or_default<T: Default + DeserializeOwned>(&self) -> Result<T> {
        match self.load() {
            Ok(state) => Ok(state),
            Err(Error::NotFound) => Ok(Default::default()),
            Err(e) => Err(e),
        }
    }

    /// Serializes and writes the given state to the storage file.
    ///
    /// Creates the storage directory if it does not exist. Writes are atomic:
    /// a temporary file is written and renamed to prevent corruption on crash.
    pub fn store(&self, state: impl Serialize) -> Result<()> {
        self.retire_legacy_config();
        let dir = self.location.path();
        let path = self.file_path();
        fs::create_dir_all(dir).map_err(Error::io(dir))?;

        let text = stringify::to_string(self.format, &state, self.pretty)
            .map_err(Error::serialization(path.clone()))?;

        let mut tmp = NamedTempFile::new_in(dir).map_err(Error::io(dir))?;
        io::Write::write_all(&mut tmp, text.as_bytes()).map_err(Error::io(tmp.path()))?;
        tmp.persist(&path).map_err(|e| Error::io(path)(e.error))?;

        Ok(())
    }

    /// Returns a reference to the resolved storage [`Location`].
    pub fn location(&self) -> &Location {
        &self.location
    }

    fn filename(&self) -> &str {
        self.filename
            .as_deref()
            .unwrap_or(self.format.default_filename())
    }

    /// Returns the full path of the storage file: the [`location`](Provider::location)
    /// joined with the configured filename.
    pub fn file_path(&self) -> PathBuf {
        self.location.path().join(self.filename())
    }

    /// Moves a config file left in the old macOS location by abseil 0.5 or
    /// earlier (`~/Library/Application Support/<id>/`) into the current one.
    ///
    /// If the current file already exists, the old one is stale and is
    /// deleted instead. Afterwards the old lock sidecar is deleted and the old
    /// directory is removed if (and only if) it is now empty.
    ///
    /// Best effort: every failure is ignored. If the move fails, the old file
    /// stays put and [`load`](Provider::load) reads it from there.
    fn retire_legacy_config(&self) {
        let Some(legacy_dir) = &self.legacy_dir else {
            return;
        };

        let legacy = legacy_dir.join(self.filename());
        if legacy.is_file() {
            let current = self.file_path();
            let retired = if current.exists() {
                fs::remove_file(&legacy).is_ok()
            } else {
                move_file(&legacy, &current, self.location.path()).is_ok()
            };
            if !retired {
                return;
            }
        }

        let _ = fs::remove_file(legacy_dir.join(format!("{}.lock", self.filename())));
        let _ = fs::remove_dir(legacy_dir); // fails, harmlessly, unless empty
    }

    /// The file `load` should read: the storage file, or the legacy file if
    /// only that one exists (because [`retire_legacy_config`] couldn't move it).
    fn readable_path(&self) -> PathBuf {
        let path = self.file_path();
        if let Some(legacy_dir) = &self.legacy_dir {
            let legacy = legacy_dir.join(self.filename());
            if !path.exists() && legacy.is_file() {
                return legacy;
            }
        }
        path
    }
}

/// Moves `from` to `to` (in directory `dir`), copying if a rename isn't
/// possible, e.g. across volumes. The copy is written to a temporary file and
/// renamed into place, so `to` is never left half-written.
fn move_file(from: &Path, to: &Path, dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    let tmp = NamedTempFile::new_in(dir)?;
    fs::copy(from, tmp.path())?;
    tmp.persist_noclobber(to).map_err(|e| e.error)?;
    fs::remove_file(from)
}

/// An RAII guard holding an exclusive advisory lock over a [`Provider`]'s storage.
///
/// Requires the `locking` feature. Acquire via [`Provider::lock`] or
/// [`Provider::try_lock`]. The lock is taken on a sidecar lock file (the
/// storage filename plus a `.lock` suffix), whose inode is never replaced by
/// the atomic renames [`store`](Provider::store) performs, so it stays
/// meaningful across writes. The lock is released when the guard is dropped,
/// and the kernel releases it automatically if the process dies, so stale
/// locks cannot accumulate.
///
/// The guard dereferences to the [`Provider`], so a load-modify-store cycle
/// can be performed through it without interleaving with other lock holders:
///
/// ```no_run
/// use abseil::Provider;
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Default, Serialize, Deserialize)]
/// struct Count { total: u32 }
///
/// # fn main() -> abseil::Result<()> {
/// let provider = Provider::builder("my-app").build()?;
/// let guard = provider.lock()?;
/// let mut count: Count = guard.load_or_default()?;
/// count.total += 1;
/// guard.store(&count)?;
/// # Ok(())
/// # }
/// ```
///
/// Locks are advisory: writers that bypass [`Provider::lock`] are unaffected.
/// Acquiring the lock reentrantly on the same thread (e.g. calling
/// [`update`](Provider::update) or [`lock`](Provider::lock) while a guard is
/// held) blocks indefinitely.
#[cfg(feature = "locking")]
#[derive(Debug)]
pub struct ProviderGuard<'a> {
    provider: &'a Provider,
    file: fs::File,
}

#[cfg(feature = "locking")]
impl std::ops::Deref for ProviderGuard<'_> {
    type Target = Provider;

    fn deref(&self) -> &Provider {
        self.provider
    }
}

#[cfg(feature = "locking")]
// `File::lock` and friends are stable since 1.89; the `locking` feature documents that requirement.
#[allow(clippy::incompatible_msrv)]
impl Drop for ProviderGuard<'_> {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(feature = "locking")]
// `File::lock` and friends are stable since 1.89; the `locking` feature documents that requirement.
#[allow(clippy::incompatible_msrv)]
impl Provider {
    /// Acquires an exclusive advisory lock on this provider's storage,
    /// blocking until any concurrent holder releases it.
    ///
    /// Requires the `locking` feature. Hold the returned
    /// [`ProviderGuard`] across a load-modify-store cycle to prevent
    /// concurrent writers from silently discarding each other's updates. The
    /// lock is cross-process and released on drop or process death.
    ///
    /// Returns [`Error::IO`] if the lock file cannot be created or opened.
    pub fn lock(&self) -> Result<ProviderGuard<'_>> {
        let (file, path) = self.open_lock_file()?;
        file.lock().map_err(Error::io(path))?;
        Ok(ProviderGuard {
            provider: self,
            file,
        })
    }

    /// Attempts to acquire an exclusive advisory lock without blocking.
    ///
    /// Requires the `locking` feature. Behaves like [`lock`](Provider::lock)
    /// except that it fails immediately with an [`Error::IO`] whose `source`
    /// has kind [`io::ErrorKind::WouldBlock`] when the lock is already held.
    pub fn try_lock(&self) -> Result<ProviderGuard<'_>> {
        let (file, path) = self.open_lock_file()?;
        file.try_lock().map_err(|e| {
            Error::io(path)(match e {
                std::fs::TryLockError::WouldBlock => io::Error::from(io::ErrorKind::WouldBlock),
                std::fs::TryLockError::Error(e) => e,
            })
        })?;
        Ok(ProviderGuard {
            provider: self,
            file,
        })
    }

    /// Runs an atomic read-modify-write cycle under this provider's lock.
    ///
    /// Requires the `locking` feature. Acquires the lock, loads persisted
    /// state (or `T::default()` if none exists), applies `f`, stores the
    /// result, releases the lock, and returns the final state. If `f` returns
    /// an error, nothing is written and the error is propagated.
    pub fn update<T, F>(&self, f: F) -> Result<T>
    where
        T: Default + Serialize + DeserializeOwned,
        F: FnOnce(&mut T) -> Result<()>,
    {
        let guard = self.lock()?;
        let mut state: T = guard.load_or_default()?;
        f(&mut state)?;
        guard.store(&state)?;
        Ok(state)
    }

    fn open_lock_file(&self) -> Result<(fs::File, PathBuf)> {
        let dir = self.location.path();
        fs::create_dir_all(dir).map_err(Error::io(dir))?;

        let path = dir.join(format!("{}.lock", self.filename()));
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(Error::io(&path))?;

        Ok((file, path))
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.location)
    }
}

/// Builds a [`Provider`] with custom configuration.
///
/// Obtain a builder via [`Provider::builder`]. Chain configuration methods,
/// then call [`build`](ProviderBuilder::build) to produce a `Provider`.
#[derive(Debug, Default)]
pub struct ProviderBuilder {
    qualifier: Option<String>,
    organization: Option<String>,
    application: String,
    pretty: Option<bool>,
    filename: Option<String>,
    format: Format,
    root: RootLazy,
}

impl ProviderBuilder {
    /// Resolves the storage location and returns a configured [`Provider`].
    ///
    /// Returns [`Error::AppData`] if the platform directory cannot be determined
    /// and no explicit path was set via [`with_path`](ProviderBuilder::with_path).
    pub fn build(self) -> Result<Provider> {
        let pretty = self
            .pretty
            .unwrap_or(matches!(self.root, RootLazy::PlatformConfig));

        let Resolved {
            location,
            legacy_dir,
        } = self
            .root
            .resolve(
                self.qualifier.as_deref(),
                self.organization.as_deref(),
                &self.application,
            )
            .ok_or(Error::AppData(self.application))?;

        Ok(Provider {
            location,
            filename: self.filename,
            format: self.format,
            pretty,
            legacy_dir,
        })
    }

    /// Sets the qualifier component of the reverse-domain application identifier.
    pub fn with_qualifier(self, qualifier: impl Into<String>) -> Self {
        Self {
            qualifier: Some(qualifier.into()),
            ..self
        }
    }

    /// Sets the organization component of the reverse-domain application identifier.
    pub fn with_organization(self, organization: impl Into<String>) -> Self {
        Self {
            organization: Some(organization.into()),
            ..self
        }
    }

    /// Write human-readable, indented output.
    ///
    /// This is the default for [`use_config_dir`](ProviderBuilder::use_config_dir);
    /// everywhere else the default is [`compact`](ProviderBuilder::compact).
    pub fn pretty(self) -> Self {
        Self {
            pretty: Some(true),
            ..self
        }
    }

    /// Write compact output with no extra whitespace.
    ///
    /// This is the default unless [`use_config_dir`](ProviderBuilder::use_config_dir)
    /// is set, where output is [`pretty`](ProviderBuilder::pretty) unless this is called.
    pub fn compact(self) -> Self {
        Self {
            pretty: Some(false),
            ..self
        }
    }

    /// Store state as JSON. Requires the `json` feature (on by default).
    ///
    /// JSON is already the default when the `json` feature is enabled; this is
    /// needed only to override a TOML choice. Unless a filename is set via
    /// [`with_filename`](ProviderBuilder::with_filename), the file is `storage.json`.
    #[cfg(feature = "json")]
    pub fn json(self) -> Self {
        Self {
            format: Format::Json,
            ..self
        }
    }

    /// Store state as TOML. Requires the `toml` feature.
    ///
    /// TOML is the default only when the `json` feature is disabled. Unless a
    /// filename is set via [`with_filename`](ProviderBuilder::with_filename),
    /// the file is `storage.toml`.
    #[cfg(feature = "toml")]
    pub fn toml(self) -> Self {
        Self {
            format: Format::Toml,
            ..self
        }
    }

    /// Set a custom filename for the storage file.
    pub fn with_filename(self, filename: impl Into<String>) -> Self {
        Self {
            filename: Some(filename.into()),
            ..self
        }
    }

    /// Store configuration in the config directory instead of the data directory.
    ///
    /// On Linux and macOS this is `$XDG_CONFIG_HOME/<app>` or `~/.config/<app>`,
    /// where `<app>` is the application name lowercased with whitespace removed.
    /// On Windows it is `AppData\Roaming\<organization>\<application>\config`.
    /// Output defaults to [`pretty`](ProviderBuilder::pretty), since config
    /// files are meant to be read and edited by people.
    ///
    /// On macOS, abseil 0.5 and earlier used `~/Library/Application Support/<id>/`.
    /// A file found there is moved to the new location on the next
    /// [`load`](Provider::load) or [`store`](Provider::store), and the old
    /// directory is removed if that leaves it empty.
    pub fn use_config_dir(self) -> Self {
        Self {
            root: RootLazy::PlatformConfig,
            ..self
        }
    }

    /// Use an explicit storage path instead of the platform-specific data directory.
    ///
    /// When set, this overrides the platform directory resolution entirely,
    /// regardless of any qualifier, organization, or [`use_config_dir`](ProviderBuilder::use_config_dir) setting.
    pub fn with_path(self, path: impl Into<PathBuf>) -> Self {
        Self {
            root: RootLazy::Path(path.into()),
            ..self
        }
    }
}

mod stringify {
    use serde::{Serialize, de::DeserializeOwned};

    use crate::Format;

    pub type Error = Box<dyn std::error::Error + Send + Sync>;

    pub fn to_string(
        format: Format,
        value: &impl Serialize,
        pretty: bool,
    ) -> Result<String, Error> {
        match format {
            #[cfg(feature = "json")]
            Format::Json if pretty => Ok(serde_json::to_string_pretty(value)?),
            #[cfg(feature = "json")]
            Format::Json => Ok(serde_json::to_string(value)?),
            #[cfg(feature = "toml")]
            Format::Toml if pretty => Ok(toml::to_string_pretty(value)?),
            #[cfg(feature = "toml")]
            Format::Toml => Ok(toml::to_string(value)?),
        }
    }

    pub fn from_str<T: DeserializeOwned>(format: Format, s: &str) -> Result<T, Error> {
        match format {
            #[cfg(feature = "json")]
            Format::Json => Ok(serde_json::from_str(s)?),
            #[cfg(feature = "toml")]
            Format::Toml => Ok(toml::from_str(s)?),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
    struct AppState {
        name: String,
        count: u32,
    }

    fn test_provider(dir: &std::path::Path) -> Provider {
        Provider::builder("test-app")
            .with_path(dir)
            .build()
            .unwrap()
    }

    fn default_file(dir: &std::path::Path) -> PathBuf {
        dir.join(Format::default().default_filename())
    }

    fn write_fixture(path: &std::path::Path, payload: &impl Serialize) {
        let text = stringify::to_string(Format::default(), payload, false).unwrap();
        fs::write(path, text).unwrap();
    }

    fn parse_error() -> Error {
        Error::Serialization {
            path: PathBuf::from("/data/storage.json"),
            source: stringify::from_str::<AppState>(Format::default(), "not valid {").unwrap_err(),
        }
    }

    #[test]
    fn store_and_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let provider = test_provider(dir.path());

        let state = AppState {
            name: "hello".into(),
            count: 42,
        };
        provider.store(&state).unwrap();

        let loaded: AppState = provider.load().unwrap();
        assert_eq!(state, loaded);
    }

    #[test]
    fn load_errors_when_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let provider = test_provider(dir.path());

        let err = provider.load::<AppState>().unwrap_err();
        assert!(matches!(err, Error::NotFound));
    }

    #[test]
    fn load_or_default_returns_default_when_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let provider = test_provider(dir.path());

        let loaded: AppState = provider.load_or_default().unwrap();
        assert_eq!(loaded, AppState::default());
    }

    #[test]
    fn load_malformed_file_is_serialization_error() {
        let dir = tempfile::tempdir().unwrap();
        let provider = test_provider(dir.path());
        fs::write(default_file(dir.path()), "not valid {").unwrap();

        let err = provider.load::<AppState>().unwrap_err();
        assert!(matches!(err, Error::Serialization { .. }), "{err:?}");
    }

    #[test]
    fn load_or_default_does_not_hide_parse_errors() {
        let dir = tempfile::tempdir().unwrap();
        let provider = test_provider(dir.path());
        fs::write(default_file(dir.path()), "not valid {").unwrap();

        let err = provider.load_or_default::<AppState>().unwrap_err();
        assert!(matches!(err, Error::Serialization { .. }), "{err:?}");
    }

    #[test]
    fn load_type_mismatch_reports_real_error() {
        #[derive(Serialize)]
        struct Mismatched {
            name: String,
            count: String,
        }

        let dir = tempfile::tempdir().unwrap();
        let provider = test_provider(dir.path());
        write_fixture(
            &default_file(dir.path()),
            &Mismatched {
                name: "x".into(),
                count: "oops".into(),
            },
        );

        let err = provider.load::<AppState>().unwrap_err();
        assert!(
            matches!(&err, Error::Serialization { path, .. } if *path == provider.file_path()),
            "{err:?}"
        );
        let message = err.to_string();
        assert!(
            message.starts_with(&provider.file_path().display().to_string()),
            "{message}"
        );
        assert!(message.contains("oops"), "{message}");
        assert!(!message.contains("state"), "{message}");
    }

    #[test]
    fn load_missing_field_names_that_field() {
        #[derive(Serialize)]
        struct Older {
            name: String,
        }

        let dir = tempfile::tempdir().unwrap();
        let provider = test_provider(dir.path());
        write_fixture(&default_file(dir.path()), &Older { name: "x".into() });

        let err = provider.load::<AppState>().unwrap_err();
        assert!(matches!(err, Error::Serialization { .. }), "{err:?}");
        let message = err.to_string();
        assert!(message.contains("count"), "{message}");
        assert!(!message.contains("state"), "{message}");
    }

    #[test]
    fn load_ignores_legacy_persist_json() {
        let dir = tempfile::tempdir().unwrap();
        let provider = test_provider(dir.path());
        write_fixture(&dir.path().join("persist.json"), &AppState::default());

        let err = provider.load::<AppState>().unwrap_err();
        assert!(matches!(err, Error::NotFound), "{err:?}");
    }

    #[test]
    fn custom_filename() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Provider::builder("test-app")
            .with_path(dir.path())
            .with_filename("custom.json")
            .build()
            .unwrap();

        let state = AppState {
            name: "custom".into(),
            count: 99,
        };
        provider.store(&state).unwrap();

        assert!(dir.path().join("custom.json").exists());

        let loaded: AppState = provider.load().unwrap();
        assert_eq!(state, loaded);
    }

    #[test]
    fn store_creates_directory() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a").join("b").join("c");
        let provider = test_provider(&nested);

        provider.store(AppState::default()).unwrap();
        assert!(nested.exists());
    }

    #[test]
    fn store_error_names_the_path() {
        let dir = tempfile::tempdir().unwrap();
        // A regular file where the storage directory should be.
        let blocker = dir.path().join("not-a-dir");
        fs::write(&blocker, "").unwrap();
        let provider = test_provider(&blocker.join("nested"));

        let err = provider.store(AppState::default()).unwrap_err();
        assert!(matches!(err, Error::IO { .. }), "{err:?}");
        assert!(
            err.to_string().contains(&blocker.display().to_string()),
            "{err}"
        );
    }

    #[test]
    fn pretty_defaults_follow_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let build = |builder: ProviderBuilder| builder.build().unwrap().pretty;

        assert!(!build(Provider::builder("test-app").with_path(dir.path())));
        assert!(build(
            Provider::builder("test-app").with_path(dir.path()).pretty()
        ));
        assert!(build(Provider::builder("test-app").use_config_dir()));
        assert!(!build(
            Provider::builder("test-app").use_config_dir().compact()
        ));
        assert!(!build(Provider::builder("test-app").pretty().compact()));
    }

    /// A provider whose current location is `<dir>/new`, with a legacy
    /// (pre-0.6 macOS) config directory at `<dir>/old`.
    fn legacy_provider(dir: &std::path::Path) -> (Provider, PathBuf) {
        legacy_provider_at(dir.join("new"), dir.join("old"))
    }

    fn legacy_provider_at(current: PathBuf, legacy: PathBuf) -> (Provider, PathBuf) {
        let mut provider = test_provider(&current);
        fs::create_dir_all(&legacy).unwrap();
        provider.legacy_dir = Some(legacy.clone());
        (provider, legacy)
    }

    fn sample() -> AppState {
        AppState {
            name: "saved".into(),
            count: 3,
        }
    }

    #[test]
    fn load_migrates_legacy_config() {
        let dir = tempfile::tempdir().unwrap();
        let (provider, legacy) = legacy_provider(dir.path());
        let filename = Format::default().default_filename();
        write_fixture(&legacy.join(filename), &sample());
        fs::write(legacy.join(format!("{filename}.lock")), "").unwrap();

        assert_eq!(provider.load::<AppState>().unwrap(), sample());
        assert!(provider.file_path().is_file());
        assert!(!legacy.exists(), "empty legacy dir should be removed");
    }

    #[test]
    fn migration_keeps_legacy_dir_with_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let (provider, legacy) = legacy_provider(dir.path());
        let filename = Format::default().default_filename();
        write_fixture(&legacy.join(filename), &sample());
        fs::write(legacy.join("other.txt"), "keep me").unwrap();

        assert_eq!(provider.load::<AppState>().unwrap(), sample());
        assert!(!legacy.join(filename).exists());
        assert_eq!(
            fs::read_to_string(legacy.join("other.txt")).unwrap(),
            "keep me"
        );
    }

    #[test]
    fn current_file_wins_and_stale_legacy_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let (provider, legacy) = legacy_provider(dir.path());
        let filename = Format::default().default_filename();
        write_fixture(&legacy.join(filename), &AppState::default());
        provider.store(sample()).unwrap();

        assert_eq!(provider.load::<AppState>().unwrap(), sample());
        assert!(!legacy.exists());
    }

    #[test]
    fn store_retires_legacy_config() {
        let dir = tempfile::tempdir().unwrap();
        let (provider, legacy) = legacy_provider(dir.path());
        write_fixture(
            &legacy.join(Format::default().default_filename()),
            &AppState::default(),
        );

        provider.store(sample()).unwrap();
        assert_eq!(provider.load::<AppState>().unwrap(), sample());
        assert!(!legacy.exists());
    }

    #[test]
    fn failed_migration_still_loads_legacy() {
        let dir = tempfile::tempdir().unwrap();
        // A regular file where the new config directory's parent should be,
        // so the new directory can't be created.
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, "").unwrap();
        let (provider, legacy) = legacy_provider_at(blocker.join("new"), dir.path().join("old"));
        let legacy_file = legacy.join(Format::default().default_filename());
        write_fixture(&legacy_file, &sample());

        assert_eq!(provider.load::<AppState>().unwrap(), sample());
        assert!(
            legacy_file.is_file(),
            "legacy file must survive a failed move"
        );
    }

    #[test]
    fn missing_legacy_dir_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (provider, legacy) = legacy_provider(dir.path());
        fs::remove_dir(&legacy).unwrap();

        assert!(matches!(provider.load::<AppState>(), Err(Error::NotFound)));
        provider.store(sample()).unwrap();
        assert_eq!(provider.load::<AppState>().unwrap(), sample());
    }

    #[test]
    fn location_returns_path() {
        let dir = tempfile::tempdir().unwrap();
        let provider = test_provider(dir.path());

        assert_eq!(provider.location().path(), dir.path());
    }

    #[test]
    fn error_display() {
        let err = Error::AppData("my-app".into());
        assert_eq!(err.to_string(), "unable to open storage for my-app");

        let err = Error::NotFound;
        assert_eq!(err.to_string(), "no persisted state found");

        let err = Error::IO {
            path: PathBuf::from("/data/storage.json"),
            source: io::Error::new(io::ErrorKind::BrokenPipe, "pipe"),
        };
        assert_eq!(err.to_string(), "/data/storage.json: pipe");

        assert!(
            parse_error()
                .to_string()
                .starts_with("/data/storage.json: ")
        );
    }

    #[test]
    fn error_source_is_transparent() {
        use std::error::Error as _;

        #[derive(Debug)]
        struct Root;
        impl fmt::Display for Root {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("root cause")
            }
        }
        impl std::error::Error for Root {}

        #[derive(Debug)]
        struct Wrapper(Root);
        impl fmt::Display for Wrapper {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("wrapper")
            }
        }
        impl std::error::Error for Wrapper {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        let path = PathBuf::from("/data/storage.json");

        let err = Error::IO {
            path: path.clone(),
            source: io::Error::other(Wrapper(Root)),
        };
        assert_eq!(err.to_string(), "/data/storage.json: wrapper");
        assert_eq!(err.source().unwrap().to_string(), "root cause");

        let err = Error::Serialization {
            path,
            source: Box::new(Wrapper(Root)),
        };
        assert_eq!(err.to_string(), "/data/storage.json: wrapper");
        assert_eq!(err.source().unwrap().to_string(), "root cause");

        assert!(Error::NotFound.source().is_none());
    }

    #[test]
    fn error_into_io_error() {
        let err = Error::IO {
            path: PathBuf::from("/data/storage.json"),
            source: io::Error::new(io::ErrorKind::PermissionDenied, "denied"),
        };
        let converted: io::Error = err.into();
        assert_eq!(converted.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(converted.to_string(), "/data/storage.json: denied");

        let err = Error::NotFound;
        let io_err: io::Error = err.into();
        assert_eq!(io_err.kind(), io::ErrorKind::NotFound);

        let io_err: io::Error = parse_error().into();
        assert_eq!(io_err.kind(), io::ErrorKind::InvalidData);
        assert!(io_err.to_string().starts_with("/data/storage.json: "));

        let err = Error::AppData("test".into());
        let io_err: io::Error = err.into();
        assert_eq!(io_err.kind(), io::ErrorKind::Other);
    }

    #[test]
    fn provider_display_shows_location() {
        let dir = tempfile::tempdir().unwrap();
        let provider = test_provider(dir.path());

        assert_eq!(provider.to_string(), dir.path().display().to_string());
    }

    #[cfg(feature = "json")]
    #[test]
    fn json_is_the_default_format() {
        let dir = tempfile::tempdir().unwrap();
        let provider = test_provider(dir.path());

        provider.store(AppState::default()).unwrap();
        assert!(dir.path().join("storage.json").exists());
    }

    #[cfg(feature = "toml")]
    #[test]
    fn toml_format_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Provider::builder("test-app")
            .with_path(dir.path())
            .toml()
            .build()
            .unwrap();

        let state = AppState {
            name: "toml".into(),
            count: 8,
        };
        provider.store(&state).unwrap();

        let text = fs::read_to_string(dir.path().join("storage.toml")).unwrap();
        assert_eq!(toml::from_str::<AppState>(&text).unwrap(), state);
        assert_eq!(provider.load::<AppState>().unwrap(), state);
    }

    #[cfg(feature = "locking")]
    mod locking {
        use super::*;

        #[test]
        fn try_lock_reports_would_block_while_held() {
            let dir = tempfile::tempdir().unwrap();
            let provider = test_provider(dir.path());

            let guard = provider.lock().unwrap();
            let err = provider.try_lock().unwrap_err();
            assert!(matches!(
                err,
                Error::IO { ref source, .. } if source.kind() == io::ErrorKind::WouldBlock
            ));

            drop(guard);
            assert!(provider.try_lock().is_ok());
        }

        #[test]
        fn lock_creates_sidecar_lock_file() {
            let dir = tempfile::tempdir().unwrap();
            let provider = test_provider(dir.path());

            let _guard = provider.lock().unwrap();
            let filename = Format::default().default_filename();
            assert!(dir.path().join(format!("{filename}.lock")).exists());
        }

        #[test]
        fn guard_derefs_to_provider() {
            let dir = tempfile::tempdir().unwrap();
            let provider = test_provider(dir.path());

            let guard = provider.lock().unwrap();
            assert_eq!(guard.location().path(), dir.path());
        }

        #[test]
        fn update_roundtrip() {
            let dir = tempfile::tempdir().unwrap();
            let provider = test_provider(dir.path());

            let state = provider
                .update(|s: &mut AppState| {
                    s.name = "updated".into();
                    s.count += 1;
                    Ok(())
                })
                .unwrap();

            assert_eq!(
                state,
                AppState {
                    name: "updated".into(),
                    count: 1,
                }
            );

            let loaded: AppState = provider.load().unwrap();
            assert_eq!(loaded, state);
        }

        #[test]
        fn update_error_skips_store() {
            let dir = tempfile::tempdir().unwrap();
            let provider = test_provider(dir.path());
            let original = AppState {
                name: "original".into(),
                count: 1,
            };
            provider.store(&original).unwrap();

            let err = provider
                .update(|_s: &mut AppState| Err(Error::NotFound))
                .unwrap_err();
            assert!(matches!(err, Error::NotFound));

            let loaded: AppState = provider.load().unwrap();
            assert_eq!(loaded, original);
        }

        #[test]
        fn concurrent_updates_lose_no_writes() {
            const THREADS: u32 = 4;
            const PER_THREAD: u32 = 250;

            let dir = tempfile::tempdir().unwrap();
            let provider = test_provider(dir.path());

            std::thread::scope(|scope| {
                for _ in 0..THREADS {
                    let provider = provider.clone();
                    scope.spawn(move || {
                        for _ in 0..PER_THREAD {
                            provider
                                .update(|s: &mut AppState| {
                                    s.count += 1;
                                    Ok(())
                                })
                                .unwrap();
                        }
                    });
                }
            });

            let loaded: AppState = provider.load().unwrap();
            assert_eq!(loaded.count, THREADS * PER_THREAD);
        }
    }
}
