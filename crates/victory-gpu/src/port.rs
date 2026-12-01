//! Renderer port #1: the title's 32-bit graphics heap as the card's own
//! memory (`VICTORY_PORT_CONSTANTS`, off by default).
//!
//! What the title does (game_scarlett_master.exe, the routine at image
//! +0x1e86440, reached at its start): one `XMemVirtualAlloc` of the five
//! sizes it is given together (kind 0x42000: a reservation of 64 KiB
//! pages, flags 7: graphics memory below 4 GiB, 185 MB at 0x34310000 in
//! every run so far), split into five placeholders (`VirtualFree` with
//! `MEM_PRESERVE_PLACEHOLDER`), each turned into graphics memory of its own
//! protection (`XMemVirtualAlloc`, kind 0x20406000, flags 0x27); then ONE
//! `XMemAllocatePhysicalPages` for all their pages and five
//! `XMemMapPhysicalPages`, in order, each from the next page of that one
//! array. `xmem` makes one section of all the pages, so the whole
//! reservation is one stretch of one section: views that follow one
//! another in memory and in the section alike. The title's 174 MB buffer at
//! 0x34e10000 (where its ring of constants lies, and what the skinning
//! passes write through one view of all of it) is in it; it is never
//! tile-mapped (`CopyPageMappings` maps the GPU heap's pages, not these).
//!
//! What the layer did with it: a host copy in the card's memory, the title's
//! writes found and sent up (17 MB a frame in ~600 pieces), what shaders
//! wrote fetched back and merged, and every constant buffer read out of it
//! (~6,000 fills a frame) either waited for flights or done on the card
//! from the copy.
//!
//! What is done here instead: the stretch is mapped once more, at an
//! address of ours (a view of the same section: the same physical pages),
//! and opened as a host heap there (`OpenExistingHeapFromAddress1`); title
//! buffers and windows of title memory in it are buffers placed in that
//! heap ([`crate::shadow::Shadow`]'s in-place form): the card reads and
//! writes the title's bytes where the title wrote them. Nothing is tracked,
//! sent up, fetched back or compared for it, and no compare or hash pass
//! of ours ever runs over it (they are for copies in the card's memory:
//! one such pass over memory shared with the PC removed the device on
//! another tree). No tile mapping is ever made into this heap (that removes
//! the device).
//!
//! Why our own view: a heap opened from an address holds the pages it was
//! opened on: the title could not unmap, decommit or protect them while it
//! stands. Opened on our view, the title's own views stay free to change.
//! When the title maps other pages at such an address, what is in place
//! there is let go (`crate::inplace::title_memory_freeing`) and the region
//! forgotten; the view of ours is unmapped once nothing placed in the
//! region's heap is left ([`sweep`]). Not one view of the whole section
//! with each heap on part of it: in game that made letting go of the heaps
//! 23× as slow (22.5 s of the title's slow mapping batches in five minutes
//! against 1.0, 15 fps against 23; run pwhole1, 7900 XTX), though 512 such
//! heaps on their own are let go as fast either way.
//!
//! What it assumes: the CPU steps of ours that read this memory at
//! submission (fills of constant buffers, the title's buffer copies done on
//! the CPU) read what the title's CPU wrote, not what a submission still in
//! the air writes there: in place nothing tells the flights' writes, so
//! nothing waits for them. The title's constants are its CPU's; how many
//! such steps there are is on the frame-rate line ([`log`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows_sys::Win32::System::Memory as mem;

use crate::inplace::{Placed, cover, stretch};

const K64: u64 = 64 << 10;

/// The ported memory lies below this: the title's graphics memory for
/// 32-bit addresses, which only that heap is.
const LOW: u64 = 1 << 32;

/// The most bytes of one region: its pages are locked into the PC's memory
/// while the heap stands.
const MOST: u64 = 512 << 20;

