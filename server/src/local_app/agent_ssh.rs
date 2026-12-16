//! Windows desktop: one managed OpenSSH session for the configured Cursor Agent Host.
use std::{io, path::Path, process::Stdio, time::Duration};

use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::watch,
    time::{sleep, timeout},
};

const HELPER: &str = include_str!("../../../support/ssh-agent/agent.py");
const START_TIMEOUT: Duration = Duration::from_secs(50);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    destination: String,
    port: Option<u16>,
}

fn parse_config(bytes: &[u8]) -> io::Result<Config> {
    let cfg: Config =
        serde_json::from_slice(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes))?;
    let name = cfg.destination.as_bytes();
    if name.len() > 320
        || !name
            .first()
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        || !name
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"_.@-".contains(b))
        || cfg.port == Some(0)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid SSH destination or port",
        ));
    }
    Ok(cfg)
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

async fn session(
    mut cmd: Command,
    program: &str,
    notify: &impl Fn(&'static str),
) -> io::Result<()> {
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
            let status = child.wait().await?;
            return Err(io::Error::other(format!("SSH session ended ({status})")));
        };
        if line == "BYOK_WAITING" {
            started = true;
            notify("等待原有远程会话退出");
        } else if line.starts_with("Agent Host ready.") {
            started = true;
            notify("已就绪");
        }
    }
}

pub async fn supervise(
    mut ports: watch::Receiver<Option<u16>>,
    data: &Path,
    ssh: &Path,
    notify: impl Fn(&'static str),
) {
    let cfg = match std::fs::read(data.join("agents-ssh.json")).and_then(|b| parse_config(&b)) {
        Ok(cfg) => cfg,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            notify("未配置");
            return;
        }
        Err(_) => {
            notify("配置无效");
            return;
        }
    };
    let mut delay = 2;
    loop {
        let port = *ports.borrow_and_update();
        let Some(port) = port else {
            notify("等待本地代理");
            if ports.changed().await.is_err() {
                return;
            }
            delay = 2;
            continue;
        };
        notify("正在连接");
        let attempt = async {
            let program = source(&std::fs::read(data.join("ca/ca.crt"))?)?;
            session(command(ssh, &cfg, port, program.len()), &program, &notify).await
        };
        let since = tokio::time::Instant::now();
        tokio::select! {
            change = ports.changed() => {
                if change.is_err() {return;}
                delay = 2;
                continue;
            }
            result = attempt => {
                if let Err(e) = result {
                    tracing::warn!(error_kind=?e.kind(), "Agents SSH connection ended; retrying");
                }
            }
        }
        notify("断开，自动重试中");
        if since.elapsed() > Duration::from_secs(60) {
            delay = 2;
        }
        tokio::select! {
            change = ports.changed() => { if change.is_err() {return;} delay = 2; }
            _ = sleep(Duration::from_secs(delay)) => {delay = (delay*2).min(60);}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_destination() {
        for name in ["-oProxyCommand=bad", "a b", "host;cmd", "", "a\nb"] {
            let json = serde_json::json!({"destination":name}).to_string();
            assert!(parse_config(json.as_bytes()).is_err());
        }
        let cfg = parse_config(br#"{"destination":"user@host","port":2222}"#).unwrap();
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
