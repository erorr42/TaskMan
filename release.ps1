# Собирает обе версии программы и архивы для публикации в папку dist.
# Пути к папкам пользователя в exe заменяются, чтобы в них не попало имя учётной записи.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $PSScriptRoot 'target' }
$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value

# Эти параметры заменяют заданные в .cargo/config.toml, поэтому crt-static повторяется.
# Действует последняя подходящая замена, так что общая папка идёт первой.
$env:CARGO_ENCODED_RUSTFLAGS = @(
    '-Ctarget-feature=+crt-static'
    "--remap-path-prefix=$env:USERPROFILE=user"
    "--remap-path-prefix=$cargoHome=cargo"
    "--remap-path-prefix=$PSScriptRoot=taskman"
) -join [char]0x1f
$builds = @(
    @{ Triple = 'x86_64-pc-windows-msvc'; Exe = 'taskman.exe'; Zip = 'x64' }
    @{ Triple = 'i686-pc-windows-msvc'; Exe = 'taskman-32.exe'; Zip = 'x86' }
)
try {
    cargo build --release --locked --target $builds[0].Triple --target $builds[1].Triple
    if ($LASTEXITCODE -ne 0) { throw 'Сборка не удалась' }
} finally {
    Remove-Item Env:CARGO_ENCODED_RUSTFLAGS
}

New-Item -ItemType Directory -Force dist | Out-Null
foreach ($build in $builds) {
    $built = Join-Path $target "$($build.Triple)\release\taskman.exe"
    $bytes = [IO.File]::ReadAllBytes($built)
    foreach ($encoding in [Text.Encoding]::GetEncoding(28591), [Text.Encoding]::Unicode) {
        if ($encoding.GetString($bytes).IndexOf("\$env:USERNAME\", [StringComparison]::OrdinalIgnoreCase) -ge 0) {
            throw "В $($build.Exe) остался путь с именем пользователя"
        }
    }
    $exe = "dist\$($build.Exe)"
    Copy-Item $built $exe -Force
    $zip = "dist\taskman-$version-$($build.Zip).zip"
    Compress-Archive -Path $exe, LICENSE, THIRD-PARTY.txt -DestinationPath $zip -Force
    "$zip  SHA256 $((Get-FileHash $zip).Hash)"
}
