# Test: does a --minimized start survive? (autostart task + direct spawn)
# ASCII only: PowerShell 5.1 reads BOM-less scripts as ANSI.
$ErrorActionPreference = 'Continue'
$log = 'C:/Users/User/AppData/Local/cargo-target/rusty-throttle/minimized-test.log'
$err = 'C:/Users/User/AppData/Local/cargo-target/rusty-throttle/minimized-stderr.txt'
$exe = 'C:\Users\User\AppData\Local\RustyThrottle\RustyThrottle.exe'
"=== start $(Get-Date -Format 'HH:mm:ss') ===" | Out-File $log -Encoding utf8

function Count-Proc { @(Get-Process -Name RustyThrottle -ErrorAction SilentlyContinue).Count }
function Kill-All {
    Get-Process -Name RustyThrottle -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 800
}
function Watch($seconds, $label) {
    for ($i = 1; $i -le $seconds; $i++) {
        Start-Sleep -Seconds 1
        $c = Count-Proc
        "$label +$i s: count=$c" | Out-File $log -Append -Encoding utf8
        if ($c -eq 0) { break }
    }
}

Kill-All
"after kill: count=$(Count-Proc)" | Out-File $log -Append -Encoding utf8

# Test A: exactly like autostart - the scheduled task
schtasks /Run /TN '\RustyThrottle' 2>&1 | Out-File $log -Append -Encoding utf8
Watch 12 'A(task)'

# Test B: direct --minimized spawn with stderr capture (panic lands in the file)
Kill-All
"" | Out-File $err -Encoding utf8
$p = Start-Process -FilePath $exe -ArgumentList '--minimized' -RedirectStandardError $err -PassThru -WindowStyle Hidden
"PID-B=$($p.Id)" | Out-File $log -Append -Encoding utf8
Watch 12 'B(direct)'
"final: count=$(Count-Proc)" | Out-File $log -Append -Encoding utf8
"stderr bytes: $((Get-Item $err).Length)" | Out-File $log -Append -Encoding utf8
Get-Content $err -ErrorAction SilentlyContinue | Out-File $log -Append -Encoding utf8
"=== done ===" | Out-File $log -Append -Encoding utf8
