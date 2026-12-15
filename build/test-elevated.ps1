# cargo test с повышением: тестовый бинарник = полный exe с UAC-манифестом.
# Один UAC. Лог: build\test-result.txt
$log = 'C:\Scripts\standalone\RustyThrottle\build\test-result.txt'
$env:CARGO_TARGET_DIR = 'C:\Users\User\AppData\Local\cargo-target\rusty-throttle'
cargo test --release --manifest-path C:\Scripts\standalone\RustyThrottle\Cargo.toml 2>&1 | Out-String | Out-File $log -Encoding utf8
"exit: $LASTEXITCODE" | Add-Content $log
