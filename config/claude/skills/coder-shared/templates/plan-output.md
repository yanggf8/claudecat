# Plan Output Template

## Format

```markdown
## Plan: [Feature Name]

### Context
- **What**: [Description of feature/task]
- **Constraints**: [Limitations, requirements]
- **Criteria**: [Success definition]

### Tasks

| ID | Task | Scope | Type | Deps |
|----|------|-------|------|------|
| T1 | [Description] | [files] | SEQ/PAR | - |
| T2 | [Description] | [files] | SEQ/PAR | T1 |

### Task Details

#### T1: [Task Title]
- **Scope**: [Exact files to modify]
- **Criteria**: [What "done" looks like]
- **Guardrails**: [What NOT to do]

[CODER-STATE v:1.0]
phase: work
task_id: T1
status: pending
scope: [files]
criteria: "[success criteria]"
checkpoint: T2
[/CODER-STATE]
```

## Task Types

| Type | Meaning |
|------|---------|
| SEQ | Sequential - must wait for dependencies |
| PAR | Parallel - can run independently |

## Handoff

Each task detail ends with state token for worker assignment.
