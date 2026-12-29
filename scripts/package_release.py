"""Package the standard Windows release and verify the portable copy."""

from pathlib import Path
from tempfile import TemporaryDirectory
from zipfile import ZIP_DEFLATED, ZipFile


def package(target):
    release = target / "release"
    exe = release / "LiteToken.exe"
    names = [
        p.name for p in release.iterdir() if p.is_file() and p.suffix.lower() == ".exe"
    ]
    if names != [exe.name]:
        raise ValueError(f"Expected only {exe.name} in {release}, found {names}")

    # Both builds have the same file name and version. Only diagnostics
    # includes the trial marker used by src/diagnostics/storage.rs.
    image = exe.read_bytes()
    if b"diagnostics-trial.json" in image:
        raise ValueError("Cannot package a diagnostics build as LiteToken.zip")

    archive = target / "LiteToken.zip"
    with TemporaryDirectory(dir=target) as tmp:
        pending = Path(tmp) / archive.name
        with ZipFile(pending, "x", compression=ZIP_DEFLATED, compresslevel=9) as output:
            output.write(exe, exe.name)
        with ZipFile(pending) as saved:
            if saved.namelist() != [exe.name] or saved.read(exe.name) != image:
                raise ValueError("Portable ZIP does not match the release executable")
        pending.replace(archive)
    return archive


if __name__ == "__main__":
    print(package(Path(__file__).resolve().parents[1] / "target"))
