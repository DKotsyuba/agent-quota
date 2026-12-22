//! The narrowly supported Claude CLI invocation and its managed-policy checks.

use super::ledger::Store;
use crate::{
    collector::{self, HelperError},
    config::SourceConfig,
    credentials::{
        CREDENTIAL_REFRESH_CLEANUP_UNCONFIRMED, CREDENTIAL_REFRESH_POLICY_CACHE_UNKNOWN,
        CREDENTIAL_REFRESH_UNSUPPORTED_HOST, CREDENTIAL_UNAVAILABLE, ClaudeLogin,
    },
};
use std::{
    fs::{self, Metadata, OpenOptions},
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tokio::process::Command;

/// Oldest reviewed Claude Code release. Any later release, including a new major
/// version, qualifies through the exact version shape and the help probe.
const MINIMUM_VERSION: (u32, u32, u32) = (2, 1, 322);
/// Suffix of the official `claude --version` line.
const VERSION_SUFFIX: &str = " (Claude Code)";
/// Deadline for each qualification probe (`--version`, then `--help`).
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const VERSION_BYTES: usize = 128;
/// Help output ceiling. [`collector::run_helper`] drains stdout while the CLI runs,
/// so help up to this ceiling qualifies regardless of the pipe's actual capacity
/// (64 KiB by default, a few KiB once the user's pipe-buffer allowance is
/// exhausted). Larger help is refused as soon as it crosses the ceiling.
const HELP_BYTES: usize = 48 * 1024;
/// Deepest indentation, in bytes, of a help line that can be an option entry.
/// Wrapped description lines align under the description column, which lies past
/// the longest option term (`--no-session-persistence` alone is 24 bytes).
const MAX_ENTRY_INDENT: usize = 8;
/// Option names used by [`cli_arguments`]; each must be listed by `claude --help`.
pub(super) const REQUIRED_OPTIONS: [&str; 10] = [
    "-p",
    "--model",
    "--tools",
    "--strict-mcp-config",
    "--mcp-config",
    "--no-session-persistence",
    "--disable-slash-commands",
    "--setting-sources",
    "--settings",
    "--system-prompt",
];
const SETTINGS: &str = r#"{"disableAllHooks":true,"disableClaudeAiConnectors":true}"#;
const EMPTY_MCP: &str = r#"{"mcpServers":{}}"#;
const PROMPT: &str = "Reply with OK.";

const MAX_POLICY_CACHE_BYTES: u64 = 4 * 1024;

const MANAGED_ROOT: &str = "/etc/claude-code";

/// Fixed print-mode flags. Managed policy must already be excluded by the host check.
pub(super) fn cli_arguments() -> [&'static str; 18] {
    [
        "-p",
        "--model",
        "haiku",
        "--tools",
        "",
        "--strict-mcp-config",
        "--mcp-config",
        EMPTY_MCP,
        "--no-session-persistence",
        "--disable-slash-commands",
        "--setting-sources",
        "",
        "--settings",
        SETTINGS,
        "--system-prompt",
        PROMPT,
        "--",
        PROMPT,
    ]
}

/// Fixed OS policy locations and the credential owner's home.
pub(super) struct Host {
    pub(super) home: PathBuf,
    pub(super) managed: PathBuf,
    pub(super) ancestry_root: PathBuf,
    pub(super) unsupported: bool,
}

impl Host {
    /// Uses platform paths; no environment variable can redirect the policy check.
    pub(super) fn current() -> Self {
        #[cfg(target_os = "linux")]
        let unsupported = fs::read_to_string("/proc/sys/kernel/osrelease")
            .map_or(true, |release| {
                release.to_ascii_lowercase().contains("microsoft")
            });
        #[cfg(target_os = "macos")]
        let unsupported = true;
        Self {
            home: std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default(),
            managed: PathBuf::from(MANAGED_ROOT),
            ancestry_root: PathBuf::from("/"),
            unsupported,
        }
    }

    /// Refuses managed input outside the reviewed CLI's benign remote-settings subset.
    fn check(&self, login: &ClaudeLogin, store: &Store) -> Result<(), &'static str> {
        if self.unsupported || !self.home.is_absolute() {
            return Err(CREDENTIAL_REFRESH_UNSUPPORTED_HOST);
        }
        self.check_store_path(&login.directory)?;
        // An active Anthropic profile can take precedence over the subscription.
        require_absent(&self.home.join(".config/anthropic"))?;
        store
            .verify_credential_file()
            .map_err(|_| CREDENTIAL_REFRESH_UNSUPPORTED_HOST)?;
        for name in [
            "managed-settings.json",
            "managed-settings.d",
            "managed-mcp.json",
            "CLAUDE.md",
        ] {
            require_absent(&self.managed.join(name))?;
        }
        // Check both locations of Claude's cached remote settings. The reviewed CLI
        // handles policy-limits.json and its sidecars separately from managed settings.
        for path in [&login.directory, &self.home.join(".claude")] {
            self.check_remote_settings(path)?;
        }
        store
            .verify_path(&login.directory)
            .map_err(|_| CREDENTIAL_REFRESH_UNSUPPORTED_HOST)
    }

    /// Allows an absent cache or a small safe cache with only known benign settings.
    fn check_remote_settings(&self, directory: &Path) -> Result<(), &'static str> {
        let refused = CREDENTIAL_REFRESH_POLICY_CACHE_UNKNOWN;
        match trusted_ancestry(directory, &self.ancestry_root) {
            Ok(()) => (),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(refused),
        }
        let path = directory.join("remote-settings.json");
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(refused),
        };
        // SAFETY: geteuid has no arguments or memory effects.
        let owner = unsafe { libc::geteuid() };
        if !safe_cache_file(&metadata, owner) {
            return Err(refused);
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| refused)?;
        if !safe_cache_file(&file.metadata().map_err(|_| refused)?, owner) {
            return Err(refused);
        }
        let mut bytes = Vec::new();
        file.take(MAX_POLICY_CACHE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| refused)?;
        if bytes.len() as u64 > MAX_POLICY_CACHE_BYTES
            || !bytes.trim_ascii_start().starts_with(b"{")
        {
            return Err(refused);
        }
        serde_json::from_slice::<RemoteSettings>(&bytes)
            .map(|_| ())
            .map_err(|_| refused)
    }

    /// Checks every CLI-facing path component before canonicalization can hide a symlink.
    pub(super) fn check_store_path(&self, path: &Path) -> Result<(), &'static str> {
        trusted_ancestry(path, &self.ancestry_root).map_err(|error| match error.kind() {
            ErrorKind::NotFound => CREDENTIAL_UNAVAILABLE,
            _ => CREDENTIAL_REFRESH_UNSUPPORTED_HOST,
        })
    }

    /// Validates the host and prepares the command without spawning any process.
    pub(super) fn prepare<'a>(
        &'a self,
        source: &SourceConfig,
        login: &'a ClaudeLogin,
        store: &Store,
        home: &'a Path,
    ) -> Result<Cli<'a>, &'static str> {
        self.check(login, store)?;
        let path = source
            .harness
            .binary
            .canonicalize()
            .map_err(|_| CREDENTIAL_REFRESH_UNSUPPORTED_HOST)?;
        let identity = executable_identity(&path)?;
        let temp = collector::temp_dir(home).map_err(|_| CREDENTIAL_REFRESH_UNSUPPORTED_HOST)?;
        Ok(Cli {
            path,
            identity,
            host: self,
            login,
            home,
            temp,
        })
    }
}

