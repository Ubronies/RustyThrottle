# v0.2.0: selftest (Intel) + dry-run-amd (Phoenix + десктоп Matisse id 3). Один UAC.
$exe = 'C:\Users\User\AppData\Local\cargo-target\rusty-throttle\release\rusty-throttle.exe'
$log = 'C:\Scripts\standalone\RustyThrottle\build\verify-v020-result.txt'
"=== selftest ===" | Out-File $log -Encoding utf8
& $exe --selftest 2>&1 | Out-String | Add-Content $log -Encoding utf8
"exit: $LASTEXITCODE" | Add-Content $log -Encoding utf8
"=== dry-run-amd (Phoenix 23) ===" | Add-Content $log -Encoding utf8
& $exe --dry-run-amd 2>&1 | Out-String | Add-Content $log -Encoding utf8
"=== dry-run-amd (Matisse 3, десктоп) ===" | Add-Content $log -Encoding utf8
& $exe --dry-run-amd 3 2>&1 | Out-String | Add-Content $log -Encoding utf8
"=== dry-run-amd (неизвестный 99) ===" | Add-Content $log -Encoding utf8
& $exe --dry-run-amd 99 2>&1 | Out-String | Add-Content $log -Encoding utf8
