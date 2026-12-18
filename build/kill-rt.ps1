Stop-Process -Id 616 -Force -ErrorAction Continue
Start-Sleep -Milliseconds 500
Get-Process -Name RustyThrottle -ErrorAction SilentlyContinue | ForEach-Object {
  Write-Output ("Alive PID={0} Responding={1}" -f $_.Id, $_.Responding)
}
