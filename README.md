# mailfilter

An MCP server that lets Claude read Apple Mail, restricted to the messages
that match a policy file you write. There is also a small GUI for editing the
policy and checking what it lets through.

It reads Mail's local store directly (`~/Library/Mail/V10`: the `Envelope
Index` SQLite database and the `.emlx` files). It does not use AppleScript,
does not need Mail to be running, and cannot send, move, delete or modify
anything.

![The policy editor: a rule, its plain-English summary, and the preview explaining why an email is hidden from Claude](docs/screenshots/editor.png)

## Building

```sh
cargo build --release
```

This produces `target/release/mailfilter-mcp` and `target/release/mailfilter-ui`.
Tested with Rust 1.96 on macOS 26.

Both programs need Full Disk Access to read `~/Library/Mail`. macOS grants
that to the app that launches them, so give it to Claude Desktop (for the
server) and to whatever terminal you run the UI from.

## The policy file

Default location: `~/Library/Application Support/mailfilter/policy.toml`.
Override it with the `MAILFILTER_POLICY` environment variable, or with
`--policy <path>` for the server and the first argument for the UI.

```toml
[settings]
excluded_mailboxes = ["Spam", "Junk", "Trash", "Deleted Messages", "Drafts"]
since = "2025-01-01"
max_body_chars = 20000
strip_quoted = true
show_attachment_names = true
attachment_content = false
attachment_types = ["image/*", "application/pdf"]
max_attachment_mb = 25

[[allow]]
name = "Acme project"
from = ["acme.com"]
subject_contains = ["Phoenix"]

