use crate::smart_selection::{is_word_char, SmartSelectionPrecision, SmartSelector};
use plist::Dictionary;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Semantic History action configured in the iTerm2 profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SemanticHistoryAction {
    BestEditor,
    DefaultApp,
    CustomEditor(String),
    RunCommand(String),
    OpenUrl(String),
}

impl Default for SemanticHistoryAction {
    fn default() -> Self {
        Self::BestEditor
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticHistoryConfig {
    pub action: SemanticHistoryAction,
    pub editor_bundle_id: Option<String>,
    pub command_template: String,
}

impl Default for SemanticHistoryConfig {
    fn default() -> Self {
        Self {
            action: SemanticHistoryAction::BestEditor,
            editor_bundle_id: None,
            command_template: String::new(),
        }
    }
}

impl SemanticHistoryConfig {
    pub fn from_iterm_plist_dict(dict: &Dictionary) -> Self {
        let action_str = dict.get("action").and_then(|v| v.as_string()).unwrap_or("best editor");
        let editor = dict
            .get("editor")
            .and_then(|v| v.as_string())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let text = dict
            .get("text")
            .and_then(|v| v.as_string())
            .unwrap_or("")
            .to_string();
        let action = match action_str {
            "best editor" => SemanticHistoryAction::BestEditor,
            "default" => SemanticHistoryAction::DefaultApp,
            "editor" => SemanticHistoryAction::CustomEditor(
                editor.clone().unwrap_or_default(),
            ),
            "command" | "raw action" => SemanticHistoryAction::RunCommand(text.clone()),
            "url" => SemanticHistoryAction::OpenUrl(text.clone()),
            _ => SemanticHistoryAction::BestEditor,
        };
        Self {
            action,
            editor_bundle_id: editor,
            command_template: text,
        }
    }
}

/// Explicit remote artifact stamped onto a terminal line by shell integration / `it2artifact`
/// via `OSC 1337;Artifact=...` (also works seamlessly through tmux DCS passthrough).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteArtifact {
    /// Connection identity (`user@host` or SSH alias / ControlMaster target).
    pub host: String,
    /// Optional SSH port override.
    pub port: Option<u16>,
    /// Canonical absolute remote path.
    pub abs_path: String,
    /// Optional connection/session identifier.
    pub conn_id: Option<String>,
    /// Optional kind hint (`file`, `image`, `dir`).
    pub kind: Option<String>,
    /// Optional byte size hint.
    pub size: Option<u64>,
    /// Column span `[start_col, end_col)` on the screen row where this artifact is clickable.
    pub start_col: usize,
    pub end_col: usize,
}

/// Resolved Cmd+Click target produced by Semantic History.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticTarget {
    /// Open URL in default browser (from OSC 8 hyperlink or detected URL).
    Url(String),
    /// Deterministic remote artifact (from explicit `OSC 1337;Artifact=`).
    ExplicitRemoteArtifact(RemoteArtifact),
    /// Inferred remote file path using line's `RemoteHost` + `CurrentDir` metadata (SCP fallback).
    InferredRemoteFile {
        host: String,
        remote_path: String,
        line: Option<u32>,
        col: Option<u32>,
    },
    /// Local filesystem file path (resolved relative to line's `CurrentDir` if relative).
    LocalFile {
        path: PathBuf,
        line: Option<u32>,
        col: Option<u32>,
    },
}

/// Split an optional `:line` or `:line:col` suffix from a clicked path token.
pub fn split_path_line_col(token: &str) -> (&str, Option<u32>, Option<u32>) {
    let trimmed = token
        .trim()
        .trim_matches(|c| matches!(c, '\'' | '"' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';'));
    let trimmed = trimmed.trim_end_matches(':');
    let parts: Vec<&str> = trimmed.rsplitn(3, ':').collect();
    if parts.len() == 3 {
        if let (Ok(col), Ok(line)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
            return (parts[2], Some(line), Some(col));
        }
    }
    if parts.len() >= 2 {
        if let Ok(line) = parts[0].parse::<u32>() {
            let base = &trimmed[..trimmed.len() - parts[0].len() - 1];
            return (base, Some(line), None);
        }
    }
    (trimmed, None, None)
}

#[inline]
fn strip_dot_local_ascii(host: &str) -> Option<&str> {
    if host.len() > 6 && host[host.len() - 6..].eq_ignore_ascii_case(".local") {
        Some(&host[..host.len() - 6])
    } else {
        None
    }
}