/// `VICTORY_PORT_CONSTANTS`: `1` turns renderer port #1 on (title buffers
/// and windows of title memory in the title's 32-bit graphics memory, view
/// memory that is one stretch of a section, used in place); unset or
/// anything else: off, everything as before.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // Read once, here: the switch of renderer port #1.
    *ON.get_or_init(|| std::env::var("VICTORY_PORT_CONSTANTS").is_ok_and(|v| v.trim() == "1") || all())
}

/// `VICTORY_PORT_ALL=1`: renderer port #1 for all of the title's memory
/// that is one stretch of a section, not only its 32-bit graphics memory
/// (turns the port on by itself). For a PC whose graphics share its
/// memory: there the copies in the card's memory and their CPU sides are
/// the same RAM a third and a second time over, and the card reads the
/// PC's memory as fast as its own.
fn all() -> bool {
    static ALL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ALL.get_or_init(|| std::env::var("VICTORY_PORT_ALL").is_ok_and(|v| v.trim() == "1"))
}

/// `VICTORY_PORT_REGION_MB=<n>` (a power of two): a region is the n MiB
/// cells of its stretch around what is asked for, not the whole stretch
/// (up to [`MOST`]). Unset: the whole stretch, as before.
/// Experimental, not for play: at 4 MiB (Series X, 3 runs) it kept
/// 0.2–0.4 GiB less resident, but one run showed garbage on a texture and
/// one had three frames over 1.5 s.
fn region_cell() -> Option<u64> {
    static CELL: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *CELL.get_or_init(|| {
        std::env::var("VICTORY_PORT_REGION_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|mb| mb.is_power_of_two()).map(|mb| mb << 20)
    })
}

/// A stretch of title memory opened as a heap through a view of ours.
struct Region {
    start: u64,
    end: u64,
    heap: ID3D12Heap,
    /// Our view of the stretch the heap was opened on.
    view: usize,
}

// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Region {}

/// By (start, end): ordered, so that the regions over an address are found
/// without a walk over all (thousands of them, looked through at every
/// buffer placed and every page the title remaps).
static REGIONS: Mutex<std::collections::BTreeMap<(u64, u64), Region>> = Mutex::new(std::collections::BTreeMap::new());

/// The regions that may hold `[at, end)`: those starting at most [`MOST`] below.
fn holding(regions: &std::collections::BTreeMap<(u64, u64), Region>, at: u64, end: u64) -> Option<(u64, u64)> {
    regions
        .range((at.saturating_sub(MOST), 0)..=(at, u64::MAX))
        .map(|(k, _)| *k)
        .find(|&(start, stop)| start <= at && end <= stop)
}

/// Regions forgotten ([`forget`]) whose heap may still have buffers in it:
/// the heap holds the pages of our view, which is unmapped after it goes.
/// With windows on a 64 KiB grid the title's remapping forgets thousands of
/// regions (12,993 in run xtx-fine64), each a view of ours.
static RETIRED: Mutex<Vec<Region>> = Mutex::new(Vec::new());

/// Counts [`forget`]s that reached the regions: a region opened outside the
/// lock while one ran is not kept.
static FORGOTTEN: AtomicU64 = AtomicU64::new(0);

/// The last [`forget`]s: their count and range.
static RECENT: Mutex<Vec<(u64, u64, u64)>> = Mutex::new(Vec::new());
const RECENT_MOST: usize = 256;

/// Whether a [`forget`] since the count `since` touched `[start, end)` (or
/// too many came to tell).
fn remapped_since(since: u64, start: u64, end: u64) -> bool {
    let recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    let now = FORGOTTEN.load(Ordering::Acquire);
    if now == since {
        return false;
    }
    if recent.first().is_none_or(|&(n, ..)| n > since) {
        return true;
    }
    recent.iter().any(|&(n, at, to)| n >= since && at < end && to > start)
}

/// The lowest start and highest end of every region (both 0: none), for a
/// quick look on the paths that run thousands of times a frame.
static BOUNDS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Since the start: regions opened, their bytes; title buffers and windows
/// placed; refused because the memory is not one stretch of a section,
/// not committed, refused by the host; regions forgotten because the title
/// mapped other pages there. Then, since the last line: fills read out of
/// ported memory on the CPU, their bytes, buffer copies on the CPU that
/// touch it, their bytes.
static STATS: [AtomicU64; 13] = [const { AtomicU64::new(0) }; 13];

/// Whether `[at, at + len)` may be ported: in the title's 32-bit graphics
/// memory.
pub(crate) fn wanted(at: u64, len: u64) -> bool {
    on() && at.checked_add(len).is_some_and(|end| (end <= LOW || all()) && len > 0)
}

/// Title memory `[start, start + len)` in place, if [`wanted`] and the
/// memory is one stretch of a section: a buffer placed in the region's
/// heap. `None` leaves the caller to do what it did before.
pub(crate) fn place_for(start: u64, len: u64, window: bool) -> Option<Placed> {
    if !wanted(start, len) {
        return None;
    }
    let host = crate::host::host()?;
    match place_in(&host.device, start, len) {
        Ok(placed) => {
            crate::inplace::counted(window, len);
            let n = STATS[2].fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 32 || n.is_power_of_two() {
                tracing::info!(
                    start = format_args!("{start:#x}"),
                    len,
                    window,
                    "renderer port 1: title memory in place, read and written by the card where the title has it"
                );
            }
            Some(placed)
        }
        Err((at, why)) => {
            let n = STATS[at].fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 8 || n.is_power_of_two() {
                tracing::warn!(start = format_args!("{start:#x}"), len, window, why, "renderer port 1: title memory not in place, a copy as before");
            }
            None
        }
    }
}

/// [`place_for`]'s work: the region holding the pages of `[start, start +
/// len)`, opened if none does, and a buffer placed in it. `Err` with the
/// statistic to count and why.
pub(crate) fn place_in(device: &ID3D12Device, start: u64, len: u64) -> Result<Placed, (usize, String)> {
    let at = start & !(K64 - 1);
    let end = (start + len.max(1)).next_multiple_of(K64);
    let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    let key = match holding(&regions, at, end) {
        Some(key) => key,
        None => {
            // Opened outside the lock (a millisecond each in the driver): the
            // heap pass's threads opened 2,000 of them one after another,
            // a frame of 5.5 s as the opening loaded (Series X, run xb1).
            drop(regions);
            let forgotten = FORGOTTEN.load(Ordering::Acquire);
            let region = open_region(device, at, end)?;
            regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
            if remapped_since(forgotten, region.start, region.end) {
                // The title mapped other pages meanwhile: the stretch may be stale.
                RETIRED.lock().unwrap_or_else(|e| e.into_inner()).push(region);
                return Err((5, "the title's memory changed while it was opened".to_owned()));
            }
            match holding(&regions, at, end) {
                // Another thread opened one meanwhile: ours goes.
                Some(key) => {
                    RETIRED.lock().unwrap_or_else(|e| e.into_inner()).push(region);
                    key
                }
                None => {
                    let key = (region.start, region.end);
                    STATS[0].fetch_add(1, Ordering::Relaxed);
                    STATS[1].fetch_add(region.end - region.start, Ordering::Relaxed);
                    if let Some(old) = regions.insert(key, region) {
                        RETIRED.lock().unwrap_or_else(|e| e.into_inner()).push(old);
                    }
                    bounds(&regions);
                    key
                }
            }
        }
    };
    let region = &regions[&key];
    let buffer = crate::inplace::place(device, &region.heap, at - region.start, end - at).map_err(|e| (6, format!("no buffer placed in the region: {e}")))?;
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() } + (start - at);
    Ok(Placed { buffer, heap: region.heap.clone(), gpu, bias: start - at })
}

