#!/usr/bin/env python3
"""下载官方 ONNX Runtime wheel 并提取当前平台的动态库。

GitHub 上的 microsoft/onnxruntime Release 资产已不可用，改用 PyPI 官方 wheel。
"""

import argparse
import json
import os
import platform
import sys
import tempfile
import urllib.request
import zipfile

DEFAULT_VERSION = "1.20.1"
# macOS 使用 universal2 wheel，同时覆盖 arm64 与 x86_64
TARGETS = {
    "windows": "onnxruntime.dll",
    "linux": "libonnxruntime.so",
    "macos": "libonnxruntime.dylib",
}


def pick_file(files, system):
    if system == "windows":
        return next(f for f in files if "win_amd64" in f["filename"])
    if system == "linux":
        return next(
            f
            for f in files
            if "manylinux" in f["filename"] and "x86_64" in f["filename"]
        )
    return next(
        f for f in files if "macosx" in f["filename"] and "universal2" in f["filename"]
    )


def extract_lib(zf, system):
    names = zf.namelist()
    if system == "windows":
        return next(n for n in names if n.endswith("capi/onnxruntime.dll"))
    if system == "linux":
        return next(n for n in names if n.startswith("onnxruntime/capi/libonnxruntime.so"))
    return next(
        n
        for n in names
        if n.startswith("onnxruntime/capi/libonnxruntime.")
        and n.endswith(".dylib")
    )


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dest", default="runtime", help="动态库输出目录")
    parser.add_argument("--version", default=DEFAULT_VERSION)
    args = parser.parse_args()

    system = platform.system().lower()
    system = "macos" if system == "darwin" else system
    if system not in TARGETS:
        raise SystemExit(f"不支持的系统: {system}")

    url = f"https://pypi.org/pypi/onnxruntime/{args.version}/json"
    with urllib.request.urlopen(url, timeout=60) as resp:
        meta = json.load(resp)
    wheel = pick_file(meta["urls"], system)
    print(f"wheel: {wheel['filename']} ({wheel['size']} bytes)")

    os.makedirs(args.dest, exist_ok=True)
    out = os.path.join(args.dest, TARGETS[system])
    with tempfile.TemporaryDirectory() as tmp:
        path = os.path.join(tmp, wheel["filename"])
        urllib.request.urlretrieve(wheel["url"], path)
        with zipfile.ZipFile(path) as zf:
            src = extract_lib(zf, system)
            print(f"extract: {src}")
            with zf.open(src) as fi, open(out, "wb") as fo:
                fo.write(fi.read())

    size = os.path.getsize(out)
    if size < 1_000_000:
        raise SystemExit(f"提取的动态库过小: {out} ({size} bytes)")
    print(f"saved: {out} ({size} bytes)")


if __name__ == "__main__":
    sys.exit(main())
