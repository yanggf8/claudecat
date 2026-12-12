---
name: coder-work
description: |
  CODER worker execution: Follow assigned task with strict scope boundaries.
  Use when: (1) "execute task", "work on T#", (2) "implement T#", "start task",
  (3) Received task assignment with state token, (4) Need to check scope boundaries.
---

# CODER Work Phase

**Schema**: coder-shared ^1.0.0

## Purpose

Execute scoped tasks within defined boundaries.

## When to Use

- Received task assignment from planner
- Have state token with scope and criteria
- Ready to implement specific unit of work

## Protocol

### 1. Receive Task

Read the state token:
```
[CODER-STATE v:1.0]
phase: work
task_id: T1
status: pending
scope: [files]
criteria: "[what done looks like]"
[/CODER-STATE]
```

### 2. Confirm Scope

Before starting, confirm:
> "Working on T1. Scope: [files]. Criteria: [criteria]. Proceed?"

### 3. Execute

**DO**:
- Only modify files in scope
- Follow existing code patterns
- Meet stated criteria
- Keep changes minimal

**DON'T**:
- Modify files outside scope
- Refactor unrelated code
- Add unrequested features
- Change interfaces without escalation

### 4. Self-Check

Before reporting complete:
- [ ] All scope files addressed
- [ ] Criteria met
- [ ] No out-of-scope changes
- [ ] Code runs without errors

### 5. Report

```markdown
## Task Report: T1

**Status**: Complete
**Changes**:
- [file1.ts]: [What changed]
- [file2.ts]: [What changed]

**Criteria Met**: Yes
**Blockers**: None
**Notes**: [Discoveries, suggestions]

[CODER-STATE v:1.0]
phase: review
task_id: T1
status: complete
scope: [files]
criteria: "[original]"
checkpoint: review
[/CODER-STATE]
```

## Status Values

| Status | Meaning | Next Step |
|--------|---------|-----------|
| Complete | All criteria met | → Review |
| Blocked | Cannot proceed | → Escalate to planner |
| Partial | Some done, rest blocked | → Report + escalate |

## Scope Violations

If you need to modify files outside scope:

1. **Stop** - Don't make the change
2. **Note** - Document what's needed
3. **Escalate** - Report to planner for scope expansion

In Adaptive mode: May expand with audit note in `relaxed: [scope_expanded]`

## Lite Mode

For simple tasks (≤3 files):

```markdown
**T1 Complete**: [Brief description]

[CODER-LITE task:T1 scope:file.ts status:done phase:review criteria:"fix X"]
```

## Templates

See [../coder-shared/templates/work-report.md](../coder-shared/templates/work-report.md)
