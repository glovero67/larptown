# Starts larp with the larptown performance settings for AMD RDNA 2.
# Usage: .\run-perf.ps1 [-Game '<game folder>\game_scarlett_master.exe'] [-Larp '<folder>\larp.exe'] [-Scale 0.5] [-FsrPath '<fsr folder>']
# larp.exe: the one beside this script (release package), else ..\target\release\larp.exe (source tree).
# Without -Game the game folder is asked for once and kept in larptown.ini beside this script.
# Without -FsrPath an fsr\ folder beside this script is used when it holds FSR's loader.
# Every switch below is opt-in in the code; see docs/environment-variables.md for each one.
param(
    [string]$Game = '',
    [string]$Larp = '',
    [string]$Scale = '0.5',
    [string]$FsrPath = '',
    [string]$Console = 'series-x',
    [string]$Display = '',
    [string]$Resolution = '',
    [string]$LogFile = '',
    [int]$StreamBudget = 0,
    [int]$CardBudget = 0,
    [string]$DataDir = '',
    [string]$CacheDir = '',
    [switch]$SkipIntro,
    [switch]$Perf
)
if (-not $Larp) {
    $Larp = Join-Path $PSScriptRoot 'larp.exe'
    if (-not (Test-Path $Larp)) { $Larp = Join-Path $PSScriptRoot '..\target\release\larp.exe' }
}
if (-not (Test-Path $Larp)) { "larp.exe not found at $Larp (build with: cargo build --release -p larp)"; exit 1 }

