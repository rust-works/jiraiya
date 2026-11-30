# Architecture Decision Records

This directory contains the Architecture Decision Records (ADRs) for jiraiya.

These decisions were made in [omni-dev](https://github.com/rust-works/omni-dev), where the
Jira, Confluence and JFM code began. They keep their omni-dev numbers, so the gaps are
decisions that stayed with omni-dev. Most were imported with the code; bare `#N` references
in those mean omni-dev issues. ADR-0000, ADR-0021, ADR-0089 and ADR-0090 were restated for
jiraiya afterwards. A new jiraiya ADR takes the next number after the highest here.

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
| [ADR-0020](adr-0020.md)                                 | ✅ Accepted                              | 2026-04-16 | JFM — A Markdown Dialect for Bidirectional ADF Interchange                                  |
| [ADR-0021](adr-0021.md)                                 | ✅ Accepted                              | 2026-04-21 | MCP Server via Second Binary with `rmcp`                                                    |
| [ADR-0023](adr-0023.md)                                 | ✅ Accepted                              | 2026-05-10 | Data-Driven ADF Content-Model Schema and Validator                                          |
| [ADR-0024](adr-0024.md)                                 | ✅ Accepted                              | 2026-05-10 | TTL-Bounded In-Memory Cache for Near-Static JIRA Catalogues                                 |
| [ADR-0025](adr-0025.md)                                 | ✅ Accepted                              | 2026-05-10 | Wire ADF Schema Validator into the API Send Path via `ValidatedAdfDocument`                 |
| [ADR-0026](adr-0026.md)                                 | ✅ Accepted                              | 2026-05-10 | Extending the ADF Validator with Quantifiers, Attributes, and Marks                         |
| [ADR-0027](adr-0027.md)                                 | ✅ Accepted                              | 2026-05-10 | Destructive CLI Commands Confirm by Default with `--force` and `--dry-run` Escape Hatches   |
| [ADR-0029](adr-0029.md)                                 | ✅ Accepted                              | 2026-05-12 | JFM ↔ ADF Converter Strategy                                                                |
| [ADR-0089](adr-0089.md)                                 | ✅ Accepted                              | 2026-09-27 | `<NAME>_FILE` for Every Secret Environment Variable                                         |
| [ADR-0090](adr-0090.md)                                 | ✅ Accepted                              | 2026-09-30 | Fetch Secrets On Demand with `<NAME>_COMMAND`                                               |
| [ADR-0091](adr-0091.md)                                 | ✅ Accepted                              | 2026-11-30 | Hide the Windows Secret Prompt Through `windows-sys`                                        |