/// Refused as not one stretch of a section, by how the views cover it (none,
/// with holes, scattered, one run but not the stretch): how many and bytes.
static NOT_ONE: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// Opens the stretch around `[at, end)` (64 KiB aligned) as a heap through
/// a view of ours of the same pages.
fn open_region(device: &ID3D12Device, at: u64, end: u64) -> Result<Region, (usize, String)> {
    let _busy = crate::host::Busy(1, std::time::Instant::now());
    let Some((first, bytes, section, offset)) = stretch(at as usize, (end - at) as usize) else {
        let cover = cover(at as usize, (end - at) as usize);
        let kind = match cover {
            crate::inplace::Cover::None => 0,
            crate::inplace::Cover::Holes => 1,
            crate::inplace::Cover::Scattered => 2,
            crate::inplace::Cover::Run(..) => 3,
        };
        NOT_ONE[kind * 2].fetch_add(1, Ordering::Relaxed);
        NOT_ONE[kind * 2 + 1].fetch_add(end - at, Ordering::Relaxed);
        return Err((3, format!("not one stretch of a section: {cover:?}")));
    };
    // The whole stretch, kept to what may be ported: the next buffer in it
    // finds the region made.
    let (mut first, mut bytes, mut offset) = (first as u64, bytes as u64, offset);
    if !all() && first < LOW && first + bytes > LOW {
        bytes = LOW.saturating_sub(first);
    }
    if let Some(cell) = region_cell() {
        // Only the cells around what was asked for: opening locks every page
        // of a region into the PC's memory, the title's untouched ones too.
        let (lo, hi) = ((at & !(cell - 1)).max(first), end.next_multiple_of(cell).min(first + bytes));
        offset += lo - first;
        (first, bytes) = (lo, hi - lo);
    }
    if bytes > MOST {
        // Only what was asked for.
        offset += at - first;
        (first, bytes) = (at, end - at);
    }
    if bytes > MOST {
        return Err((3, format!("{bytes:#x} bytes, over the most of a region")));
    }
    if first > at || first + bytes < end || offset % K64 != 0 {
        return Err((3, format!("the stretch {first:#x}+{bytes:#x} does not hold it")));
    }
    // SAFETY: the section of a view the title has; the runtime keeps its
    // handle open while a view of it is there, and the range is inside it.
    let view = unsafe { mem::MapViewOfFile(section as _, mem::FILE_MAP_WRITE, (offset >> 32) as u32, offset as u32, bytes as usize) }.Value as usize;
    if view == 0 {
        return Err((5, format!("no view of the stretch: {}", std::io::Error::last_os_error())));
    }
    let unmap = || {
        // SAFETY: our own view, nothing opened on it.
        unsafe { mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: view as *mut _ }) };
    };
    if !committed(view, bytes as usize) {
        unmap();
        return Err((4, "pages of the stretch are not committed".to_owned()));
    }
    match crate::inplace::open(device, crate::inplace::From::Part(view, bytes as usize)) {
        Ok(heap) => {
            static SAID: AtomicU64 = AtomicU64::new(0);
            let n = SAID.fetch_add(1, Ordering::Relaxed);
            if n < 32 || n.is_power_of_two() {
            tracing::info!(
                start = format_args!("{first:#x}"),
                bytes,
                section = format_args!("{section:#x}"),
                offset = format_args!("{offset:#x}"),
                view = format_args!("{view:#x}"),
                "renderer port 1: a stretch of the title's graphics memory opened as a host heap through a view of ours"
            );
            }
            Ok(Region { start: first, end: first + bytes, heap, view })
        }
        Err(e) => {
            unmap();
            Err((5, format!("refused by the host: {e}")))
        }
    }
}

