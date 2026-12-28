# Architecture Decision Records

This directory contains the Architecture Decision Records (ADRs) for jiraiya.

These decisions were made in [omni-dev](https://github.com/rust-works/omni-dev), where the
Jira, Confluence and JFM code began. Most were imported with the code; bare `#N` references
in those mean omni-dev issues. ADR-0000, ADR-0002, ADR-0009 and ADR-0010 were restated for
jiraiya afterwards. A new jiraiya ADR takes the next number after the highest here.

The imported ADRs first kept their omni-dev numbers, which left gaps. They were
[renumbered](#renumbering) into one sequence.

An ADR is a short document that captures a single significant architectural or design decision
along with its context and consequences. ADRs give current and future contributors a way to
understand *why* the system is shaped the way it is, not just *how* it works.

For more background on the practice, see
[Documenting Architecture Decisions](https://cognitect.com/blog/2011/11/15/documenting-architecture-decisions)
by Michael Nygard.

## Status Legend

| Emoji | Status     | Meaning                                       |
|-------|------------|-----------------------------------------------|
| 🟡    | Proposed   | Under discussion, not yet agreed upon         |
| ✅    | Accepted   | Agreed and in effect                          |
| ❌    | Deprecated | No longer applies                             |
| 🔄    | Superseded | Replaced by a newer ADR                       |
| ➡️    | Relocated  | Moved to another project; the decision stands |

## Inventory

| ADR                                                     | Status                                  | Date       | Title                                                                                       |
|---------------------------------------------------------|-----------------------------------------|------------|---------------------------------------------------------------------------------------------|
| [ADR-0000](adr-0000.md)                                 | ✅ Accepted                              | 2026-02-10 | Use Architecture Decision Records                                                           |
| [ADR-0001](adr-0001.md)                                 | ✅ Accepted                              | 2026-04-16 | JFM — A Markdown Dialect for Bidirectional ADF Interchange                                  |
| [ADR-0002](adr-0002.md)                                 | ✅ Accepted                              | 2026-04-21 | MCP Server via Second Binary with `rmcp`                                                    |
| [ADR-0003](adr-0003.md)                                 | ✅ Accepted                              | 2026-05-10 | Data-Driven ADF Content-Model Schema and Validator                                          |
| [ADR-0004](adr-0004.md)                                 | ✅ Accepted                              | 2026-05-10 | TTL-Bounded In-Memory Cache for Near-Static JIRA Catalogues                                 |
| [ADR-0005](adr-0005.md)                                 | ✅ Accepted                              | 2026-05-10 | Wire ADF Schema Validator into the API Send Path via `ValidatedAdfDocument`                 |
| [ADR-0006](adr-0006.md)                                 | ✅ Accepted                              | 2026-05-10 | Extending the ADF Validator with Quantifiers, Attributes, and Marks                         |
| [ADR-0007](adr-0007.md)                                 | ✅ Accepted                              | 2026-05-11 | Destructive CLI Commands Confirm by Default with `--force` and `--dry-run` Escape Hatches   |
| [ADR-0008](adr-0008.md)                                 | ✅ Accepted                              | 2026-05-12 | JFM ↔ ADF Converter Strategy                                                                |
| [ADR-0009](adr-0009.md)                                 | ✅ Accepted                              | 2026-09-27 | `<NAME>_FILE` for Every Secret Environment Variable                                         |
| [ADR-0010](adr-0010.md)                                 | ✅ Accepted                              | 2026-09-30 | Fetch Secrets On Demand with `<NAME>_COMMAND`                                               |
| [ADR-0011](adr-0011.md)                                 | ✅ Accepted                              | 2026-11-30 | Hide the Windows Secret Prompt Through `windows-sys`                                        |
| [ADR-0012](adr-0012.md)                                 | ✅ Accepted                              | 2026-12-15 | Pass Server and Data Center Rich Text Through as It Is                                      |
| [ADR-0013](adr-0013.md)                                 | ✅ Accepted                              | 2026-12-26 | Refuse a Jira Write That Would Revert a Change Made Since the Read                          |
| [ADR-0014](adr-0014.md)                                 | ✅ Accepted                              | 2026-12-27 | Store Confluence Comments as One Immutable File per Fact                                    |
| [ADR-0015](adr-0015.md)                                 | ✅ Accepted                              | 2026-12-28 | Files Named by Document Content Are Untrusted                                               |

## Renumbering

The ADRs were renumbered once, in [#893](https://github.com/rust-works/jiraiya/issues/893).
Issues, pull requests, commit messages and releases from before that use the old numbers.
omni-dev's own ADRs keep theirs. ADR-0000 did not change.

A later ADR may take one of the old numbers again. In a reference from before the renumbering,
the number still means the ADR shown here.

| Old number | Now                     |
|------------|-------------------------|
| 0020       | [ADR-0001](adr-0001.md) |
| 0021       | [ADR-0002](adr-0002.md) |
| 0023       | [ADR-0003](adr-0003.md) |
| 0024       | [ADR-0004](adr-0004.md) |
| 0025       | [ADR-0005](adr-0005.md) |
| 0026       | [ADR-0006](adr-0006.md) |
| 0027       | [ADR-0007](adr-0007.md) |
| 0029       | [ADR-0008](adr-0008.md) |
| 0089       | [ADR-0009](adr-0009.md) |
| 0090       | [ADR-0010](adr-0010.md) |
| 0091       | [ADR-0011](adr-0011.md) |
