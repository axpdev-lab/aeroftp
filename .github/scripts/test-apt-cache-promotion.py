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
            env.pop("APT_OFFICIAL_SOURCES_ONLY", None)
            env.pop("APT_OFFICIAL_SOURCELIST", None)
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


def load_yaml_text(text, source="action.yml"):
    """Parse YAML text with PyYAML, failing clearly when it is unavailable.

    The loader is strict: a duplicate key in any mapping is rejected
    instead of silently keeping the last value, which would let a second
    env entry in the install step mask the first.
    """
    try:
        import yaml
    except ImportError as exc:
        raise AssertionError(
            f"PyYAML is required to parse {source} by parsed YAML key; "
            "install PyYAML instead of falling back to text assertions"
        ) from exc

    class StrictSafeLoader(yaml.SafeLoader):
        def construct_mapping(self, node, deep=False):
            seen = []
            for key_node, _value_node in node.value:
                key = self.construct_object(key_node, deep=True)
                if key in seen:
                    raise yaml.YAMLError(
                        f"found duplicate key {key!r} at line {key_node.start_mark.line + 1}"
                    )
                seen.append(key)
            return super().construct_mapping(node, deep=deep)

    try:
        return yaml.load(text, Loader=StrictSafeLoader)
    except yaml.YAMLError as exc:
        raise AssertionError(f"{source} is not valid YAML: {exc}") from exc


def load_action_yaml():
    """Parse action.yml with the strict PyYAML loader."""
    return load_yaml_text((ACTION_DIR / "action.yml").read_text(encoding="utf-8"))


def install_step_parsed():
    """The `Install apt packages` step of action.yml, read by parsed YAML key."""
    action = load_action_yaml()
    runs = action.get("runs") if isinstance(action, dict) else None
    steps = runs.get("steps") if isinstance(runs, dict) else None
    if not isinstance(steps, list):
        raise AssertionError("action.yml composite runs.steps must be a list")
    for step in steps:
        if isinstance(step, dict) and step.get("name") == "Install apt packages":
            return step
    raise AssertionError("action.yml has no Install apt packages step")


def helper_env_from_install_step(inputs, env_mapping=None):
    """Resolve the install step env mapping against the supplied inputs.

    Fails when APT_ONLY_UPGRADE or APT_SKIP_UPDATE has no binding, so
    removing either binding from action.yml cannot pass unnoticed.
    """
    if env_mapping is None:
        env_mapping = install_step_parsed().get("env")
    if not isinstance(env_mapping, dict):
        raise AssertionError("Install apt packages step in action.yml must carry an env mapping")
    for required in ("APT_ONLY_UPGRADE", "APT_SKIP_UPDATE", "APT_OFFICIAL_SOURCES_ONLY"):
        if required not in env_mapping:
            raise AssertionError(
                f"Install apt packages step env in action.yml is missing {required}; "
                "the helper would not receive it"
            )
    pattern = re.compile(r"\$\{\{\s*inputs\.([A-Za-z0-9_-]+)\s*\}\}")
    resolved = {}
    for key, value in env_mapping.items():
        text = "" if value is None else str(value)

        def replace(match, supplied=inputs):
            name = match.group(1)
            if name not in supplied:
                raise AssertionError(
                    f"action.yml install step env reads inputs.{name}, "
                    "which this test did not supply"
                )
            return str(supplied[name])

        resolved[str(key)] = pattern.sub(replace, text)
    return resolved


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

    def run_start(self, prefix, official="false", apt_archives=None):
        step = start_step()
        run = re.search(r"^\s*run: '(.*)'$", step, re.M).group(1).replace("''", "'")
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            output = root / "output"
            output.touch()
            env = dict(os.environ, GITHUB_ACTION_PATH=str(ACTION_DIR), RUNNER_TEMP=str(root),
                       GITHUB_OUTPUT=str(output), CACHE_PREFIX=prefix,
                       ImageOS="ubuntu24", RUNNER_ARCH="X64")
            env.pop("APT_OFFICIAL_SOURCES_ONLY", None)
            env.pop("APT_OFFICIAL_SOURCELIST", None)
            env.pop("APT_ARCHIVES", None)
            env["APT_OFFICIAL_SOURCES_ONLY"] = official
            if apt_archives is not None:
                env["APT_ARCHIVES"] = apt_archives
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
                self.assertEqual(
                    output,
                    f"prefix={prefix}-ubuntu24-X64-\n"
                    f"archives={os.environ['HOME']}/apt-archives\n",
                )

    def test_newline_is_rejected_before_any_output(self):
        for prefix in ["apt\nkind=complete", "apt\rkind=complete"]:
            with self.subTest(prefix=prefix):
                code, output, _ = self.run_start(prefix)
                self.assertNotEqual(code, 0)
                self.assertEqual(output, "")

    def test_official_mode_outputs_isolated_archives_and_cache_prefix(self):
        code, output, _ = self.run_start("apt-tauri-dev", official="true", apt_archives="/shared/archives")
        self.assertEqual(code, 0)
        self.assertEqual(
            output,
            "prefix=apt-tauri-dev-official-ubuntu24-X64-\n"
            "archives=/shared/archives-official\n",
        )
        code, output, _ = self.run_start("apt-tauri-dev", official="false", apt_archives="/shared/archives")
        self.assertEqual(code, 0)
        self.assertEqual(
            output,
            "prefix=apt-tauri-dev-ubuntu24-X64-\n"
            "archives=/shared/archives\n",
        )

    def test_start_and_finish_pass_official_mode_and_cache_paths_use_start_archives(self):
        steps = load_action_yaml()["runs"]["steps"]
        by_name = {step["name"]: step for step in steps}
        for name in ("Start the apt budget clock", "Hand back apt archives"):
            env = by_name[name].get("env") or {}
            self.assertEqual(
                env.get("APT_OFFICIAL_SOURCES_ONLY"),
                "${{ inputs.official-sources-only }}",
                name,
            )
        text = (ACTION_DIR / "action.yml").read_text(encoding="utf-8")
        self.assertNotIn("~/apt-archives", text)
        self.assertEqual(text.count("${{ steps.start.outputs.archives }}"), 6)


