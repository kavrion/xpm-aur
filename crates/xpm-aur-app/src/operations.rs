//! Search, info, remove, query, upgrade, adopt and clean use cases.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use xpm_aur_aur::{AurPackage, SearchBy};
use xpm_aur_core::catalog::{Candidate, InstallReason, PackageCatalog};
use xpm_aur_core::version::Evr;
use xpm_aur_system::AurRecord;

use crate::app::App;
use crate::error::{AppError, AppResult};
use crate::install::{InstallOptions, InstallOutcome};

#[derive(Clone, Debug, Default)]
pub struct RemoveOptions {
    pub recursive: bool,
    pub nosave: bool,
}

#[derive(Clone, Debug, Default)]
pub struct UpgradeOutcome {
    pub official_upgraded: bool,
    pub aur_updates: Vec<String>,
    pub install: Option<InstallOutcome>,
}

impl App {
    pub fn search_official(&self, query: &str) -> AppResult<Vec<Candidate>> {
        Ok(self.catalog.search_official(query)?)
    }

    pub fn info_official(&self, name: &str) -> AppResult<Option<Candidate>> {
        Ok(self.catalog.info_official(name)?)
    }

    /// Installed packages that are not present in any official sync database.
    /// This is the pacman `-Qm` view, including packages installed by yay.
    pub fn query_foreign(&self) -> AppResult<Vec<Candidate>> {
        self.ensure_sync_database()?;
        let official = self.catalog.official_names()?;
        let mut installed = self.catalog.installed()?;
        installed.retain(|candidate| is_foreign(candidate, &official));
        installed.sort_by(|a, b| a.meta.name.cmp(&b.meta.name));
        Ok(installed)
    }

    /// Clone/update AUR package bases for inspection (`yay -G`).
    pub fn getpkgbuild(&self, packages: &[String]) -> AppResult<Vec<PathBuf>> {
        if packages.is_empty() {
            return Err(AppError::Core(
                xpm_aur_core::error::CoreError::InvalidDependency(
                    "getpkgbuild needs at least one package".into(),
                ),
            ));
        }
        let infos = self.catalog.aur_info(packages)?;
        let by_name: BTreeMap<String, AurPackage> = infos
            .into_iter()
            .map(|info| (info.name.clone(), info))
            .collect();
        let cwd = std::env::current_dir().map_err(|source| AppError::Io {
            path: ".".into(),
            source,
        })?;
        let mut paths = Vec::new();
        for name in packages {
            let Some(info) = by_name.get(name) else {
                return Err(AppError::Core(
                    xpm_aur_core::error::CoreError::PackageNotFound(name.clone()),
                ));
            };
            let dir = cwd.join(&info.package_base);
            self.git.checkout(&info.package_base, &dir)?;
            paths.push(dir.join("PKGBUILD"));
        }
        Ok(paths)
    }

    pub fn sync(&self) -> AppResult<()> {
        self.xpm.sync()?;
        Ok(())
    }

    pub fn search(&self, query: &str, by: SearchBy) -> AppResult<Vec<AurPackage>> {
        Ok(self.catalog.aur_search(query, by)?)
    }

    pub fn info(&self, names: &[String]) -> AppResult<Vec<AurPackage>> {
        Ok(self.catalog.aur_info(names)?)
    }

    pub fn query(&self) -> AppResult<Vec<AurRecord>> {
        let state = self.state.load()?;
        Ok(state.packages.into_values().collect())
    }

    /// Remove packages through xpm and reconcile the AUR sidecar afterwards.
    pub fn remove(&self, names: &[String], options: &RemoveOptions) -> AppResult<()> {
        if names.is_empty() {
            return Ok(());
        }
        crate::app::confirm("Remove the selected packages?", self.no_confirm)?;
        self.xpm.remove(names, options.recursive, options.nosave)?;
        self.reconcile_state()?;
        Ok(())
    }

    /// Upgrade official packages with xpm, then rebuild AUR packages whose AUR
    /// version changed (and, with `--devel`, whose git HEAD changed).
    pub fn upgrade(
        &self,
        devel: bool,
        only_aur: bool,
        only_repo: bool,
        install: &InstallOptions,
    ) -> AppResult<UpgradeOutcome> {
        let mut outcome = UpgradeOutcome::default();

        if !only_aur {
            self.xpm.sync()?;
            self.xpm.upgrade()?;
            outcome.official_upgraded = true;
        }
        if only_repo {
            return Ok(outcome);
        }

        let state = self.state.load()?;
        if state.packages.is_empty() {
            return Ok(outcome);
        }

        let probe_names: Vec<String> = state
            .packages
            .values()
            .filter_map(|record| record.packages.first().cloned())
            .collect();
        let infos = self.catalog.aur_info(&probe_names)?;
        let by_name: BTreeMap<String, AurPackage> = infos
            .into_iter()
            .map(|info| (info.name.clone(), info))
            .collect();

        let mut targets = Vec::new();
        for (base, record) in &state.packages {
            let Some(probe) = record.packages.first() else {
                continue;
            };
            let info = by_name.get(probe);
            let version_changed = match info {
                Some(info) => version_is_newer(&info.version, &record.version),
                None => {
                    tracing::warn!(base = %base, "AUR package disappeared; leaving it installed");
                    false
                }
            };
            let commit_changed = devel
                && is_vcs(base)
                && match self.git.remote_head(base) {
                    Ok(head) => head != record.commit,
                    Err(err) => {
                        tracing::warn!(base = %base, error = %err, "could not check VCS HEAD");
                        false
                    }
                };

            if version_changed || commit_changed {
                targets.extend(record.packages.iter().cloned());
                outcome.aur_updates.push(base.clone());
            }
        }

        if targets.is_empty() {
            return Ok(outcome);
        }

        let mut options = install.clone();
        options.force_aur = true;
        options.rebuild = true;
        options.needed = false;
        outcome.install = Some(self.install(&targets, &options)?);
        Ok(outcome)
    }

