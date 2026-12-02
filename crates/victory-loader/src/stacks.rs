//! Where every thread is: `VICTORY_STACKS=<seconds>[,<seconds>...]` prints
//! each thread's unwound stack as `module+rva` that many seconds after
//! [`dump_stacks_on_schedule`], to find what a title waits on.

use std::ffi::c_void;

use windows_sys::Wdk::System::Threading::{
    NtQueryInformationThread, ThreadBasicInformation, ThreadQuerySetWin32StartAddress,
};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, CONTEXT_FULL_AMD64, GetThreadContext,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, GetThreadDescription, OpenThread, ResumeThread,
    SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION, THREAD_SUSPEND_RESUME,
};

use crate::crash::{MAX_FRAMES, locate, unwind_into};

/// Reads `VICTORY_STACKS` and, if set, starts a thread that prints every
/// thread's stack at each listed time (seconds from now).
pub fn dump_stacks_on_schedule() {
    let Ok(list) = std::env::var("VICTORY_STACKS") else {
        return;
    };
    let times = schedule(&list);
    let start = std::time::Instant::now();
    std::thread::spawn(move || {
        for at in times {
            std::thread::sleep(at.saturating_sub(start.elapsed()));
            dump_stacks();
        }
    });
}

/// `VICTORY_PROFILE=<part of a thread's name>`: a sampling profile of the
/// threads so named (looked for again every second), every 2 ms, printed to
/// stderr every 60 s as `module+rva:samples` of every return address in the
/// sampled stacks (each counted once per sample: time in or under it) and
/// of the innermost one, and of the innermost in the executable (what of
/// ours called into the system or the driver). `VICTORY_PROFILE_FROM=<s>`:
/// samples from that many seconds on (0). `VICTORY_PROFILE_TRACE=<file>`:
/// every sample too, a line each: the performance counter's microseconds (the
/// clock of `VICTORY_FRAME_TIMES`), the thread, the innermost frame's module
/// if not ours, then our frames' rvas from the innermost, so that a long
/// frame's samples can be told from the others'. For the scratchpad's
/// symbolizer; unset: nothing.
/// Each sample suspends the thread for its unwinding (tens of microseconds).
pub fn profile_on_request() {
    let Ok(wanted) = std::env::var("VICTORY_PROFILE") else {
        return;
    };
    std::thread::spawn(move || profile(&wanted));
}

/// `VICTORY_THREAD_TIMES=<from>,<to>` (seconds from now): every thread's
/// processor time between the two moments, busiest first, with its name and
/// start, to stderr: which threads hold the frame up.
pub fn thread_times_on_request() {
    let Ok(list) = std::env::var("VICTORY_THREAD_TIMES") else {
        return;
    };
    let times = schedule(&list);
    let (Some(&from), Some(&to)) = (times.first(), times.last()) else {
        return;
    };
    let start = std::time::Instant::now();
    std::thread::spawn(move || {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::GetThreadTimes;
        // Kernel and user time.
        let busy = |thread: HANDLE| {
            let mut t = [FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 4];
            // SAFETY: four FILETIMEs for the thread's times.
            if unsafe { GetThreadTimes(thread, &mut t[0], &mut t[1], &mut t[2], &mut t[3]) } == 0 {
                return [0u64; 2];
            }
            let ft = |f: &FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
            [ft(&t[2]), ft(&t[3])]
        };
        std::thread::sleep(from.saturating_sub(start.elapsed()));
        let mut threads: Vec<(u32, HANDLE, [u64; 2])> = Vec::new();
        for id in other_threads() {
            // SAFETY: opens a thread of our own process.
            let thread = unsafe { OpenThread(THREAD_QUERY_INFORMATION, 0, id) };
            if !thread.is_null() {
                threads.push((id, thread, busy(thread)));
            }
        }
        let began = std::time::Instant::now();
        std::thread::sleep(to.saturating_sub(start.elapsed()));
        let secs = began.elapsed().as_secs_f64();
        let mut rows: Vec<(f64, String)> = threads
            .iter()
            .map(|&(id, thread, before)| {
                let [kernel, user] = busy(thread);
                let kernel = kernel.saturating_sub(before[0]) as f64 / 1e7;
                let used = kernel + user.saturating_sub(before[1]) as f64 / 1e7;
                let pct = used / secs * 100.0;
                let who = format!("{id} \"{}\" start {}", name_of(thread), locate(start_of(thread)));
                (pct, format!("{who} kernel {:.1}%", kernel / secs * 100.0))
            })
            .collect();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        let total: f64 = rows.iter().map(|r| r.0).sum();
        eprintln!("VIctory thread times over {secs:.0} s: {total:.0}% of one core in all, busiest first:");
        for (pct, who) in rows.iter().filter(|r| r.0 >= 1.0) {
            eprintln!("VIctory thread time {pct:5.1}% {who}");
        }
        for (_, thread, _) in threads {
            // SAFETY: opened above.
            unsafe { CloseHandle(thread) };
        }
    });
}