/// The only accepted setting controls unsolicited channel messages on explicitly
/// enabled MCP channels. The renewal invocation enables no channels or MCP servers.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoteSettings {
    #[serde(default, rename = "channelsEnabled")]
    _channels_enabled: bool,
}

/// Checks the cache's file type, ownership, permissions, link count and size.
fn safe_cache_file(metadata: &Metadata, owner: u32) -> bool {
    metadata.is_file()
        && metadata.uid() == owner
        && metadata.mode() & 0o022 == 0
        && metadata.nlink() == 1
        && metadata.len() <= MAX_POLICY_CACHE_BYTES
}

/// A verified absence is the only allowed result at a policy filename.
fn require_absent(path: &Path) -> Result<(), &'static str> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        _ => Err(CREDENTIAL_REFRESH_UNSUPPORTED_HOST),
    }
}

/// Walks outward from the trusted root without following symlink components.
fn trusted_ancestry(path: &Path, root: &Path) -> std::io::Result<()> {
    let denied = ErrorKind::PermissionDenied;
    let suffix = path.strip_prefix(root).map_err(|_| denied)?;
    // SAFETY: geteuid has no arguments or memory effects.
    let owner = unsafe { libc::geteuid() };
    let check = |path: &Path| {
        let metadata = path.symlink_metadata()?;
        if !metadata.is_dir()
            || (metadata.uid() != 0 && metadata.uid() != owner)
            || metadata.mode() & 0o022 != 0
        {
            return Err(denied.into());
        }
        Ok::<(), std::io::Error>(())
    };
    let mut current = root.to_owned();
    check(&current)?;
    for component in suffix.components() {
        let Component::Normal(name) = component else {
            return Err(denied.into());
        };
        current.push(name);
        check(&current)?;
    }
    Ok(())
}

