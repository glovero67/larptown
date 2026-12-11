# Fetches AMD's FidelityFX (FSR) runtime into .\fsr beside this script.
# The three files are AMD's signed binaries from the FidelityFX SDK repository
# (Kits/FidelityFX/signedbin at the commit of tag v2.4.0). They are not part
# of larptown and stay under AMD's licence:
#   https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/blob/v2.4.0/docs/license.md
# Each file is checked against the SHA-256 below before it is put in place.
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File get-fsr.ps1 [-Destination <folder>]
param(
    [string]$Destination = (Join-Path $PSScriptRoot 'fsr')
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$base = 'https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/7539ae8b6568ad29ed78a753404351daf3b5cca7/Kits/FidelityFX/signedbin'
$files = [ordered]@{
    'amd_fidelityfx_loader_dx12.dll'          = 'e2191d3c0828be45eb8affd4e3ec0378f2293adc345b772a7170edcf3b021ecb'
    'amd_fidelityfx_upscaler_dx12.dll'        = 'aad4fccccb29084a655f9a4f9f613bd22c8c03fb4a0f8840148cc6543b4ccace'
    'amd_fidelityfx_framegeneration_dx12.dll' = 'e6843252f58b0341a0d80f6a20bc0d840643ee95bc48c22cac08745344577bb6'
}

New-Item -ItemType Directory -Force -Path $Destination | Out-Null
foreach ($name in $files.Keys) {
    $target = Join-Path $Destination $name
    if ((Test-Path $target) -and (Get-FileHash $target -Algorithm SHA256).Hash -eq $files[$name]) {
        "$name is already there"
        continue
    }
    $part = "$target.part"
    "fetching $name"
    Invoke-WebRequest -Uri "$base/$name" -OutFile $part -UseBasicParsing
    $hash = (Get-FileHash $part -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($hash -ne $files[$name]) {
        Remove-Item $part -Force
        "$name has SHA-256 $hash, expected $($files[$name]); nothing was kept"
        exit 1
    }
    Move-Item $part $target -Force
}
"FSR runtime is in $Destination"
