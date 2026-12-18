$p = Get-Process -Id 616 -ErrorAction SilentlyContinue
if ($p) {
  Write-Output ("PID 616 alive: Threads=" + $p.Threads.Count + " HandleCount=" + $p.HandleCount + " Responding=" + $p.Responding)
  $p.Threads | Where-Object { $_.WaitReason -ne 'Suspended' } | Select-Object -First 5 | ForEach-Object {
    Write-Output ("  TID=" + $_.Id + " State=" + $_.ThreadState + " Wait=" + $_.WaitReason)
  }
} else { Write-Output "PID 616 exited" }
