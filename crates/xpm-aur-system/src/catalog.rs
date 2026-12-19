//! Combines xpm repositories (with opt-in pacman compatibility) and AUR RPC
//! into the resolver catalog port.

use xpm_aur_aur::{AurRpc, SearchBy};
use xpm_aur_core::catalog::{Candidate, PackageCatalog};
use xpm_aur_core::dependency::Dependency;
use xpm_aur_core::error::{CoreError, CoreResult};

use crate::kavrion::KavrionIntegration;
use crate::pacman_db::PacmanDatabase;

/// Catalog backed by the real host: xpm DBs plus AUR RPC.
pub struct SystemCatalog {
    db: PacmanDatabase,
    rpc: AurRpc,
    kavrion: Option<KavrionIntegration>,
}

impl SystemCatalog {
    pub fn new(db: PacmanDatabase, rpc: AurRpc) -> Self {
        Self {
            db,
            rpc,
            kavrion: None,
        }
    }

    /// Attach the active Kavrion integration detected for the host root.
    pub fn with_kavrion(mut self, kavrion: Option<KavrionIntegration>) -> Self {
        self.kavrion = kavrion;
        self
    }

    pub fn kavrion(&self) -> Option<&KavrionIntegration> {
        self.kavrion.as_ref()
    }

    pub fn database(&self) -> &PacmanDatabase {
        &self.db
    }

    /// Search AUR using the public `name-desc` mode. Used by `xpm-aur search`.
    pub fn aur_search(
        &self,
        query: &str,
        by: SearchBy,
    ) -> Result<Vec<xpm_aur_aur::AurPackage>, CoreError> {
        self.rpc
            .search(query, by)
            .map_err(|err| CoreError::Catalog(err.to_string()))
    }

    pub fn search_official(&self, query: &str) -> Result<Vec<Candidate>, CoreError> {
        self.db.search_sync(query).map_err(Into::into)
    }

    pub fn info_official(&self, name: &str) -> Result<Option<Candidate>, CoreError> {
        self.db.sync_exact(name).map_err(Into::into)
    }

    pub fn official_names(&self) -> Result<std::collections::HashSet<String>, CoreError> {
        self.db.official_names().map_err(Into::into)
    }

    /// Fetch AUR info for exact package names.
    pub fn aur_info(&self, names: &[String]) -> Result<Vec<xpm_aur_aur::AurPackage>, CoreError> {
        self.rpc
            .info(names)
            .map_err(|err| CoreError::Catalog(err.to_string()))
    }
}

impl PackageCatalog for SystemCatalog {
    fn installed(&self) -> CoreResult<Vec<Candidate>> {
        self.db.installed().map_err(Into::into)
    }

    fn official_candidates(&self, dependency: &Dependency) -> CoreResult<Vec<Candidate>> {
        let candidates = self
            .db
            .sync_candidates(dependency)
            .map_err(CoreError::from)?;
        let Some(kavrion) = &self.kavrion else {
            return Ok(candidates);
        };
        let mut candidates: Vec<Candidate> = candidates
            .into_iter()
            .filter(|candidate| !kavrion.blocks(&candidate.meta.name))
            .collect();
        if kavrion.provides_dependency(&dependency.name) {
            candidates.sort_by_key(|candidate| {
                !kavrion.prefers_provider(&dependency.name, &candidate.meta.name)
            });
        }
        Ok(candidates)
    }

    fn aur_candidates(&self, dependency: &Dependency) -> CoreResult<Vec<Candidate>> {
        let exact = self
            .rpc
            .info(std::slice::from_ref(&dependency.name))
            .map_err(|err| CoreError::Catalog(err.to_string()))?;

        let mut candidates: Vec<Candidate> = exact
            .into_iter()
            .map(|package| package.into_candidate())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| CoreError::Catalog(err.to_string()))?;

