//! Download, SHA-256 verification, archive extraction, macOS bundle signing preservation,
//! atomic in-place installation with rollback, and macOS relaunch helper.

use super::checksum::verify_file_against_manifest;
use super::{
    curl_binary, select_asset_for_platform, select_sha256sums_asset, validate_remote_url,
    ReleaseInfo, UpdateConfig,
};
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(target_os = "macos")]
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

static STAGE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateTarget {
    /// Installed macOS `.app` bundle (e.g. `/Applications/JTerm.app`).
    MacAppBundle(PathBuf),
    /// Standalone executable binary (Linux CLI or non-bundled macOS binary).
    StandaloneBinary(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    InstalledAppBundle {
        app_path: PathBuf,
        version: String,
        verified_sha256: bool,
        preserved_signing_identity: Option<String>,
    },
    InstalledBinary {
        binary_path: PathBuf,
        version: String,
        verified_sha256: bool,
    },
}

/// Detect whether `exe_path` lives inside a macOS `*.app/Contents/MacOS/<bin>` bundle.
pub fn detect_install_target_from_exe(exe_path: &Path) -> UpdateTarget {
    let resolved = std::fs::canonicalize(exe_path).unwrap_or_else(|_| exe_path.to_path_buf());
    if let Some(macos_dir) = resolved.parent() {
        if macos_dir.file_name().and_then(|s| s.to_str()) == Some("MacOS") {
            if let Some(contents_dir) = macos_dir.parent() {
                if contents_dir.file_name().and_then(|s| s.to_str()) == Some("Contents") {
                    if let Some(app_bundle) = contents_dir.parent() {
                        if app_bundle.extension().and_then(|s| s.to_str()) == Some("app")
                            && contents_dir.join("Info.plist").is_file()
                        {
                            return UpdateTarget::MacAppBundle(app_bundle.to_path_buf());
                        }
                    }
                }
            }
        }
    }
    UpdateTarget::StandaloneBinary(resolved)
}

pub fn detect_current_install_target() -> Result<UpdateTarget, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("could not determine current executable path: {e}"))?;
    Ok(detect_install_target_from_exe(&exe))
}

/// Reject known read-only/translocated macOS app locations with an actionable message.
pub fn check_macos_bundle_updatable(app_path: &Path) -> Result<(), String> {
    let path_str = app_path.to_string_lossy();
    if path_str.contains("/AppTranslocation/") {
        return Err(format!(
            "JTerm is running under macOS App Translocation ({path_str}). \
             Move JTerm.app into /Applications (or ~/Applications), clear quarantine, and retry."
        ));
    }
    if path_str.starts_with("/Volumes/") {
        return Err(format!(
            "JTerm is running from a mounted volume ({path_str}). \
             Copy JTerm.app to /Applications before installing updates."
        ));
    }
    Ok(())
}

fn make_unique_work_dir(prefix: &str) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!(
        "{prefix}-{}-{}",
        std::process::id(),
        STAGE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create staging directory {}: {e}", dir.display()))?;
    Ok(dir)
}