    /// Adopt AUR packages that were installed by another helper (usually yay)
    /// into the sidecar so future upgrades are aware of them.
    pub fn adopt(&self) -> AppResult<usize> {
        self.ensure_sync_database()?;
        let installed = self.catalog.installed()?;
        let official: HashSet<String> = self
            .catalog
            .database()
            .sync_packages()?
            .into_iter()
            .map(|candidate| candidate.meta.name)
            .collect();
        let foreign: Vec<_> = installed
            .iter()
            .filter(|candidate| is_foreign(candidate, &official))
            .cloned()
            .collect();
        if foreign.is_empty() {
            return Ok(0);
        }

        let names: Vec<String> = foreign
            .iter()
            .map(|candidate| candidate.meta.name.clone())
            .collect();
        let infos = self.catalog.aur_info(&names)?;
        let by_name: BTreeMap<String, AurPackage> = infos
            .into_iter()
            .map(|info| (info.name.clone(), info))
            .collect();

        let mut adopted = 0;
        self.state.update(|state| {
            for candidate in &foreign {
                let Some(info) = by_name.get(&candidate.meta.name) else {
                    continue;
                };
                let explicit = candidate.reason == Some(InstallReason::Explicit);
                let record = state
                    .packages
                    .entry(info.package_base.clone())
                    .or_insert_with(|| {
                        AurRecord::new(
                            info.package_base.clone(),
                            candidate.meta.version.to_string(),
                            String::new(),
                            Vec::new(),
                            explicit,
                        )
                    });
                if !record.packages.contains(&candidate.meta.name) {
                    record.packages.push(candidate.meta.name.clone());
                }
                record.explicit |= explicit;
                adopted += 1;
            }
        })?;

        Ok(adopted)
    }

    /// Remove cached build trees and package artifacts. With `all`, remove the
    /// whole cache, including the shared chroot base; otherwise keep entries
    /// newer than `keep_days`.
    pub fn clean(&self, all: bool, keep_days: u64) -> AppResult<usize> {
        self.clean_with_chroot_base(all, keep_days, &self.paths.chroot_root)
    }

    fn clean_with_chroot_base(
        &self,
        all: bool,
        keep_days: u64,
        chroot_base: &Path,
    ) -> AppResult<usize> {
        let mut removed = 0;
        let pkgbuild_root = self.paths.cache_root.join("pkgbuilds");
        for path in [
            &self.paths.build_root,
            &self.paths.package_root,
            &self.paths.sources_root,
            &pkgbuild_root,
        ] {
            if all {
                if path.exists() {
                    removed += remove_tree(path)?;
                }
            } else {
                removed += remove_old_entries(path, keep_days)?;
            }
        }
        if all && chroot_base.exists() {
            self.xpm.remove_paths(&[chroot_base.to_path_buf()])?;
            removed += 1;
        }
        Ok(removed)
    }

    fn ensure_sync_database(&self) -> AppResult<()> {
        if self.catalog.database().has_sync() {
            Ok(())
        } else {
            Err(AppError::NoSyncDatabase)
        }
    }

    fn reconcile_state(&self) -> AppResult<()> {
        let installed: HashSet<String> = self
            .catalog
            .installed()?
            .into_iter()
            .map(|candidate| candidate.meta.name)
            .collect();
        self.state.update(|state| {
            state.packages.retain(|_, record| {
                record.packages.retain(|name| installed.contains(name));
                !record.packages.is_empty()
            });
        })?;
        Ok(())
    }
}

fn is_foreign(candidate: &Candidate, official: &HashSet<String>) -> bool {
    candidate.origin.as_deref() == Some("aur") || !official.contains(&candidate.meta.name)
}

fn version_is_newer(candidate: &str, current: &str) -> bool {
    match (Evr::parse(candidate), Evr::parse(current)) {
        (Ok(candidate), Ok(current)) => candidate > current,
        _ => candidate != current,
    }
}

