# Review commands

Use `oy review` from the Git worktree or jj workspace you are reviewing. For a remote review, pass its URL with `-t` from any directory.

Oyo resolves the current workspace and review target. It then reads or writes the saved review for that target.

## Saved review database

Oyo saves local review state in one SQLite database per workspace:

```text
<data>/oyo/reviews/<workspace>/review.db
```

Remote reviews use a canonical target identity instead of a local workspace. See [remote diffs](./REMOTE_DIFFS.md) for supported URLs, authentication and storage behaviour.

If Oyo cannot read a saved comment, for example because a newer version wrote it, it shows how many it could not read and leaves them unchanged. The rest of the review works as normal. `oy review abandon` still deletes them.

Use `--json` when a script needs stable output.

## Choose where Oyo saves the database

By default, Oyo uses the platform app data directory.

Set a different directory in config:

```toml
[review]
dir = ".oyo/reviews"
```

Oyo uses these path rules:

- unset `review.dir` uses the platform app data directory
- relative `review.dir` resolves from the current workspace root
- absolute `review.dir` is used as-is
- `--review-dir` overrides config

Set a different directory for one run:

```sh
oy --review-dir .oyo/reviews
```

Disable persisted review state:

```sh
oy --no-review-persist
```

## Show reviews

`oy review` is the same as `oy review log`.

```sh
oy review
oy review log
oy review --json
oy review log --json
```

`log` lists saved reviews for the current target. It hides saved reviews with no comments.

Use `status` to show comments for the current target:

```sh
oy review status
oy review status --json
```

Plain `status` hides the internal database path and shows comment IDs. `status --json` includes the database path and stable fields for scripts:

```json
{
  "workspaceRoot": "/repo-worktree",
  "target": "@  feature",
  "label": "@  feature",
  "pr": null,
  "diffFingerprint": "abc123",
  "reviewKey": "jj:change:...",
  "reviewDir": "...",
  "reviewDb": ".../review.db",
  "commentCount": 3,
  "comments": [
    {
      "id": 1,
      "subject": "src/lib.rs",
      "location": "R42",
      "preview": "Handle empty input."
    }
  ]
}
```

## Use remote review targets

Pass a supported review, commit or comparison URL with `-t`:

```sh
oy review status -t https://github.com/owner/repo/pull/123
oy review comment -t https://github.com/owner/repo/pull/123
```

These commands manage saved comments. Use `oy review pull -t <review-url>` and `oy review push -t <review-url>` to synchronize provider discussions from any directory. Commit and comparison URLs have no review identity, so provider synchronization is unavailable for those targets. See [remote diffs](./REMOTE_DIFFS.md) for revision checks, replies and retry behaviour.

## Use Git and jj review targets

A review target follows the current VCS.

In Git, every review command prefers the current branch's existing local pull request review. It falls back to the working tree:

```sh
oy review status
oy review comment
oy review status -t @
oy review comment -t @
```

Oyo derives the default from the current branch and local review database. It does not store an active target or contact the provider.

Use staged changes:

```sh
oy --staged
oy --staged review status
```

Use a commit, branch, ref, commit hash or range:

```sh
oy feature
oy --range main...feature
oy review status -t HEAD
oy review status -t feature
oy review status -t a1b2c3d
oy review status -t main..feature
oy review status -t main...feature
oy review status -t development...feature
oy review comment -t development...feature
```

Use `base...feature` for a pull request-shaped review. The base can be any branch. The 3-dot form compares the feature branch from its merge base with the base branch.

Oyo stores the branch label and the resolved commits. If the branch moves, Oyo can still load the latest saved comments for that branch review.

Pull, read, resolve and push use the same PR-aware default. Use `--json` to check `reviewKey`, `label` and `pr`. Use `-t/--target` to pin a target for scripts and agents.

In jj, review commands and `oy` default to `@` unless `@` has exactly one bookmark. If `@` has one bookmark, Oyo treats that bookmark like a branch and opens the bookmark stack.

```sh
oy
oy review status
oy review comment
```

Force the current jj change with `@`:

```sh
oy @
oy review status @
oy review comment @
```

Use a bookmark like a Git branch:

```sh
oy feature
oy review status feature
oy review comment feature
```

Use a change ID, commit ID or revset when you need an exact jj target:

```sh
oy znkkqopx
oy '@-..@'
oy 'trunk()..@'
oy review status @-
oy review status 'trunk()..@'
oy review comment 'trunk()..@'
```

For multi-change jj revsets, Oyo expands the revset and shows the latest saved comments for each change ID.

