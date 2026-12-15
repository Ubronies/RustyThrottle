# Установка dev-сборки 0.1.3 в %LOCALAPPDATA% без GUI и без записей MSR. Один UAC.
$log = 'C:\Scripts\standalone\RustyThrottle\build\install-dev-result.txt'
& 'C:\Users\User\AppData\Local\cargo-target\rusty-throttle\release\rusty-throttle.exe' --install 2>&1 | Out-String | Out-File $log -Encoding utf8
"exit: $LASTEXITCODE" | Add-Content $log
schtasks /Query /FO CSV /NH 2>&1 | Select-String -SimpleMatch 'RustyThrottle' | Out-String | Add-Content $log
