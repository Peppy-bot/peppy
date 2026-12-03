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

## Approval of the App

The App approves only in the repositories of a set: peppy, public-peppy-libs, the hubs and platform (`REPOSITORIES` in `src/constants.ts`). It never approves a pull request of infraops, of landing-page or of `peppy-superproject`: a person approves it. The App never requests changes.

The App approves a pull request when each of these conditions is true:

- the pull request is open, is not a draft, and goes into the integration branch of its repository,
- the newest report of its set is a round that gave the status `success` to each pull request of the set,
- the newest round read the head of the pull request,
- no finding of the set is open.

A pull request that changes only files that the review does not read, such as lockfiles and Markdown, has nothing to review, and the App approves it as a pull request with no finding. The service decides the approval after each report and after each mark or reopen of a finding, so the App approves at once when a user marks the last open finding of a set.

When a finding of a set is open again (a new round finds one, or a user reopens a marked finding), the service dismisses the approval of the App on each pull request of the set. When the newest report of a set is not a complete round, the service dismisses each approval of the App on a commit that is not the head of its pull request. The merge-set bot (`.github/merge-set/merge_set.py`) also dismisses an approval of the App when the head of the pull request moves away from the approved commit, unless the head differs from that commit by a clean merge of its base alone.

## Routes

CI endpoints, with `Authorization: Bearer <token>`:

| Route | Token | What it does |
| --- | --- | --- |
| `GET /api/sets/<key>/context` | `REVIEW_SERVICE_READ_TOKEN` | Gives the newest round of a set, its pull requests, and its findings that are not addressed. |
| `POST /api/rounds` | `REVIEW_SERVICE_WRITE_TOKEN` | Stores a round, then does the GitHub updates. |
| `POST /api/rounds/failed` | `REVIEW_SERVICE_WRITE_TOKEN` | Records a review that did not complete, then does the GitHub updates. |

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
| `POST /sets/<key>/pulls/<repository>/<number>/apply-suggestions` | Applies suggestions in one commit. Form field: `finding`, one for each selected finding. |
| `GET /static/review.css`, `GET /static/review.js` | The stylesheet and the script of the pages. |
| `GET /healthz` | Answers `ok`. It needs no sign-in. |

Each browser route but `/auth/login`, `/auth/callback` and `/healthz` needs a session. A browser with no session goes to the sign-in. Each `POST` route also needs the header `Origin: https://review.peppy.bot`, and the routes that change a finding or a branch need write access of the user to the repository, which the service reads from GitHub for each request.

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

## Apply of suggestions

The service applies the selected suggestions of one pull request in one commit, as the App, with a `Co-authored-by` trailer for the user. The commit has the live head of the branch as its parent, and the branch moves without force, so GitHub refuses the move when the branch got another commit in that time. The service then answers HTTP 409 and applies nothing.

The service refuses a suggestion, with its reason, when:

- the pull request is not open, its branch is in a fork, or its branch is the integration branch of its repository,
- the file is under `.github/workflows/`, is not at the head, is not a regular file, or is not UTF-8 text,
- its lines overlap the lines of another selected suggestion of the same file,
- the file is not the same at the head as at the commit of the finding, from its first line to the last line of the suggestion. The same text at the same line numbers is not sufficient: when lines above the suggestion are added or removed, another line with the same text can be at those numbers.

The service applies the other selected suggestions. The suggestions of one file go from the bottom of the file to the top. A finding stays `open` after its suggestion is applied: the next round judges it.

## Tables

The migrations are in `migrations/`. A delete of a row of `sets` deletes each row that refers to it.

| Table | What it holds |
| --- | --- |
| `sets` | One row for each set or pull request alone: its key, its branch, the number of its newest round, the result and the run of its newest report, and the run of its newest failed report. |
| `set_pull_requests` | The pull requests of a set: what the newest round gave each one (head, base branch, status, `in_set`), whether the newest failed report names it (`in_failed_report`), what GitHub gave when the service last read it, and what the App wrote on it (comment, approval). |
| `rounds` | One row for each round: its run, its model, the heads that it read and its warnings. A run gives one round of a set at most. |
| `findings` | The findings, each with its state: `open`, `will_not_fix`, `addressed` or `out_of_set`. |
| `finding_events` | The history of each finding: addressed, marked, reopened, out of the set, in the set again, suggestion applied. |

D1 refuses a row above 2 000 000 bytes. The service refuses a report with a finding above 1 000 000 bytes in its stored form, and a report whose warnings are above 1 000 000 bytes.

## Daily work

The cron trigger of the Worker (`0 3 * * *`) starts the scheduled handler. The handler deletes each set whose last round is more than 180 days before the scheduled time. It then reads from GitHub the state of the pull requests that the service holds as open, 200 in one run at most, the least recently checked first.

## Secrets

The Worker reads these secrets. A person sets each one with `npx wrangler secret put <NAME> --name peppy-open-code-review`. No secret is in the repository or in the Terraform state.

| Secret | What it is |
| --- | --- |
| `GITHUB_OAUTH_CLIENT_ID`, `GITHUB_OAUTH_CLIENT_SECRET` | The OAuth App of `Peppy-bot` for the sign-in. Its callback URL is `https://review.peppy.bot/auth/callback`. |
| `SESSION_SIGNING_KEY` | The key that signs the session cookie. Use 32 random bytes or more. A new key ends each session. |
| `GITHUB_APP_CLIENT_ID`, `GITHUB_APP_PRIVATE_KEY` | The GitHub App `peppy-open-code-review`. The key is the PEM that GitHub gives (PKCS#1). A PEM of PKCS#8 is also accepted. |
| `REVIEW_SERVICE_READ_TOKEN`, `REVIEW_SERVICE_WRITE_TOKEN` | The bearer tokens of the CI endpoints. The environment `open-code-review` of `peppy-superproject` holds the same values. |

While a secret is not set, the service answers HTTP 503 on each route but `/healthz`.

The service makes one installation token of the App for each action, for the repositories and the permissions of that action alone: `pull_requests: write` and `statuses: write` for the updates of a report, `pull_requests: write` for the updates of a mark or a reopen, `metadata: read` for the permission of a user, `contents: write` and `pull_requests: read` for the apply of suggestions, and `pull_requests: read` for the daily work.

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
| `src/auth.ts`, `src/crypto.ts` | The sign-in, the session, and the cryptography. |
| `src/suggestions.ts` | The apply of suggestions. |
| `src/browser.ts`, `src/pages/` | The browser routes and the pages. |
| `src/scheduled.ts` | The daily work. |

The clock, the random source and the outbound `fetch` are parameters of the service (`createService` in `src/index.ts`).

## Tests

```sh
npm ci
npm run typecheck
npm test
```

`npm test` runs the tests of `test/` with Vitest in the runtime of Cloudflare Workers (`@cloudflare/vitest-plugin`), with the compatibility date of `wrangler.json` and a D1 database of the test process that has the migrations of `migrations/`. GitHub is a fake in the test process (`test/fake-github.ts`), the clock and the random source are fixed, and each test gives the service its own secrets (`test/harness.ts`), so no test reads the time, the network or the environment. No test and no hook has a limit of wall time (`testTimeout` and `hookTimeout` of `vitest.config.ts` are 0): the speed of a shared CI runner changes from run to run, and the limit of the CI job stops a test that hangs. It then runs the tests of `scripts/` with the test runner of Node.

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
