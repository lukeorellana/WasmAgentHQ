#!/usr/bin/env python3
"""Read-only startup check for the WasmAgentHQ runner."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def main():
    for binary in ('rustc', 'cargo', 'node', 'helm', 'spin', 'az', 'psql', 'pg_ctl'):
        if not shutil.which(binary):
            print(f'{binary} is missing from runner PATH.', file=sys.stderr)
            return 1
    try:
        result = subprocess.run(['rustc', '--version'], check=True, capture_output=True, text=True, timeout=30)
        minimum = int(os.environ.get('RUNNER_MIN_FREE_MIB', '2048'))
        if minimum <= 0:
            raise ValueError('RUNNER_MIN_FREE_MIB must be positive')
        print(result.stdout.strip())
        failed = False
        for path in {Path.home(), Path(tempfile.gettempdir())}:
            free = shutil.disk_usage(path).free // (1024 * 1024)
            print(f'Runner disk: {path}: {free} MiB free; minimum {minimum} MiB')
            if free < minimum:
                failed = True
        if failed:
            print('Insufficient runner disk space.', file=sys.stderr)
            return 1
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        print(f'Runner runtime check failed: {type(exc).__name__}', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
