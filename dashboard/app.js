"use strict";

const numbers = new Intl.NumberFormat("en-US");
const dollars = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD" });
// Sub-cent costs are common per request, so they keep three significant digits instead of rounding to $0.00.
const cents = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD", maximumSignificantDigits: 3 });
const usd = (value) => (value > 0 && value < 0.01 ? cents : dollars).format(value);
const dates = new Intl.DateTimeFormat("en-US", { dateStyle: "medium", timeStyle: "short" });
const compact = new Intl.NumberFormat("en-US", { notation: "compact" });
const days = new Intl.DateTimeFormat("en-US", { month: "short", day: "numeric" });
const hours = new Intl.DateTimeFormat("en-US", { hour: "numeric" });
const dayHours = new Intl.DateTimeFormat("en-US", { month: "short", day: "numeric", hour: "numeric" });
const apiKeyKinds = new Set(["anthropic", "openai", "openai_compatible"]);
const viewNames = { overview: "Overview", tokens: "API tokens", providers: "Providers", routing: "Model routing", account: "Account" };
const state = {
  apiUrl: "", epoch: 0, controller: new AbortController(), account: null,
  view: "overview", tokens: null, providers: null, routing: null,
  metrics: new Map(), metricsVersion: 0, usage: null, usageVersion: 0, tokenVersion: 0, providerVersion: 0, routingVersion: 0,
  routingDirty: false, routeSequence: 0, oauth: null, authBusy: false,
};