fn profile(wanted: &str) {
    use std::collections::HashMap;
    let mut threads: Vec<(u32, HANDLE)> = Vec::new();
    let (mut under, mut inner, mut ours): (HashMap<u64, u32>, HashMap<u64, u32>, HashMap<u64, u32>) = Default::default();
    let from = std::time::Duration::from_secs(std::env::var("VICTORY_PROFILE_FROM").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0));
    let exe = {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        // SAFETY: the executable's own handle.
        unsafe { GetModuleHandleW(std::ptr::null()) as u64 }
    };
    let mut samples = 0u64;
    let started = std::time::Instant::now();
    let (mut looked, mut printed) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
    let mut seen: Vec<u64> = Vec::with_capacity(MAX_FRAMES);
    let mut trace = std::env::var_os("VICTORY_PROFILE_TRACE")
        .and_then(|path| std::fs::File::create(path).ok())
        .map(|f| std::io::BufWriter::with_capacity(1 << 20, f));
    let hz = {
        let mut hz = 0i64;
        // SAFETY: a plain query into a local.
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut hz) };
        hz.max(1) as u128
    };
    loop {
        let now = started.elapsed();
        if now >= looked {
            looked = now + std::time::Duration::from_secs(1);
            for id in other_threads() {
                if threads.iter().any(|t| t.0 == id) {
                    continue;
                }
                // SAFETY: opens a thread of our own process.
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, 0, id) };
                if thread.is_null() {
                    continue;
                }
                // By its name, or by where it started (`module+rva`).
                if name_of(thread).contains(wanted) || locate(start_of(thread)).contains(wanted) {
                    threads.push((id, thread));
                } else {
                    // SAFETY: we opened it.
                    unsafe { CloseHandle(thread) };
                }
            }
        }
        for &(id, thread) in threads.iter().filter(|_| now >= from) {
            let (frames, _) = frames_of(thread);
            let Some(&first) = frames.first() else { continue };
            if let Some(out) = trace.as_mut() {
                use std::io::Write;
                let mut ticks = 0i64;
                // SAFETY: a plain query into a local.
                unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut ticks) };
                let us = ticks as u128 * 1_000_000 / hz;
                let outside = if first.wrapping_sub(exe) < 1 << 30 {
                    "-".to_owned()
                } else {
                    let at = locate(first as usize);
                    at.split('+').next().unwrap_or("?").to_owned()
                };
                let _ = write!(out, "{us} {id} {outside}");
                for pc in frames.iter().filter(|&&pc| pc.wrapping_sub(exe) < 1 << 30).take(24) {
                    let _ = write!(out, " {:x}", pc - exe);
                }
                let _ = writeln!(out);
            }
            samples += 1;
            *inner.entry(first).or_default() += 1;
            // (Within 1 GiB of the image base: the executable.)
            if let Some(&own) = frames.iter().find(|&&pc| pc.wrapping_sub(exe) < 1 << 30) {
                *ours.entry(own).or_default() += 1;
            }
            seen.clear();
            for &pc in &frames {
                if !seen.contains(&pc) {
                    seen.push(pc);
                    *under.entry(pc).or_default() += 1;
                }
            }
        }
        if now >= printed + std::time::Duration::from_secs(60) {
            printed = now;
            if let Some(out) = trace.as_mut() {
                use std::io::Write;
                let _ = out.flush();
            }
            let text = |map: &HashMap<u64, u32>| {
                let mut all: Vec<_> = map.iter().filter(|e| *e.1 as u64 * 1000 >= samples).collect();
                all.sort_by_key(|e| std::cmp::Reverse(*e.1));
                all.iter().map(|(pc, n)| format!("{}:{n}", locate(**pc as usize))).collect::<Vec<_>>().join(" ")
            };
            eprintln!("VIctory profile of \"{wanted}\" ({} threads), {samples} samples since the start; under: {}", threads.len(), text(&under));
            eprintln!("VIctory profile of \"{wanted}\", innermost: {}", text(&inner));
            eprintln!("VIctory profile of \"{wanted}\", innermost of ours: {}", text(&ours));
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// The times in a `VICTORY_STACKS` list (seconds, comma-separated), in
/// order. Negative times are now; times no `Duration` holds (`inf`, `NaN`,
/// `1e20`) are left out instead of panicking the dump thread.
fn schedule(list: &str) -> Vec<std::time::Duration> {
    let mut times: Vec<_> = list
        .split(',')
        .filter_map(|t| t.trim().parse::<f64>().ok())
        .filter(|t| !t.is_nan())
        .filter_map(|t| std::time::Duration::try_from_secs_f64(t.max(0.0)).ok())
        .collect();
    times.sort();
    times
}

/// `THREAD_BASIC_INFORMATION` (ntddk).
#[repr(C)]
struct BasicInfo {
    exit_status: i32,
    teb: *const usize,
    client_id: [usize; 2],
    affinity: usize,
    priority: i32,
    base_priority: i32,
}

/// `GetThreadContext` wants a 16-byte aligned context.
#[repr(C, align(16))]
struct Aligned(CONTEXT);

/// The ids of this process's threads but the caller's.
pub(crate) fn other_threads() -> Vec<u32> {
    // SAFETY: plain queries and a snapshot of this process's threads.
    let (me, process, snapshot) = unsafe {
        (
            GetCurrentThreadId(),
            GetCurrentProcessId(),
            CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0),
        )
    };
    if snapshot == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let mut ids = Vec::new();
    // SAFETY: zeroed is a valid THREADENTRY32; its size is set before use.
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    // SAFETY: `snapshot` is open; `entry` is sized.
    let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == process && entry.th32ThreadID != me {
            ids.push(entry.th32ThreadID);
        }
        // SAFETY: as above.
        more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    // SAFETY: we opened it.
    unsafe { CloseHandle(snapshot) };
    ids
}

