#!/usr/bin/env python3
"""Run release-build with fake artifacts and extract stage's shell checks without signing."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from textwrap import dedent
import unittest
from zipfile import ZipFile

ROOT = Path(__file__).resolve().parents[2]
ASSETS = ROOT / "scripts/release/assets.py"
MACOS_SIGN = ROOT / "scripts/release/macos-sign-notarize.sh"


# The release job uses Python 3.12; macOS brings an older one, which CI covers for.
@unittest.skipIf(sys.version_info < (3, 11), "needs Python 3.11 or newer")
class ReleaseProvenance(unittest.TestCase):
    def setUp(self):
        self.home = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.repo = self.home / "repo"
        self.tools = self.home / "tools"
        self.stage = self.home / "stage"
        for directory in [self.repo / "scripts", self.repo / "target/release", self.tools]:
            directory.mkdir(parents=True)
        self.put(self.repo / ".gitignore", "/target/\n")
        self.put(self.repo / "scripts/release-build.sh", (ROOT / "scripts/release-build.sh").read_text())
        self.git("init", "-q")
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.invalid")
        self.git("add", ".")
        self.git("commit", "-qm", "baseline")
        self.rev = self.git("rev-parse", "HEAD").stdout.strip()

    def git(self, *args):
        return subprocess.run(["git", *args], cwd=self.repo, check=True, capture_output=True, text=True)

    def shell(self, script, **env):
        return subprocess.run(
            ["bash", "-euo", "pipefail", "-c", script], cwd=self.repo, capture_output=True, text=True,
            env={**os.environ, "PATH": f"{self.tools}:{os.environ['PATH']}", **env},
        )

    def put(self, path, body):
        path.write_text(body, encoding="utf-8")
        path.chmod(0o755)

    def test_release_rejects_failed_or_misidentified_probes(self):
        self.put(self.tools / "cargo", '''#!/usr/bin/env bash
for bin in ck-fusiform ck-models; do
  printf '#!/bin/sh\n%s\n' "$PROBE" > "target/release/$bin"
  chmod +x "target/release/$bin"
done
''')
        cases = [
            ("crash", "exit 17", "version probe failed"),
            ("unknown", "echo 'test (unknown)'", "does not report revision"),
            ("wrong", f"echo 'test ({'a' * 40})'", "does not report revision"),
            ("trial", f"echo 'test 1 ({self.rev}) schema 1 trial'", "is a trial build"),
        ]
        for name, probe, expected in cases:
            with self.subTest(name=name):
                result = self.shell("bash scripts/release-build.sh", PROBE=probe)
                self.assertNotEqual(result.returncode, 0, f"release accepted {name}: {result.stdout}")
                self.assertIn(expected, result.stderr)
        result = self.shell("bash scripts/release-build.sh", PROBE=f"echo 'test ({self.rev})'")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"test ({self.rev})", result.stdout)
        self.assertIn("sha256:", result.stdout)

    def test_intel_build_checks_each_binary_before_packaging(self):
        self.put(self.tools / "cargo", '''#!/bin/sh
set -eu
test "$1 $2 $3 $4 $5" = 'build --locked --release --target x86_64-apple-darwin'
dir="target/$5/release"
mkdir -p "$dir"
for bin in ck-fusiform ck-models; do
  printf '#!/bin/sh\\necho "test (%s)"\\n' "$CK_BUILD_REV" > "$dir/$bin"
  chmod +x "$dir/$bin"
done
''')
        self.put(self.tools / "lipo", '''#!/bin/sh
test "$1" = -archs && test -x "$2" || exit 1
if test "${2##*/}" = "$WRONG_CPU"; then echo arm64; else echo x86_64; fi
''')
        command = "bash scripts/release-build.sh x86_64-apple-darwin"
        result = self.shell(command, WRONG_CPU="")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.count(f"test ({self.rev})"), 2)
        for binary in ("ck-fusiform", "ck-models"):
            with self.subTest(binary=binary):
                result = self.shell(command, WRONG_CPU=binary)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"got arm64 for {binary}", result.stderr)

    def test_linux_release_builds_and_probes_the_glibc_2_28_target(self):
        self.put(self.tools / "cargo", '''#!/usr/bin/env bash
if [[ "$1 $2 $3 $4 $5" != "zigbuild --locked --release --target $RUST_TARGET.2.28" ]]; then
  echo "expected a glibc 2.28 zigbuild, got: $*" >&2
  exit 1
fi
release_dir="target/$RUST_TARGET/release"
mkdir -p "$release_dir"
for bin in ck-fusiform ck-models; do
  printf '#!/bin/sh\necho "test (%s)"\n' "$CK_BUILD_REV" > "$release_dir/$bin"
  chmod +x "$release_dir/$bin"
done
''')
        for target in ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]:
            with self.subTest(target=target):
                result = self.shell('bash scripts/release-build.sh "$RUST_TARGET"', RUST_TARGET=target)
                self.assertEqual(result.returncode, 0, result.stderr)
                hashes = result.stdout.split("sha256:\n", 1)[1].splitlines()
                self.assertEqual([line.split()[-1] for line in hashes], ["ck-fusiform", "ck-models"])

    def test_release_refuses_zip_without_notices(self):
        version = "0.1.0"
        release = self.repo / "target/release"
        for binary in ("ck-fusiform", "ck-models"):
            executable = release / binary
            manifest = f'{{"provenance":{{"build_git_sha":"{self.rev}"}}}}'
            self.put(executable, f'''#!/bin/sh
case "$1" in
  --version) echo '{binary} {version} ({self.rev}) schema 1';;
  --manifest) echo '{manifest}';;
  *) exit 1;;
esac
''')
            with ZipFile(release / f"{binary}-linux-x64.zip", "w") as archive:
                archive.write(executable, binary)

        result = self.shell(f'python3 -B "{ASSETS}" verify-target target/release linux-x64 {version} {self.rev}')
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("THIRD-PARTY-NOTICES.md", result.stderr)

        notices = release / "THIRD-PARTY-NOTICES.md"
        notices.write_bytes(b"Sample third-party notices\n")
        for binary in ("ck-fusiform", "ck-models"):
            result = self.shell(
                f'python3 -B "{ASSETS}" pack target/release target/complete linux-x64 {binary} --notices "{notices}"',
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            with ZipFile(self.repo / "target/complete" / f"{binary}-linux-x64.zip") as archive:
                self.assertCountEqual(archive.namelist(), [binary, notices.name])
                self.assertEqual(archive.read(notices.name), b"Sample third-party notices\n")
        result = self.shell(f'python3 -B "{ASSETS}" verify-target target/complete linux-x64 {version} {self.rev}')
        self.assertEqual(result.returncode, 0, result.stderr)

    def macos_archives(self, directory, target, *, manifest_revision=None, extra_script="", omit_notices=False):
        release = self.repo / "target/release"
        app_zip = directory / f"ck-fusiform-{target}.zip"
        models_zip = directory / f"ck-models-{target}.zip"
        contents = "Model Catalog.app/Contents"
        manifest = json.dumps({"provenance": {"build_git_sha": manifest_revision or self.rev}})
        self.put(release / "ck-fusiform", f'''#!/bin/sh
# Running just the unpacked executable must not satisfy this test.
test -s "${{0%/MacOS/ck-fusiform}}/Info.plist" || exit 17
{extra_script}
case "$1" in
  --version) echo 'ck-fusiform 0.1.0 ({self.rev}) schema 1';;
  --manifest) echo '{manifest}';;
  *) exit 1;;
esac
''')
        self.put(release / "ck-models", f"#!/bin/sh\necho 'ck-models 0.1.0 ({self.rev}) schema 1'\n")
        with ZipFile(app_zip, "w") as archive:
            archive.mkdir(f"{contents}/MacOS/")
            archive.write(release / "ck-fusiform", f"{contents}/MacOS/ck-fusiform")
            archive.writestr(f"{contents}/Info.plist", "Test plist")
            archive.writestr(f"{contents}/Resources/CortexKit.icns", "Test icon")
            archive.writestr(f"{contents}/_CodeSignature/CodeResources", "Test signature")
            archive.writestr(f"{contents}/CodeResources", "Test ticket")
            if not omit_notices:
                archive.writestr(f"{contents}/Resources/THIRD-PARTY-NOTICES.md", "Sample notices\n")
        with ZipFile(models_zip, "w") as archive:
            archive.write(release / "ck-models", "ck-models")
            archive.writestr("THIRD-PARTY-NOTICES.md", "Sample notices\n")
        self.write_checksum(app_zip)
        return app_zip, models_zip

    def write_checksum(self, archive):
        sidecar = archive.with_suffix(".zip.sha256")
        sidecar.write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n", encoding="ascii")
        return sidecar

    def test_signing_packages_the_cli_only_for_the_selected_macos_target(self):
        self.put(self.tools / "codesign", '#!/bin/sh\necho "$*" >> signing.log\n')
        self.put(self.tools / "xcrun", '''#!/bin/sh
test "$1 $2 $3" = "notarytool submit target/signed/ck-models-$RELEASE_TARGET.zip" &&
test -s "$3" && printf '{"status":"Accepted"}\n'
''')
        (self.tools / "python").symlink_to(sys.executable)
        self.put(self.repo / "target/release/ck-models", "#!/bin/sh\nexit 0\n")
        (self.repo / "notices/ck-models").mkdir(parents=True)
        self.put(self.repo / "notices/ck-models/THIRD-PARTY-NOTICES.md", "Sample notices\n")
        self.put(self.repo / "notary-key.p8", "Fake key\n")
        command = f'bash "{MACOS_SIGN}" target/release target/signed notices test-identity'
        credentials = dict(
            APP_STORE_CONNECT_API_KEY_PATH="notary-key.p8",
            APP_STORE_CONNECT_API_KEY_ID="test-key",
            APP_STORE_CONNECT_API_ISSUER_ID="test-issuer",
        )
        for target, error in (("", "macOS release target is required"), ("linux-x64", "unsupported macOS release target")):
            with self.subTest(target=target):
                result = self.shell(command, RELEASE_TARGET=target, **credentials)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(error, result.stderr)
                self.assertFalse((self.repo / "signing.log").exists())
        for target in ("darwin-arm64", "darwin-x64"):
            with self.subTest(target=target):
                result = self.shell(command, RELEASE_TARGET=target, **credentials)
                self.assertEqual(result.returncode, 0, result.stderr)
                with ZipFile(self.repo / f"target/signed/ck-models-{target}.zip") as archive:
                    self.assertCountEqual(archive.namelist(), ["ck-models", "THIRD-PARTY-NOTICES.md"])

    def test_macos_startup_requires_the_native_runner_and_matching_zip_cpus(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        step = workflow.split("- name: Start each program as a customer's download\n", 1)[1]
        startup = dedent(step.split("run: |\n", 1)[1].split("\n      - ", 1)[0])
        for tool in ("sw_vers", "xattr", "spctl"):
            self.put(self.tools / tool, "#!/bin/sh\nexit 0\n")
        self.put(self.tools / "uname", '#!/bin/sh\nprintf "%s\\n" "$HOST_CPU"\n')
        self.put(self.tools / "otool", '''#!/bin/sh
test "$1" = -L && test -x "$2" || exit 1
echo "$2:"
echo '    /usr/lib/libSystem.B.dylib (compatibility version 1.0.0)'
echo '    /System/Library/Frameworks/Security.framework/Versions/A/Security'
if test "${2##*/}" = "$WITH_BREW"; then echo '    /usr/local/lib/libssl.dylib'; fi
''')
        self.put(self.tools / "ditto", '''#!/usr/bin/env python3
from pathlib import Path
from sys import argv
from zipfile import ZipFile

with ZipFile(argv[3]) as archive:
    for member in archive.infolist():
        path = Path(archive.extract(member, argv[4]))
        if not member.is_dir() and (member.external_attr >> 16) & 0o100:
            path.chmod(0o755)
''')
        self.put(self.tools / "lipo", '''#!/bin/sh
test "$1" = -archs && test -x "$2" || exit 1
case "$2" in
  */ck-fusiform) printf '%s\n' "$APP_CPU" ;;
  */ck-models) printf '%s\n' "$CLI_CPU" ;;
  *) exit 1 ;;
esac
''')
        assets = self.repo / "assets"
        assets.mkdir()
        for target, runner, cpu in (("darwin-arm64", "ARM64", "arm64"), ("darwin-x64", "X64", "x86_64")):
            with self.subTest(target=target):
                self.macos_archives(assets, target)
                result = self.shell(startup, RELEASE_TARGET=target, RUNNER_ARCH=runner, HOST_CPU=cpu,
                                    APP_CPU=cpu, CLI_CPU=cpu, RELEASE_REVISION=self.rev)
                self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
                for binary in ("ck-fusiform", "ck-models"):
                    self.assertIn(f"{binary} 0.1.0 ({self.rev})", result.stdout)

        intel = dict(RELEASE_TARGET="darwin-x64", RUNNER_ARCH="X64", HOST_CPU="x86_64",
                     APP_CPU="x86_64", CLI_CPU="x86_64", RELEASE_REVISION=self.rev)
        for override, error in [
            ({"RUNNER_ARCH": "ARM64"}, "cannot be tested natively"),
            ({"APP_CPU": "arm64"}, "ck-fusiform is built for arm64, expected only x86_64"),
            ({"CLI_CPU": "x86_64 arm64"}, "ck-models is built for x86_64 arm64, expected only x86_64"),
            ({"WITH_BREW": "ck-models"}, "ck-models needs a non-system library"),
            ({"WITH_BREW": "ck-fusiform"}, "ck-fusiform needs a non-system library"),
        ]:
            with self.subTest(override=override):
                result = self.shell(startup, **{**intel, **override})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(error, result.stdout)
                self.assertNotIn("schema 1", result.stdout)

    def test_verify_macos_release_probes_the_intact_app_and_checks_its_checksum(self):
        for target in ("darwin-arm64", "darwin-x64"):
            with self.subTest(target=target):
                self.verify_macos_release(target)

    def verify_macos_release(self, target):
        directory = self.repo / "target" / target
        directory.mkdir()
        app_zip, models_zip = self.macos_archives(directory, target)
        command = f'python3 -B "{ASSETS}" verify-target "{directory}" {target} 0.1.0 {self.rev}'
        result = self.shell(command)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"{app_zip.name}: ck-fusiform 0.1.0 ({self.rev})", result.stdout)
        self.assertIn(f"{models_zip.name}: ck-models 0.1.0 ({self.rev})", result.stdout)
        self.assertTrue(models_zip.with_suffix(".zip.sha256").is_file())

        sidecar = app_zip.with_suffix(".zip.sha256")
        sidecar.write_text("wrong checksum\n", encoding="ascii")
        result = self.shell(command)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("checksum does not match the ZIP", result.stderr)
        self.assertEqual(sidecar.read_text(encoding="ascii"), "wrong checksum\n")

        for options, error in [
            ({"omit_notices": True}, "missing ZIP members: Model Catalog.app/Contents/Resources/THIRD-PARTY-NOTICES.md"),
            ({"manifest_revision": "0" * 40}, "--manifest reports"),
            ({"extra_script": "# /Users/runner/build"}, "contains build paths"),
            (
                {"extra_script": f"[ $1 != --version ] || {{ echo 'ck-fusiform 0.1.0 ({self.rev}) schema 1 trial'; exit; }}"},
                "a trial build must never be released",
            ),
        ]:
            with self.subTest(target=target, error=error):
                self.macos_archives(directory, target, **options)
                result = self.shell(command)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(error, result.stderr)

    def test_assemble_preserves_the_macos_app_and_rejects_files_beside_it(self):
        directory = self.repo / "target/archives"
        directory.mkdir()
        macos = [self.macos_archives(directory, target) for target in ("darwin-arm64", "darwin-x64")]
        for _, models_zip in macos:
            self.write_checksum(models_zip)
        app_zip, models_zip = macos[1]
        program = self.repo / "target/release/ck-models"
        for target in ("linux-x64", "linux-arm64", "windows-x64", "windows-arm64"):
            for binary in ("ck-fusiform", "ck-models"):
                path = directory / f"{binary}-{target}.zip"
                with ZipFile(path, "w") as archive:
                    archive.write(program, binary + (".exe" if target.startswith("windows-") else ""))
                    archive.writestr("THIRD-PARTY-NOTICES.md", "Sample notices\n")
                self.write_checksum(path)

        output = self.repo / "target/assembled"
        command = f'cd "{ROOT}" && python3 -B "{ASSETS}" assemble "{directory}"'
        result = self.shell(f'{command} "{output}" {self.rev}', FUSIFORM_REQUIRES_CORE="0.25.12")
        self.assertEqual(result.returncode, 0, result.stderr)
        for app, models in macos:
            self.assertEqual((output / app.name).read_bytes(), app.read_bytes())
            self.assertEqual((output / models.name).read_bytes(), models.read_bytes())
        causes = output / "causes-fusiform.json"
        self.assertEqual(causes.read_bytes(), (ROOT / "crates/fusiform-module" / causes.name).read_bytes())
        checksum = (output / "causes-fusiform.json.sha256").read_text(encoding="ascii")
        self.assertEqual(checksum, f"{hashlib.sha256(causes.read_bytes()).hexdigest()}  {causes.name}\n")
        manifest = json.loads((output / "release-manifest.json").read_bytes())
        self.assertEqual(manifest["binaries"], {binary: {"reports": self.rev} for binary in ("ck-fusiform", "ck-models")})
        self.assertEqual(manifest["requires_core"], "0.25.12")

        # A tag publishes this folder later, so it must still be the same then.
        def check_release(revision=self.rev, floor="0.25.12"):
            return self.shell(
                f'cd "{ROOT}" && python3 -B "{ASSETS}" check-release "{output}" {revision}',
                FUSIFORM_REQUIRES_CORE=floor,
            )

        result = check_release()
        self.assertEqual(result.returncode, 0, result.stderr)
        for app, models in macos:
            self.assertIn(app.name, result.stdout)
            self.assertIn(models.name, result.stdout)

        for archive in (app_zip, models_zip):
            required = output / archive.name
            wrong_target = output / archive.name.replace("darwin-x64", "darwin-intel")
            required.rename(wrong_target)
            result = check_release()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(f"missing ['{required.name}']", result.stderr)
            self.assertIn(f"unexpected ['{wrong_target.name}']", result.stderr)
            wrong_target.rename(required)

        intel_checksum = output / models_zip.with_suffix(".zip.sha256").name
        valid_checksum = intel_checksum.read_bytes()
        intel_checksum.unlink()
        result = check_release()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"missing ['{intel_checksum.name}']", result.stderr)
        intel_checksum.write_bytes(b"incorrect checksum\n")
        self.assertIn("checksum does not match the ZIP", check_release().stderr)
        intel_checksum.write_bytes(valid_checksum)

        for result in (check_release("0" * 40), check_release(floor="0.26.0")):
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("release-manifest.json", result.stderr)
        page = output / "module-fusiform.md"
        text = page.read_bytes()
        page.write_bytes(text + b"changed\n")
        self.assertIn("module-fusiform.md", check_release().stderr)
        page.write_bytes(text)
        original_causes = causes.read_bytes()
        causes.write_bytes(original_causes + b"\n")
        self.assertIn(causes.name, check_release().stderr)
        causes.write_bytes(original_causes)
        self.put(output / "extra.txt", "")
        self.assertIn("extra.txt", check_release().stderr)
        (output / "extra.txt").unlink()
        (output / app_zip.name).write_bytes(models_zip.read_bytes())
        self.assertNotEqual(check_release().returncode, 0)

        with ZipFile(app_zip, "a") as archive:
            archive.writestr("THIRD-PARTY-NOTICES.md", "Unexpected root notices\n")
        self.write_checksum(app_zip)
        result = self.shell(f'{command} "{output}-bad" {self.rev}', FUSIFORM_REQUIRES_CORE="0.25.12")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unexpected ZIP member THIRD-PARTY-NOTICES.md", result.stderr)

    def find_tested_run(self, *pages):
        self.put(self.tools / "gh", '''#!/bin/sh
case "$2" in
  *artifacts*)
    if [ "$3" = --paginate ] && [ "$4" = --slurp ]; then
      printf '%s' "$ARTIFACT_PAGES"
    else
      printf '%s' "$FIRST_ARTIFACT_PAGE"
    fi ;;
  *) id=${2##*/}; printf '{"event": "%s", "conclusion": "success", "path": ".github/workflows/release.yml@refs/heads/master"}' \
       "$([ "$id" = 3 ] && echo push || echo workflow_dispatch)" ;;
esac
''')

        artifact_pages = [
            {"artifacts": [
                {"expired": expired, "workflow_run": {"id": run, "head_sha": revision}}
                for run, revision, expired in runs
            ]}
            for runs in pages
        ]
        return self.shell(
            f'python3 -B "{ASSETS}" tested-run {self.rev}',
            GITHUB_REPOSITORY="cortexkit/fusiform",
            ARTIFACT_PAGES=json.dumps(artifact_pages),
            FIRST_ARTIFACT_PAGE=json.dumps(artifact_pages[0]),
        )

    def test_a_tag_takes_the_packages_of_exactly_one_tested_run(self):
        one = (1, self.rev, False)
        others = [(3, self.rev, False), (4, "0" * 40, False), (5, self.rev, True)]
        result = self.find_tested_run([one, *others], [one])
        self.assertEqual((result.returncode, result.stdout), (0, "1\n"), result.stderr)
        self.assertIn("no finished run", self.find_tested_run(others).stderr)

    def test_a_tag_finds_a_tested_run_on_the_next_artifact_page(self):
        result = self.find_tested_run([(3, self.rev, False)] * 100, [(1, self.rev, False)])
        self.assertEqual((result.returncode, result.stdout), (0, "1\n"), result.stderr)

    def test_a_tag_refuses_matching_runs_split_across_artifact_pages(self):
        mixed = [(1, self.rev, False)] + [(3, self.rev, False)] * 99
        result = self.find_tested_run(mixed, [(2, self.rev, False)])
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")
        self.assertIn("runs [1, 2] all made packages", result.stderr)

    def test_stage_refuses_and_cleans_failed_signing_or_probe(self):
        self.put(self.repo / "scripts/release-build.sh", "#!/bin/sh\nexit 0\n")
        self.git("add", "scripts/release-build.sh")
        self.git("commit", "-qm", "stub build")
        self.rev = self.git("rev-parse", "HEAD").stdout.strip()
        self.put(self.tools / "codesign", '''#!/bin/sh
[ "$SIGN_FAIL" != "$1" ] || { echo "signature check failed" >&2; exit 17; }
[ "$1" != "-dv" ] || echo "(runtime)"
''')
        for name, fail, probe in [
            ("sign", "--force", "exit 0"), ("verify", "--verify", "exit 0"),
            ("inspect", "-dv", "exit 0"), ("launch", "", "exit 18"),
            ("unstamped", "", "echo 'test (unknown)'"),
            ("trial", "", f"echo 'test 1 ({self.rev}) schema 1 trial'"),
        ]:
            with self.subTest(name=name):
                for bin in ["ck-fusiform", "ck-models"]:
                    self.put(self.repo / "target/release" / bin, "#!/bin/sh\n" + probe + "\n")
                result = self.stage_checks(SIGN_FAIL=fail)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("REFUSING TO STAGE", result.stderr)
                self.assertFalse(self.stage.exists(), f"{name} left an incomplete stage")

    def test_stage_refuses_a_changed_build_tree(self):
        for mutation in ["git commit --allow-empty -qm moved", "printf x > untracked-change"]:
            with self.subTest(mutation=mutation):
                self.put(self.repo / "scripts/release-build.sh", "#!/bin/sh\n" + mutation + "\n")
                self.git("add", "scripts/release-build.sh")
                self.git("commit", "-qm", "stub build")
                self.rev = self.git("rev-parse", "HEAD").stdout.strip()
                result = self.stage_checks(SIGN_FAIL="")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("changed during the build", result.stderr)
                self.assertFalse(self.stage.exists())
                (self.repo / "untracked-change").unlink(missing_ok=True)

    def test_stage_declaration_uses_the_verified_revision(self):
        self.git("commit", "--allow-empty", "-qm", "moved after validation")
        src = (ROOT / "scripts/stage.sh").read_text(encoding="utf-8")
        declaration = 'declaration="' + src.split('declaration="', 1)[1].split("\nfor name", 1)[0]
        result = self.shell(declaration + '\nprintf "%s\\n" "$declaration"', STAGE=str(self.stage), HEAD_REV=self.rev)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"revision={self.rev}\n", result.stdout)

    def stage_checks(self, **env):
        src = (ROOT / "scripts/stage.sh").read_text(encoding="utf-8")
        checks = src.split("# FUSIFORM_PREBUILT_DIR names", 1)[1].split('echo "rev ', 1)[0]
        return self.shell(
            'ckdev_run() { "$@"; }\n# FUSIFORM_PREBUILT_DIR names' + checks,
            STAGE=str(self.stage), HEAD_REV=self.rev, IDENTITY="test", **env,
        )


if __name__ == "__main__":
    unittest.main()