/// Whether every page of `[at, at + len)` is committed.
fn committed(at: usize, len: usize) -> bool {
    let mut here = at;
    while here < at + len {
        // SAFETY: plain data filled in by the query.
        let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { mem::VirtualQuery(here as *const _, &mut info, size_of_val(&info)) } == 0 || info.State != mem::MEM_COMMIT {
            return false;
        }
        here = (info.BaseAddress as usize).saturating_add(info.RegionSize);
    }
    true
}

/// The lowest start and (never lower than before) the highest end.
fn bounds(regions: &std::collections::BTreeMap<(u64, u64), Region>) {
    let lo = regions.keys().next().map_or(0, |k| k.0);
    let hi = regions.keys().next_back().map_or(0, |k| k.1);
    BOUNDS[0].store(lo, Ordering::Relaxed);
    BOUNDS[1].fetch_max(hi, Ordering::Relaxed);
}

/// The title maps other pages at `[at, at + len)`: the regions over it are
/// forgotten (what is placed in them is let go by the caller).
pub(crate) fn forget(at: usize, len: usize) {
    let (at, end) = (at as u64, (at as u64).saturating_add(len as u64));
    {
        let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        let n = FORGOTTEN.fetch_add(1, Ordering::AcqRel);
        if recent.len() >= RECENT_MOST {
            recent.remove(0);
        }
        recent.push((n, at, end));
    }
    if BOUNDS[1].load(Ordering::Relaxed) <= at || BOUNDS[0].load(Ordering::Relaxed) >= end {
        return;
    }
    let t = std::time::Instant::now();
    let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    crate::watch::remap_cost(8, t);
    let keys: Vec<(u64, u64)> =
        regions.range((at.saturating_sub(MOST), 0)..(end, 0)).map(|(k, _)| *k).filter(|&(start, stop)| stop > at && start < end).collect();
    let gone: Vec<Region> = keys.iter().filter_map(|k| regions.remove(k)).collect();
    STATS[7].fetch_add(gone.len() as u64, Ordering::Relaxed);
    bounds(&regions);
    drop(regions);
    // Retired regions go once nothing is placed in them: looked at with each
    // forgetting that retires one, else a few times a second (every page the
    // title remaps comes here).
    static SWEPT: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::coarse_ms();
    if !gone.is_empty() || now >= SWEPT.load(Ordering::Relaxed) + 250 {
        SWEPT.store(now, Ordering::Relaxed);
        RETIRED.lock().unwrap_or_else(|e| e.into_inner()).extend(gone);
        sweep();
    }
}

