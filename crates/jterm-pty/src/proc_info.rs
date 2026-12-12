//! Live PTY foreground process locality & working directory inspection.
//!
//! Uses lightweight OS kernel APIs (macOS `tcgetpgrp` + `libproc` + `KERN_PROCARGS2`,
//! Linux `tcgetpgrp` + `/proc`) invoked only on interactive actions (Cmd+Click, file paste,
//! new-tab CWD recycle) so the hot PTY rendering path stays zero-overhead.

use std::collections::{HashSet, VecDeque};
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

/// Live locality classification of a terminal session's foreground PTY process tree.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PtySessionLocality {
    /// Foreground process tree contains an active remote transport (`ssh`, `slogin`,
    /// `mosh-client`, `autossh`). `inferred_host` / `inferred_port` are parsed from `ssh` argv
    /// as a fallback when shell integration did not emit `OSC 1337;RemoteHost=`.
    RemoteTransport {
        inferred_host: Option<String>,
        inferred_port: Option<u16>,
    },
    /// Foreground process is a local terminal multiplexer (`tmux`, `amux`, `screen`, `zellij`)
    /// whose panes run under a separate server daemon; defer to shell integration metadata.
    LocalMultiplexer,
    /// Foreground process tree is purely local (shell, CLI, editor, etc.) with no active remote
    /// transport — the live session is local even if an earlier SSH session left a stale host.
    Local,
    /// Could not inspect the PTY process tree; fall back to shell integration metadata.
    #[default]
    Unknown,
}