/// Return `true` if `candidate` (either `host` or `user@host`) refers to this local machine
/// given the machine's known local hostnames (e.g. live `gethostname()`, `NSProcessInfo.hostName`,
/// and initial hostname).
pub fn is_local_hostname(candidate: &str, local_hostnames: &[String]) -> bool {
    let host = candidate
        .split('@')
        .next_back()
        .unwrap_or(candidate)
        .trim()
        .trim_end_matches('.');
    if host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || host == "::1"
        || host == "[::1]"
    {
        return true;
    }
    let host_bare_or_local = strip_dot_local_ascii(host)
        .or_else(|| (!host.contains('.')).then_some(host));
    for local in local_hostnames {
        let local_norm = local.trim().trim_end_matches('.');
        if local_norm.is_empty() {
            continue;
        }
        if host.eq_ignore_ascii_case(local_norm) {
            return true;
        }
        if let Some(hb) = host_bare_or_local {
            let local_bare_or_local = strip_dot_local_ascii(local_norm)
                .or_else(|| (!local_norm.contains('.')).then_some(local_norm));
            if let Some(lb) = local_bare_or_local {
                if hb.eq_ignore_ascii_case(lb) {
                    return true;
                }
            }
        }
    }
    false
}

fn percent_decode_url_path(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse a `file://[host]/path` URL into `(optional_host, decoded_abs_path)`.
fn parse_file_url(raw: &str) -> Option<(Option<&str>, String)> {
    let rest = raw.strip_prefix("file://")?;
    let without_frag = rest.split(['#', '?']).next().unwrap_or(rest);
    let (host, path_part) = without_frag.split_once('/')?;
    let host_opt = (!host.is_empty()).then_some(host);
    let decoded = percent_decode_url_path(&format!("/{path_part}"));
    Some((host_opt, decoded))
}

fn resolve_file_url(url: &str, local_hostnames: &[String]) -> Option<SemanticTarget> {
    let (host_opt, decoded_path) = parse_file_url(url)?;
    if let Some(host) = host_opt {
        if !is_local_hostname(host, local_hostnames) {
            return Some(SemanticTarget::InferredRemoteFile {
                host: host.to_string(),
                remote_path: decoded_path,
                line: None,
                col: None,
            });
        }
    }
    Some(SemanticTarget::LocalFile {
        path: PathBuf::from(decoded_path),
        line: None,
        col: None,
    })
}

fn whitespace_token_at(line: &str, byte_offset: usize) -> Option<(usize, usize)> {
    if line.is_empty() {
        return None;
    }
    let mut off = byte_offset.min(line.len());
    if off == line.len() {
        off = line.char_indices().next_back().map(|(i, _)| i).unwrap_or(0);
    }
    while off > 0 && !line.is_char_boundary(off) {
        off -= 1;
    }
    let clicked_ch = line[off..].chars().next()?;
    if clicked_ch.is_whitespace() {
        return None;
    }
    let mut start = off;
    for (idx, ch) in line[..off].char_indices().rev() {
        if ch.is_whitespace() {
            break;
        }
        start = idx;
    }
    let mut end = off + clicked_ch.len_utf8();
    for (rel, ch) in line[end..].char_indices() {
        if ch.is_whitespace() {
            break;
        }
        end = off + clicked_ch.len_utf8() + rel + ch.len_utf8();
    }
    Some((start, end))
}

fn word_token_at(line: &str, byte_offset: usize, word_characters: &str) -> String {
    if line.is_empty() {
        return String::new();
    }
    let mut off = byte_offset.min(line.len());
    if off == line.len() {
        off = line.char_indices().next_back().map(|(i, _)| i).unwrap_or(0);
    }
    while off > 0 && !line.is_char_boundary(off) {
        off -= 1;
    }
    let Some(clicked_ch) = line[off..].chars().next() else {
        return String::new();
    };
    if !is_word_char(clicked_ch, word_characters) {
        return clicked_ch.to_string();
    }
    let mut start = off;
    for (idx, ch) in line[..off].char_indices().rev() {
        if !is_word_char(ch, word_characters) {
            break;
        }
        start = idx;
    }
    let mut end = off + clicked_ch.len_utf8();
    for (rel, ch) in line[end..].char_indices() {
        if !is_word_char(ch, word_characters) {
            break;
        }
        end = off + clicked_ch.len_utf8() + rel + ch.len_utf8();
    }
    line[start..end].to_string()
}

/// Extract the best Cmd+Click token around `byte_offset` in `line`.
///
/// Honors `VeryHigh` Smart Selection rules (HTTP/SSH URLs) and quoted strings (paths with spaces),
/// while preventing narrower `Paths` / `email` regexes from truncating paths containing `+`, `@`,
/// `:`, `~`, `%`, or `=`.
pub fn extract_clicked_token(
    line: &str,
    byte_offset: usize,
    selector: &SmartSelector,
    word_characters: &str,
) -> String {
    if line.is_empty() || byte_offset >= line.len() {
        return String::new();
    }
    let mut safe_off = byte_offset;
    while safe_off > 0 && !line.is_char_boundary(safe_off) {
        safe_off -= 1;
    }
    let clicked_is_ws = line[safe_off..]
        .chars()
        .next()
        .is_none_or(|c| c.is_whitespace());
    let smart = selector.match_at(line, safe_off);

    if let Some(ref m) = smart {
        let matched = &line[m.start_byte..m.end_byte];
        let is_quoted = matched.len() >= 2
            && ((matched.starts_with('"') && matched.ends_with('"'))
                || (matched.starts_with('\'') && matched.ends_with('\'')));
        if is_quoted {
            return matched.to_string();
        }
        if clicked_is_ws {
            return String::new();
        }
        if m.precision >= SmartSelectionPrecision::VeryHigh {
            return matched.to_string();
        }
        if let Some((ws_start, ws_end)) = whitespace_token_at(line, safe_off) {
            let ws_str = &line[ws_start..ws_end];
            if ws_start <= m.start_byte
                && ws_end >= m.end_byte
                && ws_str.len() > matched.len()
                && (ws_str.contains('/') || ws_str.contains("://"))
            {
                return ws_str.to_string();
            }
        }
        return matched.to_string();
    }

    if clicked_is_ws {
        return String::new();
    }

    if let Some((ws_start, ws_end)) = whitespace_token_at(line, safe_off) {
        let ws_str = &line[ws_start..ws_end];
        if ws_str.contains('/') || ws_str.contains("://") {
            return ws_str.to_string();
        }
    }

    word_token_at(line, safe_off, word_characters)
}

/// Classify a Cmd+Click token using explicit artifacts, OSC 8 URL, or RemoteHost/CurrentDir metadata
/// against all known local hostnames for this machine.
pub fn resolve_semantic_target_with_hosts(
    token: &str,
    osc8_url: Option<&str>,
    explicit_artifact: Option<&RemoteArtifact>,
    remote_host: Option<&str>,
    local_hostnames: &[String],
    current_dir: Option<&str>,
) -> Option<SemanticTarget> {
    if let Some(art) = explicit_artifact {
        if is_local_hostname(&art.host, local_hostnames) {
            return Some(SemanticTarget::LocalFile {
                path: PathBuf::from(&art.abs_path),
                line: None,
                col: None,
            });
        }
        return Some(SemanticTarget::ExplicitRemoteArtifact(art.clone()));
    }
    if let Some(url) = osc8_url {
        let trimmed_url = url.trim();
        if !trimmed_url.is_empty() {
            if trimmed_url.starts_with("file://") {
                if let Some(target) = resolve_file_url(trimmed_url, local_hostnames) {
                    return Some(target);
                }
            }
            return Some(SemanticTarget::Url(trimmed_url.to_string()));
        }
    }

    let (clean, line, col) = split_path_line_col(token);
    if clean.is_empty() {
        return None;
    }

    if clean.starts_with("file://") {
        if let Some(target) = resolve_file_url(clean, local_hostnames) {
            return Some(target);
        }
    }

    if clean.starts_with("http://")
        || clean.starts_with("https://")
        || clean.starts_with("mailto:")
    {
        return Some(SemanticTarget::Url(clean.to_string()));
    }

    // Check whether this line came from a remote host via shell integration RemoteHost.
    let is_remote = remote_host.is_some_and(|rh| !is_local_hostname(rh, local_hostnames));

    if is_remote {
        let host = remote_host.unwrap().to_string();
        let remote_path = if clean.starts_with('/') || clean.starts_with('~') {
            clean.to_string()
        } else if let Some(cwd) = current_dir {
            let cwd = cwd.trim_end_matches('/');
            let rel = clean.strip_prefix("./").unwrap_or(clean);
            format!("{cwd}/{rel}")
        } else {
            clean.to_string()
        };
        return Some(SemanticTarget::InferredRemoteFile {
            host,
            remote_path,
            line,
            col,
        });
    }

    // Local path resolution.
    let path = if clean.starts_with('/') {
        PathBuf::from(clean)
    } else if clean == "~" {
        let home = std::env::var("HOME").unwrap_or_default();
        PathBuf::from(home)
    } else if let Some(rest) = clean.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_default();
        PathBuf::from(home).join(rest)
    } else if let Some(cwd) = current_dir {
        PathBuf::from(cwd).join(clean.strip_prefix("./").unwrap_or(clean))
    } else {
        PathBuf::from(clean)
    };

    Some(SemanticTarget::LocalFile { path, line, col })
}

/// Classify a Cmd+Click token using a single local hostname string.
pub fn resolve_semantic_target(
    token: &str,
    osc8_url: Option<&str>,
    explicit_artifact: Option<&RemoteArtifact>,
    remote_host: Option<&str>,
    local_hostname: &str,
    current_dir: Option<&str>,
) -> Option<SemanticTarget> {
    let hosts = [local_hostname.to_string()];
    resolve_semantic_target_with_hosts(
        token,
        osc8_url,
        explicit_artifact,
        remote_host,
        &hosts,
        current_dir,
    )
}