function element(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function showMessage(id, text = "", error = false) {
  const node = document.getElementById(id);
  node.textContent = text;
  node.hidden = !text;
  node.classList.toggle("error", error);
}

function date(value) {
  return value ? dates.format(new Date(value)) : "No history";
}

function empty(container, title, description) {
  const node = element("div", "empty-state");
  node.append(element("strong", "", title));
  if (description) node.append(element("p", "", description));
  container.replaceChildren(node);
}

function explain(error) {
  const messages = {
    "Invalid email or password": "Check your email and password.",
    "Invalid signup code": "This signup code is invalid or has already been used.",
    "Invalid email address": "Enter a valid email address.",
    "Password must contain 8 to 1024 bytes": "Use a password between 8 and 1,024 UTF-8 bytes.",
    "Resource already exists": "This value is already in use. Check your input.",
    "Password authentication is busy": "Sign-in is busy. Please try again shortly.",
    "Label must contain 1 to 256 bytes": "Use a name between 1 and 256 UTF-8 bytes.",
    "Submit the full code from this provider login": "Enter the full code from this sign-in, including # and everything after it.",
    "Provider login is no longer active": "This sign-in has expired or ended. Start a new sign-in.",
    "Provider login not found": "This sign-in has expired or been replaced by a new one.",
    "Provider not found": "Provider not found. Refresh the provider list.",
    "Duplicate model/provider mapping": "A route already exists for this model name and provider.",
    "A provider login is already processing": "Sign-in is already in progress for this provider. Please try again shortly.",
    "API key must contain 1 to 1024 printable ASCII characters": "Enter the API key exactly as issued, without spaces.",
    "This provider does not accept an API key": "This provider signs in with a subscription account instead of an API key.",
    "Base URL must be an HTTP or HTTPS URL without credentials, a query, or a fragment": "Enter an HTTP or HTTPS base URL without credentials, a query, or a fragment.",
    "Base URL must not point to a private or local network": "Enter a public address. Private and local network addresses are not allowed.",
    "API-key providers, and only those, require api_key": "Enter an API key for this provider type.",
    "This provider uses an API key instead of a login": "This provider uses an API key. Save the key on its card.",
  };
  return messages[error.message] || error.message || "The request could not be completed. Please try again.";
}

async function api(path, { method = "GET", body, signal, authenticated = true } = {}) {
  const epoch = state.epoch;
  const headers = { Accept: "application/json" };
  if (method !== "GET") headers["X-LLMProxy-Management"] = "1";
  if (body !== undefined) headers["Content-Type"] = "application/json";
  let response;
  try {
    response = await fetch(`${state.apiUrl}/management${path}`, {
      method, headers, credentials: "include", cache: "no-store",
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: signal || state.controller.signal,
    });
  } catch (error) {
    if (error.name === "AbortError" || epoch !== state.epoch) throw new DOMException("Stale request", "AbortError");
    throw new Error("Could not connect to the API. Check your connection and try again.");
  }
  const text = response.status === 204 ? "" : await response.text();
  if (epoch !== state.epoch) throw new DOMException("Stale request", "AbortError");
  let data = null;
  if (text) {
    try { data = JSON.parse(text); }
    catch { throw new Error("Could not read the API response. Please try again shortly."); }
  }
  if (!response.ok) {
    if (response.status === 401 && authenticated && state.account) {
      showAuth("Your session has expired. Please sign in again.");
      throw new DOMException("Session ended", "AbortError");
    }
    const error = new Error(data?.error?.message || `Request failed. (HTTP ${response.status})`);
    error.status = response.status;
    throw error;
  }
  return data;
}

function clearToken() {
  document.getElementById("issued-token").value = "";
  showMessage("copy-message");
}

function stopOAuth() {
  if (state.oauth) {
    clearTimeout(state.oauth.timer);
    state.oauth.controller.abort();
    state.oauth = null;
  }
  document.getElementById("oauth-code").value = "";
  document.getElementById("device-code").textContent = "";
  document.getElementById("oauth-link").removeAttribute("href");
}

function invalidateRequests() {
  state.epoch += 1;
  state.controller.abort();
  state.controller = new AbortController();
  document.getElementById("refresh-button").disabled = false;
  for (const form of document.forms) {
    delete form.dataset.busy;
    form.pendingOperation = null;
    for (const control of form.elements) control.disabled = false;
  }
  stopOAuth();
  for (const id of ["oauth-dialog", "token-dialog"]) {
    if (document.getElementById(id).open) document.getElementById(id).close();
  }
  clearToken();
}

function showAuth(message = "") {
  invalidateRequests();
  state.account = null;
  state.tokens = state.providers = state.routing = null;
  state.metrics.clear();
  state.usage = null;
  state.routingDirty = false;
  state.authBusy = false;
  document.getElementById("app").hidden = true;
  document.getElementById("boot").hidden = true;
  document.getElementById("auth-screen").hidden = false;
  for (const form of document.forms) {
    form.reset();
    delete form.dataset.busy;
    for (const control of form.elements) control.disabled = false;
  }
  document.getElementById("provider-kind").dispatchEvent(new Event("change"));
  for (const id of ["token-list", "provider-list", "route-list", "overview-tokens", "metrics-content", "metrics-token", "usage-chart", "usage-table"]) document.getElementById(id).replaceChildren();
  for (const id of ["sidebar-label", "sidebar-email", "account-avatar", "account-created"]) document.getElementById(id).textContent = "";
  document.getElementById("account-email").value = "";
  document.getElementById("token-metrics").hidden = true;
  document.getElementById("usage-token").replaceChildren(new Option("All tokens", ""));
  document.getElementById("usage-provider").replaceChildren(new Option("All providers", ""));
  document.getElementById("usage-model").replaceChildren(new Option("All models", ""));
  showMessage("auth-message", message);
  selectAuth("login");
}

function selectAuth(mode) {
  const login = mode === "login";
  document.getElementById("login-form").hidden = !login;
  document.getElementById("signup-form").hidden = login;
  for (const [id, active] of [["login-tab", login], ["signup-tab", !login]]) {
    document.getElementById(id).classList.toggle("active", active);
    document.getElementById(id).setAttribute("aria-pressed", String(active));
  }
}

function renderAccount() {
  const account = state.account;
  document.getElementById("sidebar-label").textContent = account.label;
  document.getElementById("sidebar-email").textContent = account.email;
  document.getElementById("account-avatar").textContent = Array.from(account.label)[0]?.toUpperCase() || "L";
  document.getElementById("account-label").value = account.label;
  document.getElementById("account-email").value = account.email;
  document.getElementById("account-created").textContent = date(account.created_at);
}

function showView(view, focus = false) {
  if (!Object.hasOwn(viewNames, view)) return;
  state.view = view;
  for (const name of Object.keys(viewNames)) document.getElementById(`view-${name}`).hidden = name !== view;
  for (const button of document.querySelectorAll("nav [data-view]")) {
    const active = button.dataset.view === view;
    button.classList.toggle("active", active);
    if (active) button.setAttribute("aria-current", "page");
    else button.removeAttribute("aria-current");
  }
  document.getElementById("current-view").textContent = viewNames[view];
  document.title = `${viewNames[view]} · llmproxy`;
  if (focus) document.getElementById("main-content").focus();
}

async function enterAccount(account) {
  invalidateRequests();
  state.account = account;
  state.tokens = state.providers = state.routing = null;
  state.metrics.clear();
  state.usage = null;
  state.routingDirty = false;
  document.getElementById("auth-screen").hidden = true;
  document.getElementById("boot").hidden = true;
  document.getElementById("app").hidden = false;
  document.getElementById("login-password").value = "";
  document.getElementById("signup-password").value = "";
  document.getElementById("signup-code").value = "";
  for (const id of ["global-message", "token-message", "provider-message", "routing-message", "account-message"]) showMessage(id);
  renderAccount();
  showView("overview");
  renderOverview();
  await loadAll();
}

async function submit(form, messageId, work) {
  if (form.dataset.busy) return;
  const data = new FormData(form);
  const epoch = state.epoch;
  const operation = Symbol();
  form.pendingOperation = operation;
  form.dataset.busy = "true";
  for (const control of form.elements) control.disabled = true;
  showMessage(messageId);
  try { await work(data); }
  catch (error) {
    if (error.name !== "AbortError" && epoch === state.epoch && form.pendingOperation === operation) showMessage(messageId, explain(error), true);
  } finally {
    if (epoch === state.epoch && form.pendingOperation === operation) {
      delete form.dataset.busy;
      for (const control of form.elements) control.disabled = false;
    }
  }
}

async function loadAll() {
  const epoch = state.epoch;
  const results = await Promise.allSettled([loadTokens(), loadProviders(), loadRouting(), loadUsage()]);
  if (epoch !== state.epoch) return;
  const failure = results.find((result) => result.status === "rejected" && result.reason.name !== "AbortError");
  if (failure) showMessage("global-message", explain(failure.reason), true);
  document.getElementById("updated-at").textContent = `Updated at ${new Intl.DateTimeFormat("en-US", { hour: "numeric", minute: "2-digit" }).format(new Date())}`;
}

async function loadTokens() {
  const version = ++state.tokenVersion;
  if (!state.tokens) empty(document.getElementById("token-list"), "Loading tokens.");
  const tokens = await api("/api-tokens");
  if (version !== state.tokenVersion) return;
  state.tokens = tokens;
  renderTokens();
  renderOverview();
  await loadMetrics();
}

async function loadMetrics() {
  const version = ++state.metricsVersion;
  const epoch = state.epoch;
  const tokens = state.tokens || [];
  state.metrics = new Map(tokens.map((token) => [token.id, { loading: true }]));
  renderTokens();
  renderOverview();
  await Promise.all(tokens.map(async (token) => {
    try {
      const value = await api(`/api-tokens/${encodeURIComponent(token.id)}/metrics`);
      if (version !== state.metricsVersion || epoch !== state.epoch) return;
      state.metrics.set(token.id, { value });
    } catch (error) {
      if (error.name === "AbortError" || version !== state.metricsVersion || epoch !== state.epoch) return;
      state.metrics.set(token.id, { error: explain(error) });
    }
  }));
  if (version === state.metricsVersion && epoch === state.epoch) {
    renderTokens();
    renderOverview();
  }
}

async function loadProviders() {
  const version = ++state.providerVersion;
  if (!state.providers) empty(document.getElementById("provider-list"), "Loading providers.");
  const providers = await api("/providers");
  if (version !== state.providerVersion) return;
  state.providers = providers;
  renderProviders();
  updateRouteProviders();
  renderOverview();
}

async function loadRouting() {
  const version = ++state.routingVersion;
  document.getElementById("routing-fields").disabled = true;
  const epoch = state.epoch;
  try {
    const routing = await api("/routing");
    if (version !== state.routingVersion || epoch !== state.epoch) return;
    state.routing = routing;
    state.routingDirty = false;
    renderRouting();
    renderOverview();
  } finally {
    if (version === state.routingVersion && epoch === state.epoch) document.getElementById("routing-fields").disabled = !state.routing;
  }
}

function renderOverview() {
  const tokens = state.tokens || [];
  const values = tokens.map((token) => state.metrics.get(token.id)?.value);
  const complete = state.tokens !== null && values.every(Boolean);
  for (const [id, field] of [["summary-requests", "request_count"], ["summary-input", "input_tokens"], ["summary-cached", "cached_tokens"], ["summary-output", "output_tokens"], ["summary-cost", "cost_usd"]]) {
    const total = complete ? values.reduce((sum, value) => sum + value[field], 0) : null;
    document.getElementById(id).textContent = total === null ? "—" : field === "cost_usd" ? usd(total) : numbers.format(total);
  }
  document.getElementById("summary-providers").textContent = state.providers ? numbers.format(state.providers.filter((provider) => provider.authenticated && !provider.credentials_rejected).length) : "—";
  document.getElementById("setup-providers").textContent = state.providers?.length ? `Providers connected and enabled: ${state.providers.filter((provider) => provider.authenticated && !provider.credentials_rejected && provider.enabled).length} of ${state.providers.length}.` : "Add a provider with an API key, or add one and sign in.";
  const rejected = (state.providers || []).filter((provider) => provider.credentials_rejected).map((provider) => provider.label);
  showMessage("credentials-message", rejected.length ? `Saved credentials were rejected. Sign in again or replace the API key for: ${rejected.join(", ")}.` : "", true);
  document.getElementById("setup-routes").textContent = state.routing?.routes.length ? `Saved routes: ${state.routing.routes.length}.` : "Map a model name to a provider.";
  const usageToken = document.getElementById("usage-token");
  const charted = usageToken.value;
  usageToken.replaceChildren(new Option("All tokens", ""), ...tokens.map((token) => new Option(`${token.label}${token.revoked_at ? " · Revoked" : ""}`, token.id)));
  if (tokens.some((token) => token.id === charted)) usageToken.value = charted;
  const usageProvider = document.getElementById("usage-provider");
  const chartedProvider = usageProvider.value;
  const providers = state.providers || [];
  usageProvider.replaceChildren(new Option("All providers", ""), ...providers.map((provider) => new Option(provider.label, provider.id)));
  if (providers.some((provider) => provider.id === chartedProvider)) usageProvider.value = chartedProvider;
  const usageModel = document.getElementById("usage-model");
  const chartedModel = usageModel.value;
  const models = [...new Set((state.routing?.routes || []).filter((route) => !usageProvider.value || route.provider_id === usageProvider.value).map((route) => route.upstream_model))].sort();
  usageModel.replaceChildren(new Option("All models", ""), ...models.map((model) => new Option(model, model)));
  if (models.includes(chartedModel)) usageModel.value = chartedModel;
  const active = tokens.filter((token) => !token.revoked_at).length;
  document.getElementById("setup-tokens").textContent = active ? `Active API tokens: ${active}.` : "Create a token for your app.";
  const list = document.getElementById("overview-tokens");
  list.replaceChildren();
  if (!state.tokens) { empty(list, "Loading usage."); return; }
  if (!tokens.length) { empty(list, "No tokens yet.", "Create your first API token to see its usage here."); return; }
  for (const token of [...tokens].reverse().slice(0, 5)) {
    const metric = state.metrics.get(token.id);
    const row = element("div", "compact-row");
    const name = element("div");
    name.append(element("strong", "", token.label), element("small", "", token.revoked_at ? "Revoked" : "Active token"));
    row.append(name, element("span", "", metric?.value ? `${numbers.format(metric.value.request_count)} req.` : metric?.error ? "Unavailable" : "Loading"));
    list.append(row);
  }
}

async function loadUsage() {
  const version = ++state.usageVersion;
  const chart = document.getElementById("usage-chart");
  const granularity = document.querySelector("[data-granularity][aria-pressed=true]").dataset.granularity;
  const query = new URLSearchParams({ granularity, time_zone: Intl.DateTimeFormat().resolvedOptions().timeZone });
  const token = document.getElementById("usage-token").value;
  if (token) query.set("token_id", token);
  for (const [name, id] of [["provider_id", "usage-provider"], ["upstream_model", "usage-model"]]) {
    const value = document.getElementById(id).value;
    if (value) query.set(name, value);
  }
  chart.classList.add("loading");
  try {
    const buckets = await api(`/usage?${query}`);
    if (version !== state.usageVersion) return;
    state.usage = { granularity, buckets };
    renderUsage();
  } finally {
    if (version === state.usageVersion) chart.classList.remove("loading");
  }
}

function renderUsage() {
  const { granularity, buckets } = state.usage;
  const daily = granularity === "day";
  const highest = Math.max(...buckets.map((bucket) => bucket.input_tokens + bucket.output_tokens));
  const magnitude = 10 ** Math.floor(Math.log10(Math.max(highest, 1)));
  // Even multiples keep the midpoint tick a whole number.
  const top = [2, 4, 6, 8, 10].map((factor) => factor * magnitude).find((value) => value >= highest);
  const plot = element("div", "usage-plot");
  plot.setAttribute("role", "img");
  plot.setAttribute("aria-label", `Stacked columns of uncached input, cached input, and output tokens per ${daily ? "day for the last 30 days" : "hour for the last 48 hours"}. The data table below lists every ${daily ? "day" : "hour"}.`);
  for (const fraction of [1, 0.5, 0]) {
    const line = element("div", "usage-gridline");
    line.style.bottom = `${fraction * 100}%`;
    line.append(element("span", "usage-tick", compact.format(top * fraction)));
    plot.append(line);
  }
  const columns = element("div", "usage-columns");
  const tooltip = element("div", "usage-tooltip");
  tooltip.hidden = true;
  const rows = [];
  buckets.forEach((bucket, index) => {
    const start = new Date(bucket.start);
    const title = (daily ? days : dayHours).format(start);
    const column = element("div", "usage-column");
    const bar = element("div", "usage-bar");
    bar.style.height = `${(bucket.input_tokens + bucket.output_tokens) / top * 100}%`;
    for (const [part, value] of [["uncached", bucket.input_tokens - bucket.cached_tokens], ["cached", bucket.cached_tokens], ["output", bucket.output_tokens]]) {
      if (!value) continue;
      const segment = element("span", `usage-segment ${part}`);
      segment.style.flexGrow = value;
      bar.append(segment);
    }
    column.append(bar);
    if ((buckets.length - 1 - index) % (daily ? 7 : 12) === 0) column.append(element("span", `usage-label${index === buckets.length - 1 ? " end" : ""}`, (daily ? days : hours).format(start)));
    column.addEventListener("pointerenter", () => {
      const lines = [["uncached", "Uncached input", numbers.format(bucket.input_tokens - bucket.cached_tokens)], ["cached", "Cached input", numbers.format(bucket.cached_tokens)], ["output", "Output", numbers.format(bucket.output_tokens)], ["", "Requests", numbers.format(bucket.request_count)], ["", "Cost", usd(bucket.cost_usd)]].map(([part, name, value]) => {
        const row = element("div", "usage-tooltip-row");
        row.append(element("span", `usage-key ${part}`), element("b", "", value), name);
        return row;
      });
      tooltip.replaceChildren(element("strong", "", title), ...lines);
      tooltip.hidden = false;
      const left = column.offsetLeft + column.offsetWidth / 2 - tooltip.offsetWidth / 2;
      tooltip.style.left = `${Math.min(Math.max(left, 0), plot.clientWidth - tooltip.offsetWidth)}px`;
    });
    columns.append(column);
    const row = element("tr");
    row.append(element("td", "", title), ...[numbers.format(bucket.request_count), numbers.format(bucket.input_tokens), numbers.format(bucket.cached_tokens), numbers.format(bucket.output_tokens), usd(bucket.cost_usd)].map((value) => element("td", "table-number", value)));
    rows.unshift(row);
  });
  columns.addEventListener("pointerleave", () => { tooltip.hidden = true; });
  plot.append(columns, tooltip);
  document.getElementById("usage-chart").replaceChildren(plot);
  const header = element("tr");
  for (const title of [daily ? "Day" : "Hour", "Requests", "Input tokens", "Cached input", "Output tokens", "Cost"]) header.append(element("th", "", title));
  const head = element("thead");
  head.append(header);
  const body = element("tbody");
  body.append(...rows);
  const table = element("table");
  table.append(head, body);
  document.getElementById("usage-table").replaceChildren(table);
}

function renderTokens() {
  if (!state.tokens) return;
  const list = document.getElementById("token-list");
  const selected = document.getElementById("metrics-token").value;
  const select = document.getElementById("metrics-token");
  select.replaceChildren();
  document.getElementById("token-count").textContent = `${state.tokens.length} total`;
  document.getElementById("token-metrics").hidden = !state.tokens.length;
  if (!state.tokens.length) {
    empty(list, "Create your first app token.", "After creation, only the token name and usage history are shown.");
    return;
  }
  const table = element("table");
  const head = element("thead");
  const header = element("tr");
  for (const title of ["Name / status", "Created", "Requests", "Input / cached / output tokens", "Cost", "Actions"]) header.append(element("th", "", title));
  head.append(header);
  const body = element("tbody");
  for (const token of [...state.tokens].reverse()) {
    select.append(new Option(`${token.label}${token.revoked_at ? " · Revoked" : ""}`, token.id));
    const metric = state.metrics.get(token.id);
    const row = element("tr");
    const name = element("td");
    const content = element("div", "token-name");
    const button = element("button", "", token.label);
    button.type = "button";
    button.addEventListener("click", () => {
      select.value = token.id;
      renderTokenMetrics();
      document.getElementById("metrics-title").focus();
    });
    content.append(button, element("span", `badge ${token.revoked_at ? "neutral" : "success"}`, token.revoked_at ? "Revoked" : "Active"));
    name.append(content);
    const count = metric?.value ? numbers.format(metric.value.request_count) : metric?.error ? "Unavailable" : "…";
    const usage = metric?.value ? `${numbers.format(metric.value.input_tokens)} / ${numbers.format(metric.value.cached_tokens)} / ${numbers.format(metric.value.output_tokens)}` : "—";
    const cost = metric?.value ? usd(metric.value.cost_usd) : "—";
    row.append(name, element("td", "muted", date(token.created_at)), element("td", "table-number", count), element("td", "table-number", usage), element("td", "table-number", cost));
    const action = element("td");
    if (!token.revoked_at) {
      const revoke = element("button", "danger-button", "Revoke");
      revoke.type = "button";
      revoke.setAttribute("aria-label", `Revoke ${token.label} token`);
      revoke.addEventListener("click", async () => {
        if (!window.confirm(`Revoke the token “${token.label}”? It will no longer be able to send requests.`)) return;
        revoke.disabled = true;
        try {
          await api(`/api-tokens/${encodeURIComponent(token.id)}`, { method: "DELETE" });
          state.tokenVersion += 1;
          state.tokens = state.tokens.map((item) => item.id === token.id ? { ...item, revoked_at: new Date().toISOString() } : item);
          renderTokens();
          renderOverview();
          showMessage("token-message", "Token revoked. Existing usage history is retained.");
        } catch (error) {
          if (error.name !== "AbortError") { showMessage("token-message", explain(error), true); revoke.disabled = false; }
        }
      });
      action.append(revoke);
    } else action.append(element("span", "muted", "—"));
    row.append(action);
    body.append(row);
  }
  table.append(head, body);
  const scroll = element("div", "table-scroll");
  scroll.append(table);
  list.replaceChildren(scroll);
  if (state.tokens.some((token) => token.id === selected)) select.value = selected;
  renderTokenMetrics();
}

function renderTokenMetrics() {
  const container = document.getElementById("metrics-content");
  const token = state.tokens?.find((item) => item.id === document.getElementById("metrics-token").value);
  if (!token) return;
  const result = state.metrics.get(token.id);
  document.getElementById("metrics-title").textContent = `${token.label} usage`;
  if (!result?.value) {
    empty(container, result?.error || "Loading usage.", result?.error ? "Select Refresh to try again." : "");
    return;
  }
  const value = result.value;
  const grid = element("dl", "metrics-grid");
  for (const [label, field] of [["Total requests", "request_count"], ["Succeeded", "succeeded_requests"], ["Running", "running_requests"], ["Input tokens", "input_tokens"], ["Cached input tokens", "cached_tokens"], ["Output tokens", "output_tokens"], ["Cost", "cost_usd"], ["Average duration", "mean_execution_latency_ms"]]) {
    const item = element("div", "metric-item");
    const formatted = field === "mean_execution_latency_ms" ? value[field] === null ? "—" : `${numbers.format(Math.round(value[field]))} ms` : field === "cost_usd" ? usd(value[field]) : numbers.format(value[field]);
    item.append(element("dt", "", label), element("dd", "", formatted));
    grid.append(item);
  }
  const details = element("div", "metric-details");
  for (const [label, field] of [["Failed", "failed_requests"], ["Cancelled", "cancelled_requests"], ["Timed out", "timed_out_requests"], ["Interrupted", "interrupted_requests"], ["Usage not reported", "missing_usage_requests"]]) details.append(element("span", "", `${label}: ${numbers.format(value[field])}`));
  details.append(element("span", "", `Last request: ${date(value.last_request_at)}`));
  container.replaceChildren(grid, details);
}

function renderProviders() {
  if (!state.providers) return;
  const list = document.getElementById("provider-list");
  if (!state.providers.length) { empty(list, "No providers connected.", "Add a provider with an API key, or add one and sign in."); return; }
  const existing = new Map([...list.querySelectorAll(".provider-card")].map((card) => [card.dataset.providerId, card]));
  const cards = [];
  for (const provider of state.providers) {
    let card = existing.get(provider.id);
    if (!card) {
      card = element("article", "panel provider-card");
      card.dataset.providerId = provider.id;
      const heading = element("div", "panel-heading");
      const kind = element("div", "provider-kind");
      const [icon, title] = { codex: ["O", "Codex"], claude: ["C", "Claude"], anthropic: ["A", "Anthropic API"], openai: ["O", "OpenAI API"], openai_compatible: ["O", "OpenAI-compatible API"] }[provider.kind];
      kind.append(element("span", "provider-icon", icon), element("h2", "", title));
      heading.append(kind);
      card.append(heading, element("span", "badge provider-state"));
      const form = element("form");
      const label = element("label", "", "Provider name");
      const input = element("input");
      input.id = `provider-label-${provider.id}`;
      input.name = "label";
      input.maxLength = 256;
      input.required = true;
      label.htmlFor = input.id;
      const enabledLabel = element("label", "checkbox-label");
      const enabled = element("input");
      enabled.type = "checkbox";
      enabled.name = "enabled";
      enabledLabel.append(enabled, document.createTextNode("Use for model requests"));
      const actions = element("div", "provider-actions");
      if (!apiKeyKinds.has(provider.kind)) {
        const login = element("button", "secondary", "Sign in");
        login.type = "button";
        login.dataset.action = "login";
        login.addEventListener("click", () => openOAuth(state.providers.find((item) => item.id === provider.id)));
        actions.append(login);
      }
      const save = element("button", "primary", "Save settings");
      save.type = "submit";
      actions.append(save);
      const message = element("p", "form-message");
      message.id = `provider-message-${provider.id}`;
      message.setAttribute("role", "status");
      message.hidden = true;
      form.append(label, input);
      if (provider.kind === "openai_compatible") {
        const endpoint = element("div", "provider-endpoint");
        endpoint.append(...endpointFields(provider.id));
        form.append(endpoint);
      }
      form.append(enabledLabel, actions, message);
      form.addEventListener("submit", (event) => {
        event.preventDefault();
        submit(form, message.id, async (data) => {
          const updated = await api(`/providers/${encodeURIComponent(provider.id)}`, { method: "PATCH", body: { label: data.get("label").trim(), enabled: data.get("enabled") === "on", ...(provider.kind === "openai_compatible" && { base_url: data.get("base_url"), api: data.get("api") }) } });
          state.providerVersion += 1;
          state.providers = state.providers.map((item) => item.id === updated.id ? updated : item);
          for (const field of form.querySelectorAll("[name=label],[name=base_url],[name=api]")) {
            field.value = updated[field.name];
            field.dataset.saved = updated[field.name];
          }
          enabled.checked = updated.enabled;
          enabled.dataset.saved = String(updated.enabled);
          renderProviders();
          updateRouteProviders();
          renderOverview();
          showMessage(message.id, "Provider settings saved.");
        });
      });
      card.append(form);
      if (apiKeyKinds.has(provider.kind)) card.append(apiKeyForm(provider.id));
    }
    const enabled = card.querySelector("input[name=enabled]");
    for (const field of card.querySelectorAll("[name=label],[name=base_url],[name=api]")) {
      if (field.dataset.saved === undefined || field.value === field.dataset.saved) field.value = provider[field.name];
      field.dataset.saved = provider[field.name];
    }
    if (enabled.dataset.saved === undefined || String(enabled.checked) === enabled.dataset.saved) enabled.checked = provider.enabled;
    enabled.dataset.saved = String(provider.enabled);
    const badge = card.querySelector(".provider-state");
    const usable = provider.authenticated && !provider.credentials_rejected;
    badge.className = `badge provider-state ${usable ? "success" : "warning"}`;
    if (apiKeyKinds.has(provider.kind)) {
      badge.textContent = provider.credentials_rejected ? "API key rejected" : provider.authenticated ? "API key saved" : "API key required";
      card.querySelector("[data-action=api-key]").textContent = provider.authenticated ? "Replace API key" : "Save API key";
    } else {
      badge.textContent = provider.credentials_rejected ? "Sign-in expired" : provider.authenticated ? "Credentials saved" : "Sign-in required";
      card.querySelector("[data-action=login]").textContent = provider.authenticated ? "Sign in again" : "Sign in";
    }
    cards.push(card);
  }
  list.replaceChildren(...cards);
}

function endpointFields(id) {
  const url = element("input");
  url.type = "url";
  url.name = "base_url";
  url.maxLength = 2048;
  url.required = true;
  url.placeholder = "https://openrouter.ai/api/v1";
  const protocol = element("select");
  protocol.name = "api";
  protocol.append(new Option("Chat Completions", "chat_completions"), new Option("Responses", "responses"));
  return [[url, "Base URL"], [protocol, "API protocol"]].map(([control, title]) => {
    const field = element("div");
    const label = element("label", "", title);
    control.id = `provider-${control.name}-${id}`;
    label.htmlFor = control.id;
    field.append(label, control);
    return field;
  });
}

function apiKeyField(id) {
  const field = element("div");
  const label = element("label", "", "API key");
  const input = element("input");
  input.id = `provider-api-key-${id}`;
  input.name = "api_key";
  input.type = "password";
  input.maxLength = 1024;
  input.required = true;
  input.autocomplete = "off";
  input.spellcheck = false;
  label.htmlFor = input.id;
  field.append(label, input);
  return field;
}

function apiKeyForm(providerId) {
  const form = element("form", "api-key-form");
  const field = apiKeyField(providerId);
  const actions = element("div", "provider-actions");
  const save = element("button", "secondary");
  save.type = "submit";
  save.dataset.action = "api-key";
  actions.append(save);
  const message = element("p", "form-message");
  message.id = `provider-key-message-${providerId}`;
  message.setAttribute("role", "status");
  message.hidden = true;
  form.append(field, actions, message);
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    submit(form, message.id, async (data) => {
      const updated = await api(`/providers/${encodeURIComponent(providerId)}/api-key`, { method: "PUT", body: { api_key: data.get("api_key") } });
      form.reset();
      state.providerVersion += 1;
      state.providers = state.providers.map((item) => item.id === updated.id ? updated : item);
      renderProviders();
      renderOverview();
      showMessage(message.id, "API key saved. It cannot be viewed again.");
    });
  });
  return form;
}