/// Snapshot of a PTY session's live foreground locality and working directory.
#[derive(Debug, Clone, Default)]
pub struct PtyRuntimeInfo {
    pub locality: PtySessionLocality,
    pub foreground_cwd: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessKind {
    Ssh,
    OtherRemote,
    Multiplexer,
    Local,
}

fn classify_exe_basename(raw: &str) -> ProcessKind {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(raw)
        .trim_start_matches('-');
    let lower = base.to_ascii_lowercase();
    match lower.as_str() {
        "ssh" | "slogin" => ProcessKind::Ssh,
        "mosh-client" | "autossh" | "telnet" | "et" => ProcessKind::OtherRemote,
        "tmux" | "amux" | "screen" | "zellij" => ProcessKind::Multiplexer,
        _ => ProcessKind::Local,
    }
}

/// Parse an OpenSSH `ssh` / `slogin` `argv` (`argv[0]` = binary name) into `(destination, port)`.
///
/// Follows `ssh(1)` option syntax accurately, including combined flags (`-tt`, `-Atp 2222`),
/// `-l <user>`, `-p <port>`, `--`, and `ssh://[user@]host[:port]` URIs.
pub fn parse_ssh_argv(argv: &[String]) -> (Option<String>, Option<u16>) {
    // OpenSSH options that require an argument:
    const ARG_OPTS: &[u8] = b"BbcDEeFIiJLlmOopQRSWw";

    let mut login_user: Option<String> = None;
    let mut port: Option<u16> = None;
    let mut destination: Option<String> = None;

    let mut i = 1usize; // skip argv[0]
    while i < argv.len() {
        let arg = &argv[i];
        if arg == "--" {
            if i + 1 < argv.len() {
                destination = Some(argv[i + 1].clone());
            }
            break;
        }
        if let Some(flags) = arg.strip_prefix('-') {
            if flags.is_empty() {
                destination = Some(arg.clone());
                break;
            }
            let bytes = flags.as_bytes();
            let mut j = 0usize;
            let mut skip_next = false;
            while j < bytes.len() {
                let opt = bytes[j];
                if ARG_OPTS.contains(&opt) {
                    let attached = &flags[j + 1..];
                    let val = if !attached.is_empty() {
                        Some(attached)
                    } else if i + 1 < argv.len() {
                        skip_next = true;
                        Some(argv[i + 1].as_str())
                    } else {
                        None
                    };
                    if opt == b'l' {
                        if let Some(u) = val.filter(|s| !s.is_empty()) {
                            login_user = Some(u.to_string());
                        }
                    } else if opt == b'p' {
                        if let Some(p_str) = val {
                            if let Ok(p) = p_str.parse::<u16>() {
                                port = Some(p);
                            }
                        }
                    }
                    break;
                }
                j += 1;
            }
            i += if skip_next { 2 } else { 1 };
            continue;
        }
        destination = Some(arg.clone());
        break;
    }

    let Some(raw_dest) = destination else {
        return (None, port);
    };
    let dest = raw_dest.trim();
    if dest.is_empty() || dest.starts_with('-') {
        return (None, port);
    }

    // Handle `ssh://[user@]host[:port][/...]` URI syntax.
    if let Some(after_scheme) = dest.strip_prefix("ssh://") {
        let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
        let (user_part, host_port) = match authority.rsplit_once('@') {
            Some((u, hp)) => (Some(u), hp),
            None => (None, authority),
        };
        let (host_str, uri_port) = if let Some(bracketed) = host_port.strip_prefix('[') {
            if let Some((h, rest)) = bracketed.split_once(']') {
                let p = rest.strip_prefix(':').and_then(|s| s.parse::<u16>().ok());
                (h, p)
            } else {
                (host_port, None)
            }
        } else if let Some((h, p_str)) = host_port.rsplit_once(':') {
            if let Ok(p) = p_str.parse::<u16>() {
                (h, Some(p))
            } else {
                (host_port, None)
            }
        } else {
            (host_port, None)
        };
        if host_str.is_empty() {
            return (None, port.or(uri_port));
        }
        let eff_user = user_part.or(login_user.as_deref());
        let formatted = match eff_user {
            Some(u) if !u.is_empty() => format!("{u}@{host_str}"),
            _ => host_str.to_string(),
        };
        return (Some(formatted), port.or(uri_port));
    }

    let formatted = if !dest.contains('@') {
        if let Some(u) = login_user {
            format!("{u}@{dest}")
        } else {
            dest.to_string()
        }
    } else {
        dest.to_string()
    };
    (Some(formatted), port)
}

/// Parse a raw macOS `CTL_KERN` / `KERN_PROCARGS2` byte buffer into `argv[0..argc]`.
pub fn parse_macos_procargs2(buf: &[u8]) -> Option<Vec<String>> {
    if buf.len() < 4 {
        return None;
    }
    let argc = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if argc <= 0 || argc > 1024 {
        return None;
    }
    let mut pos = 4usize;
    // Skip `exec_path` (NUL-terminated string)
    while pos < buf.len() && buf[pos] != 0 {
        pos += 1;
    }
    // Skip trailing NUL alignment bytes after `exec_path`
    while pos < buf.len() && buf[pos] == 0 {
        pos += 1;
    }
    let mut args = Vec::with_capacity((argc as usize).min(64));
    for _ in 0..argc {
        if pos >= buf.len() {
            break;
        }
        let start = pos;
        while pos < buf.len() && buf[pos] != 0 {
            pos += 1;
        }
        args.push(String::from_utf8_lossy(&buf[start..pos]).into_owned());
        if pos < buf.len() {
            pos += 1; // consume NUL terminator
        }
    }
    if args.is_empty() {
        None
    } else {
        Some(args)
    }
}

/// Query live PTY foreground locality and CWD for `(master_fd, child_pid)`.
pub fn inspect_pty_runtime(master_fd: RawFd, child_pid: libc::pid_t) -> PtyRuntimeInfo {
    #[cfg(target_os = "macos")]
    {
        inspect_pty_runtime_macos(master_fd, child_pid)
    }
    #[cfg(target_os = "linux")]
    {
        inspect_pty_runtime_linux(master_fd, child_pid)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (master_fd, child_pid);
        PtyRuntimeInfo::default()
    }
}

#[cfg(target_os = "macos")]
fn macos_pid_cwd(pid: libc::pid_t) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    let mut vpi: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    let rc = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut vpi as *mut libc::proc_vnodepathinfo).cast(),
            size,
        )
    };
    if rc <= 0 {
        return None;
    }
    // `vip_path` is `[[c_char; 32]; 32]` (1024 bytes = MAXPATHLEN) in `libc`.
    let raw_bytes: &[u8] = unsafe {
        std::slice::from_raw_parts(
            vpi.pvi_cdir.vip_path.as_ptr().cast::<u8>(),
            std::mem::size_of_val(&vpi.pvi_cdir.vip_path),
        )
    };
    let nul = raw_bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(raw_bytes.len());
    if nul == 0 {
        return None;
    }
    let s = std::str::from_utf8(&raw_bytes[..nul]).ok()?;
    Some(PathBuf::from(s))
}

