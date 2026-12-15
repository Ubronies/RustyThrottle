# selftest свежесобранного dev-экзешника (0.1.2). Один UAC.
$log = 'C:\Scripts\standalone\RustyThrottle\build\selftest-dev-result.txt'
& 'C:\Users\User\AppData\Local\cargo-target\rusty-throttle\release\rusty-throttle.exe' --selftest 2>&1 | Out-String | Out-File $log -Encoding utf8
"exit: $LASTEXITCODE" | Add-Content $log
