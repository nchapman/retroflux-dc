# SPDX-License-Identifier: GPL-2.0-or-later
"""Replay the frozen suites in both CPU modes and replace the play profile.

Players get the recompiler, and the interpreter has to stay fast too. Nothing
is compared: a profile needs the routes played, not matched. Only use trusted
local suites: this runs native code. See docs/profiling.md."""

import argparse
from collections import deque
from concurrent.futures import ThreadPoolExecutor, as_completed
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import tomllib

ROOT = Path(__file__).resolve().parents[1]
MODES = ('recompiler', 'interpreter')
# For one game in one mode, with counters, on a busy machine.
TIMEOUT = 3600
# The interpreter calls through tables with more targets than LLVM reserves room
# for. It then prints a warning per call, which is most of the replay's time and
# gigabytes of text. Let it allocate room as it goes instead.
GROW = '-Cllvm-args=-vp-static-alloc=false'


def locks(project):
    if not project.get('suites'):
        raise RuntimeError('this platform has no acceptance suites: record on a Mac')
    workspace = ROOT / project['project']['workspace']
    return [workspace / suite['workspace'] / 'lock.json'
            for suite in project['suites'].values() if suite['group'] == 'acceptance']


def jobs(suites, only=()):
    """Every case of each lock in both modes."""
    cases = [(lock, case['id']) for lock in suites
             for case in json.loads(lock.read_text())['plan']['cases']]
    missing = set(only) - {case for _, case in cases}
    if missing:
        raise RuntimeError(f"no such case: {', '.join(sorted(missing))}")
    found = [(lock, case, mode) for lock, case in cases if not only or case in only
             for mode in MODES]
    if not found:
        raise RuntimeError('no cases to replay')
    return found


def command(lock, case, mode, core):
    return ['sh', 'tools/lab.sh', 'suite', 'bench', str(lock), '--candidate', str(core),
            '--candidate-option', f'retroflux_dc_cpu={mode}', '--case', case,
            '--trials', '1', '--json']


def stop(process):
    """Kill a process and all it started: Lab's worker holds our pipe open."""
    table = subprocess.run(['ps', '-A', '-o', 'pid=,ppid='], capture_output=True, text=True,
                           check=True).stdout
    children = {}
    for row in table.splitlines():
        pid, parent = map(int, row.split())
        children.setdefault(parent, []).append(pid)
    found = [process.pid]
    for pid in found:
        found += children.get(pid, [])
    for pid in found:
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass


def run(line):
    """Run a command. Return its exit code and the last lines it printed.

    Lab may explain a failure on either stream. Never keep all of the output: a
    core that repeats a warning once filled the disk.
    """
    process = subprocess.Popen(line, cwd=ROOT, stdout=subprocess.PIPE,
                               stderr=subprocess.STDOUT, text=True, errors='replace')
    clock = threading.Timer(TIMEOUT, stop, [process])
    clock.start()
    try:
        with process:
            last = deque((text[:400] for text in process.stdout if text.strip()), maxlen=5)
    finally:
        clock.cancel()
    return process.returncode, ''.join(last).strip()


def replay_all(todo, core, workers):
    """Play each job. After one fails, no more start.

    Replays stay in our process group, so whoever stops it stops them too.
    """
    def replay(lock, case, mode):
        code, errors = run(command(lock, case, mode, core))
        if code:
            raise RuntimeError(f'{case} on the {mode}: {errors[-1000:]}')
        return f'{case} on the {mode}'

    with ThreadPoolExecutor(workers) as pool:
        futures = [pool.submit(replay, *job) for job in todo]
        try:
            for done, future in enumerate(as_completed(futures), 1):
                print(f'{done}/{len(todo)} {future.result()}', flush=True)
        except BaseException:
            pool.shutdown(wait=False, cancel_futures=True)
            raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--sdk-tools', required=True, help='tools of the pinned SDK')
    parser.add_argument('--case', action='append', default=[], help='only this game (repeatable)')
    parser.add_argument('--jobs', type=int, default=max(1, (os.cpu_count() or 1) // 3))
    args = parser.parse_args()
    sys.path.insert(0, args.sdk_tools)
    import pgo

    work = ROOT / 'target/pgo'
    work.mkdir(parents=True, exist_ok=True)
    env = {key: value for key, value in os.environ.items()
           if key not in ('CARGO_BUILD_TARGET', 'CARGO_TARGET_DIR')}
    name = 'retroflux.macos.toml' if sys.platform == 'darwin' else 'retroflux.toml'
    try:
        todo = jobs(locks(tomllib.loads((ROOT / name).read_text())), args.case)
        triple = pgo.rust()[1]
        flags = [*pgo.configured(ROOT, env, triple), GROW]
        env['CARGO_ENCODED_RUSTFLAGS'] = '\x1f'.join(flags)
        core = pgo.instrumented(ROOT, triple, env, work)
        with tempfile.TemporaryDirectory(dir=work) as tmp:
            # Inherited by Lab and the cores it runs. They share four files.
            os.environ['LLVM_PROFILE_FILE'] = f'{tmp}/%4m.profraw'
            replay_all(todo, core, args.jobs)
            raw = sorted(Path(tmp).glob('*.profraw'))
            if not raw:
                raise RuntimeError('the core recorded nothing')
            pgo.store(ROOT / pgo.PROFILE, raw, triple)
    except (OSError, KeyError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        print(f'blocked: {error}', file=sys.stderr)
        return 2
    return 0


if __name__ == '__main__':
    sys.exit(main())
