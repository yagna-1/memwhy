#!/usr/bin/env python3
"""Tests scripts/install.sh against a fake release on a local HTTP server.

Standard library only, Python 3.9 or newer. Run it from anywhere:

    python3 scripts/ci/test_install.py

The fake memwhy is a shell script that prints `memwhy 0.1.0`, so the test needs
neither a build nor the right CPU. The server mimics GitHub's layout, including
the redirect from /latest to /tag/vX.Y.Z.
"""

import hashlib
import http.server
import io
import os
import shutil
import stat
import subprocess
import tarfile
import tempfile
import threading
import unittest
from pathlib import Path

INSTALL = Path(__file__).resolve().parent.parent / "install.sh"
TAG = "v0.1.0"
FAKE_MEMWHY = b"#!/bin/sh\necho 'memwhy 0.1.0'\n"


def archive_bytes(target):
    name = f"memwhy-{TAG}-{target}"
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tar:
        info = tarfile.TarInfo(f"{name}/memwhy")
        info.size = len(FAKE_MEMWHY)
        info.mode = 0o755
        tar.addfile(info, io.BytesIO(FAKE_MEMWHY))
    return f"{name}.tar.gz", buf.getvalue()


class Release:
    """A directory laid out like GitHub's releases, served over HTTP."""

    def __init__(self, root):
        self.root = Path(root)
        self.requests = []
        self.files = {}
        for target in ("x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"):
            name, data = archive_bytes(target)
            self.files[f"/download/{TAG}/{name}"] = data
        self.write_sums()
        self.files[f"/tag/{TAG}"] = b"release page"

    def write_sums(self):
        lines = ""
        for path, data in sorted(self.files.items()):
            if path.endswith(".tar.gz"):
                lines += f"{hashlib.sha256(data).hexdigest()}  {os.path.basename(path)}\n"
        self.files[f"/download/{TAG}/SHA256SUMS"] = lines.encode()

    def handler(self):
        release = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def respond(self, head):
                release.requests.append(self.path)
                if self.path == "/latest":
                    self.send_response(302)
                    self.send_header("Location", f"/tag/{TAG}")
                    self.end_headers()
                    return
                data = release.files.get(self.path)
                if data is None:
                    self.send_response(404)
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                if not head:
                    self.wfile.write(data)

            def do_GET(self):
                self.respond(False)

            def do_HEAD(self):
                self.respond(True)

            def log_message(self, *args):
                pass

        return Handler


