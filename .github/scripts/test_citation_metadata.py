#!/usr/bin/env python3
""".zenodo.json and CITATION.cff must describe the same software.

Zenodo reads only .zenodo.json, GitHub's "Cite this repository" reads only
CITATION.cff, so a change made in one file alone would go unnoticed.

CITATION.cff is read as text, not YAML: PyYAML is not guaranteed on every
runner, and the file uses only the few shapes handled here.
"""
from pathlib import Path
import json
import re
import unittest

ROOT = Path(__file__).resolve().parents[2]


def scalar(text, key):
    """A one-line value, at the top level or inside the author entry."""
    found = re.findall(rf"^[ -]*{re.escape(key)}:[ ]*(.+)$", text, re.M)
    if len(found) != 1:
        raise ValueError(f"expected one {key} in CITATION.cff, found {len(found)}")
    return found[0].strip().strip('"')


def indented(text, key, header):
    """The indented lines below a top-level key."""
    match = re.search(rf"^{key}:{header}\n((?:[ ]+.+\n?)+)", text, re.M)
    if not match:
        raise ValueError(f"no {key} block in CITATION.cff")
    return [line.strip() for line in match.group(1).splitlines()]


def differences(zenodo, cff):
    """Names of the shared fields that do not match."""
    creators = zenodo["creators"]
    if len(creators) != 1:
        raise ValueError("this check compares one creator")
    author = creators[0]
    pairs = {
        "title": (zenodo["title"], scalar(cff, "title")),
        "description": (zenodo["description"], " ".join(indented(cff, "abstract", " >-"))),
        "license": (zenodo["license"], scalar(cff, "license").lower()),
        "keywords": (
            zenodo["keywords"],
            [line.removeprefix("- ").strip('"') for line in indented(cff, "keywords", "")],
        ),
        "creator name": (
            author["name"],
            f'{scalar(cff, "family-names")}, {scalar(cff, "given-names")}',
        ),
        "creator orcid": (author["orcid"], scalar(cff, "orcid").removeprefix("https://orcid.org/")),
        "creator affiliation": (author["affiliation"], scalar(cff, "affiliation")),
    }
    return [name for name, (left, right) in pairs.items() if left != right]


class CitationMetadata(unittest.TestCase):
    def setUp(self):
        self.zenodo = json.loads((ROOT / ".zenodo.json").read_text(encoding="utf-8"))
        self.cff = (ROOT / "CITATION.cff").read_text(encoding="utf-8")

    def test_the_two_files_agree(self):
        self.assertEqual(differences(self.zenodo, self.cff), [])

    def test_a_change_in_one_file_is_reported(self):
        for field in ("title", "description", "license"):
            changed = {**self.zenodo, field: "other"}
            self.assertEqual(differences(changed, self.cff), [field])
        changed = {**self.zenodo, "keywords": self.zenodo["keywords"][1:]}
        self.assertEqual(differences(changed, self.cff), ["keywords"])
        for field in ("name", "orcid", "affiliation"):
            author = {**self.zenodo["creators"][0], field: "other"}
            changed = {**self.zenodo, "creators": [author]}
            self.assertEqual(differences(changed, self.cff), [f"creator {field}"])


if __name__ == "__main__":
    unittest.main()
