#!/usr/bin/env python3
"""Exercise the apt-install action: finish with unchanged archives (sudo is a
local, unprivileged double), and start with a hostile cache prefix."""
import hashlib
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
import unittest

ACTION_DIR = Path(__file__).resolve().parents[1] / "actions/apt-install"
SCRIPT = ACTION_DIR / "apt-install.sh"


class CachePromotion(unittest.TestCase):
    def finish(self, complete):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            archives = root / "archives"
            archives.mkdir()
            (archives / "package.deb").write_bytes(b"test")
            fake_bin = root / "bin"
            fake_bin.mkdir()
            sudo = fake_bin / "sudo"
            sudo.write_text('#!/bin/sh\nexec "$@"\n')
            sudo.chmod(0o755)
            fingerprint = hashlib.sha256(b"./package.deb 4\n").hexdigest()[:16]
            (root / "apt-install.state").write_text(
                f"before={fingerprint}\n" + ("result=complete\n" if complete else "")
            )
            output = root / "output"
            env = dict(os.environ, APT_ARCHIVES=str(archives), RUNNER_TEMP=str(root),
                       GITHUB_OUTPUT=str(output), PATH=str(fake_bin) + os.pathsep + os.environ["PATH"])
            subprocess.run(["bash", str(SCRIPT), "finish"], env=env, check=True)
            return dict(line.split("=", 1) for line in output.read_text().splitlines())

    def test_unchanged_success_is_save_worthy(self):
        result = self.finish(True)
        self.assertEqual(result["kind"], "complete")
        self.assertEqual(result["changed"], "true")

    def test_unchanged_partial_stays_unsaved(self):
        result = self.finish(False)
        self.assertEqual(result["kind"], "partial")
        self.assertEqual(result["changed"], "false")


def start_step():
    """The `start` step of action.yml, as text (no YAML parser on every runner)."""
    text = (ACTION_DIR / "action.yml").read_text()
    match = re.search(r"\n\s+id: start\n(.*?)(?=\n\s*\n|\n\s+- name:|\Z)", text, re.S)
    assert match, "action.yml has no step with id: start"
    return match.group(1)


def install_step(text=None):
    """The `Install apt packages` step of action.yml, as text.

    Stops at the next step at the same indentation, with or without a blank
    separator, while preserving blank lines inside the `run: |` block.
    """
    if text is None:
        text = (ACTION_DIR / "action.yml").read_text()
    lines = text.splitlines()
    start = None
    indent = None
    for idx, line in enumerate(lines):
        match = re.match(r"^([ ]*)- name: Install apt packages[ ]*$", line)
        if match:
            start = idx
            indent = len(match.group(1))
            break
    assert start is not None, "action.yml has no Install apt packages step"
    next_step = " " * indent + "- "
    collected = []
    idx = start + 1
    while idx < len(lines):
        line = lines[idx]
        if line.startswith(next_step):
            break
        if not line.strip():
            nxt = idx + 1
            while nxt < len(lines) and not lines[nxt].strip():
                nxt += 1
            if nxt >= len(lines):
                break
            following = lines[nxt]
            if following.startswith(next_step):
                break
            if len(following) - len(following.lstrip(" ")) <= indent:
                break
            collected.append(line)
            idx += 1
            continue
        if len(line) - len(line.lstrip(" ")) <= indent:
            break
        collected.append(line)
        idx += 1
    return "\n".join(collected) + ("\n" if collected else "")


def action_input(name):
    """One named input block of action.yml, never the following input."""
    text = (ACTION_DIR / "action.yml").read_text()
    match = re.search(rf"^  {re.escape(name)}:\n(.*?)(?=^  [a-z][a-z-]*:\n|^runs:\n)", text, re.M | re.S)
    assert match, f"action.yml has no input named {name}"
    return match.group(1)