fn is_vcs(base: &str) -> bool {
    ["-git", "-svn", "-hg", "-bzr", "-cvs", "-nightly"]
        .iter()
        .any(|suffix| base.ends_with(suffix))
}

fn remove_tree(path: &Path) -> AppResult<usize> {
    if !path.exists() {
        return Ok(0);
    }
    std::fs::remove_dir_all(path).map_err(|source| AppError::Io {
        path: path.display().to_string(),
        source,
    })?;
    Ok(1)
}

fn remove_old_entries(path: &Path, keep_days: u64) -> AppResult<usize> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(source) => {
            return Err(AppError::Io {
                path: path.display().to_string(),
                source,
            });
        }
    };
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(keep_days.saturating_mul(86_400)))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut removed = 0;
    for entry in entries {
        let entry = entry.map_err(|source| AppError::Io {
            path: path.display().to_string(),
            source,
        })?;
        let entry_path = entry.path();
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if modified < cutoff {
            if entry_path.is_dir() {
                std::fs::remove_dir_all(&entry_path).map_err(|source| AppError::Io {
                    path: entry_path.display().to_string(),
                    source,
                })?;
            } else {
                std::fs::remove_file(&entry_path).map_err(|source| AppError::Io {
                    path: entry_path.display().to_string(),
                    source,
                })?;
            }
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use xpm_aur_aur::{AurGit, AurRpc};
    use xpm_aur_build::{BuildConfig, XpmBuilder};
    use xpm_aur_core::process::{CommandOutput, CommandRunner, CommandSpec, ProcessError};
    use xpm_aur_system::{PacmanDatabase, StateStore, SystemCatalog, XpmClient};

    use crate::app::AppPaths;

    #[derive(Default)]
    struct RecordingRunner {
        calls: Mutex<Vec<CommandSpec>>,
    }

    impl CommandRunner for RecordingRunner {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, ProcessError> {
            self.calls.lock().unwrap().push(spec.clone());
            Ok(CommandOutput {
                success: true,
                code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "xpm-aur-operations-test-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn make_app(root: &Path, cache: &Path, runner: Arc<RecordingRunner>) -> App {
        let catalog = SystemCatalog::new(
            PacmanDatabase::new(root),
            AurRpc::new(Some("http://127.0.0.1:1".into())),
        );
        let xpm = XpmClient::new(runner.clone(), "xpm", Some("sudo".into()), true);
        let git = AurGit::new("https://invalid.invalid", runner.clone());
        let builder = XpmBuilder::new(runner, BuildConfig::new(cache.join("packages")));
        let paths = AppPaths {
            build_root: cache.join("build"),
            package_root: cache.join("packages"),
            sources_root: cache.join("sources"),
            cache_root: cache.to_path_buf(),
            chroot_root: cache.join("chroot-base"),
        };
        App::new(
            catalog,
            xpm,
            git,
            builder,
            StateStore::at(cache.join("state.json")),
            paths,
            true,
        )
    }

    fn write_installed(root: &Path, name: &str) {
        let dir = root.join("var/lib/xpm/local").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("version"), "1.0-1\n").unwrap();
    }

    #[test]
    fn foreign_queries_require_a_sync_database() {
        let root = TempDir::new();
        let cache = TempDir::new();
        write_installed(root.path(), "aur-only");
        let runner = Arc::new(RecordingRunner::default());
        let app = make_app(root.path(), cache.path(), runner);

        assert!(matches!(app.query_foreign(), Err(AppError::NoSyncDatabase)));
        assert!(matches!(app.adopt(), Err(AppError::NoSyncDatabase)));
    }

    #[test]
    fn clean_all_removes_the_shared_chroot_base() {
        let root = TempDir::new();
        let cache = TempDir::new();
        for dir in ["build", "packages", "sources"] {
            std::fs::create_dir_all(cache.path().join(dir)).unwrap();
        }
        let chroot = cache.path().join("chroot-base");
        std::fs::create_dir_all(&chroot).unwrap();
        let runner = Arc::new(RecordingRunner::default());
        let app = make_app(root.path(), cache.path(), runner.clone());

        let removed = app.clean_with_chroot_base(true, 14, &chroot).unwrap();
        assert_eq!(removed, 4);

        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let args: Vec<String> = calls[0]
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"-rf".to_string()));
        assert!(args.contains(&"--".to_string()));
        assert!(args.contains(&chroot.display().to_string()));
    }

    #[test]
    fn clean_without_all_leaves_chroots_alone() {
        let root = TempDir::new();
        let cache = TempDir::new();
        let chroot = cache.path().join("chroot-base");
        std::fs::create_dir_all(&chroot).unwrap();
        let runner = Arc::new(RecordingRunner::default());
        let app = make_app(root.path(), cache.path(), runner.clone());

        let removed = app.clean_with_chroot_base(false, 3650, &chroot).unwrap();
        assert_eq!(removed, 0);
        assert!(chroot.exists());
        assert!(runner.calls.lock().unwrap().is_empty());
    }
}
