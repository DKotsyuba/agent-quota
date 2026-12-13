//! Consumer-owned checks of the shared `agent-mcp-delivery` crate under this
//! product's policy: state schema from `src/main.rs`, the running binary's
//! target, exact 0755 executables and no automatic lock recovery.
//! Fixtures are synthetic; no network, service or real installation is used.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "Test fixtures fail explicitly"
)]

use agent_mcp_delivery::{InstallOptions, Manifest, install, package, use_version, verify};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

/// The product's ceiling, read from its single declaration in `src/main.rs`.
fn current_state_schema() -> u32 {
    let prefix = "pub const CURRENT_STATE_SCHEMA: u32 = ";
    include_str!("../src/main.rs")
        .lines()
        .filter_map(|line| line.trim().strip_prefix(prefix))
        .find_map(|rest| rest.strip_suffix(';'))
        .expect("CURRENT_STATE_SCHEMA declaration")
        .trim()
        .parse()
        .expect("u32 schema")
}

const PRODUCT: &str = "agent-test";
const TARGET: &str = "aarch64-apple-darwin";

/// The policy `agent-quota self-install` and `releases use` pass.
fn options() -> InstallOptions<'static> {
    InstallOptions {
        product: PRODUCT,
        target: TARGET,
        current_state_schema: current_state_schema(),
        respect_executable_umask: false,
        recreate_missing_lock: false,
    }
}

fn manifest(version: &str, state_schema: u32) -> Manifest {
    Manifest {
        schema_version: 1,
        profile: "single-binary-v1".into(),
        product: PRODUCT.into(),
        version: version.into(),
        source_commit: "a".repeat(40),
        target: TARGET.into(),
        binary: format!("{PRODUCT}-{TARGET}"),
        size: 1,
        sha256: "0".repeat(64),
        state_schema,
        run_id: None,
        run_attempt: None,
    }
}

fn fixture(root: &Path, version: &str, state_schema: u32) -> PathBuf {
    let binary = root.join(format!("source-{version}"));
    fs::write(&binary, b"fixture, not executable").unwrap();
    let bundle = root.join(format!("bundle-{version}"));
    package(
        &binary,
        &bundle,
        manifest(version, state_schema),
        options().current_state_schema,
    )
    .unwrap();
    bundle
}

/// An existing bin directory beside a fresh installation home.
fn site(root: &Path) -> (PathBuf, PathBuf) {
    let home = root.join("home");
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    (home, bin)
}

fn active(home: &Path) -> PathBuf {
    fs::read_link(home.join("standalone/current")).unwrap()
}

fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

#[test]
fn verified_bundle() {
    let t = tempfile::tempdir().unwrap();
    assert_eq!(
        verify(
            &fixture(t.path(), "0.1.0", 0),
            options().current_state_schema
        )
        .unwrap()
        .version,
        "0.1.0"
    );
}

#[test]
fn schema_above_product_ceiling_rejected() {
    let t = tempfile::tempdir().unwrap();
    let source = t.path().join("source-0.1.0");
    fs::write(&source, b"fixture").unwrap();
    assert!(
        package(
            &source,
            &t.path().join("bundle"),
            manifest("0.1.0", current_state_schema() + 1),
            current_state_schema(),
        )
        .is_err()
    );
}

#[test]
fn tampered_binary_rejected() {
    let t = tempfile::tempdir().unwrap();
    let b = fixture(t.path(), "0.1.0", 0);
    fs::write(b.join(manifest("0.1.0", 0).binary), b"tampered").unwrap();
    assert!(verify(&b, options().current_state_schema).is_err());
}

#[test]
fn extra_file_rejected() {
    let t = tempfile::tempdir().unwrap();
    let b = fixture(t.path(), "0.1.0", 0);
    fs::write(b.join("extra"), b"x").unwrap();
    assert!(verify(&b, options().current_state_schema).is_err());
}