function markRoutingDirty() {
  state.routingDirty = true;
  document.getElementById("routing-dirty").hidden = false;
  showMessage("routing-message");
}

function updateRouteProviders() {
  for (const select of document.getElementById("route-list").querySelectorAll("select[name=provider_id]")) {
    const selected = select.value || select.dataset.initial || "";
    select.replaceChildren(new Option("Select a provider", ""));
    for (const provider of state.providers || []) select.append(new Option(`${provider.label}${provider.enabled ? "" : " · Disabled"}`, provider.id));
    if (selected && !state.providers?.some((provider) => provider.id === selected)) select.append(new Option("Unavailable provider", selected));
    select.value = selected;
    delete select.dataset.initial;
  }
}

// Moves the siblings instead of the row so the handle keeps its focus and pointer capture.
function moveRoute(row, target) {
  if (!target || target === row || target.parentElement !== row.parentElement) return;
  if (row.compareDocumentPosition(target) & Node.DOCUMENT_POSITION_PRECEDING) while (row.nextElementSibling !== target) row.after(row.previousElementSibling);
  else while (row.previousElementSibling !== target) row.before(row.nextElementSibling);
  markRoutingDirty();
}

function addRoute(rows, route = { provider_id: "", upstream_model: "" }) {
  const row = element("li", "route-row");
  const handle = element("button", "route-handle", "⠿");
  handle.type = "button";
  handle.setAttribute("aria-label", "Reorder this provider: drag, or press the up and down arrow keys");
  handle.addEventListener("pointerdown", (event) => {
    handle.setPointerCapture(event.pointerId);
    row.classList.add("dragging");
  });
  handle.addEventListener("pointermove", (event) => {
    if (handle.hasPointerCapture(event.pointerId)) moveRoute(row, document.elementFromPoint(event.clientX, event.clientY)?.closest(".route-row"));
  });
  handle.addEventListener("lostpointercapture", () => row.classList.remove("dragging"));
  handle.addEventListener("keydown", (event) => {
    if (event.key !== "ArrowUp" && event.key !== "ArrowDown") return;
    event.preventDefault();
    moveRoute(row, event.key === "ArrowUp" ? row.previousElementSibling : row.nextElementSibling);
  });
  const provider = element("select");
  provider.name = "provider_id";
  provider.required = true;
  provider.dataset.initial = route.provider_id;
  provider.setAttribute("aria-label", "Provider");
  const upstream = element("input");
  upstream.name = "upstream_model";
  upstream.required = true;
  upstream.maxLength = 256;
  upstream.value = route.upstream_model;
  upstream.placeholder = "Provider model name, e.g. claude-sonnet-4-6";
  upstream.setAttribute("aria-label", "Provider model name");
  const remove = element("button", "route-remove", "Remove");
  remove.type = "button";
  remove.setAttribute("aria-label", "Remove this provider from the model");
  remove.addEventListener("click", () => {
    const list = document.getElementById("route-list");
    if (rows.children.length === 1) rows.parentElement.remove();
    else row.remove();
    markRoutingDirty();
    if (!list.children.length) empty(list, "No model routes to save.", "Add a model, or save to clear all existing routes.");
    document.getElementById("add-route").focus();
  });
  row.append(handle, provider, upstream, remove);
  rows.append(row);
  updateRouteProviders();
  return row;
}

