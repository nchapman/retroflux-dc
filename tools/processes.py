# SPDX-License-Identifier: GPL-2.0-or-later
"""Child processes of several threads that can all be stopped at once."""
import os
import signal
import subprocess
import threading


class Processes:
    def __init__(self):
        self._lock = threading.Lock()
        self._running = set()
        self._stopped = False

    def run(self, command, cwd, timeout):
        """Like `subprocess.run` with captured text. Refuses once stopped."""
        # Under the lock, so that `stop` cannot miss a child that is starting.
        with self._lock:
            if self._stopped:
                raise RuntimeError('stopped')
            # A group of its own, so that what the child starts ends with it.
            process = subprocess.Popen(command, cwd=cwd, stdout=subprocess.PIPE,
                                       stderr=subprocess.PIPE, text=True,
                                       start_new_session=True)
            self._running.add(process)
        with process:
            try:
                output, errors = process.communicate(timeout=timeout)
            finally:
                with self._lock:
                    self._running.discard(process)
                    if process.returncode is None:
                        kill(process)
        return subprocess.CompletedProcess(command, process.returncode, output, errors)

    def stop(self):
        with self._lock:
            self._stopped = True
            for process in self._running:
                kill(process)


def kill(process):
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        pass  # It has ended already.
