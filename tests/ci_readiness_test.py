#!/usr/bin/env python3
"""Protect the checks that decide whether a pull request may merge and what it releases."""

import os
from pathlib import Path
import re
import subprocess
import textwrap
import unittest


class ReadinessGateTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        workflow = (
            Path(__file__).resolve().parents[1] / ".github/workflows/feature.yaml"
        ).read_text()
        gate = workflow.split("\n  release-readiness:\n", 1)[1]
        condition = re.search(r"^    if: (.+)$", gate, re.MULTILINE).group(1).strip()
        cls.condition = condition.removeprefix("${{").removesuffix("}}").strip()
        needs = re.search(r"^    needs: \[([^\]]+)\]$", gate, re.MULTILINE)
        cls.dependencies = [item.strip() for item in needs.group(1).split(",")]
        body = re.search(
            r"^        run: \|\n((?:          .*\n|\n)+)", gate, re.MULTILINE
        ).group(1)
        cls.script = textwrap.dedent(body)

    def test_gate_is_never_skipped_after_failure_or_cancellation(self):
        # A skipped check satisfies branch protection. This gate is the sole
        # required context, so every upstream outcome must reach its script.
        self.assertEqual(self.condition, "always()")

    def test_every_required_dependency_is_checked(self):
        references = re.findall(r"needs\.([\w-]+)\.result", self.script)
        self.assertEqual(set(references), set(self.dependencies))

    def run_gate(self, outcomes):
        script = self.script
        for dependency, outcome in outcomes.items():
            script = script.replace(
                "${{ needs." + dependency + ".result }}", outcome
            )
        self.assertNotIn("${{", script)
        return subprocess.run(
            ["bash", "--noprofile", "--norc", "-e", "-c", script],
            env={"PATH": os.defpath},
            capture_output=True,
            text=True,
            check=False,
        )

    def test_complete_success_is_accepted(self):
        result = self.run_gate(dict.fromkeys(self.dependencies, "success"))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_incomplete_or_failed_required_checks_are_rejected(self):
        for dependency in self.dependencies:
            for outcome in ("failure", "cancelled", "skipped", "", "unknown"):
                with self.subTest(dependency=dependency, outcome=outcome):
                    outcomes = dict.fromkeys(self.dependencies, "success")
                    outcomes[dependency] = outcome
                    result = self.run_gate(outcomes)
                    self.assertNotEqual(result.returncode, 0)


class VersionBumpTest(unittest.TestCase):
    ROOT = Path(__file__).resolve().parents[1]

    def files_needing_bump(self, paths):
        result = subprocess.run(
            [self.ROOT / ".github/scripts/files-needing-version-bump.sh"],
            input="\n".join(paths) + "\n",
            capture_output=True,
            text=True,
            check=True,
        )
        return result.stdout.splitlines()

    def test_changes_that_cannot_reach_a_binary_need_no_bump(self):
        paths = [
            ".github/workflows/feature.yaml",
            "AGENTS.md",
            "crates/arkavo-cli/README.md",
            "docs/SWARMKIT.md",
            "specs/index.yaml",
            "tests/ci_readiness_test.py",
        ]
        self.assertEqual(self.files_needing_bump(paths), [])

    def test_code_and_unknown_files_need_a_bump(self):
        paths = [
            "Cargo.lock",
            "assets/prompts/chat_system.prompt.md",
            "crates/arkavo/src/main.rs",
            "new-directory/file.txt",
            "packaging/macos/Info.plist",
        ]
        self.assertEqual(self.files_needing_bump(["docs/a.md", *paths]), paths)

    def test_every_file_compiled_into_a_crate_needs_a_bump(self):
        embedded = set()
        for source in (self.ROOT / "crates").rglob("src/**/*.rs"):
            text = source.read_text()
            for name in re.findall(r'include_(?:str|bytes)!\(\s*"([^"]+)"', text):
                target = Path(os.path.normpath(source.parent / name))
                if target.is_file():
                    embedded.add(target.relative_to(self.ROOT).as_posix())
        self.assertGreater(len(embedded), 5)
        self.assertEqual(self.files_needing_bump(sorted(embedded)), sorted(embedded))

    def test_builds_are_skipped_for_a_version_already_released(self):
        workflow = (self.ROOT / ".github/workflows/release.yaml").read_text()
        jobs = re.findall(r"^    needs: release\n(.*)$", workflow, re.MULTILINE)
        self.assertGreater(len(jobs), 0)
        for condition in jobs:
            self.assertEqual(
                condition.strip(), "if: needs.release.outputs.publish == 'true'"
            )


if __name__ == "__main__":
    unittest.main()
