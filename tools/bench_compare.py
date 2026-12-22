# SPDX-License-Identifier: MIT
"""Compare native SDK frame times against a trusted Git revision, alternating AB/BA."""

import argparse
import json
import os
from pathlib import Path
import re
from statistics import median
import subprocess
import sys
import tempfile


def build(root, target):
    subprocess.run(['cargo', 'build', '--release', '--locked', '--example', 'bench',
                    '--target-dir', target, '--quiet'], cwd=root, check=True)
    return target / 'release/examples' / ('bench.exe' if os.name == 'nt' else 'bench')


def build_base(commit, tmp):
    base = tmp / 'base'
    base.mkdir()
    archive = tmp / 'base.tar'
    subprocess.run(['git', 'archive', '--format=tar', '--output', archive, commit], check=True)
    subprocess.run(['tar', '-xf', archive, '-C', base], check=True)
    harness = Path('examples/bench.rs')
    (base / harness).parent.mkdir(exist_ok=True)
    (base / harness).write_bytes(harness.read_bytes())
    try:
        return build(base, tmp / 'a')
    except subprocess.CalledProcessError as error:
        raise ValueError(f'Cannot build {commit} with the current examples/bench.rs. '
                         'Check Cargo diagnostics above; choose a base with a compatible '
                         'SDK benchmark API and committed Cargo.lock.') from error


def parse_results(output):
    results = {}
    for number, line in enumerate(output.splitlines(), 1):
        try:
            row = json.loads(line)
        except ValueError as error:
            raise ValueError(f'Expected benchmark JSON on line {number}; check SDK harness version') from error
        if not isinstance(row, dict):
            raise ValueError(f'Expected benchmark object on line {number}')
        name = row.get('name')
        if not isinstance(name, str) or not name.strip() or name in results:
            raise ValueError(f'Missing or duplicate case name on line {number}')
        digest = row.get('digest')
        if not isinstance(digest, str) or not re.fullmatch('[0-9a-fA-F]{64}', digest):
            raise ValueError(f'Invalid digest on line {number}')
        for key in ('frames', 'elapsed_ns', 'p50_ns', 'p95_ns', 'p99_ns', 'slowest_start', 'slowest_ns'):
            minimum = 0 if key in ('p50_ns', 'p95_ns', 'p99_ns') else 1
            if type(row.get(key)) is not int or row[key] < minimum:
                raise ValueError(f'Invalid {key} on line {number}')
        if not (row['p50_ns'] <= row['p95_ns'] <= row['p99_ns'] <= row['elapsed_ns']
                and row['slowest_start'] <= row['frames'] and row['slowest_ns'] <= row['elapsed_ns']):
            raise ValueError(f'Inconsistent benchmark timings or window on line {number}')
        results[name] = row
    if not results:
        raise ValueError('No benchmark cases returned')
    return results


def trial(binary, workload, timeout):
    # A CPU regression can stop the guest from ever reaching VBlank.
    command = [binary] if workload is None else [binary, '--workload']
    output = subprocess.check_output(command, input=workload or b'', timeout=timeout)
    return parse_results(output)


def summarize(rows):
    worst = max(range(len(rows)), key=lambda i: rows[i]['slowest_ns'])
    return {
        'ns_per_frame': median(r['elapsed_ns'] / r['frames'] for r in rows),
        'p50_ns': median(r['p50_ns'] for r in rows),
        'p95_ns': median(r['p95_ns'] for r in rows),
        'p99_ns': median(r['p99_ns'] for r in rows),
        'slowest_pair': worst + 1,
        'slowest_start': rows[worst]['slowest_start'],
        'slowest_ns': rows[worst]['slowest_ns'],
    }


def measure(binaries, pairs, workload, timeout):
    runs = [[], []]
    for pair in range(pairs):
        for side in (0, 1) if pair % 2 == 0 else (1, 0):
            label = 'worktree' if side else 'base'
            try:
                cases = trial(binaries[side], workload, timeout)
            except (ValueError, subprocess.SubprocessError) as error:
                raise ValueError(f'{label}, pair {pair + 1}: {error}') from error
            if runs[0]:
                expected = runs[0][0]
                if list(cases) != list(expected):
                    raise ValueError(f'{label}, pair {pair + 1}: benchmark case names or order changed')
                for name, row in cases.items():
                    if any(row[key] != expected[name][key] for key in ('frames', 'digest')):
                        raise ValueError(f'{label}, pair {pair + 1}: {name} frame count or digest changed')
            runs[side].append(cases)

    reports = []
    for name, first in runs[0][0].items():
        before, after = ([run[name] for run in side] for side in runs)
        delta = median(b['elapsed_ns'] / a['elapsed_ns'] - 1 for a, b in zip(before, after))
        reports.append({'name': name, 'frames': first['frames'], 'digest': first['digest'],
                        'base': summarize(before), 'worktree': summarize(after),
                        'paired_change_percent': delta * 100})
    return reports


def compare(args, tmp):
    workload = None
    if args.workload is not None:
        limit = 4 * 1024 * 1024
        if args.workload == '-':
            workload = sys.stdin.buffer.read(limit + 1)
        else:
            with Path(args.workload).open('rb') as source:
                workload = source.read(limit + 1)
        if len(workload) > limit:
            raise ValueError('Workload exceeds 4 MiB')
        if not workload.strip():
            raise ValueError('Empty workload')
    commit = subprocess.check_output(['git', 'rev-parse', '--verify', '--end-of-options',
                                      args.base + '^{commit}'], text=True).strip()
    rustc = subprocess.check_output(['rustc', '-V'], text=True).strip()
    binaries = [build_base(commit, tmp), build('.', tmp / 'b')]
    cases = measure(binaries, args.pairs, workload, args.timeout)
    if args.json:
        print(json.dumps({'base': commit, 'rustc': rustc, 'pairs': args.pairs, 'cases': cases}))
        return
    print(f'{commit} vs worktree | release | {rustc} | {args.pairs} pairs')
    for case in cases:
        a, b = case['base'], case['worktree']
        print(f"{case['name']}: {case['frames']} measured frames, matching digest {case['digest']}")
        print(f"  Median us/frame {a['ns_per_frame']/1000:.2f} -> {b['ns_per_frame']/1000:.2f}; "
              f"paired change {case['paired_change_percent']:+.2f}%")
        for key in ('p50_ns', 'p95_ns', 'p99_ns'):
            print(f'  Median {key[:-3]} us {a[key]/1000:.2f} -> {b[key]/1000:.2f}')
        for label, row in [('base', a), ('worktree', b)]:
            print(f"  Slowest {label} window {row['slowest_ns']/1e6:.3f} ms "
                  f"at frame {row['slowest_start']} (pair {row['slowest_pair']})")


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    revision = parser.add_mutually_exclusive_group(required=True)
    revision.add_argument('ref', nargs='?', help='trusted Git revision (executes native code)')
    revision.add_argument('--base', help='trusted Git revision instead of positional ref')
    parser.add_argument('--pairs', type=int, default=4)
    parser.add_argument('--timeout', type=int, default=120, help='seconds per process (default: 120)')
    parser.add_argument('--workload', nargs='?', const='-', metavar='FILE',
                        help='private workload JSON; omit FILE or use - to read stdin')
    parser.add_argument('--json', action='store_true', help='print one JSON report')
    args = parser.parse_args()
    if args.base is None:
        args.base = args.ref
    if args.pairs < 1 or args.timeout < 1:
        parser.error('--pairs and --timeout must be positive')
    try:
        with tempfile.TemporaryDirectory() as directory:
            compare(args, Path(directory).resolve())
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
