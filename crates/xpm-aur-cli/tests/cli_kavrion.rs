//! CLI integration: Kavrion detection uses the configured root and does not
//! touch the host database, network or package manager.

use std::process::Command;

fn temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "xpm-aur-cli-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn kavrion_status_reports_enabled_profile_for_configured_root() {
    let tmp = temp_dir("kavrion");
    let root = tmp.join("root");
    std::fs::create_dir_all(root.join("etc/kavrion")).unwrap();
    std::fs::write(root.join("etc/kavrion/profile"), "kavrion\n").unwrap();
    let policy_dir = root.join("usr/share/kavrion/kernel-policy");
    std::fs::create_dir_all(&policy_dir).unwrap();
    std::fs::write(
        policy_dir.join("policy.toml"),
        "[kernel]\nprovider = \"kavrion-kernel\"\nprovider_provides = [\"linux\"]\nprovider_conflicts = [\"linux\"]\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_xpm-aur"))
        .arg("--config")
        .arg(tmp.join("missing.conf"))
        .arg("--root")
        .arg(&root)
        .args(["kavrion", "--json"])
        .env_remove("XPM_KAVRION")
        .env_remove("XPM_KERNEL_POLICY")
        .env_remove("XPM_KAVRION_PROFILE")
        .output()
        .expect("run xpm-aur");
    assert!(
        output.status.success(),
        "kavrion status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"enabled\": true"), "{stdout}");
    assert!(stdout.contains("\"profile\": \"kavrion\""), "{stdout}");
    assert!(stdout.contains("kavrion-kernel"), "{stdout}");

    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn kavrion_status_is_disabled_on_plain_root() {
    let tmp = temp_dir("plain");
    let root = tmp.join("root");
    std::fs::create_dir_all(&root).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_xpm-aur"))
        .arg("--config")
        .arg(tmp.join("missing.conf"))
        .arg("--root")
        .arg(&root)
        .args(["kavrion", "--json"])
        .env_remove("XPM_KAVRION")
        .env_remove("XPM_KERNEL_POLICY")
        .env_remove("XPM_KAVRION_PROFILE")
        .output()
        .expect("run xpm-aur");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"enabled\": false"), "{stdout}");
    std::fs::remove_dir_all(&tmp).unwrap();
}
