# Starts the title with the settings this fork is played with (README.md, "How to run it").
#   scripts\play.ps1 -Exe <path of your own copy's executable>
# -Safe         without the newer, faster ways (the first thing to try when something is wrong)
# -RayTracing   the title's own ray-traced indirect light: lit interiors, about a third slower
# -Build        target\diag (the default, the build all measurements are of) or target\release
# -More         other settings: -More @{VICTORY_PANEL='1'}
# -Console      series-x (the default) or series-s: the console model the title sees (less memory, lower resolution;
#               the title's own upscaler on both, not FidelityFX: smooth hair)
# -LowMemory    the card reads the game's memory where it is instead of from copies: about 1 GB less RAM, for PCs whose
#               graphics share their memory (integrated). On a card of its own it reads over PCIe: no slower on Windows
#               with a 7900 XTX, 2.5 times slower on Linux/Proton (RADV) with one.
# -Fast         with -LowMemory on Series X: a 1080p output rendered at 1440x810 and a 1536 MiB streaming pool. Fewer
#               long frames and less memory, a softer picture (small logos a little blurred).
# Run it from a normal window, not as administrator: the driver then keeps its shader cache elsewhere.
param(
    [Parameter(Mandatory)][string]$Exe,
    [switch]$Safe,
    [switch]$RayTracing,
    [ValidateSet('diag', 'release')][string]$Build = 'diag',
    [hashtable]$More = @{},
    [ValidateSet('series-x', 'series-s')][string]$Console = 'series-x',
    [switch]$LowMemory,
    [switch]$Fast
)
$settings = @{
    VICTORY_TEXTURE_NO_WAIT = '1'; VICTORY_RELAY = '2'; VICTORY_WIDE_BACK = '1'; VICTORY_CARD_REHASH_RUNS = '1'
    VICTORY_JOIN_COPIES = '1'; VICTORY_INDIRECT_WINDOW = '1'; VICTORY_RELAY_COPY = '1'; VICTORY_CARD_STEPS = '2'
    VICTORY_INDIRECT_BATCH = '2'; VICTORY_MAP_THREADS = '1'; VICTORY_TITLE_PRIORITIES = '0'; VICTORY_CARD_AWAKE = '1'
    VICTORY_SHOW_AFTER = '1'; VICTORY_AMBIENT = '0.8'; VICTORY_D3D12_DRED = 'light'
    # Guarded textures hashed at every check, not every eighth frame: the floral shirt at the boat came out as neon 4x4
    # blocks or another print in 13 of 20 runs; with this, the right print in 4 of 4 (Series S, -LowMemory, runs
    # guard0a-d), at ~1.2 fps (22.0 against 23.2 fps, median frame +1.5 ms, measured 10-180 s after the load) and the
    # same RAM. Hashing the guarded ones by frames passed instead of every eighth frame by address did not help (turn1).
    VICTORY_TEXTURE_GUARD = '0'
}
if ($Safe) {
    $settings.VICTORY_UNDER_WIDE = '0'; $settings.VICTORY_LAND_ECHO = '0'
} else {
    $settings.VICTORY_THIN = '1'; $settings.VICTORY_JOIN_PARTS = '8'; $settings.VICTORY_UPLOAD_AHEAD = '1'
}
if ($LowMemory) {
    # Buffers and windows the GPU reads where the game has them, windows cut on 64 KiB so that they fall between the
    # game's unmapped pages, also in its private memory, and memory let go under pressure. Windows, 7900 XTX, Series X,
    # at the boat (run xtx-newdefaults): copies of game memory 2.0 GB, were 3.3; RAM 19.4 GB, was 20.4; 50-51 ms a frame.
    # Linux/Proton (RADV), 7900 XTX: 132.7 ms a frame, was 52.0 (PR #206).
    $settings.VICTORY_PORT_ALL = '1'; $settings.VICTORY_WINDOW_KB = '64'; $settings.VICTORY_INPLACE = '1'; $settings.VICTORY_RESIDENCY = '1'
    # Texture blocks of 16 MiB, 4 made ahead, and windows asked for without a length cut on 64 KiB too; with the residency
    # switch the pool's emptiest blocks are drained and the textures slots hold moved out on the card (pool.rs `drain`),
    # and staging blocks are 16 MiB. Series S at the boat: RAM 15.5-15.8 GB + card 7.7 GB = 23.1-23.5 GB, 39-40 ms a
    # frame (runs shirt-l, shirt-m; was 16.2 + 11.7 = 27.9 GB, 41.3 ms without these, run shirt-a). Series X: 27.0-27.6
    # GB, at the edge of a 32 GB PC (runs x-final2, x-final3).
    $settings.VICTORY_TEXTURE_BLOCK_MB = '16'; $settings.VICTORY_RIPE_BLOCKS = '4'; $settings.VICTORY_WINDOW_TAILS = '1'
    # Root views' windows end where the title's mapped pages end, not at their 4 MiB cell's end. Series S at the boat,
    # 230-320 s: windows ~0.9 GB, were ~1.6; 41.8-45.4 ms a frame, p99 122-171 ms (were 48.8-49.0, 197-216; runs stail1,
    # stail2 against sbase1, sbase2). Peak RAM within the runs' spread (a scene change at ~180 s sets it either way).
    $settings.VICTORY_TAIL_TO_MAPPED = '1'
    # Copies of title buffers sized to 4 KiB, not 64: 2,800 title buffers under 16 KiB took 175 MB at 64 KiB each.
    # Series X at the boat: those copies 737 MB resident against 914, no buffer view refused, same fps (run xtight1
    # against xwin1).
    $settings.VICTORY_TIGHT_COPIES = '1'
    # A copy's first take of title pages the title never wrote (write-watched, nothing in the journal) reads nothing:
    # reading made each a resident zero page. Series X at the boat: the title's memory 1.50-1.58 GB resident against
    # 1.80-1.81, its render target pool 470 MiB against 662 (runs xrt5, xsk1 against xrt4, xsk0); fps the same
    # (18.9 against 19.7 aligned, within the spread), the shirt right.
    $settings.VICTORY_SKIP_UNWRITTEN = '1'
    # Idle host copies of textures go after 30 s on any card, as they already do where the card's memory is the PC's
    # (else the card keeps them 10 minutes). Series X at the boat, 7900 XTX: card 7.2 GB against 10.0, RAM the same,
    # 20.0 fps against 18.9 aligned (run xidle30 against xsk1); 10 s saved no more (xheap1, xrtcov1) and had the
    # shirt wrong in 2 of 4 runs, 30 s right.
    $settings.VICTORY_TEXTURE_IDLE_S = '30'
    # Shader containers and translations in a temporary file, read back on first use and when a pipeline is made:
    # 189 + 204 MB less (Series S, runs sspill1, sdxil1; all 3,299 used shaders translated as before).
    $settings.VICTORY_SPILL_SHADERS = '1'
    # Device-removed data with the faulting address only, no breadcrumbs: 0.2-0.3 GB less RAM (Series X, run xb4).
    $settings.VICTORY_D3D12_DRED = 'faults'
}
if ($Console -eq 'series-s') {
    # The title's own upscaler, as on Series X, not FidelityFX: with FidelityFX hair and beards come out speckled
    # (bright dots through them and along their edges), with its own they are smooth. Same render size (2/3), 24.7
    # fps against 19.7-20.5, RAM within the runs' spread (desktop, -LowMemory: run hair-up6 against svideo1, shair1).
    # -More @{VICTORY_UPSCALER='7'} for FidelityFX.
    $settings.VICTORY_UPSCALER = '6'
    if ($LowMemory) {
        # The title's texture streaming pool at 2560 MiB, not 3977: close-up textures look the same. At the boat,
        # back to back: RAM taken 9.8 GB against 11.3, 22.6 fps against 21.0, longest frame 457 ms against 770 (runs
        # spool25c, spool0b); 9.3 against 12.4-13.9 GB in an earlier pair (spool25 against neon1, plazy0).
        $settings.VICTORY_SERIES_S_STREAM_MB = '2560'
    }
} elseif ($LowMemory) {
    # Series X: a 2560x1440 output (the title's mode nearest the laptop's 2800x1800 screen; sizes not in its list
    # break, runs xnat1, xnat2) rendered at 1920x1080, not 4K rendered at 2560x1440. At the boat, desktop: RAM
    # 17.3-17.9 GB against 18.4, card 7.3-7.7 GB against 8.2-8.5, 19.2 fps against 16.6 (run xq1440 against xbase1,
    # measured 10-180 s after the load); 1080p output at 1080p was the same within the spread (xlap1, xout1). The
    # streaming pool at 2560 MiB, as on Series S, not 6236: the title fills its pool whatever the size (resident at the
    # boat 5217 MiB at 6236, 3313 at 4096, 1843 at 2560; the pool is a mapped section, so private bytes do not show
    # it). 2560 against 4096: 12.7 GB resident against 15.4, 7.3-8.2 GB of RAM free against 5.1-5.7, close-ups the
    # same, 19.5 fps against 17.4 (runs xmap2, xmap1). -More @{VICTORY_OUTPUT='1920x1080'; VICTORY_RENDER_SCALE='1.0'}
    # for 1080p.
    $settings.VICTORY_OUTPUT = '2560x1440'; $settings.VICTORY_RENDER_SCALE = '0.75'; $settings.VICTORY_SERIES_X_STREAM_MB = '2560'
    if ($Fast) {
        # The smaller pool takes the long frames out of the streaming after the load. Desktop, 7900 XTX, at the boat,
        # measured 10-180 s after the load: 25.1-25.5 fps, 24-119 frames over 100 ms, RAM + card 19.0-19.4 GB, the
        # shirt right (runs xres2, xres3) against 21.1 fps, 239, 20.6 GB (xfinal1). From 100 s on, gameplay on the boat
        # stays at 19-21 fps either way: that part is CPU-bound.
        $settings.VICTORY_OUTPUT = '1920x1080'; $settings.VICTORY_SERIES_X_STREAM_MB = '1536'
    }
}
if ($RayTracing) { $settings.VICTORY_BVH_BUILDER = '1' }
foreach ($k in $More.Keys) { $settings[$k] = $More[$k] }

