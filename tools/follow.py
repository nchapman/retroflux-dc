#!/usr/bin/env python3
"""Check generated code on real games, from a build that follows it.

The list has one game per line, separated by tabs: name, CHD and window file.
Keep it private. See docs/recompiler.md.
"""
import os
from pathlib import Path
import subprocess
import sys


def main():
    if len(sys.argv) < 3:
        sys.exit('usage: mise run follow -- LIST [GAME ...]')
    program, games = sys.argv[1], sys.argv[3:]
    rows = [line.split('\t') for line in Path(sys.argv[2]).read_text().splitlines() if line]
    known = {row[0] for row in rows}
    if not rows or not known.issuperset(games):
        sys.exit(f'no such game in the list: {", ".join(set(games) - known) or "it is empty"}')
    env = dict(os.environ, DC_REVISION='local', DC_TOOLCHAIN='local', DC_CPU='recompiler')
    failed = False
    for name, disc, window, *_ in rows:
        if games and name not in games:
            continue
        run = subprocess.run([program, '--window', disc, window], env=env, text=True,
                             stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        followed = [line for line in run.stderr.splitlines() if line.startswith('followed ')]
        # A window that ran no generated code has checked nothing.
        passed = run.returncode == 0 and followed and ' 0 instructions' not in followed[0]
        failed |= not passed
        print(f'{name}: {followed[0] if passed else "FAILED" + chr(10) + run.stderr[-2000:]}',
              flush=True)
    sys.exit(failed)


if __name__ == '__main__':
    main()
