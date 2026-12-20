//! Container-runtime discovery and the in-memory build/run plan.
//!
//! Everything here is pure and side-effect-free except [`which`] / [`detect_runtime`],
//! which only read `$PATH`. The actual process spawning lives in `main.rs`, which
//! keeps this module easy to unit-test without a container runtime installed.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::{Harness, MemoryLimit};

/// A located container runtime executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runtime {
  pub name: String,
  pub path: PathBuf,
}

/// Candidate runtimes scsh auto-detects, in order. Apple's `container` is preferred on macOS,
/// with Docker and Podman as automatic fallbacks. Off macOS, Docker is primary and Podman is
/// the fallback. An explicit `SCSH_RUNTIME` still overrides this order (see [`detect_runtime`]).
pub fn runtime_candidates(is_macos: bool) -> &'static [&'static str] {
  if is_macos {
    &["container", "docker", "podman"]
  } else {
    &["docker", "podman"]
  }
}

/// Find the first available runtime for the current OS. If `SCSH_RUNTIME` is set
/// (and non-empty), it overrides detection — scsh uses exactly that runtime when
/// it is on `PATH`. This is handy when the auto-picked runtime can't bind-mount
/// the clone (e.g. snap-packaged Docker is confined away from `/tmp`, so a
/// `SCSH_RUNTIME=podman` override is needed there).
pub fn detect_runtime() -> Option<Runtime> {
  if let Some(name) = std::env::var_os("SCSH_RUNTIME") {
    let name = name.to_string_lossy().into_owned();
    if !name.is_empty() {
      return which(&name).map(|path| Runtime { name, path });
    }
  }
  let path = std::env::var_os("PATH").unwrap_or_default();
  detect_runtime_in(cfg!(target_os = "macos"), &path)
}

/// Testable core of [`detect_runtime`]: search `path` for the OS's candidates.
///
/// Auto-detection additionally avoids a **snap-packaged Docker**: it is
/// AppArmor-confined away from the system temp dir, so it can't bind-mount the
/// per-run clone (the container would see an empty `/home/agent` and the skill's
/// opencode would crash with `EACCES`). When the preferred runtime is a snap
/// Docker *and* another runtime is available, scsh picks the other one instead.
/// An explicit `SCSH_RUNTIME` still forces any choice (see [`detect_runtime`]).
pub fn detect_runtime_in(is_macos: bool, path: &OsStr) -> Option<Runtime> {
  let found: Vec<Runtime> = runtime_candidates(is_macos)
    .iter()
    .filter_map(|&name| which_in(name, path).map(|p| Runtime { name: name.to_string(), path: p }))
    .collect();
  let snap_docker_first = matches!(found.first(), Some(r) if r.name == "docker" && is_snap_confined(&r.path));
  if snap_docker_first {
    if let Some(other) = found.iter().find(|r| r.name != "docker") {
      return Some(other.clone());
    }
  }
  found.into_iter().next()
}

/// Whether an executable path is inside a snap mount (e.g. `/snap/bin/docker`).
/// Snap-packaged Docker can't reach the system temp dir, which is where scsh
/// puts each run's clone, so the container sees nothing mounted.
pub fn is_snap_confined(path: &Path) -> bool {
  path.to_string_lossy().contains("/snap/")
}

/// Resolve an executable on `$PATH` (like the `which` command).
/// Container runtimes INSTALLED on this host, in preference order — what the browser's
/// Setup tab offers. Apple `container` is suggested only on macOS (on Linux it never
/// appears); docker and podman appear wherever installed.
/// Default ceiling on agent containers running at once. A wide fleet (a 20-route review)
/// otherwise cold-starts every container in the same instant and overwhelms the container
/// runtime — many produce no output inside the startup watchdog and fail as `startup_stalled`.
/// Override with `SCSH_MAX_PARALLEL_RUNS`.
///
/// The ceiling is enforced by the session browser daemon across EVERY job on the machine
/// (the daemon reads the variable when it starts). A run without a daemon bounds itself
/// with the same number through [`LaunchLimiter`].
pub const DEFAULT_MAX_PARALLEL_RUNS: usize = 12;

/// How many agent-step containers may run at once, from `SCSH_MAX_PARALLEL_RUNS` (clamped to at
/// least 1) or [`DEFAULT_MAX_PARALLEL_RUNS`].
pub fn max_parallel_runs() -> usize {
  std::env::var("SCSH_MAX_PARALLEL_RUNS")
    .ok()
    .and_then(|v| v.trim().parse::<usize>().ok())
    .map(|n| n.max(1))
    .unwrap_or(DEFAULT_MAX_PARALLEL_RUNS)
}

pub const DEFAULT_RUN_DIR_ROOT: &str = "/tmp";

/// Host filesystem for per-skill clones. Keep this setting identical for the runner and daemon.
pub fn run_dir_root() -> Result<PathBuf, String> {
  let configured = std::env::var_os("SCSH_RUN_DIR_ROOT");
  resolve_run_dir_root(configured.as_deref().map(Path::new))
}

fn resolve_run_dir_root(configured: Option<&Path>) -> Result<PathBuf, String> {
  let path = configured.unwrap_or_else(|| Path::new(DEFAULT_RUN_DIR_ROOT));
  if !path.is_absolute() {
    return Err("SCSH_RUN_DIR_ROOT must be an absolute path".into());
  }
  let root = path.canonicalize().map_err(|e| format!("cannot open scsh run directory root {}: {e}", path.display()))?;
  if !root.is_dir() || root.parent().is_none() {
    return Err(format!("scsh run directory root must be a dedicated directory: {}", root.display()));
  }
  Ok(root)
}

/// Only a direct child of the configured root or legacy system scratch can be finalized.
pub fn valid_run_dir_path(path: &Path) -> bool {
  valid_run_dir_path_in(path, run_dir_root().ok().as_deref())
}

fn valid_run_dir_path_in(path: &Path, root: Option<&Path>) -> bool {
  let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false };
  let Some(parent) = path.parent().and_then(|p| p.canonicalize().ok()) else { return false };
  path.is_absolute()
    && is_scsh_run_dir_name(name)
    && (root == Some(parent.as_path()) || resolve_run_dir_root(None).is_ok_and(|legacy| legacy == parent))
}

/// A counting semaphore (std only) that bounds how many launches run concurrently within one
/// run. It is the fallback for a run with no daemon to grant machine-wide slots (see
/// `daemon::acquire_launch_permit`): every wave thread is spawned at once, but only
/// [`max_parallel_runs`] hold a permit and run; the rest block in [`Self::acquire`] until one
/// finishes, so containers cold-start in bounded batches instead of all together.
/// Independent fan-out only — a permit is held for a step's whole run, which never deadlocks
/// when the steps sharing a limiter do not depend on each other.
pub struct LaunchLimiter {
  available: std::sync::Mutex<usize>,
  released: std::sync::Condvar,
}

impl LaunchLimiter {
  pub fn new(limit: usize) -> Self {
    Self { available: std::sync::Mutex::new(limit.max(1)), released: std::sync::Condvar::new() }
  }

  /// Block until a permit is free, take it, and return a guard that releases it on drop.
  pub fn acquire(&self) -> LaunchPermit<'_> {
    let mut available = self.available.lock().unwrap_or_else(|e| e.into_inner());
    while *available == 0 {
      available = self.released.wait(available).unwrap_or_else(|e| e.into_inner());
    }
    *available -= 1;
    LaunchPermit { limiter: self }
  }
}

/// RAII permit from [`LaunchLimiter::acquire`]; returns its slot to the limiter when dropped.
pub struct LaunchPermit<'a> {
  limiter: &'a LaunchLimiter,
}

impl Drop for LaunchPermit<'_> {
  fn drop(&mut self) {
    let mut available = self.limiter.available.lock().unwrap_or_else(|e| e.into_inner());
    *available += 1;
    self.limiter.released.notify_one();
  }
}

pub fn available_runtimes() -> Vec<&'static str> {
  let mut out = Vec::new();
  if cfg!(target_os = "macos") && which("container").is_some() {
    out.push("container");
  }
  if which("docker").is_some() {
    out.push("docker");
  }
  if which("podman").is_some() {
    out.push("podman");
  }
  out
}

pub fn which(cmd: &str) -> Option<PathBuf> {
  let path = std::env::var_os("PATH")?;
  which_in(cmd, &path)
}

/// Testable core of [`which`]: search the given `path` value.
pub fn which_in(cmd: &str, path: &OsStr) -> Option<PathBuf> {
  if cmd.contains('/') {
    let p = PathBuf::from(cmd);
    return is_executable(&p).then_some(p);
  }
  for dir in std::env::split_paths(path) {
    if dir.as_os_str().is_empty() {
      continue;
    }
    let candidate = dir.join(cmd);
    if is_executable(&candidate) {
      return Some(candidate);
    }
  }
  None
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
  use std::os::unix::fs::PermissionsExt;
  match std::fs::metadata(p) {
    Ok(m) => m.is_file() && (m.permissions().mode() & 0o111 != 0),
    Err(_) => false,
  }
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
  std::fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

/// Tag for the shared base image (`scsh-base` Dockerfile stage).
pub const BASE_IMAGE_TAG: &str = "scsh-base:latest";

/// Dockerfile `--target` for the shared base image.
pub const BASE_IMAGE_TARGET: &str = "scsh-base";

/// Fingerprint for [`BASE_IMAGE_TAG`] (toolchain layer only; harness stages excluded).
pub fn base_image_fingerprint(dockerfile: &str, uid: u32, gid: u32, tz: &str) -> String {
  image_build_fingerprint(dockerfile, BASE_IMAGE_TARGET, uid, gid, tz)
}

/// The tag of the harness-specific image scsh builds.
pub fn image_tag(harness: Harness) -> String {
  match harness {
    Harness::Opencode => "scsh-opencode:latest".to_string(),
    Harness::Claude | Harness::ClaudeHeadless => "scsh-claude:latest".to_string(),
    Harness::Codex | Harness::CodexHeadless => "scsh-codex:latest".to_string(),
    Harness::Grok => "scsh-grok:latest".to_string(),
    Harness::Cursor => "scsh-cursor:latest".to_string(),
    Harness::Cline | Harness::ClineHeadless => "scsh-cline:latest".to_string(),
  }
}

/// The Dockerfile build `--target` for a harness image.
pub fn image_target(harness: Harness) -> &'static str {
  match harness {
    Harness::Opencode => "scsh-opencode",
    Harness::Claude | Harness::ClaudeHeadless => "scsh-claude",
    Harness::Codex | Harness::CodexHeadless => "scsh-codex",
    Harness::Grok => "scsh-grok",
    Harness::Cursor => "scsh-cursor",
    Harness::Cline | Harness::ClineHeadless => "scsh-cline",
  }
}

/// Run-dir-relative path where scsh copies forwarded Claude auth before a run (gitignored
/// `tmp/`). The image sets `CLAUDE_CONFIG_DIR` to this tree's `.claude` dir, so the config
/// rides along with the repo mount and stays writable — no bind mounts, same pattern as
/// codex/grok/cursor. (Single-file bind mounts are read-only under Apple containers, and
/// Claude Code's interactive TUI re-runs onboarding when it cannot write its state json.)
pub const CLAUDE_AUTH_REL: &str = "tmp/.claude-auth";

/// The image's `CLAUDE_CONFIG_DIR` (see `src/Dockerfile`) — the in-container path of the
/// forwarded config dir, needed when a config value must name a path the CONTAINER sees.
pub fn claude_config_dir_in_container() -> String {
  format!("{AGENT_REPO}/{CLAUDE_AUTH_REL}/.claude")
}

/// Run-dir-relative opencode auth dir (`$XDG_DATA_HOME/opencode` in the image). scsh copies the
/// host's `~/.local/share/opencode/auth.json` into the run clone here (riding the repo mount),
/// required for third-party opencode providers (e.g. Nebius GLM) that authenticate via the host
/// login rather than a built-in model route.
pub const OPENCODE_DATA_REL: &str = "tmp/.xdg-data/opencode";

/// Run-dir-relative opencode config dir (`$XDG_CONFIG_HOME/opencode` in the image). Custom
/// providers (e.g. Nebius GLM) are declared here; auth.json alone is not enough. scsh copies the
/// host config into each run clone here so it rides the repo mount (no separate bind mounts).
pub const OPENCODE_CONFIG_REL: &str = "tmp/.config/opencode";

/// Run-dir-relative GitHub CLI config. The image's `XDG_CONFIG_HOME` points at `tmp/.config`,
/// so a copied `hosts.yml` is discovered by `gh` without another bind mount.
pub const GH_CONFIG_REL: &str = "tmp/.config/gh";

/// GitHub CLI token variables accepted by `gh`, in precedence order.
pub const GH_TOKEN_ENVS: [&str; 2] = ["GH_TOKEN", "GITHUB_TOKEN"];

/// Host `gh auth login` configuration: `$GH_CONFIG_DIR/hosts.yml`, then
/// `$XDG_CONFIG_HOME/gh/hosts.yml`, then `~/.config/gh/hosts.yml`.
pub fn gh_hosts_file_on_host() -> Option<PathBuf> {
  let candidate = if let Some(dir) = std::env::var_os("GH_CONFIG_DIR").filter(|d| !d.is_empty()) {
    PathBuf::from(dir).join("hosts.yml")
  } else if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()) {
    PathBuf::from(dir).join("gh/hosts.yml")
  } else {
    PathBuf::from(std::env::var_os("HOME")?).join(".config/gh/hosts.yml")
  };
  candidate.is_file().then_some(candidate)
}

/// Host env var for long-lived Claude OAuth (`claude setup-token`).
pub const CLAUDE_OAUTH_TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";

/// Run-dir-relative Codex home. The image sets `CODEX_HOME` to [`AGENT_REPO`]`/`this, so
/// forwarding host credentials is just copying `auth.json`/`config.toml` here — the tree is
/// under the gitignored `tmp/`, which is visible in-container in BOTH repo mount modes.
/// Codex's own per-run session/log data lands here too (readable on the host afterwards).
pub const CODEX_FORWARD_REL: &str = "tmp/.codex";

/// Host env var for API-key Codex auth (works headless; ChatGPT-plan auth uses auth.json).
pub const OPENAI_API_KEY_ENV: &str = "OPENAI_API_KEY";

/// The host's Codex home: `$CODEX_HOME` or `~/.codex`.
pub fn codex_home_on_host() -> Option<PathBuf> {
  if let Some(dir) = std::env::var_os("CODEX_HOME").filter(|d| !d.is_empty()) {
    return Some(PathBuf::from(dir));
  }
  std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex"))
}

/// Host `auth.json` written by `codex login` (ChatGPT plan or API-key login).
pub fn codex_auth_file_on_host() -> Option<PathBuf> {
  codex_home_on_host().map(|d| d.join("auth.json")).filter(|p| p.is_file())
}

/// Whether the host has credentials codex containers can use: `auth.json` or `OPENAI_API_KEY`.
pub fn codex_container_auth_ready() -> bool {
  codex_auth_file_on_host().is_some() || std::env::var(OPENAI_API_KEY_ENV).map(|v| !v.is_empty()).unwrap_or(false)
}

/// Run-dir-relative Grok home (same pattern as codex): the image sets `GROK_HOME` to
/// [`AGENT_REPO`]`/`this, so forwarding host credentials is just copying files here.
pub const GROK_FORWARD_REL: &str = "tmp/.grok";

/// Run-dir-relative Cline home. The image is pointed at this tree with `--config` and
/// `--data-dir`, so the API key and the session that carries token usage ride the repo mount.
pub const CLINE_FORWARD_REL: &str = "tmp/.cline";

/// Host env var for a Cline API key (`cline.bot`). Also read from `~/.cline` and `~/.env`.
pub const CLINE_API_KEY_ENV: &str = "CLINE_API_KEY";

/// Grok's feature switch for its `ask_user_question` tool, set to `false` in every container.
pub const GROK_ASK_USER_QUESTION_ENV: &str = "GROK_ASK_USER_QUESTION";

/// Host env var for API-key Grok auth (xAI API key from console.x.ai; works headless).
pub const XAI_API_KEY_ENV: &str = "XAI_API_KEY";

/// The host's Grok home: `$GROK_HOME` or `~/.grok`.
pub fn grok_home_on_host() -> Option<PathBuf> {
  if let Some(dir) = std::env::var_os("GROK_HOME").filter(|d| !d.is_empty()) {
    return Some(PathBuf::from(dir));
  }
  std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".grok"))
}

/// Host `auth.json` written by `grok login` (browser OIDC or device code).
pub fn grok_auth_file_on_host() -> Option<PathBuf> {
  grok_home_on_host().map(|d| d.join("auth.json")).filter(|p| p.is_file())
}

/// Whether the host has credentials grok containers can use: `auth.json` or `XAI_API_KEY`.
pub fn grok_container_auth_ready() -> bool {
  grok_auth_file_on_host().is_some() || std::env::var(XAI_API_KEY_ENV).map(|v| !v.is_empty()).unwrap_or(false)
}

/// Host `providers.json` written by `cline auth`.
pub fn cline_providers_file_on_host() -> Option<PathBuf> {
  let home = std::env::var_os("HOME")?;
  let path = PathBuf::from(home).join(".cline/data/settings/providers.json");
  path.is_file().then_some(path)
}

/// Cline API key, never logged. Order: `CLINE_API_KEY`, then `~/.cline` providers.json,
/// then a `CLINE_API_KEY=` line in `~/.env`.
pub fn cline_api_key() -> Option<String> {
  if let Ok(key) = std::env::var(CLINE_API_KEY_ENV) {
    let key = key.trim().trim_matches('"').trim_matches('\'').to_string();
    if !key.is_empty() {
      return Some(key);
    }
  }
  if let Some(key) = cline_providers_file_on_host()
    .and_then(|path| cline_key_in_providers(&std::fs::read_to_string(path).unwrap_or_default()))
  {
    return Some(key);
  }
  let home = std::env::var_os("HOME")?;
  let text = std::fs::read_to_string(PathBuf::from(home).join(".env")).ok()?;
  cline_key_in_dotenv(&text)
}

fn cline_key_in_providers(text: &str) -> Option<String> {
  let crate::json::Value::Object(root) = crate::json::parse(text).ok()? else {
    return None;
  };
  let providers = get_json_obj(&root, "providers")?;
  let cline = get_json_obj(providers, "cline")?;
  let settings = get_json_obj(cline, "settings")?;
  match settings.iter().find(|(k, _)| k == "apiKey").map(|(_, v)| v) {
    Some(crate::json::Value::String(key)) if !key.is_empty() => Some(key.clone()),
    _ => None,
  }
}

fn cline_key_in_dotenv(text: &str) -> Option<String> {
  for line in text.lines() {
    let line = line.trim();
    let line = line.strip_prefix("export ").unwrap_or(line);
    let Some(rest) = line.strip_prefix("CLINE_API_KEY=") else { continue };
    let key = rest.trim().trim_matches('"').trim_matches('\'').to_string();
    if !key.is_empty() {
      return Some(key);
    }
  }
  None
}

fn get_json_obj<'a>(obj: &'a [(String, crate::json::Value)], key: &str) -> Option<&'a [(String, crate::json::Value)]> {
  match obj.iter().find(|(k, _)| k == key).map(|(_, v)| v) {
    Some(crate::json::Value::Object(fields)) => Some(fields),
    _ => None,
  }
}

/// Whether grok's stored OAuth login has lapsed: `~/.grok/auth.json` carries an `expires_at`
/// ISO-8601 timestamp, and once that instant is behind us the interactive Build TUI stops
/// trusting the session and demands a fresh browser sign-in (headless `grok -p` silently
/// refreshes, so it doesn't hit this). When true, the run skips grok with a "sign in on the
/// host" message rather than hanging on the un-clickable browser-auth screen in the container.
/// Best-effort: an unreadable/parse-less file returns `false` (don't block on uncertainty).
pub fn grok_auth_expired() -> bool {
  let Some(path) = grok_auth_file_on_host() else { return false };
  let Ok(text) = std::fs::read_to_string(&path) else { return false };
  let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
  grok_expires_at_lapsed(&text, now)
}

/// Pure comparison for [`grok_auth_expired`]: pull the value after the first
/// `"expires_at"` key — a quoted ISO timestamp like "2026-07-03T22:28:34.057655Z" — and
/// compare the FULL instant to `now`, both as UTC digit strings. A date-granular
/// comparison left a token that expires later today looking valid all day (Setup showed
/// green while grok containers hung on the browser-auth screen). A date-only value
/// (rare, older files) still lapses only once its day is over.
pub(crate) fn grok_expires_at_lapsed(auth_json: &str, now: u64) -> bool {
  let Some(after_key) = auth_json.split("\"expires_at\"").nth(1) else { return false };
  let Some((_, value)) = after_key.split_once(':') else { return false };
  let iso: String = value.trim().trim_start_matches('"').chars().take(19).collect(); // "2026-07-03T22:28:34"
  let expires: String = iso.chars().filter(|c| c.is_ascii_digit()).collect();
  let today: String = format_utc_timestamp(now).chars().filter(|c| c.is_ascii_digit()).collect(); // "20260716130145"
  match expires.len() {
    14 => expires.as_str() < today.as_str(),
    8 => expires.as_str() < &today[..8],
    _ => false,
  }
}

/// Run-dir-relative Cursor config dir (`CURSOR_CONFIG_DIR` inside the container).
pub const CURSOR_FORWARD_REL: &str = "tmp/.cursor";

/// Absolute Cursor config dir the container process sees.
pub fn cursor_config_dir_in_container() -> String {
  format!("{AGENT_REPO}/{CURSOR_FORWARD_REL}")
}

/// Run-dir-relative Linux auth dir (`$XDG_CONFIG_HOME/cursor/auth.json` in the container).
pub const CURSOR_AUTH_FORWARD_REL: &str = "tmp/.config/cursor";

/// Host env var for API-key Cursor auth (Cursor Dashboard → API Keys; works headless).
pub const CURSOR_API_KEY_ENV: &str = "CURSOR_API_KEY";

/// The host env vars that carry a harness login into containers. A daemon keeps the values
/// it started with, so browser jobs miss a token exported or changed after that.
pub const CREDENTIAL_ENVS: [&str; 5] =
  [CLAUDE_OAUTH_TOKEN_ENV, OPENAI_API_KEY_ENV, XAI_API_KEY_ENV, CURSOR_API_KEY_ENV, CLINE_API_KEY_ENV];

/// A short fingerprint of a credential value, for telling two values apart without showing
/// either: 12 hex digits of a SHA-256 over an scsh-specific prefix and the value.
pub fn credential_fingerprint(value: &str) -> String {
  let mut material = b"scsh credential fingerprint\0".to_vec();
  material.extend_from_slice(value.as_bytes());
  crate::sha256::sha256_hex(&material)[..12].to_string()
}

/// The fingerprint of each [`CREDENTIAL_ENVS`] variable set in this process's environment.
pub fn credential_fingerprints() -> Vec<(&'static str, String)> {
  CREDENTIAL_ENVS
    .iter()
    .filter_map(|&key| std::env::var(key).ok().filter(|v| !v.is_empty()).map(|v| (key, credential_fingerprint(&v))))
    .collect()
}