Branches, bookmarks and worktrees are labels, not diff fingerprints. Oyo stores reviews under a stable review key, such as a jj change ID, Git branch target or Git worktree root.

## Worktrees and workspaces

Oyo scopes reviews to the workspace you run it from.

For Git, this means the current worktree root. Two Git worktrees that share a repository are separate review contexts.

For jj, this means the current workspace root. Two jj workspaces are separate review contexts.

Relative review directories also resolve from that workspace root.

```sh
cd ~/repo-feature
oy review status
```

This shows the review for `~/repo-feature`, not another worktree.

## Use the TUI for a review target

Open Oyo with the default diff target:

```sh
oy
```

Open a Git branch, jj bookmark or jj revset:

```sh
oy feature
oy --range main...feature
oy 'trunk()..@'
```

When you pass a target, the TUI uses the same target rules as the CLI. Saved comments load from the stable review key, even when the current diff fingerprint has changed.

Press `g r` to mark the current file as reviewed or unreviewed. Reviewed files show a green `✓` in the file sidebar. The mark persists across restarts and clears when that file's diff changes.

### Hide reviewed files

Incremental review is off by default. To turn it on for one session, open the command palette with `ctrl-p` and select `Enable incremental review`. Select `Disable incremental review` to turn it off. Turning it off shows every file again and keeps the file you have open, your file filter and your review marks.

To start every saved review with it on, set it in your config:

```toml
[review]
incremental = true
```

If you previously enabled this under `[experimental]`, replace `[experimental].incremental_review` with `[review].incremental`. The old setting is no longer read.

The command palette changes it for the current session only. It does not change your config, so Oyo goes back to your config setting next time it starts, or when you open another diff from history or `oy ctl`.

The action has no default key. To add one, bind `toggle_incremental_review`:

```toml
[keybindings.normal]
toggle_incremental_review = ["g i"]
```

It works in saved reviews. It does nothing with `--no-review-persist`, and the key shows a warning instead.

When it is on:

- `g r` marks the current file as reviewed, hides it and opens the next file you have not reviewed
- the file sidebar, file filter, quick file search, next and previous file, and hunk navigation skip reviewed files
- a reviewed file comes back when Oyo reloads it and its diff has changed
- when you have reviewed every file, Oyo shows `All files reviewed.`

To see reviewed files again, open the command palette with `ctrl-p` and select `Show reviewed files`. You can also click `Show reviewed files` on the `All files reviewed.` screen. Select `Hide reviewed files` to hide them again. Press `g r` on a reviewed file to unmark it.

Hiding a file does not change its comments, its export or its saved review mark.

Known limitations:

- Oyo shows a file until its content has loaded and it can check the review mark. When a large review opens or refreshes, reviewed files can appear for a moment. If you select one before its content loads, Oyo may move you to the next file when the content arrives.
- With `ui.watch = false`, a reviewed file that changes on disk stays hidden until you press `R` to refresh.
- The `All files reviewed.` screen still has a file behind it, the one named in its `g r unmark` hint. Keys that act on the current file act on that file, including adding a comment, opening it in your editor with `o` and moving between steps or hunks.
- Oyo checks the full content of every reviewed file each time it builds the file list, and does not cache the result. Very large reviews may draw more slowly.

Review cards in unified and split mode show `ia edit`, `ra reply`, `xa delete` and so on. Thread roots also show `va resolve`; reply cards do not because resolved state belongs to the thread. Every inline comment can have replies. Local replies stay in Oyo; replies to pulled provider comments sync to their provider thread. Replies render as a flat chronological thread, linked by a connector between cards. Resolved root cards show `unresolve` instead of `resolve`. Pull request conversation cards do not show resolve actions.

Use the comments sidebar to read and move through comments. Use the comment picker to search comments and jump to one:

```sh
ctrl-shift-c
```

In normal mode you can also press `g c`.

Use the sidebar overflow menu to pull or push remote comments. If there is more than one remote, Oyo opens a remote picker. The footer shows sync progress while pull or push runs.

## Comments

Use `comment` to read full comment bodies for the current target:

```sh
oy review comment
oy review comment --json
```

Pass a target to read comments for a branch, bookmark, commit, change ID or range:

```sh
oy review comment feature
oy review comment main...feature
oy review comment @
oy review comment 'trunk()..@'
```

Use the short ID from `oy review` to open a saved review:

```sh
oy review
oy review comment a
```

Add a line comment:

```sh
oy review comment new --file src/lib.rs --new-line 42 --body "Handle empty input."
```

Add an old-side line comment:

```sh
oy review comment new --file src/lib.rs --old-line 40 --body "This removal changes behaviour."
```