/// The references to `heap` there are, ours included.
fn references(heap: &ID3D12Heap) -> u32 {
    let raw = windows::core::Interface::as_raw(heap);
    // SAFETY: a live COM object; AddRef then Release leaves the count as it
    // was, and Release returns it.
    unsafe {
        let table = *raw.cast::<*const windows::core::IUnknown_Vtbl>();
        ((*table).AddRef)(raw);
        ((*table).Release)(raw)
    }
}

/// Lets go of the retired regions nothing is placed in any more: the heap
/// first, then our view of its pages.
fn sweep() {
    let gone: Vec<Region> = {
        let mut retired = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
        let (gone, kept) = std::mem::take(&mut *retired).into_iter().partition(|r| references(&r.heap) <= 1);
        *retired = kept;
        gone
    };
    for Region { heap, view, .. } in gone {
        let t = std::time::Instant::now();
        drop(heap);
        let t = crate::watch::remap_cost(9, t);
        // SAFETY: our own view; the heap opened on it is gone.
        if unsafe { mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: view as *mut _ }) } != 0 {
            UNMAPPED.fetch_add(1, Ordering::Relaxed);
        }
        crate::watch::remap_cost(10, t);
    }
}

/// Views of ours unmapped by [`sweep`] since the start.
static UNMAPPED: AtomicU64 = AtomicU64::new(0);

/// Whether `[at, at + len)` touches ported memory (a quick look).
fn touches(at: usize, len: usize) -> bool {
    let hi = BOUNDS[1].load(Ordering::Relaxed);
    hi != 0 && (at as u64) < hi && (at as u64).saturating_add(len as u64) > BOUNDS[0].load(Ordering::Relaxed)
}

