# Review service of OpenCodeReview

The review service is a Cloudflare Worker with a D1 database. It is served at `https://review.peppy.bot`. It holds the findings of the OpenCodeReview review of each set of pull requests of the organization `Peppy-bot`, and shows them to the members of the teams `peppy-devs` and `peppy-super-admin` alone.

The workflow `OpenCodeReview set` of `peppy-superproject` sends each round of a review to the service. The service stores the round and, as the GitHub App `peppy-open-code-review`, writes on each pull request of the set:

- one summary comment, with the link to the full review on the page of the set under its first line, the count of the open findings of the pull request and of the set, and one badge for each open finding of the pull request (100 at most),
- the commit status `open-code-review`,
- the approval of the App, when no finding of the set is open, and the dismissal of that approval when a finding is open again.

No text of a finding, no file path, no code excerpt, no suggestion and no identifier of a finding goes to GitHub in a comment, a status or a review. The code of a suggestion goes to GitHub only when a user applies it, in the commit on the branch of the pull request.

The badge of a finding is the badge of OpenCodeReview: a shields.io image with the category and the severity of the finding (`bug · high`), in the color of its severity (critical dark red, high red, medium orange, low green). The comment puts the most severe first, and each badge is a link to the section of the pull request on the page of its set. The category and the severity are on GitHub, so a reader of a public pull request sees them. The pages of the service show the same badges, which the stylesheet draws: a page loads no image of shields.io.

## What a user does on the site

- The dashboard (`/`) lists the sets that have an open pull request, the newest first. Its filters select a repository and a state, and show the other sets.
- The set page (`/sets/<key>/`) shows the newest round of a set: its pull requests, its warnings, its earlier rounds and its findings.
- The round page (`/sets/<key>/rounds/<n>/`) shows what one round read, the findings that it reported first and the findings that it judged addressed.
- A user with write access to the repository of a finding marks the finding "Will not fix" with a reason, reopens a marked finding, or applies selected suggestions. The service does the change at once, with no GitHub Actions run.
- Each user with write access to the repository of a finding marks it "Will not fix" or reopens it, the user who opened its pull request too: the review is a reviewer whose findings the author can decline. A mark closes the finding for the approval of the App, and the page of the set keeps the user and the reason of each mark.
- A user copies the Markdown of the findings, to give them to an agent: the button "Copy" of a finding copies that finding, the buttons of the section of a pull request copy each finding or the open findings of that pull request, the button "Copy all open findings" of the set page copies each open finding of the set, and the button of each list of the round page copies that list.

## Markdown of a finding

`src/markdown.ts` writes the Markdown of a finding: a heading with the pull request and the title, then the identifier and the link of the finding, its state, its severity, its category, its file and its lines (`L10-L20`, or `whole file`), the commit that the review read, the user and the reason of a "Will not fix" mark, the text of the finding, the code at the head that the review read, and the suggestion. The text of the review goes in as it is: each block of code has a fence that is longer than each run of backticks in the code, so the code cannot close its block.

The Markdown of a list of findings is the Markdown of each finding, with one empty line between two of them. The card of each finding holds its Markdown in a `<template>`, and a copy button names, with a CSS selector, the templates that it copies: the script of the pages (`/static/review.js`) joins their content and writes it to the clipboard. The pages keep the Content Security Policy: they have no inline script and no inline style.

## Read-only API

The read-only API gives the findings to a script or an agent, for example `scripts/ocr.py` of `peppy-superproject`. It changes nothing: a "Will not fix" mark of the last open finding of a set makes the App approve, so a mark stays an action of a person on the set page.

A request has the header `Authorization: Bearer <token>`, with a GitHub token that acts for its user: a token that starts with `gho_` (the login of `gh`, which `scripts/ocr.py` sends with `gh auth token`), `ghp_`, `github_pat_` or `ghu_`. So a member of the teams has no step to do before the first request. On each request, the service reads the teams of the user (`GET /user/teams`) from GitHub with that token, as the sign-in of the site does, and accepts a member of `peppy-devs` or `peppy-super-admin`. An owner who removes a person from the teams stops the access of that person at once. The findings hold the code of the repositories of their set, so the service then reads, with the same token, the newest commit of each repository of the set (`GET /repos/Peppy-bot/<repository>/commits`). A token that can list the teams of its user but cannot read a private repository of the set (the scope `read:org` alone, or a fine-grained token with no contents permission on that repository) gets none of the findings.

