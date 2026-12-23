//! SHA-256 checksum parsing (`SHA256SUMS.txt`) and file verification using standard OS tools
//! (`/usr/bin/shasum -a 256` on macOS, `sha256sum` on Linux) so cross-compilation needs zero C deps.

use std::path::Path;
use std::process::Command;

/// Parse a `SHA256SUMS.txt` manifest and return the lowercase 64-char hex digest for `asset_name`.
/// Supports standard GNU/BSD formats (`<hex>  <name>`, `<hex> *<name>`, `<hex>  ./<name>`).
pub fn parse_sha256sums(manifest: &str, asset_name: &str) -> Option<String> {
    let target = asset_name.trim().trim_start_matches("./");
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, |c: char| c.is_ascii_whitespace());
        let hash = parts.next()?.trim();
        let rest = parts.next()?.trim();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let name = rest.trim_start_matches('*').trim_start_matches("./").trim();
        if name == target {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Compute the lowercase hex SHA-256 digest of a file on disk using system tools.
pub fn compute_file_sha256(path: &Path) -> Result<String, String> {
    #[cfg(target_os = "macos")]
    let candidates: &[(&str, &[&str])] = &[
        ("/usr/bin/shasum", &["-a", "256"]),
        ("/usr/bin/openssl", &["dgst", "-sha256", "-r"]),
        ("sha256sum", &[]),
    ];

    #[cfg(not(target_os = "macos"))]
    let candidates: &[(&str, &[&str])] = &[
        ("/usr/bin/sha256sum", &[]),
        ("sha256sum", &[]),
        ("/usr/bin/shasum", &["-a", "256"]),
        ("shasum", &["-a", "256"]),
    ];

    let mut last_err = String::from("no SHA-256 utility found");
    for (bin, args) in candidates {
        match Command::new(bin).args(*args).arg(path).output() {
            Ok(out) if out.status.success() => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                if let Some(hex) = extract_leading_sha256(&stdout) {
                    return Ok(hex);
                }
                last_err = format!("{bin} returned unexpected output: {}", stdout.trim());
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                last_err = format!("{bin} exited with {:?}: {}", out.status.code(), stderr.trim());
            }
            Err(e) => {
                last_err = format!("{bin}: {e}");
            }
        }
    }
    Err(format!(
        "failed to compute SHA-256 for {}: {last_err}",
        path.display()
    ))
}

fn extract_leading_sha256(stdout: &str) -> Option<String> {
    let token = stdout.split_whitespace().next()?;
    if token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(token.to_ascii_lowercase())
    } else {
        None
    }
}

/// Verify that `file_path` matches the expected SHA-256 digest in `manifest` for `asset_name`.
pub fn verify_file_against_manifest(
    file_path: &Path,
    asset_name: &str,
    manifest: &str,
) -> Result<String, String> {
    let expected = parse_sha256sums(manifest, asset_name).ok_or_else(|| {
        format!("SHA256SUMS.txt does not contain an entry for {asset_name}")
    })?;
    let actual = compute_file_sha256(file_path)?;
    if actual != expected {
        return Err(format!(
            "SHA-256 mismatch for {asset_name}: expected {expected}, got {actual}"
        ));
    }
    Ok(actual)
}
