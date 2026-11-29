"""Create an installable Facade release archive."""

import argparse
from pathlib import Path
import tomllib
from zipfile import ZIP_DEFLATED, ZipFile


ROOT = Path(__file__).resolve().parent.parent


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag")
    parser.add_argument("platform", choices=("linux", "windows"))
    parser.add_argument("arch", choices=("x86_64", "aarch64"))
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()

    with (ROOT / "Cargo.toml").open("rb") as manifest:
        version = tomllib.load(manifest)["package"]["version"]
    if args.tag != f"v{version}":
        parser.error(f"release tag must be v{version} to match Cargo.toml")
    if not args.binary.is_file():
        parser.error(f"missing built executable {args.binary}")

    suffix = ".exe" if args.platform == "windows" else ""
    installer = "install.ps1" if args.platform == "windows" else "install.sh"
    args.output.mkdir(parents=True, exist_ok=True)
    archive_path = args.output / f"facade-{args.tag}-{args.platform}-{args.arch}.zip"
    with ZipFile(archive_path, "w", compression=ZIP_DEFLATED) as archive:
        archive.write(args.binary, f"facade{suffix}")
        archive.write(ROOT / "LICENSE", "LICENSE")
        archive.write(ROOT / "config.example.toml", "config.example.toml")
        archive.write(ROOT / "packaging/archive" / installer, installer)
    print(archive_path)


if __name__ == "__main__":
    main()
