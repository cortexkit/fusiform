import io
import os
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path, PureWindowsPath
from types import SimpleNamespace
from unittest.mock import patch
from zipfile import ZipFile

import assets


class BuildPathsTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.directory = Path(scratch.name)
        self.exe = self.directory / "sample"

    def test_reports_an_example_for_each_build_root(self):
        paths = (
            b"/Users/runner/.cargo/registry/src/lib.rs",
            b"/home/runner/work/repo/src/main.rs",
            rb"D:\a/repo\repo/src/main.rs",
            rb"C:/Users\runner/.cargo/registry/src/lib.rs",
            rb"E:\work/repo\src/main.rs",
        )
        self.exe.write_bytes(b"\0".join(paths))
        with self.assertRaises(ValueError) as failure:
            assets.check_build_paths(self.exe, PureWindowsPath("E:/work/repo"))
        for path in paths:
            self.assertIn(path.decode(), str(failure.exception))

    def test_allows_remapped_paths_and_incomplete_examples(self):
        self.exe.write_bytes(b"\0".join((
            b"/cargo/registry/src/lib.rs",
            b"/fusiform/src/main.rs",
            b"/home/runnership/example",
            b"/Users/<name>/example",
            rb"Use C:\Users\<name>\.config",
            b"/work/repository/src/main.rs",
        )))
        assets.check_build_paths(self.exe, Path("/work/repo"))

    def test_refuses_to_checksum_packages_with_a_build_path(self):
        target = "linux-x64"
        revision = "a" * 40
        checkout = Path(__file__).resolve().parents[2]
        for name, image in (("ck-fusiform", b"clean"),
                            ("ck-models", b"\x00" + os.fsencode(checkout / "src/main.rs") + b"\x00")):
            self.exe.write_bytes(image)
            self.exe.chmod(0o755)
            with ZipFile(self.directory / f"{name}-{target}.zip", "w") as archive:
                archive.write(self.exe, name)
                archive.writestr(assets.NOTICES, "Sample third-party notices\n")

        args = SimpleNamespace(directory=self.directory, target=target, version="1.0.0", revision=revision)
        probes = [f"ck-fusiform 1.0.0 ({revision}) schema 1",
                  '{"provenance": {"build_git_sha": "' + revision + '"}}',
                  f"ck-models 1.0.0 ({revision}) schema 1"]
        with patch.object(assets, "probe", side_effect=probes), redirect_stdout(io.StringIO()):
            with self.assertRaisesRegex(ValueError, r"ck-models-linux-x64\.zip.*build checkout"):
                assets.verify_target(args)
        self.assertEqual(list(self.directory.glob("*.sha256")), [])
