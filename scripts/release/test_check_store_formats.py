import json
import os
import tempfile
import unittest
from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch
from zipfile import ZipFile, ZipInfo

import assets


class StoreFormatsTest(unittest.TestCase):
    def test_names_the_newest_migration_of_the_store(self):
        root = Path(__file__).resolve().parents[2]
        source = (root / assets.STORE_SCHEMA).read_text(encoding="utf-8")
        newest = source.count("    Migration {\n        version: ")
        self.assertGreaterEqual(newest, 17)
        self.assertEqual(assets.store_formats(source), {"store.db": newest})

    def test_refuses_a_source_it_cannot_read(self):
        for source in ("", "        version: 1,\n        version: 3,\n"):
            with self.assertRaises(ValueError):
                assets.store_formats(source)


class ReleaseManifestTest(unittest.TestCase):
    def test_restore_copy_member_is_written_and_checked(self):
        revision = "1" * 40
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            archives = root / "archives"
            archives.mkdir()
            page = root / "module.md"
            page.write_text("# Model Catalog\n", encoding="utf-8")
            schema = root / "schema.rs"
            schema.write_text("    version: 1,\n    version: 2,\n", encoding="utf-8")

            def write_member(archive, name, executable=False):
                info = ZipInfo(name)
                info.external_attr = (0o100755 if executable else 0o100644) << 16
                archive.writestr(info, b"sample binary\n" if executable else b"sample text\n")

            for target in assets.TARGETS:
                for binary in assets.BINARIES:
                    path = assets.archive_path(archives, target, binary)
                    with ZipFile(path, "w") as archive:
                        if assets.is_module_app(target, binary):
                            for name in sorted(assets.APP_FILES):
                                write_member(archive, name, executable=name == assets.APP_PROGRAM)
                        else:
                            write_member(archive, assets.member_name(target, binary), executable=True)
                            write_member(archive, assets.NOTICES)
                    path.with_suffix(".zip.sha256").write_bytes(assets.checksum(path))

            args = SimpleNamespace(directory=archives, output=root / "release", revision=revision)
            with (
                patch.object(assets, "MODULE_PAGE", page),
                patch.object(assets, "STORE_SCHEMA", schema),
                patch.dict(os.environ, {"FUSIFORM_REQUIRES_CORE": "0.25.37"}),
            ):
                with redirect_stdout(StringIO()):
                    assets.assemble(args)
                    check_args = SimpleNamespace(directory=args.output, revision=revision)
                    assets.check_release(check_args)

                manifest_path = args.output / "release-manifest.json"
                manifest = json.loads(manifest_path.read_bytes())
                self.assertEqual(list(manifest), ["binaries", "stores", "restore", "requires_core"])
                self.assertEqual(manifest["restore"], {"how": "copy"})
                self.assertEqual(manifest["stores"], {"store.db": 2})
                self.assertEqual(
                    manifest_path.read_text(encoding="utf-8"),
                    json.dumps(manifest, indent=2) + "\n",
                )

                for bad in (
                    {k: v for k, v in manifest.items() if k != "restore"},
                    {**manifest, "restore": {"how": "other"}},
                ):
                    manifest_path.write_text(json.dumps(bad, indent=2) + "\n", encoding="utf-8")
                    with self.assertRaises(ValueError) as failure:
                        with redirect_stdout(StringIO()):
                            assets.check_release(check_args)
                    self.assertIn("release-manifest.json", str(failure.exception))
