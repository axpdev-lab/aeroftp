"""Tests for ci-resource-guard.sh: the kill report must say what happened."""

import os
import subprocess
import tempfile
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


if __name__ == "__main__":
    unittest.main()
