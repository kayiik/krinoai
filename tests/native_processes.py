"""Keep owned Windows process objects alive until native evidence cleanup is complete."""

import ctypes
import os

from live_automation import LiveM3, handle_stamp, windows_kernel


class PinnedLiveM3(LiveM3):
    def remember_owned_processes(self):
        super().remember_owned_processes()
        if os.name != "nt":
            return
        if not hasattr(self, "owned_handles"):
            self.owned_handles = {}
        kernel = windows_kernel()
        for pid, stamp in list(self.owned_pids.items()):
            if pid in self.owned_handles:
                continue
            handle = kernel.OpenProcess(0x1001, False, pid)
            if not handle:
                error = ctypes.get_last_error()
                if error == 87:
                    # The verified child already exited before a handle could be retained.
                    self.retire_owned_identity(pid, stamp, "exited_before_pin")
                    del self.owned_pids[pid]
                    continue
                raise ctypes.WinError(error)
            try:
                if handle_stamp(kernel, handle) != stamp:
                    # This is no longer the process admitted by the ancestry/birth fence.
                    self.retire_owned_identity(pid, stamp, "pid_reused_before_pin")
                    del self.owned_pids[pid]
                    continue
                self.owned_handles[pid] = handle
                handle = None
            finally:
                if handle:
                    kernel.CloseHandle(handle)

    def retire_owned_identity(self, pid, stamp, reason):
        if not hasattr(self, "retired_owned_pids"):
            self.retired_owned_pids = []
        self.retired_owned_pids.append({"pid": pid, "process_stamp": stamp, "reason": reason})

    def release_owned_handles(self):
        kernel = windows_kernel()
        for handle in getattr(self, "owned_handles", {}).values():
            kernel.CloseHandle(handle)
        self.owned_handles = {}

    def close(self):
        try:
            super().close()
        finally:
            self.evidence["cleanup"]["retired_identities"] = getattr(self, "retired_owned_pids", [])
            self.release_owned_handles()