function addRouteGroup(model = "", routes = [undefined]) {
  const list = document.getElementById("route-list");
  if (!list.querySelector(".route-group")) list.replaceChildren();
  const group = element("section", "route-group");
  const label = element("label", "", "Requested model name");
  const input = element("input");
  input.name = "model";
  input.id = `route-${++state.routeSequence}-model`;
  input.required = true;
  input.maxLength = 256;
  input.value = model;
  input.placeholder = "e.g. my-model";
  label.htmlFor = input.id;
  const rows = element("ol", "route-rows");
  const add = element("button", "secondary route-add", "+ Add provider");
  add.type = "button";
  add.addEventListener("click", () => {
    addRoute(rows).querySelector("select").focus();
    markRoutingDirty();
  });
  group.append(label, input, rows, add);
  list.append(group);
  for (const route of routes) addRoute(rows, route);
  return group;
}

function renderRouting() {
  document.getElementById("routing-strategy").value = state.routing.strategy;
  document.getElementById("route-list").replaceChildren();
  const groups = Map.groupBy(state.routing.routes, (route) => route.model);
  for (const [model, routes] of groups) addRouteGroup(model, routes.sort((a, b) => a.priority - b.priority));
  if (!groups.size) empty(document.getElementById("route-list"), "No model routes configured.", "Add a provider, then create your first route.");
  document.getElementById("routing-dirty").hidden = !state.routingDirty;
}

