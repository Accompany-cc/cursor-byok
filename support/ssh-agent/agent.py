"""Per-session Linux bridge for a Molten SSH Agent Host. Python 3.11+."""
import asyncio
import base64
import contextlib
import fcntl
import json
import os
from pathlib import Path
import re
import secrets
import signal
import ssl
import stat
import sys
import tempfile

ROOT = Path.home() / ".grok/agent-host-daemon"
LOOPBACK = "127.0.0.1"


def private_socket(path):
    info = path.lstat()
    if not stat.S_ISSOCK(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ValueError("SSH forward must be a private, owned Unix socket")
    return info.st_ino


def connect_request(data, expected):
    # Never pass the bridge credential (or any client-supplied headers) to BYOK.
    first, *headers = data.split(b"\r\n")
    match = re.fullmatch(rb"CONNECT ([A-Za-z0-9._-]+):443 HTTP/1\.[01]", first)
    if not match:
        raise ValueError("expected HTTPS CONNECT")
    auth = [h.partition(b":")[2].strip() for h in headers
            if h.partition(b":")[0].lower() == b"proxy-authorization"]
    if len(auth) != 1 or not secrets.compare_digest(auth[0], expected):
        raise PermissionError("missing proxy authentication")
    host = match[1].lower()
    if not host.endswith((b".cursor.sh", b".cursor.com")):
        raise ValueError("only Cursor HTTPS destinations are allowed")
    return b"CONNECT " + host + b":443 HTTP/1.1\r\nHost: " + host + b":443\r\n\r\n"


async def pump(reader, writer):
    while chunk := await reader.read(65536):
        writer.write(chunk)
        await writer.drain()
    if writer.can_write_eof():
        writer.write_eof()


class Bridge:
    def __init__(self, path):
        self.path = path
        self.inode = private_socket(path)
        self.password = secrets.token_hex(24)
        self.auth = b"Basic " + base64.b64encode(("byok:" + self.password).encode())
        self.forwarded = 0

    def check_socket(self):
        if private_socket(self.path) != self.inode:
            raise ValueError("SSH forward changed")

    def check_listener(self):
        self.check_socket()
        # OpenSSH can leave the filesystem entry behind on disconnect.
        if not any(row.endswith(" " + str(self.path)) and row.split()[3] == "00010000"
                   for row in Path("/proc/net/unix").read_text().splitlines()):
            raise ValueError("SSH listener closed")

    async def handle(self, reader, writer):
        upstream = None
        try:
            async with asyncio.timeout(10):
                request = connect_request(await reader.readuntil(b"\r\n\r\n"), self.auth)
                self.check_socket()
                response, upstream = await asyncio.open_unix_connection(self.path)
                upstream.write(request)
                await upstream.drain()
                self.forwarded += 1
            # No overall timeout on an Agent stream.
            try:
                async with asyncio.TaskGroup() as tasks:
                    tasks.create_task(pump(reader, upstream))
                    tasks.create_task(pump(response, writer))
            except* OSError:
                pass  # A peer reset a live tunnel.
        except PermissionError:
            writer.write(b'HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm="BYOK"\r\n\r\n')
        except (ValueError, asyncio.LimitOverrunError):
            writer.write(b"HTTP/1.1 403 Forbidden\r\n\r\n")
        except (OSError, asyncio.IncompleteReadError):
            if upstream is None:
                writer.write(b"HTTP/1.1 502 Bad Gateway\r\n\r\n")
        finally:
            if upstream:
                upstream.close()
            writer.close()

    async def verify(self, port, ca):
        # Trust *only* the public BYOK CA here. A direct connection must fail.
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(cadata=ca)
        async with asyncio.timeout(12):
            reader, writer = await asyncio.open_connection(LOOPBACK, port)
            try:
                writer.write(b"CONNECT api2.cursor.sh:443 HTTP/1.1\r\nHost: api2.cursor.sh:443\r\n"
                             b"Proxy-Authorization: " + self.auth + b"\r\n\r\n")
                reply = await reader.readuntil(b"\r\n\r\n")
                if reply.split()[1:2] != [b"200"]:
                    raise ValueError("BYOK CONNECT failed")
                await writer.start_tls(context, server_hostname="api2.cursor.sh")
                writer.write(b"GET /__byok-api__/healthz HTTP/1.1\r\nHost: api2.cursor.sh\r\nConnection: close\r\n\r\n")
                await writer.drain()
                if (await reader.readline()).split()[1:2] != [b"204"]:
                    raise ValueError("BYOK health check did not return HTTP 204")
            finally:
                writer.close()


def install_id(value):
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", value):
        raise ValueError("unexpected Cursor installation ID")
    return value


def launch_plan(root):
    # Parse the deployment manifest as data. Do not execute it or copy a process environment.
    build, endpoint, *flags = (root / "daemon.version").read_text().split()
    runtime = install_id((root / "daemon.runtime").read_text().strip())
    binary = root / "daemon" / install_id(build) / "bin"
    version = json.loads((binary / "build-info.json").read_text())["cursorVersion"]
    if endpoint != "https://api2.cursor.sh" or not (re.fullmatch(r"3\.34\.\d+", version)
                                                   or version == "3.35.4"):
        raise ValueError("unsupported Agent Host deployment, expected Cursor 3.34.x or 3.35.4")
    expected = ("--turn-mode-read-only on --trusted-workspaces on "
                "--link-shared-payment-token-log-redaction --local-loop --updater --metrics "
                "--mcp-admin-allowlist on --mcp-admin-tool-limits on "
                "AGENT_HOST_DAEMON_HARNESS_CHANNEL=stable --remote --canvas-kit cursor-pages "
                "--http-compatibility http1.1").split()
    if version == "3.35.4":
        # This version records the signature policy alongside the updater flag.
        after_updater = expected.index("--updater") + 1
        expected[after_updater:after_updater] = ["--harness-signatures", "accept"]
    if flags != expected:
        raise ValueError("unsupported Agent Host flags, check HTTP/1.1 and workspace trust in Cursor")
    runtime_dir = root / "runtime" / runtime
    node = runtime_dir / "node"
    daemon = binary / "daemon.cjs"
    addon = runtime_dir / "modules/node_modules/@anysphere/file-service"
    sandbox = Path.home() / ".cursor/agent-host-sandbox/helpers" / build / "cursorsandbox"
    for path in (node, daemon, addon, sandbox):
        if not path.exists():
            raise ValueError(f"missing Cursor component: {path.name}")
    flags.remove("AGENT_HOST_DAEMON_HARNESS_CHANNEL=stable")
    flags.insert(flags.index("--link-shared-payment-token-log-redaction"), "--continue-restarted-task-children")
    args = [node, "--disable-sigusr1", daemon, "--listen", f"unix://{root}/daemon.sock",
            "--agents-dir", root, "--blobs-dir", root, "--no-surface-owns-background-wakeups",
            "--agent-links-dir", f"/tmp/molten-glass-{os.getuid()}/agents", "--native-cloud-subagents",
            *flags, "--codebase-snapshots-addon", addon, "--sandbox-helper", sandbox]
    env = dict(CURSOR_API_ENDPOINT=endpoint, AGENT_HOST_DAEMON_HOST_APP_VERSION=version,
               AGENT_HOST_DAEMON_HOST_APP_NAME="molten-glass", AGENT_HOST_DAEMON_GLASS_RENDERER="molten",
               AGENT_HOST_DAEMON_BUILD_IDENTITY=f"molten-glass-ssh:{build}:--remote:--trusted-workspaces:on",
               AGENT_HOST_DAEMON_HARNESS_CHANNEL="stable", AGENT_HOST_DAEMON_ERROR_REPORT_DETAIL="1")
    return args, env


def daemon_running(root):
    for name in ("daemon.pid", "daemon.json"):
        try:
            value = (root / name).read_text()
        except FileNotFoundError:
            continue
        pid = int(json.loads(value)["pid"] if name.endswith(".json") else value)
        if pid > 0 and Path(f"/proc/{pid}").exists():
            return True
    return any(line.endswith(" " + str(root / "daemon.sock"))
               for line in Path("/proc/net/unix").read_text().splitlines())


def child_env(settings, proxy, ca):
    env = {k: os.environ[k] for k in ("PATH", "HOME", "USER", "LOGNAME", "LANG", "SHELL",
                                      "XDG_RUNTIME_DIR", "TZ") if k in os.environ}
    return dict(env, **settings, HTTPS_PROXY=proxy, https_proxy=proxy,
                NO_PROXY="localhost,127.0.0.1,::1", NODE_EXTRA_CA_CERTS=str(ca))


async def check_node(node, env):
    # Verify the actual SSH runtime can load the CA and authenticate to the bridge.
    script = """
const https = require('node:https');
const agent = new https.Agent({proxyEnv: process.env});
const req = https.get('https://agentn.global.api5.cursor.sh/__byok-api__/healthz',
  {agent}, res => { res.resume(); process.exitCode = res.statusCode === 204 ? 0 : 1; });
req.on('error', () => { process.exitCode = 1; });
"""
    probe = await asyncio.create_subprocess_exec(node, "-e", script, env=env,
                                                stdin=asyncio.subprocess.DEVNULL,
                                                stderr=asyncio.subprocess.DEVNULL)
    try:
        if await asyncio.wait_for(probe.wait(), 12):
            raise ValueError("Cursor Node could not reach BYOK with HTTPS_PROXY and NODE_EXTRA_CA_CERTS")
    finally:
        if probe.returncode is None:
            probe.kill()
            await probe.wait()


async def wait_for_slot(root, bridge):
    if daemon_running(root):
        print("BYOK_WAITING")
        while daemon_running(root):
            await asyncio.sleep(0.5)
            bridge.check_listener()


async def run_agent(root, args, env, bridge):
    with (root / "byok.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if daemon_running(root):
            raise ValueError("existing Agent Host detected. Close remote windows and wait for it to exit. No process was stopped.")
        with (root / "byok-daemon.log").open("ab") as log:
            child = await asyncio.create_subprocess_exec(*args, cwd=root, env=env, stdin=asyncio.subprocess.DEVNULL,
                                                         stdout=log, stderr=log, start_new_session=True)
        pid_file = root / "daemon.pid"
        try:
            for _ in range(150):
                if child.returncode is not None:
                    raise ValueError("Agent Host startup failed, see byok-daemon.log")
                try:
                    record = json.loads((root / "daemon.json").read_text())
                    if record["pid"] == child.pid and (root / "daemon.sock").is_socket():
                        break
                except (FileNotFoundError, json.JSONDecodeError):
                    pass
                await asyncio.sleep(0.1)
            else:
                raise ValueError("Agent Host readiness timeout")
            # Publish only after Cursor itself acquired its storage lock and wrote its record.
            with tempfile.NamedTemporaryFile(dir=root, mode="w", delete=False) as temp:
                temp.write(str(child.pid))
            Path(temp.name).replace(pid_file)
            print("Agent Host ready. Connect the Cursor SSH window now. Keep this terminal open.")
            initial = last = bridge.forwarded
            while child.returncode is None:
                bridge.check_listener()
                if bridge.forwarded != last:
                    last = bridge.forwarded
                    print(f"Cursor HTTPS tunnels since startup: {last - initial}")
                await asyncio.sleep(2)
            if child.returncode:
                raise ValueError("Agent Host exited, see byok-daemon.log")
        finally:
            if child.returncode is None:
                with contextlib.suppress(ProcessLookupError):
                    child.terminate()
                try:
                    await asyncio.wait_for(child.wait(), 15)
                except TimeoutError:
                    with contextlib.suppress(ProcessLookupError):
                        child.kill()
                    await child.wait()
            with contextlib.suppress(FileNotFoundError):
                if pid_file.read_text().strip() == str(child.pid):
                    pid_file.unlink()


async def main(mode, path, ca):
    os.umask(0o077)
    task = asyncio.current_task()
    for sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
        asyncio.get_running_loop().add_signal_handler(sig, task.cancel)
    if mode == "managed":
        # The parent keeps stdin open for exactly the lifetime of the local proxy.
        loop = asyncio.get_running_loop()
        def disconnected():
            loop.remove_reader(0)
            task.cancel()
        loop.add_reader(0, disconnected)
    bridge = Bridge(path)
    try:
        async with await asyncio.start_server(bridge.handle, LOOPBACK, 0, limit=8192) as server:
            bridge.check_listener()
            port = server.sockets[0].getsockname()[1]
            await bridge.verify(port, ca)
            print("OK: SSH forward, BYOK TLS certificate and backend verified (HTTP 204).")
            args, settings = launch_plan(ROOT)
            if mode not in ("start", "check", "managed"):
                raise ValueError("unknown mode")
            with tempfile.TemporaryDirectory(prefix="byok-") as temp:
                cert = Path(temp) / "ca.crt"
                cert.write_text(ca)
                url = f"http://byok:{bridge.password}@{LOOPBACK}:{port}"
                env = child_env(settings, url, cert)
                previous = bridge.forwarded
                await check_node(args[0], env)
                if bridge.forwarded == previous:
                    raise ValueError("Node probe bypassed the SSH bridge")
                print("OK: Cursor Node reached BYOK through the SSH bridge (HTTP 204).")
                if mode == "check":
                    print("OK: deployment supported. Existing Agent Host:", daemon_running(ROOT))
                    return
                if mode == "managed":
                    await wait_for_slot(ROOT, bridge)
                await run_agent(ROOT, args, env, bridge)
    finally:
        if path.exists() and private_socket(path) == bridge.inode:
            path.unlink()


if __name__ == "__main__":
    try:
        asyncio.run(main(sys.argv[1], Path(sys.argv[2]), PUBLIC_CA))
    except asyncio.CancelledError:
        pass
    except (ValueError, KeyError, OSError, asyncio.IncompleteReadError) as error:
        sys.exit(f"BYOK: {type(error).__name__}: {error}")
