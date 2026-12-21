"""Reject Visual C++ Redistributable DLLs in a PE's normal and delay imports."""

import argparse
from pathlib import Path
import re
import struct
import sys


VC_RUNTIME = re.compile(
    r"(?:(?:vcruntime|msvcp|concrt|vcomp|vccorlib).*|msvcr[0-9]+.*|ucrtbased)\.dll",
    re.IGNORECASE | re.ASCII,
)


class PEImports:
    def __init__(self, data):
        self.data = data
        if data[:2] != b"MZ":
            raise ValueError("missing PE DOS signature")
        pe, = self.unpack("<I", 0x3C)
        if pe < 64 or data[pe : pe + 4] != b"PE\0\0":
            raise ValueError("missing PE signature")

        coff = pe + 4
        section_count, = self.unpack("<H", coff + 2)
        optional_size, = self.unpack("<H", coff + 16)
        optional = coff + 20
        magic, = self.unpack("<H", optional)
        if magic == 0x10B:  # PE32
            directory_offset, base_offset, base_format = 96, 28, "<I"
        elif magic == 0x20B:  # PE32+
            directory_offset, base_offset, base_format = 112, 24, "<Q"
        else:
            raise ValueError("unsupported PE optional header")
        sections = optional + optional_size
        if optional_size < directory_offset or sections + 40 * section_count > len(data):
            raise ValueError("truncated PE headers")

        self.directory_count, = self.unpack("<I", optional + directory_offset - 4)
        if self.directory_count > (optional_size - directory_offset) // 8:
            raise ValueError("truncated PE data directories")
        self.directories = optional + directory_offset
        self.image_base, = self.unpack(base_format, optional + base_offset)
        header_size, = self.unpack("<I", optional + 60)
        if not sections + 40 * section_count <= header_size <= len(data):
            raise ValueError("invalid PE header size")

        # Map RVAs to on-disk bytes, not the zero-filled tails of loaded sections.
        self.ranges = [(0, 0, header_size)]
        for offset in range(sections, sections + 40 * section_count, 40):
            rva, size, raw = self.unpack("<III", offset + 12)
            if size:
                if raw + size > len(data):
                    raise ValueError("truncated PE section")
                self.ranges.append((rva, raw, size))

    def unpack(self, fmt, offset):
        try:
            return struct.unpack_from(fmt, self.data, offset)
        except struct.error as error:
            raise ValueError("truncated PE data") from error

    def raw_range(self, rva):
        for start, offset, size in self.ranges:
            if start <= rva < start + size:
                return offset + rva - start, offset + size
        raise ValueError(f"PE RVA {rva:#x} is not backed by file bytes")

    def names(self, directory, descriptor_size, name_offset):
        if directory >= self.directory_count:
            return []
        rva, size = self.unpack("<II", self.directories + 8 * directory)
        if rva == size == 0:
            return []
        if not rva or not size:
            raise ValueError("incomplete PE import directory")
        start, limit = self.raw_range(rva)
        if start + size > limit:
            raise ValueError("truncated PE import directory")

        names = []
        for offset in range(start, start + size - descriptor_size + 1, descriptor_size):
            if not any(self.data[offset : offset + descriptor_size]):
                return names
            name_rva, = self.unpack("<I", offset + name_offset)
            if directory == 13:
                attributes, = self.unpack("<I", offset)
                if attributes == 0:
                    # The older delay descriptor stores an address, not an RVA.
                    name_rva -= self.image_base
                elif attributes != 1:
                    raise ValueError("unsupported PE delay-import attributes")
            if name_rva <= 0:
                raise ValueError("missing PE import name")
            name_start, name_limit = self.raw_range(name_rva)
            name_end = self.data.find(b"\0", name_start, name_limit)
            if name_end <= name_start:
                raise ValueError("empty or unterminated PE import name")
            names.append(self.data[name_start:name_end].decode("ascii"))
        raise ValueError("unterminated PE import directory")


def check_executable(path):
    image = PEImports(path.read_bytes())
    normal = image.names(1, 20, 12)
    delayed = image.names(13, 32, 4)
    forbidden = [name for name in normal + delayed if VC_RUNTIME.fullmatch(name)]
    if forbidden:
        raise ValueError(f"forbidden Visual C++ runtime DLLs: {', '.join(forbidden)}")
    print(f"{path.name}: PE imports: {', '.join(normal) or '(none)'}; "
          f"delay imports: {', '.join(delayed) or '(none)'}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executables", nargs="+", type=Path)
    failed = False
    for path in parser.parse_args().executables:
        try:
            check_executable(path)
        except (OSError, ValueError) as error:
            print(f"{path}: {error}", file=sys.stderr)
            failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
