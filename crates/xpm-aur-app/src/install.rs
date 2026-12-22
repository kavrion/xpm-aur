//! Install use case.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use xpm_aur_core::plan::{AurBuild, InstallPlan};
use xpm_aur_core::resolver::{ResolveOptions, Resolver};

use crate::app::App;
use crate::error::{AppError, AppResult};
use crate::scheduler::{self, BuiltBase};

/// Default build concurrency: 2, reduced on machines with fewer CPUs.
pub fn default_jobs() -> usize {
    std::thread::available_parallelism()
        .map(|count| count.get().min(2))
        .unwrap_or(2)
}

/// User-facing options for resolving and installing.
#[derive(Clone, Debug)]
pub struct InstallOptions {
    pub needed: bool,
    pub force_aur: bool,
    pub force_repo: bool,
    pub rebuild: bool,
    pub remove_conflicts: bool,
    pub include_check_depends: bool,
    pub print_only: bool,
    pub target_asdeps: bool,
    /// Build AUR packages inside a clean chroot.
    pub chroot: bool,
    /// Maximum number of AUR package bases built concurrently.
    pub jobs: usize,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            needed: true,
            force_aur: false,
            force_repo: false,
            rebuild: false,
            remove_conflicts: false,
            include_check_depends: true,
            print_only: false,
            target_asdeps: false,
            chroot: false,
            jobs: default_jobs(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct InstallOutcome {
    pub official: usize,
    pub aur_bases: usize,
    pub aur_packages: usize,
    pub removals: usize,
    pub plan: InstallPlan,
}

impl App {
    /// Resolve, build and install AUR/official packages.
    pub fn install(
        &self,
        targets: &[String],
        options: &InstallOptions,
    ) -> AppResult<InstallOutcome> {
        if targets.is_empty() {
            return Ok(InstallOutcome::default());
        }

        let network = crate::progress::PhaseProgress::new_network(["sync", "resolve"]);
        network.print("sync", 0, 2, "official databases");

        // Refresh official databases through xpm before reading them. This is
        // the only safe way to avoid resolving against a stale sync DB.
        self.xpm.sync()?;
        network.print("resolve", 1, 2, "dependency plan");

        let resolver = Resolver::new(
            &self.catalog,
            ResolveOptions {
                include_make_depends: true,
                include_check_depends: options.include_check_depends,
                force_aur: options.force_aur,
                force_repo: options.force_repo,
                rebuild: options.rebuild,
                remove_conflicts: options.remove_conflicts,
                target_asdeps: options.target_asdeps,
                chroot: options.chroot,
            },
        );
        let plan = resolver.resolve(targets)?;
        self.print_plan(&plan);

        if plan.is_empty() {
            return Ok(InstallOutcome {
                plan,
                ..InstallOutcome::default()
            });
        }
        if options.print_only {
            return Ok(InstallOutcome {
                official: plan.official.len(),
                aur_bases: plan.aur.len(),
                aur_packages: plan.aur.iter().map(|build| build.packages.len()).sum(),
                removals: plan.removals.len(),
                plan,
            });
        }

        crate::app::confirm("Proceed with the transaction?", self.no_confirm)?;

        // The user already approved this plan; never ask again inside xpm.
        let xpm = self.xpm.with_no_confirm(true);
        if options.chroot {
            // Authenticate sudo once before several parallel builds start.
            xpm.authenticate()?;
        }

        if !plan.removals.is_empty() {
            let names: Vec<String> = plan.removals.iter().map(|item| item.name.clone()).collect();
            xpm.remove(&names, false, false)?;
        }

        // In chroot mode make/check-only official dependencies are installed
        // inside each disposable root by xpm build, not on the host.
        let include_build_only = !options.chroot;
        let official_deps: Vec<String> = plan
            .official
            .iter()
            .filter(|action| action.asdeps && (include_build_only || !action.build_only))
            .map(|action| action.name.clone())
            .collect();
        let official_explicit: Vec<String> = plan
            .official
            .iter()
            .filter(|action| !action.asdeps)
            .map(|action| action.name.clone())
            .collect();
        xpm.install_official(&official_deps, true, options.needed)?;
        xpm.install_official_explicit(&official_explicit, options.needed)?;

        let aur_bases = plan.aur.len();
        let aur_packages = plan.aur.iter().map(|build| build.packages.len()).sum();
        let progress = crate::progress::PhaseProgress::new_build(
            plan.aur.iter().map(|build| build.base.as_str()),
        );
        scheduler::run(
            &plan.aur,
            options.jobs,
            |build, preinstall| self.build_base(build, preinstall, &progress),
            |build, built| self.install_base(&xpm, build, built, &progress),
        )?;

        Ok(InstallOutcome {
            official: plan.official.len(),
            aur_bases,
            aur_packages,
            removals: plan.removals.len(),
            plan,
        })
    }

    /// Clone and build one base without touching xpm's package database.
    fn build_base(
        &self,
        build: &AurBuild,
        preinstall: &[PathBuf],
        progress: &crate::progress::PhaseProgress,
    ) -> AppResult<BuiltBase> {
        let checkout = self.paths.build_root.join(&build.base);
        progress.print(&build.base, 0, 3, "checkout");
        tracing::info!(base = %build.base, "cloning/updating AUR package base");
        let commit = self.git.checkout(&build.base, &checkout)?;

        let srcinfo = self.git.read_srcinfo(&checkout)?;
        if srcinfo.pkgbase != build.base {
            return Err(AppError::InvalidPkgbuild {
                base: build.base.clone(),
                reason: format!(
                    "pkgbase mismatch: plan expects {} but .SRCINFO has {}",
                    build.base, srcinfo.pkgbase
                ),
            });
        }
        for package in &build.packages {
            if !srcinfo.contains(&package.name) {
                return Err(AppError::MissingArtifact {
                    base: build.base.clone(),
                });
            }
        }

        let pkgbuild_path = checkout.join("PKGBUILD");
        let srcinfo_path = checkout.join(".SRCINFO");
        let pkgbuild_bytes = std::fs::read(&pkgbuild_path).map_err(|source| AppError::Io {
            path: pkgbuild_path.display().to_string(),
            source,
        })?;
        let srcinfo_bytes = std::fs::read(&srcinfo_path).map_err(|source| AppError::Io {
            path: srcinfo_path.display().to_string(),
            source,
        })?;
        let pkgbuild_sha256 = sha256_bytes(&pkgbuild_bytes);
        let srcinfo_sha256 = sha256_bytes(&srcinfo_bytes);
        let pkgbuild_dir = self.snapshot_pkgbuild(
            &build.base,
            &commit,
            &pkgbuild_bytes,
            &srcinfo_bytes,
            &pkgbuild_sha256,
            &srcinfo_sha256,
        )?;
        let version = srcinfo
            .packages
            .get(&build.packages[0].name)
            .and_then(|package| package.version.as_ref())
            .map(ToString::to_string)
            .or_else(|| {
                build
                    .packages
                    .first()
                    .map(|package| package.version.to_string())
            })
            .unwrap_or_default();

        progress.print(&build.base, 1, 3, "building");
        let artifacts =
            self.builder
                .build(&checkout, &build.base, preinstall, &build.build_deps)?;
        let mut artifact_hashes = BTreeMap::new();
        for package in &artifacts.packages {
            let digest = sha256_file(&package.path)?;
            artifact_hashes.insert(package.name.clone(), digest);
        }
        Ok(BuiltBase {
            commit,
            artifacts,
            pkgbuild_sha256,
            srcinfo_sha256,
            sources: srcinfo.sources,
            sha256sums: srcinfo.sha256sums,
            sha512sums: srcinfo.sha512sums,
            artifact_hashes,
            pkgbuild_dir,
            version,
        })
    }

    pub(crate) fn snapshot_pkgbuild(
        &self,
        base: &str,
        commit: &str,
        pkgbuild: &[u8],
        srcinfo: &[u8],
        pkgbuild_sha256: &str,
        srcinfo_sha256: &str,
    ) -> AppResult<PathBuf> {
        let dir = self.paths.cache_root.join("pkgbuilds").join(base);
        std::fs::create_dir_all(&dir).map_err(|source| AppError::Io {
            path: dir.display().to_string(),
            source,
        })?;
        write_atomic(&dir.join("PKGBUILD"), pkgbuild)?;
        write_atomic(&dir.join(".SRCINFO"), srcinfo)?;
        let provenance = serde_json::json!({
            "base": base,
            "commit": commit,
            "pkgbuild_sha256": pkgbuild_sha256,
            "srcinfo_sha256": srcinfo_sha256,
        });
        let mut text =
            serde_json::to_string_pretty(&provenance).map_err(|source| AppError::Io {
                path: dir.join("provenance.json").display().to_string(),
                source: std::io::Error::other(source),
            })?;
        text.push('\n');
        write_atomic(&dir.join("provenance.json"), text.as_bytes())?;
        Ok(dir)
    }

    /// Install one finished base and update the sidecar. Always runs serially.
    fn install_base(
        &self,
        xpm: &xpm_aur_system::XpmClient,
        build: &AurBuild,
        built: &BuiltBase,
        progress: &crate::progress::PhaseProgress,
    ) -> AppResult<()> {
        let (dependency_files, explicit_files) = self.partition_artifacts(build, built)?;

        // Install split dependencies before explicit split packages so the
        // explicit package's dependency check can see them.
        progress.print(&build.base, 2, 3, "installing");
        xpm.install_files_with_origin(&dependency_files, true, Some("aur"))?;
        // Promote packages that the user requested (or that were previously
        // installed as dependencies) to explicit in xpm's database.
        xpm.install_files_explicit_with_origin(&explicit_files, Some("aur"))?;

        let version = if built.version.is_empty() {
            build
                .packages
                .first()
                .map(|package| package.version.to_string())
                .unwrap_or_default()
        } else {
            built.version.clone()
        };
        let packages: Vec<String> = build
            .packages
            .iter()
            .map(|package| package.name.clone())
            .collect();
        let explicit = build.packages.iter().any(|package| package.explicit);
        self.state.update(|state| {
            let mut record = xpm_aur_system::AurRecord::new(
                &build.base,
                version,
                &built.commit,
                packages,
                explicit,
            );
            record.origin = "aur".to_string();
            record.pkgbuild_sha256 = Some(built.pkgbuild_sha256.clone());
            record.srcinfo_sha256 = Some(built.srcinfo_sha256.clone());
            record.sources = built.sources.clone();
            record.sha256sums = built.sha256sums.clone();
            record.sha512sums = built.sha512sums.clone();
            record.artifacts = built.artifact_hashes.clone();
            record.pkgbuild_dir = Some(built.pkgbuild_dir.display().to_string());
            state.packages.insert(build.base.clone(), record);
        })?;

        progress.print(&build.base, 3, 3, "done");
        tracing::info!(base = %build.base, commit = %built.commit, "AUR package base installed");
        Ok(())
    }

    fn partition_artifacts(
        &self,
        build: &AurBuild,
        built: &BuiltBase,
    ) -> AppResult<(Vec<PathBuf>, Vec<PathBuf>)> {
        let mut dependency_files = Vec::new();
        let mut explicit_files = Vec::new();
        for package in &build.packages {
            let artifact =
                built
                    .artifacts
                    .get(&package.name)
                    .ok_or_else(|| AppError::MissingArtifact {
                        base: build.base.clone(),
                    })?;
            if package.explicit {
                explicit_files.push(artifact.path.clone());
            } else {
                dependency_files.push(artifact.path.clone());
            }
        }
        Ok((dependency_files, explicit_files))
    }

    pub fn print_plan(&self, plan: &InstallPlan) {
        if plan.removals.is_empty() && plan.official.is_empty() && plan.aur.is_empty() {
            println!("Nothing to do.");
            return;
        }

        if !plan.removals.is_empty() {
            println!("Remove:");
            for removal in &plan.removals {
                println!("  {} ({})", removal.name, removal.reason);
            }
        }
        if !plan.official.is_empty() {
            println!("Official:");
            for action in &plan.official {
                let reason = if action.asdeps {
                    if action.build_only {
                        "build dependency"
                    } else {
                        "dependency"
                    }
                } else {
                    "explicit"
                };
                println!("  {} ({reason})", action.name);
            }
        }
        if !plan.aur.is_empty() {
            println!("AUR:");
            for build in &plan.aur {
                let packages = build
                    .packages
                    .iter()
                    .map(|package| {
                        let reason = if package.explicit {
                            "explicit"
                        } else {
                            "dependency"
                        };
                        format!("{} {} ({reason})", package.name, package.version)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                println!("  {packages}");
                if !build.depends_on.is_empty() {
                    println!("    after: {}", build.depends_on.join(", "));
                }
                if !build.build_deps.is_empty() {
                    println!("    chroot deps: {}", build.build_deps.join(", "));
                }
            }
        }
    }
}

fn sha256_bytes(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn sha256_file(path: &Path) -> AppResult<String> {
    let bytes = std::fs::read(path).map_err(|source| AppError::Io {
        path: path.display().to_string(),
        source,
    })?;
    Ok(sha256_bytes(&bytes))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> AppResult<()> {
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, bytes).map_err(|source| AppError::Io {
        path: temporary.display().to_string(),
        source,
    })?;
    std::fs::rename(&temporary, path).map_err(|source| AppError::Io {
        path: path.display().to_string(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use xpm_aur_aur::{AurGit, AurRpc};
    use xpm_aur_build::{BuildConfig, XpmBuilder};
    use xpm_aur_core::plan::AurPackagePlan;
    use xpm_aur_core::process::{CommandOutput, CommandRunner, CommandSpec, ProcessError};
    use xpm_aur_core::version::Evr;
    use xpm_aur_system::{PacmanDatabase, StateStore, SystemCatalog, XpmClient};

    use crate::app::AppPaths;

    struct FakeRunner {
        calls: Mutex<Vec<CommandSpec>>,
        checkout_dir: PathBuf,
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, ProcessError> {
            self.calls.lock().unwrap().push(spec.clone());
            let program = spec.program.to_string_lossy();
            let args: Vec<String> = spec
                .args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            if program == "git" && args.first().map(String::as_str) == Some("clone") {
                let dir = PathBuf::from(args.last().unwrap());
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("PKGBUILD"), "pkgname=demo\npkgver=1.0\npkgrel=1\n")
                    .unwrap();
                std::fs::write(
                    dir.join(".SRCINFO"),
                    "pkgbase = demo\npkgver = 1.0\npkgrel = 1\nsource = https://example.com/demo-1.0.tar.gz\nsha256sums = deadbeef\n\npkgname = demo\n",
                )
                .unwrap();
                return Ok(CommandOutput {
                    success: true,
                    code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            if program == "git" && args.contains(&"rev-parse".to_string()) {
                return Ok(CommandOutput {
                    success: true,
                    code: Some(0),
                    stdout: "deadbeef\n".into(),
                    stderr: String::new(),
                });
            }
            if program == "xpm" && args.first().map(String::as_str) == Some("build") {
                let json_index = args.iter().position(|arg| arg == "--json").unwrap();
                let json_path = PathBuf::from(&args[json_index + 1]);
                let pkgdest = json_path.parent().unwrap();
                let artifact = pkgdest.join("demo-1.0-1-x86_64.pkg.tar.zst");
                std::fs::write(&artifact, b"artifact-bytes").unwrap();
                std::fs::write(
                    &json_path,
                    format!(
                        "{{\"source_dir\":\"{}\",\"pkgbase\":\"demo\",\"packages\":[{{\"name\":\"demo\",\"path\":\"{}\"}}]}}",
                        self.checkout_dir.display(),
                        artifact.display()
                    ),
                )
                .unwrap();
                return Ok(CommandOutput {
                    success: true,
                    code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            Ok(CommandOutput {
                success: true,
                code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn build_records_provenance_and_installs_with_aur_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let cache = tmp.path().join("cache");
        std::fs::create_dir_all(root.join("var/lib/xpm")).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        let checkout = cache.join("build/demo");
        let runner = Arc::new(FakeRunner {
            calls: Mutex::new(Vec::new()),
            checkout_dir: checkout.clone(),
        });
        let catalog = SystemCatalog::new(
            PacmanDatabase::new(&root),
            AurRpc::new(Some("http://127.0.0.1:1".into())),
        );
        let xpm = XpmClient::new(runner.clone(), "xpm", None, true);
        let git = AurGit::new("https://invalid.invalid", runner.clone());
        let builder = XpmBuilder::new(runner.clone(), BuildConfig::new(cache.join("packages")));
        let paths = AppPaths {
            build_root: cache.join("build"),
            package_root: cache.join("packages"),
            sources_root: cache.join("sources"),
            cache_root: cache.clone(),
            chroot_root: cache.join("chroot"),
        };
        let app = App::new(
            catalog,
            xpm,
            git,
            builder,
            StateStore::at(cache.join("state.json")),
            paths,
            true,
        );
        let build = AurBuild {
            base: "demo".into(),
            packages: vec![AurPackagePlan {
                name: "demo".into(),
                version: Evr::parse("1.0-1").unwrap(),
                explicit: true,
            }],
            depends_on: Vec::new(),
            build_deps: Vec::new(),
        };
        let progress = crate::progress::PhaseProgress::new_build(["demo"]);
        let built = app.build_base(&build, &[], &progress).unwrap();
        assert_eq!(built.commit, "deadbeef");
        assert_eq!(built.version, "1.0-1");
        assert_eq!(built.sources, vec!["https://example.com/demo-1.0.tar.gz"]);
        assert_eq!(built.sha256sums, vec!["deadbeef"]);
        assert_eq!(
            built.artifact_hashes.get("demo").map(String::as_str),
            Some(sha256_bytes(b"artifact-bytes").as_str())
        );
        assert!(built.pkgbuild_dir.join("PKGBUILD").is_file());
        assert!(built.pkgbuild_dir.join(".SRCINFO").is_file());
        assert!(built.pkgbuild_dir.join("provenance.json").is_file());
        assert_eq!(
            std::fs::read_to_string(built.pkgbuild_dir.join("PKGBUILD")).unwrap(),
            "pkgname=demo\npkgver=1.0\npkgrel=1\n"
        );

        app.install_base(&app.xpm.with_no_confirm(true), &build, &built, &progress)
            .unwrap();
        let state = app.state().load().unwrap();
        let record = &state.packages["demo"];
        assert_eq!(record.origin, "aur");
        assert_eq!(record.base, "demo");
        assert_eq!(record.commit, "deadbeef");
        assert_eq!(record.version, "1.0-1");
        assert!(record.pkgbuild_sha256.is_some());
        assert!(record.srcinfo_sha256.is_some());
        assert_eq!(record.sources, built.sources);
        assert_eq!(record.sha256sums, built.sha256sums);
        assert!(record.artifacts.contains_key("demo"));
        assert_eq!(
            record.pkgbuild_dir.as_deref(),
            Some(built.pkgbuild_dir.display().to_string().as_str())
        );

        let calls = runner.calls.lock().unwrap();
        let install = calls
            .iter()
            .find(|spec| {
                spec.program == "xpm"
                    && spec.args.first().and_then(|arg| arg.to_str()) == Some("--no-confirm")
                    && spec.args.iter().any(|arg| arg == "install")
            })
            .expect("xpm install call");
        let args: Vec<String> = install
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let origin_index = args.iter().position(|arg| arg == "--origin").unwrap();
        assert_eq!(args[origin_index + 1], "aur");
    }
}
