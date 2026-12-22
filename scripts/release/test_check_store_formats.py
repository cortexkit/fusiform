import unittest
from pathlib import Path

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
