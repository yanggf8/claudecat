---
name: coder-shared
description: |
  Internal shared templates and schemas for CODER workflow. Not user-invocable.
  Referenced by coder-plan, coder-work, coder-review skills.
---

# CODER Shared Definitions

**Version**: 1.0.0
**Updated**: 2025-01-19

## Templates

| Template | Purpose |
|----------|---------|
| [state-token.md](templates/state-token.md) | Full & Lite token formats |
| [scope-lock.md](templates/scope-lock.md) | Scope detection protocol |
| [plan-output.md](templates/plan-output.md) | Plan phase output format |
| [work-report.md](templates/work-report.md) | Worker report format |
| [review-output.md](templates/review-output.md) | Review output format |

## Version History

### 1.0.0 (2025-01-19)
- Initial stable release
- Full and Lite token variants with version marker
- Hybrid trigger detection with (no-coder) escape
- Scope heuristic: 25 files, 15s, full exclusions
- Stack-agnostic quality gates with custom config support
- Audit logging for Adaptive/Minimal relaxations
- Git hook and PR template integration

## Compatibility

Skills declaring `coder-shared ^1.0.0` are compatible with:
- Full tokens with `v:1.0`
- Lite tokens with phase and criteria fields
- Relaxation audit logging
