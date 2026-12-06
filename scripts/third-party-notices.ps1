# kanafix.exe に組み込まれる依存クレートのライセンス表記を 1 つのファイルにまとめる。
param(
    # 書き出し先のファイル。
    [Parameter(Mandatory = $true)]
    [string]$OutFile
)

$ErrorActionPreference = 'Stop'

# 配布する exe のビルド対象。
$Target = 'x86_64-pc-windows-msvc'
# ライセンス表記として拾うファイル名。
$LicenseFilePattern = '^(licen[sc]e|copying|notice|unlicense)'

# 開発時だけの依存を除き、ワークスペースのパッケージから辿れる依存の ID を集める。
function Get-ShippedPackageIds($Metadata) {
    $nodes = @{}
    foreach ($node in $Metadata.resolve.nodes) { $nodes[$node.id] = $node }
    $seen = [System.Collections.Generic.HashSet[string]]::new()
    $stack = [System.Collections.Generic.Stack[string]]::new()
    foreach ($member in $Metadata.workspace_members) { $stack.Push($member) }
    while ($stack.Count -gt 0) {
        $id = $stack.Pop()
        if (-not $seen.Add($id)) { continue }
        foreach ($dep in $nodes[$id].deps) {
            if ($dep.dep_kinds | Where-Object { $_.kind -ne 'dev' }) { $stack.Push($dep.pkg) }
        }
    }
    foreach ($member in $Metadata.workspace_members) { $seen.Remove($member) | Out-Null }
    return , $seen
}

# パッケージに同梱されたライセンスファイルを名前順に返す。1 つも無ければ失敗する。
function Get-LicenseFiles($Package) {
    $dir = Split-Path -Parent $Package.manifest_path
    $files = @(Get-ChildItem -LiteralPath $dir -File |
            Where-Object { $_.Name -match $LicenseFilePattern } | Sort-Object Name)
    if ($files.Count -eq 0) {
        throw "$($Package.name) $($Package.version) のライセンスファイルが $dir に見つかりません"
    }
    return $files
}

$json = cargo metadata --format-version 1 --locked --filter-platform $Target
if ($LASTEXITCODE -ne 0) { throw "cargo metadata が終了コード $LASTEXITCODE で失敗しました" }
$metadata = $json | ConvertFrom-Json
$shippedIds = Get-ShippedPackageIds $metadata
$packages = @($metadata.packages | Where-Object { $shippedIds.Contains($_.id) } |
        Sort-Object name, version)
if ($packages.Count -eq 0) { throw '依存クレートが 1 件も見つかりません' }

$textOrder = [System.Collections.Generic.List[string]]::new()
$textUsers = @{}
foreach ($package in $packages) {
    foreach ($file in Get-LicenseFiles $package) {
        $text = (Get-Content -LiteralPath $file.FullName -Raw -Encoding utf8).Replace("`r`n", "`n").Trim()
        if (-not $textUsers.ContainsKey($text)) {
            $textUsers[$text] = [System.Collections.Generic.List[string]]::new()
            $textOrder.Add($text)
        }
        $textUsers[$text].Add("$($package.name) $($package.version) ($($file.Name))")
    }
}

$lines = [System.Collections.Generic.List[string]]::new()
$lines.Add('# Third-Party Notices')
$lines.Add('')
$lines.Add('kanafix.exe includes the following third-party Rust crates. It also links the Rust')
$lines.Add('standard library (MIT OR Apache-2.0, https://github.com/rust-lang/rust).')
$lines.Add('')
$lines.Add('| Crate | Version | License | Source |')
$lines.Add('|---|---|---|---|')
foreach ($package in $packages) {
    $lines.Add("| $($package.name) | $($package.version) | $($package.license) | $($package.repository) |")
}
foreach ($text in $textOrder) {
    $lines.Add('')
    $lines.Add('---')
    $lines.Add('')
    $lines.Add('Applies to:')
    foreach ($user in $textUsers[$text]) { $lines.Add("- $user") }
    $lines.Add('')
    $lines.Add('```')
    $lines.Add($text)
    $lines.Add('```')
}

$content = ($lines -join "`n") + "`n"
$outPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutFile)
[System.IO.File]::WriteAllText($outPath, $content, [System.Text.UTF8Encoding]::new($false))
Write-Host "$($packages.Count) 件のクレートのライセンス表記を $outPath に書き出しました"
