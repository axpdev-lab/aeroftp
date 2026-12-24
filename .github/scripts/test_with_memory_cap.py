"""Tests for with-memory-cap.sh: the command always runs, and its status survives.

A temporary directory stands in for the cgroup and a stub for sudo, so these
tests cover the script's logic. That the kernel enforces the cap is measured on
the runners, not here.
"""

import os
import shutil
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
            f.write('#!/bin/sh\n[ "$1" = -n ] && shift\nPATH=/usr/bin:/bin\nexec "$@"\n')
        os.chmod(sudo, 0o755)
        self.env = {
            **os.environ,
            # Only sudo can be found by name: a program started by the script
            # itself, under the cap, would fail and lose the counters.
            "PATH": stubs,
            "MEMORY_CAP_CGROUP": self.cgroup,
        }
        self.env.pop("MEMORY_CAP", None)

    def run_script(self, *command, **env):
        return subprocess.run(
            [shutil.which("bash"), SCRIPT, *command],
            capture_output=True,
            text=True,
            timeout=30,
            env={**self.env, **env},
        )

    def read(self, name):
        with open(os.path.join(self.cgroup, name)) as f:
            return f.read().strip()

    def test_the_command_runs_in_the_capped_group(self):
        result = self.run_script("/bin/sh", "-c", "echo $PPID", MEMORY_CAP="3G")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.read("memory.max"), "3G")
        self.assertEqual(result.stdout.strip(), self.read("cgroup.procs"))

    def test_the_status_of_the_command_is_kept(self):
        self.assertEqual(self.run_script("/bin/sh", "-c", "exit 7").returncode, 7)

    def write_counters(self, **counters):
        os.mkdir(self.cgroup)
        for name, text in counters.items():
            with open(os.path.join(self.cgroup, "memory." + name.replace("_", ".")), "w") as f:
                f.write(text)

    def test_the_counters_are_printed_and_a_kill_by_the_cap_is_named(self):
        self.write_counters(
            peak="12884901888\n",
            swap_peak="7446003712\n",
            events="low 0\nhigh 0\nmax 29929\noom 2\noom_kill 1\noom_group_kill 0\n",
        )
        result = self.run_script("/bin/sh", "-c", "exit 101")
        self.assertEqual(result.returncode, 101)
        self.assertEqual(result.stderr.splitlines(), [
            "CAP memory.max=12G",
            "CAP peak=12288MB swap_peak=7101MB oom_kill=1 exit=101",
            "::error::the build outgrew its memory cap (12G) plus the swap,"
            " and the kernel killed 1 of its processes",
        ])

    def test_a_build_the_kernel_did_not_touch_gets_no_error(self):
        self.write_counters(peak="1048576\n", swap_peak="0\n", events="oom 0\noom_kill 0\n")
        result = self.run_script("/bin/sh", "-c", "exit 0")
        self.assertEqual(result.returncode, 0)
        self.assertEqual(
            result.stderr.splitlines(),
            ["CAP memory.max=12G", "CAP peak=1MB swap_peak=0MB oom_kill=0 exit=0"],
        )

    def test_counters_the_kernel_does_not_have_are_reported_as_unknown(self):
        result = self.run_script("/bin/sh", "-c", "exit 0")
        self.assertEqual(result.returncode, 0)
        self.assertEqual(
            result.stderr.splitlines(),
            ["CAP memory.max=12G", "CAP peak=?MB swap_peak=?MB oom_kill=? exit=0"],
        )

    def test_without_a_cap_the_command_still_runs_and_keeps_its_status(self):
        missing = os.path.join(self.tmp.name, "no", "such", "root")
        result = self.run_script("/bin/sh", "-c", "echo ran; exit 7", MEMORY_CAP_CGROUP=missing)
        self.assertEqual(result.returncode, 7)
        self.assertIn("::warning::could not cap", result.stderr)
        self.assertEqual(result.stdout, "ran\n")

    def test_no_command_is_an_error(self):
        self.assertEqual(self.run_script().returncode, 2)


if __name__ == "__main__":
    unittest.main()
