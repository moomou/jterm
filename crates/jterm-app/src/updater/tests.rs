use super::checksum::{compute_file_sha256, parse_sha256sums, verify_file_against_manifest};
use super::install::{
    check_macos_bundle_updatable, detect_install_target_from_exe, download_and_install_for_platform,
    parse_codesign_authority, InstallOutcome, UpdateTarget,
};
use super::{
    check_for_updates, format_release_notes_preview, is_newer_version, select_asset_for_platform,
    select_sha256sums_asset, should_auto_check, validate_remote_url, validate_repo, ReleaseAsset,
    ReleaseInfo, UpdateCheckResult, UpdateConfig,
};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

fn temp_test_dir(name: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let dir = std::env::temp_dir().join(format!(
        "jterm-updater-test-{name}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

#[test]
fn semver_ordering_and_prefixes() {
    assert!(is_newer_version("0.1.30", "v0.1.31"));
    assert!(is_newer_version("0.1.9", "v0.1.10"));
    assert!(is_newer_version("0.1.30", "0.2.0"));
    assert!(is_newer_version("0.1.30", "1.0.0"));
    assert!(is_newer_version("0.1.31-rc.1", "0.1.31"));
    assert!(is_newer_version("0.1.31-alpha.1", "0.1.31-beta.1"));

    assert!(!is_newer_version("0.1.30", "v0.1.30"));
    assert!(!is_newer_version("0.1.30", "v0.1.29"));
    assert!(!is_newer_version("0.1.31", "0.1.31-rc.1"));
    assert!(!is_newer_version("0.1.30", "not-a-version"));
}

#[test]
fn repo_and_remote_url_validation() {
    assert!(validate_repo("moomou/jterm").is_ok());
    assert!(validate_repo("owner-1/repo_2.rs").is_ok());
    assert!(validate_repo("moomou/jterm/extra").is_err());
    assert!(validate_repo("../evil").is_err());
    assert!(validate_repo("moomou/..").is_err());
    assert!(validate_repo("moomou/jterm?x=1").is_err());

    assert!(validate_remote_url("https://api.github.com/repos/moomou/jterm/releases/latest", false).is_ok());
    assert!(validate_remote_url("https://github.com/moomou/jterm/releases/download/v0.1.30/SHA256SUMS.txt", false).is_ok());
    assert!(validate_remote_url("https://release-assets.githubusercontent.com/abc", false).is_ok());
    assert!(validate_remote_url("http://github.com/moomou/jterm", false).is_err());
    assert!(validate_remote_url("https://evil.example.com/jterm.zip", false).is_err());
    assert!(validate_remote_url("file:///etc/passwd", false).is_err());
}

#[test]
fn platform_asset_selection_and_sha256_manifest() {
    let rel = ReleaseInfo {
        tag_name: "v0.1.31".into(),
        version: "0.1.31".into(),
        name: "jterm v0.1.31".into(),
        body: "## What's Changed\n- **Auto-update**: Check GitHub releases.".into(),
        html_url: "https://github.com/moomou/jterm/releases/tag/v0.1.31".into(),
        published_at: None,
        draft: false,
        prerelease: false,
        assets: vec![
            ReleaseAsset {
                name: "jterm-v0.1.31-linux-x86_64.tar.gz".into(),
                browser_download_url: "https://github.com/moomou/jterm/releases/download/v0.1.31/jterm-v0.1.31-linux-x86_64.tar.gz".into(),
                size: Some(1234),
            },
            ReleaseAsset {
                name: "JTerm-v0.1.31-macos-universal.tar.gz".into(),
                browser_download_url: "https://github.com/moomou/jterm/releases/download/v0.1.31/JTerm-v0.1.31-macos-universal.tar.gz".into(),
                size: Some(4321),
            },
            ReleaseAsset {
                name: "JTerm-v0.1.31-macos-universal.zip".into(),
                browser_download_url: "https://github.com/moomou/jterm/releases/download/v0.1.31/JTerm-v0.1.31-macos-universal.zip".into(),
                size: Some(4322),
            },
            ReleaseAsset {
                name: "SHA256SUMS.txt".into(),
                browser_download_url: "https://github.com/moomou/jterm/releases/download/v0.1.31/SHA256SUMS.txt".into(),
                size: Some(300),
            },
        ],
    };

    assert_eq!(
        select_asset_for_platform(&rel, "macos", "aarch64").map(|a| a.name.as_str()),
        Some("JTerm-v0.1.31-macos-universal.zip")
    );
    assert_eq!(
        select_asset_for_platform(&rel, "linux", "x86_64").map(|a| a.name.as_str()),
        Some("jterm-v0.1.31-linux-x86_64.tar.gz")
    );
    assert_eq!(
        select_sha256sums_asset(&rel).map(|a| a.name.as_str()),
        Some("SHA256SUMS.txt")
    );

    let preview = format_release_notes_preview(&rel.body, 200);
    assert!(preview.contains("What's Changed"));
    assert!(preview.contains("Auto-update: Check GitHub releases."));

    let manifest = "\
4c919c0c0e9bd2ab37736f74f528ffac560a5bed3329373a080bcd6818c6985b  JTerm-v0.1.31-macos-universal.zip\n\
1B3759E02D31F7BB1EE47A36FB4269374F5B1794321EE1DD385E141583B5AADE *./jterm-v0.1.31-linux-x86_64.tar.gz\n";
    assert_eq!(
        parse_sha256sums(manifest, "JTerm-v0.1.31-macos-universal.zip").as_deref(),
        Some("4c919c0c0e9bd2ab37736f74f528ffac560a5bed3329373a080bcd6818c6985b")
    );
    assert_eq!(
        parse_sha256sums(manifest, "jterm-v0.1.31-linux-x86_64.tar.gz").as_deref(),
        Some("1b3759e02d31f7bb1ee47a36fb4269374f5b1794321ee1dd385e141583b5aade")
    );
    assert_eq!(parse_sha256sums(manifest, "missing.zip"), None);
}

#[test]
fn detects_macos_bundle_vs_standalone_and_codesign_authority() {
    let dir = temp_test_dir("bundle-detect");
    let app = dir.join("JTerm.app");
    let exe = app.join("Contents/MacOS/jterm");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, b"bin").unwrap();
    std::fs::write(app.join("Contents/Info.plist"), b"dev.moomou.jterm").unwrap();

    assert_eq!(
        detect_install_target_from_exe(&exe),
        UpdateTarget::MacAppBundle(std::fs::canonicalize(&app).unwrap())
    );

    let raw_bin = dir.join("jterm");
    std::fs::write(&raw_bin, b"bin").unwrap();
    assert_eq!(
        detect_install_target_from_exe(&raw_bin),
        UpdateTarget::StandaloneBinary(std::fs::canonicalize(&raw_bin).unwrap())
    );

    assert!(check_macos_bundle_updatable(Path::new("/Applications/JTerm.app")).is_ok());
    assert!(check_macos_bundle_updatable(Path::new("/Volumes/JTerm/JTerm.app")).is_err());
    assert!(
        check_macos_bundle_updatable(Path::new(
            "/private/var/folders/xx/AppTranslocation/1234/d/JTerm.app"
        ))
        .is_err()
    );

    let local_sig = "Executable=/Applications/JTerm.app/Contents/MacOS/jterm\nIdentifier=dev.moomou.jterm\nAuthority=JTerm Local Signing\n";
    assert_eq!(
        parse_codesign_authority(local_sig).as_deref(),
        Some("JTerm Local Signing")
    );
    let adhoc_sig = "Executable=/Applications/JTerm.app/Contents/MacOS/jterm\nSignature=adhoc\n";
    assert_eq!(parse_codesign_authority(adhoc_sig), None);

    let _ = std::fs::remove_dir_all(&dir);
}

struct MockRoute {
    status: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn spawn_mock_http_server(
    routes: HashMap<String, Box<dyn Fn(&str) -> MockRoute + Send + Sync>>,
    max_requests: usize,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{}", addr);
    let routes = Arc::new(routes);

    let handle = thread::spawn(move || {
        for _ in 0..max_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let first_line = req.lines().next().unwrap_or("");
            let mut parts = first_line.split_whitespace();
            let method = parts.next().unwrap_or("GET");
            let path = parts.next().unwrap_or("/");

            let resp = if let Some(handler) = routes.get(path) {
                handler(&req)
            } else {
                MockRoute {
                    status: "404 Not Found".into(),
                    headers: vec![],
                    body: b"not found".to_vec(),
                }
            };

            let mut raw = format!(
                "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                resp.status,
                resp.body.len()
            );
            for (k, v) in resp.headers {
                raw.push_str(&format!("{k}: {v}\r\n"));
            }
            raw.push_str("\r\n");
            let _ = stream.write_all(raw.as_bytes());
            if method != "HEAD" {
                let _ = stream.write_all(&resp.body);
            }
            let _ = stream.flush();
        }
    });

    (base_url, handle)
}

#[test]
fn checks_github_api_with_etag_304_and_rate_limit_redirect_fallback() {
    let dir = temp_test_dir("http-check");
    let state_path = dir.join("update-state.json");
    let seen_etag = Arc::new(Mutex::new(false));
    let seen_etag_cl = Arc::clone(&seen_etag);

    let mut routes: HashMap<String, Box<dyn Fn(&str) -> MockRoute + Send + Sync>> = HashMap::new();
    let base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let base_cl = Arc::clone(&base_holder);

    routes.insert(
        "/repos/moomou/jterm/releases/latest".into(),
        Box::new(move |req: &str| {
            let base = base_cl.lock().unwrap().clone();
            if req.to_ascii_lowercase().contains("if-none-match: \"v0131\"") {
                *seen_etag_cl.lock().unwrap() = true;
                return MockRoute {
                    status: "304 Not Modified".into(),
                    headers: vec![("ETag".into(), "\"v0131\"".into())],
                    body: vec![],
                };
            }
            let json = serde_json::json!({
                "tag_name": "v0.1.31",
                "name": "jterm v0.1.31",
                "body": "## What's Changed\n- Auto update!",
                "html_url": format!("{base}/moomou/jterm/releases/tag/v0.1.31"),
                "draft": false,
                "prerelease": false,
                "assets": []
            })
            .to_string();
            MockRoute {
                status: "200 OK".into(),
                headers: vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("ETag".into(), "\"v0131\"".into()),
                ],
                body: json.into_bytes(),
            }
        }),
    );

    let (base_url, handle) = spawn_mock_http_server(routes, 2);
    *base_holder.lock().unwrap() = base_url.clone();

    let cfg = UpdateConfig {
        repo: "moomou/jterm".into(),
        current_version: "0.1.30".into(),
        api_base_url: base_url.clone(),
        web_base_url: base_url,
        state_path: state_path.clone(),
        check_interval_hours: 24,
        allow_insecure_http: true,
    };

    assert!(should_auto_check(&cfg));
    let first = check_for_updates(&cfg, true).expect("first check succeeds");
    match first {
        UpdateCheckResult::UpdateAvailable {
            current_version,
            release,
        } => {
            assert_eq!(current_version, "0.1.30");
            assert_eq!(release.version, "0.1.31");
        }
        other => panic!("expected UpdateAvailable, got {other:?}"),
    }
    // Interval throttling prevents immediate repeat auto-check
    assert!(!should_auto_check(&cfg));

    // Second check sends If-None-Match and handles 304 Not Modified cleanly
    let second = check_for_updates(&cfg, true).expect("second 304 check succeeds");
    assert!(*seen_etag.lock().unwrap(), "must send cached ETag via If-None-Match");
    assert!(matches!(second, UpdateCheckResult::UpdateAvailable { .. }));
    let _ = handle.join();

    // Now test 403 rate-limit fallback -> web /releases/latest 302 redirect!
    let mut rl_routes: HashMap<String, Box<dyn Fn(&str) -> MockRoute + Send + Sync>> = HashMap::new();
    let rl_base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let rl_base_cl = Arc::clone(&rl_base_holder);
    rl_routes.insert(
        "/repos/moomou/jterm/releases/latest".into(),
        Box::new(|_| MockRoute {
            status: "403 Forbidden".into(),
            headers: vec![],
            body: b"API rate limit exceeded".to_vec(),
        }),
    );
    rl_routes.insert(
        "/moomou/jterm/releases/latest".into(),
        Box::new(move |_| {
            let base = rl_base_cl.lock().unwrap().clone();
            MockRoute {
                status: "302 Found".into(),
                headers: vec![(
                    "Location".into(),
                    format!("{base}/moomou/jterm/releases/tag/v0.2.0"),
                )],
                body: vec![],
            }
        }),
    );
    let (rl_base, rl_handle) = spawn_mock_http_server(rl_routes, 2);
    *rl_base_holder.lock().unwrap() = rl_base.clone();

    let rl_cfg = UpdateConfig {
        repo: "moomou/jterm".into(),
        current_version: "0.1.30".into(),
        api_base_url: rl_base.clone(),
        web_base_url: rl_base,
        state_path: dir.join("rl-state.json"),
        check_interval_hours: 24,
        allow_insecure_http: true,
    };
    let rl_res = check_for_updates(&rl_cfg, false).expect("rate-limit redirect fallback succeeds");
    match rl_res {
        UpdateCheckResult::UpdateAvailable { release, .. } => {
            assert_eq!(release.tag_name, "v0.2.0");
            assert!(select_asset_for_platform(&release, "macos", "aarch64").is_some());
            assert!(select_asset_for_platform(&release, "linux", "x86_64").is_some());
        }
        other => panic!("expected UpdateAvailable via redirect fallback, got {other:?}"),
    }
    let _ = rl_handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn downloads_verifies_sha256_rejects_tampering_and_atomically_replaces_binary_and_app_bundle() {
    let dir = temp_test_dir("install-e2e");

    // Build a real Linux release .tar.gz containing a runnable fake jterm 0.2.0 executable
    let pkg_root = dir.join("pkg");
    let linux_dir = pkg_root.join("jterm-v0.2.0-linux-x86_64");
    std::fs::create_dir_all(&linux_dir).unwrap();
    let new_bin = linux_dir.join("jterm");
    std::fs::write(&new_bin, "#!/bin/sh\necho 'jterm 0.2.0 (updated)'\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let linux_tgz = dir.join("jterm-v0.2.0-linux-x86_64.tar.gz");
    let st = Command::new("tar")
        .arg("-C")
        .arg(&pkg_root)
        .arg("-czf")
        .arg(&linux_tgz)
        .arg("jterm-v0.2.0-linux-x86_64")
        .status()
        .expect("tar linux archive");
    assert!(st.success());
    let linux_tgz_bytes = std::fs::read(&linux_tgz).unwrap();
    let linux_sha = compute_file_sha256(&linux_tgz).expect("compute sha256");

    // Also build a real macOS JTerm.app .tar.gz to verify atomic .app bundle replacement
    let mac_root = dir.join("mac_pkg");
    let mac_app = mac_root.join("JTerm.app");
    std::fs::create_dir_all(mac_app.join("Contents/MacOS")).unwrap();
    std::fs::write(
        mac_app.join("Contents/Info.plist"),
        "<dict><key>CFBundleIdentifier</key><string>dev.moomou.jterm</string><key>CFBundleShortVersionString</key><string>0.2.0</string></dict>",
    )
    .unwrap();
    std::fs::write(mac_app.join("Contents/MacOS/jterm"), b"new-universal-macho-v0.2.0").unwrap();
    let mac_tgz = dir.join("JTerm-v0.2.0-macos-universal.tar.gz");
    let st = Command::new("tar")
        .arg("-C")
        .arg(&mac_root)
        .arg("-czf")
        .arg(&mac_tgz)
        .arg("JTerm.app")
        .status()
        .expect("tar mac archive");
    assert!(st.success());
    let mac_tgz_bytes = std::fs::read(&mac_tgz).unwrap();
    let mac_sha = compute_file_sha256(&mac_tgz).expect("compute mac sha256");

    let valid_sums = format!(
        "{linux_sha}  jterm-v0.2.0-linux-x86_64.tar.gz\n{mac_sha}  JTerm-v0.2.0-macos-universal.tar.gz\n"
    );
    let bad_sums = "0000000000000000000000000000000000000000000000000000000000000000  jterm-v0.2.0-linux-x86_64.tar.gz\n";
    assert!(verify_file_against_manifest(&linux_tgz, "jterm-v0.2.0-linux-x86_64.tar.gz", &valid_sums).is_ok());
    assert!(verify_file_against_manifest(&linux_tgz, "jterm-v0.2.0-linux-x86_64.tar.gz", bad_sums).is_err());

    let linux_bytes_arc = Arc::new(linux_tgz_bytes);
    let mac_bytes_arc = Arc::new(mac_tgz_bytes);
    let valid_sums_arc = Arc::new(valid_sums.into_bytes());
    let bad_sums_arc = Arc::new(bad_sums.as_bytes().to_vec());

    let mut routes: HashMap<String, Box<dyn Fn(&str) -> MockRoute + Send + Sync>> = HashMap::new();
    let l1 = Arc::clone(&linux_bytes_arc);
    routes.insert(
        "/dl/jterm-v0.2.0-linux-x86_64.tar.gz".into(),
        Box::new(move |_| MockRoute {
            status: "200 OK".into(),
            headers: vec![],
            body: (*l1).clone(),
        }),
    );
    let m1 = Arc::clone(&mac_bytes_arc);
    routes.insert(
        "/dl/JTerm-v0.2.0-macos-universal.tar.gz".into(),
        Box::new(move |_| MockRoute {
            status: "200 OK".into(),
            headers: vec![],
            body: (*m1).clone(),
        }),
    );
    let s_ok = Arc::clone(&valid_sums_arc);
    routes.insert(
        "/dl/SHA256SUMS.txt".into(),
        Box::new(move |_| MockRoute {
            status: "200 OK".into(),
            headers: vec![],
            body: (*s_ok).clone(),
        }),
    );
    let s_bad = Arc::clone(&bad_sums_arc);
    routes.insert(
        "/dl/BAD_SHA256SUMS.txt".into(),
        Box::new(move |_| MockRoute {
            status: "200 OK".into(),
            headers: vec![],
            body: (*s_bad).clone(),
        }),
    );

    // 2 requests for tampered test + 2 for valid Linux install + 2 for valid macOS bundle swap = 6
    let (base, handle) = spawn_mock_http_server(routes, 6);
    let cfg = UpdateConfig {
        repo: "moomou/jterm".into(),
        current_version: "0.1.30".into(),
        api_base_url: base.clone(),
        web_base_url: base.clone(),
        state_path: dir.join("state.json"),
        check_interval_hours: 24,
        allow_insecure_http: true,
    };

    // Existing installed binary v0.1.30
    let target_bin = dir.join("installed-jterm");
    std::fs::write(&target_bin, "#!/bin/sh\necho 'jterm 0.1.30 (old)'\n").unwrap();

    // 1. Tampered SHA256SUMS MUST fail and leave existing binary completely untouched!
    let bad_release = ReleaseInfo {
        tag_name: "v0.2.0".into(),
        version: "0.2.0".into(),
        name: "v0.2.0".into(),
        body: String::new(),
        html_url: format!("{base}/moomou/jterm/releases/tag/v0.2.0"),
        published_at: None,
        draft: false,
        prerelease: false,
        assets: vec![
            ReleaseAsset {
                name: "jterm-v0.2.0-linux-x86_64.tar.gz".into(),
                browser_download_url: format!("{base}/dl/jterm-v0.2.0-linux-x86_64.tar.gz"),
                size: Some(linux_bytes_arc.len() as u64),
            },
            ReleaseAsset {
                name: "SHA256SUMS.txt".into(),
                browser_download_url: format!("{base}/dl/BAD_SHA256SUMS.txt"),
                size: None,
            },
        ],
    };
    let mut stages = Vec::new();
    let err = download_and_install_for_platform(
        &cfg,
        &bad_release,
        &UpdateTarget::StandaloneBinary(target_bin.clone()),
        "linux",
        "x86_64",
        &mut |s| stages.push(s.to_string()),
    )
    .expect_err("tampered checksum must reject update");
    assert!(err.contains("SHA-256 mismatch"), "unexpected err: {err}");
    assert!(std::fs::read_to_string(&target_bin).unwrap().contains("0.1.30"));

    // 2. Valid SHA256SUMS installs Linux binary atomically
    let good_release = ReleaseInfo {
        assets: vec![
            ReleaseAsset {
                name: "jterm-v0.2.0-linux-x86_64.tar.gz".into(),
                browser_download_url: format!("{base}/dl/jterm-v0.2.0-linux-x86_64.tar.gz"),
                size: Some(linux_bytes_arc.len() as u64),
            },
            ReleaseAsset {
                name: "JTerm-v0.2.0-macos-universal.tar.gz".into(),
                browser_download_url: format!("{base}/dl/JTerm-v0.2.0-macos-universal.tar.gz"),
                size: Some(mac_bytes_arc.len() as u64),
            },
            ReleaseAsset {
                name: "SHA256SUMS.txt".into(),
                browser_download_url: format!("{base}/dl/SHA256SUMS.txt"),
                size: None,
            },
        ],
        ..bad_release
    };

    let outcome = download_and_install_for_platform(
        &cfg,
        &good_release,
        &UpdateTarget::StandaloneBinary(target_bin.clone()),
        "linux",
        "x86_64",
        &mut |_| {},
    )
    .expect("valid Linux binary install must succeed");
    assert_eq!(
        outcome,
        InstallOutcome::InstalledBinary {
            binary_path: target_bin.clone(),
            version: "0.2.0".into(),
            verified_sha256: true,
        }
    );
    assert!(std::fs::read_to_string(&target_bin).unwrap().contains("0.2.0 (updated)"));

    // 3. Valid macOS JTerm.app bundle atomic swap replaces existing bundle cleanly
    let installed_app = dir.join("Applications/JTerm.app");
    std::fs::create_dir_all(installed_app.join("Contents/MacOS")).unwrap();
    std::fs::write(installed_app.join("Contents/MacOS/jterm"), b"old-binary-v0.1.30").unwrap();
    std::fs::write(
        installed_app.join("Contents/Info.plist"),
        "<dict><key>CFBundleIdentifier</key><string>dev.moomou.jterm</string></dict>",
    )
    .unwrap();

    let mac_outcome = download_and_install_for_platform(
        &cfg,
        &good_release,
        &UpdateTarget::MacAppBundle(installed_app.clone()),
        "macos",
        "aarch64",
        &mut |_| {},
    )
    .expect("valid macOS app bundle swap must succeed");
    assert_eq!(
        mac_outcome,
        InstallOutcome::InstalledAppBundle {
            app_path: installed_app.clone(),
            version: "0.2.0".into(),
            verified_sha256: true,
            preserved_signing_identity: None,
        }
    );
    assert_eq!(
        std::fs::read(installed_app.join("Contents/MacOS/jterm")).unwrap(),
        b"new-universal-macho-v0.2.0"
    );

    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}
