<#
.SYNOPSIS
Compila, empacota, assina e (opcionalmente) publica uma versão do Disgraçord.

.EXAMPLE
.\scripts\release.ps1 -Version 0.2.0 -SkipTests

.EXAMPLE
.\scripts\release.ps1 -Version 0.2.0 -Repo dono/repo -SigningKey E:\chaves\disgracord.key -Publish
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^\d+\.\d+\.\d+$')]
    [string]$Version,

    # Chave privada criada com "disgracord-sign keygen", fora do repositório.
    [string]$SigningKey,

    [ValidatePattern('^[A-Za-z0-9_-]+/[A-Za-z0-9_-][A-Za-z0-9._-]*$')]
    [string]$Repo,

    [switch]$Publish,

    [switch]$SkipTests
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

$Root = Split-Path -Parent $PSScriptRoot
$Tag = "v$Version"
$PackageName = "disgracord-$Tag-windows-x64.zip"
$Dist = Join-Path $Root 'dist'
$Package = Join-Path $Dist $PackageName
$SignerManifest = Join-Path $Root 'tools\release-signer\Cargo.toml'
$UiManifest = Join-Path $Root 'crates\ui\Cargo.toml'

function Write-Step([string]$Text) {
    Write-Host "==> $Text" -ForegroundColor Cyan
}

# Executáveis nativos não disparam erros do PowerShell: confere o código de saída.
function Invoke-Native([string]$Command, [string[]]$Arguments) {
    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "'$Command $($Arguments[0])' falhou com código $LASTEXITCODE."
    }
}