async function openOAuth(provider) {
  stopOAuth();
  const flow = { provider, login: null, timer: null, controller: new AbortController() };
  state.oauth = flow;
  document.getElementById("oauth-title").textContent = `${provider.label} sign-in`;
  document.getElementById("oauth-description").textContent = "Preparing sign-in.";
  for (const id of ["oauth-link-section", "device-section", "oauth-code-form", "oauth-retry", "oauth-restart"]) document.getElementById(id).hidden = true;
  document.getElementById("oauth-code").value = "";
  for (const control of document.getElementById("oauth-code-form").elements) control.disabled = false;
  delete document.getElementById("oauth-code-form").dataset.busy;
  document.getElementById("oauth-code-form").pendingOperation = null;
  showMessage("oauth-message");
  if (!document.getElementById("oauth-dialog").open) document.getElementById("oauth-dialog").showModal();
  try {
    const login = await api(`/providers/${encodeURIComponent(provider.id)}/logins`, { method: "POST", signal: flow.controller.signal });
    if (state.oauth !== flow) return;
    flow.login = login;
    const url = new URL(login.authorization_url);
    if (!["https:", "http:"].includes(url.protocol)) throw new Error("The provider sign-in URL is invalid.");
    document.getElementById("oauth-link").href = url.href;
    document.getElementById("oauth-link-section").hidden = false;
    document.getElementById("oauth-expiry").textContent = `Sign-in expires: ${date(login.expires_at)}`;
    if (provider.kind === "codex") {
      document.getElementById("oauth-description").textContent = "Open the sign-in page and enter the device code to connect automatically.";
      document.getElementById("device-code").textContent = login.user_code;
      document.getElementById("device-section").hidden = false;
      scheduleOAuth(flow);
    } else {
      document.getElementById("oauth-description").textContent = "Sign in on the provider page, then paste the full code below.";
      document.getElementById("oauth-code-form").hidden = false;
    }
  } catch (error) {
    if (error.name !== "AbortError" && state.oauth === flow) {
      showMessage("oauth-message", explain(error), true);
      document.getElementById("oauth-restart").hidden = false;
    }
  }
}

