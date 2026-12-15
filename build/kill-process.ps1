$log = 'C:\Scripts\standalone\RustyThrottle\build\kill-result.txt'
$before = Get-Process -Name 'RustyThrottle' -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Id
"до: $($before -join ', ')" | Out-File $log -Encoding utf8
Get-Process -Name 'RustyThrottle' -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 800
$after = Get-Process -Name 'RustyThrottle' -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Id
"после: $(if ($after) { $after -join ', ' } else { 'нет процессов' })" | Add-Content $log -Encoding utf8
