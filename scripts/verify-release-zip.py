"""Inspect the update archive without extracting or running its contents."""
import plistlib
import sys
from pathlib import Path
from zipfile import ZipFile


def verify(archive: Path, version: str, public_key: bytes) -> None:
    prefix = "Meowoo.app/Contents/"
    with ZipFile(archive) as bundle:
        names = bundle.namelist()
        if len(names) != len(set(names)):
            raise ValueError("duplicate ZIP entry")

        def read(name: str, max_size: int) -> bytes:
            info = bundle.getinfo(prefix + name)
            if info.file_size > max_size:
                raise ValueError(f"oversized {name}")
            return bundle.read(info)

        plist = plistlib.loads(read("Info.plist", 65536))
        if (plist["CFBundleIdentifier"], plist["CFBundleExecutable"],
                plist["CFBundleShortVersionString"]) != ("app.meowoo", "meowoo", version):
            raise ValueError("unexpected bundle identity or version")
        agent = plistlib.loads(read("Library/LaunchAgents/app.meowoo.login.plist", 65536))
        if (agent.get("Label") != "app.meowoo.login"
                or agent.get("BundleProgram") != "Contents/MacOS/meowoo-launcher"
                or agent.get("ProgramArguments") != ["meowoo-launcher"]
                or agent.get("ThrottleInterval") != 2
                or agent.get("RunAtLoad") is not True):
            raise ValueError("unexpected login agent configuration")
        for name in ("MacOS/meowoo", "MacOS/meowoo-window", "MacOS/meowoo-login",
                     "MacOS/meowoo-launcher", "Resources/core/meow", "Resources/helper/meowoo-helper"):
            data = read(name, 128 << 20)
            if not data.startswith(bytes.fromhex("cffaedfe0c000001")):
                raise ValueError(f"expected an arm64 Mach-O executable in {name}")
            if name == "MacOS/meowoo" and (not public_key or public_key not in data):
                raise ValueError("expected app update public key missing from meowoo")


if __name__ == "__main__":
    key = Path(__file__).with_name("app-update.pub").read_bytes().strip()
    verify(Path(sys.argv[1]), sys.argv[2], key)
