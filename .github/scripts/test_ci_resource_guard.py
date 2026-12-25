"""Tests for ci-resource-guard.sh: the kill report must say what happened."""

import os
import subprocess
import tempfile
import time
import unittest

GUARD = os.path.join(os.path.dirname(os.path.abspath(__file__)), "ci-resource-guard.sh")


def signal_victim(pid):
    return subprocess.run(
        ["bash", "-c", 'source "$1" && signal_victim "$2"', "bash", GUARD, str(pid)],
        capture_output=True,
        text=True,
        timeout=30,
    )


class SignalVictimTest(unittest.TestCase):
    def test_a_live_process_is_killed_and_reported_as_killed(self):
        victim = subprocess.Popen(["sleep", "300"])
        try:
            result = signal_victim(victim.pid)
            self.assertEqual(victim.wait(timeout=10), -9)
        finally:
            if victim.poll() is None:
                victim.kill()
                victim.wait()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"::error::GUARD sent SIGKILL to pid {victim.pid} (sleep 300", result.stdout)
        self.assertNotIn("could not signal", result.stdout)

    def test_an_exited_process_is_not_reported_as_killed(self):
        gone = subprocess.Popen(["true"])
        gone.wait(timeout=10)
        result = signal_victim(gone.pid)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"::warning::GUARD could not signal pid {gone.pid}", result.stdout)
        self.assertNotIn("sent SIGKILL", result.stdout)

    def test_sourcing_the_guard_does_not_start_the_loop(self):
        result = subprocess.run(
            ["bash", "-c", 'source "$1" && echo sourced', "bash", GUARD],
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "sourced")


class UnderFloorTest(unittest.TestCase):
    def under_floor(self, avail, swapfree, capped, ram_floor="1000"):
        with tempfile.TemporaryDirectory() as cgroup:
            with open(os.path.join(cgroup, "cgroup.procs"), "w") as f:
                f.write("4242\n" if capped else "")
            env = {**os.environ, "MEMORY_CAP_CGROUP": cgroup, "GUARD_RAM_FLOOR_MB": ram_floor}
            env.pop("GUARD_FLOOR_MB", None)
            result = subprocess.run(
                ["bash", "-c", 'source "$1" && under_floor "$2" "$3"', "bash", GUARD, str(avail), str(swapfree)],
                capture_output=True,
                text=True,
                timeout=10,
                env=env,
            )
            self.assertEqual(result.stderr, "")
            return result.returncode == 0

    def test_memory_and_swap_together_under_the_floor(self):
        self.assertTrue(self.under_floor(600, 500, capped=False))

    def test_low_memory_with_free_swap_counts_only_under_the_cap(self):
        self.assertTrue(self.under_floor(600, 10000, capped=True))
        self.assertFalse(self.under_floor(600, 10000, capped=False))

    def test_the_memory_floor_is_off_unless_asked_for(self):
        self.assertFalse(self.under_floor(600, 10000, capped=True, ram_floor="0"))

    def test_a_healthy_machine(self):
        self.assertFalse(self.under_floor(2963, 1364, capped=True))


# Stands in for ps, so that the guard sees only this test's own processes.
# The second call is the one that chooses the victim: the group can be emptied
# there, as when the build ends between the choice and the signal.
PS_STUB = """#!/bin/bash
cat "$PS_LIST"
if [[ "$*" == *comm=* && -n "${EMPTY_GROUP:-}" ]]; then : > "$MEMORY_CAP_CGROUP/cgroup.procs"; fi
"""


class VictimScopeTest(unittest.TestCase):
    """The larger process is outside the cap, the smaller one inside."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = tmp.name
        self.larger = self.start_process()
        self.capped = self.start_process()
        stub = os.path.join(self.root, "ps")
        with open(stub, "w") as f:
            f.write(PS_STUB)
        os.chmod(stub, 0o755)

    def start_process(self, command=("sleep", "300"), **options):
        process = subprocess.Popen(command, **options)
        self.addCleanup(process.wait)
        self.addCleanup(process.kill)
        return process

    @staticmethod
    def name_and_args(process):
        """What the real ps shows for a process, once its script has started."""
        while True:
            shown = subprocess.check_output(["ps", "-o", "comm=,args=", "-p", str(process.pid)], text=True)
            if shown.startswith("bash"):
                return shown.strip()
            time.sleep(0.05)

    def act(self, avail, swapfree, group, names=("sleep", "rustc"), **extra_env):
        with open(os.path.join(self.root, "cgroup.procs"), "w") as f:
            f.write("".join(f"{pid}\n" for pid in group))
        with open(os.path.join(self.root, "list"), "w") as f:
            for process, name in zip((self.larger, self.capped), names):
                f.write(f"{process.pid} {name or self.name_and_args(process)}\n")
        env = {
            **os.environ,
            "PATH": f"{self.root}:{os.environ['PATH']}",
            "PS_LIST": os.path.join(self.root, "list"),
            "MEMORY_CAP_CGROUP": self.root,
            "GUARD_RAM_FLOOR_MB": "1000",
            **extra_env,
        }
        env.pop("GUARD_FLOOR_MB", None)
        result = subprocess.run(
            ["bash", "-c", 'source "$1" && act_on_floor "$2" "$3"', "bash", GUARD, str(avail), str(swapfree)],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        self.assertEqual(result.stderr, "")
        return result.stdout

    def killed(self, process):
        try:
            return process.wait(timeout=0.5) == -9
        except subprocess.TimeoutExpired:
            return False

    def test_low_memory_alone_kills_the_capped_process_not_the_larger_one(self):
        self.act(600, 10000, [self.capped.pid])
        self.assertTrue(self.killed(self.capped))
        self.assertFalse(self.killed(self.larger))

    def test_memory_and_swap_together_still_kill_the_largest_process(self):
        self.act(600, 500, [self.capped.pid])
        self.assertTrue(self.killed(self.larger))
        self.assertFalse(self.killed(self.capped))

    def test_the_runner_is_never_the_victim(self):
        self.act(600, 500, [], names=("Runner.Worker", "rustc"))
        self.assertTrue(self.killed(self.capped))
        self.assertFalse(self.killed(self.larger))

    def test_a_group_that_emptied_before_the_choice_gets_no_signal(self):
        out = self.act(600, 10000, [])
        self.assertIn("GUARD no process to signal", out)
        self.assertFalse(self.killed(self.larger) or self.killed(self.capped))

    def test_a_group_that_emptied_after_the_choice_gets_no_signal(self):
        out = self.act(600, 10000, [self.capped.pid], EMPTY_GROUP="1")
        self.assertIn(f"pid {self.capped.pid} is no longer under the cap", out)
        self.assertFalse(self.killed(self.larger) or self.killed(self.capped))

    def test_the_cap_script_alone_in_the_group_gets_no_signal(self):
        # A script with the real one's name and first line, still running after
        # its build: ps must be the one to say how such a process looks.
        script = os.path.join(self.root, "with-memory-cap.sh")
        with open(os.path.join(os.path.dirname(GUARD), "with-memory-cap.sh")) as f:
            first_line = f.readline()
        with open(script, "w") as f:
            f.write(first_line + "read -r _\n")
        os.chmod(script, 0o755)
        self.capped = self.start_process([script, "cargo", "test"], stdin=subprocess.PIPE)
        self.addCleanup(self.capped.stdin.close)
        out = self.act(600, 10000, [self.capped.pid], names=("sleep", None))
        self.assertIn("GUARD no process to signal", out)
        self.assertFalse(self.killed(self.larger) or self.killed(self.capped))


if __name__ == "__main__":
    unittest.main()
