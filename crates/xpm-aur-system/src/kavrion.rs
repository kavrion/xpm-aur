//! Kavrion opt-in detection and policy awareness for xpm-aur.
//!
//! xpm remains the transaction backend and the enforcer of the kernel policy.
//! xpm-aur reads the same activation signals so its resolver never selects an
//! Arch kernel package that xpm would reject, and prefers the configured
//! Kavrion kernel provider for `linux` dependencies.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

const DEFAULT_POLICY_PATH: &str = "/usr/share/kavrion/kernel-policy/policy.toml";
const DEFAULT_PROFILE_PATH: &str = "/etc/kavrion/profile";
const DEFAULT_PROVIDER: &str = "kavrion-kernel";

#[derive(Debug, Error)]
pub enum KavrionError {
    #[error("invalid Kavrion environment: {0}")]
    Environment(String),

    #[error("could not read Kavrion policy {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid Kavrion policy {path}: {source}")]
    Parse {
        path: String,
        #[source]
        source: toml::de::Error,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct PolicyDoc {
    kernel: KernelDoc,
    profiles: BTreeMap<String, ProfileDoc>,
    rules: Vec<RuleDoc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct KernelDoc {
    provider: String,
    provider_provides: Vec<String>,
    provider_conflicts: Vec<String>,
}

impl Default for KernelDoc {
    fn default() -> Self {
        Self {
            provider: DEFAULT_PROVIDER.to_string(),
            provider_provides: vec!["linux".to_string()],
            provider_conflicts: vec![
                "linux".to_string(),
                "linux-lts".to_string(),
                "linux-zen".to_string(),
                "linux-hardened".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ProfileDoc {
    arch_repositories: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct RuleDoc {
    action: String,
    packages: Vec<String>,
    patterns: Vec<String>,
    exceptions: Vec<String>,
    profiles: Vec<String>,
}

/// Active Kavrion configuration as seen by xpm-aur.
#[derive(Debug, Clone)]
pub struct KavrionIntegration {
    pub root: PathBuf,
    pub profile: String,
    pub policy_path: PathBuf,
    pub builtin: bool,
    pub provider: String,
    pub provides: Vec<String>,
    pub conflicts: Vec<String>,
    pub arch_repositories: bool,
    rules: Vec<RuleDoc>,
}

impl KavrionIntegration {
    /// Detect Kavrion mode for `root` using the same signals as xpm.
    ///
    /// Returns `Ok(None)` when the system has not opted into Kavrion.
    pub fn load(root: &Path) -> Result<Option<Self>, KavrionError> {
        if let Some(force) = std::env::var_os("XPM_KAVRION") {
            let value = force.to_str().map(str::trim).ok_or_else(|| {
                KavrionError::Environment("XPM_KAVRION must be 0 or 1".to_string())
            })?;
            match value {
                "0" => return Ok(None),
                "1" => {}
                other => {
                    return Err(KavrionError::Environment(format!(
                        "XPM_KAVRION must be 0 or 1, got {other:?}"
                    )));
                }
            }
        } else {
            let env_enabled = std::env::var_os("XPM_KERNEL_POLICY").is_some()
                || std::env::var_os("XPM_KAVRION_PROFILE").is_some();
            let file_enabled = root
                .join(DEFAULT_PROFILE_PATH.trim_start_matches('/'))
                .is_file()
                || root
                    .join(DEFAULT_POLICY_PATH.trim_start_matches('/'))
                    .is_file();
            if !env_enabled && !file_enabled {
                return Ok(None);
            }
        }

        let explicit_policy = std::env::var_os("XPM_KERNEL_POLICY").map(PathBuf::from);
        let policy_path = explicit_policy
            .clone()
            .unwrap_or_else(|| root.join(DEFAULT_POLICY_PATH.trim_start_matches('/')));
        let (policy, builtin) = if policy_path.is_file() {
            let text =
                std::fs::read_to_string(&policy_path).map_err(|source| KavrionError::Io {
                    path: policy_path.display().to_string(),
                    source,
                })?;
            let policy: PolicyDoc =
                toml::from_str(&text).map_err(|source| KavrionError::Parse {
                    path: policy_path.display().to_string(),
                    source,
                })?;
            (policy, false)
        } else if explicit_policy.is_some() {
            return Err(KavrionError::Io {
                path: policy_path.display().to_string(),
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "XPM_KERNEL_POLICY points to a missing file",
                ),
            });
        } else {
            (builtin_policy(), true)
        };

        let profile = std::env::var("XPM_KAVRION_PROFILE")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                std::fs::read_to_string(root.join(DEFAULT_PROFILE_PATH.trim_start_matches('/')))
                    .ok()
                    .and_then(|text| {
                        text.lines()
                            .map(str::trim)
                            .find(|line| !line.is_empty())
                            .map(str::to_string)
                    })
            })
            .unwrap_or_else(|| "kavrion".to_string());
        let arch_repositories = policy
            .profiles
            .get(&profile)
            .map(|profile| profile.arch_repositories)
            .unwrap_or(profile == "arch-compat");

        Ok(Some(Self {
            root: root.to_path_buf(),
            profile,
            policy_path,
            builtin,
            provider: policy.kernel.provider,
            provides: policy.kernel.provider_provides,
            conflicts: policy.kernel.provider_conflicts,
            arch_repositories,
            rules: policy.rules,
        }))
    }

    /// Whether a package name is blocked by the active policy.
    pub fn blocks(&self, name: &str) -> bool {
        if name == self.provider {
            return false;
        }
        for rule in &self.rules {
            if !matches!(rule.action.as_str(), "block" | "deny") {
                continue;
            }
            if !rule.profiles.is_empty() && !rule.profiles.iter().any(|p| p == &self.profile) {
                continue;
            }
            let matched = rule.packages.iter().any(|package| package == name)
                || rule
                    .patterns
                    .iter()
                    .any(|pattern| matches_glob(pattern, name));
            if matched
                && !rule
                    .exceptions
                    .iter()
                    .any(|pattern| pattern == name || matches_glob(pattern, name))
            {
                return true;
            }
        }
        self.conflicts.iter().any(|blocked| blocked == name)
    }

    /// True when `dependency_name` is one of the virtual names provided by the
    /// configured Kavrion kernel provider.
    pub fn provides_dependency(&self, dependency_name: &str) -> bool {
        self.provides
            .iter()
            .any(|provide| provide == dependency_name)
    }

    /// Whether `candidate_name` is the preferred provider for `dependency`.
    pub fn prefers_provider(&self, dependency_name: &str, candidate_name: &str) -> bool {
        self.provides_dependency(dependency_name) && candidate_name == self.provider
    }

    /// Summary document used by `xpm-aur kavrion --json`.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled": true,
            "root": self.root,
            "profile": self.profile,
            "policy_path": self.policy_path,
            "builtin_policy": self.builtin,
            "arch_repositories": self.arch_repositories,
            "kernel_provider": self.provider,
            "provider_provides": self.provides,
            "provider_conflicts": self.conflicts,
        })
    }
}

fn builtin_policy() -> PolicyDoc {
    PolicyDoc {
        kernel: KernelDoc::default(),
        profiles: BTreeMap::new(),
        rules: vec![RuleDoc {
            action: "block".to_string(),
            packages: vec![
                "linux".to_string(),
                "linux-lts".to_string(),
                "linux-zen".to_string(),
                "linux-hardened".to_string(),
                "linux-headers".to_string(),
                "linux-tools".to_string(),
            ],
            patterns: vec!["linux-*".to_string(), "linux[0-9]*".to_string()],
            exceptions: vec![
                "linux-api-headers".to_string(),
                "linux-firmware".to_string(),
                "linux-firmware-*".to_string(),
            ],
            profiles: Vec::new(),
        }],
    }
}

fn matches_glob(pattern: &str, value: &str) -> bool {
    glob::Pattern::new(pattern)
        .map(|pattern| pattern.matches(value))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_without_profile_or_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let loaded = KavrionIntegration::load(tmp.path()).unwrap();
        assert!(loaded.is_none());
    }

    #[test]
    fn profile_enables_and_loads_installed_policy() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("etc/kavrion")).unwrap();
        std::fs::write(tmp.path().join("etc/kavrion/profile"), "kavrion\n").unwrap();
        let policy_dir = tmp.path().join("usr/share/kavrion/kernel-policy");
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
packages = ["linux", "linux-lts"]
exceptions = ["linux-firmware"]
"#,
        )
        .unwrap();

        let integration = KavrionIntegration::load(tmp.path()).unwrap().unwrap();
        assert_eq!(integration.profile, "kavrion");
        assert!(!integration.builtin);
        assert!(integration.blocks("linux"));
        assert!(integration.blocks("linux-lts"));
        assert!(!integration.blocks("linux-firmware"));
        assert!(!integration.blocks("kavrion-kernel"));
        assert!(integration.prefers_provider("linux", "kavrion-kernel"));
        assert!(!integration.prefers_provider("glibc", "kavrion-kernel"));
    }

    #[test]
    fn builtin_floor_blocks_arch_kernels() {
        let integration = KavrionIntegration {
            root: PathBuf::from("/"),
            profile: "kavrion".into(),
            policy_path: PathBuf::from("builtin"),
            builtin: true,
            provider: DEFAULT_PROVIDER.into(),
            provides: vec!["linux".into()],
            conflicts: vec!["linux".into()],
            arch_repositories: false,
            rules: builtin_policy().rules,
        };
        assert!(integration.blocks("linux"));
        assert!(integration.blocks("linux-zen"));
        assert!(!integration.blocks("linux-firmware"));
        assert!(!integration.blocks("bash"));
    }
}
