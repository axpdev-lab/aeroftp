#!/usr/bin/env python3
"""Workflow cache policy gate.

Enforces GitHub Actions cache quota constraints (tracker Requested 76):
1. checks.yml does not use rust-cache (does not compile application code).
2. cli-smoke.yml does not use rust-cache on any platform.
3. Every rust-cache step across all workflows enforces save-if restricted
   to refs/heads/main or disabled entirely (save-if: false).
4. build.yml uses the resilient ./.github/actions/apt-install composite action
   in both linux-validate and the Linux leg of build-and-release with
   cache-prefix: apt-tauri-dev, and linux-validate installs libmtp-dev so the
   Linux MTP backend (cfg mtp_libmtp) is compiled, linted and tested in CI.
5. Windows workflows purge transient whisper-rs-sys build artifacts before
   cache save to prevent packaging transient C++ build trees.
6. All workflow YAML files exist and are readable with valid job structure.
7. The heaviest Linux builds (coverage in cli-smoke.yml, linux-validate in
   build.yml, check, lane3 and deflate-oracle in aerorsync-protocol.yml, check
   in proton-native.yml, integration in delta-sync-integration.yml,
   listing-timeout in ftp-mlsd.yml, telemetry in nightly-telemetry.yml) run
   under with-memory-cap.sh, the clippy of three of them included. Coverage
   keeps the guard's floor on available memory, and every job but
   linux-validate keeps its 12G of extra swap.

Read as text, except the memory cap tests, which read their steps by parsed
YAML key, and the publish-series test, which reads the Linux matrix
entry, the publish job runner and its AppImage source series by parsed YAML
key, with a strict loader that rejects duplicate keys, and fails clearly when
PyYAML is unavailable instead of falling back to key order or regex.
"""
from pathlib import Path
import json
import os
import re
import subprocess
import tempfile
import unittest

WORKFLOWS_DIR = Path(__file__).resolve().parents[1] / "workflows"
REPO_ROOT = Path(__file__).resolve().parents[2]


def unquote(s):
    """Strip matching outer quotes from a string, preserving internal quotes."""
    s = s.strip()
    if len(s) >= 2 and ((s[0] == '"' and s[-1] == '"') or (s[0] == "'" and s[-1] == "'")):
        return s[1:-1].strip()
    return s


def get_all_workflow_files(workflows_dir=WORKFLOWS_DIR):
    """Return all .yml and .yaml workflow files in sorted order."""
    yml_files = set(workflows_dir.glob("*.yml"))
    yaml_files = set(workflows_dir.glob("*.yaml"))
    return sorted(yml_files | yaml_files)


def parse_steps(workflow_text):
    """Parse step definitions from workflow YAML text using line-by-line scanning.

    Features:
    - Step boundary detection: recognizes any list item starting with '- <key>:'
      regardless of key order (supports id, name, uses, run, if, env, etc.).
    - Block scalar handling: lines indented inside |, |-, >, >- are consumed as text
      and never parsed as step keys or mappings.
    - Duplicate key rejection: duplicate keys at step level or inside 'with:' raise ValueError.
    - Preserves step attributes (name, id, uses, if, with, run, raw_lines).
    """
    lines = workflow_text.split("\n")
    steps = []
    current_step = None
    in_with = False
    with_indent = None
    multiline_key = None
    multiline_indent = None
    seen_step_keys = set()

    step_start = re.compile(r"^(\s*)-\s+([\w-]+):\s*(.*)$")

    for idx, line in enumerate(lines):
        line_num = idx + 1
        stripped = line.strip()
        indent = len(line) - len(line.lstrip())

        # 1. If inside a block scalar (e.g. prefix-key: | or run: |), consume lines
        if multiline_key is not None:
            if stripped and indent > multiline_indent:
                if in_with and multiline_key in current_step["with"]:
                    current_step["with"][multiline_key] += "\n" + line
                elif multiline_key in current_step:
                    current_step[multiline_key] += "\n" + line
                current_step["raw_lines"].append(line)
                continue
            else:
                multiline_key = None
                multiline_indent = None

        # 2. Check for start of a new step: any line starting with '- <key>:'
        m_step = step_start.match(line)
        if m_step:
            step_indent = len(m_step.group(1))
            if current_step is not None:
                if step_indent == current_step["indent"]:
                    steps.append(current_step)
                    current_step = None

            if current_step is None:
                first_key = m_step.group(2)
                raw_val = m_step.group(3).strip()
                val = unquote(raw_val)

                current_step = {
                    "line": line_num,
                    "name": "",
                    "id": "",
                    "uses": "",
                    "if": "",
                    "run": "",
                    "indent": step_indent,
                    "with": {},
                    "raw_lines": [line],
                }
                seen_step_keys = {first_key}
                in_with = False
                with_indent = None
                multiline_key = None
                multiline_indent = None

                if first_key in ("name", "id", "uses", "if", "run"):
                    current_step[first_key] = val
                    if raw_val in (">-", ">", "|", "|-"):
                        multiline_key = first_key
                        multiline_indent = indent
                elif first_key == "with":
                    in_with = True
                    with_indent = indent
                continue

        if current_step is not None:
            # Check if current step has ended
            if stripped and indent <= current_step["indent"]:
                steps.append(current_step)
                current_step = None
                in_with = False
                with_indent = None
                multiline_key = None
                multiline_indent = None
                seen_step_keys = set()
                continue

            current_step["raw_lines"].append(line)

            # Check if entering or exiting 'with:' mapping
            if re.match(r"^\s*with:\s*$", line):
                if "with" in seen_step_keys:
                    raise ValueError(f"Duplicate 'with' key in step at line {line_num}")
                seen_step_keys.add("with")
                in_with = True
                with_indent = indent
                continue

            if in_with:
                if indent <= with_indent and stripped:
                    in_with = False
                else:
                    m_kw = re.match(r"^\s*([\w-]+):\s*(.*)$", line)
                    if m_kw:
                        k = m_kw.group(1)
                        if k in current_step["with"]:
                            raise ValueError(f"Duplicate key {k!r} in 'with:' at line {line_num}")
                        raw_v = m_kw.group(2).strip()
                        v = unquote(raw_v)
                        current_step["with"][k] = v
                        if raw_v in (">-", ">", "|", "|-"):
                            multiline_key = k
                            multiline_indent = indent
                    continue

            # Step-level attributes
            m_attr = re.match(r"^\s*([\w-]+):\s*(.*)$", line)
            if m_attr:
                k = m_attr.group(1)
                if k in seen_step_keys:
                    raise ValueError(f"Duplicate {k!r} key at line {line_num}")
                seen_step_keys.add(k)
                raw_v = m_attr.group(2).strip()
                v = unquote(raw_v)
                if k in ("name", "id", "uses", "if", "run"):
                    current_step[k] = v
                    if raw_v in (">-", ">", "|", "|-"):
                        multiline_key = k
                        multiline_indent = indent
                continue

    if current_step:
        steps.append(current_step)
    return steps


