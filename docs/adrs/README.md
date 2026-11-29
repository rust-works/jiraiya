# Architecture Decision Records

This directory contains the Architecture Decision Records (ADRs) for jiraiya.

These ADRs were written in [omni-dev](https://github.com/rust-works/omni-dev), where the
Jira, Confluence and JFM code began, and were imported with it. They keep their omni-dev
numbers, so the gaps are decisions that stayed with omni-dev; bare `#N` references in them
mean omni-dev issues. A new jiraiya ADR takes the next number after the highest here.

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
| [ADR-0020](adr-0020.md)                                 | ✅ Accepted                              | 2026-04-16 | JFM — A Markdown Dialect for Bidirectional ADF Interchange                                  |
| [ADR-0023](adr-0023.md)                                 | ✅ Accepted                              | 2026-05-10 | Data-Driven ADF Content-Model Schema and Validator                                          |
| [ADR-0024](adr-0024.md)                                 | ✅ Accepted                              | 2026-05-10 | TTL-Bounded In-Memory Cache for Near-Static JIRA Catalogues                                 |
| [ADR-0025](adr-0025.md)                                 | ✅ Accepted                              | 2026-05-10 | Wire ADF Schema Validator into the API Send Path via `ValidatedAdfDocument`                 |
| [ADR-0026](adr-0026.md)                                 | ✅ Accepted                              | 2026-05-10 | Extending the ADF Validator with Quantifiers, Attributes, and Marks                         |
| [ADR-0027](adr-0027.md)                                 | ✅ Accepted                              | 2026-05-10 | Destructive CLI Commands Confirm by Default with `--force` and `--dry-run` Escape Hatches   |
| [ADR-0029](adr-0029.md)                                 | ✅ Accepted                              | 2026-05-12 | JFM ↔ ADF Converter Strategy                                                                |
