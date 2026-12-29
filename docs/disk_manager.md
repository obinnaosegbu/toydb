# Disk manager and pages

The database file is an array of 4096-byte pages. Page `n` starts at byte `n * 4096`. Page 0 is reserved.

Each page has a 16-byte header: checksum, reserved bytes and LSN.

## Guarantees

- Every read verifies the checksum.
- An allocation is logged and the log flushed before the file is extended.
- Data is durable only after `sync`.

## Limitations

- Pages are never freed or reused.
- I/O uses `O_DIRECT`, so it is Linux only and the filesystem must support it.
- A partial page at the end of the file makes `open` fail.
