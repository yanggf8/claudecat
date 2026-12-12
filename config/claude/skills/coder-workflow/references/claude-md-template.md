# CLAUDE.md Template

## Minimal Template

```markdown
# Project Name

## Tech Stack
- Language: [e.g., TypeScript, Python]
- Framework: [e.g., Next.js, FastAPI]
- Database: [e.g., PostgreSQL, MongoDB]

## Directory Structure
- `src/` - Source code
- `tests/` - Test files
- `docs/` - Documentation

## Commands
- `npm run dev` - Start development server
- `npm run test` - Run tests
- `npm run build` - Production build
- `npm run lint` - Run linter

## Success Criteria
- All tests pass
- No lint errors
- Feature works as specified
```

## Extended Template

```markdown
# Project Name

## Overview
Brief description of what this project does.

## Tech Stack
- **Language**: TypeScript 5.x
- **Runtime**: Node.js 20+
- **Framework**: Next.js 14 (App Router)
- **Database**: PostgreSQL with Prisma ORM
- **Testing**: Vitest + Playwright
- **Styling**: Tailwind CSS

## Directory Structure
```
src/
├── app/           # Next.js app router pages
├── components/    # React components
├── lib/           # Utility functions
├── services/      # Business logic
└── types/         # TypeScript types
```

## Commands
| Command | Description |
|---------|-------------|
| `npm run dev` | Start dev server on :3000 |
| `npm run build` | Production build |
| `npm run test` | Run unit tests |
| `npm run test:e2e` | Run E2E tests |
| `npm run lint` | ESLint check |
| `npm run typecheck` | TypeScript check |

## Coding Standards
- Use functional components with hooks
- Prefer named exports over default
- Keep components under 200 lines
- Write tests for business logic

## Success Criteria
- [ ] All tests pass (`npm run test`)
- [ ] No TypeScript errors (`npm run typecheck`)
- [ ] No lint warnings (`npm run lint`)
- [ ] Build succeeds (`npm run build`)
- [ ] Feature matches specification

## Notes
- Never commit `.env` files
- Run `npm run db:migrate` after schema changes
- Check CI status before merging
```

## Domain-Specific Additions

### For API Projects
```markdown
## API Conventions
- REST endpoints in `src/api/`
- Use Zod for request validation
- Return consistent error format: `{ error: string, code: number }`

## Authentication
- JWT tokens in Authorization header
- Refresh tokens stored in httpOnly cookies
```

### For Monorepos
```markdown
## Packages
- `packages/core` - Shared utilities
- `packages/ui` - Component library
- `apps/web` - Main web application
- `apps/api` - Backend service

## Cross-Package Commands
- `npm run build -w packages/core` - Build specific package
- `npm run test --workspaces` - Test all packages
```
