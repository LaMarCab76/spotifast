"""Packaging behavior tests. Opt in to the native dummy Keychain test with
SPOTIFAST_TEST_SIGNING_IDENTITY=<existing certificate SHA-1>. No Spotify grants.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import uuid

ROOT = Path(__file__).resolve().parents[2]
HELPER = ROOT / "packaging/macos/signing.py"
IDENTITY = "1234567890ABCDEF1234567890ABCDEF12345678"
OTHER = "ABCDEF1234567890ABCDEF1234567890ABCDEF12"

FAKE_TOOL = r'''
import json, os, pathlib, sys
name = pathlib.Path(sys.argv[0]).name
args = sys.argv[1:]
with open(os.environ["FAKE_LOG"], "a") as output:
    output.write(json.dumps([name, *args]) + "\n")
if name == "security":
    if not os.environ.get("FAKE_MISSING_IDENTITY") and not (
        os.environ.get("FAKE_REMOVE_IDENTITY") and
        pathlib.Path(os.environ["FAKE_REMOVE_IDENTITY"]).exists()):
        print('  1) ' + os.environ["FAKE_IDENTITY"] + ' "Local test identity"')
    print("  1 valid identities found")
elif name == "codesign":
    if "--sign" in args and os.environ.get("FAKE_SIGN_FAIL"):
        sys.exit(9)
    if "--verify" in args and os.environ.get("FAKE_VERIFY_FAIL"):
        sys.exit(10)
elif name == "sips":
    pathlib.Path(args[args.index("--out") + 1]).write_bytes(b"image")
elif name == "iconutil":
    if os.environ.get("FAKE_ICON_FAIL"):
        sys.exit(11)
    pathlib.Path(args[args.index("-o") + 1]).write_bytes(b"icon")
    profile = pathlib.Path(os.environ["SPOTIFAST_SIGNING_PROFILE"])
    if os.environ.get("FAKE_DELETE_PROFILE"):
        profile.unlink()
    if os.environ.get("FAKE_CHANGE_PROFILE"):
        profile.write_text(os.environ["FAKE_CHANGE_PROFILE"] + "\n")
    if os.environ.get("FAKE_REMOVE_IDENTITY"):
        pathlib.Path(os.environ["FAKE_REMOVE_IDENTITY"]).touch()
'''


class SigningTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="spotifast signing test ")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.bin = self.root / "tools"
        self.bin.mkdir()
        self.profile = self.root / "profile with spaces" / "identity"
        self.log = self.root / "commands.jsonl"
        self.env = dict(os.environ)
        for key in ["CI", "CODESIGN_IDENTITY"]:
            self.env.pop(key, None)
        self.env.update(PATH=str(self.bin) + os.pathsep + os.environ["PATH"],
                        SPOTIFAST_SIGNING_PROFILE=str(self.profile),
                        FAKE_LOG=str(self.log), FAKE_IDENTITY=IDENTITY)
        for name in ["security", "codesign", "sips", "iconutil"]:
            tool = self.bin / name
            tool.write_text("#!" + sys.executable + "\n" + FAKE_TOOL)
            tool.chmod(0o755)

    def run_helper(self, *args, success=True):
        result = subprocess.run([sys.executable, str(HELPER), *map(str, args)],
                                env=self.env, capture_output=True, text=True)
        if success:
            self.assertEqual(result.returncode, 0, result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0)
        return result

    def write_profile(self, contents=IDENTITY + "\n"):
        self.profile.parent.mkdir(parents=True, exist_ok=True)
        self.profile.write_text(contents)

    def calls(self, tool):
        if not self.log.exists():
            return []
        return [call for line in self.log.read_text().splitlines()
                if (call := json.loads(line))[0] == tool]

    def signing_call(self):
        return next(call for call in self.calls("codesign") if "--sign" in call)

    def test_no_profile_keeps_ad_hoc_signing(self):
        self.run_helper("sign", self.root / "App.app")
        self.assertIn("-", self.signing_call())
        self.assertNotIn("--timestamp", self.signing_call())
        self.assertNotIn("--options", self.signing_call())
        self.assertFalse(self.calls("security"))

    def test_local_profile_is_exact_and_disables_timestamp_network_access(self):
        self.write_profile(IDENTITY.lower())
        self.run_helper("sign", self.root / "App.app")
        self.assertIn(IDENTITY, self.signing_call())
        self.assertIn("--timestamp=none", self.signing_call())
        self.assertIn("runtime", self.signing_call())
        self.assertTrue(any("--verify" in call for call in self.calls("codesign")))

    def test_explicit_identity_overrides_invalid_profile_even_in_ci(self):
        self.write_profile("invalid")
        self.env.update(CI="true", CODESIGN_IDENTITY="Developer ID Application: Test")
        self.run_helper("sign", self.root / "App.app")
        self.assertIn(self.env["CODESIGN_IDENTITY"], self.signing_call())
        self.assertIn("--timestamp", self.signing_call())
        self.assertIn("runtime", self.signing_call())
        self.assertFalse(self.calls("security"))

    def test_explicit_ad_hoc_overrides_local_profile(self):
        self.write_profile()
        self.env["CODESIGN_IDENTITY"] = "-"
        self.run_helper("sign", self.root / "App.app")
        self.assertIn("-", self.signing_call())
        self.assertNotIn("--options", self.signing_call())
        self.assertFalse(self.calls("security"))

    def test_empty_explicit_identity_uses_profile(self):
        self.write_profile()
        self.env["CODESIGN_IDENTITY"] = ""
        self.run_helper("sign", self.root / "App.app")
        self.assertIn(IDENTITY, self.signing_call())

    def test_any_nonempty_ci_value_ignores_profile(self):
        self.write_profile("invalid")
        for value in ["true", "1", "false"]:
            with self.subTest(value=value):
                self.env["CI"] = value
                self.run_helper("check")
        self.assertFalse(self.calls("security"))

    def test_invalid_profiles_never_fall_back(self):
        for value in ["", "\n", IDENTITY + "\n\n", IDENTITY + "\r\n", "x" * 40,
                      IDENTITY + "\n" + OTHER, "$(touch should-not-exist)"]:
            with self.subTest(value=value):
                self.write_profile(value)
                self.run_helper("sign", self.root / "App.app", success=False)
        self.assertFalse(self.calls("codesign"))
        self.assertFalse((self.root / "should-not-exist").exists())

    def test_directory_and_broken_link_profiles_are_errors(self):
        self.profile.mkdir(parents=True)
        self.run_helper("check", success=False)
        self.profile.rmdir()
        self.profile.symlink_to(self.root / "absent")
        self.run_helper("check", success=False)
        self.assertFalse(self.calls("codesign"))

    @unittest.skipIf(os.name == "nt", "POSIX file modes")
    def test_unreadable_profile_is_an_error(self):
        self.write_profile()
        self.profile.chmod(0)
        self.addCleanup(self.profile.chmod, 0o600)
        self.run_helper("check", success=False)
        self.assertFalse(self.calls("codesign"))

    def test_missing_identity_is_an_error(self):
        self.write_profile()
        self.env["FAKE_MISSING_IDENTITY"] = "1"
        result = self.run_helper("sign", self.root / "App.app", success=False)
        self.assertIn("unavailable or expired", result.stderr)
        self.assertFalse(self.calls("codesign"))

    def test_configure_verifies_before_persisting_only_public_fingerprint(self):
        self.run_helper("configure", IDENTITY.lower())
        self.assertEqual(self.profile.read_text(), IDENTITY + "\n")
        if os.name != "nt":
            self.assertEqual(self.profile.stat().st_mode & 0o777, 0o600)
        self.assertTrue(any("--verify" in call for call in self.calls("codesign")))
        self.assertEqual(list(self.profile.parent.iterdir()), [self.profile])

    def test_configure_failure_keeps_previous_profile(self):
        self.write_profile(OTHER + "\n")
        self.env["FAKE_SIGN_FAIL"] = "1"
        self.run_helper("configure", IDENTITY, success=False)
        self.assertEqual(self.profile.read_text(), OTHER + "\n")
        self.assertEqual(list(self.profile.parent.iterdir()), [self.profile])

    def test_configure_verification_failure_keeps_previous_profile(self):
        self.write_profile(OTHER + "\n")
        self.env["FAKE_VERIFY_FAIL"] = "1"
        self.run_helper("configure", IDENTITY, success=False)
        self.assertEqual(self.profile.read_text(), OTHER + "\n")

    def bundle(self, success=True, output_kind="directory"):
        binary = self.root / "input binary"
        binary.write_bytes(b"fixture binary")
        output = self.root / "output with spaces" / "Spotifast.app"
        output.parent.mkdir(parents=True, exist_ok=True)
        if output_kind == "file":
            output.write_text("keep me on failure")
        elif output_kind == "symlink":
            target = self.root / "original bundle"
            target.mkdir()
            (target / "old").write_text("keep me on failure")
            output.symlink_to(target, target_is_directory=True)
        else:
            output.mkdir(exist_ok=True)
            (output / "old").write_text("keep me on failure")
        result = subprocess.run(["bash", str(ROOT / "packaging/macos/bundle.sh"),
                                 str(binary), str(output), "1.2.3"],
                                env=self.env, capture_output=True, text=True)
        self.assertEqual(result.returncode == 0, success, result.stderr)
        self.assertFalse(list(output.parent.glob(".spotifast-bundle.*")))
        return output

    def test_successful_bundle_publishes_verified_output(self):
        self.write_profile()
        output = self.bundle()
        self.assertFalse((output / "old").exists())
        self.assertEqual((output / "Contents/MacOS/Spotifast").read_bytes(), b"fixture binary")
        self.assertIn(IDENTITY, self.signing_call())
        self.assertFalse(list(output.parent.glob(".*.previous-*")))

    def test_file_output_is_rejected_and_preserved(self):
        output = self.bundle(success=False, output_kind="file")
        self.assertEqual(output.read_text(), "keep me on failure")

    def test_symlink_output_is_rejected_and_preserved(self):
        output = self.bundle(success=False, output_kind="symlink")
        self.assertTrue(output.is_symlink())
        self.assertEqual((output / "old").read_text(), "keep me on failure")

    def test_bundle_failures_keep_previous_output(self):
        for variable in ["FAKE_SIGN_FAIL", "FAKE_VERIFY_FAIL", "FAKE_ICON_FAIL"]:
            with self.subTest(variable=variable):
                self.env[variable] = "1"
                output = self.bundle(success=False)
                self.assertEqual((output / "old").read_text(), "keep me on failure")
                self.env.pop(variable)

    def test_invalid_profile_keeps_previous_output_before_building(self):
        self.write_profile("invalid")
        output = self.bundle(success=False)
        self.assertTrue((output / "old").exists())
        self.assertFalse(self.calls("sips"))

    def test_removed_profile_does_not_change_the_resolved_identity(self):
        self.write_profile()
        self.env["FAKE_DELETE_PROFILE"] = "1"
        self.bundle()
        self.assertIn(IDENTITY, self.signing_call())
        self.assertIn("--timestamp=none", self.signing_call())
        self.assertIn("runtime", self.signing_call())

    def test_changed_profile_does_not_change_the_resolved_identity(self):
        self.write_profile()
        self.env["FAKE_CHANGE_PROFILE"] = OTHER
        self.bundle()
        self.assertIn(IDENTITY, self.signing_call())
        self.assertIn("--timestamp=none", self.signing_call())
        self.assertIn("runtime", self.signing_call())

    def test_identity_lost_during_build_keeps_previous_output(self):
        self.write_profile()
        self.env["FAKE_REMOVE_IDENTITY"] = str(self.root / "identity-removed")
        output = self.bundle(success=False)
        self.assertEqual((output / "old").read_text(), "keep me on failure")
        self.assertFalse(self.calls("codesign"))

    def test_failed_publication_restores_previous_output(self):
        output = self.root / "Previous.app"
        output.mkdir()
        (output / "old").write_text("preserved")
        self.run_helper("publish", self.root / "missing.app", output, success=False)
        self.assertEqual((output / "old").read_text(), "preserved")
        self.assertFalse(list(self.root.glob(".*.previous-*")))


@unittest.skipUnless(sys.platform == "darwin" and os.environ.get("SPOTIFAST_TEST_SIGNING_IDENTITY"),
                     "requires macOS and an explicitly selected existing signing identity")
class NativeSigningTest(unittest.TestCase):
    def test_different_builds_share_identity_and_dummy_keychain_access(self):
        # A small fixture, no Cargo outputs or real Spotify entries. Interaction
        # is disabled in the fixture: a permission dialog makes this test fail.
        cache = ROOT / ".cache"
        cache.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="spotifast-native-signing-", dir=cache) as directory:
            root = Path(directory)
            env = dict(os.environ)
            env.pop("CI", None)
            env.pop("CODESIGN_IDENTITY", None)
            env["SPOTIFAST_SIGNING_PROFILE"] = str(root / "identity")
            subprocess.run([sys.executable, str(HELPER), "configure",
                            env["SPOTIFAST_TEST_SIGNING_IDENTITY"]], env=env, check=True)
            probes, requirements = [], []
            for variant in [1, 2, 3]:
                probe = root / str(variant) / "probe"
                probe.parent.mkdir()
                subprocess.run(["/usr/bin/clang", "-DBUILD_VARIANT=" + str(variant),
                                str(ROOT / "packaging/macos/test-keychain.c"),
                                "-framework", "Security", "-framework", "CoreFoundation",
                                "-o", str(probe)], check=True, capture_output=True)
                signing_env = dict(env)
                if variant == 3:
                    signing_env["CODESIGN_IDENTITY"] = "-"
                subprocess.run([sys.executable, str(HELPER), "sign", str(probe)],
                               env=signing_env, check=True)
                result = subprocess.run(["/usr/bin/codesign", "-d", "-r-", str(probe)],
                                        check=True, capture_output=True, text=True)
                requirement = next(line.split(" => ", 1)[1] for line in
                                   (result.stdout + result.stderr).splitlines()
                                   if line.startswith(("designated => ", "# designated => ")))
                requirements.append(requirement)
                probes.append(probe)
            self.assertNotEqual(hashlib.sha256(probes[0].read_bytes()).digest(),
                                hashlib.sha256(probes[1].read_bytes()).digest())
            self.assertEqual(requirements[0], requirements[1])
            self.assertNotEqual(requirements[0], requirements[2])
            for probe, requirement in zip(probes[:2], reversed(requirements[:2])):
                subprocess.run(["/usr/bin/codesign", "--verify", "--strict", "-R=" + requirement,
                                str(probe)], check=True)
            service = "rocks.spotifast.signing-test." + uuid.uuid4().hex
            try:
                subprocess.run([str(probes[0]), "create", service], check=True)
                subprocess.run([str(probes[1]), "read", service], check=True)
                denied = subprocess.run([str(probes[2]), "read", service],
                                        check=False, capture_output=True, text=True)
                self.assertNotEqual(denied.returncode, 0, "An unrelated ad-hoc identity read the item")
                self.assertTrue(any(code in denied.stderr for code in ["-25308", "-25293"]),
                                denied.stderr)
            finally:
                original_error = sys.exc_info()[0]
                deleted = subprocess.run([str(probes[0]), "delete", service],
                                         check=False, capture_output=True, text=True)
                if deleted.returncode:
                    if original_error is not None:
                        print("Dummy item cleanup also failed: " + deleted.stderr, file=sys.stderr)
                    else:
                        self.fail("Dummy item cleanup failed: " + deleted.stderr)


if __name__ == "__main__":
    unittest.main()
