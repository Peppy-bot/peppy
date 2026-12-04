// The frame of each page: the document, the header with the breadcrumbs and
// the signed-in user, and the two static files.

import { TOKENS_PATH } from "../constants";
import { html, type Html, type HtmlValue } from "./html";

export const STYLESHEET_PATH = "/static/review.css";
export const SCRIPT_PATH = "/static/review.js";

export interface Crumb {
  label: string;
  // The path of the crumb. null for the page itself.
  path: string | null;
}

export interface Page {
  title: string;
  crumbs: readonly Crumb[];
  login: string;
  content: HtmlValue;
}

function renderCrumb(crumb: Crumb): Html {
  const label =
    crumb.path === null
      ? html`<span class="current">${crumb.label}</span>`
      : html`<a class="crumb" href="${crumb.path}">${crumb.label}</a>`;
  return html`<span class="sep">/</span>${label}`;
}

// A page of the site for a signed-in user.
export function renderPage(page: Page): string {
  return html`<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>${page.title} - OpenCodeReview</title>
<link rel="stylesheet" href="${STYLESHEET_PATH}">
</head>
<body>
<nav class="breadcrumb">
<a class="nav-brand" href="/">OpenCodeReview</a>${page.crumbs.map(renderCrumb)}
<form class="nav-user" method="post" action="/auth/logout">
<a href="${TOKENS_PATH}">API tokens</a>
<span>${page.login}</span>
<button type="submit" class="mark-btn">Sign out</button>
</form>
</nav>
<main>
${page.content}
</main>
<script src="${SCRIPT_PATH}" defer></script>
</body>
</html>
`.text;
}

// A page with a message for a signed-in user: a refusal, a fault, or the
// result of an action.
export function renderMessagePage(page: { title: string; login: string; content: HtmlValue }): string {
  return renderPage({
    title: page.title,
    crumbs: [{ label: page.title, path: null }],
    login: page.login,
    content: html`<h2>${page.title}</h2>${page.content}`,
  });
}

// A page for a browser with no session. It loads no file of the site,
// because each file of the site needs a session.
export function renderPublicPage(page: { title: string; content: HtmlValue }): string {
  return html`<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>${page.title} - OpenCodeReview</title>
</head>
<body>
<main>
<h1>${page.title}</h1>
${page.content}
</main>
</body>
</html>
`.text;
}
