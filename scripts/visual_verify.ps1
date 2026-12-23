<#
.SYNOPSIS
    Capture a PNG screenshot of Kestrel in demo mode (KESTREL_DEMO=1) on Windows.
.EXAMPLE
    .\scripts\visual_verify.ps1 -OutPath target\kestrel_demo.png -WaitSeconds 5
#>
param(
    [string]$OutPath = "",
    [int]$WaitSeconds = 5,
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
$RootDir = Split-Path -Parent $PSScriptRoot
if (-not $OutPath) {
    $OutPath = Join-Path $RootDir "target\kestrel_demo.png"
}
$BinPath = Join-Path $RootDir "target\debug\kestrel.exe"

if (-not $SkipBuild -or -not (Test-Path $BinPath)) {
    Push-Location $RootDir
    try {
        cargo build -p kestrel
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    } finally {
        Pop-Location
    }
}

$OutDir = Split-Path -Parent $OutPath
if ($OutDir -and -not (Test-Path $OutDir)) {
    New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
}

Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;

public static class KestrelWinCapture {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }

    [DllImport("user32.dll")]
    public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);

    [DllImport("user32.dll")]
    public static extern bool PrintWindow(IntPtr hwnd, IntPtr hdcBlt, uint nFlags);
}
"@

$prevDemo = $env:KESTREL_DEMO
$env:KESTREL_DEMO = "1"
$proc = Start-Process -FilePath $BinPath -WorkingDirectory $RootDir -PassThru
try {
    $deadline = (Get-Date).AddSeconds([Math]::Max($WaitSeconds, 3) + 10)
    while ($proc.MainWindowHandle -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 200
        $proc.Refresh()
    }
    if ($proc.MainWindowHandle -eq [IntPtr]::Zero) {
        throw "Kestrel window handle did not appear in time."
    }

    Start-Sleep -Seconds $WaitSeconds

    $rect = New-Object KestrelWinCapture+RECT
    [void][KestrelWinCapture]::GetWindowRect($proc.MainWindowHandle, [ref]$rect)
    $width = [Math]::Max(1, $rect.Right - $rect.Left)
    $height = [Math]::Max(1, $rect.Bottom - $rect.Top)

    $bmp = New-Object System.Drawing.Bitmap($width, $height)
    try {
        $gfx = [System.Drawing.Graphics]::FromImage($bmp)
        try {
            $hdc = $gfx.GetHdc()
            try {
                # PW_RENDERFULLCONTENT = 0x2 for hardware-accelerated GPUI windows
                [void][KestrelWinCapture]::PrintWindow($proc.MainWindowHandle, $hdc, 2)
            } finally {
                $gfx.ReleaseHdc($hdc)
            }
        } finally {
            $gfx.Dispose()
        }
        $bmp.Save($OutPath, [System.Drawing.Imaging.ImageFormat]::Png)
    } finally {
        $bmp.Dispose()
    }

    Write-Host "Saved screenshot: $OutPath"
} finally {
    if (-not $proc.HasExited) {
        Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    }
    $env:KESTREL_DEMO = $prevDemo
}
