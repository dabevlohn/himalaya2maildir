# himalaya-maildir

A small Rust crate/CLI that fetches mail through **Himalaya CLI v3** and
stores it as a **Maildir** tree suitable for indexing with
[notmuch](https://notmuchmail.org/).

It mirrors the command flow used by `himalaya-vim` for Himalaya v3, with
two v3-specific additions:

- `envelope list --json` pagination through `nextPage` / `--page-token`;
- `message read --raw --json` to obtain the original RFC 5322 bytes as
  base64, keeping errors machine-readable.

## Layout

For each mailbox a directory is created below the destination root:

```
<destination>/
  INBOX/
    cur/
    new/
    tmp/
  Sent/
    cur/
    new/
    tmp/
```

Mailbox names are percent-encoded into safe single directory components
(for example `[Gmail]/All Mail` becomes `%5BGmail%5D%2FAll Mail`).
The destination root is the current directory by default, or the
optional positional `PATH` argument.

Messages without flags are delivered to `new/<unique>`, messages with any
flag to `cur/<unique>:2,<flags>`. Himalaya flags are mapped to standard
Maildir flag letters (`seen`→`S`, `answered`→`R`, `flagged`→`F`,
`draft`→`D`, `deleted`→`T`, `forwarded`→`P`).

## Deduplication and updates

- Existing `cur/` and `new/` files are indexed by RFC 5322 `Message-ID`.
  Messages whose envelope already carries that `Message-ID` are not
  fetched again on subsequent runs.
- Messages without a `Message-ID` are deduplicated by the SHA-256 of the
  raw message (which requires re-reading them to compute the hash).
- Changed server flags rename the existing file (and move it between
  `new/` and `cur/`) without downloading the message again.
- Writes go through `tmp/` and are renamed atomically.

## Deleting read messages from the server

With `--delete-read` (alias `--delete-seen`), messages whose server flags
include `seen` are deleted from the server via `himalaya message delete`,
but only after they are safely stored locally (or already present in the
destination). Messages that failed to fetch are never deleted. Deletions
are sent in batches after all listing pages of a mailbox have been
processed, so pagination stays stable.

Himalaya's `message delete` removes messages trash-first: messages outside
the trash are moved to it, and messages already in the trash are removed.
`--dry-run --delete-read` only reports how many read messages would be
deleted without sending any delete command.

## Build and usage

```sh
cargo build --release
```

Sync all mailboxes of the default Himalaya account into the current
directory:

```sh
himalaya-maildir
```

Sync into a chosen directory, using a specific account/config:

```sh
himalaya-maildir --config ~/.config/himalaya/config.toml \
  --account work \
  ~/Mail/notmuch
```

Only selected mailboxes, with progress and a safe preview:

```sh
himalaya-maildir -m INBOX -m Sent --dry-run --verbose ~/Mail/notmuch
```

### Options

| Option | Description |
| --- | --- |
| `[PATH]` | Destination directory (default: current directory). |
| `-a, --account <NAME>` | Pass `--account <NAME>` to Himalaya. |
| `-c, --config <PATH>` | Pass `--config <PATH>` to Himalaya. |
| `-m, --mailbox <NAME>` | Fetch only this mailbox; repeatable. Default: all mailboxes from `himalaya mailbox list`. |
| `--himalaya <PATH>` | Himalaya executable (default: `himalaya`, env `HIMALAYA_EXECUTABLE`). |
| `--page-size <N>` | Envelopes requested per page (default: 100). |
| `--delete-read` | After storing locally, delete messages marked as read (`seen`) on the server (alias: `--delete-seen`). |
| `--dry-run` | Show what would be fetched, renamed or deleted without changing local or server state. |
| `-v, --verbose` | Print each processed message. |
| `-q, --quiet` | Suppress per-mailbox summary lines. |

Himalaya is always invoked with `--log-level off --json` so logs cannot
pollute JSON output. Per-message failures are reported and the remaining
messages continue; the command exits with status `1` if any message
failed.

## Performance

All commands of one sync run are sent through a single long-lived
`himalaya repl` process (`himalaya --log-level off --json repl`). The
account's mail-server connection is opened once and reused for every
listing page and every `message read --raw`, instead of starting a new
Himalaya process, TLS connection and login for each message. This makes
fetching hundreds of messages take seconds rather than minutes, even
though each message is still an individual `message read` call over the
persistent session.

## Releases

Releases are built automatically by GitHub Actions
(`.github/workflows/release.yml`). Push a tag matching the crate version,
for example `v0.1.0` or `himalaya-maildir-v0.1.0`:

```sh
git tag v0.1.0
git push origin v0.1.0
```

The workflow checks formatting, runs tests and clippy, builds release
binaries for Linux (x86_64 glibc/musl, aarch64 glibc), macOS (x86_64 and
aarch64) and Windows (x86_64), and publishes a GitHub Release with
`tar.gz`/`zip` archives and `SHA256SUMS.txt`.

It can also be started manually from **Actions → Release → Run workflow**
by supplying a tag (and optionally marking the release as a draft).

## notmuch

Point notmuch's `mail_root` at the destination directory:

```ini
[database]
mail_root = /home/user/Mail/notmuch

[new]
tags = unread;inbox;
```

Then run:

```sh
himalaya-maildir ~/Mail/notmuch
notmuch new
```

Maildir flag synchronization can be enabled with
`[maildir] synchronize_flags = true` in notmuch's configuration.
