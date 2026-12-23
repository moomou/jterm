//! Remote GitHub Releases auto-update engine for `jterm`.
//!
//! - Queries GitHub Releases API (`https://api.github.com/repos/<owner>/<repo>/releases/latest`)
//!   with `ETag` / `If-None-Match` caching (`304 Not Modified` avoids API rate limits).
//! - Automatically falls back to the unthrottled `https://github.com/<owner>/<repo>/releases/latest`
//!   redirect when the GitHub API returns HTTP 403/429.
//! - Uses strict HTTPS-only `/usr/bin/curl`, verifies downloads against `SHA256SUMS.txt`,
//!   and atomically replaces `JTerm.app` (macOS) or the `jterm` binary (Linux) with rollback.

pub mod checksum;
pub mod install;
#[cfg(test)]
mod tests;

use jterm_profile::AppConfig;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_UPDATE_REPO: &str = "moomou/jterm";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub version: String,
    pub name: String,
    pub body: String,
    pub html_url: String,
    pub published_at: Option<String>,
    pub draft: bool,
    pub prerelease: bool,
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckResult {
    UpToDate {
        current_version: String,
        latest: ReleaseInfo,
    },
    UpdateAvailable {
        current_version: String,
        release: ReleaseInfo,
    },
}

#[derive(Debug, Clone)]
pub struct UpdateConfig {
    pub repo: String,
    pub current_version: String,
    pub api_base_url: String,
    pub web_base_url: String,
    pub state_path: PathBuf,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub check_interval_hours: u64,
    /// Only enabled in local-loopback unit tests; production always enforces HTTPS + GitHub hosts.
    pub allow_insecure_http: bool,
}

impl UpdateConfig {
    pub fn from_app_config(cfg: &AppConfig) -> Self {
        let env_repo = std::env::var("JTERM_UPDATE_REPO")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let repo = env_repo.unwrap_or_else(|| {
            if cfg.update_repo.trim().is_empty() {
                DEFAULT_UPDATE_REPO.to_string()
            } else {
                cfg.update_repo.trim().to_string()
            }
        });
        Self {
            repo,
            current_version: CURRENT_VERSION.to_string(),
            api_base_url: "https://api.github.com".to_string(),
            web_base_url: "https://github.com".to_string(),
            state_path: default_update_state_path(),
            check_interval_hours: cfg.update_check_interval_hours.max(1),
            allow_insecure_http: false,
        }
    }

    pub fn releases_page_url(&self) -> String {
        format!(
            "{}/{}/releases",
            self.web_base_url.trim_end_matches('/'),
            self.repo
        )
    }
}

