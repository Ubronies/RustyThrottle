# Isolate why a spawned --minimized instance dies instantly. ASCII only.
$ErrorActionPreference = 'Continue'
$log = 'C:/Users/User/AppData/Local/cargo-target/rusty-throttle/spawn-test.log'
$err = 'C:/Users/User/AppData/Local/cargo-target/rusty-throttle/spawn-stderr.txt'
$exe = 'C:\Users\User\AppData\Local\RustyThrottle\RustyThrottle.exe'
"=== spawn test $(Get-Date -Format 'HH:mm:ss') ===" | Out-File $log -Encoding utf8

function Kill-All {
    Get-Process -Name RustyThrottle -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 1200
    @(Get-Process -Name RustyThrottle -ErrorAction SilentlyContinue).Count
}

function Watch($p, $seconds, $label) {
    for ($i = 1; $i -le $seconds; $i++) {
        Start-Sleep -Seconds 1
        if ($p.HasExited) {
            "$label +$i s: EXITED code=$($p.ExitCode)" | Out-File $log -Append -Encoding utf8
            return
        }
    }
    "$label +$seconds s: alive pid=$($p.Id)" | Out-File $log -Append -Encoding utf8
}

$c = Kill-All
"clean: count=$c" | Out-File $log -Append -Encoding utf8

# B1: plain elevated spawn, --minimized
$p1 = Start-Process -FilePath $exe -ArgumentList '--minimized' -PassThru
Watch $p1 8 'B1(plain-min)'
Get-Process -Name RustyThrottle -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 1200

# B2: spawn --minimized with stderr redirect
"" | Out-File $err -Encoding utf8
$p2 = Start-Process -FilePath $exe -ArgumentList '--minimized' -RedirectStandardError $err -PassThru
Watch $p2 8 'B2(redirect)'
"stderr: $((Get-Item $err).Length) bytes" | Out-File $log -Append -Encoding utf8
Get-Content $err -ErrorAction SilentlyContinue | Out-File $log -Append -Encoding utf8
Get-Process -Name RustyThrottle -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 1200

# B3: spawn WITHOUT --minimized (normal window start)
$p3 = Start-Process -FilePath $exe -PassThru
Watch $p3 8 'B3(no-flag)'
Get-Process -Name RustyThrottle -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue

# Application event log: any RustyThrottle crash records today
Get-WinEvent -FilterHashtable @{LogName='Application'; StartTime=(Get-Date).Date} -MaxEvents 80 -ErrorAction SilentlyContinue |
    Where-Object { $_.Message -match 'RustyThrottle' } |
    Select-Object -First 6 TimeCreated, Id, ProviderName |
    ForEach-Object { "EVT $($_.TimeCreated) id=$($_.Id) $($_.ProviderName)" } |
    Out-File $log -Append -Encoding utf8
"=== done ===" | Out-File $log -Append -Encoding utf8