The service sends the token to `https://api.github.com` alone, and sends no text of another form to GitHub, so the token of a CI endpoint never leaves the service. It never stores the token and never writes it to a log. Workers Logs keep the `console.log` lines of the Worker and no invocation log (`observability.logs.invocation_logs` is `false` in `wrangler.json`), because an invocation log can keep the headers of a request. The token can do more than read the findings: a classic token of `gh` has the scopes `repo`, `workflow`, `read:org` and `gist`, for each repository of its user.

The service answers:

- HTTP 401 for a request with no token, with a text that is not a GitHub token of a user, or with a token that GitHub does not accept,
- HTTP 403 when the user of the token is in none of the teams, when the token cannot read the teams of its user (a classic token needs the scope `read:org`), or when the token cannot read the code of a repository of the set,
- HTTP 503 when GitHub refuses a call because the token used up its rate limit (HTTP 429, or HTTP 403 with no request left or with a time to wait),
- HTTP 502 when GitHub does not give the teams or the access to a repository.

| Route | What it gives |
| --- | --- |
| `GET /api/v1/pulls/<repository>/<number>` | The set of the pull request: of the sets whose newest round holds the pull request, or whose newest report is a failed report that names it, the set whose newest report arrived last. A pull request that joins a set stays in the set that it was in before, so the time of the newest report (`last_report_at`) decides, not the time of the last change. |
| `GET /api/v1/sets/<key>` | The set of the key. |

The query `findings=open` selects the open findings, and `findings=all`, the default, selects each finding. The answer is JSON, or the Markdown of the set (`src/markdown.ts`) when the request has `Accept: text/markdown`. The JSON has:

- `key`, `kind`, `branch`, `url`, `round` (0 while the set has no round), `status` (`completed` or `failed`), `last_error`, `last_run_url`, and `open_findings`, the count of the open findings of the set,
- `pulls`: `repository`, `number`, `in_set`, `head_sha`, `base_branch`, `reviewed`, `status_state`, `status_description`, `github_state` and `approved_sha` of each pull request,
- `warnings`: the warnings of the newest round, each with its pull request,
- `findings`: `id`, `url`, `state`, `repository`, `pr_number`, `path`, `start_line`, `end_line`, `original_commit`, `severity`, `category`, `title`, `body`, `suggestion`, `excerpt`, `first_round`, `last_round`, `marked_by` and `mark_reason` of each selected finding.

The service reads the set, its pull requests, its findings and its newest round in one batch, so the parts of an answer agree.

## Approval of the App

The App approves in each reviewed repository (`REPOSITORIES` in `src/constants.ts`): the pull requests of a set of peppy, public-peppy-libs, the hubs and platform, and a pull request alone of each repository, honez, infraops, landing-page and `peppy-superproject` too. The App never requests changes. The rulesets of the organization also require the review of a code owner, and the approval of the App does not count for a file with an owner (`CODEOWNERS` of each repository), so a person still approves a change of such a file. The review reads no submodule: a gitlink names a commit of another repository, which no checkout of the review holds, and `.gitmodules`, which gives the repository of each submodule, is not a file that OCR reviews. So the `CODEOWNERS` of `peppy-superproject`, the one reviewed repository with submodules, gives each gitlink and `.gitmodules` an owner, and a person approves each change of a submodule and each new submodule. The suite `scripts/tests/submodule-owners.sh` of `peppy-superproject` checks that each gitlink of its tree has an owner.

The App approves a pull request when each of these conditions is true:

- the pull request is open, is not a draft, and goes into the integration branch of its repository,
- the newest report of its set is a round that gave the status `success` to each pull request of the set,
- the newest round read the head of the pull request,
- no finding of the set is open.

A pull request that changes only files that the review does not read, such as lockfiles and Markdown, has nothing to review, and the App approves it as a pull request with no finding. The service decides the approval after each report and after each mark or reopen of a finding, so the App approves at once when a user marks the last open finding of a set.

