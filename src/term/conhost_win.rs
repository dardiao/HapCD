//! Windows ConPTY host (`conhost.exe`) tracking and forced termination.
//!
//! Why this exists: on the user's Windows 10 machine,
//! `ClosePseudoConsole` does not complete — conhost stays alive
//! holding the ConPTY output pipe's write end, so the reader
//! thread's `read()` never EOFs and teardown cannot finish
//! synchronously. 0.8.11–0.8.14 tried every close ordering
//! (input pipe open vs closed during the close, joins before vs
//! after) and every bound; the close simply never completes, and
//! each failed attempt orphaned another spinning conhost. The
//! decisive fallback implemented here: if the pseudoconsole
//! close has not completed within a short bound, terminate this
//! session's conhost process directly. Conhost death closes the
//! output pipe's write end — conhost is its sole holder, because
//! portable-pty drops its pipe-end handles immediately after
//! `CreatePseudoConsole` (the pseudoconsole duplicates them) —
//! so the reader's pending synchronous `ReadFile` completes with
//! a broken pipe, the reader reaps the already-killed shell and
//! finishes, and the blocked `ClosePseudoConsole` returns.
//! Teardown then completes synchronously with no orphan, whatever
//! conhost was blocked on (input read, output flush, client
//! wait, or CPU starvation from previously orphaned hosts).
//!
//! Identifying *this session's* conhost: `CreatePseudoConsole`
//! spawns conhost as a child of the calling process, one conhost
//! per pseudoconsole, but portable-pty does not expose its PID.
//! So pseudoconsole creation is serialized under a lock:
//! snapshot this process's conhost children (PID + process
//! creation time) before `openpty`, snapshot again right after
//! it, and take the difference. Exactly one new entry is this
//! session's conhost. It is pinned immediately with
//! `OpenProcess` — the handle refers to the process object, so
//! later PID reuse cannot redirect a termination — and then
//! re-verified three ways on the pinned handle: image name is
//! `conhost.exe`, creation time matches the diff entry, and a
//! fresh snapshot still lists it as our child. Creation times
//! in the snapshot also defeat PID-reuse confusion in the diff
//! itself (a reused PID has a different creation time, so it
//! still shows up as new). Zero or multiple differences (not
//! expected: only this code creates pseudoconsoles in this
//! process, and the lock serializes it) yield no guard;
//! teardown then relies on the bounded close alone, exactly the
//! pre-0.8.15 behavior, and the teardown report shows the
//! fallback never fired. Conhosts belonging to other processes
//! (Windows Terminal, VS Code, orphaned hosts from earlier test
//! runs whose parent is a dead test binary) never match: their
//! parent PID is not ours. Identification runs immediately
//! after `openpty` — before the shell is spawned — so every
//! spawn error path already holds the guard and can terminate
//! conhost instead of dropping the `MasterPty` into an
//! unbounded `ClosePseudoConsole` with no reader draining.
//!
//! `CancelSynchronousIo` on the reader thread was considered and
//! rejected: pipe semantics already guarantee that closing the
//! last write end completes a pending synchronous `ReadFile`
//! (with `ERROR_BROKEN_PIPE`, which the reader sees as EOF), so
//! terminating conhost unblocks the reader at the pipe layer —
//! the correct layer. Cancelling the reader's I/O would only
//! add a spurious read-error event and thread-handle lifetime
//! hazards, and would not remove the spinning conhost, which is
//! the actual orphan problem.

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
    TerminateProcess, WaitForSingleObject, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_TERMINATE,
};

/// `SYNCHRONIZE` standard access right (winnt.h). windows-sys
/// exposes it under `Win32::Storage::FileSystem`; defining the
/// stable value here avoids pulling in that feature for one
/// constant. Needed so `WaitForSingleObject` can wait on the
/// conhost process handle.
const SYNCHRONIZE: u32 = 0x0010_0000;

/// Serializes pseudoconsole creation + conhost identification so
/// concurrent spawns (parallel tests, rapid tab creation) cannot
/// interleave their before/after snapshots and misattribute a
/// conhost. Held only across `openpty` + shell spawn +
/// identification — milliseconds.
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

/// Lock pseudoconsole creation. Poisoning is tolerated: the lock
/// guards no data, only the snapshot-diff critical section, and
/// a panicked spawn must not wedge later spawns.
pub fn lock_spawn() -> MutexGuard<'static, ()> {
    SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Identity of one conhost process: PID plus creation time
/// (FILETIME as u64; 0 when the creation time could not be
/// read). The pair distinguishes a reused PID from the process
/// that originally held it, which a bare PID cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConhostId {
    pid: u32,
    created: u64,
}

