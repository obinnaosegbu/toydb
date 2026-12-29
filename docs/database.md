# Database

The public key-value API: `open`, `insert`, `get`, `remove`.

## Header

Page 0 stores the root page ID, magic number and version. A root change is written to it in the same transaction as the tree change.

## Limitations

- No recovery: a crash can lose committed changes that had not reached the data file.
- No rollback: a failed operation leaves its transaction open and may leave partial changes.
