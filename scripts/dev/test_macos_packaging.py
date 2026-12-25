"""The macOS package's scripts, run against stand-ins for the macOS tools.

Neither script can run for real anywhere but a Mac, and nothing ran them at
all: the postinstall wrote into the console user's home as root, following a
symlink left at the plist's name and creating `~/.config` root-owned, and that
was found by reading. What is checked here is the part that does not need a
Mac -- who writes what, and that a write replaces rather than follows.
"""

import os
import shutil
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MACOS = ROOT / "packaging" / "macos"


def stub(directory: Path, name: str, body: str) -> None:
    path = directory / name
    path.write_text("#!/bin/sh\n" + body)
    path.chmod(path.stat().st_mode | stat.S_IEXEC)


class Postinstall(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.home = self.tmp / "home"
        self.home.mkdir()
        self.log = self.tmp / "calls"
        stub(self.bin, "stat", 'echo alice\n')
        stub(self.bin, "dscl", f'echo "NFSHomeDirectory: {self.home}"\n')
        stub(self.bin, "id", 'echo 501\n')
        stub(self.bin, "launchctl", f'echo "launchctl $*" >> "{self.log}"\n')
        stub(self.bin, "su", f'echo "su $*" >> "{self.log}"\n')
        stub(self.bin, "sudo", f'echo "sudo $*" >> "{self.log}"\nexit ${{SUDO_EXIT:-0}}\n')

    def run_script(self, **env):
        return subprocess.run(
            ["/bin/sh", str(MACOS / "scripts" / "postinstall")],
            env={"PATH": f"{self.bin}:/usr/bin:/bin", **env},
            capture_output=True, text=True, check=False,
        )

    def test_the_home_directory_is_written_by_its_owner(self):
        done = self.run_script()
        self.assertEqual(done.returncode, 0, done.stderr)
        calls = self.log.read_text().splitlines()
        self.assertEqual(
            calls[0],
            "sudo -H -u alice /bin/sh /usr/local/share/kompressor/install-agent.sh --no-load",
        )
        # Root itself created nothing under the home: not ~/.config, not the plist.
        self.assertEqual(list(self.home.iterdir()), [])
        self.assertTrue(any(c.startswith("launchctl bootstrap gui/501 ") for c in calls))

    def test_a_failed_user_step_loads_nothing(self):
        done = self.run_script(SUDO_EXIT="1")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("install-agent.sh as yourself", done.stdout)
        self.assertNotIn("launchctl", self.log.read_text())


@unittest.skipIf(os.geteuid() == 0, "the script refuses to run as root")
class InstallAgent(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.home = self.tmp / "home"
        self.home.mkdir()
        self.share = self.tmp / "share"
        self.share.mkdir()
        shutil.copy(MACOS / "config.toml.in", self.share / "config.toml.in")
        shutil.copy(MACOS / "com.kompressor.proxy.plist", self.share / "com.kompressor.proxy.plist.in")
        self.log = self.tmp / "calls"
        stub(self.bin, "launchctl", f'echo "launchctl $*" >> "{self.log}"\n')
        self.plist = self.home / "Library" / "LaunchAgents" / "com.kompressor.proxy.plist"
        self.conf = self.home / ".config" / "kompressor" / "config.toml"

    def run_script(self, *args):
        return subprocess.run(
            ["/bin/sh", str(MACOS / "install-agent.sh"), *args],
            env={"PATH": f"{self.bin}:/usr/bin:/bin", "HOME": str(self.home),
                 "KOMPRESSOR_SHARE": str(self.share)},
            capture_output=True, text=True, check=False,
        )

    def test_no_load_writes_the_files_and_leaves_launchd_alone(self):
        done = self.run_script("--no-load")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertFalse(self.log.exists())
        self.assertEqual(stat.S_IMODE(self.conf.stat().st_mode), 0o600)
        plist = self.plist.read_text()
        self.assertIn(str(self.conf), plist)
        self.assertNotIn("@CONFIG@", plist)
        self.assertNotIn("@STATE@", self.conf.read_text())

    def test_a_symlink_at_the_plist_is_replaced_not_written_through(self):
        victim = self.tmp / "victim"
        victim.write_text("not ours\n")
        self.plist.parent.mkdir(parents=True)
        self.plist.symlink_to(victim)
        done = self.run_script("--no-load")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(victim.read_text(), "not ours\n")
        self.assertFalse(self.plist.is_symlink())

    def test_an_existing_config_survives_a_reinstall(self):
        self.conf.parent.mkdir(parents=True)
        self.conf.write_text("# mine\n")
        self.assertEqual(self.run_script("--no-load").returncode, 0)
        self.assertEqual(self.conf.read_text(), "# mine\n")

    def test_by_hand_it_loads_the_agent(self):
        done = self.run_script()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("launchctl bootstrap gui/", self.log.read_text())


if __name__ == "__main__":
    unittest.main()