/// This process's conhost children. Returns an empty set if
/// enumeration fails (callers treat that as "no confident
/// identification", never as license to guess).
pub fn snapshot_our_conhosts() -> HashSet<ConhostId> {
    let our_pid = unsafe { GetCurrentProcessId() };
    let mut ids = HashSet::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return ids;
        }
        let mut entry = PROCESSENTRY32W::default();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                if entry.th32ParentProcessID == our_pid
                    && exe_name_is_conhost(&entry.szExeFile)
                {
                    let pid = entry.th32ProcessID;
                    ids.insert(ConhostId { pid, created: process_creation_time(pid) });
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    ids
}

/// Identify the conhost created since the `before` snapshot and
/// pin it with an owned process handle. `None` unless exactly
/// one new conhost appeared and the pinned handle re-verifies
/// (image name, creation time, still our child) — teardown
/// must never terminate a process it is not certain is this
/// session's console host.
pub fn identify_new_conhost(before: &HashSet<ConhostId>) -> Option<ConhostGuard> {
    let mut new_ids: Vec<ConhostId> =
        snapshot_our_conhosts().difference(before).copied().collect();
    if new_ids.is_empty() {
        // CreatePseudoConsole returns after conhost is up, but
        // give process enumeration one short retry in case the
        // snapshot raced conhost's appearance.
        std::thread::sleep(Duration::from_millis(10));
        new_ids = snapshot_our_conhosts().difference(before).copied().collect();
    }
    if new_ids.len() != 1 {
        return None;
    }
    let id = new_ids[0];
    let handle = unsafe {
        OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
            0,
            id.pid,
        )
    };
    if handle.is_null() {
        return None;
    }
    let guard = ConhostGuard { handle };
    // Re-verify on the pinned handle, closing every reuse
    // window between enumeration and OpenProcess: the image
    // must be conhost.exe, the creation time must match the
    // diff entry (a reused PID has a different one), and a
    // fresh snapshot must still list this exact identity as
    // our child (a foreign conhost that reused the PID has a
    // different parent and fails here). On any mismatch the
    // guard drops and closes the handle without terminating
    // anything.
    if !guard.image_is_conhost() {
        return None;
    }
    if id.created != 0 && guard.creation_time() != Some(id.created) {
        return None;
    }
    if !snapshot_our_conhosts().contains(&id) {
        return None;
    }
    Some(guard)
}

/// Creation time (FILETIME as u64) of the process `pid`, or 0
/// when it cannot be read (process already gone, access
/// denied). Opens a short-lived query handle.
fn process_creation_time(pid: u32) -> u64 {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return 0;
    }
    let created = creation_time_of(handle).unwrap_or(0);
    unsafe {
        CloseHandle(handle);
    }
    created
}

/// Creation time (FILETIME as u64) of an open process handle.
fn creation_time_of(handle: HANDLE) -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let ok = unsafe {
        GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user)
    };
    if ok == 0 {
        return None;
    }
    Some(((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64)
}

/// An owned handle to this session's conhost process. The handle
/// pins the process object: termination through it always hits
/// the identified conhost, never a later process that reused
/// the PID, and terminating an already-exited conhost is a
/// harmless no-op error.
pub struct ConhostGuard {
    handle: HANDLE,
}

// Process handles are safe to use from any thread (TerminateProcess
// / WaitForSingleObject are thread-safe kernel calls); the guard
// is moved into the teardown closure, which runs on whichever
// thread drops the session handle.
unsafe impl Send for ConhostGuard {}

impl ConhostGuard {
    /// Terminate conhost (exit code 1). Best-effort: if conhost
    /// already exited this fails harmlessly. Callers confirm the
    /// exit with [`ConhostGuard::wait_exited`].
    pub fn terminate(&self) {
        unsafe {
            TerminateProcess(self.handle, 1);
        }
    }

    /// Wait up to `timeout` for conhost to exit. `true` once the
    /// process object is signaled (conhost is gone, its pipe
    /// ends are closed).
    pub fn wait_exited(&self, timeout: Duration) -> bool {
        unsafe { WaitForSingleObject(self.handle, timeout.as_millis() as u32) == WAIT_OBJECT_0 }
    }

    /// Creation time (FILETIME as u64) of the pinned process.
    fn creation_time(&self) -> Option<u64> {
        creation_time_of(self.handle)
    }

    /// Whether the pinned process image is `conhost.exe`.
    fn image_is_conhost(&self) -> bool {
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = unsafe {
            QueryFullProcessImageNameW(self.handle, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut size)
        };
        if ok == 0 {
            return false;
        }
        let path = String::from_utf16_lossy(&buf[..size as usize]);
        path.rsplit(['\\', '/'])
            .next()
            .map_or(false, |file| file.eq_ignore_ascii_case("conhost.exe"))
    }
}

impl Drop for ConhostGuard {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

/// Whether a Toolhelp `szExeFile` (NUL-terminated UTF-16) names
/// `conhost.exe`.
fn exe_name_is_conhost(sz_exe_file: &[u16; 260]) -> bool {
    let len = sz_exe_file.iter().position(|&c| c == 0).unwrap_or(sz_exe_file.len());
    String::from_utf16_lossy(&sz_exe_file[..len]).eq_ignore_ascii_case("conhost.exe")
}