/// A fill of upload memory read `len` bytes at `src` on the CPU.
pub(crate) fn filled(src: usize, len: usize) {
    if touches(src, len) {
        STATS[9].fetch_add(1, Ordering::Relaxed);
        STATS[10].fetch_add(len as u64, Ordering::Relaxed);
    }
}

/// A title buffer copy was done on the CPU.
pub(crate) fn copied(dst: usize, src: usize, len: usize) {
    if touches(dst, len) || touches(src, len) {
        STATS[11].fetch_add(1, Ordering::Relaxed);
        STATS[12].fetch_add(len as u64, Ordering::Relaxed);
    }
}

/// For the frame-rate line: what is in place, and what of ours read or
/// wrote it on the CPU per frame.
pub(crate) fn log(frames: f64) {
    if !on() {
        return;
    }
    let s: Vec<u64> = STATS.iter().map(|s| s.load(Ordering::Relaxed)).collect();
    let per: Vec<f64> = STATS[9..].iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let (alive, alive_bytes) = {
        let regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
        (regions.len(), regions.keys().map(|(start, end)| end - start).sum::<u64>())
    };
    let not_one: Vec<String> = ["none", "holes", "scattered", "run"]
        .iter()
        .enumerate()
        .map(|(i, k)| format!("{k} {} ({} MB)", NOT_ONE[i * 2].load(Ordering::Relaxed), NOT_ONE[i * 2 + 1].load(Ordering::Relaxed) >> 20))
        .collect();
    tracing::info!(alive, alive_mb = alive_bytes >> 20, region_mb = region_cell().map_or(0, |c| c >> 20), not_one_stretch = not_one.join(", "),
        "renderer port 1 (VICTORY_PORT_CONSTANTS=1): {} regions of the title's graphics memory in place ({} MB), {} title buffers and windows placed in them \
         (no host copy, nothing sent up or fetched back for them); per frame on the CPU: {:.0} fills read out of them ({:.1} KB), {:.1} buffer copies \
         touching them ({:.1} KB); since the start refused: {} not one stretch of a section, {} not committed, {} by the host, {} no buffer; {} regions \
         forgotten (other pages mapped there), {} of their views unmapped, {} waiting for their buffers",
        s[0],
        s[1] >> 20,
        s[2],
        per[0],
        per[1] / 1024.0,
        per[2],
        per[3] / 1024.0,
        s[3],
        s[4],
        s[5],
        s[6],
        s[7],
        UNMAPPED.load(Ordering::Relaxed),
        RETIRED.lock().unwrap_or_else(|e| e.into_inner()).len(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the title's 32-bit memory is asked for.
    #[test]
    fn only_memory_below_4_gib_is_wanted_with_the_switch() {
        // The switch is read once from the environment; tests do not set
        // it, so nothing is wanted.
        if !on() {
            assert!(!wanted(0x3431_0000, 0x1000));
        }
        let low = |at: u64, len: u64| at.checked_add(len).is_some_and(|end| end <= LOW && len > 0);
        assert!(low(0x34e1_0000, 0xae0_0000));
        assert!(!low(0xffff_0000, 0x2_0000));
        assert!(!low(0xe_1c80_0000, 0x1000));
        assert!(!low(u64::MAX, 2));
    }

    /// A stretch of a reserved section, mapped as `xmem` maps physical
    /// pages (views of consecutive pages in turn, committed), is opened
    /// through a view of ours: the card reads the bytes the title's views
    /// show, at the buffer's offset, and its writes show in them; a second
    /// buffer in the stretch is placed in the same region.
    #[test]
    fn warp_a_stretch_of_a_reserved_section_is_used_in_place_through_a_view_of_ours() {
        let _turn = crate::indirect::tests::warp_turn();
        let Some(device) = crate::inplace::tests::warp() else { return };
        if windows::core::Interface::cast::<ID3D12Device13>(&device).is_err() {
            return;
        }
        const K: usize = 64 << 10;
        // SAFETY (the whole test): the section, placeholder and views made
        // here.
        unsafe {
            let process = windows_sys::Win32::System::Threading::GetCurrentProcess();
            let section = mem::CreateFileMappingW(
                windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
                std::ptr::null(),
                mem::PAGE_READWRITE | mem::SEC_RESERVE,
                0,
                8 * K as u32,
                std::ptr::null(),
            );
            assert!(!section.is_null());
            let hole = mem::VirtualAlloc2(process, std::ptr::null(), 8 * K, mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER, mem::PAGE_NOACCESS, std::ptr::null_mut(), 0)
                .cast::<u8>();
            assert!(!hole.is_null());
            // Two views, pages 0..3 and 3..8 of the section, in turn.
            mem::VirtualFree(hole.cast(), 3 * K, mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER);
            let mut views = Vec::new();
            for (page, n) in [(0usize, 3usize), (3, 5)] {
                let view = mem::MapViewOfFile3(section, process, hole.add(page * K).cast(), (page * K) as u64, n * K, mem::MEM_REPLACE_PLACEHOLDER, mem::PAGE_READWRITE, std::ptr::null_mut(), 0);
                assert!(!view.Value.is_null(), "{}", std::io::Error::last_os_error());
                assert!(!mem::VirtualAlloc(view.Value, n * K, mem::MEM_COMMIT, mem::PAGE_READWRITE).is_null());
                crate::inplace::title_memory_view(view.Value as usize, n * K, section as usize, (page * K) as u64);
                views.push(view);
            }
            let base = hole as u64;
            let (start, len) = (base + K as u64 + 0x40, 5 * K as u64);
            let placed = place_in(&device, start, len).unwrap_or_else(|e| panic!("not placed: {e:?}"));
            assert_eq!(placed.bias, 0x40);
            let mut rig = crate::inplace::Rig::new(&device).unwrap();
            for (i, b) in std::slice::from_raw_parts_mut(start as *mut u8, len as usize).iter_mut().enumerate() {
                *b = (i * 7 + 3) as u8;
            }
            let got = rig.fetch(&placed.buffer, placed.bias, len as usize).unwrap();
            assert!(got == std::slice::from_raw_parts(start as *const u8, len as usize), "the card reads the title's bytes, across both views");
            rig.store(&placed.buffer, placed.bias + 3 * K as u64, &[0x5a; 256]).unwrap();
            assert!(std::slice::from_raw_parts((start + 3 * K as u64) as *const u8, 256).iter().all(|&b| b == 0x5a), "the card's write shows in the title's view");
            // Another buffer in the same stretch: the same region.
            let regions = REGIONS.lock().unwrap().len();
            let second = place_in(&device, base + 6 * K as u64, 100).unwrap_or_else(|e| panic!("not placed: {e:?}"));
            assert_eq!(REGIONS.lock().unwrap().len(), regions, "one region for the stretch");
            assert_eq!(second.bias, 0);
            // The title's views may change under the heap.
            let unmapped = UNMAPPED.load(Ordering::Relaxed);
            forget(base as usize, 8 * K);
            assert!(UNMAPPED.load(Ordering::Relaxed) == unmapped, "our view stays while buffers are placed in its heap");
            drop((placed, second));
            sweep();
            assert!(UNMAPPED.load(Ordering::Relaxed) > unmapped, "our view is unmapped once its heap is empty");
            for view in views {
                assert!(mem::UnmapViewOfFile2(process, view, mem::MEM_PRESERVE_PLACEHOLDER) != 0, "the title's own view can be unmapped");
            }
            crate::inplace::views_gone(base as usize, 8 * K);
            mem::VirtualFree(hole.cast(), 0, mem::MEM_RELEASE);
            mem::VirtualFree(hole.add(3 * K).cast(), 0, mem::MEM_RELEASE);
            windows_sys::Win32::Foundation::CloseHandle(section);
        }
    }
}