if (-not $Game) {
    $exeName = 'game_scarlett_master.exe'
    $ini = Join-Path $PSScriptRoot 'larptown.ini'
    $folder = ''
    if (Test-Path $ini) {
        $line = Get-Content $ini -Encoding UTF8 | Where-Object { $_ -match '^\s*game\s*=' } | Select-Object -First 1
        if ($line) { $folder = ($line -replace '^\s*game\s*=\s*', '').Trim().Trim('"') }
    }
    if (-not $folder -or -not (Test-Path (Join-Path $folder $exeName))) {
        try {
            Add-Type -AssemblyName System.Windows.Forms
            $dialog = New-Object System.Windows.Forms.FolderBrowserDialog
            $dialog.Description = "Select the folder that holds $exeName"
            $dialog.ShowNewFolderButton = $false
            $folder = if ($dialog.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { $dialog.SelectedPath } else { '' }
        } catch {
            $folder = (Read-Host "Folder that holds $exeName").Trim().Trim('"')
        }
        if (-not $folder) { 'no game folder chosen'; exit 1 }
        if (-not (Test-Path (Join-Path $folder $exeName))) { "$exeName not found in $folder"; exit 1 }
        Set-Content -Path $ini -Value "game=$folder" -Encoding UTF8
    }
    $Game = Join-Path $folder $exeName
}
if (-not (Test-Path $Game)) { "game executable not found at $Game"; exit 1 }

if (-not $FsrPath) {
    $beside = Join-Path $PSScriptRoot 'fsr'
    if (Test-Path (Join-Path $beside 'amd_fidelityfx_loader_dx12.dll')) { $FsrPath = $beside }
}

# Start clean: no LARP_* left over from an earlier launch in this shell.
Get-ChildItem env: | Where-Object { $_.Name -like 'LARP_*' } | ForEach-Object { Remove-Item "env:$($_.Name)" }

$settings = [ordered]@{
    # Frame-rate cap the title aims for.
    LARP_FRAME_RATE        = '240'
    # FSR render scale (0.5 = performance, 1.0 = native).
    LARP_UPSCALER_SCALE    = $Scale
    # All shaders in 64-lane waves (measured faster on RDNA 2 at 0.5 and 1.0).
    LARP_HOST_WAVE         = '64'
    LARP_WAVE64_PROGRAMS   = '0903802745985664,0a5ecfee6b79e13b,12b0005a30bc18a9,136986812880cead,1aa247ed3653b616,1d44a723bdebbf27,240cb516c1af0bc3,2561af9577c47289,294e7cdd91ebd1f1,2cc4c197ee29e291,31d703207b51549a,40bc5fd052acfdf4,466ec41d3f9d24c0,55d2bce91ec9abcc,56f3bf2d9388e5a7,65de113e23fa4fdd,6f225b641c5b0708,804b342cb4b9d1e9,8dd8d739047fe557,a53a7977fe762268,a893b565f10994b2,ab5455fc6abb804f,abd7a22106898c66,b2711644ca5566cc,b4b0427232707598,b7953a05b189dfc1,bc76c37f9fa3672b,be14e72d86362031,c4183d3cbee28e8e,ce2378e5e8711aad,d3e5b737ea7cc150,d7db57731ada919b,e4a9f58e3acfcf7b,f8f712930c606707,191ecaed66eea3b1,eae3498e6553afa8'
    # Console legacy multiplies as plain IEEE products (upstream #5136).
    LARP_IEEE_MUL          = '1'
    # Draws whose pipeline is not built yet are skipped instead of stalling the frame (upstream #2673).
    LARP_ASYNC_PIPELINES   = '1'
    # Log lines are written by their own thread, not the presenting one (removes periodic hitches).
    LARP_LOG_ASYNC         = '1'
    # Title textures keep their shader-resource layout (upstream #5502, reworked).
    LARP_KEEP_SR_LAYOUT    = '1'
    # CPU-written heaps and buffer objects in CPU-mapped card memory.
    LARP_HEAP_DIRECT       = '1'
    LARP_OBJECT_DIRECT     = '1'
    # Loop-invariant hoisting for the heaviest compute program.
    LARP_HOIST_PROGRAMS    = '39f0e9aeb156a61c'
    # This compute shader runs faster translated than as its stock replacement on RDNA 2.
    LARP_NATIVE_SHADERS    = '191ecaed66eea3b1'
    # Lists go to the card from a thread of their own; hidden waits of a frame in order of length.
    LARP_SUBMIT_AHEAD      = '1'
    LARP_PHASE_ORDER       = 'longest'
    # Heaps made ahead and kept; 1 GB of the card left free; heaps not let go under a late read.
    LARP_HEAP_KEEP         = '1'
    LARP_CARD_SLACK_MB     = '1024'
    LARP_HEAP_HOLD         = '1'
    LARP_TEXHEAP_HOLD      = '1'
    # Less card memory.
    LARP_ALIAS_SHARE       = '1'
    LARP_PACK_COPIES       = '1'
    LARP_CARD_HEAP_MB      = '64'
    LARP_TEXHEAP_BLOCK_MB  = '32'
    # Fewer hitches while the world streams in.
    LARP_MAPPED_PLACED     = '1'
    LARP_TEX_AHEAD         = '1'
    LARP_UPLOAD_ARENA_AHEAD       = '1'
    LARP_TEXTURE_ALLOC_INFO_CACHE = '1'
    LARP_TEXHEAP_FAST_SEARCH      = '1'
    LARP_ASYNC_RESIDENT    = '1'
    LARP_DS_DIRECT_READ    = '1'
    LARP_MIP0_ONCE         = '1'
    LARP_TEXEV_FILTER      = '1'
    LARP_FEED_BACKOFF      = '1'
    # Guards.
    LARP_PAGER_SLOT_GUARD  = '1'
    LARP_DESCRIPTOR_PARK   = '1'
    LARP_RETIRE_RELEASED   = '1'
    LARP_HEAP_NONUNIFORM   = 'on'
    # Shader translation choices measured on RDNA 2.
    LARP_UMIN_SKIP         = '1'
    LARP_NATIVE_TL         = '1'
    LARP_F16_NATIVE_PROGRAMS = '71883e40620a567a,3d002bca51069e01,f753697c1c03772b,191ecaed66eea3b1,659fe9cae59dbd88,4a399c417a239bc8,59b1ba494f18c894,d9fcb8a4425fc59b'
}
# Shared card memory can leave wrong colours at water's edges; Series S mode has the room to do without it.
if ($Console -eq 'series-s') { $settings['LARP_ALIAS_SHARE'] = '0' }
if ($FsrPath) { $settings['LARP_FSR_PATH'] = $FsrPath }
# Saves and derived data: %LOCALAPPDATA%\larp unless a folder is given.
if ($DataDir) { $settings['LARP_DATA_DIR'] = $DataDir }
if ($CacheDir) { $settings['LARP_CACHE_DIR'] = $CacheDir }
if ($Display) { $settings['LARP_DISPLAY_MODE'] = $Display }
if ($Resolution) { $settings['LARP_RESOLUTION'] = $Resolution }
if ($SkipIntro) { $settings['LARP_SKIP_INTRO'] = '1' }
if ($Perf) { $settings['LARP_PERF_OVERLAY'] = '1' }
foreach ($k in $settings.Keys) { Set-Item "env:$k" $settings[$k]; "$k=$($settings[$k])" }

# Memory limits in MB (0 = automatic): streamed textures and geometry, and the card's memory as a whole.
$limits = @()
if ($StreamBudget -gt 0) { $limits += @('--stream-budget', "$StreamBudget") }
if ($CardBudget -gt 0) { $limits += @('--card-budget', "$CardBudget") }
if ($LogFile) {
    # Started by the launcher: the log goes to a file, and larp's exit code is passed on.
    $run = Start-Process -FilePath $Larp -ArgumentList (@('run', "`"$Game`"", '--execute', '--console', $Console) + $limits) -WorkingDirectory (Split-Path $Larp) -RedirectStandardError $LogFile -RedirectStandardOutput "$LogFile.out" -PassThru
    $null = $run.Handle; $run.WaitForExit(); exit $run.ExitCode
}
& $Larp run $Game --execute --console $Console @limits
exit $LASTEXITCODE
