"""Apple Silicon CLI contract tests. All signing and identity results are synthetic."""
import hashlib
from pathlib import Path
import shutil
import subprocess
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
    cargo) echo 'path+file:///fixture#postroom@0.3.0-test' ;;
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
        for script in ("package-macos", "verify-macos"):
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
                       HOME=str(base), CERT=CERT, ISSUER=TEAM, SCENARIO="normal")
        cls.binary = base / "postroom"
        cls.binary.write_text("synthetic")
        cls.binary.chmod(0o700)
        cls.dev = client / "dist" / ZIP
        cls.release = client / "dist/developer-id" / ZIP
        for args in ([], [*DEVELOPER, CERT]):
            subprocess.run([cls.scripts / "package-macos", *args, cls.binary],
                           env=cls.env, check=True, stdout=subprocess.DEVNULL)

    def cli(self, *args, scenario="normal", success=False, command="verify-macos"):
        result = subprocess.run([self.scripts / command, *args],
                                env={**self.env, "SCENARIO": scenario},
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        self.assertEqual(result.returncode == 0, success, result.stdout)
        self.assertFalse(list(Path(self.env["TMPDIR"]).glob("postroom-verify.*")))
        return result.stdout

    def test_default_and_legacy_preview(self):
        self.cli(self.dev, success=True)
        legacy = self.dev.parent / "legacy" / ZIP
        legacy.parent.mkdir()
        with zipfile.ZipFile(self.dev) as src, zipfile.ZipFile(legacy, "w") as dst:
            for entry in src.infolist():
                if not entry.filename.endswith("/emojis.txt"):
                    dst.writestr(entry, src.read(entry))
        digest = hashlib.sha256(legacy.read_bytes()).hexdigest()
        legacy.with_suffix(".zip.sha256").write_text(f"{digest}  {ZIP}\n")
        self.cli("--legacy-baseline", legacy, success=True)
        self.cli(legacy)
        self.cli(self.release)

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
