<#
.SYNOPSIS
Compila, gera o instalador, assina e (opcionalmente) publica uma versão do Disgraçord.

.EXAMPLE
.\scripts\release.ps1 -Version 0.2.0 -SkipTests

.EXAMPLE
.\scripts\release.ps1 -Version 0.2.0 -Repo dono/repo -SigningKey E:\chaves\disgracord.key -Server https://voz.example -Publish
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

    # Servidor que já vem no instalador. Sem ele, cada pessoa digita o endereço.
    # Só minúsculas no esquema: a interface ignoraria "HTTPS://".
    [ValidatePattern('^(https://([A-Za-z0-9-]+\.)+[A-Za-z0-9-]+|https?://localhost)(:\d{1,5})?$', Options = 'None')]
    [string]$Server,

    [switch]$Publish,

    [switch]$SkipTests
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

$Root = Split-Path -Parent $PSScriptRoot
$Tag = "v$Version"
$PackageName = "Disgracord-Setup-$Tag.exe"
$Dist = Join-Path $Root 'dist'
$Package = Join-Path $Dist $PackageName
$SignerManifest = Join-Path $Root 'tools\release-signer\Cargo.toml'
$UiManifest = Join-Path $Root 'crates\ui\Cargo.toml'
$InnoDir = Join-Path $Root 'target\tools\inno-7.1.0'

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

# Inno Setup oficial e portátil, dentro de target\: não instala nada no Windows.
function Get-InnoCompiler {
    $compiler = Join-Path $InnoDir 'ISCC.exe'
    if (Test-Path -LiteralPath $compiler) { return $compiler }
    Write-Step 'Baixando o Inno Setup 7.1.0'
    New-Item -ItemType Directory -Force $InnoDir | Out-Null
    $setup = Join-Path $InnoDir 'compiler-setup.exe'
    $ProgressPreference = 'SilentlyContinue'
    Invoke-WebRequest -UseBasicParsing 'https://github.com/jrsoftware/issrc/releases/download/is-7_1_0/innosetup-7.1.0-x64.exe' -OutFile $setup
    if ((Get-FileHash -LiteralPath $setup -Algorithm SHA256).Hash -ne '0362A383ED217D4C4239B5933866DD96D3EB2102737DA92F80F6057A4B40DF2F') {
        throw 'O download do Inno Setup não tem o hash esperado.'
    }
    $arguments = @('/PORTABLE=1', '/CURRENTUSER', '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/SP-', "/DIR=`"$InnoDir`"")
    $process = Start-Process -FilePath $setup -ArgumentList $arguments -PassThru -Wait
    if ($process.ExitCode -ne 0 -or -not (Test-Path -LiteralPath $compiler)) {
        throw 'O preparo do Inno Setup falhou.'
    }
    return $compiler
}

$savedFlags = $env:CARGO_ENCODED_RUSTFLAGS
$savedCl = $env:CL
$savedServer = $env:DISGRACORD_SERVER
Push-Location $Root
try {
    Write-Step 'Conferindo parâmetros'
    if ($Publish) {
        if (-not $Repo) { throw '-Publish exige -Repo dono/repositorio.' }
        Assert-CleanTree
        Invoke-Native gh @('auth', 'status')
        if (-not $Server) {
            Write-Warning 'Sem -Server, cada pessoa vai ter de digitar o endereço do servidor.'
        }
    }

    # Com outra versão no executável, o updater ofereceria a mesma release sempre.
    $daemonVersion = Get-PackageVersion (Join-Path $Root 'Cargo.toml') 'disgracord-daemon'
    if ($daemonVersion -ne $Version) {
        throw "O Cargo.toml da raiz está em $daemonVersion. Mude [workspace.package] version para $Version antes da release."
    }

    $uiVersion = Get-PackageVersion $UiManifest 'disgracord-ui'
    if ($uiVersion -ne $Version) {
        throw "crates/ui/Cargo.toml está em $uiVersion. Mude version para $Version antes da release."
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
        Invoke-Native cargo @('test', '--manifest-path', $UiManifest)
        Invoke-Native cargo @('clippy', '--manifest-path', $UiManifest, '--all-targets', '--', '-D', 'warnings')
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

    # Sem -Server a variável sai, para uma sobra do ambiente não ir no instalador.
    $env:DISGRACORD_SERVER = $null
    if ($Server) { $env:DISGRACORD_SERVER = $Server }

    # Pasta separada: estas flags invalidariam o cache do desenvolvimento.
    Invoke-Native cargo @('build', '--release', '--locked', '-p', 'disgracord-daemon', '-p', 'disgracord-screen', '--target-dir', 'target\dist')
    Invoke-Native cargo @('build', '--release', '--locked', '--manifest-path', $UiManifest, '--target-dir', 'target\dist-ui')
    $daemonExe = Join-Path $Root 'target\dist\release\disgracord-daemon.exe'
    $screenExe = Join-Path $Root 'target\dist\release\disgracord-screen.exe'
    $uiExe = Join-Path $Root 'target\dist-ui\release\disgracord.exe'

    foreach ($exe in @($daemonExe, $screenExe, $uiExe)) {
        Assert-NoLocalPath $exe @($Root, $userHome, $cargoHome)
    }

    Write-Step "Montando $PackageName"
    New-Item -ItemType Directory -Force $Dist | Out-Null
    # Só o que este script gera: um manifesto antigo não pode acompanhar um instalador novo.
    foreach ($name in @($PackageName, 'manifest.json', 'manifest.json.sig', 'SHA256SUMS.txt')) {
        $old = Join-Path $Dist $name
        if (Test-Path -LiteralPath $old) { Remove-Item -LiteralPath $old }
    }
    Invoke-Native (Get-InnoCompiler) @('/Qp', "/DAppVersion=$Version", "/DDaemonExe=$daemonExe", "/DUiExe=$uiExe", "/DScreenExe=$screenExe", "/DOutputDir=$Dist", (Join-Path $Root 'installer\disgracord.iss'))
    $assets = @($Package)

    if ($SigningKey) {
        Write-Step 'Assinando o manifesto'
        $url = "https://github.com/$Repo/releases/download/$Tag/$PackageName"
        Invoke-Native $signer @('sign', '--key', $SigningKey, '--version', $Version, '--package', $Package, '--download-url', $url, '--out-dir', $Dist)
        $manifest = Join-Path $Dist 'manifest.json'
        Invoke-Native $signer @('verify', '--pubkey', $publicKey, '--manifest', $manifest, '--sig', "$manifest.sig", '--package', $Package)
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
    $env:DISGRACORD_SERVER = $savedServer
    Pop-Location
}
