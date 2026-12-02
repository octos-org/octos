# UPCR-2026-RB971189D — Browse and remove Recall records

Status: proposed (implemented for review)
PR: TBD

## Decision record

A host can already ingest documents and episodes and search for matches. A
search needs text and can miss records, so it cannot drive an inventory or
supply all available sources. The existing entry delete edits MEMORY.md.
This proposal adds three individually discoverable methods on authenticated
AppUI. The [wire contract](../api/OCTOS_UI_PROTOCOL_V1_SPEC_2026-04-24.md#memoryrecords-memoryrecord_sources-and-memoryrecord_delete)
defines the request fields, receipts, pagination and scope checks.

Record pages seek by id in the profile's redb index and stop after at most
256 inspected rows. Source pages deduplicate compact index metadata, keeping
at most a page and one lookahead source. Both omit knowledge pages. A
continuation key grants no authority. The server resolves the profile again
on every request. Older hosts can continue negotiating the existing methods.

Versions cover the stored id, kind, source, parent, producer timestamp, title,
abstract, optional body, trust and fingerprint. A read or promotion leaves the
version usable. A content change requires a fresh version before deletion.
The redb writer serializes the comparison, record deletion, vector deletion
and generation update. A successful receipt survives restart. Removing a
mirrored episode leaves its upstream copy available for a future re-ingest.

## Deferred scope

Daily notes are journal files also read and written by consolidation. Editing,
deleting or importing them calls for a journal-specific concurrency and recovery
contract. Long-term entries currently store text with a stable block id. Bulk
import, provenance and server-side entry search need a defined entry format
and merge policy. These operations remain outside this revision.
