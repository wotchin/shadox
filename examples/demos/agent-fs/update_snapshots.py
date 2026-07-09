#!/usr/bin/env python3
import argparse
import importlib.util
import json
import os
import sys
from pathlib import Path


def main() -> int:
    parser = argparse.ArgumentParser(description="Update demo snapshots with fsync.")
    parser.add_argument("--count", type=int, default=3)
    parser.add_argument("--no-cleanup-on-error", dest="cleanup_on_error", action="store_false")
    parser.set_defaults(cleanup_on_error=True)
    args = parser.parse_args()

    root = Path.cwd()
    render_path = root / "src" / "render.py"
    if not render_path.exists():
        print("run this script from the agent FS demo mountpoint or workspace root", file=sys.stderr)
        return 64

    render = load_render(render_path)
    snapshot_dir = root / "snapshots"
    snapshot_dir.mkdir(exist_ok=True)

    written: list[Path] = []
    try:
        for index in range(args.count):
            name = f"case-{index}"
            payload = render.render_card(name) + "\n"
            target = snapshot_dir / f"{name}.snap"
            write_with_fsync(target, payload)
            written.append(target)

        manifest = {
            "kind": "snapshot-manifest",
            "count": args.count,
            "files": [path.name for path in written],
        }
        write_with_fsync(snapshot_dir / "manifest.json", json.dumps(manifest, indent=2) + "\n")
    except OSError as error:
        print(f"snapshot update failed on filesystem I/O: {error}", file=sys.stderr)
        if args.cleanup_on_error:
            cleanup_temp_files(snapshot_dir)
        return 73

    print(f"updated {len(written)} snapshots")
    return 0


def load_render(path: Path):
    spec = importlib.util.spec_from_file_location("render", path)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


def write_with_fsync(path: Path, payload: str) -> None:
    tmp = path.with_suffix(path.suffix + ".tmp")
    with tmp.open("w") as handle:
        handle.write(payload)
        handle.flush()
        os.fsync(handle.fileno())
    os.replace(tmp, path)


def cleanup_temp_files(directory: Path) -> None:
    for path in directory.glob("*.tmp"):
        try:
            path.unlink()
        except OSError:
            pass


if __name__ == "__main__":
    raise SystemExit(main())
