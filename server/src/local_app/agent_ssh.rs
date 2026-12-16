//! Manage independent, authenticated Cursor SSH sessions on Windows.
mod discovery;
use std::{collections::BTreeMap, path::PathBuf};
use std::{io, path::Path, process::Stdio, time::Duration};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::watch,
    time::{sleep, timeout},
};

const HELPER: &str = include_str!("../../../support/ssh-agent/agent.py");
const START_TIMEOUT: Duration = Duration::from_secs(50);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Config {
    destination: String,
    port: Option<u16>,
}

impl Config {
    fn new(host: &str, port: Option<u16>) -> Option<Self> {
        let name = host.as_bytes();
        if name.len() > 320
            || !name
                .first()
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
            || !name
                .iter()
                .all(|c| c.is_ascii_alphanumeric() || b"_.@-".contains(c))
            || name.iter().filter(|&&c| c == b'@').count() > 1
            || host.ends_with('@')
            || port == Some(0)
        {
            return None;
        }
        Some(Self {
            destination: host.into(),
            port,
        })
    }
}

fn source(cert: &[u8]) -> io::Result<String> {
    // Re-encode a single certificate, never pass other PEM blocks or surrounding text.
    let blocks = pem::parse_many(cert).map_err(io::Error::other)?;
    if blocks.len() != 1 || blocks[0].tag() != "CERTIFICATE" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected one public certificate",
        ));
    }
    let public = pem::encode(&pem::Pem::new("CERTIFICATE", blocks[0].contents()));
    Ok(format!("PUBLIC_CA = r'''{public}'''\n{HELPER}\n"))
}

fn command(exe: &Path, cfg: &Config, port: u16, size: usize) -> Command {
    let socket = format!("/tmp/byok-{}.sock", uuid::Uuid::new_v4().simple());
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd.args([
        "-T",
        "-a",
        "-x",
        "-oBatchMode=yes",
        "-oStrictHostKeyChecking=yes",
        "-oExitOnForwardFailure=yes",
        "-oConnectTimeout=10",
        "-oServerAliveInterval=10",
        "-oServerAliveCountMax=3",
        "-oControlMaster=no",
        "-oControlPath=none",
    ])
    .arg("-R")
    .arg(format!("{socket}:127.0.0.1:{port}"));
    if let Some(p) = cfg.port {
        cmd.arg("-p").arg(p.to_string());
    }
    // stdin stays open as a lifetime signal even if the desktop process crashes.
    cmd.arg(&cfg.destination)
        .arg(format!(
            "python3 -I -u -c 'import sys;exec(sys.stdin.buffer.read({size}))' managed {socket}"
        ))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    cmd
}