/// Prints every other thread's stack to stderr. Each thread is suspended
/// only while its context is read and unwound into a buffer allocated
/// beforehand (it may hold the heap lock).
pub fn dump_stacks() {
    let ids = other_threads();
    eprintln!("VIctory: stacks of {} threads", ids.len());
    for id in ids {
        // SAFETY: opens a thread of our own process.
        let thread = unsafe {
            OpenThread(
                THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION,
                0,
                id,
            )
        };
        if thread.is_null() {
            continue;
        }
        let (frames, (priority, base, affinity)) = frames_of(thread);
        eprintln!(
            "  thread {id} \"{}\" start {} priority {priority} (base {base}) affinity {affinity:#x}",
            name_of(thread),
            locate(start_of(thread))
        );
        for (i, pc) in frames.into_iter().enumerate() {
            eprintln!("    #{i:<2} {}", locate(pc as usize));
        }
        // SAFETY: we opened it.
        unsafe { CloseHandle(thread) };
    }
}

/// The thread's frames and its current and base scheduling priority (0-31).
pub(crate) fn frames_of(thread: HANDLE) -> (Vec<u64>, (i32, i32, usize)) {
    let mut frames = Vec::with_capacity(MAX_FRAMES);
    let mut info: BasicInfo = BasicInfo {
        exit_status: 0,
        teb: std::ptr::null(),
        client_id: [0; 2],
        affinity: 0,
        priority: 0,
        base_priority: 0,
    };
    // Suspended first: a running thread may exit and free its TEB between
    // the query and the read below.
    // SAFETY: a thread of this process that is not this one.
    if unsafe { SuspendThread(thread) } == u32::MAX {
        return (frames, (0, 0, 0));
    }
    // SAFETY: writes `info`, whose layout and size are the system's.
    let status = unsafe {
        NtQueryInformationThread(
            thread,
            ThreadBasicInformation,
            (&raw mut info).cast(),
            size_of::<BasicInfo>() as u32,
            std::ptr::null_mut(),
        )
    };
    if status != 0 || info.teb.is_null() {
        // SAFETY: suspended above.
        unsafe { ResumeThread(thread) };
        return (frames, (0, 0, 0));
    }
    // SAFETY: the TEB of a suspended thread of this process: its NT_TIB
    // holds the stack base at +8 and the stack limit at +0x10.
    let (high, low) = unsafe { (info.teb.add(1).read(), info.teb.add(2).read()) };
    // SAFETY: zeroed is a valid CONTEXT.
    let mut context = Aligned(unsafe { std::mem::zeroed() });
    context.0.ContextFlags = CONTEXT_FULL_AMD64;
    // SAFETY: reads and resumes the thread suspended above; nothing until
    // the resume allocates or takes a lock the thread could hold besides
    // the unwinder's own.
    unsafe {
        if GetThreadContext(thread, &mut context.0) != 0 {
            unwind_into(context.0, low, high, &mut frames);
        }
        ResumeThread(thread);
    }
    (frames, (info.priority, info.base_priority, info.affinity))
}

