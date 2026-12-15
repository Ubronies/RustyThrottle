# Финальный selftest из publish (финальный артефакт 0.2.1). Один UAC.
$log = 'C:\Scripts\standalone\RustyThrottle\build\selftest-publish-result.txt'
& 'C:\Scripts\standalone\RustyThrottle\publish\RustyThrottle-0.2.1\RustyThrottle.exe' --selftest 2>&1 | Out-String | Out-File $log -Encoding utf8
"exit: $LASTEXITCODE" | Add-Content $log
sc.exe query PawnIO 2>&1 | Out-String | Add-Content $log