$victory = Join-Path $PSScriptRoot "..\target\$Build\victory.exe"
if (-not (Test-Path $victory)) { Write-Host "No $victory. Build it first (README.md)."; exit 1 }
if (-not (Test-Path $Exe)) { Write-Host "No $Exe."; exit 1 }
# (Other settings left over in this window go; where your files are stays.)
$paths = 'VICTORY_CONFIG', 'VICTORY_GAME_DIR', 'VICTORY_CACHE_DIR', 'VICTORY_DATA_DIR'
$inherited = @(Get-ChildItem Env:VICTORY_* | Where-Object { $_.Name -notin $paths })
foreach ($entry in $inherited) { Remove-Item "Env:$($entry.Name)" }
foreach ($k in $settings.Keys) { Set-Item "Env:$k" $settings[$k] }
$discarded = $inherited | Where-Object {
    $_.Name -notin $More.Keys -and -not $_.Value.Equals([Environment]::GetEnvironmentVariable($_.Name))
} | Sort-Object Name
if ($discarded) {
    Write-Host "Discarded inherited values for $($discarded.Name -join ', '). Use -More to pass them explicitly."
}
$Exe = (Resolve-Path $Exe).Path
Push-Location (Join-Path $PSScriptRoot '..')   # victory.toml is looked for here
try { & $victory run $Exe --execute --console $Console } finally { Pop-Location }
