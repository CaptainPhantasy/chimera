#!/usr/bin/env python3
"""Build the optimized program and write the report the packager checks.

Runs `cargo build --locked --release -p chimera-cli` in the given source
folder, then records the hashes of the program, the source files and the
dependency lock. `package-release.py --build-info REPORT` refuses to package
unless they still match, so the published archive is tied to this build.
"""
import argparse
import importlib.util
import json
from pathlib import Path
import subprocess
import sys


def load_packager(root):
    spec = importlib.util.spec_from_file_location('chimera_packager', root / 'scripts/package-release.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--source-root', type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument('--report', required=True, type=Path, help='where to write the build report')
    args = parser.parse_args()
    root = args.source_root.resolve(strict=True)
    packager = load_packager(root)
    command = ['cargo', 'build', '--locked', '--release', '-p', 'chimera-cli']
    built = subprocess.run(command, cwd=root)
    binary = root / 'target/release/chimera'
    passed = built.returncode == 0 and binary.is_file()
    report = {
        'checks': [{'name': 'release-build', 'command': command, 'exit_code': built.returncode, 'passed': passed}],
        'binary': str(binary),
        'binary_sha256': packager.digest(binary) if passed else None,
        'source_tree_sha256': packager.source_hash(root),
        'cargo_lock_sha256': packager.digest(root / 'Cargo.lock'),
    }
    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text(json.dumps(report, indent=2, sort_keys=True) + '\n')
    print(json.dumps({'passed': passed, 'report': str(args.report), 'binary_sha256': report['binary_sha256']}))
    return 0 if passed else 1


if __name__ == '__main__':
    sys.exit(main())