[[deny]]
name = "HR"
from = ["hr@acme.com"]
```

A message is visible if it matches at least one enabled `allow` rule and no
enabled `deny` rule. Within a rule, all non-empty fields must match. Within a
field, any one entry is enough.

Rule fields:

- `from`: sender address. `bob@acme.com` is an exact match, `*@acme.com` uses
  `*` and `?` as wildcards, and a bare `acme.com` matches that domain and its
  subdomains.
- `to`: any To, Cc or Bcc address. Same syntax as `from`.
- `subject_contains`: case-insensitive substring of the subject.
- `body_contains`: case-insensitive substring of the message text.

Settings:

- `excluded_mailboxes`: never visible. Each entry is matched against the
  mailbox name (`Spam`) or full path (`[Gmail]/Spam`). Gmail stores one copy
  of a message per label; if any copy is in an excluded mailbox, the message
  is hidden.
- `since`: ignore mail received before this date (`YYYY-MM-DD`).
- `max_body_chars`: bodies longer than this are truncated.
- `strip_quoted`: remove `>` lines and everything after an "On ... wrote:"
  style header. Quoted history often contains mail from people the policy
  would otherwise exclude.
- `show_attachment_names`: list each attachment's index, name, type and size
  in `get_email`.
- `attachment_content`: let Claude open attachments of visible messages with
  `get_attachment`. Off by default.
- `attachment_types`: MIME types that may be opened (`image/*`,
  `application/pdf`, `text/plain`, or `*` for any).
- `max_attachment_mb`: largest attachment that may be opened.

When in doubt, the policy hides mail:

- A missing or unparseable policy file hides everything.
- A rule with no conditions matches nothing, rather than everything.
- If a message's body can't be read (Mail hasn't downloaded it), `allow`
  rules that need the body don't match it and `deny` rules that need the body
  do.

The server re-reads the policy file whenever it changes, so edits apply to the
next tool call without a restart.

## The editor

```sh
target/release/mailfilter-ui [policy.toml]
```

- **Rules** (left): allow and deny rules with how many emails each matches.
  Selecting a rule shows its matches in the preview.
- **Rule editor** (middle): a plain-English summary of the rule, and each
  field as chips that say what they match (`acme.com` = domain and
  subdomains). Likely mistakes, such as `@acme.com` or a value with a space,
  are flagged.
- **Settings**: a checklist of your actual mailboxes to hide, a date limit, and
  attachment types.
- **Preview** (bottom): runs the current, unsaved policy against your mailbox.
  - Tabs: Visible, Blocked by deny rules, Hidden, All, and Changes, which
    lists what your unsaved edits would add or remove.
  - Click an email to see why it is shown or hidden: every rule and condition,
    plus one-click "allow this sender / domain".
  - Double-click, or use "See as Claude", to see exactly what `get_email`
    would return.

![“As Claude sees it”: the get_email result for one email, with quoted history removed](docs/screenshots/as-claude.png)

Shortcuts:

| Keys | Action |
|---|---|
| ⌘S | Save |
| ⌘Z / ⇧⌘Z | Undo / redo (outside text fields) |
| ⌘N | New allow rule |
| Delete | Delete the selected rule |

The editor asks before closing with unsaved changes. If the policy file
changes on disk, it reloads, or warns you if you have unsaved edits.

The screenshots use a built-in demo mailbox (no real mail) and render
headlessly, so no window or display is needed. To regenerate them:

```sh
MAILFILTER_UI_SHOTS=$PWD/docs/screenshots \
  cargo test -p mailfilter-ui --release shots -- --ignored
```

This also writes `settings.png`, `blocked.png`, `typos.png` and `empty.png`,
which are useful for reviewing UI changes; only the two README images are
committed.

## Tools

- `search_emails`: optional `text`, `from`, `to`, `subject`, `since`,
  `until`, `unread_only`, `limit` and `cursor`. Returns summaries, newest
  first. These parameters only narrow the results; they are applied on top of
  the policy, not instead of it.
- `get_email`: one message by id, with body text and its attachments listed
  by index.
- `get_thread`: the visible messages in the same conversation, oldest first.
- `get_attachment`: one attachment by message id and index, if
  `attachment_content` allows its type and size. PNG, JPEG, GIF and WebP
  images up to 5 MB are returned inline, so Claude sees them directly. Other
  files (PDFs, larger images) are returned as an embedded file. Claude Code
  saves that file in its session folder and Claude opens it with its file
  reader, which handles PDFs. Long PDFs are read in page ranges, which needs
  `pdftoppm` (`brew install poppler`). How Claude Desktop handles embedded
  files is not documented; images work there too.

Attachments are read where Apple Mail keeps them: inside the message file, or
for `.partial.emlx` messages in `Data/…/Attachments/<id>/<part>/`.
Attachments Mail has never downloaded show as `available: false`.

Asking for a message the policy hides returns the same "message not found"
error as asking for one that doesn't exist.

## The text index

Text searches and `body_contains` rules need each message's text. Parsing
every message file is slow (about a minute for 120k messages), so the text
is cached in `~/Library/Application Support/mailfilter/text-index.sqlite`
(override with `MAILFILTER_INDEX`). The MCP server fills it in the background
at startup and checks for new mail every 10 minutes, and anything that reads a
file adds it.

- The background check costs two `stat` calls when Mail's `Envelope Index`
  hasn't changed. When it has, only `Messages` folders whose modification
  time changed are listed again, plus a full check of every file at most
  every 6 hours to catch files rewritten in place.
- Only one MCP server process does background indexing at a time (a lock
  file, `text-index.lock`, next to the index). Other copies, such as one per
  Claude Code session, share the index it fills.

- Entries are keyed by the message file's name, size and modification time,
  so a changed file is parsed again. Matching through the index gives the same
  results as reading the files.
- On a 120k-message mailbox: a preview with a new phrase takes about 2 s, and
  re-runs with the same phrases take under 1 s. Searches no longer stop early
  once the index is filled; a single search still parses at most about 1,500
  files that aren't indexed yet.
- The index holds the text of **all** your mail, not just what the policy
  allows (owner-only file permissions; about 6 KB per message). Keep it out of
  Claude's reach: it's in the same folder as the policy, which the sandbox
  settings below deny. Delete the file at any time; it is rebuilt.

## Connecting

Claude Desktop, in `~/Library/Application Support/Claude/claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "mail": { "command": "/absolute/path/to/mailfilter-mcp" }
  }
}
```

Claude Code:

```sh
claude mcp add -s user mail -- /absolute/path/to/mailfilter-mcp
```

## Limits of the protection

The filter lives in the server, so it only protects mail that Claude can't
reach some other way.

Claude Desktop has no shell, so the server is its only route to your mail.
Claude Code can run commands, and if its terminal has Full Disk Access it can
read `~/Library/Mail` directly or drive Mail through `osascript`. If you use
this with Claude Code, block those routes in `~/.claude/settings.json`:

```json
{
  "sandbox": {
    "enabled": true,
    "filesystem": {
      "denyRead": ["~/Library/Mail", "~/Library/Application Support/mailfilter"]
    }
  },
  "permissions": {
    "deny": [
      "Read(~/Library/Mail/**)",
      "Read(~/Library/Application Support/mailfilter/**)",
      "Edit(~/Library/Application Support/mailfilter/**)",
      "Edit(~/.claude/**)",
      "Edit(~/.claude.json)",
      "Bash(osascript *)",
      "Bash(osascript)"
    ]
  }
}
```

The macOS sandbox enforces `denyRead`, and it applies to every process a
command starts. The `osascript` rules only match command text, so they are
easy to get around. The `Edit` rules stop Claude from loosening these settings
or changing the server's arguments.

Other things the filter can't help with:

- Sender rules trust the `From` header, which can be forged. Rejecting forged
  mail is your mail provider's job (SPF, DKIM, DMARC).
- Mail that passes the filter is still untrusted input and may contain text
  written to manipulate an AI. The server is read-only, which limits what that
  text can make Claude do with your mail.
- `strip_quoted` is a heuristic. Forwarded messages and unusual reply formats
  can get past it.

## Layout

```
crates/core   policy model, matcher, Mail store reader, policy-enforcing gateway
crates/mcp    stdio MCP server (JSON-RPC, no SDK)
crates/ui     egui policy editor
```

The store reader is private to `mailfilter-core`. The server can only reach
mail through `Gateway`, which checks every message against the policy before
returning it.

`cargo test` covers the matching rules and runs the gateway against a
synthetic Mail store.
