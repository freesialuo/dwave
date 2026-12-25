$ErrorActionPreference = 'Stop'
"PowerShell $($PSVersionTable.PSVersion) on $($PSVersionTable.OS)"
$doc = Get-Content -Raw (Join-Path $PWD 'docs/watching.md')
$blocks = [regex]::Matches($doc, '(?s)```powershell\r?\n(.*?)```') | ForEach-Object { $_.Groups[1].Value }
if ($blocks.Count -ne 2) { throw 'expected two PowerShell blocks' }
$root = Join-Path ([IO.Path]::GetTempPath()) "dwave verify $([guid]::NewGuid())"
$bin = New-Item -ItemType Directory (Join-Path $root 'stub bin')
$env:LOCALAPPDATA = Join-Path $root 'local data'
$env:STUB_ARGS = Join-Path $root 'args.log'
Set-Content (Join-Path $bin 'stub.cjs') @'
const fs = require('fs');
const a = process.argv.slice(2);
fs.appendFileSync(process.env.STUB_ARGS, JSON.stringify(a) + '\n');
const env = (data, partial, warnings) => process.stdout.write(JSON.stringify({schema:'dwave/v1',meta:{partial,warnings},data}) + '\n');
const ev = [{issue_id:'i1',type:'assigned',who:{login:'zoé-测试'}}];
switch (process.env.STUB_CASE) {
  case 'none': env([], false, []); break;
  case 'changes': env(ev, false, []); process.exitCode = 10; break;
  case 'partial-changes': env(ev, true, ['watch request budget exhausted']); process.exitCode = 10; break;
  case 'partial-none': env([], true, ['watch request budget exhausted']); process.exitCode = 1; break;
  case 'fail': console.error('error: simulated failure'); process.exitCode = 1; break;
  case 'usage': console.error('error: bad usage'); process.exitCode = 2; break;
  case 'truncated': process.stdout.write('{"schema":'); break;
  default: console.log('seeding ok');
}
'@
if ($IsWindows) {
  # Same three shims npm installs; only dwave.cmd should be used by the script.
  Set-Content (Join-Path $bin 'dwave.cmd') "@echo off`r`nnode `"%~dp0stub.cjs`" %*"
  Set-Content (Join-Path $bin 'dwave.ps1') 'node "$PSScriptRoot/stub.cjs" @args; exit $LASTEXITCODE'
  Set-Content (Join-Path $bin 'dwave') '#!/bin/sh'
} else {
  Set-Content (Join-Path $bin 'dwave') "#!/bin/sh`nexec node `"`$(dirname `"`$0`")/stub.cjs`" `"`$@`""
  chmod +x (Join-Path $bin 'dwave')
}
$oldPath = $env:PATH
$env:PATH = "$bin$([IO.Path]::PathSeparator)$oldPath"
$seed = Join-Path $root 'seed.ps1'; Set-Content $seed $blocks[0]
$pwsh = [Environment]::ProcessPath
& $pwsh -NoProfile -File $seed
"seed exit $LASTEXITCODE; args:"; Get-Content $env:STUB_ARGS
$dir = Join-Path $env:LOCALAPPDATA 'dwave watch'
$script = Join-Path $dir 'dwave-watch.ps1'; Set-Content $script $blocks[1]
$json = Join-Path $dir 'watch-changes.json'; $log = Join-Path $dir 'watch-diagnostics.log'
Push-Location ([IO.Path]::GetPathRoot($root))
$bad = 0
foreach ($c in @(@('none',0,$true),@('changes',10,$true),@('partial-changes',10,$true),@('partial-none',1,$true),@('fail',1,$false),@('usage',2,$false),@('truncated',1,$false),@('not-on-path',1,$false))) {
  $env:STUB_CASE = $c[0]
  Set-Content $json 'STALE'; Set-Content $env:STUB_ARGS ''
  if ($c[0] -eq 'not-on-path') { $env:PATH = $IsWindows ? "$env:SystemRoot\System32" : '/nonexistent' }
  $out = & $pwsh -NoProfile -NonInteractive -File $script 2>&1 | Out-String
  $code = $LASTEXITCODE
  $has = Test-Path $json
  "=== $($c[0]): exit $code, result file: $has"
  $out.Trim()
  if ($has) { 'json: ' + (Get-Content -Raw $json).Trim() }
  if (Test-Path $log) { 'log: ' + (Get-Content -Raw $log) }
  $ok = $code -eq $c[1] -and $has -eq $c[2]
  if ($c[0] -like '*changes') { $ok = $ok -and (Get-Content -Raw $json).Contains('zoé-测试') }
  if (-not $ok) { $bad++; '!!! MISMATCH' }
}
"args: " + (Get-Content $env:STUB_ARGS)
$env:PATH = $oldPath
if ($IsWindows) {
  '=== Real Task Scheduler run (stub reports changes)'
  foreach ($p in @{PATH="$bin;$oldPath";STUB_CASE='partial-changes';STUB_ARGS=$env:STUB_ARGS}.GetEnumerator()) { [Environment]::SetEnvironmentVariable($p.Key,$p.Value,'User') }
  $action = New-ScheduledTaskAction -Execute $pwsh -Argument "-NoProfile -NonInteractive -File `"$script`""
  $principal = New-ScheduledTaskPrincipal -UserId "$env:USERDOMAIN\$env:USERNAME" -LogonType S4U
  Register-ScheduledTask -TaskName dwave-verify -Action $action -Principal $principal | Out-Null
  Remove-Item $json
  Start-ScheduledTask -TaskName dwave-verify
  foreach ($i in 1..60) { Start-Sleep 1; $r = (Get-ScheduledTaskInfo dwave-verify).LastTaskResult; if ($r -notin 267009, 267011, 267045) { break } }
  "LastTaskResult: 0x{0:X}; result file: {1}" -f $r, (Test-Path $json)
  if (Test-Path $log) { Get-Content $log }
  if ($r -ne 10) { $bad++ }
  Unregister-ScheduledTask dwave-verify -Confirm:$false
}
Pop-Location
Remove-Item -Recurse -Force $root
"mismatches: $bad"
exit $bad
