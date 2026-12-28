---
name: coder-workflow
description: |
  Structured 5-step workflow for effective Claude Code usage: Configure, Outline, Deploy, Extend, Review.
  Use when: (1) Starting a new project with Claude Code, (2) User asks about CODER workflow,
  (3) Setting up project structure for AI-assisted development, (4) User wants to improve their
  Claude Code productivity, (5) User asks "how should I structure my project".
---

# CODER Workflow v1.0.0

> **Schema**: See [../coder-shared/SKILL.md](../coder-shared/SKILL.md) for canonical templates.

## Overview

A Plan + Worker workflow system for Claude Code development lifecycle.

```
┌─────────────┐     ┌─────────────┐     ┌─────────────┐
│ /coder-plan │────▶│ /coder-work │────▶│/coder-review│
│  (Planner)  │     │  (Worker)   │     │ (Reviewer)  │
└─────────────┘     └─────────────┘     └─────────────┘
```

## Quick Reference

```
C → Configure: CLAUDE.md with stack, structure, success criteria
O → Outline:   /coder-plan for task breakdown
D → Deploy:    Parallel workers via /coder-work
E → Extend:    Custom commands in .claude/commands/
R → Review:    /coder-review before commit
```

## Phase Skills

| Phase | Skill | When to Use |
|-------|-------|-------------|
| Plan | `/coder-plan` | New feature, >3 files, architecture decisions |
| Work | `/coder-work` | Executing scoped task from plan |
| Review | `/coder-review` | Pre-commit validation, quality gates |

## Mode Selection

| Mode | Guardrails | When |
|------|------------|------|
| **Full** | All enforced | New projects, complex features |
| **Adaptive** | Warnings only | Existing projects, quick iterations |
| **Minimal** | Scope check only | Simple fixes |
| **Bypass** | None | `(no-coder)` in the message |

## Workflow

```
Task received
     │
     ▼
Scope known? ──No──▶ Ask or heuristic scan
     │
    Yes
     │
     ▼
≤3 files? ──Yes──▶ Lite mode (no plan required)
     │
    No
     │
     ▼
/coder-plan ──▶ /coder-work ──▶ /coder-review ──▶ Commit
```

## State Tokens

**Full** (>3 files):
```
[CODER-STATE v:1.0]
phase: work
task_id: T1
status: pending
scope: [files]
criteria: "success definition"
[/CODER-STATE]
```

**Lite** (≤3 files):
```
[CODER-LITE task:T1 scope:file.ts status:done phase:work criteria:"fix X"]
```

## Triggers

| Phrase | Action |
|--------|--------|
| "plan this", "break down" | → /coder-plan |
| "execute T#", "work on T#" | → /coder-work |
| "review this", "before commit" | → /coder-review |

**Escape**: Include `(no-coder)` to bypass detection.

## Resources

- **Templates**: [../coder-shared/templates/](../coder-shared/templates/)
- **CLAUDE.md template**: [references/claude-md-template.md](references/claude-md-template.md)
- **Review checklist**: [references/checklist.md](references/checklist.md)
