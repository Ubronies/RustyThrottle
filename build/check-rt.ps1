Get-Process -Name RustyThrottle -ErrorAction SilentlyContinue | ForEach-Object {
  $r = "n/a"; try { $r = $_.Responding } catch { $r = "err" }
  Write-Output ("PID={0} Responding={1} Started={2}" -f $_.Id, $r, $_.StartTime)
}
$v = (Get-Item C:\ProgramData\RustyThrottle\RustyThrottle.exe -ErrorAction SilentlyContinue).VersionInfo
Write-Output ("Installed exe: " + $v.ProductName + " " + $v.FileVersion)