class InstallScript(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="memwhy-install-test."))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.release = Release(self.tmp)
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), self.release.handler())
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.dest = self.tmp / "bin"

    def run_script(self, *args, env=None, script=INSTALL):
        full_env = {
            "PATH": os.environ["PATH"],
            "HOME": str(self.tmp / "home"),
            "TMPDIR": str(self.tmp),
            "MEMWHY_BASE_URL": self.base,
        }
        full_env.update(env or {})
        return subprocess.run(
            ["sh", str(script), *args],
            env=full_env,
            capture_output=True,
            text=True,
            stdin=subprocess.DEVNULL,
            timeout=60,
        )

    def fake_uname(self, machine):
        """A PATH folder whose uname reports another CPU."""
        folder = self.tmp / "fake-path"
        folder.mkdir(exist_ok=True)
        real = shutil.which("uname")
        script = folder / "uname"
        script.write_text(f'#!/bin/sh\nif [ "$1" = -m ]; then echo {machine}; else exec {real} "$@"; fi\n')
        script.chmod(script.stat().st_mode | stat.S_IXUSR)
        return {"PATH": f"{folder}{os.pathsep}{os.environ['PATH']}"}

    def test_latest_goes_through_the_redirect(self):
        r = self.run_script("--dir", str(self.dest))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("/latest", self.release.requests)
        out = subprocess.run([str(self.dest / "memwhy"), "--version"], capture_output=True, text=True)
        self.assertEqual(out.stdout.strip(), "memwhy 0.1.0")
        self.assertTrue(os.access(self.dest / "memwhy", os.X_OK))

    def test_version_flag_with_and_without_v(self):
        for flag in ("0.1.0", "v0.1.0"):
            dest = self.tmp / f"bin-{flag}"
            r = self.run_script("--version", flag, "--dir", str(dest))
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertTrue((dest / "memwhy").exists())
            self.assertNotIn("/latest", self.release.requests)

    def test_install_dir_from_environment_and_default_home(self):
        r = self.run_script("--version", "0.1.0", env={"MEMWHY_INSTALL_DIR": str(self.dest)})
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertTrue((self.dest / "memwhy").exists())
        r = self.run_script("--version", "0.1.0")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertTrue((self.tmp / "home" / ".local" / "bin" / "memwhy").exists())

    def test_flag_beats_environment(self):
        other = self.tmp / "other"
        r = self.run_script("--version", "0.1.0", "--dir", str(self.dest), env={"MEMWHY_INSTALL_DIR": str(other)})
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertTrue((self.dest / "memwhy").exists())
        self.assertFalse(other.exists())

    def test_help_mentions_the_base_url_override(self):
        r = self.run_script("--help")
        self.assertEqual(r.returncode, 0)
        self.assertIn("MEMWHY_BASE_URL", r.stdout)
        self.assertIn("--version", r.stdout)
        self.assertIn("--dir", r.stdout)
        self.assertEqual(self.release.requests, [])

    def test_a_changed_archive_installs_nothing(self):
        path = f"/download/{TAG}/memwhy-{TAG}-x86_64-unknown-linux-musl.tar.gz"
        self.release.files[path] += b"tampered"
        r = self.run_script("--version", "0.1.0", "--dir", str(self.dest), env=self.fake_uname("x86_64"))
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("checksum mismatch", r.stderr)
        self.assertFalse(self.dest.exists())

    def test_a_sums_file_without_the_archive_installs_nothing(self):
        self.release.files[f"/download/{TAG}/SHA256SUMS"] = b"0" * 64 + b"  something-else.tar.gz\n"
        r = self.run_script("--version", "0.1.0", "--dir", str(self.dest), env=self.fake_uname("x86_64"))
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("no entry", r.stderr)
        self.assertFalse(self.dest.exists())

    def test_unknown_version_names_the_url(self):
        r = self.run_script("--version", "9.9.9", "--dir", str(self.dest))
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("9.9.9", r.stderr)
        self.assertFalse(self.dest.exists())

    def test_bad_arguments(self):
        for args in (["--version", "../../x"], ["--version", "1.2"], ["--bogus"], ["--dir"], ["--version"]):
            r = self.run_script(*args)
            self.assertNotEqual(r.returncode, 0, args)
            self.assertIn("error:", r.stderr, args)
        self.assertEqual(self.release.requests, [])

    def test_cpu_names(self):
        r = self.run_script("--version", "0.1.0", "--dir", str(self.dest), env=self.fake_uname("armv7l"))
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("armv7l", r.stderr)
        self.assertEqual(self.release.requests, [])
        for machine, target in (("arm64", "aarch64"), ("amd64", "x86_64"), ("aarch64", "aarch64")):
            self.release.requests.clear()
            r = self.run_script("--version", "0.1.0", "--dir", str(self.dest), env=self.fake_uname(machine))
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertTrue(any(target in p for p in self.release.requests), self.release.requests)

    def test_unwritable_folder_is_reported_and_sudo_is_not_used(self):
        if os.geteuid() == 0:
            self.skipTest("root can write anywhere")
        locked = self.tmp / "locked"
        locked.mkdir()
        locked.chmod(0o555)
        self.addCleanup(locked.chmod, 0o755)
        r = self.run_script("--version", "0.1.0", "--dir", str(locked / "sub"))
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("sudo", r.stderr)

    def test_a_truncated_script_runs_nothing(self):
        # main is the last line, so any prefix either fails to parse or only
        # defines functions. Cut at every line, and inside every line.
        text = INSTALL.read_text()
        cuts = set()
        offset = 0
        for line in text.splitlines(keepends=True):
            cuts.add(offset)
            cuts.add(offset + len(line) // 2)
            offset += len(line)
        self.assertGreater(len(cuts), 100)
        for cut in sorted(cuts):
            if cut >= len(text.rstrip("\n")):
                continue
            partial = self.tmp / "partial.sh"
            partial.write_text(text[:cut])
            self.run_script("--version", "0.1.0", "--dir", str(self.dest), script=partial)
            self.assertFalse(self.dest.exists(), f"installed after a cut at byte {cut}")
            self.assertEqual(self.release.requests, [], f"touched the network after a cut at byte {cut}")

    def test_main_is_the_last_line(self):
        last = INSTALL.read_text().rstrip("\n").splitlines()[-1]
        self.assertEqual(last, 'main "$@" --end-of-script')


if __name__ == "__main__":
    unittest.main(verbosity=2)