class OnlyUpgradeInput(unittest.TestCase):
    def test_default_preserves_existing_callers(self):
        self.assertIn("default: 'false'", action_input("only-upgrade"))

    def test_opt_in_adds_only_upgrade_and_no_remove(self):
        step = install_step_parsed()
        env = step.get("env") or {}
        self.assertEqual(env.get("APT_ONLY_UPGRADE"), "${{ inputs.only-upgrade }}")
        run = str(step.get("run", ""))
        self.assertIn('if [ "$APT_ONLY_UPGRADE" = \'true\' ]; then', run)
        self.assertIn('install --no-remove --only-upgrade "${pkgs[@]}"', run)
        self.assertIn('install "${pkgs[@]}"', run)

    def test_input_stays_out_of_the_script_body(self):
        run = str(install_step_parsed().get("run", ""))
        self.assertNotIn("${{", run)

    def run_composite_install(self, only_upgrade, skip_update="true", packages="libgtk-3-0 libglib2.0-0", official_sources_only="false"):
        step = install_step_parsed()
        run = step.get("run")
        self.assertIsInstance(run, str, "Install apt packages step must carry a run script")
        helper_env = helper_env_from_install_step(
            {
                "only-upgrade": only_upgrade,
                "skip-update": skip_update,
                "official-sources-only": official_sources_only,
                "packages": packages,
                "budget-seconds": "720",
            }
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            record = root / "record"
            recorder = root / "apt-install.sh"
            recorder.write_text(
                "#!/bin/bash\n"
                "printf '%s|%s|%s|%s|%s\\n' \"$#\" \"$*\" \"${APT_SKIP_UPDATE:-}\" \"${APT_ONLY_UPGRADE:-}\" \"${APT_OFFICIAL_SOURCES_ONLY:-}\" > \"$RECORD\"\n",
                encoding="utf-8",
            )
            recorder.chmod(0o755)
            env = dict(
                os.environ,
                GITHUB_ACTION_PATH=str(root),
                RECORD=str(record),
            )
            env.update(helper_env)
            done = subprocess.run(["bash", "-c", run], env=env, cwd=root, capture_output=True, text=True)
            self.assertEqual(done.returncode, 0, done.stderr)
            return record.read_text(encoding="utf-8")

    def run_real_composite_install(self, only_upgrade, skip_update="true", packages="libgtk-3-0 libglib2.0-0", official_sources_only="false", place_unrestricted_sentinel=False):
        """The complete composite dispatch against the real helper: the
        install step run script from action.yml, with GITHUB_ACTION_PATH
        at the real action directory and apt-get/dpkg/rm stubbed on PATH,
        so the only apt-get calls are the ones the helper itself makes.
        Returns (recorded apt-get calls, official sourcelist text or
        None, sourcelist path): RUNNER_TEMP is the fixture root, where
        the helper writes the dedicated sourcelist in official mode."""
        step = install_step_parsed()
        run = step.get("run")
        self.assertIsInstance(run, str, "Install apt packages step must carry a run script")
        helper_env = helper_env_from_install_step(
            {
                "only-upgrade": only_upgrade,
                "skip-update": skip_update,
                "official-sources-only": official_sources_only,
                "packages": packages,
                "budget-seconds": "720",
            }
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_bin = root / "bin"
            fake_bin.mkdir()
            archives = root / "archives"
            archives.mkdir()
            sentinel = archives / "third-party.deb"
            if place_unrestricted_sentinel:
                sentinel.write_bytes(b"same-size-different-bytes")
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
                # A failed attempt ends with pkill -9 -x apt-get/dpkg in the
                # helper: the fixture must record the signal instead of
                # sending it to a host process of the same name.
                "pkill": "#!/bin/sh\nprintf 'pkill %s\\n' \"$*\" >> \"$STUB_RECORD\"\n",
            }
            for name, body in stubs.items():
                stub = fake_bin / name
                stub.write_text(body, encoding="utf-8")
                stub.chmod(0o755)
            env = dict(
                os.environ,
                APT_ARCHIVES=str(archives),
                RUNNER_TEMP=str(root),
                GITHUB_ACTION_PATH=str(ACTION_DIR),
                GITHUB_OUTPUT=str(root / "output"),
                STUB_RECORD=str(record),
                PATH=str(fake_bin) + os.pathsep + os.environ["PATH"],
            )
            env.update(helper_env)
            done = subprocess.run(["bash", "-c", run], env=env, cwd=root, capture_output=True, text=True)
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            if place_unrestricted_sentinel:
                self.assertEqual(sentinel.read_bytes(), b"same-size-different-bytes")
                self.assertFalse((Path(str(archives) + "-official") / "third-party.deb").exists())
            sourcelist = root / "apt-official-sources.list"
            text = sourcelist.read_text(encoding="utf-8") if sourcelist.exists() else None
            return record.read_text(encoding="utf-8").splitlines(), text, str(sourcelist)

    def test_upgrade_mode_dispatch_reaches_helper(self):
        self.assertEqual(
            self.run_composite_install("true"),
            "5|install --no-remove --only-upgrade libgtk-3-0 libglib2.0-0|true|true|false\n",
        )
        self.assertEqual(
            self.run_composite_install("false"),
            "3|install libgtk-3-0 libglib2.0-0|true|false|false\n",
        )
        self.assertEqual(
            self.run_composite_install("true", official_sources_only="true"),
            "5|install --no-remove --only-upgrade libgtk-3-0 libglib2.0-0|true|true|true\n",
        )
        # The complete composite dispatch through the real helper, with
        # skip-update=true (the cache-miss path: the archives are absent
        # and the indexes come from the earlier invocation in the job):
        # it must reach only the helper install path, with no apt-get
        # update anywhere in front of it.
        for only_upgrade, expected_flags, forbidden_flags in (
            ("true", ("--no-remove", "--only-upgrade"), ()),
            ("false", (), ("--no-remove", "--only-upgrade")),
        ):
            with self.subTest(only_upgrade=only_upgrade):
                calls, sourcelist_text, _ = self.run_real_composite_install(only_upgrade)
                self.assertIsNone(sourcelist_text, calls)
                self.assertFalse(
                    any(call == "update" or call.startswith("update ") for call in calls),
                    calls,
                )
                installs = [call for call in calls if call.startswith("install ")]
                self.assertEqual(len(installs), 1, calls)
                for flag in expected_flags:
                    self.assertIn(flag, installs[0], calls)
                for flag in forbidden_flags:
                    self.assertNotIn(flag, installs[0], calls)
                for package in ("libgtk-3-0", "libglib2.0-0"):
                    self.assertEqual(installs[0].split().count(package), 1, calls)

    def test_exact_version_pin_reaches_helper_and_apt_get(self):
        """The apt-install action receives the resolver pin unchanged.

        A package=candidate token must reach the helper dispatch and the
        real apt-get call as one exact argument, so apt cannot substitute
        a different version (for example a PPA build) for the selected
        official version, and no bare package name may travel alongside it.
        """
        pin = "libolder=1.1"
        self.assertEqual(
            self.run_composite_install("true", packages=pin),
            "4|install --no-remove --only-upgrade libolder=1.1|true|true|false\n",
        )
        calls, sourcelist_text, _ = self.run_real_composite_install("true", packages=pin)
        self.assertIsNone(sourcelist_text, calls)
        installs_default = [call for call in calls if call.startswith("install ")]
        self.assertNotIn("Dir::Etc::sourcelist", installs_default[0], calls)
        self.assertNotIn("Dir::Etc::sourceparts", installs_default[0], calls)
        installs = [call for call in calls if call.startswith("install ")]
        self.assertEqual(len(installs), 1, calls)
        tokens = installs[0].split()
        self.assertEqual(tokens[-1], pin, calls)
        self.assertEqual(tokens.count(pin), 1, calls)
        self.assertNotIn("libolder=1.2", installs[0], calls)
        self.assertNotIn("libolder", installs[0].replace(pin, ""), calls)

    def test_official_sources_only_upgrade_is_isolated_to_official_jammy(self):
        """The opt-in upgrade dispatch isolates provenance to Ubuntu.

        Through the real composite step and the real helper, with a
        recording apt-get: the install carries the dedicated
        Dir::Etc::sourcelist and an empty (disabled)
        Dir::Etc::sourceparts, the exact pin and --no-remove /
        --only-upgrade survive, no apt-get update runs, the autoclean
        cleanup carries the same isolation, and the dedicated list
        holds only Jammy, Jammy Updates and Jammy Security, all via the
        runner mirror list (no Backports, no PPA or other third-party
        source can supply the version). The default caller above gets
        none of these options.
        """
        pin = "libolder=1.1"
        calls, sourcelist_text, sourcelist_path = self.run_real_composite_install(
            "true", packages=pin, official_sources_only="true", place_unrestricted_sentinel=True
        )
        self.assertFalse(
            any(call == "update" or call.startswith("update ") for call in calls),
            calls,
        )
        installs = [call for call in calls if call.startswith("install ")]
        self.assertEqual(len(installs), 1, calls)
        tokens = installs[0].split()
        self.assertEqual(tokens[-1], pin, calls)
        self.assertEqual(tokens.count(pin), 1, calls)
        self.assertIn("--no-remove", tokens, calls)
        self.assertIn("--only-upgrade", tokens, calls)
        self.assertIn(f"Dir::Etc::sourcelist={sourcelist_path}", tokens, calls)
        self.assertIn("Dir::Etc::sourceparts=", tokens, calls)
        cleanups = [call for call in calls if call.startswith("autoclean ")]
        self.assertEqual(len(cleanups), 1, calls)
        self.assertIn(f"Dir::Etc::sourcelist={sourcelist_path}", cleanups[0], calls)
        self.assertIn("Dir::Etc::sourceparts=", cleanups[0].split(), calls)
        fixture_root = Path(sourcelist_path).parent
        official_archives_token = f"Dir::Cache::archives={fixture_root}/archives-official/"
        unrestricted_archives_token = f"Dir::Cache::archives={fixture_root}/archives/"
        self.assertIn(official_archives_token, tokens, calls)
        self.assertIn(official_archives_token, cleanups[0].split(), calls)
        self.assertNotIn(unrestricted_archives_token, tokens, calls)
        self.assertNotIn(unrestricted_archives_token, cleanups[0].split(), calls)
        self.assertEqual(
            sourcelist_text,
            "deb mirror+file:/etc/apt/apt-mirrors.txt jammy main restricted universe multiverse\n"
            "deb mirror+file:/etc/apt/apt-mirrors.txt jammy-updates main restricted universe multiverse\n"
            "deb mirror+file:/etc/apt/apt-mirrors.txt jammy-security main restricted universe multiverse\n",
        )
        self.assertNotIn("backports", sourcelist_text)
        self.assertNotIn("ppa", sourcelist_text.lower())
        self.assertNotIn("launchpadcontent", sourcelist_text)

    def test_official_refresh_keeps_unrelated_apt_indexes(self):
        """An official-sources-only install that also refreshes must pass
        --no-list-cleanup to apt-get update, exactly as update-official
        does, so the reduced list cannot erase the cached indexes of the
        unrelated configured sources; the unrestricted refresh keeps the
        default list cleanup."""
        calls, _, _ = self.run_real_composite_install(
            "true", skip_update="false", packages="libolder=1.1", official_sources_only="true"
        )
        updates = [call for call in calls if call.startswith("update ")]
        self.assertEqual(len(updates), 1, calls)
        self.assertIn("--no-list-cleanup", updates[0].split(), calls)
        calls, _, _ = self.run_real_composite_install(
            "true", skip_update="false", packages="libolder=1.1", official_sources_only="false"
        )
        updates = [call for call in calls if call.startswith("update ")]
        self.assertEqual(len(updates), 1, calls)
        self.assertNotIn("--no-list-cleanup", updates[0].split(), calls)

    def test_inherited_official_overrides_cannot_touch_a_sentinel_sourcelist(self):
        with tempfile.TemporaryDirectory() as sentinel_root:
            sentinel = Path(sentinel_root) / "sentinel.list"
            sentinel.write_text("sentinel\n", encoding="utf-8")
            sentinel.chmod(0o600)
            previous = {key: os.environ.get(key) for key in ("APT_OFFICIAL_SOURCES_ONLY", "APT_OFFICIAL_SOURCELIST")}
            os.environ["APT_OFFICIAL_SOURCES_ONLY"] = "true"
            os.environ["APT_OFFICIAL_SOURCELIST"] = str(sentinel)
            try:
                calls, sourcelist_text, sourcelist_path = self.run_real_composite_install(
                    "true", packages="libolder=1.1", official_sources_only="true"
                )
                direct_calls = self.run_real_install_phase("true")
            finally:
                for key, value in previous.items():
                    if value is None:
                        os.environ.pop(key, None)
                    else:
                        os.environ[key] = value
            self.assertEqual(sentinel.read_text(encoding="utf-8"), "sentinel\n")
            self.assertEqual(sentinel.stat().st_mode & 0o777, 0o600)
            self.assertNotEqual(sourcelist_path, str(sentinel))
            self.assertNotEqual(Path(sourcelist_path).parent, Path(sentinel_root))
            self.assertTrue(sourcelist_text.startswith("deb mirror+file:/etc/apt/apt-mirrors.txt jammy "))
            # The helper must never read an inherited APT_OFFICIAL_SOURCELIST:
            # the generated list always lives under RUNNER_TEMP.
            script = SCRIPT.read_text(encoding="utf-8")
            self.assertIn('official_sourcelist="${RUNNER_TEMP:-/tmp}/apt-official-sources.list"', script)
            self.assertNotIn("APT_OFFICIAL_SOURCELIST:-", script)
            self.assertIn('export APT_OFFICIAL_SOURCELIST="$official_sourcelist"', script)
            installs = [call for call in direct_calls if call.startswith("install ")]
            self.assertEqual(len(installs), 1, direct_calls)
            self.assertNotIn("Dir::Etc::sourcelist", installs[0], direct_calls)
            self.assertFalse(any(call.startswith("update") for call in direct_calls), direct_calls)

    def test_no_apt_get_update_outside_real_helper_install_phase(self):
        """No composite step may run apt-get update; the helper's updates
        live in its install phase (behind the skip-update guard) and in the
        official-only update-official subcommand (behind its own guard)."""
        action = load_action_yaml()
        steps = action["runs"]["steps"]
        for step in steps:
            self.assertIsInstance(step, dict)
            self.assertNotIn(
                "apt-get update",
                str(step.get("run", "")),
                f"composite step {step.get('name')!r} must not run apt-get update",
            )
        script = SCRIPT.read_text(encoding="utf-8")
        lines = script.splitlines()
        update_lines = [idx for idx, line in enumerate(lines) if "apt-get update" in line]
        self.assertEqual(len(update_lines), 3, lines)
        install_block = script.split("\ninstall)", 1)[1].split("\nfinish)", 1)[0]
        install_lines = install_block.splitlines()
        install_updates = [line for line in install_lines if "apt-get update" in line]
        self.assertEqual(len(install_updates), 2, install_block)
        # Both install-phase updates sit behind the same skip-update guard.
        guard_idx = next(i for i, line in enumerate(install_lines) if "APT_SKIP_UPDATE" in line)
        update_idxs = [i for i, line in enumerate(install_lines) if "apt-get update" in line]
        self.assertTrue(all(i > guard_idx for i in update_idxs), install_block)
        # The official-sources-only refresh carries --no-list-cleanup so the
        # reduced list cannot erase unrelated cached indexes; the unrestricted
        # refresh keeps apt's default list cleanup.
        self.assertIn("--no-list-cleanup", install_updates[0], install_block)
        self.assertIn("official_opts", install_updates[0], install_block)
        self.assertNotIn("--no-list-cleanup", install_updates[1], install_block)
        self.assertNotIn("official_opts", install_updates[1], install_block)
        # The second update is the official-only refresh subcommand, guarded by
        # its own APT_OFFICIAL_SOURCES_ONLY check and carrying the generated
        # official source list options.
        update_official_block = script.split("update-official)", 1)[1].split(";;", 1)[0]
        self.assertIn("apt-get update --error-on=any", update_official_block)
        # The strict refresh runs before every AppImage selection, so it
        # carries the same retry and timeout options as the install phase:
        # a transient mirror error is retried before --error-on=any fires.
        self.assertIn("-o Acquire::Retries=2", update_official_block)
        self.assertIn("-o Acquire::http::Timeout=30", update_official_block)
        self.assertIn("-o Acquire::https::Timeout=30", update_official_block)
        self.assertIn("APT_OFFICIAL_SOURCES_ONLY=true", update_official_block)
        self.assertIn("-o Dir::Etc::sourcelist=", update_official_block)
        self.assertIn("-o Dir::Etc::sourceparts=", update_official_block)
        self.assertEqual(update_official_block.count("apt-get update"), 1, "update-official holds exactly one update line")

    def test_strict_yaml_loader_rejects_duplicate_install_step_env_mapping(self):
        """A second env entry in the install step must fail parsing, not
        silently override the first (for example a second APT_SKIP_UPDATE
        that turns the cache-miss reuse off again)."""
        duplicate_yaml = """
name: apt install
runs:
  using: composite
  steps:
    - name: Install apt packages
      shell: bash
      env:
        APT_ONLY_UPGRADE: ${{ inputs.only-upgrade }}
        APT_SKIP_UPDATE: ${{ inputs.skip-update }}
        APT_SKIP_UPDATE: 'false'
      run: echo install
"""
        with self.assertRaises(AssertionError) as ctx:
            load_yaml_text(duplicate_yaml, "synthetic action.yml (duplicate install step env)")
        message = str(ctx.exception)
        self.assertIn("duplicate", message.lower())
        self.assertIn("APT_SKIP_UPDATE", message)

    def test_missing_env_bindings_fail_env_derivation(self):
        supplied = {
            "only-upgrade": "true",
            "skip-update": "true",
            "official-sources-only": "false",
            "packages": "libgtk-3-0",
            "budget-seconds": "720",
        }
        for missing in ("APT_ONLY_UPGRADE", "APT_SKIP_UPDATE", "APT_OFFICIAL_SOURCES_ONLY"):
            with self.subTest(missing=missing):
                env_mapping = {
                    "APT_ONLY_UPGRADE": "${{ inputs.only-upgrade }}",
                    "APT_SKIP_UPDATE": "${{ inputs.skip-update }}",
                    "APT_OFFICIAL_SOURCES_ONLY": "${{ inputs.official-sources-only }}",
                }
                del env_mapping[missing]
                with self.assertRaises(AssertionError) as ctx:
                    helper_env_from_install_step(supplied, env_mapping=env_mapping)
                self.assertIn(missing, str(ctx.exception))

    def test_skip_update_defaults_off_and_is_forwarded(self):
        self.assertIn("default: 'false'", action_input("skip-update"))
        env = install_step_parsed().get("env") or {}
        self.assertEqual(env.get("APT_SKIP_UPDATE"), "${{ inputs.skip-update }}")
        derived = helper_env_from_install_step(
            {
                "only-upgrade": "false",
                "skip-update": "true",
                "official-sources-only": "false",
                "packages": "libgtk-3-0",
                "budget-seconds": "720",
            }
        )
        self.assertEqual(derived.get("APT_SKIP_UPDATE"), "true")
        self.assertEqual(derived.get("APT_ONLY_UPGRADE"), "false")
        script = SCRIPT.read_text()
        self.assertIn('if [ "${APT_SKIP_UPDATE:-false}" != \'true\' ]; then', script)
        self.assertIn("APT_ARCHIVES,APT_SKIP_UPDATE,APT_OFFICIAL_SOURCES_ONLY,APT_OFFICIAL_SOURCELIST", script)

    def test_official_sources_only_defaults_off_and_is_forwarded(self):
        self.assertIn("default: 'false'", action_input("official-sources-only"))
        env = install_step_parsed().get("env") or {}
        self.assertEqual(env.get("APT_OFFICIAL_SOURCES_ONLY"), "${{ inputs.official-sources-only }}")
        script = SCRIPT.read_text()
        self.assertIn('if [ "${APT_OFFICIAL_SOURCES_ONLY:-false}" = \'true\' ]; then', script)
        self.assertIn("Dir::Etc::sourcelist=", script)
        self.assertIn("Dir::Etc::sourceparts=", script)
        self.assertIn("APT_OFFICIAL_SOURCES_ONLY,APT_OFFICIAL_SOURCELIST", script)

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
                # A failed attempt ends with pkill -9 -x apt-get/dpkg in the
                # helper: the fixture must record the signal instead of
                # sending it to a host process of the same name.
                "pkill": "#!/bin/sh\nprintf 'pkill %s\\n' \"$*\" >> \"$STUB_RECORD\"\n",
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
            env.pop("APT_OFFICIAL_SOURCES_ONLY", None)
            env.pop("APT_OFFICIAL_SOURCELIST", None)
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

    def test_a_failed_attempt_records_cleanup_without_signalling_a_host_process(self):
        """A failing install attempt ends each attempt with
        pkill -9 -x apt-get/dpkg in the helper: the fixture stubs pkill,
        so the cleanup is recorded and no host process of that name is
        ever signaled by the test."""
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
                "apt-get": "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$STUB_RECORD\"\nexit 100\n",
                "dpkg": "#!/bin/sh\nexit 0\n",
                "rm": "#!/bin/sh\nexit 0\n",
                "pkill": "#!/bin/sh\nprintf 'pkill %s\\n' \"$*\" >> \"$STUB_RECORD\"\n",
                # The retry backoff sleeps between attempts; the stub
                # keeps the test fast.
                "sleep": "#!/bin/sh\nexit 0\n",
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
                APT_SKIP_UPDATE="true",
                APT_ONLY_UPGRADE="false",
            )
            env.pop("APT_OFFICIAL_SOURCES_ONLY", None)
            env.pop("APT_OFFICIAL_SOURCELIST", None)
            done = subprocess.run(
                ["bash", str(SCRIPT), "install", "libgtk-3-0"],
                env=env,
                cwd=root,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(done.returncode, 0, done.stdout + done.stderr)
            calls = record.read_text(encoding="utf-8").splitlines()
            pkills = [c for c in calls if c.startswith("pkill ")]
            self.assertIn("pkill -9 -x apt-get", pkills, calls)
            self.assertIn("pkill -9 -x dpkg", pkills, calls)
            installs = [c for c in calls if c.startswith("install ")]
            # Every attempt records its cleanup: the stub pkill ran once
            # per attempt, and no real signal was sent.
            self.assertEqual(len(pkills), 2 * len(installs), calls)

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


class OfficialSubcommands(unittest.TestCase):
    """The official-only subcommands of the helper used by the AppImage
    reselect step: update-official refreshes only the generated official
    indexes, official-list-path exposes that list to the selector, and both
    fix-broken and update-official refuse to run outside official mode."""

    def run_subcommand(self, subcommand, official):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_bin = root / "bin"
            fake_bin.mkdir()
            record = root / "apt-calls.log"
            record.touch()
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
                "pkill": "#!/bin/sh\nprintf 'pkill %s\\n' \"$*\" >> \"$STUB_RECORD\"\n",
            }
            for name, body in stubs.items():
                stub = fake_bin / name
                stub.write_text(body, encoding="utf-8")
                stub.chmod(0o755)
            env = dict(
                os.environ,
                RUNNER_TEMP=str(root),
                STUB_RECORD=str(record),
                PATH=str(fake_bin) + os.pathsep + os.environ["PATH"],
            )
            env.pop("APT_OFFICIAL_SOURCES_ONLY", None)
            env.pop("APT_OFFICIAL_SOURCELIST", None)
            if official:
                env["APT_OFFICIAL_SOURCES_ONLY"] = "true"
            done = subprocess.run(
                ["bash", str(SCRIPT), subcommand],
                env=env,
                cwd=root,
                capture_output=True,
                text=True,
            )
            sourcelist = root / "apt-official-sources.list"
            text = sourcelist.read_text(encoding="utf-8") if sourcelist.exists() else None
            return done, record.read_text(encoding="utf-8").splitlines(), text, str(sourcelist)

    def test_update_official_requires_official_mode(self):
        done, calls, text, _ = self.run_subcommand("update-official", official=False)
        self.assertEqual(done.returncode, 2, done.stdout + done.stderr)
        self.assertIn("update-official requires APT_OFFICIAL_SOURCES_ONLY=true", done.stderr)
        self.assertEqual(calls, [], "no apt-get may run outside official mode")
        self.assertIsNone(text, "no sourcelist may be written outside official mode")

    def test_fix_broken_requires_official_mode(self):
        done, calls, text, _ = self.run_subcommand("fix-broken", official=False)
        self.assertEqual(done.returncode, 2, done.stdout + done.stderr)
        self.assertIn("fix-broken requires APT_OFFICIAL_SOURCES_ONLY=true", done.stderr)
        self.assertEqual(calls, [])
        self.assertIsNone(text)

    def test_update_official_refreshes_only_the_generated_official_list(self):
        done, calls, text, path = self.run_subcommand("update-official", official=True)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(len(calls), 1, calls)
        tokens = calls[0].split()
        self.assertEqual(tokens[:3], ["update", "--error-on=any", "--no-list-cleanup"], calls)
        self.assertIn(
            "--no-list-cleanup",
            calls[0],
            "the reduced official list must not let apt erase the cached indexes of unrelated sources (APT::Get::List-Cleanup)",
        )
        self.assertIn(f"Dir::Etc::sourcelist={path}", tokens, calls)
        self.assertIn("Dir::Etc::sourceparts=", tokens, calls)
        self.assertEqual(
            text,
            "deb mirror+file:/etc/apt/apt-mirrors.txt jammy main restricted universe multiverse\n"
            "deb mirror+file:/etc/apt/apt-mirrors.txt jammy-updates main restricted universe multiverse\n"
            "deb mirror+file:/etc/apt/apt-mirrors.txt jammy-security main restricted universe multiverse\n",
        )

    def test_official_list_path_writes_and_prints_the_generated_list(self):
        done, calls, text, path = self.run_subcommand("official-list-path", official=True)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(done.stdout.strip(), path)
        self.assertTrue(path.endswith("/apt-official-sources.list"), "the generated list always lives under RUNNER_TEMP")
        self.assertEqual(calls, [], "printing the list path must not run apt")
        self.assertIn("jammy-security", text)


if __name__ == "__main__":
    unittest.main()
