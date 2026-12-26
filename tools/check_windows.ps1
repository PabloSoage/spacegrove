# Checks the MFT reader against the folder walker on a throwaway folder and on real ones.
# Needs an administrator console; writes only inside a temporary folder.
#
#   pwsh tools/check_windows.ps1 target/release/spacegrove.exe
param([Parameter(Mandatory)][string]$Bin)
$ErrorActionPreference = 'Stop'
$bin = (Resolve-Path $Bin).Path
$work = Join-Path $env:TEMP "spacegrove-check-$PID"
$t = Join-Path $work 'tree'
$fails = 0

function Export-List($folder, $method) {
    $out = Join-Path $work "$method.csv"
    & $bin export $folder -o $out --method $method --sort path --utc 2>&1 | Select-Object -Last 1 | Out-Host
    if ($LASTEXITCODE) { throw "export --method $method failed" }
    # Not the header: it has the drive, whose free space changes. Not the space on disk either:
    # only the MFT knows about alternate streams, and the whole truth about CompactOS files.
    Get-Content $out | Select-Object -Skip 1 | ForEach-Object { $_ -replace '^("(?:[^"]|"")*",\d+),\d+', '$1' }
}

function Compare-Readers($name, $folder, $allowed) {
    $raw = @(Export-List $folder raw)
    $walk = @(Export-List $folder walk)
    # The totals of folders repeat each difference; files are what matters in a live system.
    $a = [Collections.Generic.HashSet[string]]::new([string[]]($raw | Where-Object { $allowed -eq 0 -or $_ -notmatch '^"[^"]*\\",' }))
    $b = [Collections.Generic.HashSet[string]]::new([string[]]($walk | Where-Object { $allowed -eq 0 -or $_ -notmatch '^"[^"]*\\",' }))
    $onlyRaw = @($a | Where-Object { -not $b.Contains($_) })
    $onlyWalk = @($b | Where-Object { -not $a.Contains($_) })
    "${name}: $($a.Count) and $($b.Count) lines, $($onlyRaw.Count) only in the MFT, $($onlyWalk.Count) only in the walk"
    if ($onlyRaw.Count + $onlyWalk.Count -gt $allowed) {
        $onlyRaw | Select-Object -First 8 | ForEach-Object { "  mft:  $_" }
        $onlyWalk | Select-Object -First 8 | ForEach-Object { "  walk: $_" }
        $script:fails++
    }
}

try {
    New-Item -ItemType Directory -Force "$t\many", "$t\a\b\c", "$t\empty", "$t\links" | Out-Null
    1..4000 | ForEach-Object { [IO.File]::Create("$t\many\file with a long enough name $_.dat").Dispose() }
    $rng = [Random]::new(1)
    function Write-Random($path, $n) {
        $b = [byte[]]::new($n); $rng.NextBytes($b); [IO.File]::WriteAllBytes($path, $b)
    }
    Write-Random "$t\a\random.bin" 5000000
    foreach ($n in 1, 100, 400, 600, 700, 800, 1024, 4096, 4097) { Write-Random "$t\a\b\size$n.bin" $n }
    Write-Random "$t\a\b\c\ñandú 日本.txt" 9000
    Write-Random "$t\a\b\c\streams.txt" 5000
    Set-Content "$t\a\b\c\streams.txt:other" ('y' * 30000)
    [IO.File]::WriteAllText("$t\a\compressed.txt", 'compress me ' * 200000)
    compact /c "$t\a\compressed.txt" | Out-Null
    [IO.File]::WriteAllText("$t\a\lzx.txt", 'compress me ' * 200000)
    compact /c /exe:lzx "$t\a\lzx.txt" | Out-Null
    [IO.File]::Create("$t\a\sparse.bin").Dispose()
    fsutil sparse setflag "$t\a\sparse.bin" | Out-Null
    $f = [IO.File]::OpenWrite("$t\a\sparse.bin"); $f.SetLength(200MB); $f.Dispose()
    New-Item -ItemType HardLink "$t\links\one" -Target "$t\a\random.bin" | Out-Null
    New-Item -ItemType HardLink "$t\links\two" -Target "$t\a\random.bin" | Out-Null
    New-Item -ItemType Junction "$t\links\junction" -Target "$t\a" | Out-Null
    New-Item -ItemType SymbolicLink "$t\links\symlink" -Target "$t\a\random.bin" | Out-Null
    $drive = (Split-Path -Qualifier $work)[0]
    Write-VolumeCache -DriveLetter $drive
    Start-Sleep 2

    Compare-Readers 'test folder' $t 0
    foreach ($x in @(
            @('a\random.bin', 5001216), @('a\b\size1.bin', 0), @('a\b\size600.bin', 0), @('a\b\size4096.bin', 4096),
            @('a\b\size4097.bin', 8192), @('a\sparse.bin', 0), @('a\b\c\streams.txt', 40960), @('links\one', 0))) {
        $line = Get-Content (Join-Path $work 'raw.csv') | Where-Object { $_.Contains("\tree\$($x[0])`"") }
        $got = [long]($line -replace '^"[^"]*",\d+,(\d+),.*', '$1')
        # Later names of a hard link keep the size with a zero in front.
        if ($x[0] -eq 'links\one') { $ok = $line -match '^"[^"]*",\d+,0\d+,' } else { $ok = $got -eq $x[1] }
        "$($x[0]): $got on disk $(if ($ok) { 'ok' } else { "instead of $($x[1])"; $fails++ })"
    }
    # Live folders: something may change between both readings.
    Compare-Readers 'Program Files' $env:ProgramFiles 50
    Compare-Readers 'Windows' $env:windir 1000

    & $bin tree "$($env:SystemDrive)\" -d 0 --method raw | Select-Object -Last 1
} finally {
    Remove-Item -Recurse -Force $work
}
"failures: $fails"
exit [int]($fails -gt 0)
