// The page of the read-only API tokens of the user, and the page that shows
// a new token one time.

import { API_TOKEN_LIFETIME_DAYS, MAX_API_TOKENS_PER_USER, TEAM_SLUGS, TOKENS_PATH } from "../constants";
import { TOKEN_NAME_MAX_CHARACTERS } from "../forms";
import { apiTokenState, type ApiTokenRow } from "../tokens";
import { badge, copyButton, formatTime, tableHead } from "./format";
import { html, type Html } from "./html";
import type { Page } from "./layout";

// The command that writes the token to the file of scripts/ocr.py with the
// mode 0600. The token goes to the standard input, not to the history of the
// shell.
const SAVE_TOKEN_COMMAND = "mkdir -p ~/.config/peppy-review && (umask 077 && cat > ~/.config/peppy-review/token)";
const NEW_TOKEN_ID = "new-token";

function renderTokenRow(token: ApiTokenRow, now: Date): Html {
  const state = apiTokenState(token, now);
  const revoke =
    state !== "active"
      ? null
      : html`<form method="post" action="${TOKENS_PATH}/${token.id}/revoke">
<button type="submit" class="mark-btn">Revoke</button>
</form>`;
  return html`<tr>
<td>${token.name}</td>
<td>${formatTime(token.created_at)}</td>
<td>${formatTime(token.expires_at)}</td>
<td>${token.last_used_at === null ? "never" : formatTime(token.last_used_at)}</td>
<td>${badge(state, `state-${state}`)}${token.revoked_at === null ? null : html` ${formatTime(token.revoked_at)}`}</td>
<td>${revoke}</td>
</tr>`;
}

function renderTokenTable(tokens: readonly ApiTokenRow[], now: Date): Html {
  if (tokens.length === 0) {
    return html`<p>You have no API token.</p>`;
  }
  return html`<div class="table-scroll"><table class="table">
${tableHead(["Name", "Created", "Expires", "Last used", "State", ""])}
<tbody>${tokens.map((token) => renderTokenRow(token, now))}</tbody>
</table></div>`;
}

export function renderTokensPage(data: { login: string; tokens: readonly ApiTokenRow[]; now: Date }): Page {
  return {
    title: "API tokens",
    crumbs: [{ label: "API tokens", path: null }],
    login: data.login,
    content: html`<h2>API tokens</h2>
<p>
An API token gives read access to the findings of each set through the read-only API (<code>/api/v1/</code>), for
${API_TOKEN_LIFETIME_DAYS} days. On each request, the service checks that you are a member of ${TEAM_SLUGS.join(" or ")}.
The script <code>scripts/ocr.py</code> of peppy-superproject reads the token from the environment variable
<code>PEPPY_REVIEW_TOKEN</code>, or from the file <code>~/.config/peppy-review/token</code> with the mode 0600. The
service keeps a hash of each token, never the token. You can have ${MAX_API_TOKENS_PER_USER} tokens that are not revoked
and not expired.
</p>
<form class="section-toolbar" method="post" action="${TOKENS_PATH}">
<label for="token-name">Name</label>
<input type="text" id="token-name" name="name" required maxlength="${TOKEN_NAME_MAX_CHARACTERS}">
<button type="submit" class="mark-btn is-primary">Create a token</button>
</form>
${renderTokenTable(data.tokens, data.now)}`,
  };
}

export function renderNewTokenPage(data: { login: string; name: string; token: string; expiresAt: string }): Page {
  return {
    title: "Token created",
    crumbs: [
      { label: "API tokens", path: TOKENS_PATH },
      { label: "Token created", path: null },
    ],
    login: data.login,
    content: html`<h2>Token created</h2>
<p>The token ${data.name} is valid until ${formatTime(data.expiresAt)}. Copy it now: the service shows it this one time.</p>
<code class="token-value" id="${NEW_TOKEN_ID}">${data.token}</code>
<div class="copy-toolbar">${copyButton("Copy the token", `#${NEW_TOKEN_ID}`)}</div>
<p>To keep it in the file that <code>scripts/ocr.py</code> reads, run this command, paste the token, then push Enter and Ctrl-D:</p>
<pre><code>${SAVE_TOKEN_COMMAND}</code></pre>
<p><a href="${TOKENS_PATH}">Go back to the API tokens</a></p>`,
  };
}