/// The credential variables this shell sets that a daemon reporting `daemon` would not hand
/// to its jobs as they are here: missing there, or set to another value. A variable only the
/// daemon holds is not listed, since restarting from this shell would drop it.
pub fn stale_daemon_credentials(shell: &[(&'static str, String)], daemon: &[(String, String)]) -> Vec<&'static str> {
  shell
    .iter()
    .filter(|(key, fingerprint)| !daemon.iter().any(|(k, f)| k == key && f == fingerprint))
    .map(|(key, _)| *key)
    .collect()
}

/// In-container env var for Cursor CLI config (cli-config.json, mcp.json).
pub const CURSOR_CONFIG_DIR_ENV: &str = "CURSOR_CONFIG_DIR";

/// In-container env var so Linux cursor-agent finds auth.json under tmp/.config/cursor/.
pub const XDG_CONFIG_HOME_ENV: &str = "XDG_CONFIG_HOME";

/// The host's Cursor config dir: `$CURSOR_HOME` or `~/.cursor`.
pub fn cursor_home_on_host() -> Option<PathBuf> {
  if let Some(dir) = std::env::var_os("CURSOR_HOME").filter(|d| !d.is_empty()) {
    return Some(PathBuf::from(dir));
  }
  std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cursor"))
}

/// Host `auth.json` when cursor-agent wrote tokens to disk (typical on Linux).
pub fn cursor_auth_file_on_host() -> Option<PathBuf> {
  let home = std::env::var_os("HOME").map(PathBuf::from)?;
  [home.join(".config/cursor/auth.json"), home.join(".cursor/auth.json")].into_iter().find(|path| path.is_file())
}

/// Non-empty `CURSOR_API_KEY` on the host, if set.
pub fn cursor_api_key() -> Option<String> {
  std::env::var(CURSOR_API_KEY_ENV).ok().filter(|s| !s.is_empty())
}

#[cfg(target_os = "macos")]
fn keychain_secret(service: &str) -> Option<String> {
  let out =
    std::process::Command::new("security").args(["find-generic-password", "-s", service, "-w"]).output().ok()?;
  if !out.status.success() {
    return None;
  }
  let token = String::from_utf8(out.stdout).ok()?.trim().to_string();
  (!token.is_empty()).then_some(token)
}

#[cfg(not(target_os = "macos"))]
fn keychain_secret(_service: &str) -> Option<String> {
  None
}

/// macOS stores cursor-agent OAuth tokens in the login keychain after `cursor agent login`.
pub fn cursor_keychain_access_token() -> Option<String> {
  keychain_secret("cursor-access-token")
}

pub fn cursor_keychain_refresh_token() -> Option<String> {
  keychain_secret("cursor-refresh-token")
}

/// macOS stores Claude Code's OAuth credentials in the login keychain — the item is the
/// literal JSON of `.credentials.json` (accessToken + refreshToken + expiresAt + scopes).
/// The interactive TUI treats a credentials file without expiry/scopes as logged-out, so
/// forwarding this full blob (not just an access token) is what makes the TUI skip login.
/// `None` when the item holds no tokens: see [`claude_credentials_have_login`].
pub fn claude_keychain_credentials_json() -> Option<String> {
  claude_keychain_item().filter(|blob| claude_credentials_have_login(blob))
}

/// The keychain item as stored, whether or not it still holds a login.
fn claude_keychain_item() -> Option<String> {
  keychain_secret("Claude Code-credentials").filter(|s| s.contains("claudeAiOauth"))
}

/// Whether Claude Code's credentials JSON still holds a login: a non-empty `accessToken` or
/// `refreshToken` under `claudeAiOauth`. A logged-out host can keep the item with both tokens
/// blanked and `expiresAt` 0; a container handed that blob comes up "Login expired", even when
/// `CLAUDE_CODE_OAUTH_TOKEN` is forwarded beside it.
pub fn claude_credentials_have_login(blob: &str) -> bool {
  let Ok(crate::json::Value::Object(root)) = crate::json::parse(blob) else {
    return false;
  };
  let Some(oauth) = get_json_obj(&root, "claudeAiOauth") else {
    return false;
  };
  ["accessToken", "refreshToken"].iter().any(|key| {
    matches!(oauth.iter().find(|(k, _)| k == key).map(|(_, v)| v), Some(crate::json::Value::String(t)) if !t.is_empty())
  })
}

/// Whether the host has credentials cursor containers can use.
pub fn cursor_container_auth_ready() -> bool {
  cursor_api_key().is_some() || cursor_auth_file_on_host().is_some() || cursor_keychain_access_token().is_some()
}

/// Absolute path the repo clone is bind-mounted at, and the image's WORKDIR (where the harness
/// starts). Deliberately a *subdirectory* of the agent user's home (`/home/agent`), not the
/// home itself: the harness and its tools scribble into `$HOME` (`~/.cache`, `~/.config`,
/// `~/.npm`, …), so keeping the clone one level down keeps that scratch out of the repo's
/// working tree. The home is set in the image (see `src/Dockerfile`).
pub const AGENT_REPO: &str = "/home/agent/repo";

/// Apple Container gives each Linux VM 1 GiB by default; harness workloads need a little more
/// headroom while still keeping the per-run allocation explicit and bounded.
const APPLE_CONTAINER_MEMORY: &str = crate::config::DEFAULT_CONTAINER_MEMORY;

/// opencode's data dir (`XDG_DATA_HOME`), RELATIVE to the repo, where scsh drops the forwarded
/// Per-run log path the harness tees every line of its output to, RELATIVE to the repo. It
/// lives under the gitignored `tmp/` (so it is never an untracked file); on the host it is
/// therefore `<run_dir>/tmp/scsh-run.log`, where the full intra-container output can be read.
pub const RUN_LOG_REL: &str = "tmp/scsh-run.log";

/// Per-run asciinema recording (asciicast v3, NDJSON) of the harness PTY, RELATIVE to the
/// repo: `${SCSH_RUN_LOG}.cast` in-container, `<run_dir>/tmp/scsh-run.log.cast` on the host.
/// NDJSON means any byte-prefix ending on a newline is itself a valid (partial) recording,
/// so the file can be downloaded and replayed while the skill is still running.
pub const RUN_CAST_REL: &str = "tmp/scsh-run.log.cast";

/// Per-run native event stream of a headless harness (one JSON object per line, exactly as
/// the CLI printed it), RELATIVE to the repo: `${SCSH_RUN_LOG}.events.jsonl` in-container.
/// It is the headless counterpart of [`RUN_CAST_REL`]: the watchdog's heartbeat while the
/// run is alive and the source of the session browser's transcript afterwards.
pub const RUN_EVENTS_REL: &str = "tmp/scsh-run.log.events.jsonl";

/// The env var (set in the generated image) that carries the in-container log
/// path the harness command tees its output to.
pub const RUN_LOG_VAR: &str = "SCSH_RUN_LOG";

/// Read-only in-container mount for the host->pane keystroke channel.
///
/// The source is a host-owned directory beside the run clone, never inside its writable bind
/// mount. The container can read published records but cannot replace the file with a symlink
/// that redirects a later host write. `scsh-tui-record` forwards each new sequenced record once.
pub const RUN_KEYS_DIR: &str = "/run/scsh-keys";
pub const RUN_KEYS_FILE: &str = "key";

/// The Dockerfile scsh builds every skill container from. The source of truth is the
/// sibling [`src/Dockerfile`](./Dockerfile) — a static, platform-agnostic file embedded at
/// compile time. It needs no Rust-side substitution: UID/GID/TZ are `ARG`s passed as build
/// args, and every architecture-specific download resolves the target arch *inside* the
/// build (`dpkg --print-architecture` -> amd64|arm64), so the one file builds on x86_64 and
/// arm64 alike. The image is generic (opencode + a dev toolchain + a non-root `agent` user,
/// no skill `CMD`), so it serves every skill; `main.rs` streams it to the builder's stdin.
pub fn dockerfile() -> String {
  include_str!("Dockerfile").to_string()
}

/// The builder host's IANA timezone (e.g. `Europe/Berlin`), baked into the image so a skill's
/// timestamps match the machine that built it. Tries `$TZ`, then the `/etc/localtime` symlink
/// target, then `/etc/timezone`; falls back to `UTC`.
pub fn host_timezone() -> String {
  if let Ok(tz) = std::env::var("TZ") {
    let tz = tz.trim();
    if !tz.is_empty() {
      return tz.to_string();
    }
  }
  if let Ok(target) = std::fs::read_link("/etc/localtime") {
    let s = target.to_string_lossy();
    if let Some(idx) = s.find("zoneinfo/") {
      let tz = s[idx + "zoneinfo/".len()..].trim_matches('/');
      if !tz.is_empty() {
        return tz.to_string();
      }
    }
  }
  if let Ok(contents) = std::fs::read_to_string("/etc/timezone") {
    let tz = contents.trim();
    if !tz.is_empty() {
      return tz.to_string();
    }
  }
  "UTC".to_string()
}

/// Whether harness commands run at full debug verbosity. On by default — the live board,
/// `tmp/scsh-run.log`, and the session browser want turn-by-turn output. Opt out with
/// `SCSH_QUIET=1`: harnesses then log at their default level (output is still teed to the log).
pub fn harness_verbose_enabled() -> bool {
  !matches!(std::env::var("SCSH_QUIET").ok().as_deref(), Some("1") | Some("true"))
}

/// Extra `-e` pairs injected into every skill container so harnesses log generously.
pub fn harness_container_env(harness: Harness) -> Vec<(String, String)> {
  harness_container_env_verbose(harness, harness_verbose_enabled())
}

fn harness_container_env_verbose(harness: Harness, verbose: bool) -> Vec<(String, String)> {
  match harness {
    Harness::Opencode => vec![("OPENCODE_CLIENT".to_string(), "scsh".to_string())],
    Harness::Claude | Harness::ClaudeHeadless if verbose => {
      vec![("DEBUG".to_string(), "1".to_string()), ("CLAUDE_CODE_DEBUG_LOG_LEVEL".to_string(), "verbose".to_string())]
    }
    Harness::Claude | Harness::ClaudeHeadless => Vec::new(),
    // Codex is a Rust CLI; RUST_LOG enables its tracing output (stderr → the teed run log).
    Harness::Codex | Harness::CodexHeadless if verbose => {
      vec![("RUST_LOG".to_string(), "codex_core=info,codex_exec=info".to_string())]
    }
    Harness::Codex | Harness::CodexHeadless => Vec::new(),
    // Grok's verbosity comes from --debug/--debug-file flags. Its feature switch removes the
    // `ask_user_question` tool: a question card blocks the TUI on an answer nobody in the
    // container will give. The TUI ignores `--disallowed-tools`, which is headless-only.
    Harness::Grok => vec![(GROK_ASK_USER_QUESTION_ENV.to_string(), "false".to_string())],
    // Cline's verbosity is the CLI default; quota snapshots use CLINE_API_KEY, forwarded separately.
    Harness::Cline | Harness::ClineHeadless => Vec::new(),
    // Point cursor-agent at forwarded config + auth under the repo's gitignored tmp/.
    Harness::Cursor => vec![
      (CURSOR_CONFIG_DIR_ENV.to_string(), format!("{AGENT_REPO}/{CURSOR_FORWARD_REL}")),
      (XDG_CONFIG_HOME_ENV.to_string(), format!("{AGENT_REPO}/tmp/.config")),
      ("SCSH_CURSOR_HOOKS_LOG".to_string(), format!("{AGENT_REPO}/{RUN_LOG_REL}.cursor-hooks.jsonl")),
    ],
  }
}

/// Every regular file in a skill directory except its `SKILL.md`, as `(skill-relative path,
/// contents)` in a stable order. Symlinks are skipped rather than followed: a skill is a
/// self-contained directory, and a link could point outside it or back into itself.
pub fn skill_dir_files(dir: &Path) -> crate::config::SkillFiles {
  fn walk(root: &Path, dir: &Path, out: &mut crate::config::SkillFiles) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
      let path = entry.path();
      let Ok(kind) = entry.file_type() else { continue };
      if kind.is_dir() {
        walk(root, &path, out);
      } else if kind.is_file() {
        let Some(rel) = path.strip_prefix(root).ok().and_then(Path::to_str) else { continue };
        if rel != "SKILL.md" {
          if let Ok(contents) = std::fs::read(&path) {
            out.push((rel.to_string(), contents));
          }
        }
      }
    }
  }
  let mut files = Vec::new();
  walk(dir, dir, &mut files);
  files.sort();
  files
}

/// The shell command a harness runs *inside the container* for one skill.
/// Output is always teed to [`RUN_LOG_VAR`] for the daemon; `SCSH_QUIET=1` drops the debug flags.
/// `effort` is the `.scsh.yml` reasoning-effort level (codex and grok only; expansion
/// guarantees it is `None` for harnesses without an effort knob).
/// The prompt's opening sentence: where the agent finds the skill. Repo-delivered skills sit
/// at the committed path; a global install is invoked by NAME where the CLI discovers
/// user-level skills (claude, cursor), and by its container path otherwise.
pub fn skill_prompt_clause(harness: Harness, skill_source: &str, global: bool) -> String {
  if !global {
    return format!("Run the skill defined in .skills/{skill_source}/SKILL.md.");
  }
  if harness.resolves_skills_by_name() {
    format!(
      "Use your globally installed skill named '{skill_source}' (it resolves as /{skill_source};        its SKILL.md is in your user-level skills directory, not in this repository)."
    )
  } else {
    format!("Run the skill defined in {}/{skill_source}/SKILL.md.", harness.global_skills_rel())
  }
}

/// How the agent is told what to do: either "run this skill file" or the free-form prompt itself.
/// Strip a leading YAML frontmatter block (`---\n … \n---\n`) from a skill body, returning the
/// instructions that follow. Used only where a prompt must not begin with `--` (opencode's
/// `--prompt`); returns the input unchanged when there is no frontmatter.
fn strip_yaml_frontmatter(body: &str) -> &str {
  let Some(rest) = body.strip_prefix("---\n") else { return body };
  match rest.split_once("\n---\n") {
    Some((_, after)) => after.trim_start(),
    None => body,
  }
}

pub fn agent_task_prompt(
  harness: Harness, skill_source: &str, delivery: &crate::config::SkillDelivery, options: crate::invocation::Options,
) -> String {
  const GIT_GUARD: &str =
    "Do not git fetch, pull, push, or clone — scsh preloaded a full local clone; use only refs already present.";
  const RESULT: &str = "Write the required result file to the path in the SCSH_RESULT environment variable.";
  if options.prompt_contract == crate::invocation::PromptContract::Verbatim {
    return delivery.body().unwrap_or_default().to_string();
  }
  match delivery {
    crate::config::SkillDelivery::DirectPrompt(body)
    | crate::config::SkillDelivery::WorkflowPrompt { rendered: body, .. } => {
      // opencode seeds the TUI with `--prompt <value>`, and opencode's arg parser prints its
      // help and exits when that value BEGINS with `--` — which a bundled skill body does, since
      // it opens with a `---` YAML frontmatter block. The frontmatter is skill metadata (name,
      // description), not instructions, so drop it for opencode; the other harnesses receive the
      // body unchanged. Without this every opencode reviewer fails with an empty result.
      let body = body.trim_end();
      let body = if harness == Harness::Opencode { strip_yaml_frontmatter(body) } else { body };
      if options.prompt_contract == crate::invocation::PromptContract::Compact
        && matches!(delivery, crate::config::SkillDelivery::WorkflowPrompt { .. })
      {
        format!("{body}\n{GIT_GUARD}")
      } else {
        format!("{body}\n\n{RESULT} {GIT_GUARD}")
      }
    }
    crate::config::SkillDelivery::Repo => {
      let clause = skill_prompt_clause(harness, skill_source, false);
      format!("{clause} Follow its instructions exactly. {RESULT} {GIT_GUARD}")
    }
    crate::config::SkillDelivery::GlobalInstall(_) => {
      let clause = skill_prompt_clause(harness, skill_source, true);
      format!("{clause} Follow its instructions exactly. {RESULT} {GIT_GUARD}")
    }
  }
}

/// The shell body both Cline interfaces run: quota snapshots for every window, then the CLI.
/// The TUI is `cline -i`; headless is `cline --json`, which streams one event per line to
/// stdout (redirected to [`RUN_EVENTS_REL`] by [`wrap_headless_shell`]).
pub(crate) fn cline_inner_command(headless: bool, model: Option<&str>, effort: Option<&str>, prompt: &str) -> String {
  let mut cline = String::from(if headless { "cline --json" } else { "cline -i" });
  cline.push_str(" --auto-approve true --config ");
  cline.push_str(&shell_quote(&format!("{AGENT_REPO}/{CLINE_FORWARD_REL}")));
  cline.push_str(" --data-dir ");
  cline.push_str(&shell_quote(&format!("{AGENT_REPO}/{CLINE_FORWARD_REL}/data")));
  if let Some(m) = model {
    cline.push_str(" -m ");
    cline.push_str(&shell_quote(m));
  }
  if let Some(e) = effort {
    cline.push_str(" --thinking ");
    cline.push_str(&shell_quote(e));
  }
  cline.push_str(" -- ");
  cline.push_str(&shell_quote(prompt));
  format!(
    "{}\n{cline}\nrc=$?\n{}\nexit $rc\n",
    cline_quota_snapshot_shell("before"),
    cline_quota_snapshot_shell("after")
  )
}

/// Whether an opencode model id (`<provider>/<model>`) names a Cline Pass model, e.g.
/// `cline/cline-pass/glm-5.3` from a host provider pointed at `api.cline.bot`. The provider id
/// is the user's choice; Cline Pass model names always start with `cline-pass/`.
pub fn opencode_model_uses_cline_pass(model: Option<&str>) -> bool {
  model.and_then(|m| m.split_once('/')).is_some_and(|(_, name)| name.starts_with("cline-pass/"))
}

/// The API key the host's opencode login stores for one provider (`auth.json`, `type: api`).
pub fn opencode_provider_api_key(provider: &str) -> Option<String> {
  let auth = opencode_auth_in(std::env::var_os("XDG_DATA_HOME").as_deref(), std::env::var_os("HOME").as_deref())?;
  let crate::json::Value::Object(root) = crate::json::parse(&std::fs::read_to_string(auth).ok()?).ok()? else {
    return None;
  };
  match get_json_obj(&root, provider)?.iter().find(|(k, _)| k == "key").map(|(_, v)| v) {
    Some(crate::json::Value::String(key)) if !key.is_empty() => Some(key.clone()),
    _ => None,
  }
}

/// Shell that writes the plan and usage-limit documents for one side of a Cline run.
/// The API key stays in the environment; curl reads it from a config on stdin.
fn cline_quota_snapshot_shell(when: &str) -> String {
  format!(
    r#"curl --config - <<SCSH_CURL || echo "scsh: cline quota {when} limits failed" >&2
url = "https://api.cline.bot/api/v1/users/me/plan/usage-limits"
header = "Authorization: Bearer ${{CLINE_API_KEY}}"
header = "Accept: application/json"
silent
show-error
output = "${{SCSH_RUN_LOG}}.cline-quota-{when}.limits.json"
SCSH_CURL
curl --config - <<SCSH_CURL || echo "scsh: cline quota {when} plan failed" >&2
url = "https://api.cline.bot/api/v1/users/me/plan"
header = "Authorization: Bearer ${{CLINE_API_KEY}}"
header = "Accept: application/json"
silent
show-error
output = "${{SCSH_RUN_LOG}}.cline-quota-{when}.plan.json"
SCSH_CURL"#
  )
}

#[cfg(test)]
pub fn harness_command(
  harness: Harness, model: Option<&str>, effort: Option<&str>, skill_source: &str, result: &str,
  term: crate::config::Terminal, delivery: &crate::config::SkillDelivery,
) -> String {
  harness_command_with_options(
    harness,
    model,
    effort,
    skill_source,
    result,
    term,
    delivery,
    crate::invocation::Options::default(),
  )
}

// This is the common renderer for legacy harness arguments plus typed launch policies.
#[allow(clippy::too_many_arguments)]
pub fn harness_command_with_options(
  harness: Harness, model: Option<&str>, effort: Option<&str>, skill_source: &str, result: &str,
  term: crate::config::Terminal, delivery: &crate::config::SkillDelivery, options: crate::invocation::Options,
) -> String {
  let prompt = agent_task_prompt(harness, skill_source, delivery, options);
  match harness {
    Harness::Opencode => {
      // Full interactive TUI: opencode's default command IS the TUI, and `--prompt` seeds the
      // initial message (vs the old headless `opencode run`, which produced no recording — and
      // here no result). The ephemeral container is the sandbox.
      let mut tui = String::from("opencode");
      if let Some(m) = model {
        tui.push_str(" -m ");
        tui.push_str(&shell_quote(m));
      }
      tui.push_str(" --prompt ");
      tui.push_str(&shell_quote(&prompt));
      // A Cline Pass model gets the same before/after quota snapshots as the Cline harness.
      let tui = if opencode_model_uses_cline_pass(model) {
        let body = format!(
          "{}\n{tui}\nrc=$?\n{}\nexit $rc\n",
          cline_quota_snapshot_shell("before"),
          cline_quota_snapshot_shell("after")
        );
        format!("sh -c {}", shell_quote(&body))
      } else {
        tui
      };
      // opencode --prompt only PRE-FILLS the input box; send Enter once the TUI is up to submit.
      wrap_tui_shell(harness, skill_source, model, &tui, TuiQuit::SlashExit, TuiSubmit::Enter, result, term)
    }
    Harness::Claude => {
      // Full interactive TUI (no -p): the recording shows the real Claude Code screen, and
      // no dialog blocks it. `bypassPermissions` auto-approves EVERY tool (bash, edits, fetch,
      // MCP, …) — scsh runs arbitrary skills, so a per-tool allowlist would not be enough. Its
      // consent screen is suppressed by forwarding a MINIMAL `.claude.json` (see main's
      // forward_claude_auth): the full ~49 KB host config re-triggered the consent, a tiny one
      // (login identity + onboarding/trust/bypass-accepted) does not. All config, no scraping.
      let tui = shell_join(&claude_argv(model, effort, &prompt));
      let wrapped =
        wrap_tui_shell(harness, skill_source, model, &tui, TuiQuit::SlashExit, TuiSubmit::Auto, result, term);
      format!(r#"claude --version > "${{SCSH_RUN_LOG}}.cli-version"; {wrapped}"#)
    }
    Harness::Codex => {
      // Full interactive TUI (no `exec`): the recording shows the real Codex screen. The
      // container IS the sandbox (ephemeral, --rm), so codex's own sandbox/approvals are
      // bypassed; the repo mount is pre-trusted in the forwarded config.toml (see main's
      // forward_codex), so no dialog blocks.
      let mut tui = String::from("codex --dangerously-bypass-approvals-and-sandbox");
      if let Some(m) = model {
        tui.push_str(" -m ");
        tui.push_str(&shell_quote(m));
      }
      if let Some(e) = effort {
        tui.push_str(" -c ");
        tui.push_str(&shell_quote(&format!("model_reasoning_effort={e}")));
      }
      // Prompt after `--`, like Cursor's: a DirectPrompt body opening with Markdown
      // frontmatter (`---`) would otherwise be parsed as an unknown option and exit the CLI.
      tui.push_str(" -- ");
      tui.push_str(&shell_quote(&prompt));
      // `/quit` ends the codex TUI cleanly at its prompt; Ctrl-C first INTERRUPTS the
      // conversation (the recording ended on a "conversation interrupted" banner). The
      // recorder still falls back to killing the session if the slash command is ignored.
      wrap_tui_shell(harness, skill_source, model, &tui, TuiQuit::SlashQuit, TuiSubmit::Auto, result, term)
    }
    Harness::Grok => {
      // Full interactive TUI: grok's default IS the Build TUI, and a positional prompt seeds
      // the interactive session (`grok "fix the bug"`) — vs the old headless `grok -p`, which
      // recorded no real terminal. `--always-approve` approves tools, but folder trust is
      // separate: `--trust` grants it before startup loads project instructions and skills.
      // Both apply to the ephemeral container, which is the sandbox. `--no-plan` removes plan
      // mode, whose exit waits for a human to approve the plan.
      let mut tui = String::from("grok --always-approve --trust --no-plan");
      if let Some(m) = model {
        tui.push_str(" -m ");
        tui.push_str(&shell_quote(m));
      }
      if let Some(e) = effort {
        tui.push_str(" --effort ");
        tui.push_str(&shell_quote(e));
      }
      // Positional initial prompt, after `--` like Cursor's: a DirectPrompt body opening with
      // Markdown frontmatter (`---`) would otherwise be parsed as an unknown option and exit.
      tui.push_str(" -- ");
      tui.push_str(&shell_quote(&prompt));
      wrap_tui_shell(harness, skill_source, model, &tui, TuiQuit::SlashExit, TuiSubmit::Auto, result, term)
    }
    Harness::Cline => {
      // `-i` is the TUI. Both interfaces snapshot every Cline Pass quota window (5h, weekly,
      // monthly) before the task and after it.
      let body = cline_inner_command(false, model, effort, &prompt);
      let recorded = format!("sh -c {}", shell_quote(&body));
      // `/quit` leaves the Cline TUI. `/exit` is a connector command and does not close it.
      wrap_tui_shell(harness, skill_source, model, &recorded, TuiQuit::SlashQuit, TuiSubmit::Auto, result, term)
    }
    Harness::ClaudeHeadless => {
      // Print mode with the native event stream: the same argument vector as the TUI plus
      // `-p --output-format stream-json --verbose`. Claude writes the same session JSONL either
      // way, so accounting reads the same files as an interactive run.
      let argv = claude_argv_for(harness, model, effort, &prompt);
      let wrapped = wrap_headless_shell(harness, skill_source, model, &shell_join(&argv));
      format!(r#"claude --version > "${{SCSH_RUN_LOG}}.cli-version"; {wrapped}"#)
    }
    Harness::CodexHeadless => {
      // `codex exec --json`: one JSON event per line on stdout. Same sandbox bypass, model,
      // and effort flags as the TUI, and the same rollout files under CODEX_HOME/sessions.
      let mut cli = String::from("codex exec --json --dangerously-bypass-approvals-and-sandbox");
      if let Some(m) = model {
        cli.push_str(" -m ");
        cli.push_str(&shell_quote(m));
      }
      if let Some(e) = effort {
        cli.push_str(" -c ");
        cli.push_str(&shell_quote(&format!("model_reasoning_effort={e}")));
      }
      cli.push_str(" -- ");
      cli.push_str(&shell_quote(&prompt));
      wrap_headless_shell(harness, skill_source, model, &cli)
    }
    Harness::ClineHeadless => {
      let body = cline_inner_command(true, model, effort, &prompt);
      wrap_headless_shell(harness, skill_source, model, &format!("sh -c {}", shell_quote(&body)))
    }
    Harness::Cursor => {
      let model = Some(model.unwrap_or(crate::config::CURSOR_DEFAULT_MODEL));
      // Full interactive TUI (no -p): the recording shows the real cursor-agent screen.
      // The ephemeral container is the sandbox; --force auto-approves. cursor's `--trust`
      // is print-mode-only, and its TUI workspace-trust prompt has no flag or seedable
      // config key — cursor records trust as a marker file under $HOME (NOT the forwarded
      // config dir), so it is created in-container just before the TUI starts. The repo
      // path slug is `/`-stripped, `/`->`-` of AGENT_REPO.
      let trust_dir = format!("$HOME/.cursor/projects/{}", AGENT_REPO.trim_start_matches('/').replace('/', "-"));
      // User-level hooks (not a project `.cursor/hooks.json`): the interactive TUI
      // reads `$HOME/.cursor/hooks.json`. scsh writes that file into the forwarded
      // config home and copies it here so recordings stay a real TUI while tokens
      // still land in `${SCSH_RUN_LOG}.cursor-hooks.jsonl`.
      // No `exec`: the wrapping shell must survive cursor-agent to record its exit status.
      // `--disable-auto-update` (a hidden but stable cursor-agent flag, present in every
      // version scsh has pinned): the launcher's auto-updater is the prime suspect for the
      // early-exit bug — it can end a freshly started run ~1.5s in with a process-group
      // SIGTERM (the bundle relaunches itself via `process.kill(-pid, "SIGTERM")`), and its
      // server config can also demand a minimum version and exit. Updating inside a
      // throwaway container built from a version-pinned image is meaningless anyway.
      // `--force` auto-approves shell and edits. It does not approve MCP servers;
      // `--approve-mcps` lets configured project and forwarded MCP servers load
      // without an interactive approval prompt in the unattended container.
      let mut tui = format!(
        "mkdir -p {trust_dir} \"$HOME/.cursor\" && : > {trust_dir}/.workspace-trusted && \
         if [ -f \"${{CURSOR_CONFIG_DIR}}/hooks.json\" ]; then cp \"${{CURSOR_CONFIG_DIR}}/hooks.json\" \"$HOME/.cursor/hooks.json\"; fi && \
         cursor-agent --force --approve-mcps --sandbox disabled --disable-auto-update"
      );
      if let Some(m) = model {
        tui.push_str(" --model ");
        tui.push_str(&shell_quote(&cursor_model_with_effort(m, effort)));
      }
      // Cursor's prompt is variadic positional input. Without the standard option delimiter,
      // a legitimate prompt beginning with Markdown frontmatter (`---`) is parsed as an unknown
      // CLI flag and the agent never starts. Every prompt belongs after `--`, regardless of its
      // first character; this also makes future user-authored direct prompts safe by construction.
      tui.push_str(" -- ");
      tui.push_str(&shell_quote(&prompt));
      wrap_tui_shell(harness, skill_source, model, &tui, TuiQuit::SlashQuit, TuiSubmit::Auto, result, term)
    }
  }
}

/// The actual Claude argument vector, also exported by invocation inspection.
pub fn claude_argv(model: Option<&str>, effort: Option<&str>, prompt: &str) -> Vec<String> {
  let mut args = vec!["claude".into(), "--permission-mode".into(), "bypassPermissions".into()];
  if let Some(model) = model {
    args.extend(["--model".into(), model.into()]);
  }
  if let Some(effort) = effort {
    args.extend(["--effort".into(), effort.into()]);
  }
  args.extend(["--".into(), prompt.into()]);
  args
}

/// [`claude_argv`] for either Claude interface: `claude-headless` adds print mode with the
/// native event stream (`-p --output-format stream-json --verbose`), nothing else.
pub fn claude_argv_for(harness: Harness, model: Option<&str>, effort: Option<&str>, prompt: &str) -> Vec<String> {
  let mut argv = claude_argv(model, effort, prompt);
  if harness.is_headless() {
    argv.splice(1..1, ["-p", "--output-format", "stream-json", "--verbose"].map(String::from));
  }
  argv
}

/// How to politely close a harness TUI once the skill's result file exists. The value is
/// passed verbatim to `scsh-tui-record`, which maps it to the harness's quit keystrokes.
#[derive(Debug, Clone, Copy)]
enum TuiQuit {
  /// Type `/exit` + Enter (Claude Code).
  SlashExit,
  /// Type `/quit` + Enter (Codex and Cursor — a clean exit; Ctrl-C would first interrupt the
  /// conversation and end the recording on an error banner).
  SlashQuit,
}

impl TuiQuit {
  /// The `scsh-tui-record` argument selecting this quit style.
  fn as_arg(self) -> &'static str {
    match self {
      TuiQuit::SlashExit => "slash-exit",
      TuiQuit::SlashQuit => "slash-quit",
    }
  }
}

/// Whether a harness's initial prompt needs an explicit Enter to submit once the TUI is up.
/// claude/codex/cursor/grok auto-run their prompt; opencode's `--prompt` only pre-fills the
/// input box, so it must be submitted.
#[derive(Debug, Clone, Copy)]
enum TuiSubmit {
  /// The prompt auto-runs; send nothing.
  Auto,
  /// Send Enter once the TUI is up (opencode).
  Enter,
}

impl TuiSubmit {
  fn as_arg(self) -> &'static str {
    match self {
      TuiSubmit::Auto => "none",
      TuiSubmit::Enter => "enter",
    }
  }
}

/// Build the `scsh-tui-record` invocation that records a harness's interactive TUI.
///
/// The heavy lifting lives in the `scsh-tui-record` script baked into the base image (see
/// `src/Dockerfile`), so this stays a clean argv, not an inline shell program. The script
/// runs the harness TUI inside a `term.cols` x `term.rows` tmux session, records the
/// attached screen with asciinema to `${SCSH_RUN_LOG}.cast`, and — when the skill's
/// `result` file appears (the run's completion signal) — sends the harness its quit keys
/// and ends the recording. There is deliberately NO screen-scraping: every harness is
/// configured (flags + seeded config) so no consent/trust/login dialog ever appears; a
/// harness that still blocks is a setup bug that should surface, not be auto-clicked.
///
/// The output still tees to the run log, and scsh's container timeout remains the hard stop.
#[allow(clippy::too_many_arguments)]
fn wrap_tui_shell(
  harness: Harness, skill_source: &str, model: Option<&str>, tui_cmd: &str, quit: TuiQuit, submit: TuiSubmit,
  result: &str, term: crate::config::Terminal,
) -> String {
  let model_label = model.unwrap_or("(harness default)");
  // `scsh-tui-record` records the harness's exit status to `${SCSH_RUN_LOG}.exit` via an EXIT
  // trap it wraps around this command, and a per-signal trace to `${SCSH_RUN_LOG}.tuidebug`.
  // scsh otherwise never sees the exit (asciinema and the tmux pane both swallow it), which makes
  // a harness that dies abnormally (crash, signal, OOM → 137/143/130) indistinguishable from one
  // that merely wrote no result. A trap is used rather than a bare `; echo $?` so a catchable
  // signal still records — an ABSENT .exit then uniquely means an uncatchable SIGKILL.
  format!(
    r#"{{ mkdir -p "$(dirname "${{{log_var}}}")";
echo "scsh: harness={} skill={skill_source} model={model_label} tui=tmux log=${{{log_var}}} cast=${{{log_var}}}.cast" >&2;
scsh-tui-record {cols} {rows} {quit} {submit} {result_q} {tui_q}; rc=$?;
printf '%s\n' "$rc" > "${{{log_var}}}.recorder-exit"; }} 2>&1 | tee "${{{log_var}}}";
exit "$(cat "${{{log_var}}}.recorder-exit")""#,
    harness.as_str(),
    log_var = RUN_LOG_VAR,
    cols = term.cols,
    rows = term.rows,
    quit = quit.as_arg(),
    submit = submit.as_arg(),
    result_q = shell_quote(result),
    tui_q = shell_quote(tui_cmd),
  )
}

