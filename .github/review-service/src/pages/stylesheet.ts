// The stylesheet of the pages, which the Worker serves at /static/review.css.
// Its colors, its spacing and the shapes of its header, tables, cards, badges
// and code panels come from the stylesheet of the viewer of OpenCodeReview
// (see the NOTICE file of the service).

import { SEVERITIES, SEVERITY_COLORS } from "../constants";

const SEVERITY_RULES = SEVERITIES.map(
  (severity) => `.shield-${severity} > .shield-message { background-color: ${SEVERITY_COLORS[severity].css}; }`,
).join("\n");

export const STYLESHEET = `/*
SPDX-License-Identifier: Apache-2.0
Derived from internal/viewer/static/style.css of alibaba/open-code-review,
Copyright 2026 alibaba/open-code-review Contributors.
*/

:root {
    color-scheme: light dark;
    --font: -apple-system, BlinkMacSystemFont, "Segoe UI", "Noto Sans", Helvetica, Arial, sans-serif;
    --mono: "SF Mono", "Cascadia Code", "JetBrains Mono", Consolas, "Liberation Mono", ui-monospace, monospace;
    --bg: #ffffff;
    --surface: #ffffff;
    --surface-alt: #f5f5f5;
    --surface-inset: #f0f0f0;
    --text: rgba(0, 0, 0, 0.77);
    --text-strong: rgba(0, 0, 0, 0.87);
    --text-secondary: rgba(0, 0, 0, 0.62);
    --text-muted: rgba(0, 0, 0, 0.55);
    --border: rgba(0, 0, 0, 0.08);
    --border-subtle: rgba(0, 0, 0, 0.06);
    --btn-border: rgba(0, 0, 0, 0.16);
    --input-bg: rgba(0, 0, 0, 0.04);
    --accent: #17cb4b;
    --accent-hover: #14a83e;
    --accent-soft: rgba(23, 203, 75, 0.1);
    --link: #177d35;
    --danger: #dc2626;
    --code-bg: var(--surface-inset);
    --code-red-bg: #feeff0;
    --code-green-bg: #ecfbf1;
    --code-mark-bg: rgba(227, 61, 73, 0.16);
    --badge-error-bg: #fef2f2;
    --badge-error-fg: #b91c1c;
    --badge-ok-bg: #ecfdf5;
    --badge-ok-fg: #065f46;
    --badge-warn-bg: #fefce8;
    --badge-warn-fg: #854d0e;
    --badge-neutral-bg: var(--surface-inset);
    --badge-neutral-fg: var(--text-secondary);
    --shadow-sm: 0 1px 2px rgba(0, 0, 0, 0.04), 0 1px 3px rgba(0, 0, 0, 0.06);
    --shadow-md: 0 4px 6px -1px rgba(0, 0, 0, 0.05), 0 2px 4px -2px rgba(0, 0, 0, 0.05);
    --radius: 10px;
    --radius-sm: 6px;
    --radius-xs: 4px;
    --transition: 0.2s cubic-bezier(0.4, 0, 0.2, 1);
}

@media (prefers-color-scheme: dark) {
    :root {
        --bg: #000000;
        --surface: #0a0a0a;
        --surface-alt: #141414;
        --surface-inset: #111111;
        --text: rgba(255, 255, 255, 0.8);
        --text-strong: rgba(255, 255, 255, 0.9);
        --text-secondary: rgba(255, 255, 255, 0.6);
        --text-muted: rgba(255, 255, 255, 0.47);
        --border: rgba(255, 255, 255, 0.16);
        --border-subtle: rgba(255, 255, 255, 0.08);
        --btn-border: #3d3d3d;
        --input-bg: rgba(255, 255, 255, 0.08);
        --accent: #2bde5e;
        --accent-hover: #60e686;
        --accent-soft: rgba(43, 222, 94, 0.1);
        --link: var(--accent);
        --danger: #f87171;
        --code-red-bg: rgba(220, 38, 38, 0.08);
        --code-green-bg: rgba(52, 211, 153, 0.07);
        --code-mark-bg: rgba(227, 61, 73, 0.24);
        --badge-error-bg: rgba(248, 113, 113, 0.12);
        --badge-error-fg: #fca5a5;
        --badge-ok-bg: rgba(52, 211, 153, 0.12);
        --badge-ok-fg: #6ee7b7;
        --badge-warn-bg: rgba(251, 191, 36, 0.12);
        --badge-warn-fg: #fcd34d;
        --badge-neutral-bg: var(--surface-alt);
        --shadow-sm: 0 1px 2px rgba(0, 0, 0, 0.3), 0 1px 3px rgba(0, 0, 0, 0.2);
        --shadow-md: 0 4px 6px -1px rgba(0, 0, 0, 0.4), 0 2px 4px -2px rgba(0, 0, 0, 0.3);
    }
}

*, *::before, *::after { box-sizing: border-box; margin: 0; padding: 0; }

body {
    font-family: var(--font);
    background: var(--bg);
    color: var(--text);
    line-height: 1.65;
    padding-bottom: 4rem;
    -webkit-font-smoothing: antialiased;
}

code, pre { font-family: var(--mono); }

a { color: var(--link); text-decoration: none; }
a:hover { color: var(--accent-hover); }

nav.breadcrumb {
    background: var(--surface);
    border-bottom: 1px solid var(--border);
    padding: 0 1.5rem;
    min-height: 52px;
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    font-size: 0.875rem;
    position: sticky;
    top: 0;
    z-index: 100;
}
nav.breadcrumb .nav-brand {
    font-weight: 700;
    font-size: 0.9rem;
    letter-spacing: -0.02em;
    color: var(--text-strong);
}
nav.breadcrumb a.nav-brand:hover { color: var(--link); }
nav.breadcrumb a, nav.breadcrumb .crumb { color: var(--text-muted); font-weight: 500; }
nav.breadcrumb a:hover { color: var(--link); }
nav.breadcrumb .sep { color: var(--text-muted); margin: 0 0.5rem; font-size: 0.75rem; }
nav.breadcrumb .current { color: var(--text-strong); font-weight: 600; overflow-wrap: anywhere; }
nav.breadcrumb .nav-user {
    margin-left: auto;
    display: flex;
    align-items: center;
    gap: 0.75rem;
    color: var(--text-muted);
}

main { max-width: 1200px; margin: 2rem auto; padding: 0 1.5rem; }

h2 {
    margin-bottom: 1.25rem;
    color: var(--text-strong);
    font-weight: 700;
    font-size: 1.5rem;
    letter-spacing: -0.03em;
    overflow-wrap: anywhere;
}
h3 {
    margin: 2rem 0 1rem;
    color: var(--text-strong);
    font-weight: 600;
    font-size: 1.1rem;
    letter-spacing: -0.02em;
}
h4 { color: var(--text-strong); font-weight: 600; font-size: 0.95rem; margin: 0.25rem 0 0.5rem; overflow-wrap: anywhere; }
p { margin-bottom: 0.75rem; }

.table-scroll { overflow-x: auto; margin-bottom: 1.25rem; }
.table {
    width: 100%;
    border-collapse: separate;
    border-spacing: 0;
    background: var(--surface);
    border-radius: var(--radius);
    overflow: hidden;
    box-shadow: var(--shadow-sm);
    border: 1px solid var(--border);
}
.table th {
    background: var(--surface-alt);
    text-align: left;
    padding: 0.75rem 1.25rem;
    font-size: 0.75rem;
    font-weight: 600;
    color: var(--text-muted);
    text-transform: uppercase;
    letter-spacing: 0.05em;
    border-bottom: 1px solid var(--border);
}
.table td {
    padding: 0.85rem 1.25rem;
    border-bottom: 1px solid var(--border-subtle);
    font-size: 0.9rem;
    color: var(--text-secondary);
    vertical-align: top;
    overflow-wrap: break-word;
}
.table tr:last-child td { border-bottom: none; }
.table tbody tr:hover { background: var(--accent-soft); }
.table a { font-weight: 500; }
.table code, .table .comment-badge { white-space: nowrap; }
.table code, .meta code, p code, li code {
    background: var(--code-bg);
    padding: 0.2em 0.5em;
    border-radius: var(--radius-xs);
    font-size: 0.82em;
    color: var(--text-secondary);
}

.session-header {
    background: var(--surface);
    border-radius: var(--radius);
    padding: 1.75rem;
    margin-bottom: 1.25rem;
    box-shadow: var(--shadow-sm);
    border: 1px solid var(--border);
    position: relative;
    overflow: hidden;
}
.session-header::before {
    content: "";
    position: absolute;
    top: 0;
    left: 0;
    right: 0;
    height: 3px;
    background: linear-gradient(90deg, #2bde5e, var(--accent), #7c3aed);
    opacity: 0.8;
}
.session-header h2 { margin-bottom: 0.75rem; font-size: 1.25rem; }
.meta { display: flex; flex-wrap: wrap; gap: 0.75rem 1.5rem; font-size: 0.875rem; color: var(--text-secondary); }
.meta span { display: flex; align-items: center; gap: 0.35rem; }
.meta strong {
    color: var(--text-muted);
    font-weight: 500;
    font-size: 0.75rem;
    text-transform: uppercase;
    letter-spacing: 0.04em;
}

.notice {
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--surface-alt);
    padding: 0.85rem 1rem;
    margin-bottom: 1.25rem;
    font-size: 0.9rem;
    overflow-wrap: anywhere;
}
.notice-error { background: var(--badge-error-bg); color: var(--badge-error-fg); border-color: transparent; }
.notice-warning { background: var(--badge-warn-bg); color: var(--badge-warn-fg); border-color: transparent; }
.notice-ok { background: var(--badge-ok-bg); color: var(--badge-ok-fg); border-color: transparent; }
.apply-progress .notice > strong { display: block; margin-bottom: 0.35rem; }
.apply-progress .notice a { color: inherit; text-decoration: underline; }
.notice pre { white-space: pre-wrap; word-break: break-word; font-size: 0.8rem; margin-top: 0.5rem; }

.comments-section {
    background: var(--surface);
    border-radius: var(--radius);
    padding: 1.75rem;
    margin: 1.25rem 0;
    box-shadow: var(--shadow-sm);
    border: 1px solid var(--border);
}
.comments-section h3 { margin: 0 0 1rem; font-size: 1rem; }
.comments-section .findings-count { color: var(--text-muted); font-size: 0.8rem; font-weight: 400; }
.section-toolbar { display: flex; flex-wrap: wrap; align-items: center; gap: 0.75rem; margin-bottom: 1rem; font-size: 0.85rem; }
.apply-progress { margin-bottom: 1rem; font-size: 0.85rem; }
.progress-steps { list-style: none; margin: 0.4rem 0 0.75rem; }
.progress-steps li { display: flex; align-items: center; gap: 0.55rem; margin-bottom: 0.3rem; }
.progress-steps li::before { flex: none; width: 0.8rem; text-align: center; font-weight: 700; }
.progress-steps li.is-done::before { content: "\\2713"; color: var(--link); }
.progress-steps li.is-stopped::before { content: "\\2715"; color: var(--danger); }
.progress-steps li.is-running::before {
    content: "";
    height: 0.8rem;
    box-sizing: border-box;
    border: 2px solid var(--btn-border);
    border-top-color: var(--link);
    border-radius: 50%;
    animation: progress-spin 0.8s linear infinite;
}
@keyframes progress-spin { to { transform: rotate(360deg); } }
@media (prefers-reduced-motion: reduce) {
    .progress-steps li.is-running::before { animation: none; }
}

.comment-file-group {
    background: var(--surface-alt);
    border-radius: var(--radius-sm);
    margin-bottom: 0.75rem;
    border: 1px solid var(--border-subtle);
    overflow: hidden;
}
.comment-file-header {
    cursor: pointer;
    padding: 0.75rem 1rem;
    font-size: 0.9rem;
    font-weight: 600;
    color: var(--text-strong);
    display: flex;
    align-items: center;
    gap: 0.75rem;
}
.comment-file-header:hover { background: var(--accent-soft); }
.comment-file-group[open] > .comment-file-header { border-bottom: 1px solid var(--border-subtle); }
.comment-file-body { padding: 0.75rem 1rem; }

.comment-card {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    padding: 1rem;
    margin-bottom: 0.75rem;
    transition: box-shadow var(--transition);
}
.comment-card:last-child { margin-bottom: 0; }
.comment-card:hover, .comment-card:target { box-shadow: var(--shadow-md); }
.comment-card:target { border-color: var(--link); }
.comment-meta { display: flex; align-items: center; gap: 0.5rem; margin-bottom: 0.6rem; flex-wrap: wrap; }
.comment-badge, .file-count-badge {
    padding: 0.15em 0.55em;
    border-radius: 20px;
    font-size: 0.68rem;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.03em;
    background: var(--badge-neutral-bg);
    color: var(--badge-neutral-fg);
    white-space: nowrap;
}
/* The badges of the findings have the look of a flat badge of shields.io,
   as in the summary comment on GitHub, and the same colors in both themes. */
.shield {
    display: inline-flex;
    vertical-align: middle;
    border-radius: 3px;
    overflow: hidden;
    font: 11px/20px Verdana, Geneva, "DejaVu Sans", sans-serif;
    color: #fff;
    text-shadow: 0 1px 0 rgba(1, 1, 1, 0.3);
    white-space: nowrap;
}
.shield + .shield { margin-left: 0.3rem; }
.shield > span { padding: 0 5px; background-image: linear-gradient(rgba(187, 187, 187, 0.1), rgba(0, 0, 0, 0.1)); }
.shield-label { background-color: #555; }
${SEVERITY_RULES}
.state-open, .state-failure, .state-failed { background: var(--badge-error-bg); color: var(--badge-error-fg); }
.state-addressed, .state-success, .state-completed, .state-approved { background: var(--badge-ok-bg); color: var(--badge-ok-fg); }
.state-will_not_fix, .state-out_of_set { background: var(--badge-warn-bg); color: var(--badge-warn-fg); }
.file-path { font-family: var(--mono); font-size: 0.8rem; color: var(--text-strong); overflow-wrap: anywhere; }
.comment-lines {
    font-family: var(--mono);
    font-size: 0.72rem;
    color: var(--text-muted);
    background: var(--code-bg);
    padding: 0.15em 0.5em;
    border-radius: var(--radius-xs);
}
.comment-content {
    font-size: 0.85rem;
    line-height: 1.7;
    color: var(--text-strong);
    white-space: pre-wrap;
    word-break: break-word;
}
.comment-code-diff { display: grid; grid-template-columns: 1fr; gap: 0.75rem; margin-top: 0.85rem; }
.code-panel { border-radius: var(--radius-sm); overflow: hidden; border: 1px solid var(--border-subtle); }
.code-panel-label {
    font-size: 0.68rem;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    padding: 0.4rem 0.75rem;
    border-bottom: 1px solid var(--border-subtle);
    color: var(--text-muted);
}
.code-panel pre { margin: 0; padding: 0.65rem 0.75rem; font-size: 0.76rem; line-height: 1.55; overflow-x: auto; }
.code-existing pre { background: var(--code-red-bg); }
.code-suggestion pre { background: var(--code-green-bg); }
.code-line { display: flex; align-items: baseline; gap: 0.7rem; }
.code-line.is-marked { background: var(--code-mark-bg); }
.line-no { flex: 0 0 auto; min-width: 2.5em; text-align: right; user-select: none; color: var(--text-muted); opacity: 0.7; }
.line-text { flex: 1 1 auto; white-space: pre-wrap; word-break: break-word; }

.finding-note { margin-top: 0.75rem; font-size: 0.82rem; color: var(--text-secondary); overflow-wrap: anywhere; }
.finding-history { margin-top: 0.75rem; font-size: 0.8rem; color: var(--text-secondary); }
.finding-history summary { cursor: pointer; color: var(--text-muted); }
.finding-history ul, .plain-list { list-style: none; margin-top: 0.4rem; }
.plain-list { font-size: 0.9rem; }
.plain-list li { margin-bottom: 0.35rem; overflow-wrap: anywhere; }
.comment-actions { display: flex; align-items: center; flex-wrap: wrap; gap: 0.6rem 1rem; margin-top: 0.75rem; font-size: 0.82rem; }
.comment-actions form, .filters { display: flex; align-items: center; flex-wrap: wrap; gap: 0.4rem 0.6rem; }
.filters { margin-bottom: 1.25rem; font-size: 0.85rem; }

input[type="text"], select {
    padding: 0.35rem 0.6rem;
    color: var(--text);
    background: var(--input-bg);
    border: 1px solid transparent;
    border-radius: var(--radius-sm);
    font: inherit;
    font-size: 0.82rem;
}
input[type="text"] { min-width: 16rem; }
input[type="text"]:focus, select:focus { outline: 2px solid var(--link); outline-offset: 1px; background: var(--surface); }

.mark-btn {
    appearance: none;
    border: 1px solid var(--btn-border);
    border-radius: 6px;
    background: transparent;
    padding: 0.3em 0.8em;
    font: inherit;
    color: var(--text-secondary);
    font-size: 0.76rem;
    font-weight: 600;
    line-height: 1.35;
    cursor: pointer;
    transition: color var(--transition), border-color var(--transition);
}
.mark-btn:hover { border-color: var(--link); color: var(--text-strong); }
.mark-btn:focus-visible { outline: 2px solid var(--link); outline-offset: 2px; }
.mark-btn.is-primary { background: var(--accent-soft); color: var(--link); border-color: transparent; }
.mark-btn:disabled { opacity: 0.55; cursor: default; }
.copy-toolbar { display: flex; flex-wrap: wrap; align-items: center; gap: 0.5rem 0.75rem; margin-bottom: 1rem; }
.comment-meta .copy-btn { margin-left: auto; }

.pagination { display: flex; justify-content: flex-end; gap: 1rem; margin-top: 1.25rem; font-size: 0.85rem; }
.empty { color: var(--text-muted); text-align: center; padding: 2.5rem 0; }
.comments-section .empty { text-align: left; padding: 0; margin: 0; }

@media (max-width: 768px) {
    main { padding: 0 0.75rem; }
    .table th, .table td { padding: 0.6rem 0.75rem; }
    input[type="text"] { min-width: 0; width: 100%; }
}
`;
