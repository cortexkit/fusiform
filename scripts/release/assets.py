"""Package and verify Fusiform's installer assets on the release runners."""

import argparse
import filecmp
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import subprocess
import sys
import tempfile
from zipfile import ZIP_DEFLATED, BadZipFile, ZipFile

from check_windows_imports import check_executable


BINARIES = ("ck-fusiform", "ck-models")
NOTICES = "THIRD-PARTY-NOTICES.md"
APP_CONTENTS = "Model Catalog.app/Contents"
APP_PROGRAM = f"{APP_CONTENTS}/MacOS/ck-fusiform"
APP_FILES = frozenset({
    APP_PROGRAM,
    f"{APP_CONTENTS}/Info.plist",
    f"{APP_CONTENTS}/Resources/CortexKit.icns",
    f"{APP_CONTENTS}/Resources/{NOTICES}",
    f"{APP_CONTENTS}/_CodeSignature/CodeResources",
    f"{APP_CONTENTS}/CodeResources",
})
APP_DIRS = {f"{parent}/" for name in APP_FILES for parent in PurePosixPath(name).parents if parent.parts}
# The documentation site takes each module's page from its newest release,
# under this asset name, with a checksum sidecar like the binaries'.
MODULE_PAGE = Path("docs/module/fusiform.md")
MODULE_PAGE_ASSET = "module-fusiform.md"
CAUSES_LIST = Path("crates/fusiform-module/causes-fusiform.json")
WORKFLOW = ".github/workflows/release.yml"
STORE_SCHEMA = Path("crates/fusiform-store/src/schema.rs")
MACOS_TARGETS = ("darwin-arm64", "darwin-x64")
TARGETS = (*MACOS_TARGETS, "linux-x64", "linux-arm64", "windows-x64", "windows-arm64")
GLIBC_FLOOR = (2, 28)
TRIPLET = r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)"


def archive_path(directory, target, binary):
    return directory / f"{binary}-{target}.zip"


def member_name(target, binary):
    return f"{binary}.exe" if target.startswith("windows-") else binary


def is_module_app(target, binary):
    return target in MACOS_TARGETS and binary == "ck-fusiform"


def pack(args):
    if is_module_app(args.target, args.binary):
        raise ValueError("macOS ck-fusiform must be packaged by the macOS module app action")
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


def verify_checksum(archive):
    sidecar = archive.with_suffix(".zip.sha256")
    if sidecar.read_bytes() != checksum(archive):
        raise ValueError(f"{sidecar}: checksum does not match the ZIP")


def app_members(archive):
    """Allow only the notarized app layout before extracting any entries."""
    seen = set()
    files = []
    for entry in archive.infolist():
        name = entry.filename
        mode = entry.external_attr >> 16
        if name in seen:
            raise ValueError(f"{archive.filename}: duplicate ZIP member {name}")
        seen.add(name)
        if name in APP_DIRS and stat.S_IFMT(mode) in (0, stat.S_IFDIR):
            continue
        if name not in APP_FILES:
            raise ValueError(f"{archive.filename}: unexpected ZIP member {name}; expected only Model Catalog.app")
        if not entry.file_size or stat.S_IFMT(mode) not in (0, stat.S_IFREG):
            raise ValueError(f"{archive.filename}: {name} must be a nonempty regular file")
        if name == APP_PROGRAM and (not stat.S_ISREG(mode) or not mode & stat.S_IXUSR):
            raise ValueError(f"{archive.filename}: {name} must be a regular executable")
        files.append(entry)
    if missing := APP_FILES - seen:
        raise ValueError(f"{archive.filename}: missing ZIP members: {', '.join(sorted(missing))}")
    return files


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
        app = is_module_app(args.target, binary)
        if app:
            verify_checksum(path)
        # Match the app action's scratch location; macOS can delay launches from TMPDIR.
        scratch_dir = "/tmp" if app and sys.platform == "darwin" else None
        with ZipFile(path) as archive, tempfile.TemporaryDirectory(dir=scratch_dir) as scratch:
            if app:
                # The signed executable cannot run without the surrounding app.
                members = app_members(archive)
                executable_name = APP_PROGRAM
            else:
                member = archive_member(archive, args.target, binary)
                members = [member]
                executable_name = member.filename
            for entry in members:
                extracted = Path(scratch) / entry.filename
                extracted.parent.mkdir(parents=True, exist_ok=True)
                with archive.open(entry) as source, extracted.open("xb") as destination:
                    shutil.copyfileobj(source, destination)
            executable = Path(scratch) / executable_name
            executable.chmod(0o755)
            try:
                check_build_paths(executable, checkout)
                if args.target.startswith("windows-"):
                    check_executable(executable)
            except ValueError as error:
                raise ValueError(f"{path}: {error}") from error
            version = probe(executable, "--version")
            # Built with `trial-key-list`: it trusts a key that anybody can sign with.
            if "trial" in version.split():
                raise ValueError(f"{path}: a trial build must never be released: {version!r}")
            reported = re.fullmatch(rf"{binary} (\S+) \({args.revision}\) schema \S+", version)
            if not reported or (binary == "ck-fusiform" and reported[1] != args.version):
                raise ValueError(f"{path}: unexpected --version for {args.revision}: {version!r}")
            if binary == "ck-fusiform":
                manifest = json.loads(probe(executable, "--manifest"))
                revision = manifest["provenance"]["build_git_sha"]
                if revision != args.revision:
                    raise ValueError(f"{path}: --manifest reports {revision!r}, expected {args.revision}")
            print(f"{path.name}: {version}")
        if not app:
            verified.append(path)
    for path in verified:
        path.with_suffix(".zip.sha256").write_bytes(checksum(path))


