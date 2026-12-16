import asyncio
import os
from pathlib import Path
import socket
import sys
import tempfile
import unittest
from unittest.mock import patch

import agent


class BridgeTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.path = self.root / "ssh.sock"

    def test_socket_permissions(self):
        with socket.socket(socket.AF_UNIX) as sock:
            sock.bind(str(self.path))
            self.path.chmod(0o660)
            with self.assertRaises(ValueError):
                agent.Bridge(self.path)
            self.path.chmod(0o600)
            with self.assertRaises(ValueError):
                agent.Bridge(self.path).check_listener()

    def test_reject_unexpected_destinations_and_credentials(self):
        for request in (b"CONNECT api2.cursor.sh.evil:443 HTTP/1.1",
                        b"CONNECT localhost:443 HTTP/1.1",
                        b"CONNECT api2.cursor.sh:22 HTTP/1.1",
                        b"POST / HTTP/1.1"):
            with self.assertRaises(ValueError):
                agent.connect_request(request + b"\r\nProxy-Authorization: header\r\n\r\n", b"header")
        with self.assertRaises(PermissionError):
            agent.connect_request(b"CONNECT api2.cursor.sh:443 HTTP/1.1\r\n\r\n", b"header")

    def test_environment(self):
        with patch.dict(os.environ, {"API_KEY": "secret", "https_proxy": "old", "NODE_OPTIONS": "old"}):
            env = agent.child_env({}, "proxy", "cert")
            self.assertEqual(env["https_proxy"], "proxy")
            self.assertEqual(env["HTTPS_PROXY"], "proxy")
            self.assertEqual(env["NODE_EXTRA_CA_CERTS"], "cert")
            self.assertNotIn("NODE_OPTIONS", env)
            self.assertNotIn("API_KEY", env)
            self.assertEqual(os.environ["https_proxy"], "old")

    def test_manifest_validation(self):
        for name in ("../node", "abc/def", "--require", "foo;touch"):
            with self.assertRaises(ValueError):
                agent.install_id(name)

    async def test_wait_for_previous_session(self):
        pid = self.root / "daemon.pid"
        pid.write_text(str(os.getpid()))
        with socket.socket(socket.AF_UNIX) as sock:
            sock.bind(str(self.path))
            sock.listen()
            self.path.chmod(0o600)
            task = asyncio.create_task(agent.wait_for_slot(self.root, agent.Bridge(self.path)))
            await asyncio.sleep(0.1)
            self.assertFalse(task.done())
            self.assertEqual(pid.read_text(), str(os.getpid()))
            pid.unlink()
            await asyncio.wait_for(task, 4)

    async def test_connected_daemon_untouched(self):
        pid_file = self.root / "daemon.pid"
        pid_file.write_text(str(os.getpid()))
        with self.assertRaisesRegex(ValueError, "existing Agent Host"):
            await agent.run_agent(self.root, ["must-not-launch"], {}, None)
        self.assertEqual(pid_file.read_text(), str(os.getpid()))

    async def test_streaming(self):
        captured = []
        async def echo(reader, writer):
            captured.append(await reader.readuntil(b"\r\n\r\n"))
            writer.write(b"HTTP/1.1 200 OK\r\n\r\n")
            await agent.pump(reader, writer)
            writer.close()

        async with await asyncio.start_unix_server(echo, self.path):
            self.path.chmod(0o600)
            bridge = agent.Bridge(self.path)
            bridge.check_listener()
            async with await asyncio.start_server(bridge.handle, agent.LOOPBACK, 0) as server:
                port = server.sockets[0].getsockname()[1]
                async with asyncio.timeout(5):
                    reader, writer = await asyncio.open_connection(agent.LOOPBACK, port)
                    writer.write(b"CONNECT api2.cursor.sh:443 HTTP/1.1\r\nProxy-Authorization: "
                                 + bridge.auth + b"\r\nX-Sensitive: remove\r\n\r\n")
                    self.assertIn(b"200", await reader.readuntil(b"\r\n\r\n"))
                    for data in (b"hello", os.urandom(131072), b"done"):
                        writer.write(data)
                        self.assertEqual(await reader.readexactly(len(data)), data)
                    writer.close()
                    await writer.wait_closed()
        self.assertEqual(captured, [b"CONNECT api2.cursor.sh:443 HTTP/1.1\r\nHost: api2.cursor.sh:443\r\n\r\n"])

    async def test_managed_child_cleanup(self):
        with socket.socket(socket.AF_UNIX) as sock:
            sock.bind(str(self.path))
            sock.listen()
            self.path.chmod(0o600)
            bridge = agent.Bridge(self.path)
            script = """import os, socket, json, time
s = socket.socket(socket.AF_UNIX)
s.bind("daemon.sock")
open("daemon.json","w").write(json.dumps({"pid":os.getpid()}))
time.sleep(10)
"""
            task = asyncio.create_task(agent.run_agent(self.root, [sys.executable, "-c", script], {}, bridge))
            async with asyncio.timeout(4):
                while not (self.root / "daemon.sock").exists():
                    await asyncio.sleep(0.01)
                await asyncio.sleep(0.15)
                sock.close()
                with self.assertRaisesRegex(ValueError, "listener closed"):
                    await task
        self.assertFalse((self.root / "daemon.pid").exists())


if __name__ == "__main__":
    unittest.main()