When a finding of a set is open again (a new round finds one, or a user reopens a marked finding), the service dismisses the approval of the App on each pull request of the set. When the newest report of a set is not a complete round, the service dismisses each approval of the App on a commit that is not the head of its pull request. The merge-set bot (`.github/merge-set/merge_set.py`) also dismisses an approval of the App when the head of the pull request moves away from the approved commit, unless the head differs from that commit by a clean merge of its base alone.

## Routes

The routes of the read-only API are in "Read-only API". CI endpoints, with `Authorization: Bearer <token>`:

| Route | Token | What it does |
| --- | --- | --- |
| `GET /api/sets/<key>/context` | `REVIEW_SERVICE_READ_TOKEN` | Gives the newest round of a set, its pull requests, and its findings that are not addressed. |
| `POST /api/rounds` | `REVIEW_SERVICE_WRITE_TOKEN` | Stores a round, then does the GitHub updates. |
| `POST /api/rounds/failed` | `REVIEW_SERVICE_WRITE_TOKEN` | Records a review that did not complete, then does the GitHub updates. |

The route of the events of the App, with the header `X-Hub-Signature-256` (see "Events of the App"):

| Route | Secret | What it does |
| --- | --- | --- |
| `POST /api/github/webhook` | `GITHUB_APP_WEBHOOK_SECRET` | Records the state of a pull request that closes, merges or opens again. |

Browser routes:

| Route | What it does |
| --- | --- |
| `GET /auth/login` | Starts the sign-in with GitHub. |
| `GET /auth/callback` | Ends the sign-in and gives the session cookie. |
| `POST /auth/logout` | Ends the session. |
| `GET /` | The dashboard. Query: `repository`, `state`, `page`. |
| `GET /sets/<key>/` | The set page. |
| `GET /sets/<key>/rounds/<n>/` | The round page. |
| `POST /sets/<key>/findings/<id>/mark` | Marks a finding "Will not fix". Form field: `reason`. |
| `POST /sets/<key>/findings/<id>/reopen` | Reopens a marked finding. Form field: `reason`, which can be empty. |
| `POST /sets/<key>/pulls/<repository>/<number>/apply-suggestions` | Applies suggestions in one commit. Form field: `finding`, one for each selected finding. With `Accept: text/event-stream`, the answer is the steps and the result as server-sent events (see "Apply of suggestions"). |
| `GET /static/review.css`, `GET /static/review.js` | The stylesheet and the script of the pages. |
| `GET /healthz` | Answers `ok`. It needs no sign-in. |

Each browser route but `/auth/login`, `/auth/callback`, `/auth/logout` and `/healthz` needs a session. A `GET` with no session goes to the sign-in, and comes back to its page after the sign-in. A sign-out with no session clears the session cookie. Another action with no session, for example after the end of a session, gets HTTP 401 and a link to the sign-in, and the service does not do the action. The service does not send an action to the sign-in: GitHub can sign the user in again with no prompt and send the browser back to the set page, and the user would not know that the action did not occur. Each `POST` route also needs the header `Origin: https://review.peppy.bot`, and the routes that change a finding or a branch need write access of the user to the repository, which the service reads from GitHub for each request. A session does not open the read-only API, and a GitHub token does not open a page.

Each answer has the header `Content-Security-Policy: default-src 'self'; base-uri 'none'; frame-ancestors 'none'`. The pages have no inline script and no inline style.

## How a report is stored

D1 has no transaction that stays open between two calls. The service reads the set, decides, and writes each report in one `db.batch`, which D1 runs as one transaction. The first statement of the batch writes the set only when the set is as the service read it (the column `report_revision`). When another report wrote the set in that time, a constraint refuses the statement, D1 changes nothing, and the service reads the set again.

The service takes the reports of a set in the order in which they arrive. The review jobs of a set run in the order in which their plans end, which is not always the order of their runs, and a re-run of an earlier run reviews the set as it is at that time.

The service records the run (`run.id` and `run.attempt`) of each round and of the newest failed report of a set. A report that is sent again, because its first answer was lost, gets HTTP 200, and the service stores nothing for it:

