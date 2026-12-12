# Work Report Template

## Format

```markdown
## Task Report: T[#]

**Status**: Complete | Blocked | Partial
**Changes**:
- [file1.ts]: [What was changed]
- [file2.ts]: [What was changed]

**Criteria Met**: Yes | No (explain)
**Blockers**: None | [Description]
**Notes**: [Discoveries, suggestions for planner]

[CODER-STATE v:1.0]
phase: review
task_id: T1
status: complete
scope: [files]
criteria: "[original criteria]"
checkpoint: review
[/CODER-STATE]
```

## Lite Report

For simple tasks (≤3 files):

```markdown
**T1 Complete**: Fixed typo in auth.ts line 42.

[CODER-LITE task:T1 scope:auth.ts status:done phase:review criteria:"fix typo"]
```

## Status Definitions

| Status | Meaning |
|--------|---------|
| Complete | All criteria met |
| Blocked | Cannot proceed, needs input |
| Partial | Some criteria met, rest blocked |

## Handoff

Report transitions state to `phase: review` for validation.