#[cfg(target_os = "macos")]
fn macos_pid_bsdinfo(pid: libc::pid_t) -> Option<libc::proc_bsdinfo> {
    if pid <= 0 {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let rc = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if rc <= 0 {
        None
    } else {
        Some(info)
    }
}

#[cfg(target_os = "macos")]
fn macos_pid_exe_name(pid: libc::pid_t) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let rc = unsafe {
        libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32)
    };
    if rc > 0 {
        let len = (rc as usize).min(buf.len());
        if let Ok(s) = std::str::from_utf8(&buf[..len]) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    let info = macos_pid_bsdinfo(pid)?;
    let name_bytes: &[u8] = unsafe {
        std::slice::from_raw_parts(info.pbi_name.as_ptr().cast::<u8>(), info.pbi_name.len())
    };
    let nul = name_bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(name_bytes.len());
    if nul > 0 {
        if let Ok(s) = std::str::from_utf8(&name_bytes[..nul]) {
            return Some(s.to_string());
        }
    }
    let comm_bytes: &[u8] = unsafe {
        std::slice::from_raw_parts(info.pbi_comm.as_ptr().cast::<u8>(), info.pbi_comm.len())
    };
    let nul = comm_bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(comm_bytes.len());
    if nul > 0 {
        std::str::from_utf8(&comm_bytes[..nul])
            .ok()
            .map(ToOwned::to_owned)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn macos_child_pids(ppid: libc::pid_t) -> Vec<libc::pid_t> {
    if ppid <= 0 {
        return Vec::new();
    }
    let mut pids = [0 as libc::pid_t; 64];
    let byte_len = std::mem::size_of_val(&pids) as libc::c_int;
    let rc = unsafe { libc::proc_listchildpids(ppid, pids.as_mut_ptr().cast(), byte_len) };
    if rc <= 0 {
        return Vec::new();
    }
    let count = (rc as usize / std::mem::size_of::<libc::pid_t>()).min(pids.len());
    pids[..count].iter().copied().filter(|&p| p > 0).collect()
}

#[cfg(target_os = "macos")]
fn macos_pid_argv(pid: libc::pid_t) -> Option<Vec<String>> {
    if pid <= 0 {
        return None;
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size == 0 {
        return None;
    }
    let cap = size.min(64 * 1024);
    let mut buf = vec![0u8; cap];
    let mut actual = cap;
    let rc2 = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            buf.as_mut_ptr().cast(),
            &mut actual,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc2 != 0 || actual < 4 {
        return None;
    }
    buf.truncate(actual);
    parse_macos_procargs2(&buf)
}

#[cfg(target_os = "macos")]
fn inspect_pty_runtime_macos(master_fd: RawFd, child_pid: libc::pid_t) -> PtyRuntimeInfo {
    const MAX_PIDS: usize = 64;
    const MAX_DEPTH: usize = 4;

    let fg_pgid = unsafe { libc::tcgetpgrp(master_fd) };
    let root_pid = if fg_pgid > 0 { fg_pgid } else { child_pid };
    let foreground_cwd = macos_pid_cwd(root_pid).or_else(|| {
        if child_pid > 0 && child_pid != root_pid {
            macos_pid_cwd(child_pid)
        } else {
            None
        }
    });

    let mut queue: VecDeque<(libc::pid_t, usize)> = VecDeque::new();
    let mut visited: HashSet<libc::pid_t> = HashSet::new();
    if root_pid > 0 && visited.insert(root_pid) {
        queue.push_back((root_pid, 0));
    }
    // Include any sibling children of the login shell belonging to the active foreground PGID
    // (covers pipelines like `foo | ssh host` where `fg_pgid` is `foo` rather than `ssh`).
    if child_pid > 0 && fg_pgid > 0 && fg_pgid != child_pid {
        for cpid in macos_child_pids(child_pid) {
            if visited.len() >= MAX_PIDS {
                break;
            }
            if let Some(info) = macos_pid_bsdinfo(cpid) {
                if info.pbi_pgid == fg_pgid as u32 && visited.insert(cpid) {
                    queue.push_back((cpid, 0));
                }
            }
        }
    }

    let mut inspected_any = false;
    let mut found_other_remote = false;
    let mut found_mux = false;

    while let Some((pid, depth)) = queue.pop_front() {
        if let Some(exe) = macos_pid_exe_name(pid) {
            inspected_any = true;
            match classify_exe_basename(&exe) {
                ProcessKind::Ssh => {
                    let (inferred_host, inferred_port) = macos_pid_argv(pid)
                        .map(|argv| parse_ssh_argv(&argv))
                        .unwrap_or((None, None));
                    return PtyRuntimeInfo {
                        locality: PtySessionLocality::RemoteTransport {
                            inferred_host,
                            inferred_port,
                        },
                        foreground_cwd,
                    };
                }
                ProcessKind::OtherRemote => {
                    found_other_remote = true;
                }
                ProcessKind::Multiplexer => {
                    found_mux = true;
                }
                ProcessKind::Local => {}
            }
        }
        if depth < MAX_DEPTH && visited.len() < MAX_PIDS {
            for cpid in macos_child_pids(pid) {
                if visited.len() >= MAX_PIDS {
                    break;
                }
                if visited.insert(cpid) {
                    queue.push_back((cpid, depth + 1));
                }
            }
        }
    }

    let locality = if found_other_remote {
        PtySessionLocality::RemoteTransport {
            inferred_host: None,
            inferred_port: None,
        }
    } else if found_mux {
        PtySessionLocality::LocalMultiplexer
    } else if inspected_any {
        PtySessionLocality::Local
    } else {
        PtySessionLocality::Unknown
    };

    PtyRuntimeInfo {
        locality,
        foreground_cwd,
    }
}

#[cfg(target_os = "linux")]
fn linux_pid_cwd(pid: libc::pid_t) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(target_os = "linux")]
fn linux_pid_pgid(pid: libc::pid_t) -> Option<libc::pid_t> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let fields: Vec<&str> = stat[rparen + 1..].split_whitespace().collect();
    // Fields after `)` are: 0=state, 1=ppid, 2=pgrp
    fields.get(2)?.parse::<libc::pid_t>().ok()
}

#[cfg(target_os = "linux")]
fn linux_pid_argv(pid: libc::pid_t) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if raw.is_empty() {
        return None;
    }
    let args: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    if args.is_empty() {
        None
    } else {
        Some(args)
    }
}