- A report with the run of a round that the set holds is that round sent again. The answer gives that round. This is also true for a failed report: the run already gave its round, so the failed report changes nothing.
- A failed report with the run of the newest failed report of the set is that report sent again. The answer gives the newest round of the set.

For a report that is sent again, the service does the GitHub updates of the newest report of the set again.

A fault of GitHub after the round is stored does not lose the round. The answer of the report lists each fault in `github_errors`.

## Calls to GitHub

A call to GitHub that gets an answer of HTTP 500 or more, or no answer, is sent again at once when its method is `GET`, `PUT`, `PATCH` or `DELETE`: 3 calls in total at most. A `POST` is never sent again, because a second comment or a second approval is worse than a fault that the report job or the page shows. A fault that stays after the last call goes to `github_errors` in the answer of a report, or to the page that answers the action of a user. When GitHub does not dismiss an approval of the App, the text of the fault tells that the pull request is still approved, and that a user can dismiss the approval in GitHub or start a new review with the comment `/open-code-review`.

## Events of the App

The App `peppy-open-code-review` sends its events of pull requests (the event "Pull request" in the settings of the App) to `https://review.peppy.bot/api/github/webhook` (`src/webhook.ts`). The service refuses with HTTP 401 a delivery whose header `X-Hub-Signature-256` is not the HMAC-SHA256 of its body with the webhook secret.

When the action of the event is `closed` or `reopened`, and a set holds the pull request, the service reads the pull request from GitHub and records its state (`open`, `closed` or `merged`) in each set that holds it. The dashboard, the set page and the read-only API then show the new state, and the set page shows no apply form for a pull request that is not open. The service reads the live state and not the state in the event, because GitHub does not promise the order of its deliveries.

The sync of a round, an event and the daily work each read the state from GitHub and write it, and they can run at the same time. Each one records, with the state, the time before its read (`state_checked_at`), and a write changes the state only when no write of a later read came first. So the stored state is the state of the newest read: the daily work, whose reads started before a merge, does not write `open` back over the `merged` that the event of the merge recorded.

The service answers HTTP 200 with what it did, which the settings of the App show next to each delivery: `recorded` with the state and the count of the sets whose state it wrote, or `ignored` with the reason (another event, another action, a repository that is not reviewed, a pull request that no set holds). It answers HTTP 502 when GitHub does not give the pull request, and the stored state stays: an owner of the App can send the delivery again from the settings of the App. The daily work also reads the state of the pull requests that the service holds as open, for a delivery that does not arrive.

## Apply of suggestions

The service applies the selected suggestions of one pull request in one commit, as the App, with a `Co-authored-by` trailer for the user. The commit has the live head of the branch as its parent, and the branch moves without force, so GitHub refuses the move when the branch got another commit in that time. The service then answers HTTP 409 and applies nothing.

When GitHub does not answer HTTP 200 to the move of the branch, the service reads the head of the branch, and the head tells the outcome. A head at the new commit means that the move occurred: the answer of a call was lost, and GitHub answers HTTP 200 to a move to the commit that the branch has already. The service then records the apply and names the commit. A head at another commit than the parent of the new commit means that the branch got another commit (HTTP 409). When the head is still the parent, GitHub refused the move (a ruleset, a protection of the branch) or gave no answer, and the service tells the fault.

The service refuses a suggestion, with its reason, when:

- the pull request is not open, its branch is in a fork, or its branch is the integration branch of its repository,
- the file is under `.github/workflows/`, is not at the head, is not a regular file, or is not UTF-8 text,
- its lines overlap the lines of another selected suggestion of the same file,
- the file is not the same at the head as at the commit of the finding, from its first line to the last line of the suggestion. The same text at the same line numbers is not sufficient: when lines above the suggestion are added or removed, another line with the same text can be at those numbers.

The service applies the other selected suggestions. The suggestions of one file go from the bottom of the file to the top. A finding stays `open` after its suggestion is applied: the next round judges it.

The answer of an apply names the commit, the pull request of the commit and each applied suggestion, and gives the reason of each refused suggestion. A form with no script gets this answer as a page.

