//! File transfers, paste/drag-and-drop SSH SCP uploads, and Semantic History Cmd+Click actions.

use crate::macos::app::schedule_main_wakeup;
use crate::macos::chrome::get_local_hostnames;
use crate::macos::window::{AsyncPasteResult, TerminalWindowState};
use jterm_profile::{
    extract_clicked_token, is_local_hostname, resolve_semantic_target_with_hosts,
    SemanticHistoryAction, SemanticTarget,
};
use jterm_pty::{shell_escape_path, PtySessionLocality, SessionId, TransferState};
use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSString, NSURL};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;

fn existing_local_candidate(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        return Some(path.to_path_buf());
    }
    // Handle sentence-ending period attached to a path (e.g. `see /Users/moomou/a.png.`).
    if let Some(s) = path.to_str() {
        let trimmed = s.trim_end_matches('.');
        if !trimmed.is_empty() && trimmed.len() < s.len() && trimmed != "/" {
            let p = PathBuf::from(trimmed);
            if p.exists() {
                return Some(p);
            }
        }
    }
    None
}

fn hosts_match_for_port(osc_host: &str, inferred_host: Option<&str>) -> bool {
    let Some(inf) = inferred_host else {
        return false;
    };
    let h1 = osc_host.split('@').next_back().unwrap_or(osc_host).trim();
    let h2 = inf.split('@').next_back().unwrap_or(inf).trim();
    !h1.is_empty() && h1.eq_ignore_ascii_case(h2)
}

fn resolve_local_path_for_token(
    token: &str,
    local_hostnames: &[String],
    cwd: Option<&str>,
) -> Option<PathBuf> {
    match resolve_semantic_target_with_hosts(token, None, None, None, local_hostnames, cwd) {
        Some(SemanticTarget::LocalFile { path, .. }) => existing_local_candidate(&path),
        _ => None,
    }
}

/// Launch macOS `/usr/bin/open` in a short-lived background thread so the UI thread never blocks
/// and the child process is cleanly reaped with zero zombies.
fn open_local_path_async(path: PathBuf, custom_editor_bundle: Option<String>) {
    let _ = thread::Builder::new()
        .name("local-open".into())
        .spawn(move || {
            if let Some(ref bundle) = custom_editor_bundle {
                match Command::new("/usr/bin/open")
                    .arg("-b")
                    .arg(bundle)
                    .arg(&path)
                    .output()
                {
                    Ok(out) if out.status.success() => {
                        log::info!("Opened local path with {bundle}: {}", path.display());
                        return;
                    }
                    Ok(out) => {
                        let stderr = String::from_utf8_lossy(&out.stderr);
                        log::warn!(
                            "open -b {bundle} failed for {} ({:?}): {}; falling back to plain open",
                            path.display(),
                            out.status.code(),
                            stderr.trim()
                        );
                    }
                    Err(e) => {
                        log::warn!(
                            "open -b {bundle} spawn error for {}: {e}; falling back to plain open",
                            path.display()
                        );
                    }
                }
            }
            match Command::new("/usr/bin/open").arg(&path).output() {
                Ok(out) if out.status.success() => {
                    log::info!("Opened local path: {}", path.display());
                }
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    log::error!(
                        "open failed for {} ({:?}): {}",
                        path.display(),
                        out.status.code(),
                        stderr.trim()
                    );
                }
                Err(e) => {
                    log::error!("Failed to launch /usr/bin/open for {}: {e}", path.display());
                }
            }
        });
}