#[cfg(target_os = "linux")]
fn linux_pid_exe_name(pid: libc::pid_t) -> Option<String> {
    if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) {
        if let Some(s) = exe.to_str() {
            return Some(s.to_string());
        }
    }
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(target_os = "linux")]
fn linux_child_pids(ppid: libc::pid_t) -> Vec<libc::pid_t> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(format!("/proc/{ppid}/task")) else {
        return out;
    };
    for entry in entries.flatten() {
        let children_path = entry.path().join("children");
        if let Ok(content) = std::fs::read_to_string(children_path) {
            for tok in content.split_whitespace() {
                if let Ok(p) = tok.parse::<libc::pid_t>() {
                    if p > 0 {
                        out.push(p);
                    }
                }
            }
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn inspect_pty_runtime_linux(master_fd: RawFd, child_pid: libc::pid_t) -> PtyRuntimeInfo {
    const MAX_PIDS: usize = 64;
    const MAX_DEPTH: usize = 4;

    let fg_pgid = unsafe { libc::tcgetpgrp(master_fd) };
    let root_pid = if fg_pgid > 0 { fg_pgid } else { child_pid };
    let foreground_cwd = linux_pid_cwd(root_pid).or_else(|| {
        if child_pid > 0 && child_pid != root_pid {
            linux_pid_cwd(child_pid)
        } else {
            None
        }
    });

    let mut queue: VecDeque<(libc::pid_t, usize)> = VecDeque::new();
    let mut visited: HashSet<libc::pid_t> = HashSet::new();
    if root_pid > 0 && visited.insert(root_pid) {
        queue.push_back((root_pid, 0));
    }
    if child_pid > 0 && fg_pgid > 0 && fg_pgid != child_pid {
        for cpid in linux_child_pids(child_pid) {
            if visited.len() >= MAX_PIDS {
                break;
            }
            if linux_pid_pgid(cpid) == Some(fg_pgid) && visited.insert(cpid) {
                queue.push_back((cpid, 0));
            }
        }
    }

    let mut inspected_any = false;
    let mut found_other_remote = false;
    let mut found_mux = false;

    while let Some((pid, depth)) = queue.pop_front() {
        if let Some(exe) = linux_pid_exe_name(pid) {
            inspected_any = true;
            match classify_exe_basename(&exe) {
                ProcessKind::Ssh => {
                    let (inferred_host, inferred_port) = linux_pid_argv(pid)
                        .map(|argv| parse_ssh_argv(&argv))
                        .unwrap_or((None, None));
                    return PtyRuntimeInfo {
                        locality: PtySessionLocality::RemoteTransport {
                            inferred_host,
                            inferred_port,
                        },
                        foreground_cwd,
                    };
                }
                ProcessKind::OtherRemote => found_other_remote = true,
                ProcessKind::Multiplexer => found_mux = true,
                ProcessKind::Local => {}
            }
        }
        if depth < MAX_DEPTH && visited.len() < MAX_PIDS {
            for cpid in linux_child_pids(pid) {
                if visited.len() >= MAX_PIDS {
                    break;
                }
                if visited.insert(cpid) {
                    queue.push_back((cpid, depth + 1));
                }
            }
        }
    }

    let locality = if found_other_remote {
        PtySessionLocality::RemoteTransport {
            inferred_host: None,
            inferred_port: None,
        }
    } else if found_mux {
        PtySessionLocality::LocalMultiplexer
    } else if inspected_any {
        PtySessionLocality::Local
    } else {
        PtySessionLocality::Unknown
    };

    PtyRuntimeInfo {
        locality,
        foreground_cwd,
    }
}
