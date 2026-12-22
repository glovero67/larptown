# larptown launcher: game folder, console, resolution, quality, display. Remembers the last choice (larptown-launcher.json beside it).
# Starts run-perf.ps1, which sets the performance switches. Runs in Windows PowerShell 5.1.
param([string]$Picture = '')
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
[Windows.Forms.Application]::EnableVisualStyles()
$exeName = 'game_scarlett_master.exe'
$cfg = Join-Path $PSScriptRoot 'larptown-launcher.json'; $ini = Join-Path $PSScriptRoot 'larptown.ini'
$last = $null; if (Test-Path $cfg) { try { $last = Get-Content $cfg -Raw | ConvertFrom-Json } catch { $last = $null } }
function Get-Last($name, $default) { if ($last -and $null -ne $last.$name) { $last.$name } else { $default } }
function Get-Colour($hex) { [Drawing.ColorTranslator]::FromHtml($hex) }
$Bg = Get-Colour '#0c0b0a'; $CardBg = Get-Colour '#141210'; $Surf = Get-Colour '#1c1917'; $Hover = Get-Colour '#26221f'; $Border = Get-Colour '#2a2522'
$Fg = Get-Colour '#f5f2ee'; $Muted = Get-Colour '#a89f96'; $Subtle = Get-Colour '#8a8078'; $Accent = Get-Colour '#f97316'; $AccentFg = Get-Colour '#140900'
$OkCol = Get-Colour '#4ade80'; $Warn = Get-Colour '#fbbf24'; $Danger = Get-Colour '#f87171'

# The card's memory (the 64-bit figure of the display class key) picks the first console choice: under 15 GB = Series S.
$card = 'Graphics card'; $cardGb = 0
foreach ($k in Get-ChildItem 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}' -ErrorAction SilentlyContinue) {
    $p = Get-ItemProperty $k.PSPath -ErrorAction SilentlyContinue; $b = $p.'HardwareInformation.qwMemorySize'
    if ($b -and ([double]$b / 1GB) -gt $cardGb) { $cardGb = [math]::Round([double]$b / 1GB); $card = $p.DriverDesc }
}
$small = $cardGb -gt 0 -and $cardGb -lt 15

$f = New-Object Windows.Forms.Form -Property @{ Text = 'larptown'; ClientSize = '440,628'; StartPosition = 'CenterScreen'; FormBorderStyle = 'FixedSingle'; MaximizeBox = $false; BackColor = $Bg; ForeColor = $Fg; Font = (New-Object Drawing.Font('Segoe UI', 10)) }
$title = New-Object Windows.Forms.Label -Property @{ Text = 'larptown'; Font = (New-Object Drawing.Font('Segoe UI Semibold', 24)); Location = '18,12'; AutoSize = $true }
$sub = New-Object Windows.Forms.Label -Property @{ Text = $(if ($cardGb) { "$card, $cardGb GB" } else { $card }); ForeColor = $Subtle; Location = '24,60'; AutoSize = $true }
$bar = New-Object Windows.Forms.Panel -Property @{ Location = '22,90'; Size = '396,3'; BackColor = $Accent }
$panel = New-Object Windows.Forms.Panel -Property @{ Location = '22,108'; Size = '396,310'; BackColor = $CardBg }
$f.Controls.AddRange(@($title, $sub, $bar, $panel))
$script:y = 16
function Add-Choice($label, $items, $sel) {
    $l = New-Object Windows.Forms.Label -Property @{ Text = $label; Location = "16,$($script:y + 4)"; AutoSize = $true; ForeColor = $Muted }
    $c = New-Object Windows.Forms.ComboBox -Property @{ Location = "130,$script:y"; Width = 250; DropDownStyle = 'DropDownList'; FlatStyle = 'Flat'; BackColor = $Surf; ForeColor = $Fg }
    $c.Items.AddRange($items); $c.SelectedIndex = [Math]::Max(0, [Math]::Min([int]$sel, $items.Count - 1))
    $panel.Controls.AddRange(@($l, $c)); $script:y += 38; $c
}
function Add-Check($text, $on) {
    $c = New-Object Windows.Forms.CheckBox -Property @{ Text = $text; Location = "16,$script:y"; AutoSize = $true; Checked = [bool]$on; ForeColor = $Fg }
    $panel.Controls.Add($c); $script:y += 30; $c
}
function Add-Button($text, $at, $size) {
    $b = New-Object Windows.Forms.Button -Property @{ Text = $text; Location = $at; Size = $size; FlatStyle = 'Flat'; BackColor = $Surf; ForeColor = $Fg }
    $b.FlatAppearance.BorderColor = $Border; $b.FlatAppearance.MouseOverBackColor = $Hover; $f.Controls.Add($b); $b
}
$cons = Add-Choice 'Console' @('Series X (16 GB cards)', 'Series S (8 to 12 GB cards)') (Get-Last 'Console' ([int]$small))
$res  = Add-Choice 'Resolution' @('4K (3840x2160)', '1440p (2560x1440)', '1080p (1920x1080)') (Get-Last 'Resolution' 0)
$qual = Add-Choice 'Render scale' @('Performance (0.5)', 'Balanced (0.58)', 'Quality (0.667)', 'Ultra quality (0.77)', 'Native (1.0)') (Get-Last 'Quality' $(if ($small) { 3 } else { 0 }))
$disp = Add-Choice 'Display' @('Fullscreen', 'Windowed') (Get-Last 'Display' 0)
$mem  = Add-Choice 'Memory limit' @('Automatic', '14 GB', '12 GB', '10 GB', '8 GB') (Get-Last 'Memory' 0)
$script:y += 4
$intro = Add-Check 'Skip the intro movie' (Get-Last 'SkipIntro' $true)
$perf  = Add-Check 'Performance panel (F9 in the game)' (Get-Last 'Perf' $false)
$note = New-Object Windows.Forms.Label -Property @{ Location = "16,$($script:y + 2)"; Size = '372,20'; ForeColor = $Subtle; Font = (New-Object Drawing.Font('Segoe UI', 8.5)) }
$panel.Controls.Add($note)
function Update-Note {
    $s = $cons.SelectedIndex -eq 1; $res.Enabled = -not $s
    $note.Text = if ($s) { 'Series S is 1080p: 0.77 or 0.667 suit it, 0.5 is blurry.' } else { 'Lower the resolution or the render scale for more speed.' }
}
$cons.Add_SelectedIndexChanged({ Update-Note }); Update-Note

