Write-Output "=== Processes RustyThrottle ==="
Get-Process -Name RustyThrottle -ErrorAction SilentlyContinue | ForEach-Object {
  $resp = "n/a"
  try { $resp = $_.Responding } catch { $resp = "err" }
  Write-Output ("PID={0} Started={1} Responding={2} CPU={3} Mem={4}MB" -f $_.Id, $_.StartTime, $resp, [math]::Round($_.CPU,1), [math]::Round($_.WorkingSet64/1MB))
  Write-Output ("  Path=" + $_.Path)
}
Write-Output "=== Install dir ==="
Get-ChildItem C:\ProgramData\RustyThrottle -ErrorAction SilentlyContinue | Select-Object Name, Length, LastWriteTime | Format-Table -AutoSize | Out-String -Width 120
Write-Output "=== Task ==="
schtasks /Query /TN RustyThrottle /V /FO LIST 2>&1 | Select-String "Task To Run|Status|Last Run Time|Result"