pub fn default_update_state_path() -> PathBuf {
    AppConfig::native_config_path()
        .parent()
        .map(|p| p.join("update-state.json"))
        .unwrap_or_else(|| PathBuf::from("/tmp/jterm-update-state.json"))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateState {
    pub repo: String,
    pub last_checked_unix: u64,
    pub etag: Option<String>,
    pub cached_release: Option<ReleaseInfo>,
}

impl UpdateState {
    pub fn load(path: &Path) -> Option<Self> {
        let bytes = std::fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize update state: {e}"))?;
        let tmp = path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        std::fs::write(&tmp, json)
            .map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| format!("failed to persist {}: {e}", path.display()))
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Returns true if an automatic periodic check should run now according to `update-state.json`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn should_auto_check(cfg: &UpdateConfig) -> bool {
    let Some(state) = UpdateState::load(&cfg.state_path) else {
        return true;
    };
    if state.repo != cfg.repo {
        return true;
    }
    let interval_secs = cfg.check_interval_hours.saturating_mul(3600);
    unix_now_secs().saturating_sub(state.last_checked_unix) >= interval_secs
}

/// Validate `owner/repo` syntax so untrusted config cannot inject URL paths or query strings.
pub fn validate_repo(repo: &str) -> Result<(), String> {
    let parts: Vec<&str> = repo.split('/').collect();
    if parts.len() != 2 {
        return Err(format!(
            "invalid GitHub repository '{repo}': expected 'owner/repo'"
        ));
    }
    for seg in parts {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || !seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(format!(
                "invalid GitHub repository '{repo}': unsupported characters"
            ));
        }
    }
    Ok(())
}

/// Ensure download & release URLs use HTTPS on trusted GitHub hosts (or loopback in tests).
pub fn validate_remote_url(url: &str, allow_insecure_http: bool) -> Result<(), String> {
    let rest = if let Some(r) = url.strip_prefix("https://") {
        r
    } else if allow_insecure_http {
        if let Some(r) = url.strip_prefix("http://") {
            let host = r.split('/').next().unwrap_or("");
            if host.starts_with("127.0.0.1:") || host == "127.0.0.1" || host.starts_with("localhost:") {
                return Ok(());
            }
            return Err(format!("insecure URL outside loopback rejected: {url}"));
        } else {
            return Err(format!("unsupported URL scheme: {url}"));
        }
    } else {
        return Err(format!("non-HTTPS release URL rejected: {url}"));
    };

    let authority = rest.split('/').next().unwrap_or("");
    let host = authority
        .split('@')
        .next_back()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    let trusted = host == "github.com"
        || host == "api.github.com"
        || host.ends_with(".githubusercontent.com");
    if !trusted {
        return Err(format!("untrusted release host '{host}' in URL: {url}"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreIdent {
    Numeric(u64),
    AlphaNum(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::AlphaNum(_)) => Ordering::Less,
            (Self::AlphaNum(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::AlphaNum(a), Self::AlphaNum(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pre: Option<Vec<PreIdent>>,
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub fn normalize_version(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed)
        .to_string()
}

pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let s = normalize_version(raw);
    let no_build = s.split('+').next()?;
    let (core, pre_str) = match no_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (no_build, None),
    };
    let mut nums = core.split('.');
    let major = nums.next()?.parse::<u64>().ok()?;
    let minor = nums.next()?.parse::<u64>().ok()?;
    let patch = match nums.next() {
        Some(p) => p.parse::<u64>().ok()?,
        None => 0,
    };
    if nums.next().is_some() {
        return None;
    }
    let pre = if let Some(ps) = pre_str {
        if ps.is_empty() {
            return None;
        }
        let mut idents = Vec::new();
        for part in ps.split('.') {
            if part.is_empty() {
                return None;
            }
            if let Ok(n) = part.parse::<u64>() {
                idents.push(PreIdent::Numeric(n));
            } else {
                idents.push(PreIdent::AlphaNum(part.to_string()));
            }
        }
        Some(idents)
    } else {
        None
    };
    Some(SemVer {
        major,
        minor,
        patch,
        pre,
    })
}

pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

pub(crate) fn curl_binary() -> &'static str {
    if Path::new("/usr/bin/curl").exists() {
        "/usr/bin/curl"
    } else {
        "curl"
    }
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    html_url: String,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

fn parse_github_release_json(
    bytes: &[u8],
    allow_insecure_http: bool,
) -> Result<ReleaseInfo, String> {
    let raw: GhRelease = serde_json::from_slice(bytes)
        .map_err(|e| format!("failed to parse GitHub release JSON: {e}"))?;
    if raw.tag_name.trim().is_empty() {
        return Err("GitHub release JSON missing tag_name".to_string());
    }
    validate_remote_url(&raw.html_url, allow_insecure_http)?;
    let mut assets = Vec::with_capacity(raw.assets.len());
    for a in raw.assets {
        if validate_remote_url(&a.browser_download_url, allow_insecure_http).is_ok() {
            assets.push(ReleaseAsset {
                name: a.name,
                browser_download_url: a.browser_download_url,
                size: a.size,
            });
        }
    }
    let version = normalize_version(&raw.tag_name);
    Ok(ReleaseInfo {
        tag_name: raw.tag_name,
        version,
        name: raw.name.unwrap_or_default(),
        body: raw.body.unwrap_or_default(),
        html_url: raw.html_url,
        published_at: raw.published_at,
        draft: raw.draft,
        prerelease: raw.prerelease,
        assets,
    })
}

fn extract_header_value(headers: &str, header_name: &str) -> Option<String> {
    let needle = header_name.to_ascii_lowercase();
    let mut found = None;
    for line in headers.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().to_ascii_lowercase() == needle {
                let val = v.trim();
                if !val.is_empty() {
                    found = Some(val.to_string());
                }
            }
        }
    }
    found
}

fn parse_redirect_tag_from_location(location: &str) -> Option<String> {
    let trimmed = location.trim();
    let idx = trimmed.find("/releases/tag/")?;
    let after = &trimmed[idx + "/releases/tag/".len()..];
    let tag = after.split(&['?', '#', '/'][..]).next()?.trim();
    if tag.is_empty()
        || !tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
    {
        return None;
    }
    Some(tag.to_string())
}

fn build_synthetic_release_for_tag(cfg: &UpdateConfig, tag: &str) -> ReleaseInfo {
    let web = cfg.web_base_url.trim_end_matches('/');
    let base_dl = format!("{web}/{}/releases/download/{tag}", cfg.repo);
    let assets = vec![
        ReleaseAsset {
            name: format!("JTerm-{tag}-macos-universal.zip"),
            browser_download_url: format!("{base_dl}/JTerm-{tag}-macos-universal.zip"),
            size: None,
        },
        ReleaseAsset {
            name: format!("JTerm-{tag}-macos-universal.tar.gz"),
            browser_download_url: format!("{base_dl}/JTerm-{tag}-macos-universal.tar.gz"),
            size: None,
        },
        ReleaseAsset {
            name: format!("jterm-{tag}-linux-x86_64.tar.gz"),
            browser_download_url: format!("{base_dl}/jterm-{tag}-linux-x86_64.tar.gz"),
            size: None,
        },
        ReleaseAsset {
            name: "SHA256SUMS.txt".to_string(),
            browser_download_url: format!("{base_dl}/SHA256SUMS.txt"),
            size: None,
        },
    ];
    ReleaseInfo {
        tag_name: tag.to_string(),
        version: normalize_version(tag),
        name: format!("jterm {tag}"),
        body: String::new(),
        html_url: format!("{web}/{}/releases/tag/{tag}", cfg.repo),
        published_at: None,
        draft: false,
        prerelease: false,
        assets,
    }
}

fn fetch_latest_release_via_redirect(cfg: &UpdateConfig) -> Result<ReleaseInfo, String> {
    let url = format!(
        "{}/{}/releases/latest",
        cfg.web_base_url.trim_end_matches('/'),
        cfg.repo
    );
    validate_remote_url(&url, cfg.allow_insecure_http)?;

    let mut cmd = Command::new(curl_binary());
    cmd.args([
        "--silent",
        "--show-error",
        "--head",
        "--connect-timeout",
        "8",
        "--max-time",
        "15",
    ]);
    if !cfg.allow_insecure_http {
        cmd.args(["--proto", "=https"]);
    }
    cmd.arg("-H")
        .arg(format!("User-Agent: jterm/{}", cfg.current_version))
        .arg(&url);

    let out = cmd
        .output()
        .map_err(|e| format!("failed to invoke curl for redirect check: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "failed to query GitHub releases page: {}",
            stderr.trim()
        ));
    }
    let headers = String::from_utf8_lossy(&out.stdout);
    let location = extract_header_value(&headers, "location")
        .ok_or_else(|| "GitHub releases/latest did not return a redirect Location header".to_string())?;
    let tag = parse_redirect_tag_from_location(&location)
        .ok_or_else(|| format!("could not extract release tag from redirect '{location}'"))?;
    Ok(build_synthetic_release_for_tag(cfg, &tag))
}

/// Fetch the latest non-draft, non-prerelease GitHub release for `cfg.repo`.
pub fn fetch_latest_release(cfg: &UpdateConfig, use_etag: bool) -> Result<ReleaseInfo, String> {
    validate_repo(&cfg.repo)?;
    let url = format!(
        "{}/repos/{}/releases/latest",
        cfg.api_base_url.trim_end_matches('/'),
        cfg.repo
    );
    validate_remote_url(&url, cfg.allow_insecure_http)?;

    let prev_state = UpdateState::load(&cfg.state_path).filter(|s| s.repo == cfg.repo);
    let cached_etag = if use_etag {
        prev_state.as_ref().and_then(|s| s.etag.clone())
    } else {
        None
    };

    let tmp_dir = std::env::temp_dir().join(format!(
        "jterm-update-check-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
    ));
    std::fs::create_dir_all(&tmp_dir)
        .map_err(|e| format!("failed to create temp dir: {e}"))?;
    let hdr_path = tmp_dir.join("headers.txt");
    let body_path = tmp_dir.join("body.json");

    let mut cmd = Command::new(curl_binary());
    cmd.args([
        "--silent",
        "--show-error",
        "--location",
        "--connect-timeout",
        "8",
        "--max-time",
        "20",
    ]);
    if !cfg.allow_insecure_http {
        cmd.args(["--proto", "=https", "--proto-redir", "=https"]);
    }
    cmd.arg("-D")
        .arg(&hdr_path)
        .arg("-o")
        .arg(&body_path)
        .arg("-w")
        .arg("%{http_code}")
        .arg("-H")
        .arg("Accept: application/vnd.github+json")
        .arg("-H")
        .arg("X-GitHub-Api-Version: 2022-11-28")
        .arg("-H")
        .arg(format!("User-Agent: jterm/{}", cfg.current_version));

    if let Some(ref etag) = cached_etag {
        cmd.arg("-H").arg(format!("If-None-Match: {etag}"));
    }
    cmd.arg(&url);

    let output = cmd.output();
    let headers_text = std::fs::read_to_string(&hdr_path).unwrap_or_default();
    let body_bytes = std::fs::read(&body_path).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&tmp_dir);

    let out = match output {
        Ok(o) => o,
        Err(e) => return Err(format!("failed to launch curl: {e}")),
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("network error checking GitHub releases: {}", stderr.trim()));
    }

    let status_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let status_code: u16 = status_str
        .parse()
        .map_err(|_| format!("unexpected HTTP status from curl: '{status_str}'"))?;

    match status_code {
        304 => {
            if let Some(mut st) = prev_state {
                if let Some(rel) = st.cached_release.clone() {
                    st.last_checked_unix = unix_now_secs();
                    let _ = st.save(&cfg.state_path);
                    return Ok(rel);
                }
            }
            // Cache missing release body despite 304; re-fetch without ETag
            fetch_latest_release(cfg, false)
        }
        200 => {
            let release = parse_github_release_json(&body_bytes, cfg.allow_insecure_http)?;
            if release.draft || release.prerelease {
                return Err(format!(
                    "latest GitHub release {} is marked draft or prerelease",
                    release.tag_name
                ));
            }
            let new_etag = extract_header_value(&headers_text, "etag").or(cached_etag);
            let st = UpdateState {
                repo: cfg.repo.clone(),
                last_checked_unix: unix_now_secs(),
                etag: new_etag,
                cached_release: Some(release.clone()),
            };
            let _ = st.save(&cfg.state_path);
            Ok(release)
        }
        403 | 429 => {
            // GitHub unauthenticated API rate-limit hit -> fall back to unthrottled releases/latest redirect!
            let release = fetch_latest_release_via_redirect(cfg)?;
            let st = UpdateState {
                repo: cfg.repo.clone(),
                last_checked_unix: unix_now_secs(),
                etag: None,
                cached_release: Some(release.clone()),
            };
            let _ = st.save(&cfg.state_path);
            Ok(release)
        }
        404 => Err(format!("no published releases found for GitHub repo '{}'", cfg.repo)),
        code => Err(format!("GitHub Releases API returned HTTP {code}")),
    }
}

/// Check remote GitHub releases and compare against `cfg.current_version`.
pub fn check_for_updates(cfg: &UpdateConfig, use_etag: bool) -> Result<UpdateCheckResult, String> {
    let latest = fetch_latest_release(cfg, use_etag)?;
    if is_newer_version(&cfg.current_version, &latest.version) {
        Ok(UpdateCheckResult::UpdateAvailable {
            current_version: normalize_version(&cfg.current_version),
            release: latest,
        })
    } else {
        Ok(UpdateCheckResult::UpToDate {
            current_version: normalize_version(&cfg.current_version),
            latest,
        })
    }
}

/// Select the best downloadable archive asset for the given `(os, arch)`.
pub fn select_asset_for_platform<'a>(
    release: &'a ReleaseInfo,
    target_os: &str,
    target_arch: &str,
) -> Option<&'a ReleaseAsset> {
    if target_os == "macos" {
        let is_macos = |name: &str| {
            let l = name.to_ascii_lowercase();
            l.contains("macos") || l.contains("darwin")
        };
        release
            .assets
            .iter()
            .find(|a| {
                let l = a.name.to_ascii_lowercase();
                is_macos(&l) && l.contains("universal") && l.ends_with(".zip")
            })
            .or_else(|| {
                release.assets.iter().find(|a| {
                    let l = a.name.to_ascii_lowercase();
                    is_macos(&l) && l.contains("universal") && l.ends_with(".tar.gz")
                })
            })
            .or_else(|| {
                release.assets.iter().find(|a| {
                    let l = a.name.to_ascii_lowercase();
                    is_macos(&l) && (l.ends_with(".zip") || l.ends_with(".tar.gz"))
                })
            })
    } else if target_os == "linux" {
        let arch_l = target_arch.to_ascii_lowercase();
        release
            .assets
            .iter()
            .find(|a| {
                let l = a.name.to_ascii_lowercase();
                l.contains("linux") && l.contains(&arch_l) && l.ends_with(".tar.gz")
            })
            .or_else(|| {
                release.assets.iter().find(|a| {
                    let l = a.name.to_ascii_lowercase();
                    l.contains("linux") && l.contains(&arch_l) && l.ends_with(".zip")
                })
            })
    } else {
        None
    }
}

pub fn select_sha256sums_asset(release: &ReleaseInfo) -> Option<&ReleaseAsset> {
    release.assets.iter().find(|a| {
        let l = a.name.to_ascii_lowercase();
        l == "sha256sums.txt" || l.ends_with("sha256sums.txt")
    })
}

/// Format Markdown release notes into a concise plain-text preview for dialogs / CLI output.
pub fn format_release_notes_preview(body: &str, max_chars: usize) -> String {
    let mut cleaned_lines = Vec::new();
    for raw_line in body.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let no_hdr = trimmed.trim_start_matches('#').trim();
        let no_bold = no_hdr.replace("**", "").replace('`', "");
        if !no_bold.is_empty() {
            cleaned_lines.push(no_bold);
        }
    }
    let joined = cleaned_lines.join("\n");
    if joined.chars().count() <= max_chars {
        return joined;
    }
    let truncated: String = joined.chars().take(max_chars.saturating_sub(1)).collect();
    let clean_cut = truncated
        .rfind(|c: char| c == '\n' || c.is_ascii_whitespace())
        .filter(|&idx| idx > max_chars / 2)
        .map(|idx| &truncated[..idx])
        .unwrap_or(&truncated);
    format!("{}…", clean_cut.trim_end())
}
