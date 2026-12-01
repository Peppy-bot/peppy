// The dashboard: the sets that the service holds, with filters by repository
// and by state.

import { REPOSITORY_NAMES } from "../constants";
import { DASHBOARD_STATES, type DashboardEntry, type DashboardFilter, type DashboardState, type PullRow } from "../store";
import { badge, formatTime, pullLink, severityBadges, tableHead } from "./format";
import { html, type Html, type HtmlValue } from "./html";
import type { Page } from "./layout";
import { setTitle } from "./set";

const STATE_LABELS: Readonly<Record<DashboardState, string>> = {
  active: "Sets with an open pull request",
  "open-findings": "Sets with open findings",
  "no-open-findings": "Sets with no open finding",
  failed: "Sets whose newest review did not complete",
  inactive: "Sets with no open pull request",
  all: "All sets",
};

export interface DashboardData {
  filter: DashboardFilter;
  entries: readonly DashboardEntry[];
  hasNextPage: boolean;
  login: string;
}

export function dashboardPath(filter: DashboardFilter): string {
  const query = new URLSearchParams({ state: filter.state, page: String(filter.page) });
  if (filter.repository !== null) {
    query.set("repository", filter.repository);
  }
  return `/?${query.toString()}`;
}

function option(value: string, label: string, isSelected: boolean): Html {
  return isSelected
    ? html`<option value="${value}" selected>${label}</option>`
    : html`<option value="${value}">${label}</option>`;
}

function renderFilters(filter: DashboardFilter): Html {
  const repositories = [
    option("", "All repositories", filter.repository === null),
    ...REPOSITORY_NAMES.map((name) => option(name, name, filter.repository === name)),
  ];
  const states = DASHBOARD_STATES.map((state) => option(state, STATE_LABELS[state], filter.state === state));
  return html`<form class="filters" method="get" action="/">
<label for="filter-repository">Repository</label>
<select id="filter-repository" name="repository">${repositories}</select>
<label for="filter-state">State</label>
<select id="filter-state" name="state">${states}</select>
<button type="submit" class="mark-btn">Show</button>
</form>`;
}

function renderPull(pull: PullRow): Html {
  return html`<div>${pullLink(pull.repository, pull.number)} ${pull.github_state}</div>`;
}

function renderApproval(pulls: readonly PullRow[]): string {
  const approved = pulls.filter((pull) => pull.approved_sha !== null && pull.approved_sha === pull.head_sha).length;
  return `${approved} of ${pulls.length} approved by the App`;
}

function renderEntry(entry: DashboardEntry): Html {
  const { set, pulls, open } = entry;
  return html`<tr>
<td><a href="/sets/${set.key}/">${setTitle(set, pulls)}</a></td>
<td>${pulls.map(renderPull)}</td>
<td>${set.latest_round_number === 0 ? "none" : set.latest_round_number} ${badge(set.status, `state-${set.status}`)}</td>
<td>${severityBadges(open)}</td>
<td>${renderApproval(pulls)}</td>
<td>${formatTime(set.updated_at)}</td>
</tr>`;
}

function renderPagination(data: DashboardData): HtmlValue {
  const { filter } = data;
  const previous =
    filter.page > 1 ? html`<a href="${dashboardPath({ ...filter, page: filter.page - 1 })}">Newer sets</a>` : null;
  const next = data.hasNextPage
    ? html`<a href="${dashboardPath({ ...filter, page: filter.page + 1 })}">Older sets</a>`
    : null;
  return html`<div class="pagination">${previous}${next}</div>`;
}

export function renderDashboard(data: DashboardData): Page {
  const table =
    data.entries.length === 0
      ? html`<p class="empty">No set agrees with these filters.</p>`
      : html`<div class="table-scroll"><table class="table">
${tableHead(["Set", "Pull requests", "Round", "Open findings", "Approval", "Updated"])}
<tbody>${data.entries.map(renderEntry)}</tbody>
</table></div>`;
  return {
    title: "Review sets",
    crumbs: [],
    login: data.login,
    content: html`<h2>Review sets</h2>
${renderFilters(data.filter)}
${table}
${renderPagination(data)}`,
  };
}