impl TerminalWindowState {
    /// Detect if `sid` is currently connected to a remote SSH host via live PTY inspection
    /// and shell integration `RemoteHost`. Returns `(host, optional_port)`.
    pub(crate) fn session_remote_host(&self, sid: SessionId) -> Option<(String, Option<u16>)> {
        let sess = self.sessions.get(&sid)?;
        let pty_info = sess.runtime_info();
        let local_hostnames = get_local_hostnames(&self.local_hostname);
        let osc_host = {
            let mut s = sess.screen.lock();
            let cur = s.current_host().map(ToOwned::to_owned);
            if pty_info.locality == PtySessionLocality::Local
                && cur
                    .as_deref()
                    .is_some_and(|h| !is_local_hostname(h, &local_hostnames))
            {
                s.clear_current_host();
            }
            cur
        };
        let osc_remote = osc_host.filter(|h| !is_local_hostname(h, &local_hostnames));
        match pty_info.locality {
            PtySessionLocality::Local => None,
            PtySessionLocality::RemoteTransport {
                inferred_host,
                inferred_port,
            } => {
                if let Some(osc) = osc_remote {
                    let port = if hosts_match_for_port(&osc, inferred_host.as_deref()) {
                        inferred_port
                    } else {
                        None
                    };
                    Some((osc, port))
                } else {
                    inferred_host.map(|h| (h, inferred_port))
                }
            }
            PtySessionLocality::LocalMultiplexer | PtySessionLocality::Unknown => {
                osc_remote.map(|h| (h, None))
            }
        }
    }

    /// Handle pasted or drag-and-dropped local files:
    /// - Local session: pastes shell-escaped local paths directly into the PTY.
    /// - Remote SSH session: uploads each file via OpenSSH ControlMaster `/usr/bin/scp` to `/tmp/`
    ///   and pastes the remote path straight into the PTY!
    pub fn handle_local_files_attach(&mut self, sid: SessionId, paths: Vec<PathBuf>) {
        self.handle_local_files_attach_inner(sid, paths, false);
    }

    /// Attach pasted temporary screenshot PNGs (automatically deleted after remote SCP upload completes!).
    pub fn handle_temp_files_attach(&mut self, sid: SessionId, paths: Vec<PathBuf>) {
        self.handle_local_files_attach_inner(sid, paths, true);
    }

    fn handle_local_files_attach_inner(
        &mut self,
        sid: SessionId,
        paths: Vec<PathBuf>,
        cleanup_after_remote_upload: bool,
    ) {
        if paths.is_empty() {
            return;
        }
        if let Some((remote_host, remote_port)) = self.session_remote_host(sid) {
            for local in paths {
                let tx = self.upload_tx.clone();
                let wf = Arc::clone(&self.wake_flag);
                self.transfers.enqueue_upload(
                    local,
                    remote_host.clone(),
                    remote_port,
                    cleanup_after_remote_upload,
                    Some(Box::new(move |snap| {
                        match snap.state {
                            TransferState::Completed => {
                                let _ = tx.send(AsyncPasteResult::Uploaded {
                                    sid,
                                    remote_path: snap.dest_or_remote,
                                    bytes: snap.bytes_done,
                                });
                            }
                            TransferState::Failed(err) => {
                                let _ = tx.send(AsyncPasteResult::Failed {
                                    label: snap.label,
                                    error: err,
                                });
                            }
                            _ => {}
                        }
                        wf.store(true, Ordering::Release);
                        schedule_main_wakeup();
                    })),
                );
            }
            self.wake_flag.store(true, Ordering::Release);
        } else if let Some(sess) = self.sessions.get(&sid) {
            let joined = paths
                .iter()
                .map(|p| shell_escape_path(&p.to_string_lossy()))
                .collect::<Vec<_>>()
                .join(" ");
            let _ = sess.write_paste(&joined, None);
        }
    }

    /// Return an installed custom-editor bundle ID ONLY when the user explicitly selected
    /// `SemanticHistoryAction::CustomEditor` (never for `BestEditor` / `DefaultApp` where iTerm2
    /// plists still retain a stale default `editor` key like `com.sublimetext.3`).
    fn custom_editor_bundle_if_installed(&self) -> Option<String> {
        let SemanticHistoryAction::CustomEditor(ref bundle) = self.profile.semantic_history.action
        else {
            return None;
        };
        if bundle.is_empty() {
            return None;
        }
        let ws = NSWorkspace::sharedWorkspace();
        ws.URLForApplicationWithBundleIdentifier(&NSString::from_str(bundle))
            .map(|_| bundle.clone())
    }

