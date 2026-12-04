# UPCR-2026-R54FDFF12 — Optional description on an installed profile skill

Status: proposed (implemented for review)

## Decision record

Each row of `profile/skills/list` may include `description`, a nonempty
plain-text string of at most 1,024 UTF-8 bytes after trimming. A missing
description is omitted. The existing method advertisement, profile checks,
nullable version, ordering, count and reviewed-install receipt fields retain
their meanings. Consumers that ignore unknown fields continue to read the
list. Consumers that display descriptions accept rows from older servers
and treat a malformed optional value as absent.

The value belongs to the published package in the selected account. Core
reads from that installation on each list, using the same directory for
its version and source receipt. A list on the OUP waits for that profile's
in-progress skill mutation, including publication or rollback. Refresh
after a successful replacement observes the new package, and removal
removes the row. There is no dependency on a registry, README, skill
execution, network access, or the settings of another profile.

A complete opening and closing `---` line within the first 16 KiB of
`SKILL.md` bounds the eligible UTF-8 frontmatter. Read the top-level
single-line `description: value` string. Ordinary quoted and unquoted
strings are supported, including the unquoted in-sentence colon used by
the bundled weather skill. An absent key or a document without frontmatter
allows the top-level string in a same-directory `manifest.json` of at most
64 KiB. Invalid, ambiguous, duplicate, empty, multiline, control-containing
or oversized descriptions are omitted without fallback or truncation.
Links cannot supply description text. Historical version and tool-count
fields keep their independent read semantics for large files.

Display the value as literal text, including strings that look like HTML
or Markdown. This field is metadata and conveys no authorization. If the
JSON-RPC reply would exceed its existing frame limit, Core retains the
existing rows and adds descriptions in row order while space remains.
