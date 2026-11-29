Journals written by **Lockbook 2.1.1** (bundled TimENC rev 6e4d631), used by
`encryption::tests::opens_files_from_*` to make sure newer versions keep
opening existing journals. Password for all of them: `pw`.

- `old.lbook` – LBOOK2 container, password only
- `old-kf.lbook` + `old.key` – LBOOK2 container, password + keyfile
- `legacy.timenc-journal` – pre-2.0 journal (TimENC file format v5)

Each holds one entry with one attachment whose bytes are `hello attachment`.
Do not regenerate these with a newer version; that would defeat the test.