        // If the exact package exists but none of its versions satisfy the
        // constraint, a virtual provider may still satisfy it.
        let exact_satisfies = candidates
            .iter()
            .any(|candidate| candidate.satisfies(dependency));
        if !exact_satisfies {
            let providers = self
                .rpc
                .providers(&dependency.name)
                .map_err(|err| CoreError::Catalog(err.to_string()))?;
            candidates.extend(
                providers
                    .into_iter()
                    .map(|package| package.into_candidate())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|err| CoreError::Catalog(err.to_string()))?,
            );
        }

        // Deduplicate by package name; AUR search can return a package through
        // both an exact lookup and a provides lookup.
        let mut seen = std::collections::HashSet::new();
        candidates.retain(|candidate| seen.insert(candidate.meta.name.clone()));
        candidates.sort_by(|a, b| {
            let a_exact = a.meta.name == dependency.name;
            let b_exact = b.meta.name == dependency.name;
            b_exact
                .cmp(&a_exact)
                .then_with(|| b.votes.cmp(&a.votes))
                .then_with(|| b.popularity.cmp(&a.popularity))
                .then_with(|| a.meta.name.cmp(&b.meta.name))
        });
        Ok(candidates)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::Path;

    fn write_sync_db(path: &Path, entries: &[(&str, &str, &str)]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            for (name, version, filename) in entries {
                let desc = format!(
                    "%NAME%\n{name}\n\n%VERSION%\n{version}\n\n%FILENAME%\n{filename}\n\n%PROVIDES%\nlinux\n\n"
                );
                let mut header = tar::Header::new_gnu();
                header.set_size(desc.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(
                        &mut header,
                        format!("{name}-{version}/desc"),
                        desc.as_bytes(),
                    )
                    .unwrap();
            }
            builder.finish().unwrap();
        }
        let compressed = zstd::encode_all(tar_bytes.as_slice(), 3).unwrap();
        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(&compressed).unwrap();
    }

    fn test_catalog(root: &std::path::Path, with_kavrion: bool) -> SystemCatalog {
        let catalog = SystemCatalog::new(
            PacmanDatabase::new(root),
            AurRpc::new(Some("http://127.0.0.1:1".into())),
        );
        if with_kavrion {
            catalog.with_kavrion(KavrionIntegration::load(root).unwrap())
        } else {
            catalog
        }
    }

    #[test]
    fn kavrion_prefers_provider_and_hides_blocked_arch_kernels() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("etc/kavrion")).unwrap();
        std::fs::write(root.join("etc/kavrion/profile"), "kavrion\n").unwrap();
        let policy_dir = root.join("usr/share/kavrion/kernel-policy");
        std::fs::create_dir_all(&policy_dir).unwrap();
        std::fs::write(
            policy_dir.join("policy.toml"),
            r#"
[kernel]
provider = "kavrion-kernel"
provider_provides = ["linux"]
provider_conflicts = ["linux"]

[[rules]]
action = "block"
packages = ["linux"]
"#,
        )
        .unwrap();
        std::fs::write(
            root.join("etc/xpm.conf"),
            "[options]\ndb_path = \"/var/lib/xpm\"\n\n[[repo]]\nname = \"kavrion\"\nserver = [\"file:///x\"]\n\n[[repo]]\nname = \"core\"\nserver = [\"file:///x\"]\n",
        )
        .unwrap();
        write_sync_db(
            &root.join("var/lib/xpm/sync/kavrion.db"),
            &[("kavrion-kernel", "0.1-1", "kavrion-kernel-0.1-1-x86_64.xp")],
        );
        write_sync_db(
            &root.join("var/lib/xpm/sync/core.db"),
            &[("linux", "6.12-1", "linux-6.12-1-x86_64.pkg.tar.zst")],
        );

        let dependency = Dependency::parse("linux").unwrap();
        let without = test_catalog(root, false)
            .official_candidates(&dependency)
            .unwrap();
        assert_eq!(without.first().unwrap().meta.name, "linux");

        let with = test_catalog(root, true)
            .official_candidates(&dependency)
            .unwrap();
        assert!(
            with.iter().all(|candidate| candidate.meta.name != "linux"),
            "blocked Arch kernel must not be returned: {with:?}"
        );
        assert_eq!(with.first().unwrap().meta.name, "kavrion-kernel");
    }

    #[test]
    fn non_kernel_dependencies_are_unaffected_by_kavrion_filter() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("etc/kavrion")).unwrap();
        std::fs::write(root.join("etc/kavrion/profile"), "kavrion\n").unwrap();
        let policy_dir = root.join("usr/share/kavrion/kernel-policy");
        std::fs::create_dir_all(&policy_dir).unwrap();
        std::fs::write(
            policy_dir.join("policy.toml"),
            "[kernel]\nprovider = \"kavrion-kernel\"\nprovider_provides = [\"linux\"]\nprovider_conflicts = [\"linux\"]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("etc/xpm.conf"),
            "[options]\ndb_path = \"/var/lib/xpm\"\n\n[[repo]]\nname = \"core\"\nserver = [\"file:///x\"]\n",
        )
        .unwrap();
        write_sync_db(
            &root.join("var/lib/xpm/sync/core.db"),
            &[("bash", "5.2-1", "bash-5.2-1-x86_64.pkg.tar.zst")],
        );
        let dependency = Dependency::parse("bash").unwrap();
        let candidates = test_catalog(root, true)
            .official_candidates(&dependency)
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].meta.name, "bash");
    }
}