/// Stable device/inode of the canonical executable used for every CLI invocation.
fn executable_identity(path: &Path) -> Result<(u64, u64), &'static str> {
    let meta = path
        .symlink_metadata()
        .map_err(|_| CREDENTIAL_REFRESH_UNSUPPORTED_HOST)?;
    if !meta.is_file() {
        return Err(CREDENTIAL_REFRESH_UNSUPPORTED_HOST);
    }
    Ok((meta.dev(), meta.ino()))
}

/// Accepts exactly `MAJOR.MINOR.PATCH (Claude Code)` for [`MINIMUM_VERSION`] or later.
///
/// Components are plain decimal `u32` values without signs or leading zeros. Later
/// major versions qualify here; the help probe checks their options. Older
/// releases, suffixes, extra lines and other text are refused.
fn supported_version(output: &[u8]) -> bool {
    let Some(number) = std::str::from_utf8(output.trim_ascii())
        .ok()
        .and_then(|line| line.strip_suffix(VERSION_SUFFIX))
    else {
        return false;
    };
    let mut parts = number.split('.').map(|part| {
        let decimal = !part.is_empty()
            && part.bytes().all(|byte| byte.is_ascii_digit())
            && (part == "0" || !part.starts_with('0'));
        if decimal {
            part.parse::<u32>().ok()
        } else {
            None
        }
    });
    let (Some(Some(major)), Some(Some(minor)), Some(Some(patch)), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    (major, minor, patch) >= MINIMUM_VERSION
}

/// Checks that the help text lists every name in [`REQUIRED_OPTIONS`] as an option.
///
/// Only option entries count: a line starting with `-` after at most
/// [`MAX_ENTRY_INDENT`] bytes of indentation. See [`entry_names`] for the names an
/// entry declares. Names are compared exactly, so prefixes, extensions and mentions
/// in descriptions, including wrapped description lines, do not match.
fn lists_required_options(output: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(output) else {
        return false;
    };
    let listed: std::collections::BTreeSet<&str> = text
        .lines()
        .filter_map(|line| {
            let entry = line.trim_start();
            (line.len() - entry.len() <= MAX_ENTRY_INDENT && entry.starts_with('-'))
                .then_some(entry)
        })
        .flat_map(entry_names)
        .collect();
    REQUIRED_OPTIONS.iter().all(|name| listed.contains(name))
}

/// Returns the option names declared at the start of one help entry.
///
/// The entry's first word is its initial declaration; a trailing comma continues
/// the list with one more alias word, as in `-p, --print`. Each name must start
/// with `-`. A word's names end at its first `=`, before any comma splitting, and
/// that word always ends the list: the value (even one containing or ending in
/// commas) declares nothing and no later word is read as another alias. Otherwise
/// the list ends at the first word without a trailing comma or the first word that
/// is not an option, so argument placeholders and descriptions, even ones with
/// commas, declare nothing.
fn entry_names(entry: &str) -> Vec<&str> {
    let mut names = Vec::new();
    for word in entry.split_ascii_whitespace() {
        let (declared, continues) = match word.split_once('=') {
            Some((declared, _)) => (declared, false),
            None => word.strip_suffix(',').map_or((word, false), |w| (w, true)),
        };
        for name in declared.split(',') {
            if !name.starts_with('-') {
                return names;
            }
            names.push(name);
        }
        if !continues {
            break;
        }
    }
    names
}

/// Command allowlist for the probes and the print turn. Clearing the whole environment
/// drops collector grants, auth overrides, provider routing, proxies and loader
/// injection variables.
fn command(binary: &Path, os_home: &Path, work: &Path, temp: &Path) -> Command {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .current_dir(work)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", os_home)
        .env("TMPDIR", temp)
        .env("LANG", "C")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL", "1")
        .env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1")
        .env("ENABLE_CLAUDEAI_MCP_SERVERS", "false");
    command
}

/// Verified CLI and the exact environment needed for one OAuth-enabled run.
pub(super) struct Cli<'a> {
    path: PathBuf,
    identity: (u64, u64),
    host: &'a Host,
    login: &'a ClaudeLogin,
    home: &'a Path,
    temp: PathBuf,
}

