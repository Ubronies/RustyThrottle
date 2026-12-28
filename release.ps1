# Собрать выпуск: проверки, exe и контрольная сумма в publish\. С ключом -Publish ещё и выложить на GitHub.
param([switch]$Publish)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Set-Location $PSScriptRoot

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$tag = "v$version"
$notes = "docs\releases\$version.md"
if (-not (Test-Path $notes)) { throw "Нет описания выпуска: $notes" }

cargo test --lib --locked
cargo build --release --locked

New-Item -ItemType Directory -Force publish | Out-Null
$exe = 'publish\RustyThrottle.User.exe'
Copy-Item target\release\rusty-throttle.exe $exe -Force
$inside = (Get-Item $exe).VersionInfo.FileVersion
if ($inside -ne $version) { throw "В exe версия $inside, а в Cargo.toml $version" }
$hash = (Get-FileHash $exe -Algorithm SHA256).Hash.ToLower()
Set-Content "$exe.sha256" "$hash  RustyThrottle.User.exe" -Encoding ascii
# Подпись общим ключом «Rusty Inc»: без неё установленные копии обновление не поставят. Проверка — та же, что у них.
Remove-Item "$exe.sig" -ErrorAction SilentlyContinue
python ..\rusty-kit\scripts\keys.py sign RustyThrottle $version $exe
cargo test --lib --locked built_exe_is_signed -- --ignored
"$tag  $hash"

if ($Publish) {
    if (git status --porcelain) { throw 'Есть несохранённые изменения' }
    if ((git branch --show-current) -ne 'main') { throw 'Выпускать только с main' }
    git push origin main
    gh release create $tag $exe "$exe.sha256" "$exe.sig" --target main --title "RustyThrottle $version" --notes-file $notes
    $seen = gh api repos/Ubronies/RustyThrottle/releases/latest --jq .tag_name
    if ($seen -ne $tag) { throw "Последним выпуском GitHub считает $seen" }
}