function scheduleOAuth(flow) {
  clearTimeout(flow.timer);
  if (state.oauth !== flow) return;
  const next = flow.provider.kind === "codex" ? Math.max(1000, (flow.login.interval_seconds || 1) * 1000, Date.parse(flow.login.next_poll_at || "") - Date.now() || 0) : 2000;
  flow.timer = setTimeout(() => pollOAuth(flow), next);
}

async function showOAuthStatus(flow, login) {
  if (state.oauth !== flow) return;
  flow.login = login;
  document.getElementById("oauth-retry").hidden = true;
  if (login.status === "completed") {
    clearTimeout(flow.timer);
    document.getElementById("oauth-link-section").hidden = true;
    document.getElementById("oauth-code-form").hidden = true;
    document.getElementById("device-section").hidden = true;
    document.getElementById("oauth-code").value = "";
    showMessage("oauth-message", "Sign-in complete. Credentials saved.");
    const provider = await api(`/providers/${encodeURIComponent(flow.provider.id)}`, { signal: flow.controller.signal });
    if (state.oauth !== flow) return;
    state.providerVersion += 1;
    state.providers = state.providers.map((item) => item.id === provider.id ? provider : item);
    renderProviders();
    renderOverview();
  } else if (["failed", "expired"].includes(login.status)) {
    clearTimeout(flow.timer);
    showMessage("oauth-message", login.status === "expired" ? "Sign-in has expired. Start a new sign-in." : "Sign-in could not be completed. Start a new sign-in.", true);
    document.getElementById("oauth-code-form").hidden = true;
    document.getElementById("oauth-link-section").hidden = true;
    document.getElementById("oauth-restart").hidden = false;
  } else {
    document.getElementById("device-status").textContent = login.status === "processing" ? "Saving credentials." : "Waiting for authorization.";
    if (flow.provider.kind === "claude") showMessage("oauth-message", "Verifying credentials.");
    scheduleOAuth(flow);
  }
}

