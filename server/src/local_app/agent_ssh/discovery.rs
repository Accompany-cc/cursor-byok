//! Discover authenticated Molten SSH sessions. Never enumerate ~/.ssh or IDE history.
use super::Config;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Seek, SeekFrom},
    path::Path,
    time::{Duration, SystemTime},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Workspace {
    host: String,
    #[serde(default)]
    adopted_not_yet_connected: bool,
    #[serde(default)]
    folders: Vec<String>,
    #[serde(default)]
    workspaces: Vec<String>,
    #[serde(default)]
    host_workspaces: Vec<serde_json::Value>,
}

fn restored(molten: &Path) -> BTreeSet<String> {
    let Ok(data) = fs::read(molten.join("ssh-hosts.json")) else {
        return BTreeSet::new();
    };
    let entries = serde_json::from_slice::<Vec<Workspace>>(&data).unwrap_or_default();
    entries
        .into_iter()
        .filter(|w| {
            !w.adopted_not_yet_connected
                && !(w.folders.is_empty()
                    && w.workspaces.is_empty()
                    && w.host_workspaces.is_empty())
        })
        .map(|w| w.host)
        .collect()
}

#[derive(Debug, PartialEq)]
struct Login {
    target: Config,
    resolved: String,
    pid: u32,
    deployed: bool,
}

fn login(stem: &str, log: &str) -> Option<Login> {
    // A host log can contain several attempts. Never reuse an older sign-in
    // after a different connection starts, fails, or a PID exits.
    let mut resolved = None;
    let mut active = None;
    for line in log.lines() {
        if line.starts_with("[info] Connecting to ") {
            resolved = None;
            active = None;
        } else if let Some(rest) = line.strip_prefix("[info] Resolved ") {
            active = None;
            resolved = rest.split_once(" to ").filter(|(host, _)| *host == stem);
        } else if let Some(rest) = line.strip_prefix("[info] Signed in to ") {
            let (dest, pid) = rest.rsplit_once(", SSH connection pid ")?;
            let (host, endpoint) = resolved?;
            if !matches_signed_in_endpoint(dest, endpoint) {
                return None;
            }
            let (addr, port) = endpoint.rsplit_once(':')?;
            let (user, machine) = addr.split_once('@')?;
            let port = port.parse::<u16>().ok()?;
            if port == 0 || user.is_empty() || machine.is_empty() || endpoint.contains('?') {
                return None;
            }
            let target = Config::new(host, Some(port))?;
            active = Some(Login {
                target,
                resolved: format!("{user}@{}:{port}", machine.to_ascii_lowercase()),
                pid: pid.parse().ok()?,
                deployed: false,
            });
        } else if line.starts_with("[info] SSH connection pid ") && line.ends_with(" exited") {
            active = None;
        } else if line.starts_with("[info] Connected to agent host ") {
            if let Some(entry) = &mut active {
                entry.deployed = true;
            }
        }
    }
    active
}

fn matches_signed_in_endpoint(dest: &str, endpoint: &str) -> bool {
    if dest == endpoint {
        return true;
    }
    // Cursor 3.35.4 prints the time to sign in as a suffix, for example " in 0.3s".
    let Some((actual, elapsed)) = dest.rsplit_once(" in ") else {
        return false;
    };
    let Some((seconds, tenths)) = elapsed
        .strip_suffix('s')
        .and_then(|time| time.split_once('.'))
    else {
        return false;
    };
    actual == endpoint
        && !seconds.is_empty()
        && seconds.bytes().all(|b| b.is_ascii_digit())
        && tenths.len() == 1
        && tenths.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(windows)]
fn cursor_children() -> BTreeMap<u32, SystemTime> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                TH32CS_SNAPPROCESS,
            },
            Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    };
    let mut children = BTreeMap::new();
    // Compare names, parentage, and process birth time. A recycled SSH PID
    // in an old log must not count as a live Cursor connection.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return children;
        }
        let mut cursors = BTreeSet::new();
        let mut ssh = Vec::new();
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of_val(&entry) as u32;
        let mut ok = Process32FirstW(snapshot, &mut entry);
        while ok != 0 {
            let raw = &entry.szExeFile;
            let name = String::from_utf16_lossy(
                &raw[..raw.iter().position(|&v| v == 0).unwrap_or(raw.len())],
            );
            if name.eq_ignore_ascii_case("cursor.exe") {
                cursors.insert(entry.th32ProcessID);
            }
            if name.eq_ignore_ascii_case("ssh.exe") {
                ssh.push((entry.th32ProcessID, entry.th32ParentProcessID));
            }
            ok = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        for (pid, parent) in ssh {
            if !cursors.contains(&parent) {
                continue;
            }
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                continue;
            }
            let mut times: [FILETIME; 4] = std::mem::zeroed();
            let ok = GetProcessTimes(
                process,
                &mut times[0],
                &mut times[1],
                &mut times[2],
                &mut times[3],
            );
            CloseHandle(process);
            if ok != 0 {
                let ticks =
                    ((times[0].dwHighDateTime as u64) << 32) | times[0].dwLowDateTime as u64;
                let elapsed =
                    Duration::from_micros((ticks / 10).saturating_sub(11_644_473_600_000_000));
                children.insert(pid, SystemTime::UNIX_EPOCH + elapsed);
            }
        }
    }
    children
}