#[test]
fn traversal_identifiers_rejected() {
    // Every manifest component is checked before it names a path.
    for bad in ["..", "../x", "/tmp/x", "x/y", "x\\y", ""] {
        let t = tempfile::tempdir().unwrap();
        let source = t.path().join("source");
        fs::write(&source, b"fixture").unwrap();
        assert!(
            package(
                &source,
                &t.path().join("bundle"),
                manifest(bad, 0),
                current_state_schema()
            )
            .is_err(),
            "{bad:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn binary_symlink_rejected() {
    let t = tempfile::tempdir().unwrap();
    let b = fixture(t.path(), "0.1.0", 0);
    let p = b.join(manifest("0.1.0", 0).binary);
    fs::remove_file(&p).unwrap();
    std::os::unix::fs::symlink(t.path().join("source-0.1.0"), p).unwrap();
    assert!(verify(&b, options().current_state_schema).is_err());
}

#[cfg(unix)]
#[test]
fn install_noop_and_rollback() {
    let t = tempfile::tempdir().unwrap();
    let (h, bin) = site(t.path());
    let a = fixture(t.path(), "0.1.0", 0);
    let b = fixture(t.path(), "0.2.0", 0);
    install(&a, &h, &bin, options()).unwrap();
    install(&a, &h, &bin, options()).unwrap();
    install(&b, &h, &bin, options()).unwrap();
    use_version(&h, &bin, "0.1.0", options()).unwrap();
    assert_eq!(active(&h), PathBuf::from("releases/0.1.0"));
    // Quota requests exact 0755 executables whatever the umask.
    for path in [
        bin.join(PRODUCT),
        h.join("standalone/releases/0.1.0")
            .join(manifest("0.1.0", 0).binary),
        h.join("standalone/releases/0.2.0")
            .join(manifest("0.2.0", 0).binary),
    ] {
        assert_eq!(mode(&path), 0o755);
    }
    for path in [
        h.clone(),
        h.join("standalone"),
        h.join("standalone/releases"),
    ] {
        assert_eq!(mode(&path), 0o700);
    }
}

#[cfg(unix)]
#[test]
fn stateful_upgrade_and_rollback_keep_owner_state_intact() {
    let t = tempfile::tempdir().unwrap();
    let h = t.path().join("home");
    // The owner's pre-existing local state, outside `standalone/`. The home
    // itself is private (0700): the shared crate refuses to correct a looser
    // mode where the retired private code silently did.
    fs::create_dir_all(h.join("state/v1")).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&h, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(h.join("config.toml"), b"[storage]\nroot = \"/tmp/wt\"\n").unwrap();
    fs::write(h.join("state/v1/registry.json"), b"{\"entries\":[]}\n").unwrap();
    let (config, registry) = (
        fs::read(h.join("config.toml")).unwrap(),
        fs::read(h.join("state/v1/registry.json")).unwrap(),
    );
    let bin = t.path().join("bin");
    fs::create_dir(&bin).unwrap();
    install(
        &fixture(t.path(), "0.1.0", current_state_schema()),
        &h,
        &bin,
        options(),
    )
    .unwrap();
    install(
        &fixture(t.path(), "0.2.0", current_state_schema()),
        &h,
        &bin,
        options(),
    )
    .unwrap();
    use_version(&h, &bin, "0.1.0", options()).unwrap();
    assert_eq!(active(&h), PathBuf::from("releases/0.1.0"));
    assert_eq!(fs::read(h.join("config.toml")).unwrap(), config);
    assert_eq!(
        fs::read(h.join("state/v1/registry.json")).unwrap(),
        registry
    );
}

#[cfg(unix)]
#[test]
fn older_state_schema_cannot_run_over_newer_state() {
    let t = tempfile::tempdir().unwrap();
    let (h, bin) = site(t.path());
    install(
        &fixture(t.path(), "0.1.0", current_state_schema()),
        &h,
        &bin,
        options(),
    )
    .unwrap();
    assert!(install(&fixture(t.path(), "0.2.0", 0), &h, &bin, options()).is_err());
    assert!(use_version(&h, &bin, "0.2.0", options()).is_err());
    assert_eq!(active(&h), PathBuf::from("releases/0.1.0"));
}

#[cfg(unix)]
#[test]
fn unmanaged_launcher_preserved() {
    let t = tempfile::tempdir().unwrap();
    let b = fixture(t.path(), "0.1.0", 0);
    let bin = t.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join(PRODUCT), b"mine").unwrap();
    assert!(install(&b, &t.path().join("home"), &bin, options()).is_err());
    assert_eq!(fs::read(bin.join(PRODUCT)).unwrap(), b"mine");
}

#[cfg(unix)]
#[test]
fn bundle_for_another_target_or_product_refused() {
    let t = tempfile::tempdir().unwrap();
    let (h, bin) = site(t.path());
    let source = t.path().join("source");
    fs::write(&source, b"fixture").unwrap();
    // Verified for release tooling, but not this installation's target.
    package(
        &source,
        &t.path().join("bundle"),
        Manifest {
            target: "x86_64-unknown-linux-gnu".into(),
            binary: format!("{PRODUCT}-x86_64-unknown-linux-gnu"),
            ..manifest("0.1.0", 0)
        },
        current_state_schema(),
    )
    .unwrap();
    assert!(verify(&t.path().join("bundle"), current_state_schema()).is_ok());
    assert!(install(&t.path().join("bundle"), &h, &bin, options()).is_err());
    assert!(!h.exists());
}

#[cfg(unix)]
#[test]
fn legacy_layout_keeps_upgrading_and_rolling_back() {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
    // An installation laid out by the retired private `family-delivery` code:
    // 0700 layout, a 0644 `install.lock`, a release copied with fs::copy and
    // the same launcher text. The shared crate must still upgrade and roll it back.
    let t = tempfile::tempdir().unwrap();
    let (h, bin) = site(t.path());
    let bundle = fixture(t.path(), "0.1.0", current_state_schema());
    let base = h.join("standalone");
    for dir in [&h, &base, &base.join("releases")] {
        fs::create_dir(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let m: Manifest =
        serde_json::from_slice(&fs::read(bundle.join("release-manifest.json")).unwrap()).unwrap();
    let release = base.join("releases").join(&m.version);
    fs::create_dir(&release).unwrap();
    fs::copy(bundle.join(&m.binary), release.join(&m.binary)).unwrap();
    fs::copy(
        bundle.join("release-manifest.json"),
        release.join("release-manifest.json"),
    )
    .unwrap();
    fs::set_permissions(release.join(&m.binary), fs::Permissions::from_mode(0o755)).unwrap();
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o644)
        .open(base.join("install.lock"))
        .unwrap();
    // The umask no longer applies: a legacy 0644 lock.
    fs::set_permissions(base.join("install.lock"), fs::Permissions::from_mode(0o644)).unwrap();
    symlink(Path::new("releases").join(&m.version), base.join("current")).unwrap();
    let legacy_launcher = format!(
        "#!/bin/sh\n# {PRODUCT} managed launcher v1\nset -eu\nbase='{}'\nrelease=$(readlink \"$base/current\")\nexec \"$base/$release/{}\" \"$@\"\n",
        base.display(),
        m.binary
    );
    fs::write(bin.join(PRODUCT), &legacy_launcher).unwrap();
    fs::set_permissions(bin.join(PRODUCT), fs::Permissions::from_mode(0o755)).unwrap();

    // Upgrade over the legacy layout, then roll back to the legacy release.
    install(
        &fixture(t.path(), "0.2.0", current_state_schema()),
        &h,
        &bin,
        options(),
    )
    .unwrap();
    assert_eq!(active(&h), PathBuf::from("releases/0.2.0"));
    use_version(&h, &bin, "0.1.0", options()).unwrap();
    assert_eq!(active(&h), PathBuf::from("releases/0.1.0"));
    assert_eq!(
        fs::read_to_string(bin.join(PRODUCT)).unwrap(),
        legacy_launcher
    );
    assert_eq!(mode(&release.join(&m.binary)), 0o755);
    // A legacy lock keeps its inode and mode.
    assert_eq!(mode(&base.join("install.lock")), 0o644);
}

#[cfg(unix)]
#[test]
fn missing_lock_is_not_recreated_without_recovery_opt_in() {
    // Stricter than the retired private code: an absent lock in an existing
    // layout is an operator decision, never an implicit side effect.
    let t = tempfile::tempdir().unwrap();
    let (h, bin) = site(t.path());
    let a = fixture(t.path(), "0.1.0", 0);
    install(&a, &h, &bin, options()).unwrap();
    let lock = h.join("standalone/install.lock");
    // Pin the unlinked inode so its number cannot be reused by explicit recovery.
    let original = fs::File::open(&lock).unwrap();
    let before = original.metadata().unwrap();
    fs::remove_file(&lock).unwrap();
    assert!(install(&a, &h, &bin, options()).is_err());
    assert!(use_version(&h, &bin, "0.1.0", options()).is_err());
    assert!(!lock.exists());
    assert_eq!(active(&h), PathBuf::from("releases/0.1.0"));
    // Explicit recovery for this operation only.
    use std::os::unix::fs::MetadataExt;
    install(
        &a,
        &h,
        &bin,
        InstallOptions {
            recreate_missing_lock: true,
            ..options()
        },
    )
    .unwrap();
    let recovered = fs::symlink_metadata(&lock).unwrap();
    assert_ne!(recovered.ino(), before.ino());
    drop(original);
    assert_eq!(mode(&lock), 0o600);
    assert!(install(&a, &h, &bin, options()).is_ok());
}