async function pollOAuth(flow) {
  if (state.oauth !== flow || !flow.login) return;
  document.getElementById("oauth-retry").hidden = true;
  const path = `/providers/${encodeURIComponent(flow.provider.id)}/logins/${encodeURIComponent(flow.login.id)}`;
  try {
    const login = await api(flow.provider.kind === "codex" ? `${path}/complete` : path, {
      method: flow.provider.kind === "codex" ? "POST" : "GET",
      body: flow.provider.kind === "codex" ? {} : undefined,
      signal: flow.controller.signal,
    });
    await showOAuthStatus(flow, login);
  } catch (error) {
    if (error.name !== "AbortError" && state.oauth === flow) {
      showMessage("oauth-message", explain(error), true);
      if (error.status === 404 || error.status === 409) document.getElementById("oauth-restart").hidden = false;
      else document.getElementById("oauth-retry").hidden = false;
    }
  }
}

for (const button of document.querySelectorAll("[data-view]")) button.addEventListener("click", () => showView(button.dataset.view, true));
for (const button of document.querySelectorAll("[data-close]")) button.addEventListener("click", () => document.getElementById(button.dataset.close).close());
document.getElementById("token-dialog").addEventListener("close", clearToken);
document.getElementById("oauth-dialog").addEventListener("close", stopOAuth);
document.getElementById("login-tab").addEventListener("click", () => selectAuth("login"));
document.getElementById("signup-tab").addEventListener("click", () => selectAuth("signup"));
document.getElementById("metrics-token").addEventListener("change", renderTokenMetrics);
async function reloadUsage() {
  const epoch = state.epoch;
  try { await loadUsage(); }
  catch (error) { if (error.name !== "AbortError" && epoch === state.epoch) showMessage("global-message", explain(error), true); }
}
document.getElementById("usage-token").addEventListener("change", reloadUsage);
document.getElementById("usage-provider").addEventListener("change", () => { renderOverview(); reloadUsage(); });
document.getElementById("usage-model").addEventListener("change", reloadUsage);
for (const button of document.querySelectorAll("[data-granularity]")) {
  button.addEventListener("click", () => {
    for (const other of document.querySelectorAll("[data-granularity]")) other.setAttribute("aria-pressed", String(other === button));
    reloadUsage();
  });
}

for (const [id, signup] of [["login-form", false], ["signup-form", true]]) {
  const form = document.getElementById(id);
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (state.authBusy || !state.apiUrl) return;
    state.authBusy = true;
    const epoch = state.epoch;
    await submit(form, "auth-message", async (data) => {
      const credentials = { email: data.get("email"), password: data.get("password") };
      if (signup) {
        await api("/accounts", { method: "POST", authenticated: false, body: { ...credentials, label: data.get("label").trim(), signup_code: data.get("signup_code").trim() } });
        document.getElementById("signup-code").value = "";
        document.getElementById("login-email").value = credentials.email;
        showMessage("auth-message", "Account created. Signing in.");
      }
      try {
        const result = await api("/sessions", { method: "POST", authenticated: false, body: credentials });
        await enterAccount(result.account);
      } catch (error) {
        if (signup && error.name !== "AbortError") {
          selectAuth("login");
          throw new Error(`Your account was created. Please sign in. ${explain(error)}`);
        }
        throw error;
      }
    });
    if (epoch === state.epoch) state.authBusy = false;
  });
}

document.getElementById("token-form").addEventListener("submit", (event) => {
  event.preventDefault();
  submit(event.currentTarget, "token-message", async (data) => {
    if (!state.tokens) throw new Error("Wait for the token list to load, then try again.");
    const issued = await api("/api-tokens", { method: "POST", body: { label: data.get("label").trim() } });
    state.tokenVersion += 1;
    const { token, ...metadata } = issued;
    state.tokens.push(metadata);
    document.getElementById("token-label").value = "";
    clearToken();
    document.getElementById("issued-token").value = token;
    document.getElementById("token-dialog").showModal();
    renderTokens();
    await loadMetrics();
  });
});