/// Run a headless harness CLI without a terminal: its stdout (the native JSON event stream)
/// goes to `${SCSH_RUN_LOG}.events.jsonl` ([`RUN_EVENTS_REL`]); stderr and scsh's own
/// banner are teed to the run log, as for a TUI run. stdin is `/dev/null` (`codex exec`
/// otherwise waits for piped input). The CLI's exit status is written to `.exit` and becomes
/// the container's exit status: a headless CLI ends on its own when its task is done.
fn wrap_headless_shell(harness: Harness, skill_source: &str, model: Option<&str>, cli: &str) -> String {
  let model_label = model.unwrap_or("(harness default)");
  format!(
    r#"{{ mkdir -p "$(dirname "${{{log_var}}}")";
echo "scsh: harness={} skill={skill_source} model={model_label} headless log=${{{log_var}}} events=${{{log_var}}}.events.jsonl" >&2;
{cli} < /dev/null > "${{{log_var}}}.events.jsonl"; rc=$?;
printf '%s\n' "$rc" > "${{{log_var}}}.exit"; }} 2>&1 | tee "${{{log_var}}}";
exit "$(cat "${{{log_var}}}.exit")""#,
    harness.as_str(),
    log_var = RUN_LOG_VAR,
  )
}

/// Cursor `--model` slugs use hyphen suffixes (`claude-opus-4-8-low`, `gpt-5.5-high`), not
/// bracket overrides. composer-2.5 only exposes `composer-2.5` and `composer-2.5-fast`.
fn cursor_model_with_effort(model: &str, effort: Option<&str>) -> String {
  if model.contains('[') || model == crate::config::CURSOR_DEFAULT_MODEL {
    return model.to_string();
  }
  let Some(effort) = effort else {
    return model.to_string();
  };
  if model == "composer-2.5" || model.starts_with("composer-2.5-") {
    return match effort {
      "high" => "composer-2.5-fast".to_string(),
      _ => "composer-2.5".to_string(),
    };
  }
  let suffix = match effort {
    "xhigh" if model.starts_with("gpt-5.5") => "extra-high",
    other => other,
  };
  if model.ends_with(&format!("-{suffix}")) {
    return model.to_string();
  }
  format!("{model}-{suffix}")
}

/// How a given runtime accepts the generated Dockerfile.
///
/// docker and podman read it from stdin (`build … -`), which keeps it fully
/// in-memory and dodges build-context path confinement (e.g. snap-packaged
/// Docker can't read `/tmp`). Apple's `container` has no stdin build mode — it
/// requires a context directory — so for it scsh writes the in-memory Dockerfile
/// to an ephemeral context dir that is removed right after the build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildMethod {
  Stdin,
  ContextDir,
}

/// The filename scsh writes inside the ephemeral context dir (the universal
/// default Dockerfile name, so no `-f` flag is needed).
pub const CONTEXT_DOCKERFILE_NAME: &str = "Dockerfile";

/// Apple Containers sends the Dockerfile in a gRPC *header* (default 16 KiB). At or
/// above this size, `container build` fails with `Stream unexpectedly closed` /
/// `Transport became inactive` ([apple/container#735](https://github.com/apple/container/issues/735)).
/// scsh keeps `src/Dockerfile` under [`APPLE_CONTAINER_DOCKERFILE_SOFT_LIMIT`] and
/// comment-strips before every Apple build so macOS / Apple Silicon stays the default path.
pub const APPLE_CONTAINER_DOCKERFILE_HARD_LIMIT: usize = 16 * 1024;

/// Soft ceiling for the embedded Dockerfile (unit-tested). Leaves headroom under the
/// hard gRPC limit after labels / build-arg metadata Apple may also stuff into headers.
pub const APPLE_CONTAINER_DOCKERFILE_SOFT_LIMIT: usize = 15_000;

const _: () = assert!(APPLE_CONTAINER_DOCKERFILE_SOFT_LIMIT < APPLE_CONTAINER_DOCKERFILE_HARD_LIMIT);

/// Pick the build method for a runtime.
pub fn build_method(runtime: &str) -> BuildMethod {
  if runtime == "container" {
    BuildMethod::ContextDir
  } else {
    BuildMethod::Stdin
  }
}

/// Dockerfile text that will actually be built (and fingerprinted) for `runtime`.
/// On Apple Containers this is a comment-stripped copy so we stay under the gRPC
/// header limit; docker/podman get the embedded file verbatim.
pub fn dockerfile_for_runtime(runtime: &str) -> String {
  let raw = dockerfile();
  if runtime == "container" {
    compact_dockerfile_for_apple(&raw)
  } else {
    raw
  }
}

/// Strip full-line comments (and comment-only lines inside `<<…` heredocs) so the
/// Dockerfile fits Apple Containers' gRPC header limit. Instructions and heredoc
/// *code* are preserved; `# syntax=` is kept.
pub fn compact_dockerfile_for_apple(src: &str) -> String {
  let mut out = String::with_capacity(src.len());
  let mut heredoc_tag: Option<String> = None;
  let mut blank_pending = false;
  for line in src.lines() {
    if let Some(tag) = heredoc_tag.as_deref() {
      if line.trim() == tag {
        heredoc_tag = None;
        out.push_str(line);
        out.push('\n');
        blank_pending = false;
        continue;
      }
      let trimmed = line.trim_start();
      if trimmed.starts_with('#') && !trimmed.starts_with("#!") {
        continue;
      }
      out.push_str(line);
      out.push('\n');
      blank_pending = false;
      continue;
    }

    if let Some(tag) = dockerfile_heredoc_tag(line) {
      heredoc_tag = Some(tag.to_string());
      out.push_str(line);
      out.push('\n');
      blank_pending = false;
      continue;
    }

    let trimmed = line.trim();
    if trimmed.is_empty() {
      blank_pending = true;
      continue;
    }
    if trimmed.starts_with('#') && !trimmed.starts_with("# syntax=") {
      continue;
    }
    if blank_pending && !out.is_empty() {
      out.push('\n');
    }
    blank_pending = false;
    out.push_str(line);
    out.push('\n');
  }
  out
}

/// `<<'TAG'`, `<<"TAG"`, or `<<TAG` on a Dockerfile line → the terminator tag.
fn dockerfile_heredoc_tag(line: &str) -> Option<&str> {
  let idx = line.find("<<")?;
  let rest = line[idx + 2..].trim_start();
  if let Some(r) = rest.strip_prefix('\'') {
    return r.split('\'').next().filter(|s| !s.is_empty());
  }
  if let Some(r) = rest.strip_prefix('"') {
    return r.split('"').next().filter(|s| !s.is_empty());
  }
  rest.split_whitespace().next().filter(|s| !s.is_empty())
}

/// True when `dockerfile` cannot be sent to Apple's builder (hard gRPC limit).
pub fn apple_dockerfile_too_large(dockerfile: &str) -> bool {
  dockerfile.len() >= APPLE_CONTAINER_DOCKERFILE_HARD_LIMIT
}

/// User-facing error when a compacted Dockerfile still exceeds Apple's limit.
pub fn apple_dockerfile_too_large_message(bytes: usize) -> String {
  format!(
    "Dockerfile is {bytes} bytes after compacting for Apple Containers; \
     `container build` rejects files ≥ {APPLE_CONTAINER_DOCKERFILE_HARD_LIMIT} bytes \
     (gRPC header limit — https://github.com/apple/container/issues/735). \
     Trim comments/stages in src/Dockerfile, or opt into Docker with SCSH_RUNTIME=docker."
  )
}

/// Rewrite Apple's opaque build failures into an actionable message when the excerpt
/// matches the known gRPC-header / wedged-BuildKit symptoms.
pub fn rewrite_apple_build_failure(excerpt: &str) -> Option<String> {
  let lower = excerpt.to_lowercase();
  let grpc = lower.contains("stream unexpectedly closed") || lower.contains("transport became inactive");
  if !grpc {
    return None;
  }
  Some(format!(
    "{excerpt}\n\
     hint: Apple Containers often fails this way when the Dockerfile is near/over 16KB \
     (https://github.com/apple/container/issues/735), or when BuildKit is wedged. \
     scsh already comment-strips the Dockerfile; if it still fails, reset the builder:\n\
       container builder delete --force && container builder start --cpus 6 --memory 8G\n\
     Or opt into Docker with SCSH_RUNTIME=docker."
  ))
}

/// OCI label scsh stamps on every harness image at build time. Compared on later runs
/// to skip rebuilding when the embedded Dockerfile and build args are unchanged.
pub const BUILD_FINGERPRINT_LABEL: &str = "scsh.build.fingerprint";

/// The `--build-arg` pair that pins the agent's UID/GID to the host user's.
fn build_args(uid: u32, gid: u32, tz: &str) -> Vec<String> {
  vec![
    "--build-arg".into(),
    format!("AGENT_UID={uid}"),
    "--build-arg".into(),
    format!("AGENT_GID={gid}"),
    "--build-arg".into(),
    format!("TZ={tz}"),
  ]
}

fn build_labels(fingerprint: &str) -> Vec<String> {
  vec!["--label".into(), format!("{BUILD_FINGERPRINT_LABEL}={fingerprint}")]
}

/// Deterministic sha256 over the Dockerfile, `--target`, and the build args that affect the image.
pub fn image_build_fingerprint(dockerfile: &str, target: &str, uid: u32, gid: u32, tz: &str) -> String {
  let blob = format!("target={target}\nuid={uid}\ngid={gid}\ntz={tz}\n---\n{dockerfile}");
  crate::sha256::sha256_hex(blob.as_bytes())
}

/// Read the fingerprint label from an existing harness image, if present.
pub fn image_inspect_fingerprint(runtime: &str, tag: &str) -> Option<String> {
  let out = if runtime == "container" {
    Command::new("container").args(["image", "inspect", tag]).output().ok()?
  } else {
    let format = format!(r#"{{{{index .Config.Labels "{BUILD_FINGERPRINT_LABEL}"}}}}"#);
    Command::new(runtime).args(["image", "inspect", tag, "--format", &format]).output().ok()?
  };
  if !out.status.success() {
    return None;
  }
  let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
  if runtime == "container" {
    parse_label_from_container_inspect(&s, BUILD_FINGERPRINT_LABEL)
  } else if s.is_empty() {
    None
  } else {
    Some(s)
  }
}

/// True when `tag` exists and carries the expected build fingerprint (skip rebuild).
pub fn image_is_up_to_date(runtime: &str, tag: &str, fingerprint: &str) -> bool {
  image_inspect_fingerprint(runtime, tag).as_deref() == Some(fingerprint)
}

/// Pull a string label out of Apple `container image inspect` JSON.
///
/// Apple pretty-prints with spaces (`"key" : "value"`); docker/podman `--format` is compact
/// (`"key":"value"`). Match either so a fingerprint mismatch never falsely forces a rebuild.
fn parse_label_from_container_inspect(json: &str, key: &str) -> Option<String> {
  let key_pat = format!(r#""{key}""#);
  let key_at = json.find(&key_pat)?;
  let after_key = &json[key_at + key_pat.len()..];
  let colon = after_key.find(':')?;
  let after_colon = after_key[colon + 1..].trim_start();
  let rest = after_colon.strip_prefix('"')?;
  let end = rest.find('"')?;
  Some(rest[..end].to_string())
}

/// The host user's numeric UID/GID (via `id -u` / `id -g`), so the container's
/// `agent` user can own the files it writes into the mount. Falls back to
/// 1000:1000 if `id` is unavailable.
pub fn host_ids() -> (u32, u32) {
  (id_value("-u").unwrap_or(1000), id_value("-g").unwrap_or(1000))
}

fn id_value(flag: &str) -> Option<u32> {
  let out = std::process::Command::new("id").arg(flag).output().ok()?;
  out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().parse().ok()).flatten()
}

/// Status of one scsh image on the host runtime — for `scsh build-images` and the
/// dashboard's Setup / images panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageStatus {
  /// Display name: `base`, or the harness name (`opencode`, `claude`, …).
  pub name: String,
  pub tag: String,
  /// The image exists on the runtime, whatever its fingerprint.
  pub exists: bool,
  /// The image exists AND its fingerprint label matches the embedded Dockerfile.
  pub up_to_date: bool,
  /// Creation time (shortened RFC3339), when the runtime reports one (docker/podman).
  pub created: Option<String>,
  /// Human-readable size, when the runtime reports one (docker/podman).
  pub size: Option<String>,
}

/// One status row per scsh image: the shared base first, then every harness image,
/// each compared against the fingerprint the embedded Dockerfile would produce today.
pub fn image_statuses(runtime: &str) -> Vec<ImageStatus> {
  // Fingerprints must match what `run` / `build-images` actually build (Apple gets a
  // comment-stripped Dockerfile under the gRPC header limit).
  let df = dockerfile_for_runtime(runtime);
  let (uid, gid) = host_ids();
  let tz = host_timezone();
  let base_fp = base_image_fingerprint(&df, uid, gid, &tz);
  let mut out = vec![image_status_of(runtime, "base", BASE_IMAGE_TAG, &base_fp)];
  for h in crate::config::Harness::ALL {
    let spec = image_build_spec(h, &df, uid, gid, &tz);
    out.push(image_status_of(runtime, h.as_str(), &spec.tag, &spec.fingerprint));
  }
  out
}

fn image_status_of(runtime: &str, name: &str, tag: &str, expected_fp: &str) -> ImageStatus {
  let actual = image_inspect_fingerprint(runtime, tag);
  // A labelless (pre-scsh or hand-built) image answers inspect but yields no fingerprint —
  // it exists, it is just never up to date.
  let exists = actual.is_some() || image_exists(runtime, tag);
  let up_to_date = actual.as_deref() == Some(expected_fp);
  let (created, size) = if exists { image_created_size(runtime, tag) } else { (None, None) };
  ImageStatus { name: name.into(), tag: tag.into(), exists, up_to_date, created, size }
}

fn image_exists(runtime: &str, tag: &str) -> bool {
  std::process::Command::new(runtime)
    .args(["image", "inspect", tag])
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .status()
    .map(|s| s.success())
    .unwrap_or(false)
}

/// Creation time + human size for an image. docker/podman report both via `--format`;
/// Apple `container` has no such formatter, so both stay `None` there.
fn image_created_size(runtime: &str, tag: &str) -> (Option<String>, Option<String>) {
  if runtime == "container" {
    return (None, None);
  }
  let out =
    std::process::Command::new(runtime).args(["image", "inspect", tag, "--format", "{{.Created}}\t{{.Size}}"]).output();
  let Ok(out) = out else { return (None, None) };
  if !out.status.success() {
    return (None, None);
  }
  parse_created_size(&String::from_utf8_lossy(&out.stdout))
}

/// Parse one `{{.Created}}\t{{.Size}}` inspect line into (short timestamp, human size).
fn parse_created_size(line: &str) -> (Option<String>, Option<String>) {
  let mut parts = line.trim().splitn(2, '\t');
  let created = parts.next().filter(|s| !s.is_empty()).map(short_created);
  let size = parts.next().and_then(|s| s.trim().parse::<u64>().ok()).map(format_image_size);
  (created, size)
}

/// Trim an RFC3339 timestamp to whole seconds: `2026-07-05T01:02:03.123456789Z` →
/// `2026-07-05 01:02:03 UTC`. Anything shorter passes through unchanged.
fn short_created(ts: &str) -> String {
  if ts.len() >= 19 && ts.as_bytes()[10] == b'T' {
    format!("{} {} UTC", &ts[..10], &ts[11..19])
  } else {
    ts.to_string()
  }
}

/// Human-readable image size (base-1000, one decimal — matching `docker images` output).
fn format_image_size(bytes: u64) -> String {
  const UNITS: [&str; 4] = ["B", "kB", "MB", "GB"];
  let mut value = bytes as f64;
  let mut unit = 0;
  while value >= 1000.0 && unit + 1 < UNITS.len() {
    value /= 1000.0;
    unit += 1;
  }
  if unit == 0 {
    format!("{bytes}B")
  } else {
    format!("{value:.1}{}", UNITS[unit])
  }
}

/// Build argv for the stdin method: the Dockerfile is sent on stdin (`-`). `no_cache` adds
/// `--no-cache` so a forced rebuild re-runs every layer instead of no-op'ing on the cache.
/// Prefer [`build_command_context`] when recording a TUI cast — a PTY cannot feed stdin the
/// same way `Proc::run_with_stdin` does.
#[allow(clippy::too_many_arguments)]
pub fn build_command_stdin(
  runtime: &str, tag: &str, target: &str, uid: u32, gid: u32, tz: &str, fingerprint: &str, no_cache: bool,
) -> Vec<String> {
  let mut v = vec![runtime.into(), "build".into(), "-t".into(), tag.into(), "--target".into(), target.into()];
  if no_cache {
    v.push("--no-cache".into());
  }
  v.extend(build_args(uid, gid, tz));
  v.extend(build_labels(fingerprint));
  v.push("-".into());
  v
}

#[allow(clippy::too_many_arguments)]
pub fn build_command_context(
  runtime: &str, tag: &str, target: &str, context_dir: &str, uid: u32, gid: u32, tz: &str, fingerprint: &str,
  no_cache: bool,
) -> Vec<String> {
  let mut v = vec![runtime.into(), "build".into(), "-t".into(), tag.into(), "--target".into(), target.into()];
  if no_cache {
    v.push("--no-cache".into());
  }
  v.extend(build_args(uid, gid, tz));
  v.extend(build_labels(fingerprint));
  v.push(context_dir.into());
  v
}

/// True when the host has an `asciinema` CLI that can record a build's PTY (the same
/// ASCII-cinema path skills use inside the container).
pub fn asciinema_available() -> bool {
  std::process::Command::new("asciinema")
    .arg("--version")
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .status()
    .map(|s| s.success())
    .unwrap_or(false)
}

/// **Permanent** per-session artifact root: `$SCSH_HOME/sessions/<session>/`. EVERYTHING a
/// session produces — skill recordings, image-build casts, harness logs — lives under its
/// own session id, so one `ls` names a run's artifacts and one `rm -rf` (or `scsh gc`)
/// forgets exactly one run. Ordinary runs never delete these; reclaim with `scsh gc`.
pub fn host_sessions_dir() -> std::path::PathBuf {
  scsh_home().join("sessions")
}

/// Quota observed during real runs, newest per harness (`$SCSH_HOME/quota/`). Session
/// artifacts are per-session; this is account state, so it lives beside them, not inside one.
pub fn host_quota_dir() -> std::path::PathBuf {
  scsh_home().join("quota")
}

/// A session's recordings — skill casts and image-build casts alike
/// (`$SCSH_HOME/sessions/<session>/casts/`); annotation sidecars sit next to each cast.
pub fn session_casts_dir(session: &str) -> std::path::PathBuf {
  host_sessions_dir().join(session).join("casts")
}

/// A session's packed commit diffs — one self-contained packdiff review page per step that
/// brought commits into the caller's branch (`$SCSH_HOME/sessions/<session>/diffs/`).
pub fn session_diffs_dir(session: &str) -> std::path::PathBuf {
  host_sessions_dir().join(session).join("diffs")
}

/// A session's durable skill-result JSON (`$SCSH_HOME/sessions/<session>/results/`).
pub fn session_results_dir(session: &str) -> std::path::PathBuf {
  host_sessions_dir().join(session).join("results")
}

/// A session's preserved harness run logs (`$SCSH_HOME/sessions/<session>/logs/`).
pub fn session_logs_dir(session: &str) -> std::path::PathBuf {
  host_sessions_dir().join(session).join("logs")
}

/// Serializes tests that mutate process-global environment variables (`SCSH_HOME`, `HOME`):
/// Rust runs tests on threads in ONE process, so an unsynchronized `set_var` races every
/// concurrent reader. Take this guard in any test that sets either variable.
#[cfg(test)]
pub(crate) fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
  static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
  LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// scsh's durable home on the host (`$SCSH_HOME`, else `~/.scsh`, else a temp fallback).
/// Same root the daemon store and build casts already use.
pub fn scsh_home() -> std::path::PathBuf {
  if let Some(dir) = std::env::var_os("SCSH_HOME").filter(|s| !s.is_empty()) {
    return std::path::PathBuf::from(dir);
  }
  match std::env::var_os("HOME").filter(|s| !s.is_empty()) {
    Some(home) => std::path::PathBuf::from(home).join(".scsh"),
    None => std::env::temp_dir().join("scsh-home"),
  }
}

/// One harness image scsh may build from the shared Dockerfile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageBuildSpec {
  pub harness: Harness,
  pub tag: String,
  pub target: String,
  pub fingerprint: String,
}

pub fn image_build_spec(harness: Harness, dockerfile: &str, uid: u32, gid: u32, tz: &str) -> ImageBuildSpec {
  let target = image_target(harness);
  ImageBuildSpec {
    harness,
    tag: image_tag(harness),
    target: target.to_string(),
    fingerprint: image_build_fingerprint(dockerfile, target, uid, gid, tz),
  }
}

/// True when the runtime exposes `buildx bake` (multi-target build in one command).
#[allow(dead_code)] // retained for tests; runs build base then per-harness instead.
pub fn runtime_supports_bake(runtime: &str) -> bool {
  std::process::Command::new(runtime)
    .args(["buildx", "version"])
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .status()
    .map(|s| s.success())
    .unwrap_or(false)
}

/// Build argv for one `buildx bake` that tags every listed harness target.
#[allow(dead_code)] // retained for tests; runs build base then per-harness instead.
pub fn build_command_bake(runtime: &str, bake_targets: &[String]) -> Vec<String> {
  let mut v = vec![runtime.into(), "buildx".into(), "bake".into(), "--load".into(), "-f".into(), "-".into()];
  v.extend(bake_targets.iter().cloned());
  v
}

/// JSON bake definition: one context dir, multiple Dockerfile `--target`s sharing `scsh-base`.
#[allow(dead_code)] // retained for tests; runs build base then per-harness instead.
pub fn bake_definition_json(context_dir: &str, specs: &[ImageBuildSpec], uid: u32, gid: u32, tz: &str) -> String {
  use crate::json::quote;
  let mut entries = Vec::with_capacity(specs.len());
  for spec in specs {
    entries.push(format!(
      r#"    {}: {{
      "context": {},
      "dockerfile": "Dockerfile",
      "target": {},
      "tags": [{}],
      "args": {{
        "AGENT_UID": "{uid}",
        "AGENT_GID": "{gid}",
        "TZ": {}
      }},
      "labels": {{
        {}: {}
      }}
    }}"#,
      quote(&spec.target),
      quote(context_dir),
      quote(&spec.target),
      quote(&spec.tag),
      quote(tz),
      quote(BUILD_FINGERPRINT_LABEL),
      quote(&spec.fingerprint),
    ));
  }
  format!("{{\n  \"target\": {{\n{}\n  }}\n}}", entries.join(",\n"))
}

/// How the caller repo reaches the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoMountMode {
  /// Linux-friendly path: bind-mount the host run dir at [`AGENT_REPO`].
  Full,
  /// macOS Apple Container: repo is cloned inside the container from a host git daemon;
  /// only the gitignored `tmp/` tree is bind-mounted for results and forwarded auth.
  TmpOnly,
}

/// Run argv: run the freshly built image, removing the container afterwards. For
/// rootless podman, `--userns=keep-id` maps the host UID to the same UID inside the
/// container so the `agent` user can read/write the mount; docker (and Apple
/// `container`) map the UID directly and need no such flag.
#[allow(clippy::too_many_arguments)]
pub fn run_command(
  runtime: &str, tag: &str, run_dir: &str, name: &str, memory: Option<&MemoryLimit>, tmpfs: &crate::config::TmpfsLimit,
  env: &[(String, String)], volumes: &[(&str, &str)], key_channel: Option<&str>, command: &str,
  repo_mount: RepoMountMode,
) -> Vec<String> {
  let mut v = vec![runtime.into(), "run".into(), "--rm".into(), "--name".into(), name.into()];
  if let Some(memory) = memory {
    v.push("--memory".into());
    v.push(memory.as_str().into());
  } else if runtime == "container" {
    v.push("--memory".into());
    v.push(APPLE_CONTAINER_MEMORY.into());
  }
  // Ephemeral /tmp for every harness. The repository mount is never scratch, and the
  // VM root disk is not either: Claude's Bash capture dir and every other CLI's
  // temp files land here and disappear with the container.
  v.push("--tmpfs".into());
  v.push(tmpfs.mount_arg());
  if runtime == "podman" {
    v.push("--userns=keep-id".into());
  }
  for (key, value) in env {
    v.push("-e".into());
    v.push(format!("{key}={value}"));
  }
  for (host, mount) in volumes {
    v.push("-v".into());
    v.push(format!("{host}:{mount}"));
  }
  if let Some(host) = key_channel {
    v.push("-v".into());
    v.push(format!("{host}:{RUN_KEYS_DIR}:ro"));
  }
  match repo_mount {
    RepoMountMode::Full => {
      v.push("-v".into());
      v.push(format!("{run_dir}:{AGENT_REPO}"));
    }
    RepoMountMode::TmpOnly => {
      v.push("-v".into());
      v.push(format!("{run_dir}/tmp:{AGENT_REPO}/tmp"));
    }
  }
  v.push(tag.into());
  v.push("/bin/sh".into());
  v.push("-c".into());
  v.push(command.into());
  v
}

/// What `inspect` could establish. A failed inspection is not proof the container is gone:
/// deleting a host mount while the guest might still have it open is the race cleanup exists
/// to avoid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerProbe {
  Present,
  Absent,
  Unknown,
}

