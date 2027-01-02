# Token Monitor

A Windows 11 x64 desktop widget for local AI token usage. It reads Codex, Antigravity, Claude Code, and Gemini CLI session metadata. An experimental, opt-in OpenCode 2.7.0 retained-data view is separate from these four clients.

![Token Monitor running on Windows with synthetic usage records](docs/widget.png)

The screenshot shows the actual Windows widget with synthetic records.

## Install

Get **Setup.exe** or **Portable.zip** from the [latest release](https://github.com/pasariga/token-monitor/releases/latest). Setup installs per user and adds a Start menu entry. For portable use, extract the archive and double-click `TokenMonitor.exe`. Both use Windows' built-in SQLite, and both keep their index and preferences in `%LOCALAPPDATA%\TokenMonitor`. Release downloads are unsigned. Check `SHA256SUMS.txt` alongside the assets.

Use the period tabs to switch between today, this month, last month and lifetime for the original four clients. Settings controls visible clients and their model filter, including **未知模型** (unknown model). Click a total to switch between compact K/M/B values and exact values. The UI is currently in Simplified Chinese. Close the widget to keep it in the tray. Startup is opt-in.

## Experimental OpenCode v2 (retained data only)

In builds with OpenCode support, fully exit Token Monitor, set `TOKEN_MONITOR_OPENCODE_DB`
to the **absolute path of an OpenCode 2.7.0 SQLite database file**, then relaunch
from that environment. In settings, enable **独立显示 OpenCode（仅保留数据）**.
There is no automatic database discovery or support for older OpenCode
schemas.

The independent view reports only eligible settled rows still retained in the
database. All results are partial, not historical lifetime usage, billing,
or quota estimates, and never enter the original four-source totals. Copied
fork history, unverifiable records, and possible Claude Code bridge duplicates
are excluded. The retained total can decrease as records are changed or
deleted. SQLite opens the database read-only, including committed WAL data, but
may create and leave WAL/SHM sidecars, and update SHM lock bookkeeping, during ordinary read access.

See [OpenCode configuration, accounting and JSON export](docs/opencode.md)
for the PowerShell example, exact limitations, and disabling the feature.

## What the numbers represent

| Client | Source and accounting |
| --- | --- |
| Codex | Active and archived rollout JSONL and Zstandard-compressed `rollout-*.jsonl.zst`. Response IDs deduplicate usage. Legacy cumulative records fill missing totals. Cache is included in input and reasoning is included in output. |
| Antigravity | Local planner transcripts with conversation, step and time deduplication. A read-only fallback handles closed conversation databases. Cache reads and separate writes are added once. |
| Claude Code | Assistant records in the local projects directory. Streaming repeats of the same message settle at the highest valid total. Top-level input, cache reads, cache creation and output are counted once. Separate advisor and compaction iterations are not added, so this can understate usage. These are recorded tokens, not a billing total. |
| Gemini CLI | Local session JSON and JSONL under `.gemini/tmp`. Uses the recorded per-message total, which already accounts for cached prompt tokens. |

Gemini JSONL scans also recover per-message usage from legacy `$set.messages`
checkpoints and session headers. Repeated message IDs are deduplicated using
the highest recorded total; a rewind does not undo already consumed tokens.
On upgrade, existing Gemini JSONL cursors are replayed once from files still
present, without deleting previously indexed events. Deleted files cannot be
recovered. Lines over the 1 MiB limit are skipped and marked partial; this is
not a guarantee of complete historical usage.

Codex legacy counters can explicitly reset to zero. New scans recognize a
complete, later zero snapshot without contradictory last usage as a new
counter epoch; a nonzero decrease alone is not treated as a reset. A stale
zero with a rewritten later timestamp cannot be identified from counters
alone. An index
created before this fix may already contain incorrect historical totals:
resuming an old cursor for an available file reports partial coverage and
retains existing events. This does not classify all legacy indexed events,
including files no longer available.
New scans retain the first parsed SessionMeta as the owning thread; copied later
metadata cannot replace it. A damaged or skipped prefix can leave ownership
unknown. Explicit thread-owned records are not counted without a verified
owner. Previously indexed cursors may already carry the wrong owner and remain
partial; their explicit thread-owned records are not attributed on resume.
This does not establish ownership for legacy counts or records without an
owner field.

If a legacy cursor's saved prefix no longer matches, the collector keeps its
existing indexed events and stops reading that file, including future appends.
Coverage stays partial; use a separate new index to recover available history.
A timestamp-only change with an intact seal is not replayed. The seal samples
the end of the prefix, not the entire file.

Compressed Codex rollouts use the same logical filename and JSONL byte cursor
as their plain counterparts. A plain copy takes precedence when both exist;
duplicate copies involving compression in different directories report incomplete
coverage because their logical
lengths cannot be ranked using compressed file size; duplicate names are not merged. The
collector streams ordinary Zstandard frames in a single pass (including available
checksums and declared sizes) and commits newly indexed events and the logical
cursor together only after the stream finishes. Failure, interruption, or a
detected change in the opened file's size or modification time rolls back that
scan's new events; the old cursor is retained. A retry therefore re-decodes
the uncommitted part. A long compressed import may keep a database transaction
open until the complete artifact has been checked. Unchanged files use cached
physical size and timestamp. No plain-text temporary rollout is written.
The handle's metadata detects observable in-place changes; it is not an immutable
snapshot guarantee for a non-cooperating writer or changes hidden by timestamp
resolution. Decoding has a 128 MiB window limit; unsupported frames are partial.

Re-scanning the same index is not a historical correction. To independently
recalculate available history, keep the old database and scan into a separate
new index; logs no longer available cannot be recovered.

Model filtering uses message or step metadata and Codex turn context for per-response records. Existing historical rows, ambiguous cumulative amounts, and the Antigravity database fallback can remain under **Unknown model**. Model labels are client log metadata. Dated periods use Windows local dates. Missing or unparseable data does not prevent other clients from updating.

Token Monitor reads files locally and stores usage counts, timestamps, model labels, deduplication identifiers and scan cursors. It does not send prompts, sessions, credentials or usage to a server. File notifications avoid repeated imports. The default low-memory mode pauses collection below 2 GiB available RAM.

## Build

Use Windows x64, Rust MSVC, Visual Studio C++ Build Tools and a Windows SDK. In x64 Native Tools PowerShell:

```powershell
.\build.ps1 -Test
.\build.ps1
```

The executable is built into `dist`. With Inno Setup 6 available, compile `installer/TokenMonitor.iss` for the installer.

## Credits

The Windows widget, incremental local index and four-client integration are maintained by pasariga. Codex and Antigravity parsing builds on [TokenUsageInsights v1.10.0](https://github.com/doggy8088/TokenUsageInsights/tree/cf7e771771b7339f06fccf14c266d7aa0411d2de) under MIT. [token-stats](https://github.com/Annihilater/token-stats) and [Telemetry Stats](https://github.com/telemetry-dev/stats) were compared for local collection patterns. Gemini record fields follow the [Gemini CLI schema](https://github.com/google-gemini/gemini-cli/blob/main/packages/core/src/services/chatRecordingTypes.ts). See [LICENSE](LICENSE), [upstream notices](THIRD-PARTY-LICENSE.txt) and [dependency licenses](DEPENDENCY-LICENSES.txt).
