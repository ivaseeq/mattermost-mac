"""Apple Silicon CLI contract tests. All signing and identity results are synthetic."""
import hashlib
import io
import json
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest
import zipfile

CLIENT = Path(__file__).resolve().parents[1]
TEAM = "ABCDE12345"
CERT = "a" * 40
DEVELOPER = ["--developer-id", TEAM]
ZIP = "Postroom-0.3.0-test-macos-arm64.zip"

# These stand-ins see only a disposable text executable. Keep codesign entirely
# outside the real signing path, even for positive cases.
TOOLS = r"""#!/bin/bash
set -eu
case ${0##*/} in
    cargo)
        [[ "$SCENARIO" != cacheless ]] || exit 17
        case "$1" in
            pkgid) echo 'path+file:///fixture#postroom@0.3.0-test' ;;
            tree)
                echo "postroom v0.3.0-test ($FIXTURE_CLIENT) | MIT"
                echo 'fixture-notice v1.0.0 | MIT' ;;
            *) exit 19 ;;
        esac ;;
    lipo) echo arm64 ;;
    xcrun) echo '    minos 11.0' ;;
    otool|sips) exit 0 ;;
    iconutil) echo icon > "${!#}" ;;
    codesign)
        app=${!#}
        marker="$app/Contents/_CodeSignature/CodeResources"
        case "$1" in
            --force)
                mkdir -p "$(dirname "$marker")"
                if [[ "$*" == "--force --options runtime --sign - $app" ]]; then
                    echo adhoc > "$marker"
                elif [[ "$*" == "--force --options runtime --timestamp --sign $CERT $app" ]]; then
                    echo "$ISSUER" > "$marker"
                else
                    exit 8
                fi ;;
            --verify)
                [[ "$SCENARIO" != invalid ]] || exit 1
                if [[ "$2" == --deep ]]; then exit 0; fi
                [[ "$2" == --strict && "$3" == -R ]] || exit 1
                if [[ "$4" == *'anchor apple generic'* ]]; then
                    [[ "$4" == *'identifier "io.github.ivaseeq.postroom"'* ]] || exit 1
                    [[ "$4" == *'certificate 1[field.1.2.840.113635.100.6.2.6] exists'* ]] || exit 1
                    [[ "$4" == *'certificate leaf[field.1.2.840.113635.100.6.1.13] exists'* ]] || exit 1
                    [[ "$4" == *"certificate leaf[subject.OU] = \"$(cat "$marker")\"" ]] || exit 1
                    [[ "$SCENARIO" != installer ]] || exit 1
                elif [[ "$app" == */new/* ]]; then
                    [[ "$4" == '=identifier "old"' && "$SCENARIO" != upgrade ]] || exit 1
                else
                    [[ "$app" == */old/* && "$4" == '=identifier "new"' && "$SCENARIO" != rollback ]] || exit 1
                fi ;;
            -dvv*)
                echo Identifier=io.github.ivaseeq.postroom
                if [[ $(cat "$marker") == adhoc ]]; then echo Signature=adhoc; exit 0; fi
                echo "TeamIdentifier=$(cat "$marker")"
                if [[ "$SCENARIO" == adhoc ]]; then echo Signature=adhoc; fi
                if [[ "$SCENARIO" != runtime ]]; then echo 'CodeDirectory v=20500 flags=0x10000(runtime) hashes=42'; fi
                if [[ "$SCENARIO" != timestamp ]]; then echo Timestamp=fixture; fi ;;
            --display)
                [[ "$2" == -r- ]] || exit 1
                if [[ "$SCENARIO" == missing ]]; then exit 0; fi
                if [[ "$app" == */old/* ]]; then echo 'designated => identifier "old"' >&2
                else echo 'designated => identifier "new"' >&2; fi ;;
            *) exit 9 ;;
        esac ;;
    *) exit 10 ;;
esac
"""


