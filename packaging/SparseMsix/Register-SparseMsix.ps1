[CmdletBinding()]
param(
    [string]$ExternalLocation = "",
    [string]$OutputMsixPath = "",
    [switch]$BuildOnly,
    [switch]$SkipSign,
    [string]$CertSubject = "CN=VeloSpace Dev"
)

$ErrorActionPreference = "Stop"

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$repoRoot = (Resolve-Path (Join-Path $scriptDir "..\..")).Path

if ([string]::IsNullOrWhiteSpace($OutputMsixPath)) {
    $OutputMsixPath = Join-Path $scriptDir "VeloSpace.Sparse.msix"
}

if ([string]::IsNullOrWhiteSpace($ExternalLocation)) {
    $defaultPublish = Join-Path $repoRoot "gui\VeloSpace.App\bin\x64\Release\net9.0-windows10.0.26100.0\win-x64\publish"
    if (Test-Path $defaultPublish) {
        $ExternalLocation = $defaultPublish
    } else {
        $ExternalLocation = $scriptDir
    }
}

function Find-WindowsSdkTool([string]$ToolName) {
    $kitsRoot = "${env:ProgramFiles(x86)}\Windows Kits\10\bin"
    if (Test-Path $kitsRoot) {
        $candidates = Get-ChildItem -Path $kitsRoot -Directory -ErrorAction SilentlyContinue |
            Sort-Object Name -Descending |
            ForEach-Object { Join-Path $_.FullName "x64\$ToolName" } |
            Where-Object { Test-Path $_ }
        if ($candidates) {
            return $candidates | Select-Object -First 1
        }
    }
    $cmd = Get-Command $ToolName -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    throw "Could not locate $ToolName in Windows Kits 10 or PATH."
}

$makeappx = Find-WindowsSdkTool "makeappx.exe"
$signtool = Find-WindowsSdkTool "signtool.exe"

# Stage only manifest + Assets into a clean temporary directory so makeappx doesn't pack previous .msix/.cer files.
$stageDir = Join-Path $env:TEMP ("VeloSpaceSparseStage_" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $stageDir | Out-Null
try {
    Copy-Item -Path (Join-Path $scriptDir "AppxManifest.xml") -Destination (Join-Path $stageDir "AppxManifest.xml") -Force
    Copy-Item -Path (Join-Path $scriptDir "Assets") -Destination (Join-Path $stageDir "Assets") -Recurse -Force

    $outDir = Split-Path -Parent $OutputMsixPath
    if (-not (Test-Path $outDir)) {
        New-Item -ItemType Directory -Force -Path $outDir | Out-Null
    }
    if (Test-Path $OutputMsixPath) {
        Remove-Item -Path $OutputMsixPath -Force
    }

    Write-Host "[SparseMsix] Packing $OutputMsixPath via $makeappx..."
    & $makeappx pack /d $stageDir /p $OutputMsixPath /nv /o
    if ($LASTEXITCODE -ne 0) {
        throw "makeappx pack failed with exit code $LASTEXITCODE"
    }
} finally {
    if (Test-Path $stageDir) {
        Remove-Item -Path $stageDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

if (-not $SkipSign) {
    $cert = Get-ChildItem -Path Cert:\CurrentUser\My |
        Where-Object { $_.Subject -eq $CertSubject -and $_.EnhancedKeyUsageList.ObjectId -contains "1.3.6.1.5.5.7.3.3" } |
        Sort-Object NotAfter -Descending |
        Select-Object -First 1

    if (-not $cert) {
        Write-Host "[SparseMsix] Creating self-signed code-signing certificate ($CertSubject) in Cert:\CurrentUser\My..."
        $cert = New-SelfSignedCertificate `
            -Type Custom `
            -Subject $CertSubject `
            -KeyUsage DigitalSignature `
            -FriendlyName "VeloSpace Sparse MSIX Dev Cert" `
            -CertStoreLocation "Cert:\CurrentUser\My" `
            -TextExtension @("2.5.29.37={text}1.3.6.1.5.5.7.3.3", "2.5.29.19={text}")
    }

    Write-Host "[SparseMsix] Signing $OutputMsixPath using thumbprint $($cert.Thumbprint)..."
    & $signtool sign /fd SHA256 /sha1 $cert.Thumbprint $OutputMsixPath
    if ($LASTEXITCODE -ne 0) {
        throw "signtool failed with exit code $LASTEXITCODE"
    }

    if (-not $BuildOnly) {
        $trusted = Get-ChildItem -Path Cert:\LocalMachine\TrustedPeople -ErrorAction SilentlyContinue |
            Where-Object { $_.Thumbprint -eq $cert.Thumbprint }
        if (-not $trusted) {
            $cerPath = Join-Path $env:TEMP "VeloSpaceDevCert.cer"
            Export-Certificate -Cert $cert -FilePath $cerPath -Force | Out-Null
            try {
                Import-Certificate -FilePath $cerPath -CertStoreLocation "Cert:\LocalMachine\TrustedPeople" -ErrorAction Stop | Out-Null
            } catch {
                Write-Warning "Could not import dev cert into Cert:\LocalMachine\TrustedPeople (run elevated once if Add-AppxPackage reports untrusted root): $_"
            } finally {
                Remove-Item -Path $cerPath -Force -ErrorAction SilentlyContinue
            }
        }
    }
}

if (-not $BuildOnly) {
    if (-not (Test-Path $ExternalLocation)) {
        throw "ExternalLocation does not exist: $ExternalLocation"
    }
    Write-Host "[SparseMsix] Registering package with ExternalLocation=$ExternalLocation..."
    Add-AppxPackage -Path $OutputMsixPath -ExternalLocation $ExternalLocation -ForceApplicationShutdown
    Write-Host "[SparseMsix] Registration complete."
} else {
    Write-Host "[SparseMsix] BuildOnly complete: $OutputMsixPath"
}
