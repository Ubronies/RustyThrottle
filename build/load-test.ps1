# Замер нагрузки RustyThrottle + проверка «крестик → трей». Один UAC.
# Конфиг заранее отодвинут — приложение ничего не пишет в MSR.
$log = 'C:\Scripts\standalone\RustyThrottle\build\load-result.txt'
$exe = 'C:\Scripts\standalone\RustyThrottle\publish\RustyThrottle-0.1.1\RustyThrottle.exe'
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class W {
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
}
"@
"=== load test $(Get-Date) ===" | Out-File $log -Encoding utf8

$p = Start-Process $exe -PassThru
Start-Sleep -Seconds 4

# 1) окно видно? затем WM_CLOSE (то же, что крестик)
$hwnd = (Get-Process -Id $p.Id).MainWindowHandle
"окно до закрытия: hwnd=$hwnd visible=$([W]::IsWindowVisible($hwnd))" | Add-Content $log
[W]::PostMessage($hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null  # WM_CLOSE
Start-Sleep -Seconds 3
$p2 = Get-Process -Id $p.Id -ErrorAction SilentlyContinue
"после WM_CLOSE: процесс жив=$($null -ne $p2), окно видно=$([W]::IsWindowVisible($hwnd))" | Add-Content $log

# 2) замер за 30 с (окно скрыто — фоновый режим)
if ($p2) {
    $cpu0 = $p2.TotalProcessorTime.TotalMilliseconds
    $t0 = Get-Date
    Start-Sleep -Seconds 30
    $p3 = Get-Process -Id $p.Id -ErrorAction SilentlyContinue
    $dt = ((Get-Date) - $t0).TotalSeconds
    $cpuPct = [math]::Round(($p3.TotalProcessorTime.TotalMilliseconds - $cpu0) / 1000.0 / $dt / 16 * 100, 2)
    $ws = [math]::Round($p3.WorkingSet64 / 1MB, 1)
    $pm = [math]::Round($p3.PrivateMemorySize64 / 1MB, 1)
    "CPU (от 16 лог. ядер): $cpuPct %" | Add-Content $log
    "WorkingSet: $ws МБ, Private: $pm МБ" | Add-Content $log
    "Потоков: $($p3.Threads.Count), хендлов: $($p3.HandleCount)" | Add-Content $log
    try {
        $gpu = Get-Counter '\GPU Engine(*)\Utilization Percentage' -ErrorAction Stop |
            Where-Object { $_.InstanceName -match "pid_$($p.Id)" } |
            Measure-Object -Property CookedValue -Sum
        "GPU (сумма движков): $([math]::Round($gpu.Sum, 2)) %" | Add-Content $log
    } catch { "GPU-счётчики недоступны: $($_.Exception.Message)" | Add-Content $log }
    Stop-Process -Id $p.Id -Force
    "процесс остановлен" | Add-Content $log
} else {
    "ПРОЦЕСС УМЕР ПОСЛЕ ЗАКРЫТИЯ ОКНА — close-to-tray НЕ РАБОТАЕТ" | Add-Content $log
}
'=== конец ===' | Add-Content $log