#[cfg(not(windows))]
fn cursor_children() -> BTreeMap<u32, SystemTime> {
    BTreeMap::new()
}

fn read_login(path: &Path) -> Option<(Login, SystemTime)> {
    if path.extension()? != "log" {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    let mut file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    file.seek(SeekFrom::Start(meta.len().saturating_sub(65536)))
        .ok()?;
    let mut data = Vec::new();
    file.take(65536).read_to_end(&mut data).ok()?;
    Some((
        login(stem, &String::from_utf8_lossy(&data))?,
        meta.modified().ok()?,
    ))
}

pub(super) fn scan(molten: &Path, startup: bool) -> BTreeMap<String, Config> {
    let children = cursor_children();
    if children.is_empty() && !startup {
        return BTreeMap::new();
    }
    let resume = if startup {
        restored(molten)
    } else {
        BTreeSet::new()
    };
    let mut selected = BTreeMap::new();
    let Ok(files) = fs::read_dir(molten.join("logs/remote-ssh")) else {
        return selected;
    };
    for f in files.flatten() {
        if !f.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let Some((entry, modified)) = read_login(&f.path()) else {
            continue;
        };
        if eligible(&entry, modified, &children, &resume) {
            selected.entry(entry.resolved).or_insert(entry.target);
        }
    }
    selected
}

fn eligible(
    entry: &Login,
    modified: SystemTime,
    children: &BTreeMap<u32, SystemTime>,
    resume: &BTreeSet<String>,
) -> bool {
    if let Some(started) = children.get(&entry.pid) {
        return *started <= modified;
    }
    // Short warm-up only for recently authenticated, deployed workspaces that
    // Molten restores on startup. An imported address alone is never enough.
    entry.deployed
        && resume.contains(&entry.target.destination)
        && modified
            .elapsed()
            .is_ok_and(|elapsed| elapsed <= Duration::from_secs(86400))
}

#[cfg(test)]
mod tests {
    use super::*;
    const LOG:&str="[info] Connecting to lab\n[info] Resolved lab to me@box:2222\n[info] Signed in to me@box:2222, SSH connection pid 78\n";
    #[test]
    fn aliases_ports_and_stale_sessions() {
        let e = login("lab", LOG).unwrap();
        assert_eq!(e.resolved, "me@box:2222");
        assert_eq!(e.target.port, Some(2222));
        assert_eq!(e.target.destination, "lab");
        assert!(login("other", LOG).is_none());
        assert!(login("lab", &format!("{LOG}[info] Connecting to lab\n")).is_none());
        assert!(login(
            "lab",
            &format!("{LOG}[info] SSH connection pid 78 exited\n")
        )
        .is_none());
        assert!(login("lab", &LOG.replace("Signed in to me", "Signed in to root")).is_none());
        let now = SystemTime::now();
        assert!(eligible(
            &e,
            now,
            &BTreeMap::from([(78, now)]),
            &BTreeSet::new()
        ));
        assert!(!eligible(
            &e,
            now,
            &BTreeMap::from([(78, now + Duration::from_secs(2))]),
            &BTreeSet::new()
        ));
    }
    #[test]
    fn cursor_3_35_login_matches_exact_endpoint() {
        let timed = LOG.replace(
            "Signed in to me@box:2222,",
            "Signed in to me@box:2222 in 0.3s,",
        );
        let entry = login("lab", &timed).unwrap();
        assert_eq!(entry, login("lab", LOG).unwrap());
        assert!(login("lab", &timed.replace(" in 0.3s", " in 12.9s")).is_some());
        assert!(login(
            "lab",
            &timed.replace("Signed in to me@", "Signed in to root@")
        )
        .is_none());
        for elapsed in ["x.3s", "0.33s", "0.3m", "0.3s extra", ".3s"] {
            assert!(login("lab", &timed.replace("0.3s", elapsed)).is_none());
        }
    }

    #[test]
    fn history_does_not_activate_unopened_hosts() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("ssh-hosts.json"),r#"[{"host":"lab","folders":["/project"]},{"host":"imported","folders":["/project"],"adoptedNotYetConnected":true},{"host":"closed","folders":[]}]"#).unwrap();
        let resume = restored(dir.path());
        assert_eq!(resume, BTreeSet::from(["lab".into()]));
        let mut e = login("lab", LOG).unwrap();
        assert!(!eligible(&e, SystemTime::now(), &BTreeMap::new(), &resume));
        e.deployed = true;
        assert!(eligible(&e, SystemTime::now(), &BTreeMap::new(), &resume));
        assert!(!eligible(
            &e,
            SystemTime::UNIX_EPOCH,
            &BTreeMap::new(),
            &resume
        ));
    }
}