The script of the set page sends the selection with `fetch` and the header `Accept: text/event-stream` (`src/pages/script.ts`), and shows the answer in a panel under the button. The service sends an event for each step when it starts the step (`src/progress.ts`): the check of the write access of the user, the read of the pull request, the comparison of the lines, the commit, and the move of the branch. The last event is the result, with the HTML of the answer and the findings whose suggestions are applied. The answer starts before the apply, so its HTTP status is 200 and the result event tells the outcome. A refusal before the first step (a form with no selection, no session) is the result event alone, with the HTTP status of the refusal. The service does not wait for the browser, and the apply goes on to its end when the browser closes the connection (`waitUntil`), so that a branch that moves gets the record of its apply. When the connection stops before the result, the panel tells the user to load the page again to see the state of the suggestions.

## Tables

The migrations are in `migrations/`. A delete of a row of `sets` deletes each row that refers to it.

| Table | What it holds |
| --- | --- |
| `sets` | One row for each set or pull request alone: its key, its branch, the number of its newest round, the result, the run and the time of its newest report, and the run of its newest failed report. |
| `set_pull_requests` | The pull requests of a set: what the newest round gave each one (head, base branch, status, `in_set`), whether the newest failed report names it (`in_failed_report`), what GitHub gave when the service last read it, and what the App wrote on it (comment, approval). |
| `rounds` | One row for each round: its run, its model, the heads that it read and its warnings. A run gives one round of a set at most. |
| `findings` | The findings, each with its state: `open`, `will_not_fix`, `addressed` or `out_of_set`. |
| `finding_events` | The history of each finding: addressed, marked, reopened, out of the set, in the set again, suggestion applied. |

D1 refuses a row above 2 000 000 bytes. The service refuses a report with a finding above 1 000 000 bytes in its stored form, and a report whose warnings are above 1 000 000 bytes.

## Daily work

The cron trigger of the Worker (`0 3 * * *`) starts the scheduled handler. The handler deletes each set whose last round is more than 180 days before the scheduled time. It then reads from GitHub the state of the pull requests that the service holds as open, 200 in one run at most, the least recently checked first: the events of the App record a close or a merge at once, and this read records the ones whose delivery did not arrive.

## Secrets

The Worker reads these secrets. A person sets each one with `npx wrangler secret put <NAME> --name peppy-open-code-review`. No secret is in the repository or in the Terraform state.

