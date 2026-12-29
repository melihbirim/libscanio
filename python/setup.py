"""
Build the C ABI library and a CPython extension with the Rust core linked in.
Wheels are platform-specific. Needs Cargo on PATH.
"""

import os
import shutil
import subprocess
import sys
from pathlib import Path

from setuptools import setup, Extension
from setuptools.command.build_ext import build_ext
from setuptools.command.build_py import build_py

REPO_ROOT = Path(__file__).parent.parent  # python/ -> repo root
PKG_DIR = Path(__file__).parent / "libscanio"
WINDOWS = sys.platform == "win32"

# Static archives do not carry the system libraries Rust's std needs.
# `cargo rustc -p scanio-python --release -- --print native-static-libs`
SYSTEM_LIBRARIES = {
    "win32": ["kernel32", "ntdll", "userenv", "ws2_32", "dbghelp", "advapi32"],
    "darwin": ["iconv", "System", "c", "m"],
}.get(sys.platform, ["gcc_s", "util", "rt", "pthread", "m", "dl", "c"])


def _lib_name() -> str:
    if sys.platform == "darwin":
        return "libscanio.dylib"
    return "scanio.dll" if WINDOWS else "libscanio.so"


def _cargo_build(package: str, artifact: str) -> Path:
    """Build one crate and return its artifact. CARGO_BUILD_TARGET selects
    another target, as for any Cargo build."""
    subprocess.check_call(
        ["cargo", "build", "--release", "--locked", "-p", package], cwd=str(REPO_ROOT)
    )
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
    built = REPO_ROOT / target_dir / os.environ.get("CARGO_BUILD_TARGET", "") / "release" / artifact
    if not built.exists():
        raise FileNotFoundError(f"cargo built {package}, but {built} does not exist")
    return built


class BuildCLibrary(build_py):
    def run(self):
        shutil.copy2(_cargo_build("scanio-c", _lib_name()), PKG_DIR / _lib_name())
        super().run()


class BuildNative(build_ext):
    def run(self):
        archive = _cargo_build(
            "scanio-python", "scanio_python.lib" if WINDOWS else "libscanio_python.a"
        )
        for ext in self.extensions:
            ext.extra_objects = [str(archive)]
            ext.depends = [str(archive), str(PKG_DIR / "_api.c")]
        super().run()


setup(
    ext_modules=[
        Extension("libscanio._native", ["libscanio/_native.c"], libraries=SYSTEM_LIBRARIES)
    ],
    cmdclass={"build_py": BuildCLibrary, "build_ext": BuildNative},
)