impl Cli<'_> {
    /// Checks CLI compatibility with two bounded probes that use a synthetic home.
    ///
    /// The official version line must name release 2.1.322 or later, and `--help` must
    /// list every option used by the print turn. Either probe's output stays private.
    /// An incompatible CLI or failed probe returns `credential_refresh_unsupported_host`,
    /// and unconfirmed probe cleanup returns `credential_refresh_cleanup_unconfirmed`.
    pub(super) async fn qualify(&self) -> Result<(), &'static str> {
        if !supported_version(&self.probe("--version", VERSION_BYTES).await?) {
            return Err(CREDENTIAL_REFRESH_UNSUPPORTED_HOST);
        }
        if !lists_required_options(&self.probe("--help", HELP_BYTES).await?) {
            return Err(CREDENTIAL_REFRESH_UNSUPPORTED_HOST);
        }
        Ok(())
    }

    /// Runs the CLI with one informational option in the isolated probe environment.
    ///
    /// Returns at most `limit` stdout bytes after a successful exit and confirmed
    /// process-group cleanup within [`VERSION_TIMEOUT`].
    async fn probe(&self, option: &str, limit: usize) -> Result<Vec<u8>, &'static str> {
        let mut command = command(&self.path, &self.temp, &self.temp, &self.temp);
        command.arg(option);
        collector::run_helper(command, VERSION_TIMEOUT, Some(limit))
            .await
            .map_err(|error| match error {
                HelperError::CleanupUnconfirmed => CREDENTIAL_REFRESH_CLEANUP_UNCONFIRMED,
                HelperError::Failed => CREDENTIAL_REFRESH_UNSUPPORTED_HOST,
            })
    }

    /// Rechecks the trusted store and qualified executable immediately before staging the turn.
    ///
    /// A cache can still change before Claude opens it. The previous absence check
    /// had the same window. We accept this race with the login owner or root as
    /// trusted writers. The checked paths give other unprivileged UIDs no write access.
    pub(super) fn print_command(&self, store: &Store) -> Result<Command, &'static str> {
        self.host.check(self.login, store)?;
        if executable_identity(&self.path)? != self.identity {
            return Err(CREDENTIAL_REFRESH_UNSUPPORTED_HOST);
        }
        if !self.login.state()?.personal_subscription {
            return Err(CREDENTIAL_REFRESH_UNSUPPORTED_HOST);
        }
        let mut command = command(&self.path, &self.host.home, self.home, &self.temp);
        command
            .args(cli_arguments())
            .env("CLAUDE_CONFIG_DIR", store.path());
        Ok(command)
    }
}
