//! Configuration loading.
//!
//! Defaults work on a stock X/Arch system. Every path can be overridden by the
//! TOML file or by a command-line flag; the CLI layer resolves precedence.

use std::path::PathBuf;

use serde::Deserialize;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct FileConfig {
    pub aur: AurConfig,
    pub build: BuildSettings,
    pub commands: CommandSettings,
    pub database: DatabaseSettings,
    pub paths: PathSettings,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct DatabaseSettings {
    /// Also read pacman's local/sync DBs (default: xpm only).
    pub compat_pacman: bool,
    /// Host root used for xpm's database and policy files.
    pub root: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct AurConfig {
    pub rpc_url: Option<String>,
    pub git_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct BuildSettings {
    pub run_checks: bool,
    pub chroot: bool,
    /// Force refreshing the shared chroot template before building.
    pub chroot_refresh: bool,
    /// Maximum age of the shared template in days (`0` refreshes every build).
    pub chroot_ttl: u64,
    /// Pass `--nodeps` to makepkg; xpm installs the declared dependencies.
    pub chroot_nodeps: bool,
    pub extra_args: Vec<String>,
    /// Maximum number of AUR package bases built concurrently. `0` or `None`
    /// selects the automatic default.
    pub jobs: Option<usize>,
}

impl Default for BuildSettings {
    fn default() -> Self {
        Self {
            run_checks: true,
            chroot: true,
            chroot_refresh: false,
            chroot_ttl: 7,
            chroot_nodeps: true,
            extra_args: Vec::new(),
            jobs: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct CommandSettings {
    pub xpm: String,
    pub sudo: String,
}

impl Default for CommandSettings {
    fn default() -> Self {
        Self {
            xpm: "xpm".into(),
            sudo: "sudo".into(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct PathSettings {
    pub build: Option<String>,
    pub packages: Option<String>,
    pub sources: Option<String>,
    pub cache: Option<String>,
    pub state: Option<String>,
    /// Base directory for the shared chroot template and disposable roots.
    pub chroot: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub rpc_url: Option<String>,
    pub git_url: String,
    pub xpm: String,
    pub sudo: Option<String>,
    pub run_checks: bool,
    pub chroot: bool,
    pub chroot_refresh: bool,
    pub chroot_ttl: u64,
    pub chroot_nodeps: bool,
    pub extra_args: Vec<String>,
    pub jobs: Option<usize>,
    pub compat_pacman_db: bool,
    pub root: Option<PathBuf>,
    pub paths: PathSettings,
    pub state: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            rpc_url: None,
            git_url: "https://aur.archlinux.org".into(),
            xpm: "xpm".into(),
            sudo: Some("sudo".into()),
            run_checks: true,
            chroot: true,
            chroot_refresh: false,
            chroot_ttl: 7,
            chroot_nodeps: true,
            extra_args: Vec::new(),
            jobs: None,
            compat_pacman_db: false,
            root: None,
            paths: PathSettings::default(),
            state: None,
        }
    }
}

impl Config {
    pub fn load(path: Option<&std::path::Path>) -> anyhow::Result<Self> {
        let path = match path {
            Some(path) => Some(path.to_path_buf()),
            None => default_config_path(),
        };
        let Some(path) = path else {
            return Ok(Self::default());
        };
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|err| anyhow::anyhow!("could not read {}: {err}", path.display()))?;
        let file: FileConfig = toml::from_str(&text)
            .map_err(|err| anyhow::anyhow!("could not parse {}: {err}", path.display()))?;

        Ok(Self {
            rpc_url: file.aur.rpc_url,
            git_url: file
                .aur
                .git_url
                .unwrap_or_else(|| "https://aur.archlinux.org".into()),
            xpm: file.commands.xpm,
            sudo: (!file.commands.sudo.is_empty()).then_some(file.commands.sudo),
            run_checks: file.build.run_checks,
            chroot: file.build.chroot,
            chroot_refresh: file.build.chroot_refresh,
            chroot_ttl: file.build.chroot_ttl,
            chroot_nodeps: file.build.chroot_nodeps,
            extra_args: file.build.extra_args,
            jobs: file.build.jobs,
            compat_pacman_db: file.database.compat_pacman,
            root: file.database.root.as_deref().map(expand_path),
            paths: file.paths.clone(),
            state: file.paths.state.as_deref().map(expand_path),
        })
    }
}

fn default_config_path() -> Option<PathBuf> {
    std::env::var("XPM_AUR_CONFIG")
        .ok()
        .map(PathBuf::from)
        .or_else(|| dirs::config_dir().map(|base| base.join("xpm-aur/config.toml")))
}

pub fn expand_path(input: &str) -> PathBuf {
    if let Some(rest) = input.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacman_compat_is_opt_in() {
        let empty: FileConfig = toml::from_str("").expect("empty config");
        assert!(!empty.database.compat_pacman);
        assert!(empty.build.chroot);
        assert!(empty.build.chroot_nodeps);
        assert_eq!(empty.build.chroot_ttl, 7);
        assert!(!empty.build.chroot_refresh);

        let compat: FileConfig = toml::from_str(
            "[database]\ncompat_pacman = true\nroot = \"/mnt/target\"\n\
             [build]\nchroot_refresh = true\nchroot_ttl = 0\nchroot_nodeps = false\n",
        )
        .expect("compat config");
        assert!(compat.database.compat_pacman);
        assert_eq!(compat.database.root.as_deref(), Some("/mnt/target"));
        assert!(compat.build.chroot_refresh);
        assert_eq!(compat.build.chroot_ttl, 0);
        assert!(!compat.build.chroot_nodeps);
    }
}
