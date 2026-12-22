import io
import struct
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch
from zipfile import ZipFile

import assets
from check_windows_imports import check_executable


def pe_image(normal=(), delayed=(), *, delay_by_address=False):
    """Make a single-section PE with the requested DLL name descriptors."""
    pe32 = delay_by_address
    optional_size = 224 if pe32 else 240
    image = bytearray(0x600)
    image[:2] = b"MZ"
    struct.pack_into("<I", image, 0x3C, 0x80)
    image[0x80:0x84] = b"PE\0\0"
    struct.pack_into("<HHIIIHH", image, 0x84, 0x14C if pe32 else 0x8664,
                     1, 0, 0, 0, optional_size, 2)
    optional = 0x98
    image_base = 0x400000 if pe32 else 0x140000000
    struct.pack_into("<H", image, optional, 0x10B if pe32 else 0x20B)
    struct.pack_into("<I" if pe32 else "<Q", image, optional + (28 if pe32 else 24), image_base)
    struct.pack_into("<I", image, optional + 60, 0x200)
    directories = optional + (96 if pe32 else 112)
    struct.pack_into("<I", image, directories - 4, 16)
    section = optional + optional_size
    struct.pack_into("<8sIIII", image, section, b".rdata", 0x400, 0x1000, 0x400, 0x200)

    next_name = 0x400
    for directory, table, stride, names in ((1, 0x200, 20, normal), (13, 0x300, 32, delayed)):
        if not names:
            continue
        struct.pack_into("<II", image, directories + directory * 8,
                         table + 0xE00, (len(names) + 1) * stride)
        for index, name in enumerate(names):
            encoded = name.encode("ascii") + b"\0"
            image[next_name:next_name + len(encoded)] = encoded
            name_rva = next_name + 0xE00
            offset = table + stride * index
            if directory == 1:
                struct.pack_into("<I", image, offset + 12, name_rva)
            else:
                name_ptr = name_rva + image_base if delay_by_address else name_rva
                struct.pack_into("<II", image, offset, int(not delay_by_address), name_ptr)
            next_name += len(encoded)
    return image


class WindowsImportsTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.directory = Path(scratch.name)
        self.exe = self.directory / "sample.exe"

    def test_static_crt_allows_system_and_ucrt_dlls(self):
        self.exe.write_bytes(pe_image(["KERNEL32.dll", "api-ms-win-crt-runtime-l1-1-0.dll"],
                                      ["ucrtbase.dll"]))
        with redirect_stdout(io.StringIO()) as output:
            check_executable(self.exe)
        self.assertIn("PE imports: KERNEL32.dll, api-ms-win-crt-runtime-l1-1-0.dll; "
                      "delay imports: ucrtbase.dll", output.getvalue())

    def test_rejects_regular_runtime_imports(self):
        for name in ("VCRUNTIME140.dll", "MSVCP140.dll", "MSVCR120.dll", "CONCRT140.dll",
                     "VCOMP140.dll", "VCCORLIB140.dll", "ucrtbased.dll"):
            with self.subTest(name=name):
                self.exe.write_bytes(pe_image(["KERNEL32.dll", name]))
                with self.assertRaisesRegex(ValueError, "forbidden Visual C\\+\\+.*" + name):
                    check_executable(self.exe)

    def test_rejects_delay_imports(self):
        self.exe.write_bytes(pe_image(["KERNEL32.dll"], ["VCRUNTIME140.dll", "MSVCP140.dll"]))
        with self.assertRaisesRegex(ValueError, r"VCRUNTIME140\.dll, MSVCP140\.dll"):
            check_executable(self.exe)

    def test_rejects_delay_imports_by_address(self):
        self.exe.write_bytes(pe_image(delayed=["VCRUNTIME140.dll", "MSVCP140.dll"], delay_by_address=True))
        with self.assertRaisesRegex(ValueError, r"VCRUNTIME140\.dll, MSVCP140\.dll"):
            check_executable(self.exe)

    def test_rejects_non_pe_input(self):
        self.exe.write_bytes(b"not an executable")
        with self.assertRaisesRegex(ValueError, "missing PE DOS signature"):
            check_executable(self.exe)

    def test_refuses_to_checksum_windows_packages_with_a_delayed_runtime(self):
        target = "windows-x64"
        revision = "a" * 40
        for binary, image in (("ck-fusiform", pe_image(["KERNEL32.dll"])),
                              ("ck-models", pe_image(delayed=["VCRUNTIME140.dll"]))):
            with ZipFile(self.directory / f"{binary}-{target}.zip", "w") as archive:
                archive.writestr(f"{binary}.exe", image)
                archive.writestr("THIRD-PARTY-NOTICES.md", "Sample third-party notices\n")

        args = SimpleNamespace(directory=self.directory, target=target, version="1.0.0", revision=revision)
        fusiform_probes = [f"ck-fusiform 1.0.0 ({revision}) schema 1",
                           '{"provenance": {"build_git_sha": "' + revision + '"}}']
        with patch.object(assets, "probe", side_effect=fusiform_probes), redirect_stdout(io.StringIO()):
            with self.assertRaisesRegex(ValueError, r"ck-models-windows-x64\.zip.*VCRUNTIME140\.dll"):
                assets.verify_target(args)
        self.assertEqual(list(self.directory.glob("*.sha256")), [])