def validate_revision(revision):
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise ValueError("expected a full 40-character Git commit SHA")


def core_floor():
    floor = os.environ.get("FUSIFORM_REQUIRES_CORE", "")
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
    floor = core_floor()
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
            verify_checksum(path)
            with ZipFile(path) as archive:
                if is_module_app(target, binary):
                    app_members(archive)
                else:
                    archive_member(archive, target, binary)
                if archive.testzip() is not None:
                    raise ValueError(f"{path}: ZIP integrity check failed")
            shutil.copyfile(path, args.output / path.name)
            shutil.copyfile(sidecar, args.output / sidecar.name)

    page = args.output / MODULE_PAGE_ASSET
    shutil.copyfile(MODULE_PAGE, page)
    if not page.read_text(encoding="utf-8").strip():
        raise ValueError(f"{MODULE_PAGE}: the module page is empty")
    (args.output / f"{MODULE_PAGE_ASSET}.sha256").write_bytes(checksum(page))

    causes = args.output / CAUSES_LIST.name
    shutil.copyfile(CAUSES_LIST, causes)
    (args.output / f"{causes.name}.sha256").write_bytes(checksum(causes))

    manifest: dict[str, object] = {
        "binaries": {binary: {"reports": args.revision} for binary in BINARIES},
        "stores": store_formats(STORE_SCHEMA.read_text(encoding="utf-8")),
        # Backup and Restore can put store.db back by copying it over the module's
        # database. Readers that predate this member pass over keys they do not know.
        "restore": {"how": "copy"},
        "requires_core": floor,
    }
    (args.output / "release-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(f"Verified {len(archives)} ZIPs and sidecars, the module page and the causes list; prepared {len(list(args.output.iterdir()))} files in {args.output}")


def check_release(args):
    """Check that a finished folder is what `assemble` makes of its archives now."""
    with tempfile.TemporaryDirectory() as scratch:
        archives = Path(scratch) / "archives"
        archives.mkdir()
        for path in args.directory.iterdir():
            if path.name.endswith((".zip", ".zip.sha256")):
                shutil.copyfile(path, archives / path.name)
        expected = Path(scratch) / "release"
        assemble(argparse.Namespace(directory=archives, output=expected, revision=args.revision))
        names = {path.name for path in args.directory.iterdir()} | {path.name for path in expected.iterdir()}
        _, different, missing = filecmp.cmpfiles(args.directory, expected, names, shallow=False)
    if different or missing:
        raise ValueError(f"{args.directory} isn't the release of {args.revision}: {sorted(different + missing)}")
    for path in sorted(args.directory.glob("*.json")) + sorted(args.directory.glob("*.zip")):
        print(checksum(path).decode("ascii"), end="")


def github(path, *options):
    return json.loads(subprocess.run(["gh", "api", path, *options], check=True, stdout=subprocess.PIPE).stdout)


def tested_run(args):
    """Print the id of the one run that made this commit's packages.

    People install and test the packages of a run that was started by hand, and a
    tag publishes exactly those. With two such runs nobody could tell which files
    were tested, so that stops the release.
    """
    validate_revision(args.revision)
    repository = f"repos/{os.environ['GITHUB_REPOSITORY']}/actions"
    pages = github(f"{repository}/artifacts?name=release-assets&per_page=100", "--paginate", "--slurp")
    ids = {
        artifact["workflow_run"]["id"]
        for page in pages
        for artifact in page["artifacts"]
        if not artifact["expired"] and artifact["workflow_run"]["head_sha"] == args.revision
    }
    runs = []
    for run_id in sorted(ids):
        run = github(f"{repository}/runs/{run_id}")
        found = (run["event"], run["conclusion"], run["path"].partition("@")[0])
        if found == ("workflow_dispatch", "success", WORKFLOW):
            runs.append(run_id)
    if not runs:
        raise ValueError(f"no finished run made packages from {args.revision}; start this workflow by hand and test its files first")
    if len(runs) > 1:
        raise ValueError(f"runs {runs} all made packages from {args.revision}; delete those whose files weren't tested")
    print(runs[0])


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
    finished = commands.add_parser("check-release")
    finished.add_argument("directory", type=Path)
    finished.add_argument("revision")
    commands.add_parser("tested-run").add_argument("revision")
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
            print(f"requires_core: {core_floor()}")
        elif args.command == "check-release":
            check_release(args)
        elif args.command == "tested-run":
            tested_run(args)
        elif args.command == "check-glibc":
            check_glibc(args)
    except (BadZipFile, KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"release assets: {error}\n")


if __name__ == "__main__":
    main()
