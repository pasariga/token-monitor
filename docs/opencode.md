# Experimental OpenCode v2 (retained data only)

This feature is opt-in in builds that include OpenCode support. It does not
discover OpenCode databases or migrate older OpenCode storage formats.
Supply the **absolute path to your OpenCode v2 SQLite database file** (not its
directory) with the environment variable `TOKEN_MONITOR_OPENCODE_DB`. Only the explicitly
specified regular file is supported. OpenCode's own `OPENCODE_DB` variable does not enable this feature. Relative paths and symbolic-link inputs
are not supported. The expected schema includes `session_v2` and
`session_message`. Only sessions with the exact recorded version `2.7.0`
are considered; older, migrated, development and unverified versions are
skipped. This deliberately excludes other versions even when their tables
look similar, because legacy migrations can lose fork lineage.

1. Fully exit Token Monitor from its tray menu (**退出**); merely closing the
   widget normally leaves it running.
2. In PowerShell, from the directory containing the executable, set the path
   for that process and launch Token Monitor:

   ```powershell
   $env:TOKEN_MONITOR_OPENCODE_DB = 'C:\path\to\your\opencode.db'
   Start-Process -FilePath '.\TokenMonitor.exe'
   ```

   Replace the example path with the actual database location. This environment
   variable applies to the current PowerShell session and its child processes.
   Restart Token Monitor after setting, changing or removing the variable;
   changing it while Token Monitor is running does not reconfigure the scanner.
3. In settings, enable **独立显示 OpenCode（仅保留数据）**. The widget's
   independent scope is off by default. The fourth tab becomes **保留合计**
   (retained total), rather than historical lifetime. The original four-source
   client visibility settings and model filter stay intact when switching back.
   The selected period is shared between scopes. This
   OpenCode view currently shows the aggregate of eligible models, not a
   separate model-selector UI.
4. To disable collection, fully exit Token Monitor, remove the environment
   variable from the environment used to start it, and relaunch. For a
   PowerShell-session variable, use
   `Remove-Item Env:TOKEN_MONITOR_OPENCODE_DB -ErrorAction SilentlyContinue`.

### Meaning and limits

OpenCode's numbers are a **partial, retained-only lower bound**, not historical
lifetime usage, an account quota, a billing total, or proof of distinct
provider requests across clients. They are not included in the original
Codex / Antigravity / Claude Code / Gemini CLI totals or model filter.

The collector uses eligible settled assistant rows and terminal compaction
rows with valid provider metadata retained in the v2
projection, the five recorded token components (input, output, reasoning,
cache reads and cache writes), and the row creation time. Missing model labels
are treated as unknown; failed compactions often lack provider metadata and
may be omitted. It requires recorded
token and cost-field metadata for settled rows, but does not calculate a price
or retain the cost amount. It excludes copied history at verifiable fork
boundaries and checks summed components against the session counters.
For a `before` boundary, gaps in sequence numbers can cause conservative
under-counting; the result remains partial. It does
not count cumulative session totals again as events, reconstruct usage from
deleted history, or add separate usage events to a retained compaction row.
Rows from the `claude-agent` provider are excluded because that bridge may
duplicate Claude Code transcripts; unresolved or inconsistent sessions,
unusable metadata and unsupported schemas can also be skipped or unavailable.
This is not a general cross-provider deduplication guarantee.

The OpenCode coverage status is always **Partial** when configured. An em dash
means no supported amount was observed for that period, not a proven zero.
A successful scan replaces the separate retained snapshot, so edits, reverts
and deletions can reduce the retained total. If an OpenCode scan fails, the new
snapshot omits OpenCode amounts rather than presenting the previous projection
as fresh. On a paused or interrupted
refresh or an overall collector error, the widget may retain its last
displayed snapshot with the corresponding footer status. File notifications,
the periodic scan (every 15 minutes) and **立即刷新** (manual refresh) are not
instantaneous; low-resource mode and pause still apply.

### SQLite access and optional JSON export

Token Monitor requests ordinary SQLite read-only access and a read transaction,
including committed WAL contents. It does not request a source-data write,
checkpoint, or schema migration. However, SQLite's WAL protocol may create
and leave `-wal` or `-shm` sidecars when supported and may update read-lock
bookkeeping in shared memory, so read-only does **not** mean zero filesystem
side effects. Directory permissions and concurrent activity may affect reading.
Do not assume copying only the main database during an active WAL session
provides a complete snapshot.

The original `--scan-once OUTPUT [INDEX_DIRECTORY]` invocation remains
available. It uses the same optional environment variable. For an isolated scan,
fully exit the widget and choose a fresh output filename and a separate index
directory (not the OpenCode database):

```powershell
$env:TOKEN_MONITOR_OPENCODE_DB = 'C:\path\to\your\opencode.db'
Start-Process -FilePath '.\TokenMonitor.exe' -ArgumentList '--scan-once', 'usage.json', 'isolated-index' -Wait
```

The output file is written on a successful scan. Do not reuse an existing
output file if you need unambiguous proof that this run produced it.

JSON retains the four existing source fields and the four-element model arrays.
The independent OpenCode fields are `opencode` (its `lifetime` is null),
`opencode_retained_total`, `opencode_models` and
`opencode_retained_by_model`. They may be absent from older builds and
null/empty when no supported amount is available. The OpenCode model labels
come from local provider/model metadata, not from a verified billing identity.

Only selected metadata is returned from the database query; Token Monitor does
not select prompt, assistant-response, command, error or native-event payloads
for display or logging. As with the other clients, the local index and JSON
output can contain model labels, message identifiers or usage counts. Keep
the database and your output private if those records are sensitive.