    fn enqueue_scp_download(&mut self, host: String, port: Option<u16>, remote_path: String) {
        let dl_dir = self.app_cfg.download_dir.clone();
        self.transfers.enqueue_download(
            dl_dir,
            host,
            port,
            remote_path,
            None,
            Some(Box::new(|snap| {
                match snap.state {
                    TransferState::Completed => {
                        log::info!(
                            "Remote SCP downloaded: {} ({} bytes)",
                            snap.dest_or_remote,
                            snap.bytes_done
                        );
                    }
                    TransferState::Failed(ref err) => {
                        log::error!("Remote SCP failed ({}): {err}", snap.label);
                    }
                    _ => {}
                }
            })),
        );
    }

    /// Handle Cmd+Click Semantic History:
    /// - Reconstructs soft-wrapped logical lines (native wrap, `tmux`/`amux` alt-screen wrap,
    ///   split panes, and TUI-indented wrapped paths) without requiring window resize.
    /// - Remote / remote-tmux / remote-amux sessions -> OpenSSH ControlMaster `scp` download.
    /// - Local sessions -> macOS `/usr/bin/open`.
    pub(crate) fn handle_semantic_cmd_click(&mut self, sid: SessionId, vis_row: usize, col: usize) {
        let Some(sess) = self.sessions.get(&sid) else {
            return;
        };
        let pty_info = sess.runtime_info();
        let local_hostnames = get_local_hostnames(&self.local_hostname);

        let (clicked, viewport_offset, row_host, cur_host, row_cwd, cur_cwd) = {
            let mut s = sess.screen.lock();
            let Some(clicked) = s.extract_clicked_line(vis_row, col) else {
                return;
            };
            let viewport_offset = s.viewport_offset;
            let row_host = s.strings.get(clicked.host_id).map(ToOwned::to_owned);
            let cur_host = s.current_host().map(ToOwned::to_owned);
            let row_cwd = s.strings.get(clicked.cwd_id).map(ToOwned::to_owned);
            let cur_cwd = s.current_cwd().map(ToOwned::to_owned);
            if pty_info.locality == PtySessionLocality::Local
                && cur_host
                    .as_deref()
                    .is_some_and(|h| !is_local_hostname(h, &local_hostnames))
            {
                s.clear_current_host();
            }
            (clicked, viewport_offset, row_host, cur_host, row_cwd, cur_cwd)
        };

        let token = extract_clicked_token(
            &clicked.text,
            clicked.byte_offset,
            &self.smart_selector,
            &self.app_cfg.word_characters,
        );
        let single_token = (clicked.single_row_text != clicked.text).then(|| {
            extract_clicked_token(
                &clicked.single_row_text,
                clicked.single_row_byte_offset,
                &self.smart_selector,
                &self.app_cfg.word_characters,
            )
        });

        let osc_host = row_host.as_deref().or(cur_host.as_deref());
        let osc_host_is_remote =
            osc_host.is_some_and(|h| !is_local_hostname(h, &local_hostnames));
        let osc_cwd = row_cwd.as_deref().or(cur_cwd.as_deref());
        let pty_cwd_str = pty_info
            .foreground_cwd
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());

