# Write-ahead log

The log is a header followed by records in LSN order. It uses buffered writes followed by `sync_data`. `O_DIRECT` was left out to keep appends simple, since log records vary in size.

## Rules

- A commit returns only after its record is synced.
- A page is written only after the log is synced up to its LSN.
- A failed flush disables the log until the database is reopened.
- On open, everything after the last valid record is discarded.

## Not implemented yet

- Recovery: redo and undo.
- Rollback: `Abort` records are never written.
- Isolation between transactions.
- Checkpoints and log truncation.
