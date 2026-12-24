"""Tests for with-memory-cap.sh: the command always runs, and its status survives.

A temporary directory stands in for the cgroup and a stub for sudo, so these
tests cover the script's logic. That the kernel enforces the cap is measured on
the runners, not here.
"""

import os
import subprocess
import tempfile
import unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "with-memory-cap.sh")


class WithMemoryCapTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.cgroup = os.path.join(self.tmp.name, "cap")
        stubs = os.path.join(self.tmp.name, "bin")
        os.mkdir(stubs)
        sudo = os.path.join(stubs, "sudo")
        with open(sudo, "w") as f:
            f.write('#!/bin/sh\n[ "$1" = -n ] && shift\nexec "$@"\n')
        os.chmod(sudo, 0o755)
        self.env = {
            **os.environ,
            "PATH": stubs + os.pathsep + os.environ["PATH"],
            "MEMORY_CAP_CGROUP": self.cgroup,
        }
        self.env.pop("MEMORY_CAP", None)

    def run_script(self, *command, **env):
        return subprocess.run(
            ["bash", SCRIPT, *command],
            capture_output=True,
            text=True,
            timeout=30,
            env={**self.env, **env},
        )

    def read(self, name):
        with open(os.path.join(self.cgroup, name)) as f:
            return f.read().strip()

    def test_the_command_runs_in_the_capped_group(self):
        result = self.run_script("sh", "-c", "echo $PPID", MEMORY_CAP="3G")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.read("memory.max"), "3G")
        self.assertEqual(result.stdout.strip(), self.read("cgroup.procs"))

    def test_the_status_of_the_command_is_kept(self):
        self.assertEqual(self.run_script("sh", "-c", "exit 7").returncode, 7)

    def test_a_kill_by_the_cap_is_named(self):
        os.mkdir(self.cgroup)
        with open(os.path.join(self.cgroup, "memory.events"), "w") as f:
            f.write("oom 2\noom_kill 1\n")
        result = self.run_script("sh", "-c", "exit 101")
        self.assertEqual(result.returncode, 101)
        self.assertIn("::error::the build outgrew its memory cap (12G)", result.stderr)

    def test_without_a_cap_the_command_still_runs_and_keeps_its_status(self):
        missing = os.path.join(self.tmp.name, "no", "such", "root")
        result = self.run_script("sh", "-c", "echo ran; exit 7", MEMORY_CAP_CGROUP=missing)
        self.assertEqual(result.returncode, 7)
        self.assertIn("::warning::could not cap", result.stderr)
        self.assertEqual(result.stdout, "ran\n")

    def test_no_command_is_an_error(self):
        self.assertEqual(self.run_script().returncode, 2)


if __name__ == "__main__":
    unittest.main()