/// How long one runtime CLI call (inspect, kill, delete) may run during cleanup.
/// A hung daemon socket must not stall job completion or the prune tick.
pub const CLEANUP_COMMAND_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// Run `cmd` and return its output, or an error if it cannot start or exceeds `deadline`.
pub fn command_output(cmd: &mut Command, deadline: std::time::Duration) -> Result<std::process::Output, String> {
  use std::io::Read;
  use std::process::Stdio;
  if deadline.is_zero() {
    return Err("cleanup deadline exceeded".into());
  }
  cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
  #[cfg(unix)]
  {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
  }
  let mut child = cmd.spawn().map_err(|e| format!("could not start: {e}"))?;
  // Drain while the process runs: inspect output can exceed a pipe's capacity.
  let drain = |mut pipe: Box<dyn Read + Send>| {
    std::thread::spawn(move || {
      let mut bytes = Vec::new();
      let result = pipe.read_to_end(&mut bytes);
      result.map(|_| bytes)
    })
  };
  let stdout = drain(Box::new(child.stdout.take().expect("piped stdout")));
  let stderr = drain(Box::new(child.stderr.take().expect("piped stderr")));
  let started = std::time::Instant::now();
  let status = loop {
    match child.try_wait() {
      Ok(Some(status)) if stdout.is_finished() && stderr.is_finished() => break Ok(status),
      Ok(_) if started.elapsed() >= deadline => {
        crate::ui::signals::signal_child_group(child.id(), "KILL");
        let _ = child.kill();
        let _ = child.wait();
        break Err(format!("timed out after {:.1}s", deadline.as_secs_f64()));
      }
      Ok(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
      Err(e) => {
        crate::ui::signals::signal_child_group(child.id(), "KILL");
        let _ = child.kill();
        let _ = child.wait();
        break Err(e.to_string());
      }
    }
  }?;
  let read = |thread: std::thread::JoinHandle<std::io::Result<Vec<u8>>>| {
    thread.join().map_err(|_| "output reader panicked".to_string())?.map_err(|e| e.to_string())
  };
  Ok(std::process::Output { status, stdout: read(stdout)?, stderr: read(stderr)? })
}

/// Classify one `inspect` result. `spawned` is false when the runtime binary could not be run.
///
/// Absence is a positive claim. Apple `container` reports either exit 0 and `[]`, or
/// `Error: container not found: NAME`. Docker says `no such object` or `no such container`. Podman says `no such container`
/// or `no container with name or id`. A socket error (`no such file or directory`) is not
/// evidence that a container is absent.
pub fn classify_inspect(runtime: &str, spawned: bool, status_ok: bool, stdout: &str, stderr: &str) -> ContainerProbe {
  if !spawned {
    return ContainerProbe::Unknown;
  }
  let body = stdout.trim();
  if status_ok {
    return if body == "[]" {
      ContainerProbe::Absent
    } else if matches!(crate::json::parse(body), Ok(crate::json::Value::Array(values)) if !values.is_empty()) {
      ContainerProbe::Present
    } else {
      ContainerProbe::Unknown
    };
  }
  if missing_container_message(runtime, stdout, stderr) {
    ContainerProbe::Absent
  } else {
    ContainerProbe::Unknown
  }
}

fn missing_container_message(runtime: &str, stdout: &str, stderr: &str) -> bool {
  let blob = format!("{stdout}\n{stderr}").to_ascii_lowercase();
  blob.lines().any(|line| match runtime {
    "docker" => {
      line.starts_with("error: no such object:")
        || line.starts_with("error: no such container:")
        || line.starts_with("error response from daemon: no such container:")
    }
    "podman" => {
      line.starts_with("error: no such object:")
        || line.starts_with("error: no such container:")
        || (line.starts_with("error: no container with name or id ") && line.ends_with(": no such container"))
    }
    "container" => line.starts_with("error: container not found:"),
    _ => false,
  })
}

/// docker, podman, and Apple `container` all support `inspect <name>`. Apple exits 0 with
/// an empty `[]` for a missing container.
pub fn container_probe(runtime: &str, name: &str) -> ContainerProbe {
  container_probe_until(runtime, name, std::time::Instant::now() + CLEANUP_COMMAND_DEADLINE)
}

pub fn container_probe_until(runtime: &str, name: &str, deadline: std::time::Instant) -> ContainerProbe {
  if name.is_empty() {
    return ContainerProbe::Absent;
  }
  match command_output(
    Command::new(runtime).args(["inspect", name]),
    deadline.saturating_duration_since(std::time::Instant::now()),
  ) {
    Ok(out) => classify_inspect(
      runtime,
      true,
      out.status.success(),
      &String::from_utf8_lossy(&out.stdout),
      &String::from_utf8_lossy(&out.stderr),
    ),
    Err(_) => ContainerProbe::Unknown,
  }
}

/// Probe every runtime scsh might use — for orphan prune jobs with no runtime recorded.
/// Unknown on any installed runtime blocks a delete; a missing binary does not count as absent.
pub fn container_probe_any(name: &str) -> ContainerProbe {
  let mut saw_runtime = false;
  let mut saw_unknown = false;
  for rt in runtime_candidates(cfg!(target_os = "macos")) {
    if which(rt).is_none() {
      continue;
    }
    saw_runtime = true;
    match container_probe(rt, name) {
      ContainerProbe::Present => return ContainerProbe::Present,
      ContainerProbe::Unknown => saw_unknown = true,
      ContainerProbe::Absent => {}
    }
  }
  if !saw_runtime || saw_unknown {
    ContainerProbe::Unknown
  } else {
    ContainerProbe::Absent
  }
}

pub fn opencode_auth_in(xdg_data_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
  let base = match xdg_data_home {
    Some(x) if !x.is_empty() => PathBuf::from(x),
    _ => PathBuf::from(home?).join(".local").join("share"),
  };
  Some(base.join("opencode").join("auth.json"))
}

/// Host opencode config dir (`$XDG_CONFIG_HOME/opencode` or `~/.config/opencode`).
pub fn opencode_config_dir(xdg_config_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
  let base = match xdg_config_home {
    Some(x) if !x.is_empty() => PathBuf::from(x),
    _ => PathBuf::from(home?).join(".config"),
  };
  Some(base.join("opencode"))
}

pub fn opencode_config_json_in(xdg_config_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
  let path = opencode_config_dir(xdg_config_home, home)?.join("opencode.json");
  path.is_file().then_some(path)
}

pub fn opencode_config_jsonc_in(xdg_config_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
  let path = opencode_config_dir(xdg_config_home, home)?.join("opencode.jsonc");
  path.is_file().then_some(path)
}

pub fn opencode_auth_ready() -> bool {
  opencode_auth_in(std::env::var_os("XDG_DATA_HOME").as_deref(), std::env::var_os("HOME").as_deref())
    .is_some_and(|p| p.is_file())
}

/// If the opencode provider that `model` uses logs in via an OAuth token that has EXPIRED, return
/// that provider's name. An expired OAuth login (e.g. the ChatGPT-plan `openai` provider) makes
/// opencode silently stop responding — the run would hang instead of failing — so scsh checks the
/// `expires` in `~/.local/share/opencode/auth.json` up front and refuses with a re-login message.
/// `None` when the provider uses a non-expiring API key, is absent, or the token is still valid.
pub fn opencode_expired_provider(model: &str) -> Option<String> {
  let provider = opencode_model_provider(model);
  let path = opencode_auth_in(std::env::var_os("XDG_DATA_HOME").as_deref(), std::env::var_os("HOME").as_deref())?;
  let crate::json::Value::Object(obj) = crate::json::parse(&std::fs::read_to_string(&path).ok()?).ok()? else {
    return None;
  };
  let crate::json::Value::Object(fields) = obj.iter().find(|(k, _)| k == provider).map(|(_, v)| v)? else {
    return None;
  };
  let field = |name: &str| fields.iter().find(|(k, _)| k == name).map(|(_, v)| v);
  // Only OAuth logins expire; a `type: "api"` static key never does.
  match field("type") {
    Some(crate::json::Value::String(s)) if s == "oauth" => {}
    _ => return None,
  }
  let expires_ms = match field("expires") {
    Some(crate::json::Value::Number(n)) => *n,
    _ => return None,
  };
  let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
  (expires_ms < now_ms as f64).then(|| provider.to_string())
}

pub fn claude_oauth_token() -> Option<String> {
  std::env::var(CLAUDE_OAUTH_TOKEN_ENV).ok().filter(|s| !s.is_empty())
}

fn claude_credentials_path_on_host() -> Option<PathBuf> {
  let home = std::env::var_os("HOME")?;
  let path = PathBuf::from(home).join(".claude").join(".credentials.json");
  path.is_file().then_some(path)
}

/// `~/.claude/.credentials.json`, when it still holds a login.
pub fn claude_credentials_file_on_host() -> Option<PathBuf> {
  claude_credentials_path_on_host()
    .filter(|path| std::fs::read_to_string(path).map(|blob| claude_credentials_have_login(&blob)).unwrap_or(false))
}

/// The credentials JSON scsh forwards into Claude containers: the host file, else the macOS
/// keychain item. `None` when neither holds a login.
pub fn claude_credentials_blob_on_host() -> Option<String> {
  claude_host_login().ok()
}

/// Where the host keeps a Claude login with its tokens blanked — what `claude` leaves behind
/// once it is logged out — when no usable login sits beside it.
pub fn claude_logged_out_login_on_host() -> Option<&'static str> {
  claude_host_login().err().flatten()
}

fn claude_host_login() -> Result<String, Option<&'static str>> {
  let file = claude_credentials_path_on_host().map(|path| std::fs::read_to_string(path).unwrap_or_default());
  pick_claude_login(file, claude_keychain_item)
}

/// The first of the credentials file and the keychain item that holds a login, or else where a
/// logged-out one sits (`None` when the host has neither). The keychain is read only when the
/// file holds no login.
fn pick_claude_login(
  file: Option<String>, keychain: impl FnOnce() -> Option<String>,
) -> Result<String, Option<&'static str>> {
  if let Some(blob) = file.as_ref().filter(|blob| claude_credentials_have_login(blob)) {
    return Ok(blob.clone());
  }
  match keychain() {
    Some(blob) if claude_credentials_have_login(&blob) => Ok(blob),
    _ if file.is_some() => Err(Some("~/.claude/.credentials.json")),
    Some(_) => Err(Some("the macOS keychain")),
    None => Err(None),
  }
}

/// Whether the host has credentials containers can use: `CLAUDE_CODE_OAUTH_TOKEN`,
/// `~/.claude/.credentials.json`, or the macOS login keychain.
pub fn claude_container_auth_ready() -> bool {
  claude_oauth_token().is_some() || claude_credentials_blob_on_host().is_some()
}

/// The `SCSH_NO_<HARNESS>_AUTH` variable that withholds `harness`'s host login from containers.
fn auth_opt_out_env(harness: Harness) -> &'static str {
  match harness {
    Harness::Opencode => "SCSH_NO_OPENCODE_AUTH",
    Harness::Claude | Harness::ClaudeHeadless => "SCSH_NO_CLAUDE_AUTH",
    Harness::Codex | Harness::CodexHeadless => "SCSH_NO_CODEX_AUTH",
    Harness::Grok => "SCSH_NO_GROK_AUTH",
    Harness::Cursor => "SCSH_NO_CURSOR_AUTH",
    Harness::Cline | Harness::ClineHeadless => "SCSH_NO_CLINE_AUTH",
  }
}

/// Whether credential forwarding for `harness` is enabled (on unless `SCSH_NO_<HARNESS>_AUTH`).
pub fn auth_forwarding_enabled(harness: Harness) -> bool {
  !matches!(std::env::var(auth_opt_out_env(harness)).ok().as_deref(), Some("1") | Some("true"))
}

/// The environment key that still reaches `harness`'s containers when its opt-out withholds the
/// host login files. Cline's opt-out withholds its key too, and opencode has no key.
fn key_despite_opt_out(harness: Harness) -> Option<&'static str> {
  match harness {
    Harness::Claude | Harness::ClaudeHeadless => Some(CLAUDE_OAUTH_TOKEN_ENV),
    Harness::Codex | Harness::CodexHeadless => Some(OPENAI_API_KEY_ENV),
    Harness::Grok => Some(XAI_API_KEY_ENV),
    Harness::Cursor => Some(CURSOR_API_KEY_ENV),
    Harness::Opencode | Harness::Cline | Harness::ClineHeadless => None,
  }
}

/// Local login preflight for the Setup tab — never includes secret values, only safe labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginPreflight {
  /// `found`, `expired`, `missing`, or `disabled`.
  pub status: &'static str,
  /// Short browser-safe label (e.g. "Found via ~/.codex/auth.json").
  pub label: String,
  /// Actionable next step when not found.
  pub hint: String,
}

/// Abbreviate a path under `$HOME` to `~/…` for display; other paths render as-is.
/// Several harnesses store credentials in a file literally named `auth.json`, so labels
/// must carry the owning directory to be distinguishable.
pub fn display_path_with_home_tilde(path: &Path) -> String {
  if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
    if let Ok(rest) = path.strip_prefix(&home) {
      return format!("~/{}", rest.display());
    }
  }
  path.display().to_string()
}

fn found_via_file_label(path: &Path) -> String {
  format!("Found via {}", display_path_with_home_tilde(path))
}

/// Host credential detection for Setup: presence/expiry/opt-out only — not proof of model access.
pub fn harness_login_preflight(harness: Harness) -> LoginPreflight {
  if !auth_forwarding_enabled(harness) {
    let env = auth_opt_out_env(harness);
    return LoginPreflight {
      status: "disabled",
      label: "Disabled".into(),
      hint: format!("Unset {env} to forward host credentials into containers"),
    };
  }
  match harness {
    Harness::Opencode => {
      let auth = opencode_auth_in(std::env::var_os("XDG_DATA_HOME").as_deref(), std::env::var_os("HOME").as_deref())
        .filter(|p| p.is_file());
      if let Some(path) = auth {
        LoginPreflight { status: "found", label: found_via_file_label(&path), hint: String::new() }
      } else {
        LoginPreflight {
          status: "missing",
          label: "Missing".into(),
          hint: "Run `opencode auth login` on the host".into(),
        }
      }
    }
    Harness::Claude | Harness::ClaudeHeadless => {
      if claude_oauth_token().is_some() {
        LoginPreflight { status: "found", label: "Found via CLAUDE_CODE_OAUTH_TOKEN".into(), hint: String::new() }
      } else if let Some(path) = claude_credentials_file_on_host() {
        LoginPreflight { status: "found", label: found_via_file_label(&path), hint: String::new() }
      } else if claude_keychain_credentials_json().is_some() {
        LoginPreflight { status: "found", label: "Found via keychain".into(), hint: String::new() }
      } else if let Some(place) = claude_logged_out_login_on_host() {
        LoginPreflight {
          status: "expired",
          label: format!("Logged out (no tokens in {place})"),
          hint: "Log in with `claude`, or run `claude setup-token` and export CLAUDE_CODE_OAUTH_TOKEN".into(),
        }
      } else {
        LoginPreflight {
          status: "missing",
          label: "Missing".into(),
          hint: "Log in with `claude`, or run `claude setup-token` and export CLAUDE_CODE_OAUTH_TOKEN".into(),
        }
      }
    }
    Harness::Codex | Harness::CodexHeadless => {
      if let Some(path) = codex_auth_file_on_host() {
        LoginPreflight { status: "found", label: found_via_file_label(&path), hint: String::new() }
      } else if std::env::var(OPENAI_API_KEY_ENV).map(|v| !v.is_empty()).unwrap_or(false) {
        LoginPreflight { status: "found", label: "Found via OPENAI_API_KEY".into(), hint: String::new() }
      } else {
        LoginPreflight {
          status: "missing",
          label: "Missing".into(),
          hint: "Run `codex login`, or export OPENAI_API_KEY".into(),
        }
      }
    }
    Harness::Grok => {
      if !grok_container_auth_ready() {
        LoginPreflight {
          status: "missing",
          label: "Missing".into(),
          hint: "Run `grok login`, or export XAI_API_KEY".into(),
        }
      } else if grok_auth_expired() {
        LoginPreflight {
          status: "expired",
          label: "Expired".into(),
          hint: "Run `grok` on the host and sign in again".into(),
        }
      } else if let Some(path) = grok_auth_file_on_host() {
        LoginPreflight { status: "found", label: found_via_file_label(&path), hint: String::new() }
      } else {
        LoginPreflight { status: "found", label: "Found via XAI_API_KEY".into(), hint: String::new() }
      }
    }
    Harness::Cline | Harness::ClineHeadless => {
      if std::env::var(CLINE_API_KEY_ENV).map(|v| !v.trim().is_empty()).unwrap_or(false) {
        LoginPreflight { status: "found", label: "Found via CLINE_API_KEY".into(), hint: String::new() }
      } else if cline_providers_file_on_host().is_some() && cline_api_key().is_some() {
        LoginPreflight {
          status: "found",
          label: "Found via ~/.cline/data/settings/providers.json".into(),
          hint: String::new(),
        }
      } else if cline_api_key().is_some() {
        LoginPreflight { status: "found", label: "Found via ~/.env".into(), hint: String::new() }
      } else {
        LoginPreflight {
          status: "missing",
          label: "Missing".into(),
          hint: "Export CLINE_API_KEY, or run `cline auth`".into(),
        }
      }
    }
    Harness::Cursor => {
      if cursor_api_key().is_some() {
        LoginPreflight { status: "found", label: "Found via CURSOR_API_KEY".into(), hint: String::new() }
      } else if cursor_auth_file_on_host().is_some() {
        LoginPreflight { status: "found", label: "Found via auth.json".into(), hint: String::new() }
      } else if cursor_keychain_access_token().is_some() {
        LoginPreflight { status: "found", label: "Found via keychain".into(), hint: String::new() }
      } else {
        LoginPreflight {
          status: "missing",
          label: "Missing".into(),
          hint: "Run `cursor agent login`, or export CURSOR_API_KEY".into(),
        }
      }
    }
  }
}

pub fn check_harness_host(harness: Harness) -> Result<(), String> {
  // The opt-out withholds the login files, so only an environment key can still reach the
  // container. Without one, the harness would start logged out; report it unavailable here.
  if !auth_forwarding_enabled(harness) {
    let opt_out = auth_opt_out_env(harness);
    let name = harness.agent().as_str();
    return match key_despite_opt_out(harness) {
      Some(key) if std::env::var(key).is_ok_and(|value| !value.is_empty()) => Ok(()),
      Some(key) => Err(format!("{name} harness unavailable ({opt_out} withholds its host login and {key} is not set)")),
      None => Err(format!("{name} harness unavailable ({opt_out} withholds its credentials from containers)")),
    };
  }
  check_harness_login(harness)
}

/// The host login check proper: whether forwarding would give the container a usable login.
fn check_harness_login(harness: Harness) -> Result<(), String> {
  match harness {
    Harness::Opencode => {
      if opencode_auth_ready() {
        Ok(())
      } else {
        Err("opencode harness unavailable (auth not found at ~/.local/share/opencode/auth.json — run `opencode auth login`)".into())
      }
    }
    Harness::Claude | Harness::ClaudeHeadless => {
      if claude_container_auth_ready() {
        Ok(())
      } else if let Some(place) = claude_logged_out_login_on_host() {
        Err(format!(
          "claude harness unavailable (the host claude login expired or was logged out: {place} holds it with \
           no tokens — log in with `claude`, or run `claude setup-token` and export CLAUDE_CODE_OAUTH_TOKEN)"
        ))
      } else {
        Err(
          "claude harness unavailable (no CLAUDE_CODE_OAUTH_TOKEN, no ~/.claude/.credentials.json, and no macOS \
           keychain credentials — log in with `claude`, or run `claude setup-token` and export CLAUDE_CODE_OAUTH_TOKEN)"
            .into(),
        )
      }
    }
    Harness::Codex | Harness::CodexHeadless => {
      if codex_container_auth_ready() {
        Ok(())
      } else {
        Err(
          "codex harness unavailable (no ~/.codex/auth.json and OPENAI_API_KEY is not set \
           — run `codex login`, or export OPENAI_API_KEY in your shell)"
            .into(),
        )
      }
    }
    Harness::Grok => {
      if !grok_container_auth_ready() {
        Err(
          "grok harness unavailable (no ~/.grok/auth.json and XAI_API_KEY is not set \
           — run `grok login` (or `grok login --device-auth`), or export XAI_API_KEY in your shell)"
            .into(),
        )
      } else if grok_auth_expired() {
        // The interactive Build TUI can't refresh a lapsed session non-interactively — it would
        // demand a browser sign-in that can't be clicked inside the container.
        Err(
          "grok login has expired — run `grok` on the host and sign in, then re-run \
           (its interactive session must be refreshed on the host; the container can't do it)"
            .into(),
        )
      } else {
        Ok(())
      }
    }
    Harness::Cline | Harness::ClineHeadless => {
      if cline_api_key().is_some() {
        Ok(())
      } else {
        Err(
          "cline harness unavailable (no CLINE_API_KEY, no ~/.cline/data/settings/providers.json key, \
           and no CLINE_API_KEY in ~/.env — export CLINE_API_KEY, or run `cline auth`)"
            .into(),
        )
      }
    }
    Harness::Cursor => {
      if cursor_container_auth_ready() {
        Ok(())
      } else {
        Err(
          "cursor harness unavailable (no cursor auth on host — run `cursor agent login`, \
           or export CURSOR_API_KEY in your shell)"
            .into(),
        )
      }
    }
  }
}

/// Host-side opencode model list, loaded once per `scsh run` when needed.
pub struct OpencodeModelProbe {
  available: Option<std::collections::HashSet<String>>,
}

impl OpencodeModelProbe {
  /// Run `opencode models <provider>` for each provider required by **selected** skills'
  /// explicit opencode models (profile-scoped — not every model in `.scsh.yml`).
  pub fn for_selected(skills: &[crate::config::ResolvedInvocation]) -> Self {
    let requested = requested_opencode_models(skills);
    if requested.is_empty() {
      return Self { available: None };
    }
    if which("opencode").is_none() || !opencode_auth_ready() {
      return Self { available: None };
    }
    Self { available: Some(load_opencode_models_for(&requested).unwrap_or_default()) }
  }

  pub fn check_model(&self, model: &str) -> Result<(), String> {
    match &self.available {
      Some(set) if set.contains(model) => Ok(()),
      Some(_) => Err(format!("opencode model '{model}' not listed by `opencode models` on this host")),
      None => Ok(()),
    }
  }
}

/// Explicit opencode `model:` values on selected invocations (deduplicated).
fn requested_opencode_models(skills: &[crate::config::ResolvedInvocation]) -> std::collections::HashSet<String> {
  skills
    .iter()
    .filter(|s| s.harness == Harness::Opencode)
    .filter_map(|s| s.model.as_deref())
    .map(str::to_string)
    .collect()
}

/// Provider segment of an opencode model id (`openai/gpt-5.5` → `openai`).
fn opencode_model_provider(model: &str) -> &str {
  model.split('/').next().unwrap_or(model)
}

/// Unique providers for a set of requested model ids, stable order.
fn opencode_providers_for_models(models: &std::collections::HashSet<String>) -> Vec<String> {
  let mut providers: Vec<String> = models.iter().map(|m| opencode_model_provider(m).to_string()).collect();
  providers.sort_unstable();
  providers.dedup();
  providers
}

/// Harness auth plus, for opencode skills with an explicit `model:`, a host `opencode models` check.
pub fn check_skill_host(harness: Harness, model: Option<&str>, probe: &OpencodeModelProbe) -> Result<(), String> {
  check_harness_host(harness)?;
  if harness == Harness::Opencode {
    if let Some(m) = model {
      // An expired provider login would make opencode hang; surface it as a clear "log in again".
      if let Some(provider) = opencode_expired_provider(m) {
        return Err(format!(
          "opencode's '{provider}' login has expired — run `opencode auth login` on the host \
           (choose {provider}), then re-run"
        ));
      }
      probe.check_model(m)?;
    }
  }
  Ok(())
}

fn load_opencode_models_for(
  requested: &std::collections::HashSet<String>,
) -> Result<std::collections::HashSet<String>, String> {
  let mut all = std::collections::HashSet::new();
  for provider in opencode_providers_for_models(requested) {
    let output = std::process::Command::new("opencode")
      .args(["models", &provider])
      .output()
      .map_err(|e| format!("could not run `opencode models {provider}`: {e}"))?;
    if !output.status.success() {
      let stderr = String::from_utf8_lossy(&output.stderr);
      let detail = stderr.trim();
      let msg =
        if detail.is_empty() { format!("opencode models {provider} exited with an error") } else { detail.to_string() };
      return Err(msg);
    }
    all.extend(parse_opencode_models(&String::from_utf8_lossy(&output.stdout)));
  }
  Ok(all)
}

fn parse_opencode_models(stdout: &str) -> std::collections::HashSet<String> {
  stdout.lines().map(|line| line.trim()).filter(|line| !line.is_empty()).map(|line| line.to_string()).collect()
}

/// Volume mounts for a harness run. NONE of the harnesses need extra bind-mounts: every one
/// COPIES its auth/config into the run clone's gitignored `tmp/` (the images'
/// `CLAUDE_CONFIG_DIR` / `CODEX_HOME` / `GROK_HOME` / `CURSOR_CONFIG_DIR`, and opencode's
/// `XDG_DATA_HOME` / `XDG_CONFIG_HOME`), which rides along with the repo mount in both mount
/// modes — so no single-file bind mount (rejected by Docker Desktop on macOS) is ever used.
pub fn harness_volumes(_harness: Harness) -> Vec<(String, String)> {
  Vec::new()
}

/// Render an argv as a copy-pasteable shell command (for `scsh list --verbose`).
pub fn shell_join(args: &[String]) -> String {
  args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
}

pub(crate) fn shell_quote(s: &str) -> String {
  let safe = !s.is_empty()
    && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | ':' | '=' | '+'));
  if safe {
    s.to_string()
  } else {
    format!("'{}'", s.replace('\'', r"'\''"))
  }
}

// ---------------------------------------------------------------------------
// UTC timestamps and the /tmp run-dir / backup names
// ---------------------------------------------------------------------------

/// Convert a count of days since 1970-01-01 to a `(year, month, day)` triple in
/// the proleptic Gregorian calendar — Howard Hinnant's `civil_from_days`. This
/// is what lets scsh format a UTC timestamp with only the standard library.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
  let z = z + 719_468;
  let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
  let doe = z - era * 146_097; // [0, 146096]
  let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
  let y = yoe + era * 400;
  let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
  let mp = (5 * doy + 2) / 153; // [0, 11]
  let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
  let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32; // [1, 12]
  (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Format Unix `epoch_secs` as a UTC `YYYYMMDD-HHMMSS` stamp (no separators
/// beyond the dash), matching scsh's run-dir and backup naming convention.
pub fn format_utc_timestamp(epoch_secs: u64) -> String {
  let days = (epoch_secs / 86_400) as i64;
  let tod = epoch_secs % 86_400;
  let (h, mi, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);
  let (y, m, d) = civil_from_days(days);
  format!("{y:04}{m:02}{d:02}-{h:02}{mi:02}{s:02}")
}

/// Apple Containers (and Docker's normative pattern) cap container IDs at 64 characters.
pub const CONTAINER_ID_MAX_LEN: usize = 64;

/// Six lowercase `[a-z]` letters — the Apple-container run-dir stamp in place of UTC time.
pub fn random_nonce_6() -> String {
  let mut buf = [0u8; 6];
  let filled =
    std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut buf)).is_ok();
  if !filled {
    let nanos =
      std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0) as u64;
    let seed = nanos ^ ((std::process::id() as u64) << 32);
    for (i, b) in buf.iter_mut().enumerate() {
      *b = ((seed.wrapping_mul(1_103_515_245).wrapping_add(i as u64)) % 26) as u8;
    }
  }
  buf.iter().map(|b| (b'a' + (b % 26)) as char).collect()
}

/// Shorten `s` to at most `max_len` by keeping the start and end with `..` in the middle.
pub fn truncate_middle(s: &str, max_len: usize) -> String {
  if max_len == 0 {
    return String::new();
  }
  if s.len() <= max_len {
    return s.to_string();
  }
  if max_len <= 2 {
    return s.chars().take(max_len).collect();
  }
  let keep = max_len - 2;
  let first_k = keep.div_ceil(2);
  let last_n = keep / 2;
  let bytes = s.as_bytes();
  let first = &s[..first_k];
  let last = std::str::from_utf8(&bytes[bytes.len() - last_n..]).unwrap_or("");
  format!("{first}..{last}")
}