$folderB = Add-Button 'Game folder...' '22,432' '128,34'
$fsrB    = Add-Button 'Get FSR' '156,432' '128,34'
$stop    = Add-Button 'Close game' '290,432' '128,34'
$play = New-Object Windows.Forms.Button -Property @{ Text = 'PLAY'; Location = '22,480'; Size = '396,56'; FlatStyle = 'Flat'; BackColor = $Accent; ForeColor = $AccentFg; Font = (New-Object Drawing.Font('Segoe UI Semibold', 16)) }
$play.FlatAppearance.BorderSize = 0; $f.Controls.Add($play); $f.AcceptButton = $play
$status = New-Object Windows.Forms.Label -Property @{ Location = '22,548'; Size = '396,68'; ForeColor = $Muted }
$f.Controls.Add($status)

function Get-GameFolder {
    if (Test-Path $ini) { $l = Get-Content $ini -Encoding UTF8 | Where-Object { $_ -match '^\s*game\s*=' } | Select-Object -First 1
        if ($l) { $d = ($l -replace '^\s*game\s*=\s*', '').Trim().Trim('"'); if ($d -and (Test-Path -LiteralPath (Join-Path $d $exeName))) { return $d } } }
    return ''
}
function Test-Fsr { Test-Path (Join-Path $PSScriptRoot 'fsr\amd_fidelityfx_loader_dx12.dll') }
function Select-GameFolder {
    $d = New-Object Windows.Forms.FolderBrowserDialog -Property @{ Description = "Select the folder that holds $exeName"; ShowNewFolderButton = $false }
    if ($d.ShowDialog($f) -ne 'OK') { return }
    if (-not (Test-Path -LiteralPath (Join-Path $d.SelectedPath $exeName))) { [void][Windows.Forms.MessageBox]::Show("$exeName is not in that folder.", 'larptown', 'OK', 'Warning'); return }
    Set-Content -LiteralPath $ini -Value "game=$($d.SelectedPath)" -Encoding UTF8; Update-State
}
$script:startedAt = [datetime]::MinValue; $script:runner = $null
function Get-Game { Get-Process larp -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq (Join-Path $PSScriptRoot 'larp.exe') } }
function Update-State {
    $game = @(Get-Game); $have = Get-GameFolder; $fsrB.Text = if (Test-Fsr) { 'FSR is ready' } else { 'Get FSR' }; $fsrB.Enabled = -not (Test-Fsr)
    $stop.Enabled = $game.Count -gt 0; $play.Enabled = $game.Count -eq 0
    if ($game.Count) { $status.ForeColor = $Muted; $status.Text = 'The game is running. The first start builds shaders: the window title counts to 100 %, and input waits until then.' }
    elseif (((Get-Date) - $script:startedAt).TotalSeconds -lt 20 -and -not ($script:runner -and $script:runner.HasExited)) { $status.ForeColor = $Warn; $status.Text = 'Starting...'; $play.Enabled = $false }
    elseif ($script:runner -and $script:runner.HasExited -and $script:runner.ExitCode -ne 0) { $status.ForeColor = $Danger; $status.Text = "The game stopped with code $($script:runner.ExitCode). The end of larptown.log beside this program says why." }
    elseif (-not $have) { $status.ForeColor = $Warn; $status.Text = 'First choose the game folder.' }
    elseif (-not (Test-Fsr) -and $cons.SelectedIndex -eq 0) { $status.ForeColor = $Warn; $status.Text = 'FSR is missing: press Get FSR once for the best picture.' }
    else { $status.ForeColor = $OkCol; $status.Text = 'Ready.' }
    $play.BackColor = if ($play.Enabled) { $Accent } else { $Hover }
}
$folderB.Add_Click({ Select-GameFolder })
$fsrB.Add_Click({ Start-Process powershell.exe -ArgumentList '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$(Join-Path $PSScriptRoot 'get-fsr.ps1')`"" -Wait; Update-State })
$play.Add_Click({
    if (-not (Get-GameFolder)) { Select-GameFolder; if (-not (Get-GameFolder)) { return } }
    [pscustomobject]@{ Console = $cons.SelectedIndex; Resolution = $res.SelectedIndex; Quality = $qual.SelectedIndex; Display = $disp.SelectedIndex; Memory = $mem.SelectedIndex; SkipIntro = $intro.Checked; Perf = $perf.Checked } | ConvertTo-Json | Set-Content -LiteralPath $cfg -Encoding UTF8
    $a = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$(Join-Path $PSScriptRoot 'run-perf.ps1')`"",
        '-Console', @('series-x', 'series-s')[$cons.SelectedIndex], '-Scale', @('0.5', '0.58', '0.667', '0.77', '1.0')[$qual.SelectedIndex],
        '-Display', @('borderless', 'windowed')[$disp.SelectedIndex], '-LogFile', "`"$(Join-Path $PSScriptRoot 'larptown.log')`"")
    if ($cons.SelectedIndex -eq 0) { $a += @('-Resolution', @('3840x2160', '2560x1440', '1920x1080')[$res.SelectedIndex]) }
    # Series X on a card under 15 GB: the documented texture budget for 12 GB cards. Series S keeps its own.
    if ($cons.SelectedIndex -eq 0 -and $small) { $a += @('-StreamBudget', '3000') }
    if ($mem.SelectedIndex -gt 0) { $a += @('-CardBudget', @('0', '14336', '12288', '10240', '8192')[$mem.SelectedIndex]) }
    if ($intro.Checked) { $a += '-SkipIntro' }; if ($perf.Checked) { $a += '-Perf' }
    $script:startedAt = Get-Date; $script:runner = Start-Process powershell.exe -ArgumentList $a -WindowStyle Hidden -PassThru; $null = $script:runner.Handle; Update-State
})
$stop.Add_Click({
    if ([Windows.Forms.MessageBox]::Show('Close the game? Progress since the last save is lost.', 'larptown', 'YesNo', 'Warning') -eq 'Yes') {
        Get-Game | ForEach-Object { $null = $_.CloseMainWindow(); if (-not $_.WaitForExit(15000)) { Stop-Process -Id $_.Id -Force } }; $script:runner = $null; Update-State }
})
Update-State
if ($Picture) { $f.CreateControl(); $null = $f.Handle; $bmp = New-Object Drawing.Bitmap $f.Width, $f.Height; $f.DrawToBitmap($bmp, (New-Object Drawing.Rectangle 0, 0, $f.Width, $f.Height)); $bmp.Save($Picture); return }
$timer = New-Object Windows.Forms.Timer -Property @{ Interval = 2000 }; $timer.Add_Tick({ Update-State }); $timer.Start()
[void]$f.ShowDialog()