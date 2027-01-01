param([Parameter(Mandatory)][string]$Portable)
$ErrorActionPreference = 'Stop'
$work = Join-Path ([IO.Path]::GetTempPath()) ('token-monitor-opencode-smoke-' + [guid]::NewGuid().ToString('N'))
$vars = @{}
try {
    New-Item -ItemType Directory -Path $work -Force | Out-Null
    $profile = Join-Path $work 'profile'
    $sessions = Join-Path $profile '.codex/sessions'
    $local = Join-Path $work 'local'
    New-Item -ItemType Directory -Path $sessions, (Join-Path $profile '.codex/archived_sessions'), $local -Force | Out-Null
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'fixtures/codex_compressed/plain.zst') -Destination (Join-Path $sessions 'rollout-2026-10-01T00-00-00-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl.zst')
    Expand-Archive -LiteralPath $Portable -DestinationPath (Join-Path $work 'portable')
    $exe = Join-Path $work 'portable/TokenMonitor.exe'
    $db = Join-Path $work 'opencode.db'
    $python = Get-Command python -ErrorAction Stop
    @'
import json, sqlite3, sys
db = sqlite3.connect(sys.argv[1])
db.executescript("""
CREATE TABLE session_v2(id TEXT PRIMARY KEY,fork_session_id TEXT,fork_boundary TEXT,tokens_input INTEGER,tokens_output INTEGER,tokens_reasoning INTEGER,tokens_cache_read INTEGER,tokens_cache_write INTEGER,version TEXT);
CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,data TEXT);
""")
stamp = 1767225600000
for name, version, provider, n in [('current','2.7.0','openai',37),('legacy','1.19.6','openai',100),('bridge','2.7.0','claude-agent',101)]:
    db.execute("INSERT INTO session_v2 VALUES(?,?,?,?,?,?,?,?,?)", ('ses_'+name,None,None,n,0,0,0,0,version))
    data = {'time':{'created':stamp,'completed':stamp+1},'model':{'id':'fixture','providerID':provider},'cost':0.1,'tokens':{'input':n,'output':0,'reasoning':0,'cache':{'read':0,'write':0}}}
    db.execute("INSERT INTO session_message VALUES(?,?,?,?,?,?)", ('msg_'+name,'ses_'+name,'assistant',0,stamp,json.dumps(data)))
db.commit()
db.close()
'@ | & $python.Source - $db
    if ($LASTEXITCODE -ne 0) { throw 'Synthetic OpenCode fixture creation failed.' }
    $settings = @{
        USERPROFILE = $profile
        LOCALAPPDATA = $local
        CODEX_HOME = (Join-Path $profile '.codex')
        CLAUDE_CONFIG_DIR = (Join-Path $profile '.claude')
        GEMINI_CLI_HOME = $profile
        OPENCODE_DB = $db
        TOKEN_MONITOR_OPENCODE_DB = $null
    }
    foreach ($key in $settings.Keys) {
        $vars[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
        [Environment]::SetEnvironmentVariable($key, $settings[$key], 'Process')
    }
    function Scan([string]$name) {
        $result = Join-Path $work ($name + '.json')
        $index = Join-Path $work ($name + '-index')
        $proc = Start-Process -FilePath $exe -ArgumentList @('--scan-once', ('"' + $result + '"'), ('"' + $index + '"')) -Wait -PassThru
        if ($proc.ExitCode -ne 0) { throw "Packaged scan exited with $($proc.ExitCode)." }
        return (Get-Content -LiteralPath $result -Raw | ConvertFrom-Json -AsHashtable)
    }
    $off = Scan 'generic'
    if ($off.interrupted -or $off.opencode_retained_total -ne $null -or $off.opencode.coverage -ne 'Unavailable' -or $off.codex.lifetime -ne 160) {
        throw 'Generic OpenCode variable unexpectedly enabled collection.'
    }
    $env:TOKEN_MONITOR_OPENCODE_DB = $db
    $on = Scan 'dedicated'
    if ($on.interrupted -or $on.opencode_retained_total -ne 37 -or $on.opencode.events -ne 1 -or $on.opencode_retained_by_model['openai/fixture'] -ne 37 -or $on.models.Contains('openai/fixture') -or $on.opencode.coverage -ne 'Partial' -or $on.opencode.lifetime -ne $null -or $on.codex.lifetime -ne 160) {
        throw 'Packaged OpenCode retained-view smoke failed.'
    }
    foreach ($group in $on.models.Values) {
        if ($group.Count -ne 4) { throw 'OpenCode contaminated four-client model groups.' }
    }
    Write-Host 'Packaged OpenCode smoke: generic ignored; explicit retained=37, Partial; Codex=160.'
} finally {
    foreach ($key in $vars.Keys) { [Environment]::SetEnvironmentVariable($key, $vars[$key], 'Process') }
    if (Test-Path -LiteralPath $work) { Remove-Item -LiteralPath $work -Recurse -Force }
}