fn apple_container_run_dir_name_with_nonce(skill: &str, nonce: &str) -> String {
  let prefix = format!("scsh-{nonce}-run-");
  let budget = CONTAINER_ID_MAX_LEN.saturating_sub(prefix.len());
  let skill_part = truncate_middle(skill, budget);
  format!("{prefix}{skill_part}")
}

/// Whether `name` looks like a per-run scratch dir under `/tmp` (UTC stamp or Apple nonce).
pub fn is_scsh_run_dir_name(name: &str) -> bool {
  if !name.starts_with("scsh-") {
    return false;
  }
  if name.contains("-utc-run-") {
    return true;
  }
  let rest = match name.strip_prefix("scsh-") {
    Some(r) => r,
    None => return false,
  };
  let (nonce, _) = match rest.split_once("-run-") {
    Some(pair) => pair,
    None => return false,
  };
  nonce.len() == 6 && nonce.chars().all(|c| c.is_ascii_lowercase())
}

/// Name of the per-run scratch directory created under `/tmp`.
///
/// Docker/podman: `scsh-YYYYMMDD-HHMMSS-utc-run-<skill>`.
/// Apple `container`: `scsh-<nonce>-run-<skill>` (≤ [`CONTAINER_ID_MAX_LEN`] chars; the skill
/// segment is middle-truncated with `..` when needed).
pub fn run_dir_name(epoch_secs: u64, skill: &str, runtime: &str) -> String {
  let skill = sanitize_component(skill);
  if runtime == "container" {
    apple_container_run_dir_name_with_nonce(&skill, &random_nonce_6())
  } else {
    format!("scsh-{}-utc-run-{}", format_utc_timestamp(epoch_secs), skill)
  }
}

/// Name an existing file is moved to before scsh overwrites it with a fresh
/// result: `<name>.bak.YYYYMMDD-HHMMSS-utc`.
pub fn backup_name(file_name: &str, epoch_secs: u64) -> String {
  format!("{file_name}.bak.{}-utc", format_utc_timestamp(epoch_secs))
}

/// Sanitize a skill name into a filesystem-safe path component (lowercased,
/// non-`[a-z0-9._-]` mapped to `-`, edges trimmed). Empty input becomes `skill`.
/// Also used for the `scsh/incoming/<skill>-…` branch names (the same charset is a
/// valid git ref component).
pub fn sanitize_component(s: &str) -> String {
  let mapped: String = s
    .chars()
    .map(|c| {
      let c = c.to_ascii_lowercase();
      if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
        c
      } else {
        '-'
      }
    })
    .collect();
  let trimmed = mapped.trim_matches(|c| matches!(c, '.' | '_' | '-'));
  if trimmed.is_empty() {
    "skill".to_string()
  } else {
    trimmed.to_string()
  }
}

// ---------------------------------------------------------------------------
// Repo sync: host push IN, host fetch OUT (never GitHub from inside the container)
// ---------------------------------------------------------------------------

/// Bare repo directory name under a run dir — host `git push` target for push IN.
pub const TRANSPORT_BARE: &str = "transport.git";

/// Bare repo directory name under a run dir — container `git push` target for pull OUT.
pub const PULL_BARE: &str = "pull.git";

/// Container env: optional override for the host address of the per-run `git daemon`.
/// When unset, the container entry resolves it from `ip route` (default gateway).
pub const GIT_TRANSPORT_HOST_ENV: &str = "SCSH_GIT_HOST";

/// Container env: port for the per-run `git daemon`.
pub const GIT_TRANSPORT_PORT_ENV: &str = "SCSH_GIT_PORT";

/// Shell snippet run inside the container: host IP for the per-run git daemon.
/// Uses the container's default-route gateway (vmnet bridge on Apple Container).
/// `SCSH_GIT_HOST` overrides when set.
pub const GIT_TRANSPORT_HOST_SHELL: &str =
  "host=${SCSH_GIT_HOST:-$(ip -4 route show default 2>/dev/null | awk '{print $3; exit}')}";

/// Shell guard: fail fast when the gateway cannot be determined.
pub const GIT_TRANSPORT_HOST_GUARD: &str =
  "[ -n \"$host\" ] || { echo \"scsh: could not determine host gateway for git transport (set SCSH_GIT_HOST)\" >&2; exit 1; }";

/// Whether scsh moves git state via local push/fetch + git daemon instead of bind-mounting
/// `.git` across macOS→Linux (Apple Container). On macOS Apple Container this is always
/// enabled — bind-mounting `.git` corrupts objects. Elsewhere override with `SCSH_GIT_TRANSPORT=0|1`.
pub fn uses_git_transport(runtime: &str) -> bool {
  if cfg!(target_os = "macos") && runtime == "container" {
    return true;
  }
  match std::env::var("SCSH_GIT_TRANSPORT").ok().as_deref() {
    Some("0") | Some("false") => false,
    Some("1") | Some("true") => true,
    _ => false,
  }
}

/// Pick a free TCP port on all interfaces for a short-lived `git daemon`.
pub fn pick_ephemeral_port() -> Result<u16, String> {
  use std::net::TcpListener;
  let listener = TcpListener::bind("0.0.0.0:0").map_err(|e| format!("could not bind an ephemeral port: {e}"))?;
  listener.local_addr().map(|a| a.port()).map_err(|e| format!("could not read ephemeral port: {e}"))
}

/// `git clone` argv: host-side push IN when bind-mounting (Linux host → Linux container).
pub fn clone_command(src: &str, dst: &str) -> Vec<String> {
  vec!["git".into(), "clone".into(), src.into(), dst.into()]
}

/// `git fsck` argv: verify clone integrity after host-side push IN / clone.
pub fn fsck_command(repo: &str) -> Vec<String> {
  vec!["git".into(), "-C".into(), repo.into(), "fsck".into(), "--no-progress".into()]
}

/// Create an empty bare repository at `path` (parent dirs created as needed).
pub fn init_bare_repo(path: &Path) -> Result<(), String> {
  if path.is_dir() {
    return Ok(());
  }
  if let Some(parent) = path.parent() {
    std::fs::create_dir_all(parent).map_err(|e| format!("could not create {}: {e}", parent.display()))?;
  }
  crate::git_command()
    .args(["init", "--bare"])
    .arg(path)
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .status()
    .map(|s| s.success())
    .unwrap_or(false)
    .then_some(())
    .ok_or_else(|| format!("git init --bare failed for {}", path.display()))
}

/// Host push IN: mirror every local `refs/heads/*` branch into the bare transport repo.
/// Code-review prep uses `git branch -f main <base>`; pushing heads (not stale
/// `refs/remotes/origin/*`) ensures `origin/main..HEAD` resolves inside the container.
///
/// One push for all branches, with `--no-verify`: this is scsh copying the caller's repo,
/// not the caller publishing work, so the caller's `pre-push` hook must not run. A repo whose
/// hook runs its test suite otherwise ran it once per branch for every parallel run, and a
/// hook failing under that load failed the run before the agent started.
pub fn push_transport_refs(root: &Path, bare: &Path) -> Result<(), String> {
  init_bare_repo(bare)?;
  let bare_s = bare.to_string_lossy();
  let Some(heads) = git_stdout(root, &["for-each-ref", "--format=%(refname)", "refs/heads"]) else {
    return Err(format!("could not read local branches in {}", root.display()));
  };
  if heads.lines().all(|line| line.trim().is_empty()) {
    return Err(format!("no local branches to push from {}", root.display()));
  }
  if !git_ok(root, &["push", "--quiet", "--no-verify", &bare_s, "refs/heads/*:refs/heads/*"]) {
    return Err(format!("git push of the local branches to {} failed", bare.display()));
  }
  if let Some(branch) = git_stdout(root, &["rev-parse", "--abbrev-ref", "HEAD"]) {
    let branch = branch.trim();
    if !branch.is_empty() && branch != "HEAD" {
      let head_ref = format!("refs/heads/{branch}");
      if !git_bare_ok(bare, &["symbolic-ref", "HEAD", &head_ref]) {
        return Err(format!("could not set HEAD on {}", bare.display()));
      }
    }
  }
  Ok(())
}

/// Repoint the mainline branch to `sha` in a run's **bind-mounted clone**, so the
/// container's `origin/<branch>..HEAD` is exactly base-vs-HEAD. Runs after the clone has
/// materialized its local branches; `--force` because the branch already exists there.
pub fn pin_clone_base(clone: &Path, branch: &str, sha: &str) -> Result<(), String> {
  git_ok(clone, &["branch", "--force", branch, sha])
    .then_some(())
    .ok_or_else(|| format!("could not point {branch} at the base {sha} in the run clone"))
}

/// Repoint the mainline branch to `sha` in a run's **bare transport repo**, the Apple
/// Containers twin of [`pin_clone_base`]. Runs after [`push_transport_refs`] has
/// mirrored the host's heads, so this overwrites the branch that push just created.
pub fn pin_transport_base(bare: &Path, branch: &str, sha: &str) -> Result<(), String> {
  let refname = format!("refs/heads/{branch}");
  git_bare_ok(bare, &["update-ref", &refname, sha])
    .then_some(())
    .ok_or_else(|| format!("could not point {branch} at the base {sha} in {}", bare.display()))
}

/// Commit a single file into a bare repo's checked-out branch, on top of HEAD, so a container
/// that clones the transport sees it in its working tree. Previously used to place a synthetic
/// `SKILL.md` for harness-def runs; those now use [`crate::config::SkillDelivery::DirectPrompt`]
/// instead. Kept for git-transport callers that still need to inject a file without dirtying
/// the caller's repo. `commit_name`/`commit_email` identify the scaffolding commit (it lives
/// only in the throwaway transport repo and is never returned to the caller).
#[allow(dead_code)]
pub fn inject_file_into_bare(
  bare: &Path, rel_path: &str, content: &str, commit_name: &str, commit_email: &str,
) -> Result<(), String> {
  use std::io::Write;
  use std::process::Stdio;

  // Commits land on the branch HEAD points at, so the default clone checkout includes the file.
  let head_ref = git_stdout(bare, &["symbolic-ref", "HEAD"])
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
    .ok_or_else(|| format!("could not read HEAD of {}", bare.display()))?;

  // 1. Write the file content as a blob.
  let mut child = crate::git_command()
    .arg("-C")
    .arg(bare)
    .args(["hash-object", "-w", "--stdin"])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .spawn()
    .map_err(|e| format!("git hash-object: {e}"))?;
  child
    .stdin
    .take()
    .ok_or("git hash-object: no stdin")?
    .write_all(content.as_bytes())
    .map_err(|e| format!("git hash-object write: {e}"))?;
  let out = child.wait_with_output().map_err(|e| format!("git hash-object: {e}"))?;
  if !out.status.success() {
    return Err("git hash-object failed".into());
  }
  let blob = String::from_utf8_lossy(&out.stdout).trim().to_string();

  // 2. Build a tree = HEAD's tree + the new file, using a throwaway index (a bare repo has none).
  let index = bare.join("scsh-inject.index");
  let git_index = |args: &[&str]| -> Result<std::process::Output, String> {
    crate::git_command()
      .arg("-C")
      .arg(bare)
      .env("GIT_INDEX_FILE", &index)
      .args(args)
      .output()
      .map_err(|e| format!("git {}: {e}", args.join(" ")))
  };
  let build_tree = || -> Result<String, String> {
    let read = git_index(&["read-tree", &head_ref])?;
    if !read.status.success() {
      return Err("git read-tree failed".into());
    }
    let cacheinfo = format!("100644,{blob},{rel_path}");
    let add = git_index(&["update-index", "--add", "--cacheinfo", &cacheinfo])?;
    if !add.status.success() {
      return Err("git update-index failed".into());
    }
    let tree = git_index(&["write-tree"])?;
    if !tree.status.success() {
      return Err("git write-tree failed".into());
    }
    Ok(String::from_utf8_lossy(&tree.stdout).trim().to_string())
  };
  let tree = build_tree();
  let _ = std::fs::remove_file(&index); // clean up the throwaway index whatever happened
  let tree = tree?;

  // 3. Commit the tree on top of HEAD and move the branch to it. commit-tree needs an identity,
  // which the bare repo lacks, so pass it explicitly.
  let commit_out = crate::git_command()
    .arg("-C")
    .arg(bare)
    .args(["commit-tree", &tree, "-p", &head_ref, "-m", "scsh: add harness-definition skill body"])
    .env("GIT_AUTHOR_NAME", commit_name)
    .env("GIT_AUTHOR_EMAIL", commit_email)
    .env("GIT_COMMITTER_NAME", commit_name)
    .env("GIT_COMMITTER_EMAIL", commit_email)
    .output()
    .map_err(|e| format!("git commit-tree: {e}"))?;
  if !commit_out.status.success() {
    return Err("git commit-tree failed".into());
  }
  let commit = String::from_utf8_lossy(&commit_out.stdout).trim().to_string();

  if !git_ok(bare, &["update-ref", &head_ref, &commit]) {
    return Err(format!("could not update {head_ref} in {}", bare.display()));
  }
  Ok(())
}

/// Path scsh fetches commits from after a run: the run clone, or `pull.git` when git transport
/// moved the repo only inside the container.
pub fn commits_fetch_path(run_dir: &Path) -> PathBuf {
  let pull = run_dir.join(PULL_BARE);
  if pull.is_dir() {
    pull
  } else {
    run_dir.to_path_buf()
  }
}

/// Shell wrapper run inside the container before the harness: clone from the host git daemon,
/// materialize `origin/*` locals, optionally set commit identity, run the harness, optionally
/// push commits back to the host bare `pull.git`.
pub fn git_transport_entry(harness: &str, push_commits: bool, commit_name: &str, commit_email: &str) -> String {
  let mut script = format!(
    "set -e\n\
     {host_shell}\n\
     {host_guard}\n\
     git clone \"git://${{host}}:${{{port}}}/transport.git\" /home/agent/.scsh-clone\n\
     (cd /home/agent/.scsh-clone && tar -cf - .) | (cd {repo} && tar -xf -)\n\
     rm -rf /home/agent/.scsh-clone\n\
     cd {repo}\n\
     mkdir -p {repo}/tmp\n\
     git rev-parse --verify origin/main >/dev/null 2>&1 || {{ echo \"scsh: origin/main missing after git transport clone (point local main at the base commit)\" >&2; exit 1; }}\n\
     cur=$(git rev-parse --abbrev-ref HEAD)\n\
     for ref in $(git for-each-ref --format='%(refname:short)' refs/remotes/origin); do\n\
       branch=${{ref#origin/}}\n\
       [ \"$branch\" = HEAD ] && continue\n\
       [ \"$branch\" = \"$cur\" ] && continue\n\
       git branch --force \"$branch\" \"origin/$branch\" >/dev/null 2>&1 || true\n\
     done\n",
    host_shell = GIT_TRANSPORT_HOST_SHELL,
    host_guard = GIT_TRANSPORT_HOST_GUARD,
    port = GIT_TRANSPORT_PORT_ENV,
    repo = AGENT_REPO,
  );
  if push_commits {
    script.push_str(&format!(
      "git config user.email {}\ngit config user.name {}\n",
      shell_quote(commit_email),
      shell_quote(commit_name),
    ));
  }
  if push_commits {
    script.push_str(&push_commits_after(harness));
  } else {
    script.push_str(harness);
  }
  script
}

/// Run the harness, then push its commits to `pull.git`. The harness command ends in its own
/// `exit`, so it runs in a subshell: otherwise the push after it is never reached. The push
/// happens whatever the harness status, because the host decides from the result whether the
/// run succeeded. The harness status wins; a failed push is reported only when it was zero.
fn push_commits_after(harness: &str) -> String {
  format!(
    "harness_rc=0\n(\n{harness}\n) || harness_rc=$?\n\
     push_rc=0\ngit push \"git://${{host}}:${{{port}}}/pull.git\" HEAD || push_rc=$?\n\
     [ \"$harness_rc\" -ne 0 ] || harness_rc=$push_rc\n\
     exit \"$harness_rc\"",
    port = GIT_TRANSPORT_PORT_ENV,
  )
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
  crate::git_command()
    .arg("-C")
    .arg(dir)
    .args(args)
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .status()
    .map(|s| s.success())
    .unwrap_or(false)
}

fn git_bare_ok(bare: &Path, args: &[&str]) -> bool {
  crate::git_command()
    .arg("--git-dir")
    .arg(bare)
    .args(args)
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .status()
    .map(|s| s.success())
    .unwrap_or(false)
}

fn git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
  let out = crate::git_command().arg("-C").arg(dir).args(args).output().ok()?;
  out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Given the lines of `git for-each-ref --format='%(refname:short)'
/// refs/remotes/origin` and the clone's current branch, return the local branch
/// names to create so every remote branch becomes a local one. `origin/HEAD`
/// (the symbolic default pointer) and the already-checked-out branch are skipped.
pub fn local_branches_to_create(for_each_ref: &str, current_branch: &str) -> Vec<String> {
  let mut out = Vec::new();
  for line in for_each_ref.lines() {
    let line = line.trim();
    let branch = match line.strip_prefix("origin/") {
      Some(b) => b,
      None => continue,
    };
    if branch == "HEAD" || branch == current_branch || branch.is_empty() {
      continue;
    }
    if !out.iter().any(|b: &String| b == branch) {
      out.push(branch.to_string());
    }
  }
  out
}

/// The mainline branch names scsh recognizes, in preference order. Kept in one place so the
/// base a run pins and the workload `stats` measures can never disagree about which
/// branch is "main".
pub const MAINLINE_BRANCHES: [&str; 2] = ["main", "master"];