fn download_file(url: &str, dest: &Path, cfg: &UpdateConfig) -> Result<(), String> {
    validate_remote_url(url, cfg.allow_insecure_http)?;
    let mut cmd = Command::new(curl_binary());
    cmd.args([
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--connect-timeout",
        "15",
        "--max-time",
        "300",
    ]);
    if !cfg.allow_insecure_http {
        cmd.args(["--proto", "=https", "--proto-redir", "=https"]);
    }
    cmd.arg("-H")
        .arg(format!("User-Agent: jterm/{}", cfg.current_version))
        .arg("-o")
        .arg(dest)
        .arg(url);

    let out = cmd
        .output()
        .map_err(|e| format!("failed to invoke curl for {url}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("download failed for {url}: {}", stderr.trim()));
    }
    let meta = std::fs::metadata(dest)
        .map_err(|e| format!("downloaded file missing at {}: {e}", dest.display()))?;
    if meta.len() == 0 {
        return Err(format!("downloaded file is empty: {}", dest.display()));
    }
    Ok(())
}

fn extract_archive(archive: &Path, extract_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(extract_dir)
        .map_err(|e| format!("failed to create extract dir {}: {e}", extract_dir.display()))?;
    let name = archive
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if name.ends_with(".zip") {
        #[cfg(target_os = "macos")]
        {
            if Path::new("/usr/bin/ditto").exists() {
                let out = Command::new("/usr/bin/ditto")
                    .arg("-xk")
                    .arg(archive)
                    .arg(extract_dir)
                    .output()
                    .map_err(|e| format!("failed to run /usr/bin/ditto: {e}"))?;
                if out.status.success() {
                    return Ok(());
                }
            }
        }
        let unzip_bin = if Path::new("/usr/bin/unzip").exists() {
            "/usr/bin/unzip"
        } else {
            "unzip"
        };
        let out = Command::new(unzip_bin)
            .args(["-q", "-o"])
            .arg(archive)
            .arg("-d")
            .arg(extract_dir)
            .output()
            .map_err(|e| format!("failed to run {unzip_bin}: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!("failed to unzip archive: {}", stderr.trim()));
        }
        Ok(())
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        let tar_bin = if Path::new("/usr/bin/tar").exists() {
            "/usr/bin/tar"
        } else {
            "tar"
        };
        let out = Command::new(tar_bin)
            .arg("-xzf")
            .arg(archive)
            .arg("-C")
            .arg(extract_dir)
            .output()
            .map_err(|e| format!("failed to run {tar_bin}: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!("failed to extract tar.gz archive: {}", stderr.trim()));
        }
        Ok(())
    } else {
        Err(format!("unsupported release archive format: {name}"))
    }
}

fn find_extracted_app_bundle(extract_dir: &Path) -> Option<PathBuf> {
    let direct = extract_dir.join("JTerm.app");
    if direct.is_dir() {
        return Some(direct);
    }
    let entries = std::fs::read_dir(extract_dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if p.extension().and_then(|s| s.to_str()) == Some("app")
                && p.join("Contents/MacOS/jterm").is_file()
            {
                return Some(p);
            }
            let nested = p.join("JTerm.app");
            if nested.is_dir() && nested.join("Contents/MacOS/jterm").is_file() {
                return Some(nested);
            }
        }
    }
    None
}

fn find_extracted_binary(extract_dir: &Path) -> Option<PathBuf> {
    let app_bin = extract_dir.join("JTerm.app/Contents/MacOS/jterm");
    if app_bin.is_file() {
        return Some(app_bin);
    }
    let direct = extract_dir.join("jterm");
    if direct.is_file() {
        return Some(direct);
    }
    let entries = std::fs::read_dir(extract_dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let candidate = p.join("jterm");
            if candidate.is_file() {
                return Some(candidate);
            }
            let nested_app = p.join("JTerm.app/Contents/MacOS/jterm");
            if nested_app.is_file() {
                return Some(nested_app);
            }
        }
    }
    None
}

fn verify_staged_app_bundle(staged_app: &Path) -> Result<(), String> {
    let exe = staged_app.join("Contents/MacOS/jterm");
    if !exe.is_file() {
        return Err(format!(
            "extracted bundle missing executable at {}",
            exe.display()
        ));
    }
    let plist_path = staged_app.join("Contents/Info.plist");
    let plist_text = std::fs::read_to_string(&plist_path)
        .map_err(|e| format!("extracted bundle missing Info.plist: {e}"))?;
    if !plist_text.contains("dev.moomou.jterm") {
        return Err("extracted Info.plist does not match dev.moomou.jterm bundle ID".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::metadata(&exe)
            .map_err(|e| format!("failed to stat staged binary: {e}"))?
            .permissions();
        if perms.mode() & 0o111 == 0 {
            let mut new_perms = perms;
            new_perms.set_mode(new_perms.mode() | 0o755);
            let _ = std::fs::set_permissions(&exe, new_perms);
        }
    }
    Ok(())
}

/// Parse the first `Authority=...` line from `codesign -dvv` stderr output.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn parse_codesign_authority(codesign_output: &str) -> Option<String> {
    for line in codesign_output.lines() {
        if let Some(auth) = line.trim().strip_prefix("Authority=") {
            let trimmed = auth.trim();
            if !trimmed.is_empty() && trimmed != "(null)" {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn detect_persistent_signing_identity(existing_app: &Path) -> Option<String> {
    let out = Command::new("/usr/bin/codesign")
        .args(["-dvv"])
        .arg(existing_app)
        .output()
        .ok()?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let authority = parse_codesign_authority(&combined)?;
    // Verify this exact identity is available in the user's Keychain before attempting re-signing.
    let ids = Command::new("/usr/bin/security")
        .args(["find-identity", "-v", "-p", "codesigning"])
        .output()
        .ok()?;
    let ids_text = String::from_utf8_lossy(&ids.stdout);
    if ids_text.contains(&format!("\"{authority}\"")) {
        Some(authority)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn prepare_macos_staged_bundle(existing_app: &Path, staged_app: &Path) -> Result<Option<String>, String> {
    // Strip quarantine attribute from freshly extracted bundle.
    let _ = Command::new("/usr/bin/xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(staged_app)
        .output();

    // If the user previously signed their JTerm.app with a persistent local Keychain certificate
    // (e.g. via scripts/sign-local-macos.sh -> "JTerm Local Signing"), re-sign the new bundle
    // with that same identity so macOS TCC permissions survive the upgrade seamlessly!
    let mut preserved = None;
    if let Some(identity) = detect_persistent_signing_identity(existing_app) {
        let sign_out = Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--deep",
                "--sign",
                &identity,
                "--identifier",
                "dev.moomou.jterm",
            ])
            .arg(staged_app)
            .output();
        match sign_out {
            Ok(o) if o.status.success() => {
                preserved = Some(identity);
            }
            Ok(o) => {
                log::warn!(
                    "Could not preserve local signing identity '{identity}': {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                );
            }
            Err(e) => {
                log::warn!("Failed invoking codesign for '{identity}': {e}");
            }
        }
    }

    // Verify the final staged bundle's code signature before replacing the installed app.
    let verify = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(staged_app)
        .output()
        .map_err(|e| format!("failed to run codesign --verify: {e}"))?;
    if !verify.status.success() {
        return Err(format!(
            "staged JTerm.app failed code signature verification: {}",
            String::from_utf8_lossy(&verify.stderr).trim()
        ));
    }
    Ok(preserved)
}

#[cfg(not(target_os = "macos"))]
fn prepare_macos_staged_bundle(_existing_app: &Path, _staged_app: &Path) -> Result<Option<String>, String> {
    Ok(None)
}

fn move_dir_into_sibling(src: &Path, dst: &Path) -> Result<(), String> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    // Cross-filesystem fallback (e.g. /tmp -> /Applications)
    #[cfg(target_os = "macos")]
    {
        if Path::new("/usr/bin/ditto").exists() {
            let out = Command::new("/usr/bin/ditto")
                .arg(src)
                .arg(dst)
                .output()
                .map_err(|e| format!("failed to copy staged app with ditto: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "ditto failed copying update to {}: {}",
                    dst.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            let _ = std::fs::remove_dir_all(src);
            return Ok(());
        }
    }
    copy_dir_recursive(src, dst)?;
    let _ = std::fs::remove_dir_all(src);
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst)
        .map_err(|e| format!("failed to create {}: {e}", dst.display()))?;
    for entry in std::fs::read_dir(src)
        .map_err(|e| format!("failed to read {}: {e}", src.display()))?
    {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        let ty = entry
            .file_type()
            .map_err(|e| format!("file_type error: {e}"))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ty.is_symlink() {
            #[cfg(unix)]
            {
                let link_target = std::fs::read_link(&from)
                    .map_err(|e| format!("read_link {}: {e}", from.display()))?;
                std::os::unix::fs::symlink(&link_target, &to)
                    .map_err(|e| format!("symlink {}: {e}", to.display()))?;
            }
        } else {
            std::fs::copy(&from, &to)
                .map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))?;
            if let Ok(meta) = std::fs::metadata(&from) {
                let _ = std::fs::set_permissions(&to, meta.permissions());
            }
        }
    }
    Ok(())
}

fn check_parent_writable(parent: &Path) -> Result<(), String> {
    let probe = parent.join(format!(
        ".jterm-write-probe-{}-{}",
        std::process::id(),
        STAGE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => Err(format!(
            "cannot write to {} ({e}). Install manually from GitHub Releases or adjust folder permissions.",
            parent.display()
        )),
    }
}

/// Atomically replace `target_app` with `staged_app`, rolling back to backup on failure.
pub fn atomic_replace_app_bundle(staged_app: &Path, target_app: &Path) -> Result<(), String> {
    let parent = target_app
        .parent()
        .ok_or_else(|| format!("invalid app bundle path: {}", target_app.display()))?;
    check_parent_writable(parent)?;

    let nonce = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let base_name = target_app
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("JTerm.app");
    let sibling_new = parent.join(format!(".{base_name}.new.{pid}.{nonce}"));
    let sibling_bak = parent.join(format!(".{base_name}.bak.{pid}.{nonce}"));

    move_dir_into_sibling(staged_app, &sibling_new)?;

    if target_app.exists() {
        if let Err(e) = std::fs::rename(target_app, &sibling_bak) {
            let _ = std::fs::remove_dir_all(&sibling_new);
            return Err(format!(
                "failed to move existing {} aside: {e}",
                target_app.display()
            ));
        }
    }

    if let Err(e) = std::fs::rename(&sibling_new, target_app) {
        if sibling_bak.exists() {
            let _ = std::fs::rename(&sibling_bak, target_app);
        }
        let _ = std::fs::remove_dir_all(&sibling_new);
        return Err(format!(
            "failed to move new bundle into {}: {e}",
            target_app.display()
        ));
    }

    if sibling_bak.exists() {
        let _ = std::fs::remove_dir_all(&sibling_bak);
    }
    Ok(())
}

/// Atomically replace `target_bin` with `staged_bin`, rolling back to backup on failure.
pub fn atomic_replace_binary(staged_bin: &Path, target_bin: &Path) -> Result<(), String> {
    let parent = target_bin
        .parent()
        .ok_or_else(|| format!("invalid binary path: {}", target_bin.display()))?;
    check_parent_writable(parent)?;

    let nonce = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let base_name = target_bin
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("jterm");
    let sibling_new = parent.join(format!(".{base_name}.new.{pid}.{nonce}"));
    let sibling_bak = parent.join(format!(".{base_name}.bak.{pid}.{nonce}"));

    if std::fs::rename(staged_bin, &sibling_new).is_err() {
        std::fs::copy(staged_bin, &sibling_new).map_err(|e| {
            format!(
                "failed to copy staged binary to {}: {e}",
                sibling_new.display()
            )
        })?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&sibling_new, std::fs::Permissions::from_mode(0o755));
    }

    if target_bin.exists() {
        if let Err(e) = std::fs::rename(target_bin, &sibling_bak) {
            let _ = std::fs::remove_file(&sibling_new);
            return Err(format!(
                "failed to move existing {} aside: {e}",
                target_bin.display()
            ));
        }
    }

    if let Err(e) = std::fs::rename(&sibling_new, target_bin) {
        if sibling_bak.exists() {
            let _ = std::fs::rename(&sibling_bak, target_bin);
        }
        let _ = std::fs::remove_file(&sibling_new);
        return Err(format!(
            "failed to install updated binary at {}: {e}",
            target_bin.display()
        ));
    }

    if sibling_bak.exists() {
        let _ = std::fs::remove_file(&sibling_bak);
    }
    Ok(())
}

fn verify_staged_standalone_binary(staged_bin: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(staged_bin, std::fs::Permissions::from_mode(0o755));
    }
    let out = Command::new(staged_bin)
        .arg("--version")
        .output()
        .map_err(|e| format!("failed to verify extracted binary {}: {e}", staged_bin.display()))?;
    if !out.status.success() {
        return Err(format!(
            "extracted binary failed `--version` health check (exit {:?})",
            out.status.code()
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !stdout.to_ascii_lowercase().contains("jterm") {
        return Err(format!(
            "extracted binary returned unexpected `--version` output: {}",
            stdout.trim()
        ));
    }
    Ok(())
}

/// Download `release` for the current OS/arch, verify `SHA256SUMS.txt`, extract, and install into `target`.
pub fn download_and_install_update<F>(
    cfg: &UpdateConfig,
    release: &ReleaseInfo,
    target: &UpdateTarget,
    mut on_stage: F,
) -> Result<InstallOutcome, String>
where
    F: FnMut(&str),
{
    download_and_install_for_platform(
        cfg,
        release,
        target,
        std::env::consts::OS,
        std::env::consts::ARCH,
        &mut on_stage,
    )
}

pub fn download_and_install_for_platform<F>(
    cfg: &UpdateConfig,
    release: &ReleaseInfo,
    target: &UpdateTarget,
    target_os: &str,
    target_arch: &str,
    on_stage: &mut F,
) -> Result<InstallOutcome, String>
where
    F: FnMut(&str),
{
    if let UpdateTarget::MacAppBundle(ref app_path) = target {
        check_macos_bundle_updatable(app_path)?;
    }

    let asset = select_asset_for_platform(release, target_os, target_arch).ok_or_else(|| {
        format!(
            "release {} has no downloadable asset for {target_os}/{target_arch}",
            release.tag_name
        )
    })?;

    let work_dir = make_unique_work_dir("jterm-update-work")?;
    let res = (|| -> Result<InstallOutcome, String> {
        let safe_name = Path::new(&asset.name)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty() && *s != "." && *s != "..")
            .ok_or_else(|| format!("invalid release asset filename '{}'", asset.name))?;
        let archive_path = work_dir.join(safe_name);
        on_stage(&format!("Downloading JTerm v{}…", release.version));
        download_file(&asset.browser_download_url, &archive_path, cfg)?;

        if let Some(expected_size) = asset.size.filter(|&s| s > 0) {
            let actual_size = std::fs::metadata(&archive_path)
                .map_err(|e| format!("failed to stat downloaded archive: {e}"))?
                .len();
            if actual_size != expected_size {
                return Err(format!(
                    "downloaded archive size mismatch: expected {expected_size} bytes, got {actual_size} bytes"
                ));
            }
        }

        let mut verified_sha256 = false;
        if let Some(sums_asset) = select_sha256sums_asset(release) {
            on_stage(&format!("Verifying SHA-256 for JTerm v{}…", release.version));
            let sums_path = work_dir.join("SHA256SUMS.txt");
            download_file(&sums_asset.browser_download_url, &sums_path, cfg)?;
            let manifest = std::fs::read_to_string(&sums_path)
                .map_err(|e| format!("failed to read SHA256SUMS.txt: {e}"))?;
            verify_file_against_manifest(&archive_path, &asset.name, &manifest)?;
            verified_sha256 = true;
        }

        on_stage(&format!("Extracting JTerm v{}…", release.version));
        let extract_dir = work_dir.join("extracted");
        extract_archive(&archive_path, &extract_dir)?;

        match target {
            UpdateTarget::MacAppBundle(app_path) => {
                let staged_app = find_extracted_app_bundle(&extract_dir).ok_or_else(|| {
                    format!(
                        "release archive {} does not contain JTerm.app",
                        asset.name
                    )
                })?;
                verify_staged_app_bundle(&staged_app)?;
                on_stage(&format!("Installing JTerm v{}…", release.version));
                let preserved = prepare_macos_staged_bundle(app_path, &staged_app)?;
                atomic_replace_app_bundle(&staged_app, app_path)?;
                Ok(InstallOutcome::InstalledAppBundle {
                    app_path: app_path.clone(),
                    version: release.version.clone(),
                    verified_sha256,
                    preserved_signing_identity: preserved,
                })
            }
            UpdateTarget::StandaloneBinary(bin_path) => {
                let staged_bin = find_extracted_binary(&extract_dir).ok_or_else(|| {
                    format!(
                        "release archive {} does not contain a jterm executable",
                        asset.name
                    )
                })?;
                verify_staged_standalone_binary(&staged_bin)?;
                on_stage(&format!("Installing JTerm v{}…", release.version));
                atomic_replace_binary(&staged_bin, bin_path)?;
                Ok(InstallOutcome::InstalledBinary {
                    binary_path: bin_path.clone(),
                    version: release.version.clone(),
                    verified_sha256,
                })
            }
        }
    })();

    let _ = std::fs::remove_dir_all(&work_dir);
    res
}

/// Spawn a detached macOS helper that waits for the current PID to exit and relaunches `app_path`.
#[cfg(target_os = "macos")]
pub fn spawn_macos_relaunch(app_path: &Path) -> Result<(), String> {
    let pid = std::process::id().to_string();
    let script = r#"pid="$1"; app="$2"; i=0; while kill -0 "$pid" 2>/dev/null && [ "$i" -lt 100 ]; do sleep 0.1; i=$((i+1)); done; /usr/bin/open "$app""#;
    Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg("jterm-relaunch")
        .arg(&pid)
        .arg(app_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn relaunch helper: {e}"))?;
    Ok(())
}
