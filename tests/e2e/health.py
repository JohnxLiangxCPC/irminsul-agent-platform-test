"""Exercise the unconfigured API on Linux with no inherited application settings."""

import os
import select
import signal
import subprocess
import tempfile
import unittest
from http.client import HTTPConnection
from pathlib import Path


class Health(unittest.TestCase):
    def test_probes_and_shutdown(self):
        for sig in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(signal=sig.name), tempfile.TemporaryDirectory() as temp:
                self.check_server(Path(temp), sig)

    def check_server(self, tmp, sig):
        trace = tmp / "network"
        binary = Path("target/debug/api").resolve(strict=True)
        # Capture the server PID rather than signalling strace. exec preserves it.
        command = [
            "strace", "-f", "-o", str(trace), "-e", "trace=socket,bind,connect",
            "sh", "-c", 'echo $$ > pid && exec "$@"', "sh",
            str(binary), "serve", "--bind", "127.0.0.1:0",
        ]
        with subprocess.Popen(
            command, cwd=tmp, env={"PATH": os.defpath}, start_new_session=True,
            stdout=subprocess.PIPE, text=True,
        ) as process:
            try:
                self.assertTrue(select.select([process.stdout], [], [], 10)[0], "startup timed out")
                line = process.stdout.readline().strip()
                self.assertRegex(line, r"^Listening on 127\.0\.0\.1:[1-9][0-9]*$")
                port = int(line.rsplit(":", 1)[1])
                client = HTTPConnection("127.0.0.1", port, timeout=3)
                try:
                    for path, expected in [("/livez", 200), ("/readyz", 503), ("/missing", 404)]:
                        client.request("GET", path)
                        response = client.getresponse()
                        self.assertEqual(response.status, expected, path)
                        response.read()
                    # Leave the keep-alive connection open during shutdown.
                    os.kill(int((tmp / "pid").read_text()), sig)
                    self.assertEqual(process.wait(timeout=5), 0)
                finally:
                    client.close()
            finally:
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGKILL)

        calls = trace.read_text()
        # Only the listening socket may be created. This also rules out UDP
        # traffic that could otherwise be sent without a connect syscall.
        self.assertEqual(calls.count("socket("), 1, calls)
        self.assertIn("socket(AF_INET, SOCK_STREAM", calls)
        self.assertIn("bind(", calls)
        self.assertNotIn("connect(", calls)


if __name__ == "__main__":
    unittest.main(verbosity=2)
