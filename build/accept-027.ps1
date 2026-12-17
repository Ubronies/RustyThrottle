# Acceptance 0.2.7: stop old instance, start 0.2.7 elevated. ASCII only.
Get-Process -Name RustyThrottle -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Seconds 1
Start-Process 'C:\Scripts\standalone\RustyThrottle\publish\RustyThrottle-0.2.7\RustyThrottle.exe'
Start-Sleep -Seconds 6
$p = Get-Process -Name RustyThrottle -ErrorAction SilentlyContinue
"running=$(@($p).Count)" | Out-File 'C:\Users\User\AppData\Local\cargo-target\rusty-throttle\accept-027.log' -Encoding utf8
