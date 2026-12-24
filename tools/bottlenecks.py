#!/usr/bin/env python3
"""Rank what holds each game up, from a timeline build. See docs/profiling.md.

The list has one game per line, separated by tabs: name, CHD, window file and,
if known, the milliseconds per frame to beat in that window. Keep it private.
"""
import json
import os
from pathlib import Path
import subprocess
import sys

WORKERS = ('render', 'sound', 'disc')


def capture(program, disc, window):
    env = dict(os.environ, DC_REVISION='local', DC_TOOLCHAIN='local')
    out = subprocess.run([program, '--window', disc, window], env=env, check=True,
                         stdout=subprocess.PIPE, text=True).stdout
    case = json.loads(out)['cases'][0]
    mean = {k: sum(v) / len(v) / 1e6 for k, v in case['counters'].items()}
    return sum(case['trials'][0]) / len(case['trials'][0]) / 1e6, mean


def report(name, target, step, mean):
    goal = f', to beat {target:.2f} ({step / target:.2f}x)' if target else ''
    print(f'\n{name}: {step:.3f} ms per frame{goal}')
    host = {k[5:]: v for k, v in mean.items()
            if k.startswith(('time.host.', 'time.wait.')) and v >= 0.002}
    for part, ms in sorted(host.items(), key=lambda x: -x[1]):
        print(f'  {part:24}{ms:8.3f}{100 * ms / step:7.1f}%')
    for worker in WORKERS:
        parts = {k.split('.')[2]: v for k, v in mean.items() if k.startswith(f'time.{worker}.')}
        detail = ', '.join(f'{k} {v:.3f}' for k, v in parts.items()) if len(parts) > 1 else ''
        busy = sum(parts.values())
        print(f'  [{worker} thread]{" " * (17 - len(worker))}{busy:6.3f}{100 * busy / step:7.1f}%  {detail}')
    gains = {f'instant {w}': mean[f'time.wait.{w}'] for w in WORKERS}
    gains['instant render'] += mean['time.wait.draw']
    gains['host work twice as fast'] = mean['gain.host_twice_as_fast']
    return {k: v / step for k, v in gains.items()}


def main():
    if len(sys.argv) < 3:
        sys.exit('usage: mise run bottlenecks -- LIST [GAME ...]')
    program, games = sys.argv[1], sys.argv[3:]
    rows = [line.split('\t') for line in Path(sys.argv[2]).read_text().splitlines() if line]
    table = []
    # One at a time: they share a GPU, and waits are what this measures.
    for name, disc, window, *target in rows:
        if games and name not in games:
            continue
        target = float(target[0]) if target else None
        step, mean = capture(program, disc, window)
        table.append((name, step / target if target else 0, report(name, target, step, mean)))
    print('\nMost a frame could gain. Worst against its target first.')
    table.sort(key=lambda row: -row[1])
    names = list(table[0][2]) if table else []
    print(f'{"":24}{"target":>8}' + ''.join(f'{n:>26}' for n in names))
    for name, ratio, gains in table:
        print(f'{name:24}{ratio:7.2f}x' + ''.join(f'{100 * gains[n]:25.1f}%' for n in names))


if __name__ == '__main__':
    main()