class CachePrefixInput(unittest.TestCase):
    """`inputs.cache-prefix` reaches the shell as data, never as script text."""

    def test_input_goes_through_env_not_the_script_body(self):
        step = start_step()
        self.assertIn("CACHE_PREFIX: ${{ inputs.cache-prefix }}", step)
        run = re.search(r"^\s*run: (.*)$", step, re.M).group(1)
        self.assertNotIn("${{", run)

    def run_start(self, prefix):
        step = start_step()
        run = re.search(r"^\s*run: '(.*)'$", step, re.M).group(1).replace("''", "'")
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            output = root / "output"
            output.touch()
            env = dict(os.environ, GITHUB_ACTION_PATH=str(ACTION_DIR), RUNNER_TEMP=str(root),
                       GITHUB_OUTPUT=str(output), CACHE_PREFIX=prefix,
                       ImageOS="ubuntu24", RUNNER_ARCH="X64")
            done = subprocess.run(["bash", "-c", run], env=env, cwd=root,
                                  capture_output=True, text=True)
            canaries = sorted(p.name for p in root.iterdir() if p.name.startswith("CANARY"))
            return done.returncode, output.read_text(), canaries

    def test_quotes_and_substitutions_stay_literal(self):
        for prefix in ['x"; touch CANARY1; echo "', "$(touch CANARY2)", "`touch CANARY3`",
                       "it's", "${HOME}"]:
            with self.subTest(prefix=prefix):
                code, output, canaries = self.run_start(prefix)
                self.assertEqual(code, 0)
                self.assertEqual(canaries, [])
                self.assertEqual(output, f"prefix={prefix}-ubuntu24-X64-\n")

    def test_newline_is_rejected_before_any_output(self):
        for prefix in ["apt\nkind=complete", "apt\rkind=complete"]:
            with self.subTest(prefix=prefix):
                code, output, _ = self.run_start(prefix)
                self.assertNotEqual(code, 0)
                self.assertEqual(output, "")