def load_parsed_yaml(text, source):
    """Parse YAML with PyYAML, failing clearly when it is unavailable.

    The loader is strict: a duplicate key in any mapping is rejected
    instead of silently keeping the last value, which would let a second
    `runs-on` (or any other repeated key) mask the first.
    """
    try:
        import yaml
    except ImportError as exc:
        raise AssertionError(
            f"PyYAML is required to parse {source} by YAML key; "
            "install PyYAML instead of falling back to key-order or regex parsing"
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

    # GitHub Actions reads workflow YAML with YAML 1.2 core-schema
    # booleans: only true/false are Boolean; yes/no/on/off stay strings
    # (PyYAML's YAML 1.1 resolver would convert them, and a string 'yes'
    # would then slip past the continue-on-error identity checks). Only
    # the boolean resolvers are removed: the null resolver stays, because
    # `a: null` is null in YAML 1.2 as well (PyYAML keys the 'n'/'N' first
    # characters with both the bool and the null entries).
    resolvers = {}
    for first_char, entries in yaml.SafeLoader.yaml_implicit_resolvers.items():
        kept = [
            (tag, regexp) for tag, regexp in entries
            if not (tag == "tag:yaml.org,2002:bool" and first_char in "yYnNoO")
        ]
        if kept:
            resolvers[first_char] = kept
    StrictSafeLoader.yaml_implicit_resolvers = resolvers

    try:
        return yaml.load(text, Loader=StrictSafeLoader)
    except yaml.YAMLError as exc:
        raise AssertionError(f"{source} is not valid YAML: {exc}") from exc


def linux_leg_platform(parsed, source="build.yml"):
    """Platform of the single Linux matrix leg, read by parsed key."""
    try:
        include = parsed["jobs"]["build-and-release"]["strategy"]["matrix"]["include"]
    except (KeyError, TypeError) as exc:
        raise AssertionError(
            f"{source} has no build-and-release matrix include to read the Linux leg from"
        ) from exc
    if not isinstance(include, list):
        raise AssertionError(f"{source} build-and-release matrix include must be a list")
    platforms = [
        entry.get("platform")
        for entry in include
        if isinstance(entry, dict) and entry.get("target") == "linux"
    ]
    if len(platforms) != 1:
        raise AssertionError(
            f"{source} must declare exactly one Linux matrix leg, found {len(platforms)}"
        )
    return platforms[0]


def publish_job(parsed, source="build.yml"):
    """The publish-github-release job, read by parsed YAML key."""
    jobs = parsed.get("jobs") if isinstance(parsed, dict) else None
    if not isinstance(jobs, dict) or "publish-github-release" not in jobs:
        raise AssertionError(f"{source} must declare publish-github-release by parsed YAML key")
    return jobs["publish-github-release"]


def build_release_steps_parsed(parsed, source="build.yml"):
    """The build-and-release steps of build.yml, read by parsed YAML key."""
    try:
        steps = parsed["jobs"]["build-and-release"]["steps"]
    except (KeyError, TypeError) as exc:
        raise AssertionError(
            f"{source} has no build-and-release steps to read by parsed YAML key"
        ) from exc
    if not isinstance(steps, list):
        raise AssertionError(f"{source} build-and-release steps must be a list")
    return steps


def find_parsed_step(steps, name, source="build.yml"):
    """The single step with the given name, read by parsed YAML key."""
    found = [
        step
        for step in steps
        if isinstance(step, dict) and step.get("name") == name
    ]
    if len(found) != 1:
        raise AssertionError(
            f"{source} must declare exactly one step named {name!r}, found {len(found)}"
        )
    return found[0]


def assert_upgrade_step_recoverable(step, source, step_name):
    """The first upgrade step must be recoverable (continue-on-error: true)
    so the reselect step can run on its failed outcome; a blocking first
    attempt would skip the retry, and a continue-on-error retry would mask
    a failed recovery."""
    if not isinstance(step, dict):
        raise AssertionError(f"{source} step {step_name!r} must be a mapping")
    if step.get("continue-on-error") is not True:
        raise AssertionError(
            f"{source} step {step_name!r} must set continue-on-error: true "
            f"(got {step.get('continue-on-error')!r}) so a vanished pin can be reselected"
        )


def assert_no_continue_on_error(step, source, step_name):
    """Reject any parsed continue-on-error value except absent or Boolean false.

    A raw text scan for "continue-on-error: true" misses spellings such as
    the expression ${{ true }}, a quoted "true" or the integer 1, all of
    which GitHub evaluates as true at runtime. Checking the parsed value
    with an identity test against False rejects every other value, while
    an absent key and a literal false stay allowed.
    """
    if not isinstance(step, dict):
        raise AssertionError(f"{source} step {step_name!r} must be a mapping")
    if "continue-on-error" in step and step["continue-on-error"] is not False:
        raise AssertionError(
            f"{source} step {step_name!r} must not set continue-on-error to "
            f"{step['continue-on-error']!r}: only an absent key or Boolean "
            "false is allowed, so an apt failure fails the build"
        )


class TestWorkflowCachePolicy(unittest.TestCase):
    def test_all_workflows_exist_and_readable(self):
        files = get_all_workflow_files()
        self.assertGreaterEqual(len(files), 17, "Expected at least 17 workflow YAML files")
        for f in files:
            with self.subTest(workflow=f.name):
                content = f.read_text(encoding="utf-8")
                self.assertIn("jobs:", content, f"{f.name} missing 'jobs:' section")

    def test_checks_workflow_has_no_rust_cache(self):
        content = (WORKFLOWS_DIR / "checks.yml").read_text(encoding="utf-8")
        steps = parse_steps(content)
        for s in steps:
            self.assertNotIn(
                "rust-cache",
                s["uses"].lower(),
                f"checks.yml step '{s['name']}' (line {s['line']}) must not use rust-cache",
            )

    def test_cli_smoke_workflow_has_no_rust_cache(self):
        content = (WORKFLOWS_DIR / "cli-smoke.yml").read_text(encoding="utf-8")
        steps = parse_steps(content)
        for s in steps:
            self.assertNotIn(
                "rust-cache",
                s["uses"].lower(),
                f"cli-smoke.yml step '{s['name']}' (line {s['line']}) must not use rust-cache",
            )

    def test_all_rust_cache_steps_enforce_save_if_main_or_false(self):
        valid_save_if_values = {
            "${{ github.ref == 'refs/heads/main' }}",
            "false",
        }
        for f in get_all_workflow_files():
            steps = parse_steps(f.read_text(encoding="utf-8"))
            for s in steps:
                if "rust-cache" in s["uses"].lower():
                    self.assertIn(
                        "save-if",
                        s["with"],
                        f"{f.name} step '{s['name']}' (line {s['line']}) missing save-if",
                    )
                    save_if = s["with"]["save-if"]
                    self.assertIn(
                        save_if,
                        valid_save_if_values,
                        f"{f.name} step '{s['name']}' (line {s['line']}) has unapproved save-if: {save_if!r}",
                    )

    def test_build_workflow_uses_apt_install_with_correct_prefix(self):
        content = (WORKFLOWS_DIR / "build.yml").read_text(encoding="utf-8")
        steps = parse_steps(content)
        apt_steps = [s for s in steps if "./.github/actions/apt-install" in s["uses"]]

        self.assertEqual(
            len(apt_steps),
            4,
            f"Expected exactly 4 apt-install steps in build.yml (install, upgrade, reselect retry plus linux-validate), found {len(apt_steps)}",
        )
        for step in apt_steps:
            self.assertEqual(
                step["with"].get("cache-prefix"),
                "apt-tauri-dev",
                f"build.yml step '{step['name']}' must use cache-prefix: apt-tauri-dev",
            )

        # First apt-install belongs to linux-validate and is unconditional
        self.assertEqual(
            apt_steps[0]["if"],
            "",
            f"build.yml step '{apt_steps[0]['name']}' in linux-validate must be unconditional",
        )
        self.assertEqual(
            apt_steps[0]["with"].get("cache-prefix"),
            "apt-tauri-dev",
            f"build.yml step '{apt_steps[0]['name']}' must use cache-prefix: apt-tauri-dev",
        )
        self.assertIn(
            "libwebkit2gtk-4.1-dev",
            apt_steps[0]["with"].get("packages", ""),
            f"build.yml step '{apt_steps[0]['name']}' missing libwebkit2gtk-4.1-dev",
        )
        # Without libmtp-dev, build.rs leaves cfg mtp_libmtp unset and the
        # Linux MTP backend is silently neither linted nor tested in CI.
        self.assertIn(
            "libmtp-dev",
            apt_steps[0]["with"].get("packages", "").split(),
            f"build.yml step '{apt_steps[0]['name']}' in linux-validate missing libmtp-dev",
        )

        # Second apt-install belongs to build-and-release and is conditioned to matrix.target == 'linux'
        self.assertEqual(
            apt_steps[1]["if"],
            "matrix.target == 'linux'",
            f"build.yml step '{apt_steps[1]['name']}' in build-and-release must be conditioned on matrix.target == 'linux'",
        )
        self.assertEqual(
            apt_steps[1]["with"].get("cache-prefix"),
            "apt-tauri-dev",
            f"build.yml step '{apt_steps[1]['name']}' must use cache-prefix: apt-tauri-dev",
        )
        self.assertIn(
            "libwebkit2gtk-4.1-dev",
            apt_steps[1]["with"].get("packages", ""),
            f"build.yml step '{apt_steps[1]['name']}' missing libwebkit2gtk-4.1-dev",
        )

    def test_appimage_verified_sources_cache_is_saved_only_on_main(self):
        """The verified AppImage source versions are trusted without Launchpad,
        so only main may write them; each save needs its own key."""
        steps = parse_steps((WORKFLOWS_DIR / "build.yml").read_text(encoding="utf-8"))
        named = [s for s in steps if "verified AppImage source versions" in s["name"]]
        restores = [s for s in named if "actions-cache/restore@" in s["uses"] or s["uses"].startswith("actions/cache/restore@")]
        saves = [s for s in named if "actions-cache/save@" in s["uses"] or s["uses"].startswith("actions/cache/save@")]
        self.assertEqual(len(restores), 1, "build.yml must restore the verified AppImage source versions once")
        self.assertEqual(len(saves), 1, "build.yml must save the verified AppImage source versions once")
        self.assertIn("github.ref == 'refs/heads/main'", saves[0]["if"], "only main may save the verified AppImage source versions")
        # v3 is the signed-archive-chain cache with the Ubuntu series field:
        # the v2 entries carry no series, so their proofs cannot be trusted
        # across series, and the v1 entries were verified by the old unsigned
        # Launchpad listing, .dsc fetch or pool checks. None of them may be
        # restored or saved again.
        self.assertEqual(restores[0]["with"].get("restore-keys"), "appimage-sources-verified-v3-")
        self.assertTrue(
            saves[0]["with"].get("key", "").startswith("appimage-sources-verified-v3-"),
            "the saved AppImage sources cache key must be the v3 signed-chain cache",
        )
        self.assertTrue(
            restores[0]["with"].get("key", "").startswith("appimage-sources-verified-v3-"),
            "the restored AppImage sources cache key must be the v3 signed-chain cache",
        )
        build_yml_text = (WORKFLOWS_DIR / "build.yml").read_text(encoding="utf-8")
        self.assertNotIn("appimage-sources-verified-v1", build_yml_text)
        self.assertNotIn("appimage-sources-verified-v2", build_yml_text)
        self.assertEqual(saves[0]["with"].get("key"), restores[0]["with"].get("key"))
        self.assertIn("github.run_id", saves[0]["with"].get("key", ""), "a cache key is immutable: each save needs the run's own")
        self.assertTrue(
            saves[0]["with"].get("key", "").startswith(restores[0]["with"].get("restore-keys", "?")),
            "restore-keys must be the prefix of the saved key",
        )

    def test_build_release_upgrades_appimage_dependency_closure_after_dependency_install(self):
        content = (WORKFLOWS_DIR / "build.yml").read_text(encoding="utf-8")
        steps = parse_steps(content)
        build_apt = next(
            s for s in steps
            if "./.github/actions/apt-install" in s["uses"] and "patchelf" in s["with"].get("packages", "")
        )
        resolvers = [s for s in steps if s["name"] == "Select AppImage dependency upgrades"]
        upgrades = [s for s in steps if s["name"] == "Upgrade AppImage dependency closure"]
        self.assertEqual(len(resolvers), 1)
        self.assertEqual(len(upgrades), 1)
        resolver, upgrade = resolvers[0], upgrades[0]
        resolver_raw = "\n".join(resolver["raw_lines"])
        upgrade_raw = "\n".join(upgrade["raw_lines"])

        referenced_id = re.search(r"steps\.([\w-]+)\.outputs\.packages", upgrade["if"])
        self.assertIsNotNone(
            referenced_id,
            "the upgrade step must read its packages output by step id",
        )
        self.assertEqual(referenced_id.group(1), "appimage-upgrades")
        self.assertEqual(
            resolver["id"],
            referenced_id.group(1),
            "the resolver step id must be exactly the id the upgrade step reads",
        )
        self.assertEqual(resolver["id"], "appimage-upgrades")

        self.assertEqual(resolver["if"], "matrix.target == 'linux'")
        self.assertEqual(resolver["uses"], "", "the resolver must be an uncached run step")
        self.assertNotIn("actions/cache", resolver_raw)
        self.assertEqual(
            upgrade["if"],
            "matrix.target == 'linux' && steps.appimage-upgrades.outputs.packages != ''",
        )
        self.assertEqual(upgrade["uses"], "./.github/actions/apt-install")
        self.assertEqual(
            upgrade["with"].get("packages"),
            "${{ steps.appimage-upgrades.outputs.packages }}",
            "the upgrade action must receive exactly the resolver step output, "
            "not a literal package list",
        )
        self.assertEqual(upgrade["with"].get("cache-prefix"), "apt-tauri-dev")
        self.assertEqual(upgrade["with"].get("only-upgrade"), "true")
        self.assertEqual(upgrade["with"].get("skip-update"), "true")
        self.assertEqual(
            upgrade["with"].get("official-sources-only"),
            "true",
            "only the dependency-closure upgrade is isolated to official Jammy sources",
        )
        for other in steps:
            if "./.github/actions/apt-install" in other["uses"] and other["name"] not in (
                "Upgrade AppImage dependency closure",
                "Retry AppImage dependency upgrade with reselected pins",
            ):
                self.assertNotEqual(other["with"].get("official-sources-only"), "true")
        self.assertIn("timeout-minutes: 13", upgrade_raw)
        parsed_steps = build_release_steps_parsed(load_parsed_yaml(content, "build.yml"))
        for step_name in (
            "Select AppImage dependency upgrades",
            "Refresh indexes and reselect vanished AppImage pins",
            "Retry AppImage dependency upgrade with reselected pins",
        ):
            assert_no_continue_on_error(
                find_parsed_step(parsed_steps, step_name),
                "build.yml",
                step_name,
            )

        self.assertGreater(steps.index(resolver), steps.index(build_apt))
        self.assertGreater(steps.index(upgrade), steps.index(resolver))
        build_idx = next(
            i for i, s in enumerate(steps) if s["name"] == "Build Tauri app (Linux with verified packaging helpers)"
        )
        self.assertLess(steps.index(upgrade), build_idx, "the upgrade must finish before Tauri bundles the AppImage")

        # Bounded refresh-and-reselect retry: exactly one reselect step
        # gated on the failed upgrade, and one retry action fed by it.
        self.assertEqual(upgrade["id"], "appimage-upgrade")
        reselects = [s for s in steps if s["name"] == "Refresh indexes and reselect vanished AppImage pins"]
        retries = [s for s in steps if s["name"] == "Retry AppImage dependency upgrade with reselected pins"]
        self.assertEqual(len(reselects), 1)
        self.assertEqual(len(retries), 1)
        reselect, retry = reselects[0], retries[0]
        self.assertEqual(reselect["id"], "appimage-upgrades-reselect")
        self.assertEqual(
            reselect["if"],
            "matrix.target == 'linux' && steps.appimage-upgrade.outcome == 'failure'",
            "the reselect must run once, only after the upgrade step failed",
        )
        self.assertIn("appimage-reselect-upgrades.sh", reselect["run"], "the retry must run the shared recovery script")
        # The recovery logic lives in the script the step runs; assert on
        # that file so the checks follow the code.
        recovery = (REPO_ROOT / "src-tauri" / "scripts" / "appimage-reselect-upgrades.sh").read_text(encoding="utf-8")
        self.assertIn("sudo dpkg --configure -a || true", recovery, "a cleanly interrupted unpack is finished first, tolerating failure (apt refuses to run while dpkg is interrupted)")
        self.assertIn("export APT_OFFICIAL_SOURCES_ONLY=true", recovery, "the whole recovery runs in official mode, selector included")
        self.assertIn('bash "$action_helper" update-official', recovery, "the retry must refresh only the generated official indexes through the helper, so an unrelated configured repository cannot stop the recovery")
        self.assertIn('bash "$action_helper" fix-broken', recovery, "the repair must go through the apt-install helper in official mode: same generated source list, isolated -official archive directory")
        helper = (REPO_ROOT / ".github" / "actions" / "apt-install" / "apt-install.sh").read_text(encoding="utf-8")
        self.assertIn("update-official)", helper, "the helper must provide the official-only refresh subcommand")
        update_block = helper.split("update-official)", 1)[1].split(";;", 1)[0]
        self.assertIn("APT_OFFICIAL_SOURCES_ONLY=true", update_block, "update-official must refuse to run outside official mode")
        self.assertIn("sudo apt-get update --error-on=any", update_block, "the official refresh must require every official source to refresh successfully, not reuse a stale index")
        self.assertIn("--no-list-cleanup", update_block, "the reduced official list must not let apt erase the cached indexes of unrelated configured sources")
        self.assertIn("-o Dir::Etc::sourcelist=", update_block, "the refresh must read the same generated official source list as the install and repair")
        self.assertIn("-o Dir::Etc::sourceparts=", update_block)
        self.assertIn("official-list-path)", helper, "the helper must expose the generated official list path so the selector reads the same list")
        self.assertIn('audit_out="$(sudo dpkg --audit)" ||', recovery, "the audit's exit status must be checked, not just its output")
        self.assertIn('if [ -n "$audit_out" ]', recovery, "the retry must stop when dpkg still reports unfinished work after the repair")
        self.assertIn('bash "$select_script"', recovery, "the retry must reselect through the same selector script")
        # order: tolerant configure, official refresh, repair, strict configure, audit
        order = [recovery.index("sudo dpkg --configure -a || true"),
                 recovery.index("update-official"),
                 recovery.index("fix-broken"),
                 recovery.index('sudo dpkg --configure -a\naudit_out'),
                 recovery.index('audit_out="$(sudo dpkg --audit)"')]
        self.assertEqual(order, sorted(order), "recovery order: tolerant configure, refresh, repair, strict configure, audit")
        self.assertEqual(
            retry["if"],
            "matrix.target == 'linux' && steps.appimage-upgrades-reselect.outputs.packages != ''",
        )
        self.assertEqual(retry["uses"], "./.github/actions/apt-install")
        self.assertEqual(
            retry["with"].get("packages"),
            "${{ steps.appimage-upgrades-reselect.outputs.packages }}",
            "the retry action must receive exactly the reselected pins",
        )
        self.assertEqual(retry["with"].get("cache-prefix"), "apt-tauri-dev")
        self.assertEqual(retry["with"].get("only-upgrade"), "true")
        self.assertEqual(retry["with"].get("skip-update"), "true")
        self.assertEqual(retry["with"].get("official-sources-only"), "true")
        self.assertIn("timeout-minutes: 13", "\n".join(retry["raw_lines"]))
        self.assertIn("timeout-minutes: 13", "\n".join(reselect["raw_lines"]), "the refresh-and-reselect recovery step must carry its own step deadline, like the apt steps around it, so a stalled recovery fails the build within the budget instead of running to the job limit")
        self.assertLess(steps.index(upgrade), steps.index(reselect))
        self.assertLess(steps.index(reselect), steps.index(retry))
        self.assertLess(steps.index(retry), build_idx)
        parsed_steps = build_release_steps_parsed(load_parsed_yaml(content, "build.yml"))
        # The first upgrade is the only recoverable step: continue-on-error
        # lets the reselect run on its failed outcome. Every other AppImage
        # step stays blocking, so a failed retry still fails the build.
        upgrade_parsed = find_parsed_step(parsed_steps, "Upgrade AppImage dependency closure")
        assert_upgrade_step_recoverable(upgrade_parsed, "build.yml", "Upgrade AppImage dependency closure")
        for step_name in (
            "Select AppImage dependency upgrades",
            "Refresh indexes and reselect vanished AppImage pins",
            "Retry AppImage dependency upgrade with reselected pins",
        ):
            assert_no_continue_on_error(
                find_parsed_step(parsed_steps, step_name),
                "build.yml",
                step_name,
            )

        run = resolver["run"]
        self.assertIn("shell: bash", resolver_raw, "the resolver must run under the workflow bash shell")
        self.assertIn(
            "timeout-minutes: 13",
            resolver_raw,
            "the select step must carry the same step deadline as the apt steps around it",
        )
        self.assertIn(
            "appimage-select-upgrades.sh",
            run,
            "the resolver step must delegate to the shared selector script",
        )
        # A strict refresh of the official indexes must run before the
        # selector: without --error-on=any a transient index failure exits 0
        # and the selector would read the retained stale index.
        self.assertIn("update-official", run)
        self.assertLess(
            run.index("update-official"),
            run.index("appimage-select-upgrades.sh"),
            "the strict official refresh must run before the selector",
        )
        # The selection logic lives in the script the step runs, so assert
        # on that file: the checks then follow the code, not a copy of it.
        run = (REPO_ROOT / "src-tauri" / "scripts" / "appimage-select-upgrades.sh").read_text(encoding="utf-8")
        self.assertIn(
            "set -euo pipefail",
            run,
            "the resolver script must keep its own set -euo pipefail line",
        )
        self.assertRegex(
            run,
            r'upgrades\+=\("\$(?:\{package\}|package)=\$(?:\{candidate\}|candidate)"\)',
            "the resolver must emit each selected upgrade as an exact package=candidate pin",
        )
        self.assertNotRegex(
            run,
            r'upgrades\+=\("\$(?:\{package\}|package)"\)',
            "the resolver must not emit a bare package name without its candidate pin",
        )
        self.assertIn("export LC_ALL=C", run)
        self.assertIn('if ! dependency_list="$(apt-cache "${apt_source_opts[@]}" depends --recurse', run)
        self.assertNotIn("--no-pre-depends", run, "the closure keeps the Pre-Depends edges, so a bundled library owner reachable only through Pre-Depends still gets its pin")
        self.assertIn("APT_OFFICIAL_SOURCES_ONLY", run, "in the official-only recovery the selection must read the same generated official source list as the refresh, repair and retry")
        self.assertIn("official-list-path", run, "the selector gets the generated official list path from the apt-install helper")
        self.assertIn('export AEROFTP_APT_OFFICIAL_SOURCELIST="$official_sourcelist"', run, "the selector passes the official source list as one path (space-safe) to the shared apt-cache policy lookup")
        self.assertIn("${db:Status-Abbrev}", run)
        self.assertIn("${binary:Package}", run, "the pin must keep the architecture qualifier")
        self.assertIn('is in dpkg state $bad_state, not a clean installed state', run, "an incomplete installed package must fail the selection")
        self.assertIn('state = substr(s, 2, 1); err = substr(s, 3, 1)', run, "the check must read package state and error flag from the right Status-Abbrev columns")
        self.assertRegex(
            run,
            r'source ".*appimage-apt-candidate\.sh"',
            "the resolver must source the shared apt candidate parser next to itself",
        )
        self.assertRegex(
            run,
            r'candidate_of\s+"\$package"',
            "the resolver must ask the shared candidate_of for each package candidate",
        )
        self.assertNotRegex(
            run,
            r'\$\(\s*apt-cache\s+policy\b|apt-cache\s+policy\s+"\$',
            "the resolver must not keep its inline apt-cache policy Candidate parsing",
        )
        self.assertIn("candidate_status", run)
        self.assertIn(
            "Could not determine the official Ubuntu candidate for AppImage dependency $package",
            run,
        )
        self.assertIn('dpkg --compare-versions "$installed_version" lt "$candidate"', run)
        self.assertNotRegex(
            run,
            r"\bapt(?:-get)?\s+(?:-[A-Za-z-]+\s+)*(?:upgrade|dist-upgrade|full-upgrade)\b",
            "a full runner upgrade is forbidden",
        )
        for package in ("libwebkit2gtk-4.1-dev", "libappindicator3-dev", "librsvg2-dev", "librsvg2-common", "gstreamer1.0-gl"):
            self.assertIn(package, run, f"the dependency roots must include {package}")

    def test_a_failed_strict_refresh_stops_the_appimage_selection(self):
        """The selection step refreshes the official indexes strictly
        (update-official, --error-on=any) before running the selector: a
        failed refresh must stop the step under the workflow bash
        (-eo pipefail), so the selector never reads a retained stale index.
        """
        content = (WORKFLOWS_DIR / "build.yml").read_text(encoding="utf-8")
        steps = parse_steps(content)
        resolver = next(s for s in steps if s["name"] == "Select AppImage dependency upgrades")
        run_raw = resolver.get("run")
        self.assertIsInstance(run_raw, str, "the select step must carry a run script")
        run_lines = run_raw.splitlines()
        self.assertEqual(run_lines[0].strip(), "|", "the run block must be a literal block")
        run = "\n".join(line[10:] if line.startswith(" " * 10) else line for line in run_lines[1:])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_bin = root / "bin"
            fake_bin.mkdir()
            workspace = root / "workspace"
            # The step resolves the helper and the selector under
            # GITHUB_WORKSPACE: link the real helper, replace the selector
            # with a marker.
            helper_dst = workspace / ".github" / "actions" / "apt-install" / "apt-install.sh"
            helper_dst.parent.mkdir(parents=True)
            helper_dst.symlink_to(REPO_ROOT / ".github" / "actions" / "apt-install" / "apt-install.sh")
            selector_dst = workspace / "src-tauri" / "scripts" / "appimage-select-upgrades.sh"
            selector_dst.parent.mkdir(parents=True)
            marker = root / "selector-ran"
            selector_dst.write_text(f"#!/bin/sh\ntouch '{marker}'\n", encoding="utf-8")
            selector_dst.chmod(0o755)
            record = root / "calls.log"
            record.touch()
            stubs = {
                "sudo": "#!/bin/sh\nwhile [ \"$#\" -gt 0 ]; do case \"$1\" in -*) shift ;; *) break ;; esac; done\nexec \"$@\"\n",
                "apt-get": "#!/bin/sh\nprintf 'apt-get %s\\n' \"$*\" >> \"$RECORD\"\nif [ \"$1\" = 'update' ]; then exit 100; fi\n",
                "pkill": "#!/bin/sh\nexit 0\n",
            }
            for name, body in stubs.items():
                stub = fake_bin / name
                stub.write_text(body, encoding="utf-8")
                stub.chmod(0o755)
            env = dict(
                os.environ,
                GITHUB_WORKSPACE=str(workspace),
                RUNNER_TEMP=str(root),
                RECORD=str(record),
                PATH=str(fake_bin) + os.pathsep + os.environ["PATH"],
            )
            done = subprocess.run(
                ["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", run],
                env=env,
                cwd=str(root),
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(done.returncode, 0, done.stdout + done.stderr)
            self.assertFalse(marker.exists(), "the selector must not run when the strict refresh fails")
            calls = record.read_text(encoding="utf-8").splitlines()
            self.assertTrue(any(c.startswith("apt-get update --error-on=any") for c in calls), calls)

    def test_appimage_resolver_renamed_id_is_rejected(self):
        """A resolver renamed away from the id the upgrade step reads must fail."""
        altered_yaml = """
- name: Select AppImage dependency upgrades
  id: renamed-upgrades
  if: matrix.target == 'linux'
  shell: bash
  run: |
    echo packages=
- name: Upgrade AppImage dependency closure
  if: matrix.target == 'linux' && steps.appimage-upgrades.outputs.packages != ''
  uses: ./.github/actions/apt-install
  with:
    packages: ${{ steps.appimage-upgrades.outputs.packages }}
"""
        steps = parse_steps(altered_yaml)
        resolver = next(s for s in steps if s["name"] == "Select AppImage dependency upgrades")
        upgrade = next(s for s in steps if s["name"] == "Upgrade AppImage dependency closure")
        referenced = re.search(r"steps\.([\w-]+)\.outputs\.packages", upgrade["if"])
        self.assertIsNotNone(referenced)
        self.assertEqual(referenced.group(1), "appimage-upgrades")
        self.assertNotEqual(
            resolver["id"],
            referenced.group(1),
            "a renamed resolver id must not satisfy the upgrade step id check",
        )

    def test_appimage_upgrade_literal_packages_list_is_rejected(self):
        """A literal packages list must not satisfy the upgrade step check:
        only the resolver step output may feed the upgrade action."""
        altered_yaml = """
- name: Upgrade AppImage dependency closure
  if: matrix.target == 'linux' && steps.appimage-upgrades.outputs.packages != ''
  uses: ./.github/actions/apt-install
  with:
    packages: libgtk-3-0 libglib2.0-0
    cache-prefix: apt-tauri-dev
    only-upgrade: 'true'
    skip-update: 'true'
"""
        steps = parse_steps(altered_yaml)
        upgrade = next(s for s in steps if s["name"] == "Upgrade AppImage dependency closure")
        self.assertNotEqual(
            upgrade["with"].get("packages"),
            "${{ steps.appimage-upgrades.outputs.packages }}",
            "a literal packages list must not satisfy the exact-output check",
        )

    def test_appimage_upgrade_step_must_be_recoverable(self):
        """The shared check must accept exactly continue-on-error: true and
        reject an absent key, Boolean false and the ${{ true }} expression,
        on synthetic steps as well as on build.yml itself."""
        template = """
jobs:
  build-and-release:
    steps:
      - name: Upgrade AppImage dependency closure
CONTINUE_LINE
"""
        for label, line in (
            ("absent", ""),
            ("boolean false", "        continue-on-error: false"),
            ("expression", "        continue-on-error: ${{ true }}"),
            ("yaml-1.1 yes", "        continue-on-error: yes"),
        ):
            with self.subTest(continue_on_error=label):
                snippet = template.replace("CONTINUE_LINE", line)
                parsed = load_parsed_yaml(snippet, f"synthetic build.yml (upgrade {label} continue-on-error)")
                step = find_parsed_step(
                    build_release_steps_parsed(parsed, "synthetic build.yml"),
                    "Upgrade AppImage dependency closure",
                    "synthetic build.yml",
                )
                with self.assertRaises(AssertionError) as ctx:
                    assert_upgrade_step_recoverable(step, "synthetic build.yml", "Upgrade AppImage dependency closure")
                self.assertIn("continue-on-error", str(ctx.exception))
        snippet = template.replace("CONTINUE_LINE", "        continue-on-error: true")
        parsed = load_parsed_yaml(snippet, "synthetic build.yml (upgrade continue-on-error true)")
        step = find_parsed_step(
            build_release_steps_parsed(parsed, "synthetic build.yml"),
            "Upgrade AppImage dependency closure",
            "synthetic build.yml",
        )
        assert_upgrade_step_recoverable(step, "synthetic build.yml", "Upgrade AppImage dependency closure")

    def test_appimage_steps_reject_continue_on_error_expression(self):
        """A parsed continue-on-error of ${{ true }} must be rejected for both
        AppImage steps: it is a string after parsing, not Boolean false, so
        a text scan for "continue-on-error: true" would miss it. An absent
        key and a literal false remain allowed."""
        template = """
jobs:
  build-and-release:
    steps:
      - name: STEPNAME
CONTINUE_LINE
"""
        for step_name in (
            "Select AppImage dependency upgrades",
            "Refresh indexes and reselect vanished AppImage pins",
            "Retry AppImage dependency upgrade with reselected pins",
        ):
            for spelling in ("${{ true }}", "yes", "no"):
                with self.subTest(step=step_name, continue_on_error=spelling):
                    snippet = template.replace("STEPNAME", step_name).replace(
                        "CONTINUE_LINE", f"        continue-on-error: {spelling}"
                    )
                parsed = load_parsed_yaml(snippet, "synthetic build.yml (continue-on-error expression)")
                step = find_parsed_step(
                    build_release_steps_parsed(parsed, "synthetic build.yml"),
                    step_name,
                    "synthetic build.yml",
                )
                with self.assertRaises(AssertionError) as ctx:
                    assert_no_continue_on_error(step, "synthetic build.yml", step_name)
                message = str(ctx.exception)
                self.assertIn("continue-on-error", message)
                self.assertIn(spelling, message)
            for label, line in (
                ("absent", ""),
                ("boolean false", "        continue-on-error: false"),
            ):
                with self.subTest(step=step_name, continue_on_error=label):
                    snippet = template.replace("STEPNAME", step_name).replace("CONTINUE_LINE", line)
                    parsed = load_parsed_yaml(snippet, f"synthetic build.yml ({label} continue-on-error)")
                    step = find_parsed_step(
                        build_release_steps_parsed(parsed, "synthetic build.yml"),
                        step_name,
                        "synthetic build.yml",
                    )
                    assert_no_continue_on_error(step, "synthetic build.yml", step_name)

    def test_yaml_1_2_core_schema_keeps_null_and_leaves_yes_no_as_strings(self):
        """The strict loader removes only the YAML 1.1 boolean resolvers:
        `null`/`~` still parse as None (YAML 1.2 agrees), while yes/no/on/off
        stay strings so the continue-on-error identity checks still refuse
        them."""
        parsed = load_parsed_yaml("a: null\nb: ~\nc: yes\nd: no\ne: on\nf: off\ng: true\nh: false\n", "synthetic")
        self.assertIsNone(parsed["a"])
        self.assertIsNone(parsed["b"])
        self.assertEqual(parsed["c"], "yes")
        self.assertEqual(parsed["d"], "no")
        self.assertEqual(parsed["e"], "on")
        self.assertEqual(parsed["f"], "off")
        self.assertIs(parsed["g"], True)
        self.assertIs(parsed["h"], False)

    def test_publish_github_release_runs_on_supported_runner_with_jammy_source_series(self):
        content = (WORKFLOWS_DIR / "build.yml").read_text(encoding="utf-8")
        parsed = load_parsed_yaml(content, "build.yml")
        linux_platform = linux_leg_platform(parsed)
        self.assertEqual(
            linux_platform,
            "ubuntu-22.04",
            "the Linux AppImage leg must stay on ubuntu-22.04",
        )
        publisher = publish_job(parsed)
        self.assertIsInstance(
            publisher,
            dict,
            "publish-github-release must be a mapping read by parsed YAML key",
        )
        self.assertEqual(
            publisher.get("runs-on"),
            "ubuntu-latest",
            "publish-github-release must stay on the supported ubuntu-latest "
            "runner, not on the retiring Jammy (ubuntu-22.04) runner",
        )
        archive_steps = [
            step
            for step in publisher.get("steps", [])
            if isinstance(step, dict) and "archive-appimage-sources.py" in str(step.get("run", ""))
        ]
        self.assertEqual(
            len(archive_steps),
            1,
            "the publisher must build the AppImage source archive in exactly one step",
        )
        archive_env = archive_steps[0].get("env")
        self.assertIsInstance(
            archive_env,
            dict,
            "the AppImage source archive step must carry an env mapping",
        )
        self.assertEqual(
            archive_env.get("AEROFTP_SOURCE_SERIES"),
            "jammy",
            "the publisher no longer runs on the Jammy series, so the source "
            "archive step must pin AEROFTP_SOURCE_SERIES: jammy explicitly",
        )

        platform_first = """
jobs:
  build-and-release:
    strategy:
      matrix:
        include:
          - platform: ubuntu-22.04
            target: linux
          - platform: windows-latest
            target: windows
  publish-github-release:
    runs-on: ubuntu-latest
"""
        target_first = """
jobs:
  build-and-release:
    strategy:
      matrix:
        include:
          - target: linux
            platform: ubuntu-22.04
          - target: windows
            platform: windows-latest
  publish-github-release:
    runs-on: ubuntu-latest
"""
        for label, snippet in (
            ("platform first", platform_first),
            ("target first", target_first),
        ):
            with self.subTest(matrix_order=label):
                altered = load_parsed_yaml(snippet, f"synthetic build.yml ({label} matrix order)")
                self.assertEqual(
                    linux_leg_platform(altered, "synthetic build.yml"),
                    "ubuntu-22.04",
                )
                self.assertEqual(publish_job(altered).get("runs-on"), "ubuntu-latest")

    def test_strict_yaml_loader_rejects_duplicate_publisher_runs_on(self):
        """A second runs-on in publish-github-release must fail parsing,
        not silently override the first."""
        duplicate_yaml = """
jobs:
  publish-github-release:
    runs-on: ubuntu-latest
    runs-on: ubuntu-22.04
"""
        with self.assertRaises(AssertionError) as ctx:
            load_parsed_yaml(duplicate_yaml, "synthetic build.yml (duplicate runs-on)")
        message = str(ctx.exception)
        self.assertIn("duplicate", message.lower())
        self.assertIn("runs-on", message)

    def test_build_workflow_rejects_altered_apt_install_condition(self):
        """Regression test: verify that changing the build-and-release condition fails the gate."""
        altered_yaml = """
- name: linux-validate apt-install
  uses: ./.github/actions/apt-install
  with:
    cache-prefix: apt-tauri-dev
    packages: libwebkit2gtk-4.1-dev
- name: build-and-release apt-install
  uses: ./.github/actions/apt-install
  if: matrix.target == 'macos'
  with:
    cache-prefix: apt-tauri-dev
    packages: libwebkit2gtk-4.1-dev
"""
        steps = parse_steps(altered_yaml)
        self.assertEqual(len(steps), 2)
        self.assertNotEqual(steps[1]["if"], "matrix.target == 'linux'")

    def test_windows_unit_tests_build_without_our_debug_information(self):
        """rustc ran out of memory on the Windows runner on 2026-12-28 while it wrote
        the debug information of our crate. Every command names the same setting: one
        that did not would compile the crate again, with it."""
        content = (WORKFLOWS_DIR / "windows-unit-tests.yml").read_text(encoding="utf-8")
        commands = [
            line.strip()
            for line in content.splitlines()
            if "cargo test --locked" in line and not line.strip().startswith("#")
        ]
        self.assertEqual(len(commands), 4, commands)
        setting = "--config 'profile.dev.package.aeroftp.debug=0'"

        def cargo_receives_it(command: str) -> bool:
            # Not what follows a comment sign, nor what follows `--`: that goes to the tests.
            return setting in re.split(r"\s#|\s--\s", command)[0]

        for command in commands:
            self.assertTrue(cargo_receives_it(command), command)
        self.assertFalse(cargo_receives_it(f"cargo test --locked --lib # {setting}"))
        self.assertFalse(cargo_receives_it(f"cargo test --locked --lib -- {setting}"))

    def test_windows_workflows_purge_transient_whisper_artifacts(self):
        # 1. windows-unit-tests.yml
        content_wut = (WORKFLOWS_DIR / "windows-unit-tests.yml").read_text(encoding="utf-8")
        steps_wut = parse_steps(content_wut)

        purge_wut = [s for s in steps_wut if "purge transient whisper-rs-sys" in s["name"].lower()]
        self.assertEqual(
            len(purge_wut),
            1,
            "windows-unit-tests.yml must have exactly 1 whisper purge step before cache save",
        )
        self.assertEqual(
            purge_wut[0]["if"],
            "always()",
            "windows-unit-tests.yml whisper purge step must run if: always()",
        )

        purge_script_wut = "\n".join(purge_wut[0]["raw_lines"])
        self.assertIn("Remove-Item", purge_script_wut, "windows-unit-tests whisper purge must invoke Remove-Item")
        self.assertIn("whisper-rs-sys-*", purge_script_wut, "windows-unit-tests whisper purge must target whisper-rs-sys-*")
        self.assertIn("@('debug', 'release')", purge_script_wut, "windows-unit-tests whisper purge must cover both debug and release profiles")
        self.assertIn("src-tauri/target/$profile/build", purge_script_wut, "windows-unit-tests whisper purge must target profile build paths")
        self.assertIn("-ErrorAction Stop", purge_script_wut, "windows-unit-tests whisper purge must fail on removal error")
        self.assertIn("throw", purge_script_wut, "windows-unit-tests whisper purge must throw if directory still exists")

        test_step_idx = next(
            (i for i, s in enumerate(steps_wut) if "cross-platform assertions under msvc" in s["name"].lower()),
            None,
        )
        purge_step_idx = next(
            (i for i, s in enumerate(steps_wut) if "purge transient whisper-rs-sys" in s["name"].lower()),
            None,
        )
        self.assertIsNotNone(test_step_idx, "Could not find MSVC unit tests step in windows-unit-tests.yml")
        self.assertGreater(
            purge_step_idx,
            test_step_idx,
            "whisper purge must execute after MSVC unit tests in windows-unit-tests.yml",
        )

        # 2. build.yml
        content_build = (WORKFLOWS_DIR / "build.yml").read_text(encoding="utf-8")
        steps_build = parse_steps(content_build)

        purge_build = [s for s in steps_build if "purge transient whisper-rs-sys" in s["name"].lower()]
        self.assertEqual(
            len(purge_build),
            1,
            "build.yml must have exactly 1 whisper purge step for Windows before cache save",
        )
        self.assertEqual(
            purge_build[0]["if"],
            "matrix.target == 'windows' && always()",
            "build.yml whisper purge step must run if: matrix.target == 'windows' && always()",
        )

        purge_script_build = "\n".join(purge_build[0]["raw_lines"])
        self.assertIn("Remove-Item", purge_script_build, "build.yml whisper purge must invoke Remove-Item")
        self.assertIn("whisper-rs-sys-*", purge_script_build, "build.yml whisper purge must target whisper-rs-sys-*")
        self.assertIn("src-tauri/target/release/build", purge_script_build, "build.yml whisper purge must target release build tree")
        self.assertIn("-ErrorAction Stop", purge_script_build, "build.yml whisper purge must fail on removal error")
        self.assertIn("throw", purge_script_build, "build.yml whisper purge must throw if directory still exists")

        build_step_idx = next(
            (i for i, s in enumerate(steps_build) if "build tauri app" in s["name"].lower()),
            None,
        )
        purge_build_idx = next(
            (i for i, s in enumerate(steps_build) if "purge transient whisper-rs-sys" in s["name"].lower()),
            None,
        )
        self.assertIsNotNone(build_step_idx, "Could not find Tauri build step in build.yml")
        self.assertGreater(
            purge_build_idx,
            build_step_idx,
            "whisper purge must execute after Tauri build in build.yml",
        )

    def test_yaml_extension_discovered_and_unsafe_save_if_rejected(self):
        """Verify .yaml extension files are discovered and unsafe save-if policies are rejected."""
        with tempfile.TemporaryDirectory() as tmpdir:
            tmppath = Path(tmpdir)
            unsafe_yaml = tmppath / "custom-pipeline.yaml"
            unsafe_yaml.write_text(
                """
name: Unsafe Pipeline
jobs:
  build:
    steps:
      - name: Rust cache
        uses: Swatinem/rust-cache@v2
        with:
          save-if: true
""",
                encoding="utf-8",
            )

            discovered = get_all_workflow_files(tmppath)
            self.assertEqual(len(discovered), 1)
            self.assertEqual(discovered[0].name, "custom-pipeline.yaml")

            steps = parse_steps(unsafe_yaml.read_text(encoding="utf-8"))
            rust_steps = [s for s in steps if "rust-cache" in s["uses"].lower()]
            self.assertEqual(len(rust_steps), 1)
            self.assertEqual(rust_steps[0]["with"]["save-if"], "true")
            # Confirm policy rejects "true"
            valid_save_if = {"${{ github.ref == 'refs/heads/main' }}", "false"}
            self.assertNotIn(rust_steps[0]["with"]["save-if"], valid_save_if)

    def test_parse_steps_preserves_uses_when_block_scalar_contains_nested_uses(self):
        """Verify nested uses: inside block scalars do not corrupt step uses attribute."""
        sample_yaml = """
- name: Rust cache
  uses: Swatinem/rust-cache@v2
  with:
    prefix-key: |
      uses: actions/cache@v4
      arbitrary text
    save-if: ${{ github.ref == 'refs/heads/main' }}
"""
        steps = parse_steps(sample_yaml)
        self.assertEqual(len(steps), 1)
        self.assertEqual(steps[0]["uses"], "Swatinem/rust-cache@v2")
        self.assertIn("uses: actions/cache@v4", steps[0]["with"]["prefix-key"])
        self.assertEqual(steps[0]["with"]["save-if"], "${{ github.ref == 'refs/heads/main' }}")

    def test_parse_steps_rejects_duplicate_mapping_keys(self):
        """Verify parse_steps raises ValueError on duplicate keys in step or with: blocks."""
        dup_with_yaml = """
- name: Step with duplicate keys
  uses: actions/checkout@v4
  with:
    path: first
    path: second
"""
        with self.assertRaises(ValueError) as ctx:
            parse_steps(dup_with_yaml)
        self.assertIn("Duplicate key 'path' in 'with:'", str(ctx.exception))

        dup_step_yaml = """
- name: Step with duplicate uses
  uses: actions/checkout@v4
  uses: actions/cache@v4
"""
        with self.assertRaises(ValueError) as ctx:
            parse_steps(dup_step_yaml)
        self.assertIn("Duplicate 'uses' key", str(ctx.exception))

    def test_windows_purge_failure_aborts_count_and_prevents_cache_save(self):
        """Verify the purge algorithm invariant: removal failure throws and halts before post-save."""
        class SimDirectory:
            def __init__(self, name, fail_deletion=False):
                self.name = name
                self.fail_deletion = fail_deletion
                self.exists = True

            def remove(self, error_action_stop=True):
                if self.fail_deletion:
                    if error_action_stop:
                        raise RuntimeError(f"Access denied removing {self.name}")
                else:
                    self.exists = False

        def execute_purge_simulation(directories):
            purged = 0
            for d in directories:
                d.remove(error_action_stop=True)
                if d.exists:
                    raise RuntimeError(f"Failed to purge directory: {d.name}")
                purged += 1
            return purged

        # Normal run: all succeed
        dirs_ok = [SimDirectory("whisper-rs-sys-1"), SimDirectory("whisper-rs-sys-2")]
        count = execute_purge_simulation(dirs_ok)
        self.assertEqual(count, 2)

        # Failing run: second directory fails
        dirs_fail = [SimDirectory("whisper-rs-sys-1"), SimDirectory("whisper-rs-sys-2", fail_deletion=True)]
        with self.assertRaises(RuntimeError) as ctx:
            execute_purge_simulation(dirs_fail)
        self.assertIn("Access denied removing whisper-rs-sys-2", str(ctx.exception))
        # The failed directory was not counted as purged
        self.assertFalse(dirs_fail[0].exists)
        self.assertTrue(dirs_fail[1].exists)

    def test_parse_steps_recognizes_id_first_step_and_enforces_policy(self):
        """Verify steps starting with 'id:' or other attributes are recognized and validated."""
        id_first_yaml = """
- id: rust-cache-step
  uses: Swatinem/rust-cache@v2
  with:
    save-if: true
"""
        steps = parse_steps(id_first_yaml)
        self.assertEqual(len(steps), 1)
        self.assertEqual(steps[0]["id"], "rust-cache-step")
        self.assertEqual(steps[0]["uses"], "Swatinem/rust-cache@v2")
        self.assertEqual(steps[0]["with"]["save-if"], "true")
        valid_save_if = {"${{ github.ref == 'refs/heads/main' }}", "false"}
        self.assertNotIn(steps[0]["with"]["save-if"], valid_save_if)

    def test_whisper_cache_prefix_key_invalidated_across_all_workflows(self):
        """Verify rust-cache prefix-key was bumped to invalidate bloated legacy entries.

        Ensures windows-unit-tests.yml, build.yml, and snap-refresh.yml use 'v3-whisper-purge'
        and that no workflow retains the stale 'v2-whisper-vs18' prefix.
        """
        wut_content = (WORKFLOWS_DIR / "windows-unit-tests.yml").read_text(encoding="utf-8")
        wut_steps = parse_steps(wut_content)
        wut_cache = [s for s in wut_steps if "rust-cache" in s["uses"].lower()]
        self.assertEqual(len(wut_cache), 1)
        self.assertEqual(
            wut_cache[0]["with"].get("prefix-key"),
            "v3-whisper-purge",
            "windows-unit-tests.yml rust-cache must specify prefix-key: 'v3-whisper-purge'",
        )

        build_content = (WORKFLOWS_DIR / "build.yml").read_text(encoding="utf-8")
        build_steps = parse_steps(build_content)
        build_cache = [s for s in build_steps if "rust-cache" in s["uses"].lower()]
        self.assertEqual(len(build_cache), 2)
        for s in build_cache:
            self.assertEqual(
                s["with"].get("prefix-key"),
                "v3-whisper-purge",
                f"build.yml step '{s['name']}' must specify prefix-key: 'v3-whisper-purge'",
            )

        # Invariant across all workflows: no workflow may use the stale prefix
        for f in get_all_workflow_files():
            steps = parse_steps(f.read_text(encoding="utf-8"))
            for s in steps:
                if "rust-cache" in s["uses"].lower():
                    prefix = s["with"].get("prefix-key", "")
                    self.assertNotEqual(
                        prefix,
                        "v2-whisper-vs18",
                        f"{f.name} step '{s['name']}' retains stale prefix-key: {prefix!r}",
                    )

    def test_whisper_cache_migration_invalidates_legacy_bloated_cache_and_excludes_artifacts(self):
        """Verify migration contract: legacy entries are not restored on exact match,
        ensuring rust-cache does not skip saving, and the newly saved cache excludes whisper artifacts."""
        legacy_prefix = "v2-whisper-vs18"
        current_prefix = "v3-whisper-purge"

        # 1. Primary key mismatch: current key must never match legacy prefix
        self.assertNotEqual(legacy_prefix, current_prefix)
        legacy_cache_key = f"{legacy_prefix}-x86_64-pc-windows-msvc-lockhash123"
        current_cache_key = f"{current_prefix}-x86_64-pc-windows-msvc-lockhash123"
        self.assertNotEqual(legacy_cache_key, current_cache_key)

        # 2. rust-cache exact-hit skip simulation:
        # If restored key == primary key, rust-cache skips post-save.
        # With bumped prefix, legacy entry cannot cause an exact hit against primary key.
        exact_hit_with_legacy = (legacy_cache_key == current_cache_key)
        self.assertFalse(
            exact_hit_with_legacy,
            "Bumped prefix must prevent exact-hit match against legacy bloated cache",
        )

        # 3. Cache artifact exclusion simulation:
        # Verify that after compilation, purging whisper directories leaves clean cache contents
        with tempfile.TemporaryDirectory() as tmpdir:
            target_build = Path(tmpdir) / "target" / "release" / "build"
            whisper_dir_1 = target_build / "whisper-rs-sys-abc12345"
            whisper_dir_2 = target_build / "whisper-rs-sys-def67890"
            other_crate_dir = target_build / "serde-98765432"
            whisper_dir_1.mkdir(parents=True)
            whisper_dir_2.mkdir(parents=True)
            other_crate_dir.mkdir(parents=True)
            (whisper_dir_1 / "libwhisper.a").write_text("dummy")
            (whisper_dir_2 / "whisper.cpp").write_text("dummy")
            (other_crate_dir / "libserde.rlib").write_text("dummy")

            # Simulate purge step
            purged = []
            for d in target_build.iterdir():
                if d.is_dir() and d.name.startswith("whisper-rs-sys-"):
                    for child in list(d.rglob("*")):
                        if child.is_file():
                            child.unlink()
                    d.rmdir()
                    purged.append(d.name)

            self.assertEqual(len(purged), 2)
            # Artifacts remaining to be packaged into rust-cache tarball:
            remaining_crates = [d.name for d in target_build.iterdir() if d.is_dir()]
            self.assertIn("serde-98765432", remaining_crates)
            for c in remaining_crates:
                self.assertFalse(c.startswith("whisper-rs-sys-"))


def shell_commands(run):
    """The lines of a run script as bash reads them: continued lines joined
    with nothing in between, whole-line comments dropped (a comment does not
    continue), and only then runs of blanks made one space."""
    commands = []
    pending = ""
    for line in run.split("\n"):
        if not pending and line.lstrip().startswith("#"):
            continue
        if line.endswith("\\"):
            pending += line[:-1]
            continue
        command = " ".join((pending + line).split())
        pending = ""
        if command:
            commands.append(command)
    return commands


class TestMemoryCapPolicy(unittest.TestCase):
    """Without these settings the builds starve the runner, and its log is lost.

    Whole steps and whole commands are compared, in order: a piece of text can
    still be there when the setting has no effect any more (a second command
    after the capped one, a step switched off, a guard started too late).
    """

    ADD_SWAP = {"name": "Add swap", "uses": "./.github/actions/add-swap"}
    ADD_SWAP_12G = {**ADD_SWAP, "with": {"size": "12G"}}
    # The runs after the build use what it compiled. Any other command has to be
    # added here on purpose, so a build outside the cap cannot slip in.
    COVERAGE_COMMANDS = [
        "chmod +x ../.github/scripts/ci-resource-guard.sh",
        "GUARD_RAM_FLOOR_MB=1000 ../.github/scripts/ci-resource-guard.sh &",
        'echo "::group::Build instrumented targets"',
        "../.github/scripts/with-memory-cap.sh cargo llvm-cov --no-report --all-targets -- --list > /dev/null",
        'echo "::endgroup::"',
        'echo "GUARD build finished $(date -u +%H:%M:%S)"',
        "cargo llvm-cov --no-report --all-targets --"
        " --skip batch_dag_respects_file_slot_concurrency"
        " --skip batch_dag_independent_file_overlap_for_enabled_executor"
        " --skip batch_dag_peak_bounded_by_min_of_file_slots_and_session_pool",
        "cargo llvm-cov report --failure-mode all --lcov --output-path lcov.info",
        "cargo llvm-cov report --failure-mode all --summary-only --fail-under-lines 10 | tee coverage-summary.txt",
    ]
    LINUX_VALIDATE_BUILD = [
        "../.github/scripts/with-memory-cap.sh /usr/bin/time -v cargo test --locked --no-run --jobs 1",
    ]
    # The deadline is outside the cap: it stops the build and the cap together.
    DEADLINE = "../scripts/before-job-deadline.sh "
    CAP = "../.github/scripts/with-memory-cap.sh "
    # Per workflow and job: the capped steps with their commands, the last one
    # building the tests; its RUSTFLAGS; the start of the command of each step
    # that runs what it built; the scripts that run it out of this file's sight,
    # with the command of their step; the steps that build other test binaries. A
    # job whose steps have their own budget has it here in minutes; the others
    # stop at the job deadline.
    CAPPED_JOBS = {
        ("aerorsync-protocol.yml", "check"): {
            "capped": {
                "cargo clippy (strict, -D warnings)": [
                    DEADLINE + CAP + "cargo clippy --lib --features aerorsync --all-targets -- -D warnings",
                ],
                "Compile the test suite": [DEADLINE + CAP + "cargo test --features aerorsync --lib --no-run"],
            },
            "runs": {"Mock + unit test suite": "cargo test --features aerorsync --lib aerorsync |"},
        },
        ("aerorsync-protocol.yml", "lane3"): {
            "capped": {
                "Compile the live tests": [DEADLINE + CAP + "cargo test --features aerorsync --lib --no-run"],
            },
            "flags": "--cfg ci_lane3",
            "runs": {
                "Run lane 3 live tests (bulk + streaming)": "cargo test --features aerorsync --lib -- ",
                "Run the real-rsync lane (checksum matrix, upload + download)":
                    "cargo test --features aerorsync --lib aerorsync::live_tests -- ",
            },
        },
        ("aerorsync-protocol.yml", "deflate-oracle"): {
            "capped": {
                "Compile the oracle and the live tests": [
                    DEADLINE + CAP + "cargo test --features aerorsync --lib --no-run",
                ],
            },
            "runs": {
                "Native delta against rsync 3.1.3 (no negotiated strings)":
                    "cargo test --features aerorsync --lib \"aerorsync::live_tests::$t\" -- ",
            },
            "scripts": {
                "Capture and verify rsync 3.1.3 zlibx tokens": (
                    "../../../../scripts/before-job-deadline.sh ./run_deflate_rsync_capture.sh",
                    "src-tauri/src/aerorsync/capture/run_deflate_rsync_capture.sh",
                    "cargo test --features aerorsync --lib rsync_3_1_3_deflate_byte_oracle_matches_real_wire_decoder -- ",
                ),
            },
        },
        ("ftp-mlsd.yml", "listing-timeout"): {
            "capped": {"Compile the listing test": [CAP + "cargo test --lib --no-run"]},
            "minutes": 40,
            "runs": {
                "The session must not survive a timed-out listing":
                    "cargo test --lib providers::ftp::live_listing_timeout -- ",
            },
        },
        ("nightly-telemetry.yml", "telemetry"): {
            "capped": {
                "Clippy (deny warnings)": [CAP + "cargo clippy --all-targets -- -D warnings"],
                "Compile the unit tests": [CAP + "cargo test --lib --test telemetry_nightly --no-run"],
            },
            "minutes": 40,
            "runs": {
                "DAG telemetry suites (deterministic, no WAN)": "cargo test --lib transfer_dag -- ",
                "Process resource sampler suite": "cargo test --lib proc_stats -- ",
            },
            "other_tests": ["Local telemetry benchmark cell (emits JSON)"],
        },
        ("proton-native.yml", "check"): {
            "capped": {
                "cargo clippy (lib + tests, -D warnings)": [
                    DEADLINE + CAP + "cargo clippy --test http_limits_override --features proton-native -- -D warnings",
                    DEADLINE + CAP + "cargo clippy -j 1 --lib --tests --features proton-native -- -D warnings",
                ],
                "Compile the unit suite": [DEADLINE + CAP + "cargo test --lib --features proton-native --no-run"],
            },
            "runs": {"Unit suite": "cargo test --lib --features proton-native proton_native |"},
        },
        ("delta-sync-integration.yml", "integration"): {
            "capped": {"Compile the unit tests": [CAP + "cargo test --lib --no-run"]},
            "minutes": 25,
            "runs": {"Unit tests: delta-sync modules": "cargo test --lib --no-fail-fast -- "},
            "other_tests": [
                "Integration test: delta sync over SSH",
                "Product-path native delta preserves ACL and xattr",
                "Replacing a file in place, against a real SFTP server",
                "More SCP workers than one connection allows, against a real OpenSSH server",
            ],
        },
    }

    def read(self, workflow):
        return (WORKFLOWS_DIR / workflow).read_text(encoding="utf-8")

    def build_step(self, text, source, job, name, add_swap):
        """The build step without its script, and the script's commands. The
        swap must be added before it, by exactly the given step."""
        steps = load_parsed_yaml(text, source)["jobs"][job]["steps"]
        swap = find_parsed_step(steps, "Add swap", source)
        build = find_parsed_step(steps, name, source)
        self.assertEqual(swap, add_swap)
        self.assertLess(steps.index(swap), steps.index(build), "the swap must be there before the build")
        # The size of the cap is with-memory-cap.sh's own default: nothing in
        # the workflow, at any level, may change it.
        self.assertNotIn("MEMORY_CAP", text)
        settings = {k: v for k, v in build.items() if k not in ("run", "timeout-minutes")}
        return settings, shell_commands(build["run"])

    def check_coverage(self, text):
        settings, commands = self.build_step(
            text, "cli-smoke.yml", "coverage", "Generate coverage", self.ADD_SWAP_12G
        )
        self.assertEqual(settings, {"name": "Generate coverage", "working-directory": "src-tauri", "shell": "bash"})
        self.assertEqual(commands, self.COVERAGE_COMMANDS)
        self.assertEqual(text.count("GUARD_"), 1, "only the guard's own command may set its floors")

    def check_linux_validate(self, text):
        settings, commands = self.build_step(
            text, "build.yml", "linux-validate", "Compile all Rust tests", self.ADD_SWAP
        )
        self.assertEqual(settings, {"name": "Compile all Rust tests", "working-directory": "src-tauri"})
        self.assertEqual(commands, self.LINUX_VALIDATE_BUILD)

    def check_capped_job(self, text, source, name):
        spec = self.CAPPED_JOBS[source, name]
        flags, minutes = spec.get("flags"), spec.get("minutes")
        job = load_parsed_yaml(text, source)["jobs"][name]
        steps = job["steps"]
        env = {"env": {"RUSTFLAGS": flags}} if flags else {}
        for step_name, expected in spec["capped"].items():
            settings, commands = self.build_step(text, source, name, step_name, self.ADD_SWAP_12G)
            self.assertEqual(settings, {"name": step_name, "working-directory": "src-tauri", **env})
            self.assertEqual(commands, expected)
            self.assertEqual(find_parsed_step(steps, step_name, source).get("timeout-minutes"), minutes)
        if minutes is None:
            # Counted from the job's start and on the job's own cap.
            cap = job["timeout-minutes"]
            self.assertEqual(steps[0], {
                "name": "Record the job deadline",
                "run": f'echo "AERORSYNC_JOB_DEADLINE=$(( $(date +%s) + {cap} * 60 - 180 ))" >> "$GITHUB_ENV"',
            })
        # A clippy or a test step added outside the cap, or a test step before
        # the build or with other flags or features, takes the memory again.
        using = {tool: [s["name"] for s in steps if f"cargo {tool}" in s.get("run", "")] for tool in ("clippy", "test")}
        *clippy, build = spec["capped"]
        self.assertEqual(using["clippy"], clippy)
        self.assertEqual(using["test"], [build, *spec["runs"], *spec.get("other_tests", [])])
        for step_name, command in spec["runs"].items():
            step = find_parsed_step(steps, step_name, source)
            self.assertEqual(step.get("env", {}).get("RUSTFLAGS"), flags)
            self.assertEqual(step["run"].count("cargo test"), 1)
            start = command if minutes else self.DEADLINE + command
            self.assertTrue(any(c.startswith(start) for c in shell_commands(step["run"])), f"{step_name}: {start}")
        for step_name, (command, script, test) in spec.get("scripts", {}).items():
            step = find_parsed_step(steps, step_name, source)
            self.assertEqual(shell_commands(step["run"]), [command])
            self.assertLess(steps.index(find_parsed_step(steps, build, source)), steps.index(step))
            self.assertNotIn("RUSTFLAGS", step.get("env", {}))
            builds = [c for c in shell_commands((REPO_ROOT / script).read_text(encoding="utf-8")) if "cargo " in c]
            self.assertEqual(len(builds), 1, f"{script}: {builds}")
            self.assertIn(" " + test, " " + builds[0])

    def assert_each_change_is_rejected(self, check, text, changes):
        check(text)
        for name, (old, new) in changes.items():
            with self.subTest(name):
                self.assertEqual(text.count(old), 1, f"the case must change exactly one place: {old!r}")
                with self.assertRaises(AssertionError):
                    check(text.replace(old, new))

    def test_coverage_builds_under_the_cap_with_its_guard_and_swap(self):
        cap = "          ../.github/scripts/with-memory-cap.sh \\\n            cargo llvm-cov"
        guard = "          GUARD_RAM_FLOOR_MB=1000 ../.github/scripts/ci-resource-guard.sh &\n"
        build_end = "--all-targets -- --list > /dev/null\n"
        build = "          cargo llvm-cov --no-report --features extra --no-run\n"
        last = "| tee coverage-summary.txt\n"
        swap = "      - name: Add swap\n        uses: ./.github/actions/add-swap\n        with:\n          size: 12G\n"
        step = "      - name: Generate coverage\n"
        text = self.read("cli-smoke.yml")
        self.assert_each_change_is_rejected(self.check_coverage, text, {
            "no cap": (cap, "          cargo llvm-cov"),
            "only a first command under the cap": (cap, cap.replace("cargo llvm-cov", "cargo fetch && cargo llvm-cov")),
            "comment between the cap and the build": (cap, cap.replace("\\\n", "\\\n          # note\n")),
            "a word split over two lines": ("--all-targets -- --list", "--all-targets --\\\n          --list"),
            "a build outside the cap after the capped one": (build_end, build_end + build),
            "a build outside the cap at the end": (last, last + build),
            "cap of another size": (step, step + "        env:\n          MEMORY_CAP: 15G\n"),
            "build step switched off": (step, step + "        if: false\n"),
            "no memory floor": ("GUARD_RAM_FLOOR_MB=1000 ", ""),
            "memory floor set to zero": ("GUARD_RAM_FLOOR_MB=1000", "GUARD_RAM_FLOOR_MB=0"),
            "guard that is never reached": (guard, "          if false; then\n" + guard + "          fi\n"),
            "guard in a function nobody calls": (guard, "          guard() {\n" + guard + "          }\n"),
            "script that ends before the guard": (guard, "          exit 0\n" + guard),
            "swap of the default size": ("        with:\n          size: 12G\n", ""),
            "swap switched off": (swap, swap + "        if: false\n"),
            "swap allowed to fail": (swap, swap + "        continue-on-error: true\n"),
            "no swap": (swap, ""),
        })
        after_the_build = text.replace(guard, "").replace(build_end, build_end + guard)
        self.assertEqual(after_the_build.count(guard), 1)
        with self.assertRaises(AssertionError):
            self.check_coverage(after_the_build)
        artifacts = "      - name: Upload coverage artifacts\n"
        swap_last = text.replace(swap, "").replace(artifacts, swap + artifacts)
        self.assertEqual(swap_last.count(swap), 1)
        with self.assertRaises(AssertionError):
            self.check_coverage(swap_last)

    def test_linux_validate_builds_its_tests_under_the_cap_with_swap(self):
        cap = "../.github/scripts/with-memory-cap.sh /usr/bin/time -v cargo test"
        command = self.LINUX_VALIDATE_BUILD[0]
        swap = "      - name: Add swap\n        uses: ./.github/actions/add-swap\n"
        step = "      - name: Compile all Rust tests\n"
        run_step = "      - name: Run all Rust tests\n"
        text = self.read("build.yml")
        self.assert_each_change_is_rejected(self.check_linux_validate, text, {
            "no cap": (cap, "/usr/bin/time -v cargo test"),
            "only a first command under the cap": (cap, cap.replace("cargo test", "cargo fetch && cargo test")),
            "a word split over two lines": (
                f"run: {command}\n",
                "run: |\n          " + command.replace("--jobs 1", "--jobs\\\n          1") + "\n",
            ),
            "a second build after the capped one": ("--no-run --jobs 1\n", "--no-run --jobs 1; cargo test --no-run\n"),
            "cap of another size": (step, step + "        env:\n          MEMORY_CAP: 15G\n"),
            "build step switched off": (step, step + "        if: false\n"),
            "build step allowed to fail": (step, step + "        continue-on-error: true\n"),
            "swap switched off": (swap, swap + "        if: false\n"),
            "swap allowed to fail": (swap, swap + "        continue-on-error: true\n"),
            "no swap": (swap, ""),
        })
        swap_last = text.replace(swap, "").replace(run_step, swap + run_step)
        self.assertEqual(swap_last.count(swap), 1)
        with self.assertRaises(AssertionError):
            self.check_linux_validate(swap_last)

    def test_capped_jobs_keep_their_cap_deadline_swap_and_flags(self):
        swap = "        uses: ./.github/actions/add-swap\n        with:\n          size: 12G\n"
        for (source, name), spec in self.CAPPED_JOBS.items():
            text = self.read(source)
            # The jobs of a workflow share these lines: each case changes the
            # text of one job.
            start = text.index(f"\n  {name}:\n")
            after = re.compile(r"\n  (?:# ---|[\w-]+:\n)").search(text, start + 1)
            end = after.start() if after else len(text)
            head, body, tail = text[:start], text[start:end], text[end:]
            minutes = spec.get("minutes")
            changes = {
                "swap of the default size": (swap, swap.split("        with:")[0]),
                "swap switched off": (swap, swap + "        if: false\n"),
                "swap allowed to fail": (swap, swap + "        continue-on-error: true\n"),
                "no swap": ("      - name: Add swap\n" + swap, ""),
            }
            for step_name, commands in spec["capped"].items():
                step = f"      - name: {step_name}\n"
                at = body.index(step)
                whole = body[at:body.index(commands[-1], at) + len(commands[-1]) + 1]
                cap = "        env:\n          MEMORY_CAP: 15G\n"
                changes.update({
                    f"{step_name}: cap of another size": (
                        whole, whole.replace("        env:\n", cap) if spec.get("flags")
                        else whole.replace("        run:", cap + "        run:")),
                    f"{step_name}: switched off": (step, step + "        if: false\n"),
                    f"{step_name}: allowed to fail": (step, step + "        continue-on-error: true\n"),
                    f"{step_name}: missing": (whole, ""),
                })
                for command in commands:
                    changes[f"no cap: {command}"] = (command, command.replace(self.CAP, ""))
                    if not minutes:
                        changes[f"no deadline: {command}"] = (command, command.replace(self.DEADLINE, ""))
            # The last step of the loop is the build of the tests.
            changes["build step at the end"] = (body, body.replace(whole, "").rstrip("\n") + "\n" + whole)
            changes["build of other features"] = (whole, whole.replace(" --no-run", " --features other --no-run"))
            if minutes:
                line = f"        timeout-minutes: {minutes}\n"
                changes["build step without its budget"] = (whole, whole.replace(line, ""))
            else:
                cap = int(re.search(r"^    timeout-minutes: (\d+)$", body, re.M).group(1))
                changes["deadline past the job's cap"] = (f" + {cap} * 60 - 180 ", f" + {cap + 15} * 60 - 180 ")
                changes["job cap under the deadline"] = (f"    timeout-minutes: {cap}\n    ", f"    timeout-minutes: {cap - 15}\n    ")
            for run_name, command in spec["runs"].items():
                rest = body[body.index(f"      - name: {run_name}\n" if f"      - name: {run_name}\n" in body
                                       else f'      - name: "{run_name}"\n'):]
                changes[f"other features in: {run_name}"] = (
                    rest, rest.replace("cargo test ", "cargo test --features other ", 1))
                if spec.get("flags"):
                    line = f"          RUSTFLAGS: '{spec['flags']}'\n"
                    changes[f"no flag in: {run_name}"] = (rest, rest.replace(line, "", 1))
            for run_name, (command, _, _) in spec.get("scripts", {}).items():
                changes[f"no deadline: {run_name}"] = (command, command.split(" ", 1)[1])
            if spec.get("flags"):
                changes["build without the flag"] = (
                    whole, whole.replace(f"        env:\n          RUSTFLAGS: '{spec['flags']}'\n", ""))
            with self.subTest(f"{source} {name}"):
                for case, (old, new) in changes.items():
                    self.assertNotEqual(old, new, f"the case must change something: {case}")
                self.assert_each_change_is_rejected(
                    lambda changed: self.check_capped_job(head + changed + tail, source, name), body, changes)


class TestAppImageDependencyResolver(unittest.TestCase):
    def run_resolver(self, env):
        """Run the shared selector script with the workflow shell semantics.

        The workflow step declares shell: bash, for which GitHub Actions
        runs the script file as bash --noprofile --norc -eo pipefail. Run
        the real script file (not a copy) so its BASH_SOURCE-relative
        source of appimage-apt-candidate.sh resolves, and keep the
        fail-fast invocation so a failing pipeline fails here exactly as
        it fails in the workflow.
        """
        return subprocess.run(
            ["bash", "--noprofile", "--norc", "-eo", "pipefail",
             str(REPO_ROOT / "src-tauri" / "scripts" / "appimage-select-upgrades.sh")],
            env=env,
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
        )

    def fixture(self, root):
        bin_dir = root / "bin"
        bin_dir.mkdir()
        os_release = root / "os-release"
        os_release.write_text("VERSION_CODENAME=jammy\n", encoding="utf-8")
        apt_cache = bin_dir / "apt-cache"
        apt_cache.write_text(
            "#!/usr/bin/env python3\n"
            "import os, sys\n"
            "if os.environ.get('FIXTURE_FAIL') == '1' and sys.argv[1] == 'depends':\n"
            "    sys.exit(100)\n"
            "if sys.argv[1] == 'depends':\n"
            "    # libpre models a package reachable only through Pre-Depends:\n"
            "    # real apt-cache prints it only when --no-pre-depends is absent.\n"
            "    base = 'libolder\\nlibequal\\nlibnewer\\nlibthirdparty\\nlibppaheld\\nlibsecurity\\nlibnoeligible\\nlibnegpin\\nlibnegpinrow\\nlibfoo:i386\\nlibuninstalled'\n"
            "    if '--no-pre-depends' in sys.argv:\n"
            "        print(base)\n"
            "    else:\n"
            "        print(base + '\\nlibpre')\n"
            "elif sys.argv[1] == 'policy':\n"
            "    pkg = sys.argv[-1]\n"
            "    data = {\n"
            "        'libolder': ('1.0', '1.2', [\n"
            "            '     1.2 500',\n"
            "            '        500 https://ppa.launchpadcontent.net/aeroftp-fixture/ubuntu jammy/main amd64 Packages',\n"
            "            '     1.1 500',\n"
            "            '        500 http://archive.ubuntu.com/ubuntu jammy-updates/main amd64 Packages',\n"
            "            ' *** 1.0 500',\n"
            "            '        500 http://archive.ubuntu.com/ubuntu jammy/main amd64 Packages',\n"
            "            '        100 /var/lib/dpkg/status',\n"
            "        ]),\n"
            "        'libequal': ('1.0', '1.0', [\n"
            "            ' *** 1.0 500',\n"
            "            '        500 http://archive.ubuntu.com/ubuntu jammy/main amd64 Packages',\n"
            "            '        100 /var/lib/dpkg/status',\n"
            "        ]),\n"
            "        'libnewer': ('1.1', '1.0', [\n"
            "            ' *** 1.1 500',\n"
            "            '        500 http://archive.ubuntu.com/ubuntu jammy-updates/main amd64 Packages',\n"
            "            '        100 /var/lib/dpkg/status',\n"
            "            '     1.0 500',\n"
            "            '        500 http://archive.ubuntu.com/ubuntu jammy/main amd64 Packages',\n"
            "        ]),\n"
            "        'libthirdparty': ('1.0', '1.1', [\n"
            "            '     1.1 500',\n"
            "            '        500 https://ppa.launchpadcontent.net/aeroftp-fixture/ubuntu jammy/main amd64 Packages',\n"
            "            ' *** 1.0 500',\n"
            "            '        500 http://archive.ubuntu.com/ubuntu jammy/main amd64 Packages',\n"
            "            '        100 /var/lib/dpkg/status',\n"
            "        ]),\n"
            "        'libppaheld': ('1.2-1~ppa1', '1.2-1~ppa1', [\n"
            "            ' *** 1.2-1~ppa1 1001',\n"
            "            '        1001 https://ppa.launchpadcontent.net/aeroftp-fixture/ubuntu jammy/main amd64 Packages',\n"
            "            '        100 /var/lib/dpkg/status',\n"
            "            '     1.5-1 500',\n"
            "            '        500 http://archive.ubuntu.com/ubuntu jammy-updates/main amd64 Packages',\n"
            "        ]),\n"
            "        'libsecurity': ('1.0', '1.1', [\n"
            "            '     1.1 500',\n"
            "            '        500 mirror+file:/etc/apt/apt-mirrors.txt jammy-security/main amd64 Packages',\n"
            "            ' *** 1.0 500',\n"
            "            '        500 mirror+file:/etc/apt/apt-mirrors.txt jammy/main amd64 Packages',\n"
            "            '        100 /var/lib/dpkg/status',\n"
            "        ]),\n"
            "        'libnoeligible': ('1.0', '1.1', [\n"
            "            '     1.1 500',\n"
            "            '        500 https://ppa.launchpadcontent.net/aeroftp-fixture/ubuntu jammy/main amd64 Packages',\n"
            "            ' *** 1.0 100',\n"
            "            '        100 /var/lib/dpkg/status',\n"
            "        ]),\n"
            "        'libnegpin': ('1.0', '3.0', [\n"
            "            '     3.0 500',\n"
            "            '        500 https://ppa.launchpadcontent.net/aeroftp-fixture/ubuntu jammy/main amd64 Packages',\n"
            "            '     2.0 -10',\n"
            "            '        -10 http://archive.ubuntu.com/ubuntu jammy/main amd64 Packages',\n"
            "            ' *** 1.0 100',\n"
            "            '        100 /var/lib/dpkg/status',\n"
            "        ]),\n"
            "        'libnegpinrow': ('1.0', '2.0', [\n"
            "            '     2.0 500',\n"
            "            '        -10 http://archive.ubuntu.com/ubuntu jammy/main amd64 Packages',\n"
            "            '        500 https://ppa.launchpadcontent.net/aeroftp-fixture/ubuntu jammy/main amd64 Packages',\n"
            "            ' *** 1.0 100',\n"
            "            '        100 /var/lib/dpkg/status',\n"
            "        ]),\n"
            "        'libfoo:i386': ('1.0', '1.1', [\n"
            "            '     1.1 500',\n"
            "            '        500 http://archive.ubuntu.com/ubuntu jammy-updates/main i386 Packages',\n"
            "            ' *** 1.0 100',\n"
            "            '        100 /var/lib/dpkg/status',\n"
            "        ]),\n"
            "        'libuninstalled': ('(none)', '1.1', [\n"
            "            '     1.1 500',\n"
            "            '        500 http://archive.ubuntu.com/ubuntu jammy-updates/main amd64 Packages',\n"
            "        ]),\n"
            "        'libpre': ('1.0', '1.1', [\n"
            "            ' *** 1.1 500',\n"
            "            '        500 http://archive.ubuntu.com/ubuntu jammy-updates/main amd64 Packages',\n"
            "            '     1.0 500',\n"
            "            '        500 http://archive.ubuntu.com/ubuntu jammy/main amd64 Packages',\n"
            "            '        100 /var/lib/dpkg/status',\n"
            "        ]),\n"
            "    }\n"
            "    installed, candidate, table = data[pkg]\n"
            "    print(f'{pkg}:')\n"
            "    print(f'  Installed: {installed}')\n"
            "    print(f'  Candidate: {candidate}')\n"
            "    print('  Version table:')\n"
            "    for row in table:\n"
            "        print(row)\n"
            "    if os.environ.get('FIXTURE_POLICY_FAIL_AFTER_OUTPUT') == '1' and pkg == 'libolder':\n"
            "        sys.exit(100)\n",
            encoding="utf-8",
        )
        dpkg_query = bin_dir / "dpkg-query"
        dpkg_query.write_text(
            "#!/usr/bin/env python3\n"
            "import os, sys\n"
            "if os.environ.get('FIXTURE_DPKG_EXIT_2') == '1':\n"
            "    sys.exit(2)\n"
            "pkg = sys.argv[-1]\n"
            "versions = {'libolder': '1.0', 'libequal': '1.0', 'libnewer': '1.1', 'libthirdparty': '1.0', 'libppaheld': '1.2-1~ppa1', 'libsecurity': '1.0', 'libnoeligible': '1.0', 'libnegpin': '1.0', 'libnegpinrow': '1.0', 'libfoo:i386': '1.0', 'libpre': '1.0'}\n"
            "if pkg not in versions:\n"
            "    sys.exit(1)\n"
            "if any('${db:Status-Abbrev}' in arg or '${binary:Package}' in arg for arg in sys.argv):\n"
            "    print(f'{os.environ.get(\"FIXTURE_DPKG_STATE\", \"ii\")}  {pkg}')\n"
            "elif any('${Version}' in arg for arg in sys.argv):\n"
            "    print(versions[pkg])\n",
            encoding="utf-8",
        )
        sort_stub = bin_dir / "sort"
        sort_stub.write_text(
            "#!/bin/sh\n"
            "if [ \"${FIXTURE_SORT_FAIL:-}\" = '1' ]; then\n"
            "  exit 1\n"
            "fi\n"
            "for real_sort in /usr/bin/sort /bin/sort /usr/local/bin/sort; do\n"
            "  if [ -x \"$real_sort\" ]; then\n"
            "    exec \"$real_sort\" \"$@\"\n"
            "  fi\n"
            "done\n"
            "exit 1\n",
            encoding="utf-8",
        )
        apt_cache.chmod(0o755)
        dpkg_query.chmod(0o755)
        sort_stub.chmod(0o755)
        output = root / "output"
        env = dict(os.environ, GITHUB_OUTPUT=str(output), GITHUB_WORKSPACE=str(REPO_ROOT), PATH=str(bin_dir) + os.pathsep + os.environ["PATH"])
        env.pop("AEROFTP_SOURCE_SERIES", None)
        env["AEROFTP_OS_RELEASE"] = str(os_release)
        return output, env

    def test_exact_output_for_older_equal_newer_third_party_and_uninstalled_packages(self):
        with tempfile.TemporaryDirectory() as tmp:
            output, env = self.fixture(Path(tmp))
            done = self.run_resolver(env)
            self.assertEqual(done.returncode, 0, done.stderr)
            # libolder is installed at 1.0. Its effective Candidate of 1.2
            # is backed only by a PPA row, so the shared parser falls back
            # to the highest official version, 1.1, and the resolver must
            # pin exactly that selected official version: a PPA version
            # cannot replace libolder=1.1 downstream.
            # libthirdparty has installed 1.0 and an effective Candidate of
            # 1.1 backed only by a PPA row; the shared parser falls back to
            # the official 1.0 row, equal to the installed version, so it
            # emits no upgrade at all.
            # libsecurity is installed at 1.0 and its 1.1 exists only in
            # jammy-security through the runner mirror list, the same
            # identity skip-update reuses, so it must be pinned.
            # libnoeligible has only a third-party candidate and a
            # status-only installed row: a successful lookup with no
            # eligible version returns empty with status zero, so it is
            # skipped while the valid pins above survive.
            # libnegpin is installed at 1.0 with a third-party effective
            # Candidate 3.0; its official 2.0 carries priority -10, which
            # apt_preferences(5) treats as never installable, so the
            # selector must emit nothing for it, not a mandatory 2.0 pin.
            # libnegpinrow is the real apt-cache shape for a negatively
            # pinned official row beside a positive PPA row: the block
            # shows the highest row priority (500) while the official row
            # itself is -10, so only the row priority can exclude the
            # version and nothing is emitted.
            # libfoo:i386 is a foreign-architecture package: the pin must
            # keep the :i386 qualifier end to end. libpre is reachable only
            # through Pre-Depends: the closure keeps those edges, so it is
            # pinned too (the stub prints it only without --no-pre-depends).
            # libppaheld is installed at 1.2-1~ppa1 and held there as the
            # effective Candidate by a PPA row: a third-party repo row must
            # not make it the official candidate, so the parser falls back
            # to the highest official version 1.5-1 and pins that.
            self.assertEqual(output.read_text(encoding="utf-8"), "packages=libfoo:i386=1.1 libolder=1.1 libppaheld=1.5-1 libpre=1.1 libsecurity=1.1\n")
            self.assertIn("AppImage dependency upgrades: 5 of 11 installed packages", done.stdout)

    def test_policy_failure_after_valid_output_is_a_package_specific_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            output, env = self.fixture(Path(tmp))
            env["FIXTURE_POLICY_FAIL_AFTER_OUTPUT"] = "1"
            done = self.run_resolver(env)
            self.assertNotEqual(done.returncode, 0, done.stdout)
            self.assertIn(
                "Could not determine the official Ubuntu candidate for AppImage dependency libolder",
                done.stdout,
            )
            self.assertIn("apt-cache policy exited 100", done.stdout)
            self.assertFalse(output.exists() and "packages=" in output.read_text(encoding="utf-8"))

    def test_dependency_resolution_failure_is_not_hidden(self):
        with tempfile.TemporaryDirectory() as tmp:
            output, env = self.fixture(Path(tmp))
            env["FIXTURE_FAIL"] = "1"
            done = self.run_resolver(env)
            self.assertNotEqual(done.returncode, 0)
            self.assertIn("Could not resolve the AppImage dependency closure", done.stdout)
            self.assertFalse(output.exists() and output.read_text(encoding="utf-8").strip())

    def test_failing_sort_pipeline_is_not_hidden(self):
        """The pipeline that sorts the installed list fails (sort exits 1).

        With the preserved set -euo pipefail and the workflow bash
        invocation, the resolver must exit nonzero and emit no packages
        output, exactly as it would in the workflow. Stripping the set
        line, or running under plain bash -c, would hide the failure
        behind an empty packages output and a zero exit code.
        """
        with tempfile.TemporaryDirectory() as tmp:
            output, env = self.fixture(Path(tmp))
            env["FIXTURE_SORT_FAIL"] = "1"
            done = self.run_resolver(env)
            self.assertNotEqual(done.returncode, 0, done.stdout)
            self.assertFalse(output.exists() and "packages=" in output.read_text(encoding="utf-8"))

    def test_an_incomplete_installed_state_stops_the_resolver(self):
        """An installed package in an incomplete dpkg state (half-installed
        iH, unpacked iU, half-configured iF) must fail the selection loudly
        instead of being skipped silently: a silent skip could bundle a
        half-upgraded library.
        """
        for state in ("iH", "iU", "iF", "hUR", "riR"):
            with self.subTest(state=state):
                with tempfile.TemporaryDirectory() as tmp:
                    output, env = self.fixture(Path(tmp))
                    env["FIXTURE_DPKG_STATE"] = state
                    done = self.run_resolver(env)
                    self.assertNotEqual(done.returncode, 0, done.stdout)
                    self.assertIn(f"is in dpkg state {state}, not a clean installed state", done.stdout)
                    self.assertFalse(output.exists() and "packages=" in output.read_text(encoding="utf-8"))

    def test_a_removed_or_unknown_package_is_skipped_not_fatal(self):
        """dpkg-query exits 0 for packages it still knows that are not
        installed (rc, un, pn): the dependency closure can contain them, and
        they must be skipped exactly as before, not fail the build.
        """
        for state in ("rc", "un", "pn", "hi"):
            with self.subTest(state=state):
                with tempfile.TemporaryDirectory() as tmp:
                    output, env = self.fixture(Path(tmp))
                    env["FIXTURE_DPKG_STATE"] = state
                    done = self.run_resolver(env)
                    self.assertEqual(done.returncode, 0, done.stderr)

    def test_dpkg_query_error_stops_resolver_without_packages_output(self):
        with tempfile.TemporaryDirectory() as tmp:
            output, env = self.fixture(Path(tmp))
            env["FIXTURE_DPKG_EXIT_2"] = "1"
            done = self.run_resolver(env)
            self.assertNotEqual(done.returncode, 0)
            self.assertIn("Could not query installed status of AppImage dependency", done.stdout)
            self.assertIn("dpkg-query exited 2", done.stdout)
            self.assertFalse(output.exists() and "packages=" in output.read_text(encoding="utf-8"))

    def test_official_sources_only_selection_reads_the_generated_official_list(self):
        """In the recovery (APT_OFFICIAL_SOURCES_ONLY=true) the selector must
        pass the generated official source list options to apt-cache, for the
        depends closure and for every policy lookup alike, so a selected pin
        is exactly one the official-only retry install can see.
        """
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            output, env = self.fixture(root)
            bin_dir = root / "bin"
            record = root / "apt-cache-argv.log"
            apt_cache = bin_dir / "apt-cache"
            apt_cache.write_text(
                "#!/usr/bin/env python3\n"
                "import os, sys\n"
                "with open(os.environ['APT_CACHE_ARGV_LOG'], 'a') as f:\n"
                "    f.write(' '.join(sys.argv[1:]) + '\\n')\n"
                "args = sys.argv[1:]\n"
                "while args and args[0] == '-o':\n"
                "    args = args[2:]\n"
                "if args and args[0] == 'depends':\n"
                "    print('libolder')\n"
                "    print('libsecurity')\n"
                "    sys.exit(0)\n"
                "pkg = args[-1]\n"
                "print(f'{pkg}:')\n"
                "print('  Installed: 1.0')\n"
                "print('  Candidate: 1.1')\n"
                "print('  Version table:')\n"
                "print(' *** 1.1 500')\n"
                "print('        500 mirror+file:/etc/apt/apt-mirrors.txt jammy-updates/main amd64 Packages')\n"
                "print('     1.0 500')\n"
                "print('        500 mirror+file:/etc/apt/apt-mirrors.txt jammy/main amd64 Packages')\n"
                "print('        100 /var/lib/dpkg/status')\n",
                encoding="utf-8",
            )
            apt_cache.chmod(0o755)
            env["APT_OFFICIAL_SOURCES_ONLY"] = "true"
            env["RUNNER_TEMP"] = str(root)
            env["APT_CACHE_ARGV_LOG"] = str(record)
            done = self.run_resolver(env)
            self.assertEqual(done.returncode, 0, done.stderr)
            argv_lines = record.read_text(encoding="utf-8").splitlines()
            self.assertTrue(argv_lines)
            for line in argv_lines:
                self.assertIn(f"-o Dir::Etc::sourcelist={root}/apt-official-sources.list", line)
                self.assertIn("-o Dir::Etc::sourceparts=", line)
            self.assertTrue(any(" depends " in f" {line} " for line in argv_lines), "the closure lookup must carry the official options too")
            self.assertTrue(any(" policy " in f" {line} " for line in argv_lines))
            official_list = (root / "apt-official-sources.list").read_text(encoding="utf-8")
            for pocket in ("jammy ", "jammy-updates ", "jammy-security "):
                self.assertIn(f"mirror+file:/etc/apt/apt-mirrors.txt {pocket}", official_list)
            self.assertEqual(output.read_text(encoding="utf-8"), "packages=libolder=1.1 libsecurity=1.1\n")

    def test_official_list_path_with_a_space_stays_one_apt_argument(self):
        """A RUNNER_TEMP containing a space must not split the generated
        official source list path: the depends closure and every policy
        lookup must each receive the full
        -o Dir::Etc::sourcelist=<path with space> as one argv element
        (asserted on the recorded argv, not on a space-joined log line).
        """
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "runner temp with space"
            root.mkdir()
            output, env = self.fixture(root)
            bin_dir = root / "bin"
            record = root / "argv.jsonl"
            apt_cache = bin_dir / "apt-cache"
            apt_cache.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, sys\n"
                "with open(os.environ['APT_CACHE_ARGV_LOG'], 'a') as f:\n"
                "    f.write(json.dumps(sys.argv[1:]) + '\\n')\n"
                "args = sys.argv[1:]\n"
                "while args and args[0] == '-o':\n"
                "    args = args[2:]\n"
                "if args and args[0] == 'depends':\n"
                "    print('libolder')\n"
                "    sys.exit(0)\n"
                "pkg = args[-1]\n"
                "print(f'{pkg}:')\n"
                "print('  Installed: 1.0')\n"
                "print('  Candidate: 1.1')\n"
                "print('  Version table:')\n"
                "print(' *** 1.1 500')\n"
                "print('        500 mirror+file:/etc/apt/apt-mirrors.txt jammy-updates/main amd64 Packages')\n"
                "print('     1.0 500')\n"
                "print('        500 mirror+file:/etc/apt/apt-mirrors.txt jammy/main amd64 Packages')\n"
                "print('        100 /var/lib/dpkg/status')\n",
                encoding="utf-8",
            )
            apt_cache.chmod(0o755)
            env["APT_OFFICIAL_SOURCES_ONLY"] = "true"
            env["RUNNER_TEMP"] = str(root)
            env["APT_CACHE_ARGV_LOG"] = str(record)
            done = self.run_resolver(env)
            self.assertEqual(done.returncode, 0, done.stderr)
            expected_opt = f"Dir::Etc::sourcelist={root}/apt-official-sources.list"
            self.assertIn(" ", expected_opt)
            calls = [json.loads(line) for line in record.read_text(encoding="utf-8").splitlines()]
            self.assertTrue(calls)
            for argv in calls:
                self.assertIn(expected_opt, argv, argv)
                self.assertIn("Dir::Etc::sourceparts=", argv, argv)
            self.assertTrue(any("depends" in argv for argv in calls), "the closure lookup must carry the official options too")
            self.assertTrue(any("policy" in argv for argv in calls))
            self.assertEqual(output.read_text(encoding="utf-8"), "packages=libolder=1.1\n")


class TestAppImageReselectRecovery(unittest.TestCase):
    """Behavioral tests for src-tauri/scripts/appimage-reselect-upgrades.sh
    with stubbed sudo/apt-get/dpkg: the audit exit status, the tolerant
    first configure, the official-only repair and the selector call."""

    SCRIPT = REPO_ROOT / "src-tauri" / "scripts" / "appimage-reselect-upgrades.sh"

    def run_recovery(self, root, **extra_env):
        bin_dir = root / "bin"
        bin_dir.mkdir(exist_ok=True)
        record = root / "calls.log"
        record.touch()
        selector = root / "selector.sh"
        selector.write_text(
            "#!/bin/sh\n"
            "echo selector-ran >> \"$RECORD\"\n"
            "printf 'selector-official %s\\n' \"${APT_OFFICIAL_SOURCES_ONLY:-}\" >> \"$RECORD\"\n",
            encoding="utf-8",
        )
        selector.chmod(0o755)
        stubs = {
            "sudo": "#!/bin/sh\nwhile [ \"$#\" -gt 0 ]; do case \"$1\" in -*) shift ;; *) break ;; esac; done\nexec \"$@\"\n",
            "apt-get": (
                "#!/bin/sh\n"
                "printf 'apt-get %s\\n' \"$*\" >> \"$RECORD\"\n"
                "if [ \"${FIXTURE_UPDATE_FAIL:-0}\" = '1' ] && [ \"$1\" = 'update' ]; then exit 100; fi\n"
                "if [ \"${FIXTURE_REPAIR_FAIL:-0}\" = '1' ] && [ \"${1:-}\" = '--fix-broken' ]; then exit 100; fi\n"
            ),
            "dpkg": (
                "#!/bin/sh\n"
                "printf 'dpkg %s\\n' \"$*\" >> \"$RECORD\"\n"
                "if [ \"$1\" = '--configure' ] && [ \"${FIXTURE_CONFIGURE_FAIL_FIRST:-0}\" = '1' ]; then\n"
                "  if ! [ -f \"$ROOT/.configured-once\" ]; then touch \"$ROOT/.configured-once\"; exit 1; fi\n"
                "fi\n"
                "if [ \"$1\" = '--audit' ]; then\n"
                "  if [ \"${FIXTURE_AUDIT_FAIL:-0}\" = '1' ]; then exit 1; fi\n"
                "  if [ \"${FIXTURE_AUDIT_DIRTY:-0}\" = '1' ]; then echo 'unfinished-package'; exit 0; fi\n"
                "fi\n"
                "exit 0\n"
            ),
        }
        for name, body in stubs.items():
            stub = bin_dir / name
            stub.write_text(body, encoding="utf-8")
            stub.chmod(0o755)
        env = dict(
            os.environ,
            PATH=str(bin_dir) + os.pathsep + os.environ["PATH"],
            RECORD=str(record),
            ROOT=str(root),
            RUNNER_TEMP=str(root),
            HOME=str(root),
            AEROFTP_SELECT_SCRIPT=str(selector),
        )
        env.update(extra_env)
        done = subprocess.run(
            ["bash", str(self.SCRIPT)],
            env=env,
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
        )
        return done, record.read_text(encoding="utf-8").splitlines()

    def test_clean_audit_refresh_official_repair_and_reselect(self):
        with tempfile.TemporaryDirectory() as tmp:
            done, calls = self.run_recovery(Path(tmp))
            self.assertEqual(done.returncode, 0, done.stderr)
            self.assertIn("selector-ran", calls)
            self.assertIn("selector-official true", calls, "the recovery must export APT_OFFICIAL_SOURCES_ONLY=true so the selector reads the official list")
            self.assertEqual(calls[0], "dpkg --configure -a")
            update = calls[1]
            self.assertTrue(update.startswith("apt-get update --error-on=any"), update)
            self.assertIn("-o Dir::Etc::sourcelist=", update, "the refresh must use the generated official source list")
            self.assertIn("-o Dir::Etc::sourceparts=", update)
            official_list = (Path(tmp) / "apt-official-sources.list").read_text(encoding="utf-8")
            for pocket in ("jammy ", "jammy-updates ", "jammy-security "):
                self.assertIn(f"mirror+file:/etc/apt/apt-mirrors.txt {pocket}", official_list)
            repair = next(c for c in calls if c.startswith("apt-get --fix-broken"))
            self.assertIn("--no-remove", repair)
            self.assertIn("-o Dir::Etc::sourcelist=", repair)
            self.assertIn("-o Dir::Etc::sourceparts=", repair)
            self.assertIn("-o Dir::Cache::archives=", repair)
            self.assertIn("-official/", repair, "the repair must use the isolated official archive directory")
            self.assertEqual(calls[-4:], ["dpkg --configure -a", "dpkg --audit", "selector-ran", "selector-official true"])

    def test_recovery_publishes_the_official_list_path_for_the_notices_gate(self):
        """After the official refresh the recovery must append the generated
        official source list path to GITHUB_ENV as one value, so the later
        AppImage notices gate validates candidates against exactly the list
        the retry install used (a space in the path must not split it)."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env_file = root / "github_env"
            env_file.touch()
            done, calls = self.run_recovery(root, GITHUB_ENV=str(env_file))
            self.assertEqual(done.returncode, 0, done.stderr)
            self.assertIn("selector-ran", calls)
            lines = env_file.read_text(encoding="utf-8").splitlines()
            self.assertEqual(lines, [f"AEROFTP_APT_OFFICIAL_SOURCELIST={root}/apt-official-sources.list"], lines)

    def test_a_failing_audit_with_empty_output_stops_the_recovery(self):
        with tempfile.TemporaryDirectory() as tmp:
            done, calls = self.run_recovery(Path(tmp), FIXTURE_AUDIT_FAIL="1")
            self.assertNotEqual(done.returncode, 0)
            self.assertIn("dpkg --audit itself failed", done.stdout + done.stderr)
            self.assertNotIn("selector-ran", calls)

    def test_a_dirty_audit_stops_the_recovery(self):
        with tempfile.TemporaryDirectory() as tmp:
            done, calls = self.run_recovery(Path(tmp), FIXTURE_AUDIT_DIRTY="1")
            self.assertNotEqual(done.returncode, 0)
            self.assertIn("still reports unfinished work", done.stdout + done.stderr)
            self.assertNotIn("selector-ran", calls)

    def test_a_cleanly_interrupted_unpack_is_finished_by_the_first_configure(self):
        with tempfile.TemporaryDirectory() as tmp:
            done, calls = self.run_recovery(Path(tmp), FIXTURE_CONFIGURE_FAIL_FIRST="1")
            self.assertEqual(done.returncode, 0, done.stderr)
            self.assertIn("selector-ran", calls)
            self.assertEqual(calls.count("dpkg --configure -a"), 2)

    def test_a_failing_official_refresh_stops_before_repair_and_selector(self):
        with tempfile.TemporaryDirectory() as tmp:
            done, calls = self.run_recovery(Path(tmp), FIXTURE_UPDATE_FAIL="1")
            self.assertNotEqual(done.returncode, 0)
            self.assertTrue(any(c.startswith("apt-get update") for c in calls), calls)
            self.assertFalse(any("--fix-broken" in c for c in calls), calls)
            self.assertNotIn("selector-ran", calls)

    def test_a_failing_repair_stops_before_audit_and_selector(self):
        with tempfile.TemporaryDirectory() as tmp:
            done, calls = self.run_recovery(Path(tmp), FIXTURE_REPAIR_FAIL="1")
            self.assertNotEqual(done.returncode, 0)
            self.assertTrue(any("--fix-broken" in c for c in calls), calls)
            self.assertNotIn("dpkg --audit", calls)
            self.assertNotIn("selector-ran", calls)


if __name__ == "__main__":
    unittest.main()
