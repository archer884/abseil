use core::fmt;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;

/// The resolved storage directory for an application.
///
/// Comes from platform-specific directory resolution (see the README's
/// "Platform Directories" table), or from an explicit path set via
/// [`ProviderBuilder::with_path`](crate::ProviderBuilder::with_path).
#[derive(Debug, Clone)]
pub struct Location {
    path: PathBuf,
}

impl Location {
    /// Returns the path to the resolved storage directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.path.display())
    }
}

/// The builder's choice of storage directory, resolved by [`RootLazy::resolve`].
#[derive(Debug, Default, Clone)]
pub(crate) enum RootLazy {
    #[default]
    PlatformData,
    PlatformConfig,
    Path(PathBuf),
}

/// The outcome of [`RootLazy::resolve`].
pub(crate) struct Resolved {
    pub location: Location,
    /// Where an older version of abseil kept this provider's files, if that
    /// differs from `location`. Only set for the macOS config directory, which
    /// moved from `~/Library/Application Support/<id>` to `~/.config/<app>` in 0.6.
    pub legacy_dir: Option<PathBuf>,
}

impl RootLazy {
    /// Resolves to a concrete directory. Returns `None` if the platform
    /// directories (or the home directory) cannot be determined.
    pub fn resolve(
        self,
        qualifier: Option<&str>,
        organization: Option<&str>,
        application: &str,
    ) -> Option<Resolved> {
        let project_dirs = || {
            ProjectDirs::from(
                qualifier.unwrap_or(""),
                organization.unwrap_or(""),
                application,
            )
        };

        let (path, legacy_dir) = match self {
            RootLazy::Path(path) => (path, None),
            RootLazy::PlatformData => (project_dirs()?.data_dir().to_path_buf(), None),
            #[cfg(target_os = "macos")]
            RootLazy::PlatformConfig => {
                let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
                let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
                let path = unix_config_dir(xdg.as_deref(), &home, application)?;
                let legacy = project_dirs().map(|dirs| dirs.config_dir().to_path_buf());
                (path, legacy)
            }
            #[cfg(not(target_os = "macos"))]
            RootLazy::PlatformConfig => (project_dirs()?.config_dir().to_path_buf(), None),
        };

        Some(Resolved {
            location: Location { path },
            legacy_dir,
        })
    }
}

/// The Linux-style config directory for `application`:
/// `$XDG_CONFIG_HOME/<app>` (when set to an absolute path) or `~/.config/<app>`,
/// where `<app>` is the application name lowercased with whitespace removed,
/// exactly as the `directories` crate names it on Linux. Returns `None` if
/// that name would be empty.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn unix_config_dir(
    xdg_config_home: Option<&Path>,
    home: &Path,
    application: &str,
) -> Option<PathBuf> {
    let name: String = application
        .split_whitespace()
        .map(str::to_lowercase)
        .collect();
    if name.is_empty() {
        return None;
    }

    let base = match xdg_config_home {
        Some(xdg) if xdg.is_absolute() => xdg.to_path_buf(),
        _ => home.join(".config"),
    };
    Some(base.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_config_dir_uses_home_dot_config() {
        let dir = unix_config_dir(None, Path::new("/Users/me"), "My App");
        assert_eq!(dir.unwrap(), Path::new("/Users/me/.config/myapp"));
    }

    #[test]
    fn unix_config_dir_honors_absolute_xdg_only() {
        let home = Path::new("/Users/me");

        let dir = unix_config_dir(Some(Path::new("/xdg")), home, "tool");
        assert_eq!(dir.unwrap(), Path::new("/xdg/tool"));

        let dir = unix_config_dir(Some(Path::new("relative")), home, "tool");
        assert_eq!(dir.unwrap(), Path::new("/Users/me/.config/tool"));
    }

    #[test]
    fn unix_config_dir_rejects_empty_name() {
        assert!(unix_config_dir(None, Path::new("/Users/me"), "  ").is_none());
    }
}
