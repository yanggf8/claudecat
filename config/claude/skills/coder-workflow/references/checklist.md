# Review Checklist

## Pre-Ship Verification

### Code Quality
- [ ] Code runs without errors
- [ ] All tests pass
- [ ] No linting warnings
- [ ] No TypeScript/type errors
- [ ] No console.log or debug statements left

### Functionality
- [ ] Feature works exactly as requested
- [ ] Edge cases handled
- [ ] Error states handled gracefully
- [ ] Loading states implemented (if applicable)

### Security
- [ ] No hardcoded secrets or credentials
- [ ] Input validation on user data
- [ ] No SQL injection vulnerabilities
- [ ] No XSS vulnerabilities
- [ ] Authentication/authorization checked

### Performance
- [ ] No obvious performance issues
- [ ] No N+1 query problems
- [ ] Large lists paginated or virtualized
- [ ] Images optimized (if applicable)

### Documentation
- [ ] Complex logic has comments
- [ ] Public APIs documented
- [ ] README updated (if needed)

## Quick Commands

```bash
# Run all checks
npm run lint && npm run typecheck && npm run test && npm run build

# Or individually
npm run lint        # Check code style
npm run typecheck   # Check types
npm run test        # Run tests
npm run build       # Verify build
```

## Persona Audit Prompts

Use these prompts for final review:

**Skeptical Senior Developer**:
> "Review this code as a highly skeptical senior developer with 15 years of experience. What subtle bugs, edge cases, or architectural issues do you see?"

**Security Auditor**:
> "Review this for security vulnerabilities. Check for injection attacks, authentication bypasses, data exposure, and OWASP top 10 issues."

**Performance Engineer**:
> "Analyze this code for performance issues. Look for unnecessary re-renders, expensive computations, memory leaks, and inefficient algorithms."

## Common Issues to Watch

| Issue | Check |
|-------|-------|
| Race conditions | Async operations properly awaited? |
| Memory leaks | Event listeners cleaned up? |
| Stale closures | Dependencies in useEffect correct? |
| Null references | Optional chaining where needed? |
| Type coercion | Strict equality (===) used? |
