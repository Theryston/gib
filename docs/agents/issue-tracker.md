# GitHub Issues

Issues and specs live in GitHub Issues for `Theryston/gib`. Use the `gh` CLI from the repo root. Before the first issue write in a session, check the target with `gh repo view --json nameWithOwner`. Use `--repo Theryston/gib` if the CLI resolves to a different repo.

## Issues

- Create an issue with `gh issue create --title "..." --body-file <file>`. When a skill asks you to publish to the issue tracker, create a GitHub issue.
- Read a ticket with `gh issue view <number> --json number,title,body,labels,comments`.
- List issues with `gh issue list --state open --json number,title,body,labels,comments`. Set `--state`, `--label`, and `--limit` to match the query.
- Comment with `gh issue comment <number> --body-file <file>`.
- Apply or remove labels with `gh issue edit <number> --add-label "<label>"` or `--remove-label "<label>"`.
- When closing with an explanation, post it as a comment, then run `gh issue close <number>`.

## Sub-issues and dependencies

- Link a new sub-issue with `gh issue create --parent <parent> ...`. Link an existing issue with `gh issue edit <parent> --add-sub-issue <child>`.
- Add a blocker when creating the issue with `gh issue create --blocked-by <blocker> ...` or later with `gh issue edit <child> --add-blocked-by <blocker>`.
- An issue is unblocked when every blocker is closed. Count open blockers with `gh issue view <number> --json blockedBy --jq '[.blockedBy.nodes[] | select(.state == "OPEN")] | length'`.
- If the CLI lacks these flags, use `gh api --method POST repos/Theryston/gib/issues/<parent>/sub_issues -F sub_issue_id=<child-db-id>` or `gh api --method POST repos/Theryston/gib/issues/<child>/dependencies/blocked_by -F issue_id=<blocker-db-id>`. Get the numeric database ID with `gh api repos/Theryston/gib/issues/<number> --jq .id`.
- If native links are unavailable, put `Part of #<parent>` and `Blocked by: #<blocker>` at the top of the child issue as applicable.

## Pull requests as a triage surface

**PRs as a request surface: no.**

With the flag set to `yes`, discover open external PRs whose author association is outside `OWNER`, `MEMBER`, and `COLLABORATOR`. Read the body, comments, and diff with `gh pr view <number>`, `gh pr view <number> --comments`, and `gh pr diff <number>`. Use the issue triage labels and states through `gh pr comment`, `gh pr edit`, and `gh pr close`. To resolve a bare `#number` in that workflow, check `gh pr view <number>` and then `gh issue view <number>` if needed.

## Wayfinding operations

- Create a map as an issue with the `wayfinder:map` label. Add decision tickets as sub-issues with the appropriate label, such as `wayfinder:research`, `wayfinder:prototype`, `wayfinder:grilling`, or `wayfinder:task`.
- Use native dependencies for blockers. Query the map's children with `gh api --paginate repos/Theryston/gib/issues/<map>/sub_issues`. In map order, take the first open issue with no assignees and zero open blockers. If native sub-issues are unavailable, keep the child links in a task list in the map body.
- Claim the ticket with `gh issue edit <number> --add-assignee @me`. To resolve it, post the answer as a comment, close the ticket, then add a summary and link to the map's **Decisions so far** section.
