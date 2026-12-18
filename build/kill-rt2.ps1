Stop-Process -Id 616 -Force -ErrorAction Continue
Start-Sleep -Milliseconds 800
$ok = Get-Process -Id 616 -ErrorAction SilentlyContinue
if ($ok) { Set-Content -Path C:\Scripts\standalone\RustyThrottle\build\kill-result.txt -Value "STILL ALIVE" }
else { Set-Content -Path C:\Scripts\standalone\RustyThrottle\build\kill-result.txt -Value "KILLED" }