pub(crate) fn start_of(thread: HANDLE) -> usize {
    let mut start = 0usize;
    // SAFETY: writes one pointer-sized start address.
    unsafe {
        NtQueryInformationThread(
            thread,
            ThreadQuerySetWin32StartAddress,
            (&raw mut start).cast(),
            size_of::<usize>() as u32,
            std::ptr::null_mut(),
        )
    };
    start
}

pub(crate) fn name_of(thread: HANDLE) -> String {
    let mut name = std::ptr::null_mut();
    // SAFETY: the system allocates the string; we free it with LocalFree.
    unsafe {
        if GetThreadDescription(thread, &mut name) < 0 || name.is_null() {
            return String::new();
        }
        let len = (0..).take_while(|&i| *name.add(i) != 0).count();
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(name, len));
        LocalFree(name.cast::<c_void>());
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_threads_stack_unwinds_to_its_start() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let parked = std::thread::spawn(move || {
            // SAFETY: plain query.
            tx.send(unsafe { GetCurrentThreadId() }).unwrap();
            stop_rx.recv().ok();
        });
        let id = rx.recv().unwrap();
        // SAFETY: a thread of this process.
        let thread = unsafe {
            OpenThread(
                THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION,
                0,
                id,
            )
        };
        assert!(!thread.is_null());
        let (frames, _) = frames_of(thread);
        // Waiting in the kernel, several frames down from the thread start.
        assert!(frames.len() >= 3, "{frames:?}");
        assert!(start_of(thread) != 0);
        // SAFETY: opened above.
        unsafe { CloseHandle(thread) };
        dump_stacks();
        stop_tx.send(()).unwrap();
        parked.join().unwrap();
    }

    /// Times no `Duration` holds are left out instead of panicking the dump
    /// thread (`from_secs_f64` panicked on `inf`); the rest come in order.
    #[test]
    fn schedules_skip_times_out_of_range() {
        let secs = |list| {
            schedule(list)
                .iter()
                .map(|d| d.as_secs_f64())
                .collect::<Vec<_>>()
        };
        assert_eq!(secs("30, 5,x,-2,inf,NaN,1e20"), [0.0, 5.0, 30.0]);
        assert!(schedule("").is_empty());
    }
}
