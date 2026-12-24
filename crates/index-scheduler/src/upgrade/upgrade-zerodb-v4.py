"""Copy an offline LIRA database to a new directory using ZeroDB format 4."""

import argparse
from pathlib import Path
import shutil
import subprocess
import tempfile


def upgrade(source, destination, tool):
    if source.is_symlink():
        raise ValueError(f"Refusing a symbolic link: {source}")
    source = source.resolve(strict=True)
    if destination.exists() or destination.is_symlink():
        raise ValueError(f"Destination already exists: {destination}")
    destination = destination.resolve()
    if source in destination.parents:
        raise ValueError("Choose a destination outside the source directory")
    if not (source / "VERSION").is_file():
        raise ValueError("Expected a LIRA database with a VERSION file")
    version = subprocess.check_output([tool, "--version"], text=True)
    if "on-disk format version 4)" not in version:
        raise ValueError("Install zerodb-tools for format 4")
    stores = [source / "auth", source / "tasks"]
    stores.extend(p for p in sorted((source / "indexes").glob("*")) if p.is_dir())
    for store in stores:
        if not (store / "zerodb.dat").is_file():
            raise ValueError(f"Missing database in {store}")

    # Rebuild the environments only. Retain VERSION, pending update files,
    # instance identity and other application files. Never copy lock files.
    def exclude(directory, names):
        directory = Path(directory)
        for name in names:
            if (directory / name).is_symlink():
                raise ValueError(f"Refusing a symbolic link: {directory / name}")
        if directory in stores:
            return {"zerodb.dat", "zerodb.lock"}
        if "zerodb.dat" in names:
            raise ValueError(f"Unexpected ZeroDB environment: {directory}")
        return set()

    with tempfile.TemporaryDirectory(dir=destination.parent) as temp:
        stage = Path(temp) / "database"
        shutil.copytree(source, stage, ignore=exclude)
        for store in stores:
            size = (store / "zerodb.dat").stat().st_size
            # The CLI defaults to 256 MiB. Allow room for copy-on-write and
            # round up to a multiple of every supported page size.
            limit = max(256 << 20, (2 * size + 65535) // 65536 * 65536)
            target = stage / store.relative_to(source)
            subprocess.run(
                [tool, "upgrade", store, target, "--map-size", str(limit)], check=True
            )
        if destination.exists() or destination.is_symlink():
            raise ValueError(f"Destination already exists: {destination}")
        stage.rename(destination)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="Closed LIRA data directory")
    parser.add_argument("destination", type=Path, help="New directory outside the source")
    parser.add_argument("--tool", default="zerodb-tools")
    args = parser.parse_args()
    try:
        upgrade(args.source, args.destination, args.tool)
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        parser.exit(1, f"Upgrade failed: {exc}\n")