class SigningCLI(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        tmp = tempfile.TemporaryDirectory(prefix="postroom-signing-")
        cls.addClassCleanup(tmp.cleanup)
        base = Path(tmp.name)
        client = base / "slint-client"
        cls.scripts = client / "scripts"
        cls.scripts.mkdir(parents=True)
        for script in ("package-macos", "verify-macos", "third-party-notices.py"):
            shutil.copy2(CLIENT / "scripts" / script, cls.scripts)
        for name in ("../LICENSE", "packaging/macos/Info.plist", "licenses/emojis.txt",
                     "licenses/LicenseRef-Slint-Royalty-free-2.0.md"):
            (client / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(CLIENT / name, client / name)
        for name in ("codesign", "cargo", "lipo", "xcrun", "otool", "iconutil", "sips"):
            tool = base / name
            tool.write_text(TOOLS)
            tool.chmod(0o700)
        cls.env = dict(PATH=f"{base}:/usr/bin:/bin:/usr/sbin:/sbin", TMPDIR=str(base),
                       HOME=str(base), CARGO_HOME=str(base / "cargo-home"),
                       FIXTURE_CLIENT=str(client), CERT=CERT, ISSUER=TEAM, SCENARIO="normal")
        cls.seed_notices(client)
        cls.binary = base / "postroom"
        cls.binary.write_text("synthetic")
        cls.binary.chmod(0o700)
        cls.dev = client / "dist" / ZIP
        cls.release = client / "dist/developer-id" / ZIP
        for args in ([], [*DEVELOPER, CERT]):
            subprocess.run([cls.scripts / "package-macos", *args, cls.binary],
                           env=cls.env, check=True, stdout=subprocess.DEVNULL)

    @classmethod
    def seed_notices(cls, client):
        cache = Path(cls.env["CARGO_HOME"]) / "registry/cache/fixture"
        cache.mkdir(parents=True)
        archive = cache / "fixture-notice-1.0.0.crate"
        with tarfile.open(archive, "w:gz") as fixture:
            for name, data in (
                ("Cargo.toml", b'[package]\nname = "fixture-notice"\nversion = "1.0.0"\nlicense = "MIT"\n'),
                ("LICENSE", b"Synthetic original notice.\n"),
            ):
                entry = tarfile.TarInfo(f"fixture-notice-1.0.0/{name}")
                entry.size = len(data)
                fixture.addfile(entry, io.BytesIO(data))
        checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
        (client / "Cargo.lock").write_text(
            '[[package]]\nname = "fixture-notice"\nversion = "1.0.0"\n'
            'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
            f'checksum = "{checksum}"\n', encoding="ascii",
        )
        upstream = client / "licenses/upstream"
        upstream.mkdir()
        (upstream / "manifest.json").write_text("{}\n", encoding="ascii")
        target = "aarch64-apple-darwin"
        expected = Path(cls.env["TMPDIR"]) / "fixture-notices.txt"
        subprocess.run(["python3", cls.scripts / "third-party-notices.py", "--target", target,
                        "--output", expected], env=cls.env, check=True)
        pin = hashlib.sha256(expected.read_bytes()).hexdigest()
        cls.notice_pins = client / "licenses/notices-sha256.json"
        cls.notice_pins.write_text(
            json.dumps({target: pin}), encoding="ascii",
        )

    def cli(self, *args, scenario="normal", success=False, command="verify-macos"):
        result = subprocess.run([self.scripts / command, *args],
                                env={**self.env, "SCENARIO": scenario},
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        self.assertEqual(result.returncode == 0, success, result.stdout)
        self.assertFalse(list(Path(self.env["TMPDIR"]).glob("postroom-verify.*")))
        return result.stdout

    def repack(self, archive, folder, resources):
        repacked = Path(self.env["TMPDIR"]) / folder / ZIP
        repacked.parent.mkdir()
        with zipfile.ZipFile(archive) as src, zipfile.ZipFile(repacked, "w") as dst:
            for entry in src.infolist():
                name = entry.filename.removeprefix("Postroom.app/Contents/Resources/")
                data = resources[name] if name in resources else src.read(entry)
                if data is not None:
                    dst.writestr(entry, data)
        digest = hashlib.sha256(repacked.read_bytes()).hexdigest()
        repacked.with_suffix(".zip.sha256").write_text(f"{digest}  {ZIP}\n")
        return repacked

    def test_default_and_legacy_preview(self):
        self.cli(self.dev, scenario="cacheless", success=True)
        legacy = self.repack(self.dev, "legacy-preview",
                             {"emojis.txt": None, "THIRD-PARTY-NOTICES.txt": None})
        self.cli("--legacy-baseline", legacy, success=True)
        self.cli(legacy)
        self.cli(self.release)

    def test_tampered_notices_with_valid_archive_checksum(self):
        archive = self.repack(self.dev, "tampered-notices",
                              {"THIRD-PARTY-NOTICES.txt": b"tampered"})
        self.assertIn("packaged notices SHA-256 differs",
                      self.cli(archive, scenario="cacheless"))

    def test_signed_legacy_comparison(self):
        # Reconstruct the pinned f9afb8a notice using the bundled original
        # texts. This fixture also works in shallow clones and source exports.
        current = (CLIENT / "licenses/emojis.txt").read_bytes()
        heading, licenses = current.split(b"--- LICENSE-MIT ---\n\n", 1)
        mit = licenses.split(b"\n\n--- LICENSE-APACHE ---", 1)[0].rstrip(b"\n")
        unicode_notice = licenses.split(b"--- LICENSE-UNICODE ---\n\n", 1)[1]
        historical = heading + b"MIT license\n\n" + mit + b"\n\n" + unicode_notice
        without_notices = {"THIRD-PARTY-NOTICES.txt": None}
        legacy = self.repack(self.release, "signed-legacy",
                             {**without_notices, "emojis.txt": historical})
        pair = [*DEVELOPER, "--legacy-baseline", "--compare"]

        output = self.cli(*pair, legacy, self.release, scenario="cacheless", success=True)
        self.assertEqual(output.count("Developer ID Application signature verified"), 2)
        self.assertIn("upgrade: designated requirement satisfied", output)
        self.assertIn("rollback: designated requirement satisfied", output)

        tampered = self.repack(self.release, "tampered-legacy",
                               {**without_notices, "emojis.txt": historical + b"tampered"})
        self.assertIn("Historical emojis notice SHA-256 differs",
                      self.cli(*pair, tampered, self.release))
        missing_emojis = self.repack(self.release, "legacy-without-emojis",
                                     {**without_notices, "emojis.txt": None})
        self.assertIn("Unexpected macOS archive layout.",
                      self.cli(*pair, missing_emojis, self.release))
        candidate = self.repack(self.release, "candidate-without-notices", without_notices)
        self.assertIn("Unexpected macOS archive layout.", self.cli(*pair, legacy, candidate))

        unsigned = self.repack(self.dev, "adhoc-legacy",
                                {**without_notices, "emojis.txt": historical})
        self.assertIn("Ad hoc build rejected", self.cli(*pair, unsigned, self.release))
        self.assertIn("Ad hoc build rejected", self.cli(*pair, legacy, self.dev))
        self.assertIn("Expected Developer ID", self.cli(
            "--developer-id", "OTHER12345", "--legacy-baseline", "--compare", legacy, self.release))
        self.assertIn("Unexpected macOS archive layout.",
                      self.cli(*DEVELOPER, "--compare", legacy, self.release))
        self.assertIn("Usage:", self.cli(*DEVELOPER, "--legacy-baseline", legacy))
        self.assertIn("Usage:", self.cli("--legacy-baseline", "--compare", legacy, self.release))

    def test_packaging_rejects_a_stale_notice_pin(self):
        original = self.dev.read_bytes()
        pins = self.notice_pins.read_bytes()
        try:
            self.notice_pins.write_text(
                json.dumps({"aarch64-apple-darwin": "0" * 64}), encoding="ascii",
            )
            self.assertIn("packaged notices SHA-256 differs",
                          self.cli(self.binary, command="package-macos"))
            self.assertEqual(self.dev.read_bytes(), original)
        finally:
            self.notice_pins.write_bytes(pins)

    def test_explicit_distribution(self):
        self.assertIn("separate gate", self.cli(*DEVELOPER, self.release, success=True))
        self.assertIn("Ad hoc build rejected", self.cli(*DEVELOPER, self.dev))
        self.assertIn("Expected Developer ID", self.cli("--developer-id", "OTHER12345", self.release))

    def test_invalid_profile_fails_closed(self):
        self.cli("--developer-id", self.dev)
        self.cli("--developer-id", 'BAD" or true', self.dev)
        self.cli(*DEVELOPER, "-", self.binary, command="package-macos")
        original = self.release.read_bytes()
        self.cli("--developer-id", "OTHER12345", CERT, self.binary, command="package-macos")
        self.assertEqual(self.release.read_bytes(), original)

    def test_invalid_signature_or_metadata(self):
        for failure in ("invalid", "adhoc", "installer", "runtime", "timestamp"):
            with self.subTest(failure=failure):
                self.cli(*DEVELOPER, self.release, scenario=failure)

    def test_cross_requirements(self):
        pair = [*DEVELOPER, "--compare", self.release, self.release]
        self.cli(*pair, success=True)
        self.cli(*pair, scenario="missing")
        for failed, passed in (("upgrade", "rollback"), ("rollback", "upgrade")):
            output = self.cli(*pair, scenario=failed)
            self.assertIn(f"{failed}: designated requirement failed", output)
            self.assertIn(f"{passed}: designated requirement satisfied", output)


if __name__ == "__main__":
    unittest.main()
