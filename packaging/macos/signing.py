#!/usr/bin/env python3
"""Select an existing signing identity for local Mac builds, never a private key."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import uuid


def profile_path():
    override = os.environ.get("SPOTIFAST_SIGNING_PROFILE")
    if override:
        return Path(override).expanduser()
    return Path.home() / "Library/Application Support/spotifast-build/macos-signing-identity"


def fingerprint(value):
    if not re.fullmatch(r"[0-9a-fA-F]{40}", value):
        raise ValueError("Use the certificate's exact 40-digit SHA-1 fingerprint.")
    return value.upper()


def available(identity):
    result = subprocess.run(["security", "find-identity", "-v", "-p", "codesigning"],
                            check=True, capture_output=True, text=True)
    found = re.findall(r'^\s*\d+\) ([0-9A-Fa-f]{40}) "', result.stdout, re.MULTILINE)
    if identity not in [item.upper() for item in found]:
        raise ValueError("The configured signing identity is unavailable or expired. "
                         "Check the certificate and unlocked keychain, then configure it again. "
                         "The build will not fall back to ad-hoc signing.")


def selection():
    explicit = os.environ.get("CODESIGN_IDENTITY", "")
    if explicit:
        return explicit, False
    # Any nonempty CI value opts out of this computer's private build profile.
    if os.environ.get("CI", ""):
        return "-", False
    profile = profile_path()
    try:
        info = profile.lstat()
    except FileNotFoundError:
        return "-", False
    if not stat.S_ISREG(info.st_mode):
        raise ValueError("Signing profile must be a regular file, not a link or directory.")
    value = profile.read_bytes()
    if not re.fullmatch(rb"[0-9a-fA-F]{40}\n?", value):
        raise ValueError("Invalid signing profile. Configure an existing identity again; "
                         "the build will not fall back to ad-hoc signing.")
    identity = fingerprint(value.decode("ascii").rstrip("\n"))
    available(identity)
    return identity, True


def resolved_selection(value):
    selected = json.loads(value)
    if (not isinstance(selected, dict) or set(selected) != {"identity", "local"}
            or not isinstance(selected["identity"], str) or not selected["identity"]
            or type(selected["local"]) is not bool):
        raise ValueError("Invalid resolved signing selection.")
    identity, local = selected["identity"], selected["local"]
    return (fingerprint(identity) if local else identity), local


def sign(path, identity, local):
    if local:
        # Revalidate the same pinned identity, never re-read the mutable profile.
        available(identity)
    command = ["codesign", "--force"]
    if identity != "-":
        command += ["--timestamp=none" if local else "--timestamp", "--options", "runtime"]
    command += ["--sign", identity, str(path)]
    subprocess.run(command, check=True)
    subprocess.run(["codesign", "--verify", "--deep", "--strict", str(path)], check=True)


def configure(value):
    identity = fingerprint(value)
    available(identity)
    # Test access to the existing private key before publishing any profile.
    # Keychain interaction belongs to macOS; cancellation leaves the old profile.
    with tempfile.TemporaryDirectory(prefix="spotifast-signing-") as directory:
        probe = Path(directory) / "probe"
        shutil.copyfile("/usr/bin/true", probe)
        probe.chmod(0o700)
        sign(probe, identity, True)
    profile = profile_path()
    profile.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    name = None
    try:
        with tempfile.NamedTemporaryFile(mode="wb", dir=profile.parent,
                                         prefix=".signing-", delete=False) as output:
            name = output.name
            os.fchmod(output.fileno(), 0o600)
            output.write((identity + "\n").encode("ascii"))
            output.flush()
            os.fsync(output.fileno())
        os.replace(name, profile)
        name = None
    finally:
        if name is not None:
            os.unlink(name)
    print("Local signing identity saved in " + str(profile))


def publish(staged, destination):
    """Publish only a verified staging bundle, with a recoverable previous copy."""
    staged, destination = Path(staged), Path(destination).absolute()
    if destination.is_symlink() or (destination.exists() and not destination.is_dir()):
        raise ValueError("Bundle output must be a directory, not a file or symbolic link.")
    backup = destination.with_name("." + destination.name + ".previous-" + uuid.uuid4().hex)
    try:
        if destination.exists():
            # A sibling survives removal of the private staging directory, even
            # if this process is killed before it can restore the old output.
            print("If interrupted during replacement, look for the previous bundle at "
                  + str(backup), file=sys.stderr)
            os.rename(destination, backup)
        os.rename(staged, destination)
    except BaseException:
        if backup.exists() and not destination.exists():
            try:
                os.rename(backup, destination)
            except OSError:
                print("Restore the previous bundle from " + str(backup), file=sys.stderr)
        raise
    if backup.exists():
        try:
            shutil.rmtree(backup)
        except OSError:
            print("Previous bundle retained at " + str(backup), file=sys.stderr)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("check")
    commands.add_parser("resolve")
    setup = commands.add_parser("configure")
    setup.add_argument("fingerprint")
    signing = commands.add_parser("sign")
    signing.add_argument("bundle")
    signing.add_argument("--selection", help="JSON selection returned by resolve")
    publishing = commands.add_parser("publish")
    publishing.add_argument("staged")
    publishing.add_argument("destination")
    args = parser.parse_args()
    try:
        if args.command == "configure":
            configure(args.fingerprint)
        elif args.command == "publish":
            publish(args.staged, args.destination)
        else:
            if args.command == "sign" and args.selection is not None:
                identity, local = resolved_selection(args.selection)
            else:
                identity, local = selection()
            if args.command == "sign":
                sign(args.bundle, identity, local)
            elif args.command == "resolve":
                print(json.dumps({"identity": identity, "local": local}))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print("Spotifast signing: " + str(error), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