| Secret | What it is |
| --- | --- |
| `GITHUB_OAUTH_CLIENT_ID`, `GITHUB_OAUTH_CLIENT_SECRET` | The OAuth App of `Peppy-bot` for the sign-in. Its callback URL is `https://review.peppy.bot/auth/callback`. |
| `SESSION_SIGNING_KEY` | The key that signs the session cookie. Use 32 random bytes or more. A new key ends each session. |
| `GITHUB_APP_CLIENT_ID`, `GITHUB_APP_PRIVATE_KEY` | The GitHub App `peppy-open-code-review`. The key is the PEM that GitHub gives (PKCS#1). A PEM of PKCS#8 is also accepted. |
| `GITHUB_APP_WEBHOOK_SECRET` | The webhook secret of the App `peppy-open-code-review` (settings of the App, "Webhook"), with which GitHub signs each delivery of its events. |
| `REVIEW_SERVICE_READ_TOKEN`, `REVIEW_SERVICE_WRITE_TOKEN` | The bearer tokens of the CI endpoints. The environment `open-code-review` of `peppy-superproject` holds the same values. |

While a secret is not set, the service answers HTTP 503 on each route but `/healthz`.

The service makes one installation token of the App for each action, for the repositories and the permissions of that action alone: `pull_requests: write` and `statuses: write` for the updates of a report, `pull_requests: write` for the updates of a mark or a reopen, `metadata: read` for the permission of a user, `contents: write` and `pull_requests: read` for the apply of suggestions, and `pull_requests: read` for the events of the App and the daily work.

## Source

| File | What it holds |
| --- | --- |
| `src/index.ts` | The entry of the Worker: the `fetch` handler and the `scheduled` handler. |
| `src/constants.ts` | The organization, the origin, the repositories with their integration branches, the teams and the limits. |
| `src/keys.ts` | The canonical key of a set. |
| `src/parse.ts`, `src/reports.ts`, `src/forms.ts` | The parsers of the request bodies and of the forms. |
| `src/store.ts` | The D1 store. |
| `src/api.ts` | The CI endpoints. |
| `src/github.ts` | The calls to GitHub and the tokens of the App. |
| `src/approval.ts`, `src/summary.ts`, `src/sync.ts` | The decisions on the approval, the summary comment, and the GitHub updates. |
| `src/auth.ts`, `src/crypto.ts` | The sign-in, the session, the check of the teams of a user, and the cryptography. |
| `src/read-api.ts` | The read-only API. |
| `src/markdown.ts` | The Markdown of a finding, of a list of findings and of a set. |
| `src/suggestions.ts` | The apply of suggestions. |
| `src/webhook.ts` | The events of the App. |
| `src/browser.ts`, `src/pages/` | The browser routes and the pages. |
| `src/progress.ts` | The answer of an action as server-sent events: its steps and its result. |
| `src/scheduled.ts` | The daily work. |

The clock, the random source and the outbound `fetch` are parameters of the service (`createService` in `src/index.ts`).

## Tests

```sh
npm ci
npm run typecheck
npm test
```

`npm test` runs the tests of `test/` with Vitest in the runtime of Cloudflare Workers (`@cloudflare/vitest-plugin`), with the compatibility date of `wrangler.json` and a D1 database of the test process that has the migrations of `migrations/`. GitHub is a fake in the test process (`test/fake-github.ts`), the clock and the random source are fixed, and each test gives the service its own secrets (`test/harness.ts`), so no test reads the time, the network or the environment. No test and no hook has a limit of wall time (`testTimeout` and `hookTimeout` of `vitest.config.ts` are 0): the speed of a shared CI runner changes from run to run, and the limit of the CI job stops a test that hangs. It then runs the tests of `scripts/`, and the test of the script of the pages (`test/page-script.test.mjs`), with the test runner of Node: that test runs the script in a context of `node:vm` with a fake of the DOM calls that it makes and an answer of `fetch` that the test writes event by event, because the runtime of Cloudflare Workers runs no text as code. `test/copy-buttons.test.ts` selects the elements that each copy button names with HTMLRewriter, which takes the same CSS selectors. `test/migrations.test.ts` applies the migrations one by one to a second D1 database that holds data.

The job `review-service` of the workflow `Tests` runs the same commands on each change.

## Deploy

The stack `cloudflare/review` of `Peppy-bot/infraops` owns the Worker `peppy-open-code-review`, its D1 database, its custom domain `review.peppy.bot` and its cron trigger. It ignores the code of the Worker. The workflow `Review service` (`.github/workflows/review-service.yml`) deploys the code on each push to `dev` that changes this directory.

The deploy job:

1. installs the pinned dependencies and runs the type check and the tests,
2. writes `wrangler.deploy.json`, which is `wrangler.json` with the identifier of the D1 database from the variable `REVIEW_SERVICE_D1_DATABASE_ID` (`scripts/write-deploy-config.mjs`),
3. applies the migrations to the D1 database (`wrangler d1 migrations apply DB --remote`),
4. deploys the Worker (`wrangler deploy`),
5. checks that `/healthz` answers `ok` and that a CI endpoint answers HTTP 401 to a request with no token.

`wrangler.json` names no route and no cron trigger. Wrangler changes the routes, the custom domains and the cron triggers of a Worker only when its configuration names them, so a deploy keeps the ones of the stack. A deploy sets the D1 binding `DB`, the compatibility date, `workers_dev` and `preview_urls` (both off) and the Workers Logs setting from `wrangler.json`. A deploy keeps the secrets of the Worker. It fails, with the names of the secrets, when a secret that `wrangler.json` requires is not set.

The job runs in the GitHub environment `open-code-review-service`, which only the branch `dev` reaches. The environment holds the secret `CLOUDFLARE_API_TOKEN` (a token that can edit the Workers scripts and the D1 databases of the account) and the variables `CLOUDFLARE_ACCOUNT_ID` and `REVIEW_SERVICE_D1_DATABASE_ID`.

## Look of the pages

The look of the pages comes from the viewer of OpenCodeReview (`alibaba/open-code-review`, Apache-2.0). The file `NOTICE` names the files that this service derives from it.
