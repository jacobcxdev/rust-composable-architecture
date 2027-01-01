"""Challenge the archive and output checks without installing nightly Rust."""

import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import check_docs_rs as docs


class DocsRsTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        (self.root / "Cargo.toml").write_text('[workspace.package]\nversion = "1.2.3"\n')
        (self.root / "Cargo.lock").touch()
        with tarfile.open(self.root / "driver-1.2.3.crate", "w:gz") as archive:
            archive.add(self.root / "Cargo.toml", arcname="driver-1.2.3/Cargo.toml")
        self.enterContext(patch.object(docs, "RCA_PACKAGES", {"driver"}))
        self.enterContext(patch.object(subprocess, "check_output", side_effect=self.metadata))
        self.build = self.enterContext(patch.object(subprocess, "run"))
        self.manifest = "driver-1.2.3/Cargo.toml"
        self.target = {"kind": ["lib"], "doc": True, "name": "driver_api"}

    def metadata(self, command, *, cwd):
        self.assertTrue((cwd / "driver-1.2.3/Cargo.toml").is_file())
        return json.dumps({"packages": [{
            "name": "driver", "manifest_path": str(cwd / self.manifest), "targets": [self.target],
        }]})

    def test_registry_copy_cannot_stand_in_for_the_candidate(self):
        self.manifest = "registry/driver-1.2.3/Cargo.toml"
        with self.assertRaisesRegex(ValueError, "candidate archive"):
            docs.check_docs(self.root, self.root)
        self.build.assert_not_called()

    def test_disabled_documentation_is_not_a_pass(self):
        self.target["doc"] = False
        with self.assertRaisesRegex(ValueError, "missing documentation targets"):
            docs.check_docs(self.root, self.root)

    def test_success_without_a_library_page_is_not_a_pass(self):
        with self.assertRaisesRegex(ValueError, "no index page"):
            docs.check_docs(self.root, self.root)

    def test_build_failure_stops_the_check(self):
        self.build.side_effect = subprocess.CalledProcessError(101, "cargo docs-rs")
        with self.assertRaises(subprocess.CalledProcessError):
            docs.check_docs(self.root, self.root)
