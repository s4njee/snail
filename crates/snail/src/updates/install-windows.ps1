$ErrorActionPreference = 'Stop'
# Use fixed environment names and literal paths. The current app must exit before Setup starts.
$old = Get-Process -Id ([int]$env:SNAIL_QUITTING_PID) -ErrorAction SilentlyContinue
if ($old) { $old | Wait-Process -Timeout 120 }
$stage = $env:SNAIL_STAGED_INSTALLER
$actual = (Get-FileHash -LiteralPath $stage -Algorithm SHA256).Hash
if ($actual -ne $env:SNAIL_STAGED_SHA256) { throw 'Update hash does not match the signed release.' }
$signature = Get-AuthenticodeSignature -LiteralPath $stage
if ($signature.Status -ne 'Valid') { throw 'The update installer does not have a valid Authenticode signature.' }
$process = Start-Process -FilePath $stage -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART' -Wait -PassThru
if ($process.ExitCode -ne 0) { throw "Snail Setup exited with $($process.ExitCode)." }
