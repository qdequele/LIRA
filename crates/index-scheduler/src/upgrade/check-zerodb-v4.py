"""Run with the path to ZeroDB's crates/zerodb-tools/tests/fixtures/format-v3.

Install the matching zerodb-tools in PATH first. Each copy of the fixture
stands in for a different LIRA environment.
"""

from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def dump(store):
    return subprocess.check_output(["zerodb-tools", "dump", store])


def test_upgrade(fixture, root):
    script = Path(__file__).with_name("upgrade-zerodb-v4.py")
    source = root / "data.ms"
    destination = root / "upgraded.ms"
    stores = ["auth", "tasks", "indexes/a", "indexes/b"]
    for store in stores:
        (source / store).mkdir(parents=True)
        shutil.copyfile(fixture / "zerodb.dat", source / store / "zerodb.dat")
        (source / store / "zerodb.lock").write_bytes(b"old lock")
    (source / "VERSION").write_text("1.60.0")
    (source / "update_files").mkdir()
    (source / "update_files" / "pending").write_bytes(b"pending")

    def convert(target, success=False):
        result = subprocess.run([sys.executable, script, source, target], capture_output=True)
        assert (result.returncode == 0) == success, result.stderr

    convert(source)
    convert(source / "nested")
    assert not (source / "nested").exists()
    link = source / "link"
    link.symlink_to(fixture)
    convert(destination)
    assert not destination.exists()
    link.unlink()

    last = source / stores[-1] / "zerodb.dat"
    last.write_bytes(b"invalid")
    convert(destination)
    assert not destination.exists()
    shutil.copyfile(fixture / "zerodb.dat", last)

    convert(destination, success=True)
    convert(destination)
    for store in stores:
        assert (source / store / "zerodb.dat").read_bytes() == (fixture / "zerodb.dat").read_bytes()
        assert dump(source / store) == dump(destination / store)
        lock = destination / store / "zerodb.lock"
        assert not lock.exists() or lock.read_bytes() != b"old lock"
    assert (destination / "VERSION").read_text() == "1.60.0"
    assert (destination / "update_files" / "pending").read_bytes() == b"pending"


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp:
        test_upgrade(Path(sys.argv[1]), Path(temp))