Add a file-level comment:

```sh
oy review comment new --file assets/logo.png --file-level --body "Check this asset size."
```

Pass author details when the comment should show an agent or a different local user:

```sh
oy review comment new \
  --file src/lib.rs \
  --new-line 42 \
  --body "Handle empty input." \
  --author-type agent \
  --author-name "Agent name" \
  --author-email "agent@example.com" \
  --author-username agent
```

Use `--author-email` or repeat `--author-username`. Pass `provider=username` only when you need a provider-specific identity.

Agents can set their identity once per session instead of passing flags every time.

```sh
export OYO_REVIEW_AUTHOR_TYPE=agent
export OYO_REVIEW_AUTHOR_NAME="Agent name"
export OYO_REVIEW_AUTHOR_EMAIL="agent@example.com"
export OYO_REVIEW_AUTHOR_USERNAME=agent
```

Filter the task list:

```sh
oy review status --unresolved
oy review status --outdated
oy review status --no-outdated
oy review status --unresolved --outdated
oy review status --id 7 --json
oy review status --since 1783478786 --json
oy review comment --unresolved
oy review comment --outdated
oy review comment --no-outdated
oy review comment --unresolved --outdated
oy review comment --id 7
oy review comment --since 1783478786 --json
oy review comment --author-type human
oy review comment --author ada
```

### Understand outdated comments

When the diff changes, Oyo tries to move each comment with its anchored code. A comment follows the code without a warning when Oyo can re-anchor it safely. Oyo marks the comment outdated only when the anchored line changed or vanished. Outdated comments are hidden from live inline overlays.

Both `status` and `comment` support these filters:

- `--outdated` shows only outdated comments
- `--no-outdated` hides outdated comments
- `--unresolved` excludes outdated comments by default because a stale anchor is not actionable
- `--unresolved --outdated` shows comments that are both unresolved and outdated

`commentCount` reflects the active filters. Human comment blocks show `Status: unresolved (outdated)` when both states apply.

Press `g o` or choose Outdated comments from the command palette to open the dedicated tab. Clicking an outdated comment in the sidebar opens the same tab and focuses that comment. Each card shows the original file and line, comment body and captured anchor snapshot. You can edit, resolve, reopen or delete comments from this view.

`--since` returns comments changed at or after the Unix timestamp. JSON output includes `changeType` as `added`, `updated` or `removed`. An outdated-state transition appears as `updated`. A deleted comment appears as `removed`.

Reply to a local or pulled inline comment. Pulled provider threads also accept replies when their display anchor is outdated or unavailable:

```sh
oy review comment reply 1 --body "Fixed in the latest change."
oy review comment reply -t feature 1 --body "Fixed in the latest change." --json
```

The new comment keeps the parent anchor and thread. Replies to local inline comments stay local. `oy review push` posts replies to pulled provider comments in that review thread. Conversation and file-level comments use their existing actions instead.

Edit or remove a comment:

```sh
oy review comment edit 1 --body "Handle empty input before parsing."
oy review comment rm 1 --yes
```

Pass a target when the comment belongs to a saved branch, bookmark or range review:

```sh
oy review comment edit main...feature 1 --body "Handle empty input before parsing."
oy review comment rm main...feature 1 --yes
```

Removing a thread root also removes its editable replies. Oyo asks for confirmation in the TUI and reports the reply count in the CLI. Removing a reply leaves its parent and siblings unchanged.

Resolve or unresolve a comment:

```sh
oy review comment resolve 1
oy review comment unresolve 1
```

`reopen` is kept as an alias for agents that already use it. Resolve or reopen the parent comment; replies inherit the thread state and cannot be resolved separately.

If Oyo cannot save a change, `comment new`, `reply`, `edit`, `rm`, `resolve`, `unresolve` and `apply` exit with status 1. They print the error to standard error and no JSON to standard output. The saved review stays as it was.

## Push and pull provider comments

