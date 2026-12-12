---
name: coder-plan
description: |
  CODER planning phase: Break down tasks, define architecture, create worker assignments.
  Use when: (1) Starting new feature, (2) "plan this", "break down", "create plan",
  (3) "design approach", "architect this", (4) Task involves >3 files,
  (5) Before any multi-file implementation.
---

# CODER Plan Phase

**Schema**: coder-shared ^1.0.0

## Purpose

Break down complex tasks into scoped, executable units for workers.

## When to Use

- New feature implementation
- Changes affecting >3 files
- Architecture decisions needed
- Multiple dependent tasks
- Parallel work distribution

## Process

### 1. Gather Context

Ask:
- "What are we building?"
- "What are the constraints?"
- "What does 'done' look like?"

### 2. Analyze Scope

If scope unknown, run heuristic:
- Search codebase for affected files
- Cap: 25 files, 15s timeout
- Exclude: binaries, node_modules, vendor, >1MB

### 3. Create Task Breakdown

```markdown
## Plan: [Feature Name]

### Context
- **What**: [Description]
- **Constraints**: [Limitations]
- **Criteria**: [Success definition]

### Tasks

| ID | Task | Scope | Type | Deps |
|----|------|-------|------|------|
| T1 | [Description] | [files] | SEQ | - |
| T2 | [Description] | [files] | PAR | - |
| T3 | [Description] | [files] | SEQ | T1,T2 |
```

### 4. Define Each Task

For each task, provide:

```markdown
#### T1: [Task Title]
- **Scope**: [Exact files]
- **Criteria**: [Success definition]
- **Guardrails**: [What NOT to do]

[CODER-STATE v:1.0]
phase: work
task_id: T1
status: pending
scope: [files]
criteria: "[criteria]"
checkpoint: T2
[/CODER-STATE]
```

## Task Types

| Type | Symbol | Meaning |
|------|--------|---------|
| Sequential | SEQ | Must wait for dependencies |
| Parallel | PAR | Can run independently |

## Output

Plan ends with:
1. Task table overview
2. Detailed task assignments with state tokens
3. Dependency graph (if complex)
4. Review checkpoints

## Handoff

Each task includes state token for worker pickup.

Workers receive:
- Scoped file list
- Success criteria
- Guardrails (what not to do)
- Next checkpoint

## Templates

See [../coder-shared/templates/plan-output.md](../coder-shared/templates/plan-output.md)
