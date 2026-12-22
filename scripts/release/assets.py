"""Package and verify Fusiform's installer assets on the release runners."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tempfile
from zipfile import ZIP_DEFLATED, BadZipFile, ZipFile

from check_windows_imports import check_executable


BINARIES = ("ck-fusiform", "ck-models")
NOTICES = "THIRD-PARTY-NOTICES.md"
# The documentation site takes each module's page from its newest release,
# under this asset name, with a checksum sidecar like the binaries'.
MODULE_PAGE = Path("docs/module/fusiform.md")
MODULE_PAGE_ASSET = "module-fusiform.md"
STORE_SCHEMA = Path("crates/fusiform-store/src/schema.rs")
TARGETS = ("darwin-arm64", "linux-x64", "linux-arm64", "windows-x64", "windows-arm64")
GLIBC_FLOOR = (2, 28)
TRIPLET = r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)"


def archive_path(directory, target, binary):
    return directory / f"{binary}-{target}.zip"


def member_name(target, binary):
    return f"{binary}.exe" if target.startswith("windows-") else binary


def pack(args):
    name = member_name(args.target, args.binary)
    if not args.notices.is_file() or not args.notices.stat().st_size:
        raise ValueError(f"{args.notices}: a nonempty {NOTICES} is required")
    args.directory.mkdir(parents=True, exist_ok=True)
    with ZipFile(archive_path(args.directory, args.target, args.binary), "x", ZIP_DEFLATED) as archive:
        archive.write(args.source / name, arcname=name)
        archive.write(args.notices, arcname=NOTICES)


def checksum(archive):
    digest = hashlib.sha256()
    with archive.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return f"{digest.hexdigest()}  {archive.name}\n".encode("ascii")


def archive_member(archive, target, binary):
    expected = member_name(target, binary)
    entries = archive.infolist()
    if len(entries) != 2 or {entry.filename for entry in entries} != {expected, NOTICES}:
        raise ValueError(f"{archive.filename}: expected only {expected} and {NOTICES} at the ZIP root")
    notices = archive.getinfo(NOTICES)
    if not notices.file_size or stat.S_IFMT(notices.external_attr >> 16) not in (0, stat.S_IFREG):
        raise ValueError(f"{archive.filename}: {NOTICES} must be a nonempty regular file")
    executable = archive.getinfo(expected)
    if not executable.file_size:
        raise ValueError(f"{archive.filename}: {expected} must be nonempty")
    if not target.startswith("windows-"):
        mode = executable.external_attr >> 16
        if not stat.S_ISREG(mode) or not mode & stat.S_IXUSR:
            raise ValueError(f"{archive.filename}: {expected} must be a regular executable")
    return executable


def probe(path, flag):
    return subprocess.check_output([str(path), flag], text=True, timeout=15).strip()


def check_glibc(args):
    floor = ".".join(map(str, GLIBC_FLOOR))
    incompatible = []
    for binary in args.binaries:
        version_info = subprocess.check_output(
            ["readelf", "--wide", "--version-info", "--", str(binary)],
            env=dict(os.environ, LC_ALL="C"), text=True,
        )
        # Version needs entries put Name before Flags; version definitions
        # put Flags first and describe exports, not runtime requirements.
        versions = re.findall(r"^\s*0x[0-9a-f]+:\s+Name: GLIBC_([0-9]+(?:\.[0-9]+)+)\s+Flags:", version_info, re.M)
        required = max((tuple(map(int, version.split("."))) for version in versions), default=None)
        if required is None:
            print(f"{binary}: no GLIBC version requirements")
            continue
        version = ".".join(map(str, required))
        print(f"{binary}: requires GLIBC_{version} (limit GLIBC_{floor})")
        if required > GLIBC_FLOOR:
            incompatible.append(f"{binary} requires GLIBC_{version}")
    if incompatible:
        raise ValueError(f"glibc requirement exceeds GLIBC_{floor}: {', '.join(incompatible)}")


def check_build_paths(executable, checkout):
    # A bare prefix or a placeholder in help text is not a machine path.
    component = rb"(?=[^/\\\x00-\x20\x7f<>\"'])"
    boundary = rb"(?![A-Za-z0-9._-])"
    checkout_root = rb"[/\\]".join(re.escape(part) for part in os.fsencode(checkout.as_posix()).split(b"/"))
    roots = (
        ("/Users/", rb"(?<![A-Za-z]:)/Users/" + component, 0),
        ("/home/runner", rb"/home/runner" + boundary, 0),
        ("D:\\a\\", rb"D:[/\\]a[/\\]" + component, re.IGNORECASE),
        ("C:\\Users\\", rb"C:[/\\]Users[/\\]" + component, re.IGNORECASE),
        ("build checkout", checkout_root + boundary, re.IGNORECASE if checkout.drive else 0),
    )
    data = executable.read_bytes()
    examples = []
    for label, root, flags in roots:
        if match := re.search(root + rb"[ -~]{0,120}", data, flags):
            examples.append(f"{label}: {match[0].decode('utf-8', errors='backslashreplace')}")
    if examples:
        raise ValueError(f"{executable.name} contains build paths ({'; '.join(examples)})")


def verify_target(args):
    validate_revision(args.revision)
    checkout = Path(__file__).resolve().parents[2]
    verified = []
    for binary in BINARIES:
        path = archive_path(args.directory, args.target, binary)
        # Test the extracted release bytes, including the effect of hardened
        # runtime on macOS, not just the pre-signing build in target/release.
        with ZipFile(path) as archive, tempfile.TemporaryDirectory() as scratch:
            member = archive_member(archive, args.target, binary)
            executable = Path(scratch) / member.filename
            with archive.open(member) as source, executable.open("xb") as destination:
                shutil.copyfileobj(source, destination)
            executable.chmod(0o755)
            try:
                check_build_paths(executable, checkout)
                if args.target.startswith("windows-"):
                    check_executable(executable)
            except ValueError as error:
                raise ValueError(f"{path}: {error}") from error
            version = probe(executable, "--version")
            reported = re.fullmatch(rf"{binary} (\S+) \({args.revision}\) schema \S+", version)
            if not reported or (binary == "ck-fusiform" and reported[1] != args.version):
                raise ValueError(f"{path}: unexpected --version for {args.revision}: {version!r}")
            if binary == "ck-fusiform":
                manifest = json.loads(probe(executable, "--manifest"))
                revision = manifest["provenance"]["build_git_sha"]
                if revision != args.revision:
                    raise ValueError(f"{path}: --manifest reports {revision!r}, expected {args.revision}")
            print(f"{path.name}: {version}")
        verified.append(path)
    for path in verified:
        path.with_suffix(".zip.sha256").write_bytes(checksum(path))


def validate_revision(revision):
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise ValueError("expected a full 40-character Git commit SHA")


def core_floor(dry_run):
    floor = os.environ.get("FUSIFORM_REQUIRES_CORE", "")
    if not floor and dry_run:
        return None
    if not re.fullmatch(TRIPLET, floor):
        raise ValueError("FUSIFORM_REQUIRES_CORE must be set to the confirmed MAJOR.MINOR.PATCH floor before publishing")
    return floor


def store_formats(source):
    """The databases that `ck upgrade` copies first, with their schema numbers."""
    versions = [int(number) for number in re.findall(r"^\s+version: ([0-9]+),$", source, re.MULTILINE)]
    if not versions or versions != list(range(1, len(versions) + 1)):
        raise ValueError(f"{STORE_SCHEMA}: expected consecutive migration versions, found {versions}")
    return {"store.db": versions[-1]}


def assemble(args):
    validate_revision(args.revision)
    floor = core_floor(args.dry_run)
    archives = [archive_path(args.directory, target, binary) for target in TARGETS for binary in BINARIES]
    files = {path.name for path in archives} | {f"{path.name}.sha256" for path in archives}
    actual = {path.name for path in args.directory.iterdir()}
    if actual != files:
        raise ValueError(f"wrong asset inventory: missing {sorted(files - actual)}; unexpected {sorted(actual - files)}")
    args.output.mkdir(parents=True)
    for target in TARGETS:
        for binary in BINARIES:
            path = archive_path(args.directory, target, binary)
            sidecar = path.with_suffix(".zip.sha256")
            if sidecar.read_bytes() != checksum(path):
                raise ValueError(f"{sidecar}: checksum does not match the ZIP")
            with ZipFile(path) as archive:
                archive_member(archive, target, binary)
                if archive.testzip() is not None:
                    raise ValueError(f"{path}: ZIP integrity check failed")
            # Verify both Windows targets even when they are withheld from publication.
            if not target.startswith("windows-") or args.dry_run or args.publish_windows:
                shutil.copyfile(path, args.output / path.name)
                shutil.copyfile(sidecar, args.output / sidecar.name)

    page = args.output / MODULE_PAGE_ASSET
    shutil.copyfile(MODULE_PAGE, page)
    if not page.read_text(encoding="utf-8").strip():
        raise ValueError(f"{MODULE_PAGE}: the module page is empty")
    (args.output / f"{MODULE_PAGE_ASSET}.sha256").write_bytes(checksum(page))

    manifest: dict[str, object] = {
        "binaries": {binary: {"reports": args.revision} for binary in BINARIES},
        "stores": store_formats(STORE_SCHEMA.read_text(encoding="utf-8")),
    }
    if floor is not None:
        manifest["requires_core"] = floor
    (args.output / "release-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(f"Verified {len(archives)} ZIPs and sidecars and the module page; prepared {len(list(args.output.iterdir()))} files in {args.output}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    packaging = commands.add_parser("pack")
    packaging.add_argument("source", type=Path)
    packaging.add_argument("directory", type=Path)
    packaging.add_argument("target", choices=TARGETS)
    packaging.add_argument("binary", choices=BINARIES)
    packaging.add_argument("--notices", type=Path, required=True)
    verification = commands.add_parser("verify-target")
    verification.add_argument("directory", type=Path)
    verification.add_argument("target", choices=TARGETS)
    verification.add_argument("version")
    verification.add_argument("revision")
    assembly = commands.add_parser("assemble")
    assembly.add_argument("directory", type=Path)
    assembly.add_argument("output", type=Path)
    assembly.add_argument("revision")
    assembly.add_argument("--dry-run", action="store_true")
    assembly.add_argument("--publish-windows", action="store_true")
    commands.add_parser("check-floor")
    glibc = commands.add_parser("check-glibc")
    glibc.add_argument("binaries", nargs="+", type=Path)
    args = parser.parse_args()
    try:
        if args.command == "pack":
            pack(args)
        elif args.command == "verify-target":
            verify_target(args)
        elif args.command == "assemble":
            assemble(args)
        elif args.command == "check-floor":
            print(f"requires_core: {core_floor(dry_run=False)}")
        elif args.command == "check-glibc":
            check_glibc(args)
    except (BadZipFile, KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"release assets: {error}\n")


if __name__ == "__main__":
    main()