Push and pull sync the local review with the matching pull request or merge request. A review URL can identify that request without a local checkout. Use the URL with `-t` for pull, push and comment commands. See [remote review synchronization](./REMOTE_DIFFS.md#sync-review-discussions) for revision checks and recovery after failed writes.

Oyo supports GitHub, GitLab, Codeberg and self-hosted Forgejo. Authenticate `gh` for GitHub, `glab` for each GitLab host, `cb` for Codeberg or `fj` for each self-hosted Forgejo host before you run these commands.

`oy review status`, `oy review log`, `oy review comment` and the TUI read the local database. Remote comments appear after you pull them.

Oyo finds the remote from the current branch upstream, then falls back to `origin`. Pass a remote name when you want another remote.

Use the pull request or merge request number when branch names differ, such as for a fork checked out as `pr-7241`:

```sh
oy review pull 7241
oy review pull 7241 -t origin/main...pr-7241
oy review pull 7241 origin -t origin/main...pr-7241
```

Use `--pr 7241` instead of the positional number when it makes a script clearer. The number identifies the remote request. `--target` selects the local diff and Oyo checks that its head matches the remote request.

Oyo links the local review to the provider, repository and request number. Later syncs reuse that link:

```sh
oy review pull
oy review push
```

Without a saved identity or explicit number, Oyo resolves the current Git branch, range head or jj bookmark. Existing target forms remain available:

```sh
oy review pull main...feature
oy review push main...feature origin
```

If Oyo cannot find one matching pull request or merge request, it stops with an error.

### If a save or a connection fails

If Oyo cannot save the review, `pull` and `push` print the reason and exit with an error. With `--json`, `ok` is `false`, `saveError` holds the reason, and `created`, `updated`, `deleted` and `threadsUpdated` count what reached the provider. `push` sends nothing if the save fails before it starts, in the TUI too.

If a pull stops partway through, `pulled` counts only comments saved before the failure. Fix the storage problem and pull again. TUI Sync stops before pushing if a pull cannot be saved.

If a change was not sent, or may not have arrived, `push` exits with an error and sets `ok` to `false`. The warnings name each change. Successful posts stay linked. A warning about a change that was sent does not make `push` fail.

To correct a comment that the provider rejected from a checkout, edit it in the TUI and push from the TUI. After `oy review comment edit`, or an edit in the TUI, `oy review push` can still send the old text. In a review opened by URL, `oy review comment edit` and `oy review push` send the corrected text.

Oyo records each new comment and reply before it sends it. If the review could not be saved afterwards, run `push` again: Oyo links the posted comments and does not post them again.

If the connection fails or times out after a comment may have reached the provider, or Oyo is stopped at that moment, Oyo holds the comment and shows a warning. Pull and check the provider. If the comment is there, remove your unsent copy. If it is not, remove your copy, write it again and push.

If an entry in this record is damaged, Oyo warns with a count, skips the entry and leaves it unchanged. If the entry is for a comment that is not linked yet, Oyo holds that comment in the same way.

GitHub uses `gh`. GitLab uses the matching host from `glab` configuration. Forgejo calls the host API with the token saved by `cb` or `fj`. Self-hosted Forgejo is live-verified. Self-hosted GitLab uses `glab` multi-host support but has not been live-verified.

Custom providers use the provider command contract in config.

### Provider command contract

Oyo owns the provider interface. Provider tools return Oyo-shaped JSON.

Built-in adapters can call provider CLIs and APIs directly. Custom providers are configured under `[review.providers.<id>]`.

Minimum provider commands are:

- `whoami`
- `pr_find`
- `pr_get`
- `comments_list`
- `comments_create`
- `comments_update`
- `comments_delete`

`whoami` returns the authenticated provider user:

```json
{
  "username": "ada",
  "name": "Ada Lovelace",
  "avatarUrl": "https://example.com/ada.png"
}
```

`pr_get` returns pull request metadata:

```json
{
  "provider": "example",
  "remote": "origin",
  "repo": "owner/name",
  "number": 123,
  "title": "Add parser",
  "url": "https://git.example.com/owner/name/pulls/123",
  "baseBranch": "main",
  "headBranch": "feature",
  "baseCommit": "abc",
  "headCommit": "def"
}
```

`comments_list` returns comments:

```json
{
  "comments": [
    {
      "providerCommentId": "123",
      "providerThreadId": "456",
      "author": {
        "name": "Ada Lovelace",
        "username": "ada",
        "usernames": { "example": "ada" },
        "avatarUrl": "https://example.com/ada.png"
      },
      "file": "src/lib.rs",
      "kind": "line",
      "side": "new",
      "newRange": { "start": 42, "end": 42 },
      "body": "Handle empty input.",
      "createdAt": "2026-07-08T12:34:56Z",
      "updatedAt": "2026-07-08T12:34:56Z",
      "canEdit": false
    }
  ]
}
```

Mutation commands read the same Oyo-shaped JSON from standard input.

See [provider config](./CONFIG.md#provider-command-interface).

### What `pull` imports

Oyo imports all inline file and line comments. GitLab pull also imports every non-system discussion note. Forgejo pull imports review comments and pull request conversation comments.

For GitHub conversation comments, Oyo imports comments from you, the pull request author, requested reviewers and people who submitted a review. It skips other GitHub conversation comments to keep bot and drive-by comments out of the local review.

Other users' comment bodies are read-only. GitHub, GitLab and Forgejo inline comments import their review thread's resolved state. Forgejo exposes resolved state as read-only, so Oyo cannot change it remotely.

### What `push` sends

Oyo sends comment changes only for comments you can edit.

For your comments, push can:

- create new inline comments
- reply in local inline threads and pulled provider review threads
- create new pull request or merge request comments
- update comments that already exist on the provider
- delete comments you removed locally
- resolve or unresolve linked provider review threads when the provider API supports it

Resolve changes are sent once per review thread. Forgejo has no review-thread resolve endpoint. A Forgejo resolve attempt produces a warning and makes `push` exit with an error. It does not block other push changes. Pull request conversation comments and local-only comments keep their resolved state locally because they have no provider review thread.

### Pull request and merge request comments in the TUI

Oyo uses PR and pull request for GitHub and Forgejo. It uses MR and merge request for GitLab.

Pull request or merge request comments appear in the comments sidebar with this format:

```text
Bob, 10s ago - Pull request title
```

Click a pull request comment to open the pull request comments view. Oyo does not show these comments inside file diffs.

The pull request comments view lists comments in time order. Use `m` or the add row at the end to add a new pull request comment. Oyo only shows the add row when the current review is linked to a pull request.

Editable comments show `ia edit`, `ib edit` and so on. They also show `xa delete`, `xb delete` and so on. Press or click the edit action, or click the card, to edit the comment. Read-only comments do not show edit or delete actions.

Use the reply action under a pull request conversation comment to quote it in a new comment. Oyo uses Markdown blockquotes for the quoted text.

Every inline comment shows a separate `ra reply` action. This opens an empty reply editor and keeps the saved reply in a flat chronological thread under its parent. Local replies stay local. Replies to pulled provider comments sync into the same review thread.

## Export comments

Export comments to Markdown:

```sh
oy review export
oy review export feature --output review.md
```

Export comments to JSON:

```sh
oy review export --format json > comments.json
oy review export feature --format json --output comments.json
```

## Apply comments

Use `apply` to add or update comments from a file:

```sh
oy review comment apply comments.json
```

Use `-` to read JSON from standard input:

```sh
cat comments.json | oy review comment apply -
```

Use a revision before the file when the comments belong to a specific target:

```sh
oy review comment apply feature comments.json
```

Use this JSON shape for inline comments:

```json
{
  "version": 1,
  "comments": [
    {
      "file": "src/lib.rs",
      "kind": "line",
      "side": "new",
      "newRange": { "start": 42, "end": 42 },
      "author": {
        "name": "Ada Lovelace",
        "email": "ada@example.com",
        "usernames": {
          "github": "ada"
        }
      },
      "canEdit": true,
      "resolved": false,
      "createdAt": 1783478786,
      "updatedAt": 1783478786,
      "body": "Handle empty input before parsing."
    }
  ]
}
```

Use `kind: "pr"` for pull request comments. Pull request comments do not need a file or line anchor when Oyo creates them from the TUI.

Oyo assigns an `id` when the comment does not include one. If a comment includes an existing `id`, Oyo updates that comment.

Oyo adds `author` from Git or jj config when a new comment does not include one. It uses `user.name`, `user.email`, `github.user` and `usernames.<provider>`.

Oyo stores `createdAt` and `updatedAt` as Unix timestamps in seconds. Pulled provider comments also include provider sync data.

## Reclaim space

Use `gc` to remove expired deleted-comment records and reclaim database space:

```sh
oy review gc
```

Oyo keeps deleted comments for 14 days by default. It never removes a deletion that still needs to sync with a provider. Live comments are not affected.

Preview the change without editing the database:

```sh
oy review gc --dry-run
```

Use `--prune-now` to ignore the grace period. Use `--grace DAYS` to change it. Use `--all` to process every review in the resolved database file.

The command is safe to run more than once. Use `--json` for script output.

## Abandon a review

Use `abandon` to delete the saved review for the current target:

```sh
oy review abandon
```

Abandon a saved review for a specific target:

```sh
oy review abandon feature
oy review abandon @
```

Use `--json` for script output:

```sh
oy review abandon --json
```

The command exits with status 0 and prints `"ok": true` with one of these values:

- `"abandoned": true` when it deleted a saved review
- `"abandoned": false` when nothing was saved for the target

If the review storage fails, the command exits with status 1. It prints the error to standard error and no JSON to standard output. The saved review stays complete.