/// The branch a code review diffs against, given the lines of
/// `git for-each-ref --format='%(refname:short)' refs/heads`: `main` when the repository has
/// it, otherwise `master`. `--base` repoints exactly this branch inside the run clone,
/// so a reviewer's in-container `origin/main..HEAD` becomes base-vs-HEAD. Returns `None` when
/// the repository calls its mainline something else — the caller then refuses the run with an
/// actionable message instead of silently reviewing against the wrong base.
pub fn base_branch(for_each_ref: &str) -> Option<&'static str> {
  let has = |name: &str| for_each_ref.lines().any(|l| l.trim() == name);
  MAINLINE_BRANCHES.into_iter().find(|name| has(name))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn launch_limiter_never_exceeds_its_cap_and_serves_everyone() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let limiter = Arc::new(LaunchLimiter::new(3));
    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..20 {
      let (limiter, live, peak, done) = (limiter.clone(), live.clone(), peak.clone(), done.clone());
      handles.push(std::thread::spawn(move || {
        let _permit = limiter.acquire();
        let now = live.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(5));
        live.fetch_sub(1, Ordering::SeqCst);
        done.fetch_add(1, Ordering::SeqCst);
      }));
    }
    for h in handles {
      h.join().unwrap();
    }
    assert!(peak.load(Ordering::SeqCst) <= 3, "never more than the cap run at once");
    assert!(peak.load(Ordering::SeqCst) >= 2, "the cap is actually used in parallel");
    assert_eq!(done.load(Ordering::SeqCst), 20, "every waiter eventually acquires a permit");
  }

  #[test]
  fn scratch_paths_must_be_direct_children_of_an_allowed_root() {
    assert!(resolve_run_dir_root(Some(Path::new("relative"))).is_err());
    assert!(resolve_run_dir_root(Some(Path::new("/"))).is_err());
    let root = std::env::temp_dir().join(format!("scsh-scratch-test-{}", random_nonce_6()));
    std::fs::create_dir_all(root.join("nested")).unwrap();
    let canonical = resolve_run_dir_root(Some(&root)).unwrap();
    let name = "scsh-abcdef-run-review";
    assert!(valid_run_dir_path_in(&root.join(name), Some(&canonical)));
    assert!(!valid_run_dir_path_in(&root.join("nested").join(name), Some(&canonical)));
    assert!(!valid_run_dir_path_in(&root.join("unrelated"), Some(&canonical)));
    assert!(valid_run_dir_path_in(&Path::new(DEFAULT_RUN_DIR_ROOT).join(name), Some(&canonical)));
    std::fs::remove_dir_all(root).unwrap();
  }

  #[test]
  fn max_parallel_runs_reads_the_env_and_floors_at_one() {
    let key = "SCSH_MAX_PARALLEL_RUNS";
    let saved = std::env::var(key).ok();
    std::env::remove_var(key);
    assert_eq!(max_parallel_runs(), DEFAULT_MAX_PARALLEL_RUNS);
    std::env::set_var(key, "5");
    assert_eq!(max_parallel_runs(), 5);
    std::env::set_var(key, "0");
    assert_eq!(max_parallel_runs(), 1, "a zero or negative cap is clamped to one");
    std::env::set_var(key, "garbage");
    assert_eq!(max_parallel_runs(), DEFAULT_MAX_PARALLEL_RUNS);
    match saved {
      Some(v) => std::env::set_var(key, v),
      None => std::env::remove_var(key),
    }
  }
  use std::ffi::OsString;
  use std::sync::atomic::{AtomicUsize, Ordering};

  #[test]
  fn grok_expiry_compares_the_full_instant_not_just_the_date() {
    let auth = |ts: &str| format!("{{ \"other\": 1, \"expires_at\": \"{ts}\" }}");
    const NOON_ISH: u64 = 1_784_205_296; // 2026-07-16T12:34:56Z
                                         // Expired earlier TODAY: the date-granular check called this valid all day.
    assert!(grok_expires_at_lapsed(&auth("2026-07-16T02:37:00.000000Z"), NOON_ISH));
    // Expires later today: still valid.
    assert!(!grok_expires_at_lapsed(&auth("2026-07-16T22:00:00.000000Z"), NOON_ISH));
    // Clearly past / clearly future days.
    assert!(grok_expires_at_lapsed(&auth("2026-07-03T22:28:34.057655Z"), NOON_ISH));
    assert!(!grok_expires_at_lapsed(&auth("2026-08-01T00:00:00Z"), NOON_ISH));
    // Date-only values (older files) keep day granularity: today is not yet lapsed.
    assert!(!grok_expires_at_lapsed(&auth("2026-07-16"), NOON_ISH));
    assert!(grok_expires_at_lapsed(&auth("2026-07-15"), NOON_ISH));
    // Unparseable or absent stays "not expired" — never block on uncertainty.
    assert!(!grok_expires_at_lapsed(&auth("soon"), NOON_ISH));
    assert!(!grok_expires_at_lapsed("{}", NOON_ISH));
  }

  #[test]
  fn display_path_with_home_tilde_abbreviates_home() {
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
      let inside = PathBuf::from(&home).join(".codex").join("auth.json");
      assert_eq!(display_path_with_home_tilde(&inside), "~/.codex/auth.json");
    }
    assert_eq!(display_path_with_home_tilde(Path::new("/etc/auth.json")), "/etc/auth.json");
  }

  static COUNTER: AtomicUsize = AtomicUsize::new(0);

  fn tmp(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let mut p = std::env::temp_dir();
    p.push(format!("scsh-ut-{tag}-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir_all(&p).unwrap();
    p
  }

  #[cfg(unix)]
  fn make_exec(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(p, "#!/bin/sh\n").unwrap();
    let mut perms = std::fs::metadata(p).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(p, perms).unwrap();
  }

  #[test]
  fn candidates_depend_on_os() {
    assert_eq!(runtime_candidates(true), &["container", "docker", "podman"]);
    assert_eq!(runtime_candidates(false), &["docker", "podman"]);
  }

  #[cfg(unix)]
  #[test]
  fn which_in_finds_executable_only() {
    let d = tmp("which");
    let exe = d.join("mytool");
    make_exec(&exe);
    let plain = d.join("notexe");
    std::fs::write(&plain, "data").unwrap();
    let path = OsString::from(d.to_str().unwrap());
    assert_eq!(which_in("mytool", &path), Some(exe));
    assert_eq!(which_in("notexe", &path), None);
    assert_eq!(which_in("missing", &path), None);
  }

  #[cfg(unix)]
  #[test]
  fn detect_prefers_docker_on_linux() {
    let d = tmp("detect-linux");
    make_exec(&d.join("docker"));
    make_exec(&d.join("podman"));
    let path = OsString::from(d.to_str().unwrap());
    assert_eq!(detect_runtime_in(false, &path).unwrap().name, "docker");
  }

  #[cfg(unix)]
  #[test]
  fn detect_falls_back_to_podman() {
    let d = tmp("detect-podman");
    make_exec(&d.join("podman"));
    let path = OsString::from(d.to_str().unwrap());
    assert_eq!(detect_runtime_in(false, &path).unwrap().name, "podman");
  }

  #[cfg(unix)]
  #[test]
  fn detect_prefers_apple_container_on_macos() {
    let d = tmp("detect-macos");
    make_exec(&d.join("container"));
    make_exec(&d.join("docker"));
    let path = OsString::from(d.to_str().unwrap());
    assert_eq!(detect_runtime_in(true, &path).unwrap().name, "container");
  }

  #[cfg(unix)]
  #[test]
  fn macos_falls_back_to_docker() {
    let d = tmp("detect-macos-docker-fallback");
    make_exec(&d.join("docker"));
    make_exec(&d.join("podman"));
    let path = OsString::from(d.to_str().unwrap());
    assert_eq!(detect_runtime_in(true, &path).unwrap().name, "docker");
  }

  #[cfg(unix)]
  #[test]
  fn macos_falls_back_to_podman() {
    let d = tmp("detect-macos-podman-fallback");
    make_exec(&d.join("podman"));
    let path = OsString::from(d.to_str().unwrap());
    assert_eq!(detect_runtime_in(true, &path).unwrap().name, "podman");
  }

  #[cfg(unix)]
  #[test]
  fn detect_none_when_empty() {
    let d = tmp("detect-empty");
    let path = OsString::from(d.to_str().unwrap());
    assert!(detect_runtime_in(false, &path).is_none());
  }

  #[test]
  fn snap_confined_paths_are_detected() {
    assert!(is_snap_confined(Path::new("/snap/bin/docker")));
    assert!(!is_snap_confined(Path::new("/usr/bin/docker")));
    assert!(!is_snap_confined(Path::new("/usr/local/bin/podman")));
  }

  #[cfg(unix)]
  #[test]
  fn detect_skips_snap_docker_for_another_runtime() {
    let d = tmp("detect-confined");
    std::fs::create_dir_all(d.join("snap/bin")).unwrap();
    std::fs::create_dir_all(d.join("bin")).unwrap();
    make_exec(&d.join("snap/bin/docker")); // snap-confined docker, first on PATH
    make_exec(&d.join("bin/podman"));
    let path = OsString::from(format!("{}:{}", d.join("snap/bin").display(), d.join("bin").display()));
    // docker is preferred by order but snap-confined → podman wins.
    assert_eq!(detect_runtime_in(false, &path).unwrap().name, "podman");
    // ...but a snap docker is still better than nothing when it's the only runtime.
    let only = OsString::from(d.join("snap/bin").to_str().unwrap());
    assert_eq!(detect_runtime_in(false, &only).unwrap().name, "docker");
  }

  #[test]
  fn image_tags_are_per_harness() {
    assert_eq!(image_tag(Harness::Opencode), "scsh-opencode:latest");
    assert_eq!(image_tag(Harness::Claude), "scsh-claude:latest");
    assert_eq!(image_tag(Harness::Codex), "scsh-codex:latest");
    assert_eq!(image_tag(Harness::Grok), "scsh-grok:latest");
    assert_eq!(image_tag(Harness::Cursor), "scsh-cursor:latest");
    assert_eq!(image_tag(Harness::Cline), "scsh-cline:latest");
  }

  #[test]
  fn dockerfile_has_shared_base_and_harness_targets() {
    let df = dockerfile();
    assert!(df.contains("FROM debian:bookworm-slim AS scsh-base"));
    assert!(df.contains("FROM scsh-base AS scsh-opencode"));
    assert!(df.contains("FROM scsh-base AS scsh-claude"));
    assert!(df.contains("FROM scsh-base AS scsh-codex"));
    assert!(df.contains("npm install -g \"opencode-ai@${OPENCODE_VERSION}\""));
    assert!(df.contains("npm install -g \"@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}\""));
    assert!(df.contains("npm install -g @openai/codex"));
    assert!(!df.contains("CMD ["));
    assert!(df.contains("ENV SCSH_RUN_LOG=/home/agent/repo/tmp/scsh-run.log"));
    assert!(df.contains("ENV SCSH=1"));
  }

  #[test]
  fn dockerfile_uses_only_classic_top_level_instructions() {
    let df = dockerfile();
    assert!(!df.contains("<<"), "Dockerfile heredocs are unsupported by Podman 4.9 / Buildah 1.33");

    let mut continued = false;
    for (line_index, line) in df.lines().enumerate() {
      let trimmed = line.trim();
      if trimmed.is_empty() || trimmed.starts_with('#') {
        continue;
      }
      if continued {
        continued = trimmed.ends_with('\\');
        continue;
      }

      let instruction = trimmed.split_ascii_whitespace().next().unwrap_or_default();
      assert!(
        matches!(instruction, "ARG" | "ENV" | "FROM" | "LABEL" | "RUN" | "USER" | "WORKDIR"),
        "unsupported top-level Dockerfile instruction at line {}: {line}",
        line_index + 1
      );
      continued = trimmed.ends_with('\\');
    }
    assert!(!continued, "Dockerfile ends during a continued instruction");
  }

  /// Apple Containers sends the Dockerfile in a gRPC header (16KB default). Files that
  /// approach that limit fail with "Stream unexpectedly closed" (apple/container#735).
  /// Keep a margin under the soft limit so builds keep working on macOS / Apple Silicon.
  #[test]
  fn dockerfile_stays_under_apple_containers_grpc_header_limit() {
    let bytes = include_str!("Dockerfile").len();
    assert!(
      bytes < APPLE_CONTAINER_DOCKERFILE_SOFT_LIMIT,
      "src/Dockerfile is {bytes} bytes; Apple Containers fails builds near \
       {APPLE_CONTAINER_DOCKERFILE_HARD_LIMIT} bytes (apple/container#735). \
       Trim comments or split stages before growing further."
    );
    let compact = compact_dockerfile_for_apple(include_str!("Dockerfile"));
    assert!(
      compact.len() < APPLE_CONTAINER_DOCKERFILE_HARD_LIMIT,
      "compacted Dockerfile is {} bytes — still over Apple's hard limit",
      compact.len()
    );
    // Compaction must preserve every stage and the TUI recorder body.
    assert!(compact.contains("FROM scsh-base AS scsh-cursor"));
    assert!(compact.contains("pane_relaunch="));
    assert!(compact.contains("# syntax=docker/dockerfile:1"));
  }

  #[test]
  fn compact_dockerfile_strips_comments_but_keeps_heredoc_code() {
    let src = "\
# syntax=docker/dockerfile:1
# long prose that must go
FROM scratch AS scsh-base
# section note
RUN cat > /bin/x <<'TAG'
#!/bin/sh
# keep shebang above; drop this comment
echo hi
TAG
# trailing
";
    let out = compact_dockerfile_for_apple(src);
    assert!(out.contains("# syntax=docker/dockerfile:1"));
    assert!(!out.contains("long prose"));
    assert!(!out.contains("section note"));
    assert!(!out.contains("trailing"));
    assert!(out.contains("#!/bin/sh"));
    assert!(!out.contains("drop this comment"));
    assert!(out.contains("echo hi"));
    assert!(out.contains("FROM scratch AS scsh-base"));
  }

  #[test]
  fn apple_dockerfile_size_gate_and_failure_rewrite() {
    assert!(!apple_dockerfile_too_large("small"));
    let big = "x".repeat(APPLE_CONTAINER_DOCKERFILE_HARD_LIMIT);
    assert!(apple_dockerfile_too_large(&big));
    let msg = apple_dockerfile_too_large_message(big.len());
    assert!(msg.contains("apple/container/issues/735"));
    assert!(msg.contains("SCSH_RUNTIME=docker"));

    let rewritten = rewrite_apple_build_failure("Error: unavailable: \"Stream unexpectedly closed.\"");
    assert!(rewritten.unwrap().contains("container builder delete --force"));
    assert!(rewrite_apple_build_failure("apt-get failed").is_none());
  }

  #[test]
  fn dockerfile_for_runtime_compacts_only_apple_container() {
    let raw = dockerfile();
    let apple = dockerfile_for_runtime("container");
    let docker = dockerfile_for_runtime("docker");
    assert_eq!(docker, raw);
    assert!(apple.len() <= raw.len());
    assert!(apple.contains("FROM debian:bookworm-slim AS scsh-base"));
  }

  #[test]
  fn dockerfile_codex_stage_points_codex_home_into_repo_tmp() {
    let df = dockerfile();
    assert!(df.contains("ENV CODEX_HOME=/home/agent/repo/tmp/.codex"));
    assert!(df.contains("codex --version"));
  }

  #[test]
  fn dockerfile_grok_stage_points_grok_home_into_repo_tmp() {
    let df = dockerfile();
    assert!(df.contains("FROM scsh-base AS scsh-grok"));
    // Pinned like claude and cursor. npm's `@xai-official/grok` is the 1.x line, which cannot
    // use a login made with a Cursor account.
    assert!(df.contains("ARG GROK_VERSION=2.0.25"));
    assert!(df.contains("https://x.ai/cli/unified/"));
    assert!(df.contains("sha256sum -c"));
    assert!(!df.contains("npm install -g @xai-official/grok"));
    assert!(df.contains("ENV GROK_DISABLE_AUTOUPDATER=1"));
    assert!(df.contains("ENV GROK_HOME=/home/agent/repo/tmp/.grok"));
    assert!(df.contains("grok --version"));
  }

  #[test]
  fn dockerfile_opencode_stage_is_pinned() {
    // The usage plugin depends on opencode's event shapes; a silent upgrade could break accounting.
    let df = dockerfile();
    assert!(df.contains("ARG OPENCODE_VERSION=1.19.3"));
    let stage = df.split("FROM scsh-base AS scsh-opencode").nth(1).unwrap().split("\nFROM ").next().unwrap();
    assert!(stage.contains("npm install -g \"opencode-ai@${OPENCODE_VERSION}\""), "{stage}");
  }

  #[test]
  fn dockerfile_cline_stage_is_pinned_on_node_22() {
    let df = dockerfile();
    // Pinned like claude: the image fingerprint is the Dockerfile text, so bumping the ARG is
    // the only way a machine picks up a newer cline.
    assert!(df.contains("ARG CLINE_VERSION=3.0.70"));
    let stage = df.split("FROM scsh-base AS scsh-cline").nth(1).unwrap().split("\nFROM ").next().unwrap();
    assert!(stage.contains("npm install -g \"cline@${CLINE_VERSION}\""));
    // Node 20 makes cline print a trust-store warning into every recording.
    assert!(stage.contains("https://deb.nodesource.com/setup_22.x"), "{stage}");
  }

  #[test]
  fn dockerfile_cursor_stage_points_cursor_home_into_repo_tmp() {
    let df = dockerfile();
    assert!(df.contains("FROM scsh-base AS scsh-cursor"));
    assert!(df.contains("ARG CURSOR_AGENT_VERSION=2026.09.15-d2fe57e"));
    // claude is pinned for the same reason, plus one of its own: image rebuilds are keyed on
    // the Dockerfile TEXT, so an UNPINNED `npm install -g` would freeze whichever version was
    // latest the day the image was first built and never move again. Bumping the ARG is the
    // only thing that makes a machine pick up a newer claude — and `autoContinueAtUsageLimit`
    // (the usage-limit wait) needs one no older than this.
    assert!(df.contains("ARG CLAUDE_CODE_VERSION=2.1.287"));
    let claude_stage = df.split("FROM scsh-base AS scsh-claude").nth(1).unwrap().split("\nFROM ").next().unwrap();
    assert!(claude_stage.contains("https://deb.nodesource.com/setup_22.x"));
    assert!(df.contains("downloads.cursor.com/lab/"));
    assert!(df.contains("ENV CURSOR_AGENT_HOME=/usr/local/share/cursor-agent"));
    assert!(df.contains("mv \"$tmp/dist-package\" \"$CURSOR_AGENT_HOME\""));
    assert!(df.contains("ENV CURSOR_CONFIG_DIR=/home/agent/repo/tmp/.cursor"));
    assert!(df.contains("ENV XDG_CONFIG_HOME=/home/agent/repo/tmp/.config"));
    assert!(df.contains("cursor-agent --version"));
  }

  #[test]
  fn dockerfile_opencode_stage_has_unattended_env() {
    let df = dockerfile();
    assert!(df.contains("ENV OPENCODE_YOLO=true"));
    assert!(df.contains("opencode --version"));
  }

  #[test]
  fn dockerfile_claude_stage_verifies_cli() {
    assert!(dockerfile().contains("claude --version"));
  }

  #[test]
  fn dockerfile_tui_recorder_relaunches_and_quits_gracefully() {
    let df = dockerfile();
    // A harness that dies without its result file is relaunched in the same pane (a stray
    // SIGTERM has killed cursor-agent ~1.5s in); a harness that ignores its quit keys is
    // waited on and re-asked before the session is force-killed, so `.exit` still gets written.
    assert!(df.contains("pane_relaunch="), "relaunch loop missing from scsh-tui-record");
    assert!(df.contains(r#"[ -f \"$result\" ] || [ \$n -ge 2 ]"#), "relaunch stop conditions missing");
    assert!(df.contains("re-send $quit"), "graceful quit re-send missing");
    assert!(df.contains("killed session (harness ignored quit)"), "force-kill fallback missing");
    assert!(!df.contains("send-keys -t scsh C-c"), "completion never interrupts an agent");
    assert!(df.contains("$SCSH_RUN_LOG.shutdown"), "the host owns completion for all harnesses");
    // A TERM'd pane names its sender: the trap snapshots the container's process table
    // (via /proc — no extra packages) into the tuidebug, so the next early-exit recurrence
    // is attributable instead of a mystery.
    assert!(df.contains(r#"for p in /proc/[0-9]*"#), "TERM trap must snapshot the process table");
    // tmux kill-session teardown (SIGHUP) must still write `.exit` — the trap exits so the
    // EXIT trap runs. Keeps "absent .exit = uncatchable SIGKILL" true for every harness,
    // including any harness whose graceful quit is sometimes ignored.
    assert!(df.contains("exit 129") && df.contains("HUP;"), "HUP trap must exit so .exit gets written");
  }

  #[test]
  fn dockerfile_bakes_the_toolchain_and_excludes_java() {
    let df = dockerfile();
    for tool in [
      "python3",
      "python3-venv",
      "perl",
      "gawk",
      "build-essential",
      "pkg-config",
      "cmake",
      "jq",
      "sqlite3",
      "postgresql-client",
      "protobuf-compiler",
      "shellcheck",
      "git-lfs",
      "openssh-client",
      "iputils-ping",
      "traceroute",
      "netcat-openbsd",
      "astral-sh/uv",
      "mikefarah/yq",
      "dl.k8s.io",
      "cli.github.com",
      "go.dev/dl",
      "sh.rustup.rs",
      "awscli-exe-linux",
      "google-cloud-cli",
    ] {
      assert!(df.contains(tool), "image should install {tool}");
    }
    // Java is deliberately NOT installed (see the README).
    let lower = df.to_lowercase();
    assert!(!lower.contains("openjdk") && !lower.contains("-jdk") && !lower.contains("-jre"), "no Java by design");
    // UTF-8 locale + the builder host's timezone (a build arg).
    assert!(df.contains("ENV LANG=C.UTF-8"));
    assert!(df.contains("ARG TZ=UTC") && df.contains("ENV TZ=${TZ}"));
    // The Go/Rust toolchains the agent uses are on PATH.
    assert!(df.contains("/usr/local/go/bin") && df.contains("/usr/local/cargo/bin"));
    assert!(df.contains("ENV GOFLAGS=-p=2"), "Go package builds must use at most two workers");
    assert!(df.contains("ENV GOMAXPROCS=2"), "Go processes must use at most two OS threads concurrently");
  }

  #[test]
  fn dockerfile_is_platform_agnostic() {
    let df = dockerfile();
    // Every architecture-specific layer resolves the target arch at build time rather than
    // hardcoding one — uv/yq/kubectl/gh, Go, AWS, and gcloud each detect it.
    assert!(
      df.matches("dpkg --print-architecture").count() >= 4,
      "each arch-specific layer must resolve arch at build time"
    );
    // Both architecture families are mapped (Debian arch + the vendors' arch spellings).
    for token in ["amd64", "arm64", "x86_64", "aarch64"] {
      assert!(df.contains(token), "arch mapping must cover {token}");
    }
    // gcloud's arm tarball is spelled `-arm`, not `-arm64`.
    assert!(df.contains("google-cloud-cli-linux-${gclarch}"), "gcloud download must be arch-parameterized");
    // No download URL may pin a single architecture.
    for bad in [
      "uv-x86_64-unknown-linux-gnu",
      "yq_linux_amd64",
      "linux/amd64/kubectl",
      "linux-amd64.tar.gz",
      "awscli-exe-linux-x86_64.zip",
      "google-cloud-cli-linux-x86_64.tar.gz",
    ] {
      assert!(!df.contains(bad), "download URL must not hardcode an architecture: {bad}");
    }
  }

  #[test]
  fn dockerfile_matches_the_path_constants() {
    // The embedded Dockerfile is the source of truth, but it must stay consistent with the
    // Rust-side constants other code uses (the repo mount/WORKDIR, the XDG data dir scsh drops
    // the credential into, and the per-run log path).
    let df = dockerfile();
    assert!(df.contains(&format!("WORKDIR {AGENT_REPO}")), "WORKDIR must match AGENT_REPO");
    assert!(
      df.contains(&format!("mkdir -p {AGENT_REPO}/tmp {AGENT_REPO}/.harness/tmp")),
      "image must create BOTH bind-mount targets (tmp/ and the alternate .harness/tmp scratch) \
       owned by the agent user: a runtime that has to fabricate a missing mountpoint creates its \
       parent as root, and the git-transport untar of the repo's .harness/*.yml into a root-owned \
       .harness/ then fails with permission denied before the harness starts"
    );
    assert!(
      df.contains("mkdir -p \"$(dirname \"$SCSH_RUN_LOG\")\""),
      "scsh-tui-record must mkdir the run-log parent before writing tuidebug/cast"
    );
    assert!(
      df.contains(&format!("ENV XDG_DATA_HOME={AGENT_REPO}/tmp/.xdg-data")),
      "XDG_DATA_HOME must live under the repo-mounted tmp/"
    );
    assert!(
      df.contains(&format!("ENV XDG_CONFIG_HOME={AGENT_REPO}/tmp/.config")),
      "XDG_CONFIG_HOME must live under the repo-mounted tmp/ (opencode config rides the mount)"
    );
    assert!(
      df.contains(&format!("ENV {RUN_LOG_VAR}={AGENT_REPO}/{RUN_LOG_REL}")),
      "Dockerfile run-log ENV must match RUN_LOG_VAR and RUN_LOG_REL"
    );
    assert!(
      df.contains(&format!("keys=\"{RUN_KEYS_DIR}/{RUN_KEYS_FILE}\"")),
      "recorder must read the mounted key file"
    );
    assert!(!df.contains("rm -f \"$keys\""), "the read-only key channel must not be deleted in-container");
  }

  #[test]
  fn dockerfile_keeps_home_separate_from_the_repo_mount() {
    // The repo is mounted at /home/agent/repo while $HOME stays /home/agent, so the harness's
    // home-dir scratch (caches/config) never lands in the cloned repo's working tree.
    let df = dockerfile();
    assert!(df.contains("ENV HOME=/home/agent"), "HOME must be the agent's home");
    assert!(df.contains(&format!("WORKDIR {AGENT_REPO}")));
    assert_ne!("/home/agent", AGENT_REPO, "the mount must not be the home dir");
    assert!(AGENT_REPO.starts_with("/home/agent/"), "the repo mount lives under the home dir");
    // The forwarded credential and the run log both live under the gitignored tmp/.
    assert!(OPENCODE_DATA_REL.starts_with("tmp/") && RUN_LOG_REL.starts_with("tmp/"));
  }

  #[test]
  fn dockerfile_creates_agent_user_and_runs_as_it() {
    let df = dockerfile();
    assert!(df.contains("ARG AGENT_UID=1000"));
    assert!(df.contains("ARG AGENT_GID=1000"));
    assert!(df.contains("WORKDIR /home/agent/repo"));
    assert!(df.contains("\nUSER agent\n"));
    // The agent user is created before the image switches to it.
    let agent_at = df.find("-d /home/agent").expect("agent-user layer");
    let user_at = df.find("\nUSER agent\n").expect("a USER layer");
    assert!(agent_at < user_at, "the agent user must exist before USER agent");
  }

  /// Harness install RUNs run as root and may scribble into /home/agent (npm cache,
  /// cursor-agent --version → ~/.cursor). Without a chown, USER agent cannot create
  /// $HOME/.cursor/projects for the workspace-trust marker (session kuovup failure).
  #[test]
  fn dockerfile_reclaims_agent_home_after_harness_installs() {
    let df = dockerfile();
    let chowns = df.matches("chown -R agent:agent /home/agent").count();
    assert!(chowns >= 6, "each harness stage must chown /home/agent after its install (found {chowns})");
    // Version probes must not write into the real agent home as root.
    for cli in ["opencode", "claude", "codex", "grok", "cursor-agent", "cline"] {
      assert!(df.contains(&format!("HOME=/tmp {cli} --version")), "{cli} --version must run with HOME=/tmp");
    }
  }

  #[test]
  fn skill_prompt_clause_names_global_skills_where_the_cli_discovers_them() {
    // Repo delivery: the committed path, for every harness.
    assert_eq!(skill_prompt_clause(Harness::Claude, "add", false), "Run the skill defined in .skills/add/SKILL.md.");
    // Global install on a natively-discovering CLI: invoked by NAME (/<name>).
    let claude = skill_prompt_clause(Harness::Claude, "code-review", true);
    assert!(claude.contains("globally installed skill named 'code-review'"), "got: {claude}");
    assert!(claude.contains("/code-review"), "got: {claude}");
    assert!(!claude.contains(".skills/"), "got: {claude}");
    let cursor = skill_prompt_clause(Harness::Cursor, "code-review", true);
    assert!(cursor.contains("globally installed skill named 'code-review'"), "got: {cursor}");
    // Global install elsewhere: referenced by its container path (under the mounted tmp/).
    for h in [Harness::Opencode, Harness::Codex, Harness::Grok, Harness::Cline] {
      let clause = skill_prompt_clause(h, "greet", true);
      assert_eq!(clause, "Run the skill defined in tmp/.scsh-skills/greet/SKILL.md.", "harness {h:?}");
    }
  }

  #[test]
  fn harness_command_global_skill_prompts() {
    let term = crate::config::Terminal::default();
    let claude = harness_command(
      Harness::Claude,
      Some("sonnet"),
      None,
      "code-review",
      "tmp/r.json",
      term,
      &crate::config::SkillDelivery::GlobalInstall("x".into()),
    );
    assert!(claude.contains("globally installed skill named"), "got: {claude}");
    assert!(!claude.contains(".skills/code-review"), "got: {claude}");
    let opencode = harness_command(
      Harness::Opencode,
      Some("openai/gpt-5.5"),
      None,
      "greet",
      "tmp/r.json",
      term,
      &crate::config::SkillDelivery::GlobalInstall("x".into()),
    );
    assert!(opencode.contains("tmp/.scsh-skills/greet/SKILL.md"), "got: {opencode}");
  }

  #[test]
  fn harness_command_direct_prompt_skips_skill_indirection() {
    let term = crate::config::Terminal::default();
    let body = "Write {\"ok\": true} to $SCSH_RESULT and stop.";
    let delivery = crate::config::SkillDelivery::DirectPrompt(body.into());
    let cmd =
      harness_command(Harness::Claude, Some("sonnet"), None, "probe_credentials", "tmp/p.json", term, &delivery);
    assert!(cmd.contains("Write {\"ok\": true} to $SCSH_RESULT and stop."), "prompt body inlined: {cmd}");
    assert!(!cmd.contains("Run the skill defined"), "no skill clause: {cmd}");
    assert!(!cmd.contains(".skills/probe_credentials"), "no synthetic skill path: {cmd}");
    assert!(!cmd.contains("Follow its instructions exactly"), "direct prompt is the instructions: {cmd}");
  }

  #[test]
  fn opencode_prompt_never_begins_with_dashes_frontmatter() {
    use crate::config::{SkillDelivery, Terminal};
    let body =
      "---\nname: conventions-reviewer\ndescription: \"x\"\n---\n\n# Conventions Reviewer\n\nEnforce the rules.";
    let cmd = harness_command(
      Harness::Opencode,
      Some("opencode/big-pickle"),
      None,
      "conventions-reviewer",
      "tmp/out.json",
      Terminal { cols: 200, rows: 50 },
      &SkillDelivery::DirectPrompt(body.into()),
    );
    // The prompt reaches opencode via `--prompt <shell-quoted>`; the quoted value must open with
    // the instructions, not the `---` frontmatter that makes opencode print help and exit.
    assert!(cmd.contains("# Conventions Reviewer"), "the instructions survive: {cmd}");
    assert!(!cmd.contains("---"), "no `---` frontmatter reaches opencode's --prompt: {cmd}");
    assert!(!cmd.contains("name: conventions-reviewer"), "the metadata is dropped: {cmd}");
    // The frontmatter strip is opencode-only: claude keeps the full body.
    let claude = harness_command(
      Harness::Claude,
      Some("claude-opus-4-8"),
      None,
      "conventions-reviewer",
      "tmp/out.json",
      Terminal { cols: 200, rows: 50 },
      &SkillDelivery::DirectPrompt(body.into()),
    );
    assert!(claude.contains("---"), "claude receives the body unchanged: {claude}");
  }

  #[test]
  fn harness_command_builds_opencode_invocation() {
    // opencode now runs as a recorded interactive TUI (`opencode --prompt`), not headless.
    let cmd = harness_command(
      Harness::Opencode,
      Some("openai/gpt-5.5"),
      None,
      "add",
      "tmp/add.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::Repo,
    );
    assert!(cmd.contains("scsh: harness=opencode"));
    assert!(cmd.contains("mkdir -p \"$(dirname \"${SCSH_RUN_LOG}\")\""), "got: {cmd}");
    assert!(cmd.contains("scsh-tui-record 200 50 slash-exit enter tmp/add.json "), "got: {cmd}");
    assert!(cmd.contains("opencode -m openai/gpt-5.5 --prompt "), "got: {cmd}");
    assert!(!cmd.contains(" run "), "no headless run subcommand: {cmd}");
    assert!(cmd.contains(".skills/add/SKILL.md"));
    assert!(cmd.contains("SCSH_RESULT"));
    assert!(cmd.contains(".recorder-exit"));
    // Model-less: no -m flag, still the TUI.
    let bare = harness_command(
      Harness::Opencode,
      None,
      None,
      "multiply",
      "tmp/mul.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::Repo,
    );
    assert!(bare.contains("opencode --prompt "), "got: {bare}");
    assert!(!bare.contains(" -m "), "got: {bare}");
  }

  #[cfg(unix)]
  #[test]
  fn recorded_launcher_preserves_failure_status_through_tee() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("scsh-recorder-status-{}", random_nonce_6()));
    std::fs::create_dir(&dir).unwrap();
    let script = dir.join("scsh-tui-record");
    let command = wrap_tui_shell(
      Harness::Claude,
      "test",
      None,
      "unused",
      TuiQuit::SlashExit,
      TuiSubmit::Auto,
      "tmp/result.json",
      crate::config::Terminal::default(),
    );
    for status in [0, 71, 72] {
      std::fs::write(&script, format!("#!/bin/sh\necho recorder-diagnostic >&2\nexit {status}\n")).unwrap();
      std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
      let output = Command::new("sh")
        .args(["-c", &command])
        .env("PATH", format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default()))
        .env(RUN_LOG_VAR, dir.join("run with spaces.log"))
        .output()
        .unwrap();
      assert_eq!(output.status.code(), Some(status), "tee must not turn recorder failure into success");
      assert!(String::from_utf8_lossy(&output.stdout).contains("recorder-diagnostic"));
    }
    std::fs::remove_dir_all(dir).unwrap();
  }

  #[test]
  fn harness_command_builds_claude_invocation() {
    let cmd = harness_command(
      Harness::Claude,
      Some("sonnet"),
      None,
      "add",
      "tmp/add_claude_sonnet_4_6_result.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::Repo,
    );
    assert!(cmd.contains(".skills/add/SKILL.md"));
    // Interactive TUI recorded via scsh-tui-record (no inline shell, no screen-scraping).
    // bypassPermissions enables every tool; its consent screen is suppressed by the minimal
    // forwarded .claude.json (host-side), not by any flag here.
    assert!(
      cmd.contains("scsh-tui-record 200 50 slash-exit none tmp/add_claude_sonnet_4_6_result.json "),
      "got: {cmd}"
    );
    assert!(cmd.contains("claude --permission-mode bypassPermissions --model sonnet"), "got: {cmd}");
    assert!(!cmd.contains("--settings"), "got: {cmd}");
    assert!(!cmd.contains("claude -p"), "got: {cmd}");
    assert!(!cmd.contains("capture-pane"), "got: {cmd}");
    assert!(!cmd.contains("send-keys"), "got: {cmd}");
    assert!(cmd.contains(".recorder-exit"), "recorder failures must survive tee: {cmd}");

    let frontmatter = harness_command(
      Harness::Claude,
      Some("sonnet"),
      None,
      "build",
      "tmp/build.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::DirectPrompt("---\nname: build\n---\nDo the work.".into()),
    );
    assert!(
      frontmatter.contains("claude --permission-mode bypassPermissions --model sonnet -- ")
        && frontmatter.contains("name: build"),
      "frontmatter must be positional, never parsed as an option: {frontmatter}"
    );
  }

  #[test]
  fn harness_command_builds_codex_invocation() {
    let cmd = harness_command(
      Harness::Codex,
      Some("gpt-5.6-luna"),
      None,
      "add",
      "tmp/add_codex_result.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::Repo,
    );
    assert!(cmd.contains("scsh: harness=codex"));
    // Interactive TUI (no `exec` subcommand) via scsh-tui-record. Folder-trust is seeded
    // host-side into the forwarded config.toml (not in the command), so no in-command seed.
    assert!(cmd.contains("scsh-tui-record 200 50 slash-quit none tmp/add_codex_result.json "), "got: {cmd}");
    assert!(cmd.contains("codex --dangerously-bypass-approvals-and-sandbox"), "got: {cmd}");
    assert!(!cmd.contains("codex exec"), "got: {cmd}");
    assert!(cmd.contains(" -m gpt-5.6-luna"));
    assert!(!cmd.contains("config.toml"), "got: {cmd}");
    assert!(!cmd.contains("capture-pane"), "got: {cmd}");
    assert!(cmd.contains(".skills/add/SKILL.md"));
    assert!(cmd.contains("SCSH_RESULT"));
    assert!(cmd.contains(".recorder-exit"));
    let bare = harness_command(
      Harness::Codex,
      None,
      None,
      "multiply",
      "tmp/mul.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::Repo,
    );
    assert!(bare.contains("codex --dangerously-bypass-approvals-and-sandbox"));
    assert!(!bare.contains(" -m "));
    assert!(bare.contains(".recorder-exit"));

    let frontmatter = harness_command(
      Harness::Codex,
      Some("gpt-5.6-luna"),
      None,
      "build",
      "tmp/build.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::DirectPrompt("---\nname: build\n---\nDo the work.".into()),
    );
    assert!(
      frontmatter.contains("codex --dangerously-bypass-approvals-and-sandbox -m gpt-5.6-luna -- ")
        && frontmatter.contains("name: build"),
      "frontmatter must be positional, never parsed as an option: {frontmatter}"
    );
  }

  #[test]
  fn harness_command_builds_grok_invocation() {
    // grok now runs as its recorded interactive Build TUI (positional prompt), not headless `-p`.
    let cmd = harness_command(
      Harness::Grok,
      Some("grok-build"),
      Some("high"),
      "add",
      "tmp/add_grok.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::Repo,
    );
    assert!(cmd.contains("scsh: harness=grok"));
    assert!(cmd.contains("scsh-tui-record 200 50 slash-exit none tmp/add_grok.json "), "got: {cmd}");
    assert!(cmd.contains("grok --always-approve --trust --no-plan -m grok-build"), "got: {cmd}");
    assert!(!cmd.contains("grok -p "), "no headless -p: {cmd}");
    assert!(cmd.contains(" -m grok-build"));
    assert!(cmd.contains(" --effort high"));
    assert!(cmd.contains(".skills/add/SKILL.md"));
    assert!(cmd.contains("SCSH_RESULT"));
    assert!(cmd.contains(".recorder-exit"));
    let bare = harness_command(
      Harness::Grok,
      None,
      None,
      "multiply",
      "tmp/mul.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::Repo,
    );
    assert!(bare.contains("grok --always-approve --trust --no-plan -- "), "got: {bare}");
    assert!(!bare.contains(" --effort "));
    assert!(!bare.contains(" -m "));

    let frontmatter = harness_command(
      Harness::Grok,
      None,
      None,
      "build",
      "tmp/build.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::DirectPrompt("---\nname: build\n---\nDo the work.".into()),
    );
    assert!(
      frontmatter.contains("grok --always-approve --trust --no-plan -- ") && frontmatter.contains("name: build"),
      "frontmatter must be positional, never parsed as an option: {frontmatter}"
    );
  }

  #[test]
  fn cline_key_is_found_on_any_dotenv_line() {
    let text = "# keys\nOPENAI_API_KEY=sk-x\n\nexport CLINE_API_KEY=\"ck-1\"\nCLINE_API_KEY=later\n";
    assert_eq!(cline_key_in_dotenv(text).as_deref(), Some("ck-1"), "the first CLINE_API_KEY line wins");
    assert_eq!(cline_key_in_dotenv("CLINE_API_KEY=\nCLINE_API_KEY=ck-2").as_deref(), Some("ck-2"));
    assert_eq!(cline_key_in_dotenv("OPENAI_API_KEY=sk-x\n"), None);
    let providers = r#"{"version":1,"providers":{"openai":{"settings":{"apiKey":"sk-x"}},"cline":{"settings":{"provider":"cline","apiKey":"ck-3"}}}}"#;
    assert_eq!(cline_key_in_providers(providers).as_deref(), Some("ck-3"));
  }

  #[test]
  fn harness_command_builds_cline_tui_and_headless_with_every_quota_window() {
    let term = crate::config::Terminal::default();
    let delivery = crate::config::SkillDelivery::Repo;
    let tui =
      harness_command(Harness::Cline, Some("cline-pass/glm-5.3"), Some("high"), "add", "tmp/add.json", term, &delivery);
    assert!(tui.contains("cline -i "), "default is the TUI: {tui}");
    assert!(tui.contains("slash-quit"), "Cline's TUI closes with /quit, not /exit: {tui}");
    assert!(tui.contains("--thinking high"), "got: {tui}");
    let model_at = tui.find("-m ").expect("model flag");
    let effort_at = tui.find("--thinking ").expect("effort flag");
    assert!(model_at < effort_at, "model is selected before its effort: {tui}");
    assert!(tui.contains("cline-quota-before.limits.json"), "got: {tui}");
    assert!(tui.contains("cline-quota-before.plan.json"), "got: {tui}");
    assert!(tui.contains("cline-quota-after.limits.json"), "got: {tui}");
    assert!(tui.contains("cline-quota-after.plan.json"), "got: {tui}");
    assert!(tui.contains("/api/v1/users/me/plan/usage-limits"), "got: {tui}");
    let head =
      harness_command(Harness::ClineHeadless, Some("cline-pass/glm-5.3"), None, "add", "tmp/add.json", term, &delivery);
    assert!(!head.contains("cline -i ") && !head.contains("scsh-tui-record"), "headless has no TUI: {head}");
    assert!(head.contains("cline --json --auto-approve true"), "got: {head}");
    assert!(
      head.contains("cline-quota-before.limits.json") && head.contains("cline-quota-after.plan.json"),
      "got: {head}"
    );
    assert!(
      head.contains("/api/v1/users/me/plan/usage-limits") && head.contains("/api/v1/users/me/plan"),
      "got: {head}"
    );
  }

  #[test]
  fn headless_types_stream_native_events_without_a_recorder() {
    let term = crate::config::Terminal::default();
    let delivery = crate::config::SkillDelivery::Repo;
    for (h, cli) in [
      (Harness::ClaudeHeadless, "claude -p --output-format stream-json --verbose --permission-mode bypassPermissions"),
      (Harness::CodexHeadless, "codex exec --json --dangerously-bypass-approvals-and-sandbox"),
      (Harness::ClineHeadless, "cline --json --auto-approve true"),
    ] {
      let cmd = harness_command(h, Some("m"), Some("high"), "add", "tmp/add.json", term, &delivery);
      assert!(cmd.contains(cli), "{h:?}: {cmd}");
      assert!(!cmd.contains("scsh-tui-record") && !cmd.contains(".cast"), "{h:?} records no terminal: {cmd}");
      assert!(cmd.contains(r#"< /dev/null > "${SCSH_RUN_LOG}.events.jsonl""#), "{h:?}: {cmd}");
      assert!(cmd.contains(r#"> "${SCSH_RUN_LOG}.exit""#) && cmd.contains(r#"tee "${SCSH_RUN_LOG}""#), "{h:?}: {cmd}");
      assert_eq!(image_tag(h), image_tag(h.agent()), "{h:?} shares its agent's image");
    }
    // The headless Claude argv is the TUI's plus print mode, nothing else.
    let tui = claude_argv_for(Harness::Claude, Some("m"), Some("high"), "p");
    let mut head = claude_argv_for(Harness::ClaudeHeadless, Some("m"), Some("high"), "p");
    head.drain(1..5);
    assert_eq!(head, tui);
  }

  #[test]
  fn harness_command_builds_cursor_invocation() {
    let cmd = harness_command(
      Harness::Cursor,
      Some("composer-2.5"),
      Some("high"),
      "add",
      "tmp/add_cursor.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::Repo,
    );
    assert!(cmd.contains("scsh: harness=cursor"));
    // The launcher's auto-updater can SIGTERM a freshly started run (the ~1.5s early-exit
    // bug) and serves no purpose in a version-pinned throwaway container — always off.
    assert!(cmd.contains("--disable-auto-update"), "got: {cmd}");
    // Interactive TUI via scsh-tui-record. Workspace trust is pre-seeded by creating
    // cursor's marker file in-container (no flag/config key exists), not by scraping.
    assert!(
      cmd.contains("scsh-tui-record 200 50 slash-quit none tmp/add_cursor.json "),
      "Cursor completion must follow the configured result path, got: {cmd}"
    );
    assert!(cmd.contains("cursor-agent --force --approve-mcps --sandbox disabled"), "got: {cmd}");
    assert!(!cmd.contains("cursor-agent -p"), "got: {cmd}");
    assert!(!cmd.contains("--print"), "Cursor must retain its interactive TUI: {cmd}");
    assert!(!cmd.contains("stream-json"), "Cursor must retain its interactive TUI: {cmd}");
    assert!(!cmd.contains("--trust"), "got: {cmd}");
    assert!(cmd.contains(" --model composer-2.5-fast"));
    assert!(cmd.contains(".cursor/projects/home-agent-repo/.workspace-trusted"), "got: {cmd}");
    assert!(!cmd.contains("capture-pane"), "got: {cmd}");
    assert!(!cmd.contains("send-keys"), "got: {cmd}");
    assert!(cmd.contains(".skills/add/SKILL.md"));
    assert!(
      cmd.contains(
        "cursor-agent --force --approve-mcps --sandbox disabled --disable-auto-update --model composer-2.5-fast -- "
      ),
      "the Cursor prompt follows an option delimiter: {cmd}"
    );
    assert!(!cmd.contains("cursor-usage.jsonl"), "Cursor must not require a project-specific hook: {cmd}");
    assert!(
      cmd.contains("$HOME/.cursor/hooks.json"),
      "user-level hook copy keeps the TUI and avoids a project hooks.json: {cmd}"
    );
    assert!(cmd.contains(".recorder-exit"));
    let bare = harness_command(
      Harness::Cursor,
      None,
      None,
      "multiply",
      "tmp/mul.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::Repo,
    );
    assert!(bare.contains("cursor-agent --force --approve-mcps --sandbox disabled"));
    assert!(bare.contains(" --model cursor-grok-4.6-high-fast"));

    let frontmatter = harness_command(
      Harness::Cursor,
      Some("auto"),
      None,
      "build",
      "tmp/build.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::DirectPrompt("---\nname: build\n---\nDo the work.".into()),
    );
    assert!(
      frontmatter
        .contains("cursor-agent --force --approve-mcps --sandbox disabled --disable-auto-update --model auto -- ")
        && frontmatter.contains("name: build"),
      "frontmatter must be positional, never parsed as an option: {frontmatter}"
    );
  }

  #[test]
  fn cursor_model_with_effort_maps_to_cursor_agent_slugs() {
    assert_eq!(
      cursor_model_with_effort(crate::config::CURSOR_DEFAULT_MODEL, Some("high")),
      "cursor-grok-4.6-high-fast"
    );
    assert_eq!(cursor_model_with_effort("claude-opus-4-8[effort=low]", Some("high")), "claude-opus-4-8[effort=low]");
    assert_eq!(cursor_model_with_effort("composer-2.5", Some("high")), "composer-2.5-fast");
    assert_eq!(cursor_model_with_effort("composer-2.5", Some("low")), "composer-2.5");
    assert_eq!(cursor_model_with_effort("claude-opus-4-8", Some("low")), "claude-opus-4-8-low");
    assert_eq!(cursor_model_with_effort("gpt-5.5", Some("xhigh")), "gpt-5.5-extra-high");
  }

  #[test]
  fn harness_recorded_at_configured_pty_size() {
    // Every TUI harness records via scsh-tui-record with the PTY size as its first two args;
    // the recording path is always ${SCSH_RUN_LOG}.cast. Headless types record nothing.
    let term = crate::config::Terminal { cols: 120, rows: 30 };
    for h in [Harness::Claude, Harness::Codex, Harness::Cursor, Harness::Opencode, Harness::Grok, Harness::Cline] {
      let cmd = harness_command(h, Some("m"), None, "add", "tmp/add.json", term, &crate::config::SkillDelivery::Repo);
      assert!(cmd.contains("scsh-tui-record 120 30 "), "harness {h:?} got: {cmd}");
      assert!(cmd.contains("cast=${SCSH_RUN_LOG}.cast"), "harness {h:?} got: {cmd}");
    }
  }

  #[test]
  fn harness_command_codex_passes_reasoning_effort() {
    let cmd = harness_command(
      Harness::Codex,
      Some("gpt-5.6-terra"),
      Some("xhigh"),
      "add",
      "tmp/add.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::Repo,
    );
    assert!(cmd.contains(" -c model_reasoning_effort=xhigh"));
    let without = harness_command(
      Harness::Codex,
      Some("gpt-5.6-terra"),
      None,
      "add",
      "tmp/add.json",
      crate::config::Terminal::default(),
      &crate::config::SkillDelivery::Repo,
    );
    assert!(!without.contains("model_reasoning_effort"));
  }

  #[test]
  fn harness_container_env_depends_on_verbosity() {
    assert_eq!(harness_container_env_verbose(Harness::Opencode, true).len(), 1);
    assert_eq!(harness_container_env_verbose(Harness::Opencode, false).len(), 1);
    assert_eq!(harness_container_env_verbose(Harness::Claude, true).len(), 2);
    assert!(harness_container_env_verbose(Harness::Claude, false).is_empty());
    let codex = harness_container_env_verbose(Harness::Codex, true);
    assert_eq!(codex.len(), 1);
    assert_eq!(codex[0].0, "RUST_LOG");
    assert!(harness_container_env_verbose(Harness::Codex, false).is_empty());
    let cursor = harness_container_env_verbose(Harness::Cursor, false);
    assert_eq!(cursor.len(), 3);
    assert_eq!(cursor[0].0, "CURSOR_CONFIG_DIR");
    assert_eq!(cursor[1].0, "XDG_CONFIG_HOME");
    assert_eq!(cursor[2].0, "SCSH_CURSOR_HOOKS_LOG");
    assert!(cursor[2].1.ends_with(".cursor-hooks.jsonl"));
    // Grok never gets its question tool, whatever the verbosity: nobody answers in a container.
    for verbose in [true, false] {
      let grok = harness_container_env_verbose(Harness::Grok, verbose);
      assert_eq!(grok, vec![("GROK_ASK_USER_QUESTION".to_string(), "false".to_string())]);
    }
  }

  #[test]
  fn harness_verbose_disabled_when_scsh_quiet() {
    let key = "SCSH_QUIET";
    let prev = std::env::var_os(key);
    std::env::set_var(key, "1");
    assert!(!harness_verbose_enabled());
    match prev {
      Some(v) => std::env::set_var(key, v),
      None => std::env::remove_var(key),
    }
  }

  #[test]
  fn build_method_depends_on_runtime() {
    assert_eq!(build_method("container"), BuildMethod::ContextDir);
    assert_eq!(build_method("docker"), BuildMethod::Stdin);
    assert_eq!(build_method("podman"), BuildMethod::Stdin);
  }

  #[test]
  fn bake_definition_json_lists_every_target() {
    let df = dockerfile();
    let specs = vec![
      image_build_spec(Harness::Opencode, &df, 501, 20, "UTC"),
      image_build_spec(Harness::Claude, &df, 501, 20, "UTC"),
    ];
    let json = bake_definition_json("/tmp/ctx", &specs, 501, 20, "UTC");
    assert!(json.contains("\"scsh-opencode\""));
    assert!(json.contains("\"scsh-claude\""));
    assert!(json.contains("\"scsh-opencode:latest\""));
    assert!(json.contains("\"scsh-claude:latest\""));
    assert!(json.contains("\"/tmp/ctx\""));
  }

  #[test]
  fn build_command_bake_names_each_target() {
    let cmd = build_command_bake("docker", &["scsh-opencode".into(), "scsh-claude".into()]);
    let want: Vec<String> = vec![
      "docker".into(),
      "buildx".into(),
      "bake".into(),
      "--load".into(),
      "-f".into(),
      "-".into(),
      "scsh-opencode".into(),
      "scsh-claude".into(),
    ];
    assert_eq!(cmd, want);
  }

  #[test]
  fn base_image_fingerprint_matches_scsh_base_target() {
    let df = dockerfile();
    assert_eq!(
      base_image_fingerprint(&df, 501, 20, "UTC"),
      image_build_fingerprint(&df, BASE_IMAGE_TARGET, 501, 20, "UTC")
    );
    assert_ne!(base_image_fingerprint(&df, 501, 20, "UTC"), image_build_fingerprint(&df, "scsh-codex", 501, 20, "UTC"));
  }

  #[test]
  fn image_build_fingerprint_is_stable_and_target_specific() {
    let df = dockerfile();
    let a = image_build_fingerprint(&df, "scsh-opencode", 501, 20, "UTC");
    let b = image_build_fingerprint(&df, "scsh-opencode", 501, 20, "UTC");
    let c = image_build_fingerprint(&df, "scsh-claude", 501, 20, "UTC");
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert_eq!(a.len(), 64);
  }

  #[test]
  fn parse_label_from_container_inspect_json() {
    let compact =
      r#"{"variants":[{"config":{"config":{"Labels":{"scsh.generated":"true","scsh.build.fingerprint":"abc123"}}}}}]"#;
    assert_eq!(parse_label_from_container_inspect(compact, BUILD_FINGERPRINT_LABEL).as_deref(), Some("abc123"));
    assert!(parse_label_from_container_inspect(compact, "missing").is_none());
    // Apple Containers pretty-prints with spaces around `:` (session kuovup / add job rebuilt
    // every image because the compact-only needle never matched).
    let pretty = r#"{
  "variants" : [ {
    "config" : {
      "config" : {
        "Labels" : {
          "scsh.build.fingerprint" : "0d358dfff4332f525a8ecfc7606340efd5f0e177a3465dcbf9dbdb8d5e162190",
          "scsh.generated" : "true"
        }
      }
    }
  } ]
}"#;
    assert_eq!(
      parse_label_from_container_inspect(pretty, BUILD_FINGERPRINT_LABEL).as_deref(),
      Some("0d358dfff4332f525a8ecfc7606340efd5f0e177a3465dcbf9dbdb8d5e162190")
    );
  }

  #[test]
  fn image_created_size_parses_inspect_output() {
    let (created, size) = parse_created_size("2026-07-05T01:02:03.123456789Z\t3222111000\n");
    assert_eq!(created.as_deref(), Some("2026-07-05 01:02:03 UTC"));
    assert_eq!(size.as_deref(), Some("3.2GB"));
    // A missing size (or a runtime printing only Created) degrades, never panics.
    let (created, size) = parse_created_size("2026-07-05T01:02:03Z");
    assert_eq!(created.as_deref(), Some("2026-07-05 01:02:03 UTC"));
    assert_eq!(size, None);
    assert_eq!(parse_created_size(""), (None, None));
    // Non-RFC3339 timestamps pass through unchanged.
    assert_eq!(short_created("yesterday"), "yesterday");
    assert_eq!(format_image_size(999), "999B");
    assert_eq!(format_image_size(482_000), "482.0kB");
    assert_eq!(format_image_size(1_500_000), "1.5MB");
  }

  #[test]
  fn commands_have_expected_shape() {
    let fp = image_build_fingerprint("FROM scratch", "scsh-opencode", 1006, 1007, "Europe/Berlin");
    let label = format!("{BUILD_FINGERPRINT_LABEL}={fp}");
    assert_eq!(
      build_command_stdin("docker", "scsh-opencode:latest", "scsh-opencode", 1006, 1007, "Europe/Berlin", &fp, false),
      vec![
        "docker".into(),
        "build".into(),
        "-t".into(),
        "scsh-opencode:latest".into(),
        "--target".into(),
        "scsh-opencode".into(),
        "--build-arg".into(),
        "AGENT_UID=1006".into(),
        "--build-arg".into(),
        "AGENT_GID=1007".into(),
        "--build-arg".into(),
        "TZ=Europe/Berlin".into(),
        "--label".into(),
        label,
        "-".into(),
      ]
    );
    // A forced rebuild inserts --no-cache right after the target, in both build methods.
    let forced = build_command_stdin("docker", "t:l", "t", 1, 1, "UTC", "fp", true);
    assert_eq!(forced[6], "--no-cache");
    let forced_ctx = build_command_context("docker", "t:l", "t", "/ctx", 1, 1, "UTC", "fp", true);
    assert!(forced_ctx.contains(&"--no-cache".to_string()));
    assert!(!build_command_context("docker", "t:l", "t", "/ctx", 1, 1, "UTC", "fp", false)
      .contains(&"--no-cache".to_string()));
    assert!(!build_command_context("container", "t:l", "t", "/ctx", 1, 1, "UTC", "fp", false)
      .contains(&"--progress=plain".to_string()));
    assert_eq!(
      run_command(
        "docker",
        "scsh-opencode:latest",
        "/tmp/run",
        "run-s",
        None,
        &crate::config::default_tmpfs(),
        &[],
        &[],
        None,
        "opencode run 'run skill s'",
        RepoMountMode::Full,
      ),
      vec![
        "docker",
        "run",
        "--rm",
        "--name",
        "run-s",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev,size=256m,mode=1777",
        "-v",
        "/tmp/run:/home/agent/repo",
        "scsh-opencode:latest",
        "/bin/sh",
        "-c",
        "opencode run 'run skill s'"
      ]
    );
    assert_eq!(
      run_command(
        "container",
        "scsh-opencode:latest",
        "/tmp/run",
        "run-s",
        None,
        &crate::config::default_tmpfs(),
        &[],
        &[],
        None,
        "git clone",
        RepoMountMode::TmpOnly,
      ),
      vec![
        "container",
        "run",
        "--rm",
        "--name",
        "run-s",
        "--memory",
        "1536M",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev,size=256m,mode=1777",
        "-v",
        "/tmp/run/tmp:/home/agent/repo/tmp",
        "scsh-opencode:latest",
        "/bin/sh",
        "-c",
        "git clone"
      ]
    );
    assert_eq!(
      run_command(
        "podman",
        "scsh-claude:latest",
        "/tmp/run",
        "run-s",
        None,
        &crate::config::default_tmpfs(),
        &[],
        &[("/home/u/.claude", "/home/agent/.claude:ro")],
        Some("/tmp/run.keys"),
        "claude -p hi",
        RepoMountMode::Full,
      ),
      vec![
        "podman",
        "run",
        "--rm",
        "--name",
        "run-s",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev,size=256m,mode=1777",
        "--userns=keep-id",
        "-v",
        "/home/u/.claude:/home/agent/.claude:ro",
        "-v",
        "/tmp/run.keys:/run/scsh-keys:ro",
        "-v",
        "/tmp/run:/home/agent/repo",
        "scsh-claude:latest",
        "/bin/sh",
        "-c",
        "claude -p hi"
      ]
    );
    // opencode uses NO separate mount now — its auth/config is copied into the run clone's tmp/
    // and rides the repo mount, same as the other harnesses.
    assert_eq!(
      run_command(
        "docker",
        "scsh-opencode:latest",
        "/tmp/run",
        "run-s",
        None,
        &crate::config::default_tmpfs(),
        &[],
        &[],
        None,
        "opencode run 'run skill s'",
        RepoMountMode::Full,
      ),
      vec![
        "docker",
        "run",
        "--rm",
        "--name",
        "run-s",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev,size=256m,mode=1777",
        "-v",
        "/tmp/run:/home/agent/repo",
        "scsh-opencode:latest",
        "/bin/sh",
        "-c",
        "opencode run 'run skill s'"
      ]
    );
  }

  #[test]
  fn run_command_forwards_env_as_e_flags() {
    let env = vec![("A".to_string(), "20".to_string()), ("B".to_string(), "22".to_string())];
    assert_eq!(
      run_command(
        "docker",
        "scsh-opencode:latest",
        "/tmp/run",
        "run-s",
        None,
        &crate::config::default_tmpfs(),
        &env,
        &[],
        None,
        "opencode run 'run skill s'",
        RepoMountMode::Full,
      ),
      vec![
        "docker",
        "run",
        "--rm",
        "--name",
        "run-s",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev,size=256m,mode=1777",
        "-e",
        "A=20",
        "-e",
        "B=22",
        "-v",
        "/tmp/run:/home/agent/repo",
        "scsh-opencode:latest",
        "/bin/sh",
        "-c",
        "opencode run 'run skill s'"
      ]
    );
  }

  #[test]
  fn run_command_applies_explicit_memory_to_every_runtime() {
    let memory = MemoryLimit::parse("8G").unwrap();
    for runtime in ["container", "docker", "podman"] {
      let command = run_command(
        runtime,
        "scsh-opencode:latest",
        "/tmp/run",
        "run-s",
        Some(&memory),
        &crate::config::default_tmpfs(),
        &[],
        &[],
        None,
        "opencode run 'run skill s'",
        RepoMountMode::Full,
      );
      assert_eq!(&command[5..7], ["--memory", "8G"], "{runtime}");
      assert_eq!(command.iter().filter(|arg| arg.as_str() == "--memory").count(), 1, "{runtime}");
      assert!(command.iter().any(|arg| arg == "/tmp:rw,nosuid,nodev,size=256m,mode=1777"), "{runtime}");
    }
  }

  #[test]
  fn tmpfs_mount_is_rejected_when_it_is_not_smaller_than_memory() {
    let big = crate::config::TmpfsLimit::parse("2G").unwrap();
    assert!(crate::config::resolve_tmpfs(Some(&big), None).is_err());
    let memory = MemoryLimit::parse("8G").unwrap();
    assert_eq!(crate::config::resolve_tmpfs(Some(&big), Some(&memory)).unwrap().as_str(), "2G");
    assert_eq!(crate::config::resolve_tmpfs(None, None).unwrap().as_str(), "256M");
  }

  #[test]
  fn inspect_failure_is_not_absence() {
    assert_eq!(classify_inspect("docker", false, false, "", ""), ContainerProbe::Unknown);
    assert_eq!(classify_inspect("docker", true, false, "", "Error: No such object: x"), ContainerProbe::Absent);
    assert_eq!(classify_inspect("docker", true, false, "", "Error: No such container: x"), ContainerProbe::Absent);
    assert_eq!(
      classify_inspect("podman", true, false, "", "Error: no such object: scsh-absent"),
      ContainerProbe::Absent
    );
    for message in
      ["Error: permission denied", "Error: cannot connect to Podman", "cannot open /tmp/no such object: socket"]
    {
      assert_eq!(classify_inspect("podman", true, false, "", message), ContainerProbe::Unknown);
    }
    assert_eq!(
      classify_inspect(
        "docker",
        true,
        false,
        "",
        "Cannot connect to the Docker daemon at unix:///var/run/docker.sock: no such file or directory",
      ),
      ContainerProbe::Unknown
    );
    assert_eq!(
      classify_inspect("podman", true, false, "", "Error: no container with name or ID \"x\" found: no such container"),
      ContainerProbe::Absent
    );
    assert_eq!(classify_inspect("container", true, false, "", "no such file or directory"), ContainerProbe::Unknown);
    assert_eq!(
      classify_inspect("container", true, false, "", "Error: container not found: scsh-probe"),
      ContainerProbe::Absent
    );
    assert_eq!(classify_inspect("container", true, true, "[]", ""), ContainerProbe::Absent);
    assert_eq!(classify_inspect("docker", true, true, "[{\"Id\":\"abc\"}]", ""), ContainerProbe::Present);
  }

  #[test]
  fn command_output_enforces_its_deadline() {
    let err = command_output(Command::new("sleep").arg("30"), std::time::Duration::from_millis(200)).unwrap_err();
    assert!(err.contains("timed out"), "{err}");
  }

  #[test]
  fn command_output_drains_full_pipes_while_the_child_runs() {
    let out = command_output(
      Command::new("sh")
        .args(["-c", "i=0; while [ $i -lt 10000 ]; do echo abcdefghijklmnopqrstuvwxyz; i=$((i+1)); done"]),
      std::time::Duration::from_secs(3),
    )
    .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout.len(), 270_000);
  }

  #[test]
  fn inspect_empty_or_malformed_success_is_not_proof_of_absence() {
    for text in ["", "null", "garbage"] {
      assert_eq!(classify_inspect("docker", true, true, text, ""), ContainerProbe::Unknown);
    }
    assert_eq!(
      classify_inspect("docker", true, false, "", "cannot open /tmp/no such container: socket"),
      ContainerProbe::Unknown
    );
  }

  #[test]
  fn clone_command_is_a_full_local_clone() {
    assert_eq!(clone_command("/repo", "/tmp/dst"), vec!["git", "clone", "/repo", "/tmp/dst"]);
  }

  #[test]
  fn fsck_command_checks_clone_integrity() {
    assert_eq!(fsck_command("/tmp/dst"), vec!["git", "-C", "/tmp/dst", "fsck", "--no-progress"]);
  }

  #[test]
  fn uses_git_transport_on_macos_apple_container_only() {
    let prev = std::env::var("SCSH_GIT_TRANSPORT").ok();
    std::env::remove_var("SCSH_GIT_TRANSPORT");
    if cfg!(target_os = "macos") {
      assert!(uses_git_transport("container"));
    } else {
      assert!(!uses_git_transport("container"));
    }
    assert!(!uses_git_transport("docker"));
    std::env::set_var("SCSH_GIT_TRANSPORT", "0");
    if cfg!(target_os = "macos") {
      assert!(uses_git_transport("container"), "Apple Container always uses git transport");
    } else {
      assert!(!uses_git_transport("container"));
    }
    std::env::set_var("SCSH_GIT_TRANSPORT", "1");
    assert!(uses_git_transport("docker"));
    match prev {
      Some(v) => std::env::set_var("SCSH_GIT_TRANSPORT", v),
      None => std::env::remove_var("SCSH_GIT_TRANSPORT"),
    }
  }

  #[test]
  fn push_transport_refs_maps_origin_branches_to_heads() {
    let tmp = std::env::temp_dir().join(format!("scsh-push-transport-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let root = tmp.join("root");
    let bare = tmp.join("bare.git");
    crate::git_command().args(["init", "-q"]).arg(&root).status().unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["config", "user.email", "t@example.com"]).status().unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["config", "user.name", "t"]).status().unwrap();
    std::fs::write(root.join("f"), "x").unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["add", "f"]).status().unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["commit", "-qm", "init"]).status().unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["branch", "-M", "main"]).status().unwrap();
    crate::git_command()
      .args(["-C"])
      .arg(&root)
      .args(["remote", "add", "origin", "https://example.invalid/scsh.git"])
      .status()
      .unwrap();
    crate::git_command()
      .args(["-C"])
      .arg(&root)
      .args(["update-ref", "refs/remotes/origin/main", "HEAD"])
      .status()
      .unwrap();
    std::fs::write(root.join("f"), "y").unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["add", "f"]).status().unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["commit", "-qm", "feature"]).status().unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["checkout", "-q", "-b", "feature"]).status().unwrap();
    push_transport_refs(&root, &bare).unwrap();
    let show = crate::git_command().args(["-C"]).arg(&bare).args(["show-ref"]).output().unwrap();
    let refs = String::from_utf8_lossy(&show.stdout);
    assert!(refs.contains("refs/heads/main"), "expected refs/heads/main in bare, got:\n{refs}");
    assert!(refs.contains("refs/heads/feature"), "expected feature branch in bare, got:\n{refs}");
    assert!(!refs.contains("refs/remotes/origin/main"), "bare should not store remote-tracking refs:\n{refs}");
    let _ = std::fs::remove_dir_all(&tmp);
  }

  #[test]
  fn push_transport_refs_never_runs_the_callers_pre_push_hook() {
    let tmp = std::env::temp_dir().join(format!("scsh-push-hook-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let root = tmp.join("root");
    let bare = tmp.join("bare.git");
    let git = |args: &[&str]| assert!(crate::git_command().arg("-C").arg(&root).args(args).status().unwrap().success());
    crate::git_command().args(["init", "-q"]).arg(&root).status().unwrap();
    git(&["config", "user.email", "t@example.com"]);
    git(&["config", "user.name", "t"]);
    std::fs::write(root.join("f"), "x").unwrap();
    git(&["add", "f"]);
    git(&["commit", "-qm", "init"]);
    for branch in ["a", "b", "c"] {
      git(&["branch", branch]);
    }
    // A hook like this repo's own `.githooks/pre-push`, which runs the whole test suite: it
    // must never run, and its failure must not stop the transport.
    let hooks = tmp.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let marker = tmp.join("hook-ran");
    std::fs::write(hooks.join("pre-push"), format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display())).unwrap();
    assert!(std::process::Command::new("chmod").arg("+x").arg(hooks.join("pre-push")).status().unwrap().success());
    git(&["config", "core.hooksPath", &hooks.to_string_lossy()]);
    push_transport_refs(&root, &bare).unwrap();
    assert!(!marker.exists(), "the caller's pre-push hook ran");
    let show = crate::git_command().arg("-C").arg(&bare).args(["show-ref"]).output().unwrap();
    let refs = String::from_utf8_lossy(&show.stdout);
    for branch in ["a", "b", "c"] {
      assert!(refs.contains(&format!("refs/heads/{branch}")), "every branch arrives in one push:\n{refs}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
  }

  #[test]
  fn push_transport_refs_uses_local_main_not_stale_origin() {
    let tmp = std::env::temp_dir().join(format!("scsh-push-main-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let root = tmp.join("root");
    let bare = tmp.join("bare.git");
    let work = tmp.join("work");
    crate::git_command().args(["init", "-q"]).arg(&root).status().unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["config", "user.email", "t@example.com"]).status().unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["config", "user.name", "t"]).status().unwrap();
    std::fs::write(root.join("f"), "stale").unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["add", "f"]).status().unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["commit", "-qm", "stale"]).status().unwrap();
    let stale = crate::git_command().args(["-C"]).arg(&root).args(["rev-parse", "HEAD"]).output().unwrap();
    let stale = String::from_utf8_lossy(&stale.stdout).trim().to_string();
    std::fs::write(root.join("f"), "base").unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["add", "f"]).status().unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["commit", "-qm", "base"]).status().unwrap();
    let base_sha = crate::git_command().args(["-C"]).arg(&root).args(["rev-parse", "HEAD"]).output().unwrap();
    let base_sha = String::from_utf8_lossy(&base_sha.stdout).trim().to_string();
    crate::git_command().args(["-C"]).arg(&root).args(["branch", "-M", "main"]).status().unwrap();
    crate::git_command()
      .args(["-C"])
      .arg(&root)
      .args(["remote", "add", "origin", "https://example.invalid/scsh.git"])
      .status()
      .unwrap();
    crate::git_command()
      .args(["-C"])
      .arg(&root)
      .args(["update-ref", "refs/remotes/origin/main", &stale])
      .status()
      .unwrap();
    std::fs::write(root.join("f"), "feature").unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["add", "f"]).status().unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["commit", "-qm", "feature"]).status().unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["checkout", "-q", "-b", "feature"]).status().unwrap();
    crate::git_command().args(["-C"]).arg(&root).args(["branch", "-f", "main", &base_sha]).status().unwrap();
    push_transport_refs(&root, &bare).unwrap();
    crate::git_command().args(["clone", "-q"]).arg(&bare).arg(&work).status().unwrap();
    let origin_main = crate::git_command().args(["-C"]).arg(&work).args(["rev-parse", "origin/main"]).output().unwrap();
    let origin_main = String::from_utf8_lossy(&origin_main.stdout).trim().to_string();
    assert_eq!(origin_main, base_sha, "origin/main must match force-updated local main");
    assert_ne!(origin_main, stale, "must not use stale refs/remotes/origin/main");
    let _ = std::fs::remove_dir_all(&tmp);
  }

  #[test]
  fn commits_are_pushed_after_a_harness_that_exits() {
    // Every real harness command ends in `exit`; run the script with a stand-in `git`.
    for (harness_rc, push_rc, want) in [(0, 0, 0), (7, 0, 7), (0, 3, 3), (7, 3, 7)] {
      let script = format!(
        "set -e\nhost=h\nSCSH_GIT_PORT=1\ngit() {{ echo \"git $*\"; return {push_rc}; }}\n{}",
        push_commits_after(&format!("echo ran; exit {harness_rc}")),
      );
      let out = std::process::Command::new("sh").args(["-c", &script]).output().unwrap();
      assert_eq!(String::from_utf8_lossy(&out.stdout), "ran\ngit push git://h:1/pull.git HEAD\n");
      assert_eq!(out.status.code(), Some(want), "harness {harness_rc}, push {push_rc}");
    }
  }

  #[test]
  fn git_transport_entry_clones_before_harness() {
    let entry = git_transport_entry("echo hi", false, "bot", "bot@example.com");
    assert!(entry.contains("ip -4 route show default"));
    assert!(entry.contains("git clone"));
    assert!(entry.contains("transport.git"));
    assert!(entry.contains(&format!("mkdir -p {AGENT_REPO}/tmp")));
    assert!(entry.contains("origin/main missing after git transport clone"));
    assert!(entry.contains("echo hi"));
    assert!(!entry.contains("pull.git"));
    let entry = git_transport_entry("echo hi", true, "bot", "bot@example.com");
    assert!(entry.contains("pull.git"));
    assert!(entry.contains("user.email"));
  }

  #[test]
  fn opencode_model_provider_is_first_path_segment() {
    assert_eq!(opencode_model_provider("openai/gpt-5.5"), "openai");
    assert_eq!(opencode_model_provider("nebius-glm/zai-org/GLM-5.2"), "nebius-glm");
    assert_eq!(opencode_model_provider("standalone"), "standalone");
  }

  #[test]
  fn opencode_expired_provider_flags_only_expired_oauth() {
    let _env = test_env_lock();
    // A fake opencode data home with an EXPIRED openai OAuth login, a valid claude OAuth login,
    // and a never-expiring nebius API key.
    let base = std::env::temp_dir().join(format!("scsh-oc-exp-{}", std::process::id()));
    let auth_dir = base.join("opencode");
    std::fs::create_dir_all(&auth_dir).unwrap();
    std::fs::write(
      auth_dir.join("auth.json"),
      r#"{
        "openai": {"type": "oauth", "access": "x", "expires": 1000000000000},
        "anthropic": {"type": "oauth", "access": "y", "expires": 99999999999999},
        "nebius": {"type": "api", "key": "k"}
      }"#,
    )
    .unwrap();
    let xdg = base.clone().into_os_string();
    let prev = std::env::var_os("XDG_DATA_HOME");
    std::env::set_var("XDG_DATA_HOME", &xdg);
    // openai OAuth is long-expired → flagged with the provider name.
    assert_eq!(opencode_expired_provider("openai/gpt-5.5").as_deref(), Some("openai"));
    // A valid OAuth login is not flagged.
    assert_eq!(opencode_expired_provider("anthropic/claude"), None);
    // A static API key never expires.
    assert_eq!(opencode_expired_provider("nebius/whatever"), None);
    // An unknown provider (no auth entry) is not flagged.
    assert_eq!(opencode_expired_provider("mystery/model"), None);
    match prev {
      Some(v) => std::env::set_var("XDG_DATA_HOME", v),
      None => std::env::remove_var("XDG_DATA_HOME"),
    }
    let _ = std::fs::remove_dir_all(&base);
  }

  #[test]
  fn opencode_providers_for_models_dedupes_and_sorts() {
    let models = std::collections::HashSet::from([
      "openai/gpt-5.5".into(),
      "openai/gpt-5.4-mini-fast".into(),
      "nebius-glm/zai-org/GLM-5.2".into(),
    ]);
    assert_eq!(opencode_providers_for_models(&models), vec!["nebius-glm".to_string(), "openai".to_string()]);
  }

  #[test]
  fn requested_opencode_models_collects_explicit_models_from_selection() {
    let skills = vec![
      crate::config::ResolvedInvocation {
        options: crate::invocation::Options::default(),
        name: "a".into(),
        skill_source: "add".into(),
        harness: Harness::Opencode,
        model: Some("openai/gpt-5.5".into()),
        effort: None,
        memory: None,
        tmpfs: None,
        profile: None,
        commits: false,
        commit_identity: None,
        timeout: None,
        inactivity_timeout: None,
        retry_for: None,
        retry_signature_cap: None,
        env: vec![],
        result: "tmp/a.json".into(),
        terminal: crate::config::Terminal::default(),
        delivery: crate::config::SkillDelivery::Repo,
        installed_files: Vec::new(),
        artifacts: Vec::new(),
      },
      crate::config::ResolvedInvocation {
        options: crate::invocation::Options::default(),
        name: "b".into(),
        skill_source: "add".into(),
        harness: Harness::Claude,
        model: Some("sonnet".into()),
        effort: None,
        memory: None,
        tmpfs: None,
        profile: None,
        commits: false,
        commit_identity: None,
        timeout: None,
        inactivity_timeout: None,
        retry_for: None,
        retry_signature_cap: None,
        env: vec![],
        result: "tmp/b.json".into(),
        terminal: crate::config::Terminal::default(),
        delivery: crate::config::SkillDelivery::Repo,
        installed_files: Vec::new(),
        artifacts: Vec::new(),
      },
      crate::config::ResolvedInvocation {
        options: crate::invocation::Options::default(),
        name: "c".into(),
        skill_source: "add".into(),
        harness: Harness::Opencode,
        model: None,
        effort: None,
        memory: None,
        tmpfs: None,
        profile: None,
        commits: false,
        commit_identity: None,
        timeout: None,
        inactivity_timeout: None,
        retry_for: None,
        retry_signature_cap: None,
        env: vec![],
        result: "tmp/c.json".into(),
        terminal: crate::config::Terminal::default(),
        delivery: crate::config::SkillDelivery::Repo,
        installed_files: Vec::new(),
        artifacts: Vec::new(),
      },
    ];
    let set = requested_opencode_models(&skills);
    assert_eq!(set.len(), 1);
    assert!(set.contains("openai/gpt-5.5"));
  }

  #[test]
  fn parse_opencode_models_collects_trimmed_lines() {
    let set = parse_opencode_models("openai/gpt-5.5\n\nnebius-glm/zai-org/GLM-5.2\n");
    assert_eq!(set.len(), 2);
    assert!(set.contains("openai/gpt-5.5"));
    assert!(set.contains("nebius-glm/zai-org/GLM-5.2"));
  }

  #[test]
  fn opencode_model_probe_checks_listed_models() {
    let probe = OpencodeModelProbe { available: Some(std::collections::HashSet::from(["openai/gpt-5.5".into()])) };
    assert!(probe.check_model("openai/gpt-5.5").is_ok());
    let err = probe.check_model("openai/other").unwrap_err();
    assert!(err.contains("openai/other"));
    assert!(err.contains("opencode models"));
  }

  #[test]
  fn opencode_model_probe_skips_when_not_loaded() {
    let probe = OpencodeModelProbe { available: None };
    assert!(probe.check_model("any/model").is_ok());
  }

  #[test]
  fn opencode_model_probe_rejects_when_model_list_empty() {
    let probe = OpencodeModelProbe { available: Some(std::collections::HashSet::new()) };
    assert!(probe.check_model("openai/anything").is_err());
  }

  #[test]
  fn opencode_model_probe_for_selected_skips_without_explicit_models() {
    let skills = vec![crate::config::ResolvedInvocation {
      options: crate::invocation::Options::default(),
      name: "add".into(),
      skill_source: "add".into(),
      harness: Harness::Opencode,
      model: None,
      effort: None,
      memory: None,
      tmpfs: None,
      profile: None,
      commits: false,
      commit_identity: None,
      timeout: None,
      inactivity_timeout: None,
      retry_for: None,
      retry_signature_cap: None,
      env: vec![],
      result: "tmp/add.json".into(),
      terminal: crate::config::Terminal::default(),
      delivery: crate::config::SkillDelivery::Repo,
      installed_files: Vec::new(),
      artifacts: Vec::new(),
    }];
    let probe = OpencodeModelProbe::for_selected(&skills);
    assert!(probe.check_model("openai/anything").is_ok());
  }

  /// The keychain item a logged-out `claude` leaves behind: both tokens blanked, expiry 0.
  const CLAUDE_LOGGED_OUT_BLOB: &str = r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"","expiresAt":0,"scopes":["user:inference"],"subscriptionType":"max"}}"#;
  const CLAUDE_LOGIN_BLOB: &str =
    r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-x","refreshToken":"sk-ant-ort01-y","expiresAt":1}}"#;

  #[test]
  fn claude_credentials_have_login_needs_a_token() {
    assert!(claude_credentials_have_login(CLAUDE_LOGIN_BLOB));
    assert!(claude_credentials_have_login(r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"r"}}"#));
    assert!(claude_credentials_have_login(r#"{"claudeAiOauth":{"accessToken":"a"}}"#));
    assert!(!claude_credentials_have_login(CLAUDE_LOGGED_OUT_BLOB));
    assert!(!claude_credentials_have_login(r#"{"claudeAiOauth":{}}"#));
    assert!(!claude_credentials_have_login(r#"{"mcpOAuth":{"accessToken":"a"}}"#));
    assert!(!claude_credentials_have_login("not json"));
  }

  #[test]
  fn pick_claude_login_skips_a_logged_out_login() {
    let login = || Some(CLAUDE_LOGIN_BLOB.to_string());
    let logged_out = || Some(CLAUDE_LOGGED_OUT_BLOB.to_string());
    let file = |blob: &str| Some(blob.to_string());
    assert_eq!(pick_claude_login(file(CLAUDE_LOGIN_BLOB), logged_out), Ok(CLAUDE_LOGIN_BLOB.to_string()));
    assert_eq!(pick_claude_login(file(CLAUDE_LOGGED_OUT_BLOB), login), Ok(CLAUDE_LOGIN_BLOB.to_string()));
    assert_eq!(pick_claude_login(None, login), Ok(CLAUDE_LOGIN_BLOB.to_string()));
    assert_eq!(pick_claude_login(None, logged_out), Err(Some("the macOS keychain")));
    assert_eq!(pick_claude_login(file(CLAUDE_LOGGED_OUT_BLOB), logged_out), Err(Some("~/.claude/.credentials.json")));
    assert_eq!(pick_claude_login(file(CLAUDE_LOGGED_OUT_BLOB), || None), Err(Some("~/.claude/.credentials.json")));
    assert_eq!(pick_claude_login(None, || None), Err(None));
  }

  #[test]
  fn pick_claude_login_reads_the_keychain_only_without_a_file_login() {
    let untouched = || -> Option<String> { panic!("keychain read") };
    assert!(pick_claude_login(Some(CLAUDE_LOGIN_BLOB.to_string()), untouched).is_ok());
  }

  #[test]
  fn credential_fingerprints_tell_values_apart_without_showing_them() {
    let a = credential_fingerprint("sk-ant-oat01-first");
    assert_eq!(a.len(), 12);
    assert!(a.chars().all(|c| c.is_ascii_hexdigit()), "{a}");
    assert_eq!(a, credential_fingerprint("sk-ant-oat01-first"));
    assert_ne!(a, credential_fingerprint("sk-ant-oat01-second"));
    // Salted: not the plain SHA-256 of the value.
    assert!(!crate::sha256::sha256_hex(b"sk-ant-oat01-first").starts_with(&a));
  }

  #[test]
  fn stale_daemon_credentials_lists_what_this_shell_would_change() {
    let shell = vec![(CLAUDE_OAUTH_TOKEN_ENV, "aaa".to_string()), (OPENAI_API_KEY_ENV, "bbb".to_string())];
    let daemon = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
      pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    };
    assert!(stale_daemon_credentials(&shell, &daemon(&[(CLAUDE_OAUTH_TOKEN_ENV, "aaa"), (OPENAI_API_KEY_ENV, "bbb")]))
      .is_empty());
    assert_eq!(
      stale_daemon_credentials(&shell, &daemon(&[(CLAUDE_OAUTH_TOKEN_ENV, "old"), (OPENAI_API_KEY_ENV, "bbb")])),
      vec![CLAUDE_OAUTH_TOKEN_ENV]
    );
    assert_eq!(stale_daemon_credentials(&shell, &daemon(&[(CLAUDE_OAUTH_TOKEN_ENV, "aaa")])), vec![OPENAI_API_KEY_ENV]);
    // Only the daemon holds it: restarting from this shell would drop it, so it is not listed.
    assert!(stale_daemon_credentials(&[], &daemon(&[(CLAUDE_OAUTH_TOKEN_ENV, "aaa")])).is_empty());
  }

  #[test]
  fn claude_container_auth_accepts_oauth_token_env() {
    let _env = test_env_lock();
    let key = CLAUDE_OAUTH_TOKEN_ENV;
    let prev = std::env::var_os(key);
    std::env::set_var(key, "test-token");
    assert!(claude_container_auth_ready());
    match prev {
      Some(v) => std::env::set_var(key, v),
      None => std::env::remove_var(key),
    }
  }

  #[test]
  fn check_claude_harness_errors_without_token_or_credentials_file() {
    let _env = test_env_lock();
    let key = CLAUDE_OAUTH_TOKEN_ENV;
    let prev = std::env::var_os(key);
    let prev_home = std::env::var_os("HOME");
    let empty_home = std::env::temp_dir().join(format!("scsh-empty-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&empty_home);
    std::fs::create_dir_all(&empty_home).unwrap();
    std::env::remove_var(key);
    std::env::set_var("HOME", &empty_home);
    let err = check_harness_host(Harness::Claude).unwrap_err();
    assert!(err.contains("CLAUDE_CODE_OAUTH_TOKEN"));
    assert!(err.contains("setup-token"));
    match prev {
      Some(v) => std::env::set_var(key, v),
      None => std::env::remove_var(key),
    }
    match prev_home {
      Some(v) => std::env::set_var("HOME", v),
      None => std::env::remove_var("HOME"),
    }
    let _ = std::fs::remove_dir_all(&empty_home);
  }

  #[test]
  fn an_auth_opt_out_leaves_a_harness_available_only_through_a_forwarded_key() {
    let _env = test_env_lock();
    let names = ["SCSH_NO_GROK_AUTH", XAI_API_KEY_ENV, "SCSH_NO_CLINE_AUTH", CLINE_API_KEY_ENV];
    let saved: Vec<_> = names.iter().map(|name| (name, std::env::var_os(name))).collect();
    std::env::set_var("SCSH_NO_GROK_AUTH", "1");
    std::env::remove_var(XAI_API_KEY_ENV);
    // Whatever ~/.grok holds, the opt-out keeps it out of the container.
    let err = check_harness_host(Harness::Grok).unwrap_err();
    assert!(err.contains("SCSH_NO_GROK_AUTH") && err.contains("XAI_API_KEY"), "{err}");
    std::env::set_var(XAI_API_KEY_ENV, "xai-test");
    assert_eq!(check_harness_host(Harness::Grok), Ok(()), "the API key is still forwarded");
    // Cline's opt-out withholds the key as well, so no key can make it available.
    std::env::set_var("SCSH_NO_CLINE_AUTH", "1");
    std::env::set_var(CLINE_API_KEY_ENV, "cline-test");
    let err = check_harness_host(Harness::ClineHeadless).unwrap_err();
    assert!(err.starts_with("cline harness unavailable (SCSH_NO_CLINE_AUTH"), "{err}");
    for (name, value) in saved {
      match value {
        Some(value) => std::env::set_var(name, value),
        None => std::env::remove_var(name),
      }
    }
  }

  #[test]
  fn utc_timestamp_formats_known_epochs() {
    assert_eq!(format_utc_timestamp(0), "19700101-000000");
    assert_eq!(format_utc_timestamp(1_700_000_000), "20231114-221320");
  }

  #[test]
  fn run_dir_and_backup_names() {
    assert_eq!(run_dir_name(1_700_000_000, "add", "docker"), "scsh-20231114-221320-utc-run-add");
    // skill names are sanitized for the filesystem.
    assert_eq!(run_dir_name(0, "My Skill!", "docker"), "scsh-19700101-000000-utc-run-my-skill");
    assert_eq!(backup_name("add_result.json", 1_700_000_000), "add_result.json.bak.20231114-221320-utc");
  }

  #[test]
  fn truncate_middle_keeps_ends() {
    assert_eq!(truncate_middle("abcdef", 6), "abcdef");
    assert_eq!(truncate_middle("abcdefgh", 6), "ab..gh");
    assert_eq!(truncate_middle("abcdefgh", 5), "ab..h");
  }

  #[test]
  fn apple_container_run_dir_fits_long_reviewer_names() {
    let skill = "reviewability-reviewer-opencode-glm-5.2";
    let name = apple_container_run_dir_name_with_nonce(skill, "abcdef");
    assert_eq!(name, "scsh-abcdef-run-reviewability-reviewer-opencode-glm-5.2");
    assert!(name.len() <= CONTAINER_ID_MAX_LEN);
    assert!(is_scsh_run_dir_name(&name));
  }

  #[test]
  fn apple_container_run_dir_middle_truncates_when_needed() {
    let skill = "a".repeat(80);
    let name = apple_container_run_dir_name_with_nonce(&skill, "abcdef");
    assert!(name.len() <= CONTAINER_ID_MAX_LEN);
    assert!(name.contains(".."));
    assert!(name.starts_with("scsh-abcdef-run-"));
    assert!(is_scsh_run_dir_name(&name));
  }

  #[test]
  fn is_scsh_run_dir_name_recognizes_both_formats() {
    assert!(is_scsh_run_dir_name("scsh-20231114-221320-utc-run-add"));
    assert!(is_scsh_run_dir_name("scsh-abcdef-run-add"));
    assert!(!is_scsh_run_dir_name("scsh-installskills-1-2"));
    assert!(!is_scsh_run_dir_name("scsh-abcdefg-run-add"));
  }

  #[test]
  fn branch_materialization_skips_head_and_current() {
    let refs = "origin/HEAD\norigin/main\norigin/feature-x\norigin/release\n";
    assert_eq!(local_branches_to_create(refs, "main"), vec!["feature-x", "release"]);
    // nothing to create when only HEAD and the current branch exist.
    assert!(local_branches_to_create("origin/HEAD\norigin/main\n", "main").is_empty());
  }

  #[test]
  fn base_branch_prefers_main_then_master() {
    assert_eq!(base_branch("feature\nmain\nmaster\n"), Some("main"));
    assert_eq!(base_branch("master\nfeature\n"), Some("master"));
    // Neither mainline name present: the caller must refuse rather than guess a base.
    assert_eq!(base_branch("trunk\ndevelop\n"), None);
    assert_eq!(base_branch(""), None);
    // A branch whose name merely CONTAINS a mainline name is not the mainline.
    assert_eq!(base_branch("mainline\nmastermind\n"), None);
  }

  #[test]
  fn pinning_the_base_moves_only_the_mainline_branch() {
    let tmp = std::env::temp_dir().join(format!("scsh-run-base-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let root = tmp.join("root");
    let bare = tmp.join("bare.git");
    let git = |dir: &Path, args: &[&str]| {
      crate::git_command().arg("-C").arg(dir).args(args).status().unwrap();
    };
    crate::git_command().args(["init", "-q"]).arg(&root).status().unwrap();
    git(&root, &["config", "user.email", "reviewer@example.invalid"]);
    git(&root, &["config", "user.name", "reviewer"]);
    // main: base commit, then a commit that must NOT be part of the reviewed range.
    std::fs::write(root.join("f"), "base").unwrap();
    git(&root, &["add", "f"]);
    git(&root, &["commit", "-qm", "base"]);
    git(&root, &["branch", "-M", "main"]);
    let base_sha = git_stdout(&root, &["rev-parse", "HEAD"]).unwrap().trim().to_string();
    std::fs::write(root.join("f"), "moved on").unwrap();
    git(&root, &["add", "f"]);
    git(&root, &["commit", "-qm", "main moved on"]);
    let moved_sha = git_stdout(&root, &["rev-parse", "HEAD"]).unwrap().trim().to_string();
    git(&root, &["checkout", "-q", "-b", "feature", &base_sha]);
    std::fs::write(root.join("f"), "feature").unwrap();
    git(&root, &["add", "f"]);
    git(&root, &["commit", "-qm", "feature"]);

    // Bind-mount transport: the clone's main is repointed, the caller's is untouched.
    let clone = tmp.join("clone");
    crate::git_command().args(["clone", "-q"]).arg(&root).arg(&clone).status().unwrap();
    git(&clone, &["branch", "--force", "main", "origin/main"]);
    pin_clone_base(&clone, "main", &base_sha).unwrap();
    assert_eq!(git_stdout(&clone, &["rev-parse", "main"]).unwrap().trim(), base_sha);
    assert_eq!(git_stdout(&root, &["rev-parse", "main"]).unwrap().trim(), moved_sha, "caller repo must not move");

    // Apple Containers transport: the pushed bare gets the same pinned mainline.
    push_transport_refs(&root, &bare).unwrap();
    assert_eq!(git_stdout(&bare, &["rev-parse", "main"]).unwrap().trim(), moved_sha, "push mirrors the host first");
    pin_transport_base(&bare, "main", &base_sha).unwrap();
    assert_eq!(git_stdout(&bare, &["rev-parse", "main"]).unwrap().trim(), base_sha);

    let _ = std::fs::remove_dir_all(&tmp);
  }

  #[test]
  fn shell_join_quotes_when_needed() {
    assert_eq!(shell_join(&["docker".into(), "build".into()]), "docker build");
    assert_eq!(shell_join(&["a b".into()]), "'a b'");
  }
}