async fn session(mut cmd: Command, program: &str, notify: &impl Fn(State)) -> io::Result<()> {
    let mut child = cmd.spawn()?;
    let mut input = child.stdin.take().unwrap();
    timeout(Duration::from_secs(20), input.write_all(program.as_bytes())).await??;
    let mut lines = BufReader::new(child.stdout.take().unwrap().take(1024 * 1024)).lines();
    let mut started = false;
    let deadline = sleep(START_TIMEOUT);
    tokio::pin!(deadline);
    loop {
        let line = tokio::select! {
            line = lines.next_line() => line?,
            _ = &mut deadline, if !started => return Err(io::ErrorKind::TimedOut.into()),
        };
        let Some(line) = line else {
            let status = timeout(Duration::from_secs(3), child.wait()).await??;
            return Err(io::Error::other(format!("SSH session ended ({status})")));
        };
        if line == "BYOK_WAITING" {
            started = true;
            notify(State::Waiting);
        } else if line.starts_with("Agent Host ready.") {
            started = true;
            notify(State::Ready);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Connecting,
    Waiting,
    Ready,
    Retry,
}

struct Worker {
    last_seen: tokio::time::Instant,
    status: watch::Receiver<State>,
    task: tokio::task::AbortHandle,
}

async fn drive(cfg: Config, port: u16, data: PathBuf, ssh: PathBuf, state: watch::Sender<State>) {
    let mut delay = 2;
    loop {
        state.send_replace(State::Connecting);
        let since = tokio::time::Instant::now();
        let result = async {
            let program = source(&std::fs::read(data.join("ca/ca.crt"))?)?;
            session(
                command(&ssh, &cfg, port, program.len()),
                &program,
                &|value| {
                    state.send_replace(value);
                },
            )
            .await
        }
        .await;
        if let Err(e) = result {
            tracing::warn!(error_kind=?e.kind(),"Agents SSH session ended; retrying");
        }
        state.send_replace(State::Retry);
        if since.elapsed() > Duration::from_secs(60) {
            delay = 2;
        }
        sleep(Duration::from_secs(delay)).await;
        delay = (delay * 2).min(60);
    }
}

fn summary(states: impl Iterator<Item = State>) -> String {
    let (mut total, mut ready, mut busy, mut retry) = (0, 0, 0, 0);
    for state in states {
        total += 1;
        match state {
            State::Ready => ready += 1,
            State::Waiting => busy += 1,
            State::Retry => retry += 1,
            State::Connecting => {}
        }
    }
    if total == 0 {
        return "等待 Cursor SSH 连接".into();
    }
    let mut text = format!("已就绪 {ready}/{total}");
    if busy > 0 {
        text.push_str(&format!(" · 等待旧会话退出 {busy}"));
    }
    if retry > 0 {
        text.push_str(&format!(" · 自动重试 {retry}"));
    }
    if ready + busy + retry < total {
        text.push_str(" · 正在连接");
    }
    text
}

#[derive(Default)]
struct Fleet {
    hosts: BTreeMap<String, Worker>,
    tasks: tokio::task::JoinSet<()>,
}

impl Fleet {
    fn update(
        &mut self,
        targets: BTreeMap<String, Config>,
        now: tokio::time::Instant,
        port: u16,
        data: &Path,
        ssh: &Path,
    ) {
        while self.tasks.try_join_next().is_some() {}
        self.hosts.retain(|_, worker| !worker.task.is_finished());
        for (key, cfg) in targets {
            let worker = self.hosts.entry(key).or_insert_with(|| {
                let (tx, status) = watch::channel(State::Connecting);
                let task = self
                    .tasks
                    .spawn(drive(cfg, port, data.to_owned(), ssh.to_owned(), tx));
                Worker {
                    last_seen: now,
                    task,
                    status,
                }
            });
            worker.last_seen = now;
        }
        // Allow quick reconnects, window switches, and a fresh Molten install
        // to finish without churning the remote daemon.
        self.hosts.retain(|_, worker| {
            let keep = now.duration_since(worker.last_seen) < Duration::from_secs(120);
            if !keep {
                worker.task.abort();
            }
            keep
        });
    }
}

pub async fn supervise(
    mut ports: watch::Receiver<Option<u16>>,
    data: &Path,
    ssh: &Path,
    notify: impl Fn(&str),
) {
    let Some(roaming) = std::env::var_os("APPDATA") else {
        notify("无法定位 Cursor 配置");
        return;
    };
    let molten = PathBuf::from(roaming).join("Cursor/molten");
    let mut last = String::new();
    loop {
        let port = *ports.borrow_and_update();
        let Some(port) = port else {
            notify("等待本地代理");
            last.clear();
            if ports.changed().await.is_err() {
                return;
            }
            continue;
        };
        // A port change or closure drops the whole JoinSet, including pending SSH handshakes.
        let mut fleet = Fleet::default();
        let mut startup = true;
        let mut timer = tokio::time::interval(Duration::from_millis(500));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                change = ports.changed() => {
                    if change.is_err() { return; }
                    break;
                }
                _ = timer.tick() => {
                    let dir = molten.clone();
                    let warm = startup;
                    let scan = tokio::task::spawn_blocking(move || discovery::scan(&dir, warm));
                    let Ok(targets) = scan.await else { continue };
                    if ports.has_changed().unwrap_or(true) { break; }
                    startup = false;
                    fleet.update(targets, tokio::time::Instant::now(), port, data, ssh);
                    let current = summary(fleet.hosts.values().map(|w| *w.status.borrow()));
                    if last != current {
                        notify(&current);
                        last = current;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_destination() {
        for name in ["-oProxyCommand=bad", "a b", "host;cmd", "", "a\nb"] {
            assert!(Config::new(name, None).is_none());
        }
        let cfg = Config::new("user@host", Some(2222)).unwrap();
        let cmd = command(Path::new("ssh"), &cfg, 34567, 123);
        let args = cmd
            .as_std()
            .get_args()
            .map(|v| v.to_string_lossy())
            .collect::<Vec<_>>();
        assert!(args.iter().any(|s| s.ends_with(".sock:127.0.0.1:34567")));
        assert!(args.iter().any(|s| s == "-oStrictHostKeyChecking=yes"));
        assert!(args.iter().any(|s| s == "2222"));
        assert!(args.last().unwrap().contains("read(123)"));
    }

    #[tokio::test]
    async fn two_hosts_switch_disconnect_and_reconnect() {
        let mut fleet = Fleet::default();
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path();
        let now = tokio::time::Instant::now();
        let a = Config::new("a", Some(22)).unwrap();
        let b = Config::new("b", Some(2200)).unwrap();
        let set = BTreeMap::from([("a:22".into(), a), ("b:2200".into(), b.clone())]);
        fleet.update(set.clone(), now, 4567, d, d);
        assert_eq!(fleet.hosts.len(), 2);
        let id = fleet.hosts["b:2200"].task.id();
        fleet.update(set.clone(), now, 4567, d, d);
        assert_eq!(fleet.tasks.len(), 2);
        let one = BTreeMap::from([("b:2200".into(), b)]);
        fleet.update(one, now + Duration::from_secs(121), 4567, d, d);
        assert_eq!(fleet.hosts.len(), 1);
        assert_eq!(fleet.hosts["b:2200"].task.id(), id);
        fleet.update(set, now + Duration::from_secs(122), 4567, d, d);
        assert_eq!(fleet.hosts.len(), 2);
        assert_eq!(fleet.hosts["b:2200"].task.id(), id);
        assert!(summary([State::Ready, State::Waiting].into_iter()).contains("1/2"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_host_retries_without_restarting_healthy_peer() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir(d.join("ca")).unwrap();
        fs::write(
            d.join("ca/ca.crt"),
            pem::encode(&pem::Pem::new("CERTIFICATE", b"test")),
        )
        .unwrap();
        let ssh = d.join("mock-ssh");
        // The destination immediately precedes the remote Python command.
        fs::write(
            &ssh,
            r#"#!/bin/sh
while [ "$#" -gt 2 ]; do shift; done
echo "$1" >> "$0.calls"
if [ "$1" = a ] && mkdir "$0.failed" 2>/dev/null; then exit 1; fi
echo 'Agent Host ready.'
exec sleep 15
"#,
        )
        .unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
        let mut fleet = Fleet::default();
        let targets = BTreeMap::from([
            ("a".into(), Config::new("a", Some(22)).unwrap()),
            ("b".into(), Config::new("b", Some(2200)).unwrap()),
        ]);
        fleet.update(targets, tokio::time::Instant::now(), 4567, d, &ssh);
        let mut a = fleet.hosts["a"].status.clone();
        let mut b = fleet.hosts["b"].status.clone();
        timeout(Duration::from_secs(8), async {
            a.wait_for(|s| *s == State::Retry).await.unwrap();
            b.wait_for(|s| *s == State::Ready).await.unwrap();
            a.wait_for(|s| *s == State::Ready).await.unwrap();
            assert_eq!(*b.borrow(), State::Ready);
            assert!(!b.has_changed().unwrap());
        })
        .await
        .unwrap();
        let calls = fs::read_to_string(d.join("mock-ssh.calls")).unwrap();
        assert_eq!(calls.lines().filter(|s| *s == "a").count(), 2);
        assert_eq!(calls.lines().filter(|s| *s == "b").count(), 1);
    }

    #[test]
    fn public_certificate_only() {
        let cert = pem::encode(&pem::Pem::new("CERTIFICATE", b"test"));
        let key = pem::encode(&pem::Pem::new("PRIVATE KEY", b"test"));
        assert!(source(cert.as_bytes())
            .unwrap()
            .contains("BEGIN CERTIFICATE"));
        assert!(source(key.as_bytes()).is_err());
        assert!(source(format!("{cert}{key}").as_bytes()).is_err());
    }
}
