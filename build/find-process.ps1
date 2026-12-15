Get-Process | Where-Object { $_.Name -like '*RustyThrottle*' -or $_.Name -like 'rusty-throttle*' } |
  Select-Object Id, Name, Path | Format-List | Out-String