document.getElementById("copy-token").addEventListener("click", async () => {
  const epoch = state.epoch;
  try {
    await navigator.clipboard.writeText(document.getElementById("issued-token").value);
    if (epoch === state.epoch && document.getElementById("token-dialog").open) showMessage("copy-message", "Token copied.");
  } catch {
    if (epoch === state.epoch && document.getElementById("token-dialog").open) {
      document.getElementById("issued-token").select();
      showMessage("copy-message", "Clipboard access is unavailable. Copy the selected token manually.", true);
    }
  }
});

document.getElementById("provider-kind").addEventListener("change", (event) => {
  const connection = document.getElementById("provider-connection");
  const kind = event.target.value;
  // Created on demand because a hidden required field would block submission.
  connection.replaceChildren(
    ...(kind === "openai_compatible" ? endpointFields("new") : []),
    ...(apiKeyKinds.has(kind) ? [apiKeyField("new")] : []),
  );
  connection.hidden = !apiKeyKinds.has(kind);
});
document.getElementById("provider-form").addEventListener("submit", (event) => {
  event.preventDefault();
  submit(event.currentTarget, "provider-message", async (data) => {
    if (!state.providers) throw new Error("Wait for the provider list to load, then try again.");
    const provider = await api("/providers", { method: "POST", body: Object.fromEntries(data) });
    state.providerVersion += 1;
    state.providers.push(provider);
    document.getElementById("provider-label").value = "";
    const key = document.getElementById("provider-api-key-new");
    if (key) key.value = "";
    renderProviders();
    updateRouteProviders();
    renderOverview();
    showMessage("provider-message", apiKeyKinds.has(provider.kind) ? "Provider added. Its API key cannot be viewed again." : "Provider added. Sign in to connect your subscription account.");
  });
});

document.getElementById("routing-form").addEventListener("input", markRoutingDirty);
document.getElementById("routing-form").addEventListener("change", markRoutingDirty);
document.getElementById("add-route").addEventListener("click", () => {
  const group = addRouteGroup();
  markRoutingDirty();
  group.querySelector("input").focus();
});
document.getElementById("routing-form").addEventListener("submit", (event) => {
  event.preventDefault();
  const routes = [...document.getElementById("route-list").querySelectorAll(".route-group")].flatMap((group) => [...group.querySelectorAll(".route-row")].map((row, priority) => ({
    model: group.querySelector("[name=model]").value.trim(),
    provider_id: row.querySelector("[name=provider_id]").value,
    upstream_model: row.querySelector("[name=upstream_model]").value.trim(),
    priority,
  })));
  submit(event.currentTarget, "routing-message", async (data) => {
    const routing = await api("/routing", { method: "PUT", body: { strategy: data.get("strategy"), routes } });
    state.routingVersion += 1;
    state.routing = routing;
    state.routingDirty = false;
    renderRouting();
    renderOverview();
    // Removing a route can reset the charted model.
    reloadUsage();
    showMessage("routing-message", "Model routes saved.");
  });
});

document.getElementById("account-form").addEventListener("submit", (event) => {
  event.preventDefault();
  submit(event.currentTarget, "account-message", async (data) => {
    state.account = await api("/account", { method: "PATCH", body: { label: data.get("label").trim() } });
    renderAccount();
    showMessage("account-message", "Account name saved.");
  });
});

document.getElementById("oauth-code-form").addEventListener("submit", (event) => {
  event.preventDefault();
  const flow = state.oauth;
  if (!flow?.login) return;
  submit(event.currentTarget, "oauth-message", async (data) => {
    try {
      const login = await api(`/providers/${encodeURIComponent(flow.provider.id)}/logins/${encodeURIComponent(flow.login.id)}/complete`, { method: "POST", body: { code: data.get("code").trim() }, signal: flow.controller.signal });
      await showOAuthStatus(flow, login);
    } catch (error) {
      if (error.name !== "AbortError" && state.oauth === flow && error.status !== 400) document.getElementById("oauth-restart").hidden = false;
      throw error;
    }
  });
});
document.getElementById("oauth-retry").addEventListener("click", () => { if (state.oauth) pollOAuth(state.oauth); });
document.getElementById("oauth-restart").addEventListener("click", () => { if (state.oauth) openOAuth(state.oauth.provider); });

document.getElementById("refresh-button").addEventListener("click", async (event) => {
  if (state.view === "routing" && state.routingDirty && !window.confirm("Discard unsaved routing changes and reload?")) return;
  const button = event.currentTarget;
  const epoch = state.epoch;
  button.disabled = true;
  showMessage("global-message");
  try {
    if (state.view === "tokens") await loadTokens();
    else if (state.view === "providers") await loadProviders();
    else if (state.view === "routing") await Promise.all([loadProviders(), loadRouting()]);
    else if (state.view === "account") { state.account = await api("/account"); renderAccount(); }
    else {
      const tasks = [loadTokens(), loadProviders(), loadUsage()];
      if (!state.routingDirty) tasks.push(loadRouting());
      await Promise.all(tasks);
    }
  } catch (error) {
    if (error.name !== "AbortError" && epoch === state.epoch) showMessage("global-message", explain(error), true);
  } finally { if (epoch === state.epoch) button.disabled = false; }
});

document.getElementById("logout-button").addEventListener("click", async (event) => {
  const button = event.currentTarget;
  invalidateRequests();
  button.disabled = true;
  try {
    await api("/session", { method: "DELETE" });
    showAuth("You have signed out.");
    document.title = "llmproxy · Dashboard";
  } catch (error) {
    if (error.name !== "AbortError") showMessage("global-message", `Could not sign out. ${explain(error)}`, true);
  } finally { button.disabled = false; }
});

async function start() {
  try {
    const response = await fetch("/config.json", { cache: "no-store", credentials: "omit" });
    if (!response.ok) throw new Error("Could not load the configuration file.");
    const config = await response.json();
    const url = new URL(config.apiUrl);
    if (!["https:", "http:"].includes(url.protocol) || url.username || url.password || url.search || url.hash || url.pathname !== "/") throw new Error("The API URL configuration is invalid.");
    state.apiUrl = url.origin;
    try {
      const account = await api("/account", { authenticated: false });
      await enterAccount(account);
    } catch (error) {
      if (error.name === "AbortError") return;
      showAuth(error.status === 401 ? "" : explain(error));
    }
  } catch (error) {
    document.getElementById("boot").textContent = `Could not start the dashboard. ${explain(error)}`;
  }
}

start();