function Assert-CleanTree {
    $status = & git status --porcelain
    if ($LASTEXITCODE -ne 0) {
        throw 'A publicação exige um repositório Git.'
    }
    if ($status) {
        throw "Há mudanças sem commit; a release precisa sair de um commit:`n$($status -join "`n")"
    }
}

function Get-PackageVersion([string]$Manifest, [string]$Name) {
    $json = Invoke-Native cargo @('metadata', '--no-deps', '--format-version', '1', '--manifest-path', $Manifest)
    $found = @((($json -join '') | ConvertFrom-Json).packages | Where-Object { $_.name -eq $Name })
    if ($found.Count -ne 1) {
        throw "Pacote $Name não encontrado em $Manifest."
    }
    return $found[0].version
}

# Falha se um executável contiver um caminho desta máquina, em ASCII ou UTF-16.
function Assert-NoLocalPath([string]$Exe, [string[]]$Paths) {
    $bytes = [IO.File]::ReadAllBytes($Exe)
    $texts = @(
        [Text.Encoding]::GetEncoding(28591).GetString($bytes),
        [Text.Encoding]::Unicode.GetString($bytes),
        [Text.Encoding]::Unicode.GetString($bytes, 1, $bytes.Length - 1)
    )
    foreach ($path in $Paths) {
        foreach ($variant in @($path, $path.Replace('\', '/'), $path.Replace('\', '\\'))) {
            foreach ($text in $texts) {
                $at = $text.IndexOf($variant, [StringComparison]::OrdinalIgnoreCase)
                if ($at -ge 0) {
                    $excerpt = $text.Substring($at, [Math]::Min(120, $text.Length - $at)) -replace '[^\x20-\x7e].*', ''
                    throw "$(Split-Path -Leaf $Exe) contém um caminho local: $excerpt"
                }
            }
        }
    }
}

$savedFlags = $env:CARGO_ENCODED_RUSTFLAGS
$savedCl = $env:CL
Push-Location $Root
try {
    Write-Step 'Conferindo parâmetros'
    if ($Publish) {
        if (-not $Repo) { throw '-Publish exige -Repo dono/repositorio.' }
        Assert-CleanTree
        Invoke-Native gh @('auth', 'status')
    }

    # O updater só confirma a troca se o daemon novo informar esta versão.
    $daemonVersion = Get-PackageVersion (Join-Path $Root 'Cargo.toml') 'disgracord-daemon'
    if ($daemonVersion -ne $Version) {
        throw "O Cargo.toml da raiz está em $daemonVersion. Mude [workspace.package] version para $Version antes da release."
    }

    if ($SigningKey) {
        if (-not $Repo) { throw '-SigningKey exige -Repo, usado na URL de download do manifesto.' }
        $SigningKey = (Resolve-Path -LiteralPath $SigningKey).ProviderPath
        if ($SigningKey.StartsWith("$Root\", [StringComparison]::OrdinalIgnoreCase)) {
            throw 'A chave privada está dentro do repositório. Mova-a para fora dele.'
        }
        Invoke-Native cargo @('build', '--release', '--locked', '--manifest-path', $SignerManifest, '--target-dir', 'target\release-signer')
        $signer = Join-Path $Root 'target\release-signer\release\disgracord-sign.exe'
        $publicKey = Invoke-Native $signer @('pubkey', '--key', $SigningKey)
        $updater = [IO.File]::ReadAllText((Join-Path $Root 'crates\daemon\src\updater.rs'))
        if ($updater -notmatch 'UPDATE_PUBLIC_KEY_HEX: &str =\s*"([0-9A-Fa-f]{64})"') {
            throw 'UPDATE_PUBLIC_KEY_HEX não encontrada em updater.rs.'
        }
        if ($Matches[1] -ne $publicKey) {
            $message = "UPDATE_PUBLIC_KEY_HEX em updater.rs não é a chave pública desta assinatura ($publicKey): os clientes recusariam a atualização."
            if ($Publish) { throw $message }
            Write-Warning $message
        }
    }
    elseif ($Publish) {
        Write-Warning 'Sem -SigningKey a release sai sem manifesto, e o auto-update não a instala.'
    }

    Write-Step 'Auditoria de segredos'
    Invoke-Native python @('scripts/audit-repo.py')

    if (-not $SkipTests) {
        Write-Step 'Testes e clippy'
        Invoke-Native cargo @('test', '--workspace')
        Invoke-Native cargo @('clippy', '--workspace', '--all-targets', '--', '-D', 'warnings')
    }

    Write-Step 'Compilando em release'
    $userHome = $env:USERPROFILE.TrimEnd('\')
    $cargoHome = Join-Path $userHome '.cargo'
    if ($env:CARGO_HOME) { $cargoHome = $env:CARGO_HOME.TrimEnd('\') }
    # Vence o último prefixo que casar, então os mais específicos vêm depois.
    # Esta variável substitui RUSTFLAGS e aceita caminhos com espaço.
    $env:CARGO_ENCODED_RUSTFLAGS = @(
        "--remap-path-prefix=$userHome=/user",
        "--remap-path-prefix=$cargoHome=/cargo",
        "--remap-path-prefix=$Root=/disgracord"
    ) -join [char]0x1f
    # O remap só vale para Rust. Opus e aws-lc são C e gravam __FILE__ no
    # executável; o cl.exe lê esta variável e corta o prefixo.
    $trim = @($userHome, $cargoHome, $Root) | ForEach-Object { "`"/d1trimfile:$_`"" }
    $env:CL = (@($savedCl) + $trim | Where-Object { $_ }) -join ' '

    # Pasta separada: estas flags invalidariam o cache do desenvolvimento.
    Invoke-Native cargo @('build', '--release', '--locked', '-p', 'disgracord-daemon', '--target-dir', 'target\dist')
    $executables = @((Join-Path $Root 'target\dist\release\disgracord-daemon.exe'))

    $uiProblem = $null
    if (-not (Test-Path (Join-Path $Root 'crates\ui\src\main.rs'))) {
        $uiProblem = 'crates/ui ainda não existe'
    }
    else {
        & cargo build --release --locked --manifest-path $UiManifest --target-dir 'target\dist-ui'
        if ($LASTEXITCODE -ne 0) {
            $uiProblem = 'crates/ui não compilou'
        }
        else {
            $executables += Join-Path $Root 'target\dist-ui\release\disgracord.exe'
            $uiVersion = Get-PackageVersion $UiManifest 'disgracord-ui'
            if ($uiVersion -ne $Version) { $uiProblem = "crates/ui está na versão $uiVersion" }
        }
    }
    if ($uiProblem) {
        if ($Publish) { throw "Não é possível publicar: $uiProblem." }
        Write-Warning "$uiProblem; o pacote serve só para testes."
    }

    foreach ($exe in $executables) {
        Assert-NoLocalPath $exe @($Root, $userHome, $cargoHome)
    }

    Write-Step "Montando $PackageName"
    New-Item -ItemType Directory -Force $Dist | Out-Null
    # Só o que este script gera: um manifesto antigo não pode acompanhar um zip novo.
    foreach ($name in @($PackageName, 'manifest.json', 'manifest.json.sig', 'SHA256SUMS.txt')) {
        $old = Join-Path $Dist $name
        if (Test-Path -LiteralPath $old) { Remove-Item -LiteralPath $old }
    }
    # O updater espera os executáveis na raiz do zip.
    $files = $executables + (Join-Path $Root 'LICENSE') + (Join-Path $Root 'README.md')
    Compress-Archive -LiteralPath $files -DestinationPath $Package -CompressionLevel Optimal
    $assets = @($Package)

    if ($SigningKey) {
        Write-Step 'Assinando o manifesto'
        $url = "https://github.com/$Repo/releases/download/$Tag/$PackageName"
        Invoke-Native $signer @('sign', '--key', $SigningKey, '--version', $Version, '--zip', $Package, '--download-url', $url, '--out-dir', $Dist)
        $manifest = Join-Path $Dist 'manifest.json'
        Invoke-Native $signer @('verify', '--pubkey', $publicKey, '--manifest', $manifest, '--sig', "$manifest.sig", '--zip', $Package)
        $assets += $manifest, "$manifest.sig"
    }

    $sums = foreach ($asset in $assets) {
        $hash = (Get-FileHash -LiteralPath $asset -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $(Split-Path -Leaf $asset)"
    }
    $sumsFile = Join-Path $Dist 'SHA256SUMS.txt'
    [IO.File]::WriteAllText($sumsFile, ($sums -join "`n") + "`n")
    $assets += $sumsFile

    if ($Publish) {
        Write-Step "Publicando $Tag em $Repo"
        # De novo: o build pode ter mudado um Cargo.lock.
        Assert-CleanTree
        $commit = Invoke-Native git @('rev-parse', 'HEAD')
        Invoke-Native gh (@('release', 'create', $Tag) + $assets + @('--repo', $Repo, '--target', $commit, '--title', "Disgraçord $Tag", '--generate-notes'))
    }

    Write-Step 'Pronto'
    $assets | ForEach-Object { Write-Host "    $_" }
}
finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $savedFlags
    $env:CL = $savedCl
    Pop-Location
}