class OnlyUpgradeInput(unittest.TestCase):
    def test_default_preserves_existing_callers(self):
        self.assertIn("default: 'false'", action_input("only-upgrade"))

    def test_opt_in_adds_only_upgrade_and_no_remove(self):
        step = install_step()
        self.assertIn("APT_ONLY_UPGRADE: ${{ inputs.only-upgrade }}", step)
        self.assertIn('if [ "$APT_ONLY_UPGRADE" = \'true\' ]; then', step)
        self.assertIn('install --no-remove --only-upgrade "${pkgs[@]}"', step)
        self.assertIn('install "${pkgs[@]}"', step)

    def test_input_stays_out_of_the_script_body(self):
        step = install_step()
        run = re.search(r"^\s*run: \|\n(.*)$", step, re.M | re.S).group(1)
        self.assertNotIn("${{", run)

    def run_composite_install(self, only_upgrade):
        step = install_step()
        run = re.search(r"^\s*run: \|\n(.*)$", step, re.M | re.S).group(1)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            record = root / "record"
            recorder = root / "apt-install.sh"
            recorder.write_text(
                "#!/bin/bash\n"
                "printf '%s|%s|%s\\n' \"$#\" \"$*\" \"${APT_SKIP_UPDATE:-}\" > \"$RECORD\"\n",
                encoding="utf-8",
            )
            recorder.chmod(0o755)
            env = dict(
                os.environ,
                GITHUB_ACTION_PATH=str(root),
                APT_BUDGET_SECONDS="720",
                APT_PACKAGES="libgtk-3-0 libglib2.0-0",
                APT_ONLY_UPGRADE=only_upgrade,
                APT_SKIP_UPDATE="true",
                RECORD=str(record),
            )
            done = subprocess.run(["bash", "-c", run], env=env, cwd=root, capture_output=True, text=True)
            self.assertEqual(done.returncode, 0, done.stderr)
            return record.read_text(encoding="utf-8")

    def test_upgrade_mode_dispatch_reaches_helper(self):
        self.assertEqual(
            self.run_composite_install("true"),
            "5|install --no-remove --only-upgrade libgtk-3-0 libglib2.0-0|true\n",
        )
        self.assertEqual(
            self.run_composite_install("false"),
            "3|install libgtk-3-0 libglib2.0-0|true\n",
        )

    def test_skip_update_defaults_off_and_is_forwarded(self):
        self.assertIn("default: 'false'", action_input("skip-update"))
        self.assertIn("APT_SKIP_UPDATE: ${{ inputs.skip-update }}", install_step())
        script = SCRIPT.read_text()
        self.assertIn('if [ "${APT_SKIP_UPDATE:-false}" != \'true\' ]; then', script)
        self.assertIn("APT_ARCHIVES,APT_SKIP_UPDATE", script)

    def run_real_install_phase(self, skip_update, only_upgrade=False):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_bin = root / "bin"
            fake_bin.mkdir()
            archives = root / "archives"
            archives.mkdir()
            record = root / "apt-calls.log"
            record.touch()
            (root / "apt-install.state").write_text(f"started={int(time.time())}\n")
            stubs = {
                "sudo": (
                    "#!/bin/sh\n"
                    "while [ \"$#\" -gt 0 ]; do\n"
                    "  case \"$1\" in\n"
                    "    -*) shift ;;\n"
                    "    *) break ;;\n"
                    "  esac\n"
                    "done\n"
                    "exec \"$@\"\n"
                ),
                "apt-get": "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$STUB_RECORD\"\n",
                "dpkg": "#!/bin/sh\nexit 0\n",
                "rm": "#!/bin/sh\nexit 0\n",
            }
            for name, body in stubs.items():
                stub = fake_bin / name
                stub.write_text(body, encoding="utf-8")
                stub.chmod(0o755)
            env = dict(
                os.environ,
                APT_ARCHIVES=str(archives),
                RUNNER_TEMP=str(root),
                APT_BUDGET_SECONDS="720",
                STUB_RECORD=str(record),
                PATH=str(fake_bin) + os.pathsep + os.environ["PATH"],
            )
            if skip_update is None:
                env.pop("APT_SKIP_UPDATE", None)
            else:
                env["APT_SKIP_UPDATE"] = skip_update
            env["APT_ONLY_UPGRADE"] = "true" if only_upgrade else "false"
            install_args = (
                ["--no-remove", "--only-upgrade", "libgtk-3-0"]
                if only_upgrade
                else ["libgtk-3-0"]
            )
            done = subprocess.run(
                ["bash", str(SCRIPT), "install", *install_args],
                env=env,
                cwd=root,
                capture_output=True,
                text=True,
            )
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            return record.read_text(encoding="utf-8").splitlines()

    def test_skip_update_true_reaches_install_without_update(self):
        calls = self.run_real_install_phase("true")
        self.assertFalse(
            any(call == "update" or call.startswith("update ") for call in calls),
            calls,
        )
        installs = [call for call in calls if call.startswith("install ")]
        self.assertEqual(len(installs), 1, calls)
        self.assertEqual(installs[0].split()[-1], "libgtk-3-0")
        self.assertEqual(installs[0].split().count("libgtk-3-0"), 1)
        self.assertNotIn("--only-upgrade", installs[0])
        self.assertNotIn("--no-remove", installs[0])

    def test_skip_update_and_only_upgrade_true_reach_install_without_update(self):
        calls = self.run_real_install_phase("true", only_upgrade=True)
        self.assertFalse(
            any(call == "update" or call.startswith("update ") for call in calls),
            calls,
        )
        installs = [call for call in calls if call.startswith("install ")]
        self.assertEqual(len(installs), 1, calls)
        self.assertIn("--no-remove", installs[0])
        self.assertIn("--only-upgrade", installs[0])
        self.assertIn("libgtk-3-0", installs[0])

    def test_unset_or_false_skip_update_updates_before_install(self):
        for skip_update in (None, "false"):
            with self.subTest(skip_update=skip_update):
                calls = self.run_real_install_phase(skip_update)
                updates = [i for i, call in enumerate(calls) if call == "update" or call.startswith("update ")]
                installs = [i for i, call in enumerate(calls) if call.startswith("install ")]
                self.assertEqual(len(updates), 1, calls)
                self.assertEqual(len(installs), 1, calls)
                self.assertLess(updates[0], installs[0])
                self.assertNotIn("--no-remove", calls[installs[0]])
                self.assertNotIn("--only-upgrade", calls[installs[0]])


class InstallStepExtraction(unittest.TestCase):
    def test_stops_at_next_step_after_blank_separator(self):
        text = "\n".join([
            "    - name: Install apt packages",
            "      run: |",
            "        echo one",
            "",
            "        echo two",
            "",
            "    - name: Hand back apt archives",
            "      run: finish",
            "",
        ])
        step = install_step(text)
        self.assertIn("echo one", step)
        self.assertIn("\n\n        echo two", step)
        self.assertNotIn("Hand back apt archives", step)
        self.assertNotIn("finish", step)

    def test_stops_at_next_step_without_blank_separator(self):
        text = "\n".join([
            "    - name: Install apt packages",
            "      run: |",
            "        echo one",
            "",
            "        echo two",
            "    - name: Hand back apt archives",
            "      run: finish",
        ])
        step = install_step(text)
        self.assertIn("echo one", step)
        self.assertIn("\n\n        echo two", step)
        self.assertNotIn("Hand back apt archives", step)
        self.assertNotIn("finish", step)
        self.assertTrue(step.rstrip().endswith("echo two"))


if __name__ == "__main__":
    unittest.main()