        let (effective_remote_host, effective_remote_port, effective_cwd) = match &pty_info.locality
        {
            PtySessionLocality::RemoteTransport {
                inferred_host,
                inferred_port,
            } => {
                let (host, port) = if osc_host_is_remote {
                    let osc = osc_host.unwrap();
                    let p = if hosts_match_for_port(osc, inferred_host.as_deref()) {
                        *inferred_port
                    } else {
                        None
                    };
                    (Some(osc.to_string()), p)
                } else {
                    (inferred_host.clone(), *inferred_port)
                };
                (host, port, osc_cwd)
            }
            PtySessionLocality::Local => {
                // Live local session: ignore any stale RemoteHost so local Cmd+Click uses `open`.
                (None, None, osc_cwd.or(pty_cwd_str.as_deref()))
            }
            PtySessionLocality::LocalMultiplexer | PtySessionLocality::Unknown => {
                let host = if osc_host_is_remote {
                    osc_host.map(ToOwned::to_owned)
                } else {
                    None
                };
                let cwd = if host.is_some() {
                    osc_cwd
                } else {
                    osc_cwd.or(pty_cwd_str.as_deref())
                };
                (host, None, cwd)
            }
        };

        let target = resolve_semantic_target_with_hosts(
            &token,
            clicked.osc8_url.as_deref(),
            clicked.explicit_artifact.as_ref(),
            effective_remote_host.as_deref(),
            &local_hostnames,
            effective_cwd,
        );

        let Some(target) = target else {
            return;
        };

        match target {
            SemanticTarget::Url(url) => {
                if let Some(ns_url) = NSURL::URLWithString(&NSString::from_str(&url)) {
                    let ws = NSWorkspace::sharedWorkspace();
                    ws.openURL(&ns_url);
                }
            }
            SemanticTarget::ExplicitRemoteArtifact(art) => {
                let dl_dir = self.app_cfg.download_dir.clone();
                self.transfers.enqueue_artifact(
                    dl_dir,
                    art,
                    Some(Box::new(|snap| {
                        match snap.state {
                            TransferState::Completed => {
                                log::info!(
                                    "Artifact downloaded: {} ({} bytes)",
                                    snap.dest_or_remote,
                                    snap.bytes_done
                                );
                            }
                            TransferState::Failed(ref err) => {
                                log::error!("Artifact download failed ({}): {err}", snap.label);
                            }
                            _ => {}
                        }
                    })),
                );
            }
            SemanticTarget::InferredRemoteFile {
                host, remote_path, ..
            } => {
                self.enqueue_scp_download(host, effective_remote_port, remote_path);
            }
            SemanticTarget::LocalFile { path, .. } => {
                let mut resolved = existing_local_candidate(&path);
                if resolved.is_none() {
                    if let Some(ref pty_cwd) = pty_cwd_str {
                        if Some(pty_cwd.as_str()) != effective_cwd {
                            resolved = resolve_local_path_for_token(
                                &token,
                                &local_hostnames,
                                Some(pty_cwd.as_str()),
                            );
                        }
                    }
                }
                if resolved.is_none() {
                    if let Some(ref stoken) = single_token {
                        resolved =
                            resolve_local_path_for_token(stoken, &local_hostnames, effective_cwd)
                                .or_else(|| {
                                    pty_cwd_str.as_deref().and_then(|pc| {
                                        resolve_local_path_for_token(
                                            stoken,
                                            &local_hostnames,
                                            Some(pc),
                                        )
                                    })
                                });
                    }
                }

                if let Some(local_path) = resolved {
                    let custom_bundle = self.custom_editor_bundle_if_installed();
                    open_local_path_async(local_path, custom_bundle);
                } else if viewport_offset > 0 {
                    // User scrolled back into scrollback history produced during an earlier SSH
                    // session and clicked a path that doesn't exist locally: fall back to SCP.
                    if let Some(hist_host) = row_host
                        .as_deref()
                        .filter(|h| !is_local_hostname(h, &local_hostnames))
                    {
                        if let Some(SemanticTarget::InferredRemoteFile {
                            host, remote_path, ..
                        }) = resolve_semantic_target_with_hosts(
                            &token,
                            None,
                            None,
                            Some(hist_host),
                            &local_hostnames,
                            osc_cwd,
                        ) {
                            self.enqueue_scp_download(host, None, remote_path);
                        }
                    }
                }
            }
        }
        self.wake_flag.store(true, Ordering::Release);
    }
}
