# Renders assets/icon.svg into the app's icon files with Microsoft Edge (installed with Windows):
#   icon.ico     all sizes Windows asks for (16-256 px), for the exe, the installer and shortcuts
#   icon-32.png  tray icon
#   icon-64.png  window icon
# Run it after changing icon.svg: powershell -ExecutionPolicy Bypass -File assets\build-icon.ps1

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing

$assets = $PSScriptRoot
$edge = @(
    "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe",
    "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe"
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $edge) { throw 'Microsoft Edge not found' }

$sizes = 16, 20, 24, 32, 40, 48, 64, 256
$gap = 8
$work = Join-Path ([IO.Path]::GetTempPath()) ("sp-icon-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory $work | Out-Null
try {
    Copy-Item (Join-Path $assets 'icon.svg') $work

    # One page with the icon at every size side by side: the browser draws each size from the
    # vector shapes, which is sharper at 16 px than shrinking a large picture.
    $x = 0
    $images = foreach ($size in $sizes) {
        "<img src='icon.svg' style='position:absolute;top:0;left:${x}px;width:${size}px;height:${size}px'>"
        $x += $size + $gap
    }
    $page = "<!doctype html><html><body style='margin:0;background:transparent'>$($images -join '')</body></html>"
    Set-Content -Path (Join-Path $work 'page.html') -Value $page -Encoding UTF8

    $shot = Join-Path $work 'shot.png'
    $url = 'file:///' + ((Join-Path $work 'page.html') -replace '\\', '/')
    & $edge --headless=new --disable-gpu --hide-scrollbars --force-device-scale-factor=1 `
        --default-background-color=00000000 "--user-data-dir=$work\edge-profile" `
        "--screenshot=$shot" "--window-size=$x,300" $url | Out-Null
    for ($i = 0; $i -lt 50 -and -not (Test-Path $shot); $i++) { Start-Sleep -Milliseconds 200 }
    if (-not (Test-Path $shot)) { throw 'Edge did not save the picture' }

    $sheet = [Drawing.Bitmap]::FromFile($shot)
    $entries = @()
    $x = 0
    foreach ($size in $sizes) {
        $bitmap = $sheet.Clone([Drawing.Rectangle]::new($x, 0, $size, $size), [Drawing.Imaging.PixelFormat]::Format32bppArgb)
        $x += $size + $gap
        $stream = New-Object IO.MemoryStream
        $bitmap.Save($stream, [Drawing.Imaging.ImageFormat]::Png)
        $png = $stream.ToArray()
        if ($size -eq 32 -or $size -eq 64) {
            [IO.File]::WriteAllBytes((Join-Path $assets "icon-$size.png"), $png)
        }
        if ($size -ge 256) {
            # Large sizes are stored as PNG inside the .ico.
            $data = $png
        } else {
            # Small sizes as a plain bitmap (bottom-up BGRA plus a 1-bit mask), which every
            # Windows component reads.
            $maskStride = [int][Math]::Floor(($size + 31) / 32) * 4
            $out = New-Object IO.MemoryStream
            $w = New-Object IO.BinaryWriter $out
            $w.Write([uint32]40); $w.Write([int32]$size); $w.Write([int32]($size * 2))
            $w.Write([uint16]1); $w.Write([uint16]32); $w.Write([uint32]0)
            $w.Write([uint32]($size * $size * 4 + $maskStride * $size))
            $w.Write([int32]0); $w.Write([int32]0); $w.Write([uint32]0); $w.Write([uint32]0)
            $mask = New-Object byte[] ($maskStride * $size)
            for ($row = $size - 1; $row -ge 0; $row--) {
                for ($col = 0; $col -lt $size; $col++) {
                    $c = $bitmap.GetPixel($col, $row)
                    $w.Write([byte]$c.B); $w.Write([byte]$c.G); $w.Write([byte]$c.R); $w.Write([byte]$c.A)
                    if ($c.A -eq 0) {
                        $index = ($size - 1 - $row) * $maskStride + [Math]::Floor($col / 8)
                        $mask[$index] = $mask[$index] -bor (0x80 -shr ($col % 8))
                    }
                }
            }
            $w.Write($mask)
            $w.Flush()
            $data = $out.ToArray()
        }
        $bitmap.Dispose()
        $entries += , @($size, $data)
    }
    $sheet.Dispose()

    $ico = New-Object IO.MemoryStream
    $w = New-Object IO.BinaryWriter $ico
    $w.Write([uint16]0); $w.Write([uint16]1); $w.Write([uint16]$entries.Count)
    $offset = 6 + 16 * $entries.Count
    foreach ($entry in $entries) {
        $size = $entry[0]; $data = $entry[1]
        $dim = if ($size -ge 256) { 0 } else { $size }
        $w.Write([byte]$dim); $w.Write([byte]$dim); $w.Write([byte]0); $w.Write([byte]0)
        $w.Write([uint16]1); $w.Write([uint16]32); $w.Write([uint32]$data.Length); $w.Write([uint32]$offset)
        $offset += $data.Length
    }
    foreach ($entry in $entries) { $w.Write([byte[]]$entry[1]) }
    $w.Flush()
    [IO.File]::WriteAllBytes((Join-Path $assets 'icon.ico'), $ico.ToArray())
    Write-Output "Wrote icon.ico ($($sizes -join ', ') px), icon-32.png and icon-64.png"
} finally {
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
