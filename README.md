# llmproxy

A Rust LLM proxy for subscriptions and API keys with separate API, gateway, and provider modules.

- `POST /v1/chat/completions` and `POST /v1/responses` with ordered text and image input, streaming or collected.
- `POST /v1/images/generations` and `POST /v1/images/edits` through Codex, the OpenAI API, or an OpenAI-compatible API, returning one base64 image.
- `GET /v1/models` listing the model aliases routed to the account's enabled providers.
- Codex OAuth and HTTP inference directly, without invoking Codex CLI.
- Claude through the official [Claude Code](https://code.claude.com/docs/en/overview) executable using `claude -p`.
- The OpenAI Responses API and Anthropic Messages API directly over HTTP with stored API keys.
- OpenRouter and other OpenAI-compatible APIs through Chat Completions or Responses at a configurable base URL.
- Client-defined function calls/results and native web search where the provider supports them.
- Accounts support multiple API tokens. PostgreSQL records request metadata and token usage per account.
- Email/password management login, signup codes, provider login, routing configuration, and per-token metrics.
- An English static dashboard served by a separate Nginx image, calling the API directly from the browser.
- JSON request/response and operational logs on stdout, including the provider, status, and explanation of each upstream rejection; Prometheus at `/metrics` and liveness at `/health`.

## Run

Install Rust and use PostgreSQL 17 or later. Generate a dedicated management signing key once with `openssl rand -hex 32` and save the result in your secret manager. Set `MANAGEMENT_JWT_SECRET` to the same value on every API replica and keep it across restarts. The example reads it from a mounted secret file. The API requires at least 32 bytes. Keep the key out of TOML and source control.

```sh
export DATABASE_URL='postgres://user:password@127.0.0.1:5432/llmproxy'
export MANAGEMENT_JWT_SECRET="$(cat /run/secrets/management-jwt)"
cp config.example.toml config.toml
cargo run --locked
```

Set `claude_executable` to the absolute path of the Claude binary. `LLMPROXY_CONFIG` selects a configuration file; the default is `config.toml`. TOML contains host settings; accounts, provider instances, and model routes are managed through the API and stored in PostgreSQL. Database migrations run on startup. OAuth setup and maintenance do not submit inference requests.

The server defaults to `127.0.0.1:8080`. Operational endpoints share the listener. For remote access, place it behind your normal TLS/network boundary.

## Container and Kubernetes

GitHub Actions builds `ghcr.io/dlunch/llmproxy` and `ghcr.io/dlunch/llmproxy-dashboard` independently for `linux/amd64` and `linux/arm64`, on matching native runners. The dashboard is also built for `linux/arm/v7`. Pull requests build without publishing. Main pushes publish `latest` and `sha-<full-commit>` for both images; `v*` tags publish the tag name and commit tag. Authentication uses the workflow's `GITHUB_TOKEN` with package write permission.

The API image runs as UID/GID 1000 and bundles the unmodified official Claude Code binary. Each build resolves the official latest release and verifies its download against the official SHA-256 manifest. The remote version file participates in Docker's cache key, so a new release invalidates the download layer. Update Claude by rebuilding and deploying a new image. Subscription credentials remain in PostgreSQL. Use `listen = "0.0.0.0:8080"` in the mounted configuration and a database address reachable from the container:

```sh
docker run --rm -p 127.0.0.1:8080:8080 \
  --env DATABASE_URL --env MANAGEMENT_JWT_SECRET \
  --mount type=bind,src="$PWD/config.toml",dst=/etc/llmproxy/config.toml,readonly \
  ghcr.io/dlunch/llmproxy:latest
```

Build the API locally with `docker build -t llmproxy .`. The dashboard uses [unprivileged Nginx](https://github.com/nginx/docker-nginx-unprivileged) to serve only static files. For local development, keep the example API configuration's `dashboard_origin = "http://127.0.0.1:8081"` and `cookie_secure = false`, then run:

```sh
docker build -t llmproxy-dashboard ./dashboard
docker run --rm --read-only --tmpfs /tmp \
  -p 127.0.0.1:8081:8080 llmproxy-dashboard
```

Open `http://127.0.0.1:8081`. Its default `config.json` points directly to the API at `http://127.0.0.1:8080`. The dashboard supports signup/login, account settings, provider login or API keys and configuration, routing, and API tokens with usage statistics. Token secrets are shown once and are not saved in browser storage. To change the API address outside Helm, mount a `config.json` containing `{"apiUrl":"https://api.example.com"}` at `/usr/share/nginx/html/config.json`.

For Kubernetes, provision the database connection and signing key in existing Secrets in the release namespace. The default entries are `DATABASE_URL` and `MANAGEMENT_JWT_SECRET`. Choose two public origins under the same site. Set their actual addresses when installing the [Helm chart](charts/llmproxy/README.md); the following domains are examples:

```sh
helm upgrade --install llmproxy ./charts/llmproxy \
  --set database.existingSecret=llmproxy-database \
  --set managementJwt.existingSecret=llmproxy-management \
  --set dashboard.apiUrl=https://api.example.com \
  --set dashboard.origin=https://dashboard.example.com \
  --set image.tag='sha-<full-commit>' \
  --set dashboard.image.tag='sha-<full-commit>'
```

The chart creates separate API and dashboard Deployments and ClusterIP Services, each on port 8080. Route the API domain to the `llmproxy` Service and the dashboard domain to `llmproxy-dashboard` through your existing HTTPS routing. The API domain serves management, completion, and streaming requests; the browser calls it directly. Nginx does not proxy API traffic. Both deployments support multiple replicas and rolling updates. PostgreSQL row locks serialize credential refresh across API replicas; neither application needs persistent volumes or sticky sessions.

## Accounts and management API

Before upgrading an existing deployment, remove all `[[providers]]` entries and set the host's `claude_executable`; the old configuration is rejected. Stop older API replicas before upgrading. The migration consolidates credentials into one row per provider in `provider_credentials` and preserves request history. Resolve conflicting credentials for the same provider ID or credentials that disagree with the assigned kind before upgrading. Providers with an unresolved kind stay inactive until an operator assigns it. Existing accounts need a normalized unique email and Argon2 PHC password hash before management login; existing inference tokens continue to work.


Issue a single-use signup code against the initialized database:

```sh
psql "$DATABASE_URL" -XAt -v ON_ERROR_STOP=1 -f scripts/issue-signup-code.sql
```

The script prints the code once and stores only its SHA-256 digest. Signup consumes the code atomically with account creation. Email is the login identifier; no email delivery or verification is required. Passwords are stored as Argon2 hashes.

Create a private `signup.json` containing `email`, `password` (8–1024 bytes), `label`, and `signup_code`. Create a private `login.json` containing the same `email` and `password`, then register and sign in:

```sh
curl http://127.0.0.1:8080/management/accounts \
  -H 'Content-Type: application/json' -H 'X-LLMProxy-Management: 1' \
  --data-binary @signup.json
curl http://127.0.0.1:8080/management/sessions \
  -H 'Content-Type: application/json' -H 'X-LLMProxy-Management: 1' \
  --data-binary @login.json -c session.cookies
curl http://127.0.0.1:8080/management/account -b session.cookies
```

Login returns the account under `account` and sets a signed JWT in the HttpOnly, SameSite=Strict `llmproxy_session` cookie scoped to `/management`. The JWT has no expiry. Browser retention is the only time limit. The cookie persists across restarts for up to [400 days](https://developer.chrome.com/blog/cookie-max-age-expires) from login (`Max-Age=34560000`). Browsers can remove it sooner. Requests do not renew it.

Logout clears the cookie and signs the account out **on every device** by advancing its login generation. Disabling the account blocks access while it is disabled. A copied JWT can outlive the browser cookie. Rotating the signing key and restarting all replicas signs **every account** out. Upgrading from database sessions also requires a new login. Inference API tokens are independent.

`cookie_secure` defaults to `true` and requires HTTPS. The example configuration disables it for local HTTP development. All management mutations, including signup and login, require `X-LLMProxy-Management: 1`. Management CORS allows credentials from only the configured `dashboard_origin`; inference endpoints do not enable CORS. Use HTTPS sibling domains so the management cookie remains same-site. Inference bearer tokens do not authenticate management endpoints.

Authenticated endpoints are scoped to the signed-in account. Prefix each path below with `/management` and send the management cookie:

| Method and path | Request or result |
| --- | --- |
| `GET /account`, `PATCH /account` | Read account; update `{"label":"Personal"}` |
| `DELETE /session` | Sign this account out everywhere and clear the cookie |
| `GET /api-tokens`, `POST /api-tokens` | List tokens; create with `{"label":"Laptop"}` |
| `DELETE /api-tokens/{id}` | Revoke an inference token |
| `GET /api-tokens/{id}/metrics` | Request outcomes, usage, and execution latency for that token |
| `GET /usage?granularity={day,hour}&time_zone={IANA zone}[&token_id={id}][&provider_id={id}][&upstream_model={name}]` | Usage per local day for the last 30 days or per local hour for the last 48 hours, for the account, optionally narrowed to one of its tokens, a provider, or an upstream model |
| `GET /providers`, `POST /providers` | List providers; register `{"kind":"codex","label":"Main"}` or `{"kind":"openai","label":"Main","api_key":"..."}` |
| `GET /providers/{id}`, `PATCH /providers/{id}` | Read provider; update `label`, `enabled`, or an `openai_compatible` provider's `base_url` and `api` |
| `PUT /providers/{id}/api-key` | Replace an `anthropic`, `openai`, or `openai_compatible` provider's key with `{"api_key":"..."}` |
| `GET /routing`, `PUT /routing` | Read or atomically replace routing strategy and all model routes |

API-token creation returns the plaintext `token` once. Store it securely; subsequent reads return only metadata. Multiple tokens can belong to one account, and revocation preserves request history and metrics. Token metrics sum reported input, cached input, and output tokens and known `cost_usd`, expose `missing_usage_requests`, and include cancelled or failed requests with usage. The usage series buckets requests by start time in the given time zone, ends at the current bucket, and includes empty buckets; each bucket carries `start`, `request_count`, and the same token and cost sums as token metrics. `mean_execution_latency_ms` averages the persisted request interval; it excludes client authentication and routing, unlike the end-to-end Prometheus request histogram.

For inference, send `Authorization: Bearer <token>` with every request. Missing, malformed, invalid, or revoked tokens return HTTP 401. Disabled accounts cannot use inference or management endpoints.

## Provider setup

Register a provider through `POST /management/providers` with `kind` set to `codex`, `claude`, `anthropic`, `openai`, or `openai_compatible`, a `label`, and optional `enabled` (default `true`). Keep the returned `id` for login and routing. An account can own multiple instances of each kind. Provider metadata never includes credentials or API keys; `authenticated` reports whether credentials have been saved, not whether the upstream subscription or key remains valid.

For `anthropic`, `openai`, and `openai_compatible`, include the required `api_key` in the registration request. After trimming surrounding whitespace, the key must contain 1 to 1024 printable ASCII characters with no spaces. Replace it with `PUT /management/providers/{id}/api-key`. The key is stored in PostgreSQL, never returned, and not checked upstream until inference uses it.

For `codex` and `claude`, start login with `POST /management/providers/{id}/logins`. The response includes the login `id`, `authorization_url`, expiry, and Codex's `user_code`. Open the URL and complete the provider's authorization steps. Submit completion to `POST /management/providers/{id}/logins/{login_id}/complete`:

- **Codex:** send `{}` to poll the device login, respecting `interval_seconds` and `next_poll_at`. A pending attempt returns HTTP 202; successful credential persistence returns 200.
- **Claude:** send `{"code":"<authorization_code#state>"}` with the complete value from the authorization page. The server verifies state and completes the PKCE exchange.

`GET /management/providers/{id}/logins/{login_id}` reports `pending`, `processing`, `completed`, `failed`, or `expired`. Expired or failed completion returns 409; start a new login to retry. Starting a new login replaces the previous attempt but cannot replace an in-flight exchange. Credentials and intermediate secrets remain in PostgreSQL, and concurrent replicas coordinate exchanges and refreshes with row locks. Repeating an already completed login is safe.

Set model aliases with `PUT /management/routing`. This replaces the entire account configuration atomically; include every route to retain:

```json
{
  "strategy": "least_used",
  "routes": [
    {"model": "codex", "provider_id": "<Codex provider id>", "upstream_model": "gpt-5.4", "priority": 0},
    {"model": "openai", "provider_id": "<OpenAI provider id>", "upstream_model": "gpt-5.4", "priority": 0},
    {"model": "claude", "provider_id": "<Claude provider id>", "upstream_model": "claude-sonnet-4-6", "priority": 0},
    {"model": "claude", "provider_id": "<Anthropic provider id>", "upstream_model": "claude-sonnet-4-6", "priority": 1}
  ]
}
```

`model` is the client-facing alias; `upstream_model` is the provider model name. Multiple providers can serve the same alias. These example names are not an entitlement check. Only enabled providers owned by the requesting account participate in routing. Sign in or save an API key before sending inference. Provider and route changes apply without restarting the service.

### Automatic OAuth refresh

While the service is running, enabled OAuth providers belonging to enabled accounts are checked at startup and every minute, even without inference traffic. At most four maintenance refreshes run at once; shutdown drains started work without starting queued refreshes. Access tokens are refreshed within five minutes of expiry, or after 24 hours without a successful token update. Credentials without an access-token expiry are refreshed hourly. These checks call only OAuth endpoints and do not generate billable model requests.

Fresh credentials are read without an exclusive lock. PostgreSQL row locks coordinate refresh across requests and replicas; credentials are reread under the lock before exchanging a token. Shutdown waits for in-flight refreshes to be saved. Failed attempts are retried on the next check. Revoked refresh tokens and absolute login expiry still require a new login, and credentials cannot be maintained while the service is stopped.

### Codex

Device login uses the same authentication entrypoint and client ID as the Codex CLI, without a CLI subprocess. The authentication implementation follows the [official Codex source](https://github.com/openai/codex/tree/091008729d5572712ac08964a9602eb71cf31428/codex-rs/login/src); device login must be enabled for the upstream account. The proxy uses `https://chatgpt.com/backend-api/codex/responses`, with subscription bearer and account headers. To allow failover to a billed OpenAI API provider, explicitly route the same alias to that provider.

Image generation uses `https://chatgpt.com/backend-api/codex/images/generations` with the same credentials. Route an alias to a Codex provider with an image `upstream_model` such as `gpt-image-2`, then send `{"model":"<alias>","prompt":"..."}` to `POST /v1/images/generations`. Optional `size`, `quality`, and `background` strings are forwarded unchanged. The response is `{"created":...,"data":[{"b64_json":"..."}]}` plus `usage` when the upstream reports it.

`POST /v1/images/edits` takes the same JSON fields plus a required `images` array of `{"image_url":"..."}` references, typically base64 data URLs, and uses `https://chatgpt.com/backend-api/codex/images/edits`.

### OpenAI API

The proxy sends Chat Completions and Responses requests to `https://api.openai.com/v1/responses` with the saved key as a bearer token. It requests a stream with `store: false` and supports web search and hosted Code Interpreter (`{"type":"code_interpreter","container":{"type":"auto"}}`) on models that offer them. For image generation and edits, use the JSON formats above with an OpenAI provider and a GPT Image model. The proxy calls `/v1/images/generations` or `/v1/images/edits` on the same API host.

### OpenAI-compatible APIs

Register OpenRouter, or any other server with an OpenAI-style API, with its base URL and the protocol to use:

```json
{"kind": "openai_compatible", "label": "OpenRouter", "base_url": "https://openrouter.ai/api/v1", "api": "chat_completions", "api_key": "<key>"}
```

`api` is `chat_completions` or `responses`; the proxy appends `/chat/completions` or `/responses` to `base_url`. It is independent of the protocol your client uses, because the proxy converts messages, function calls, and streams between the two. The base URL must be on the public internet: private, loopback, link-local, and other reserved addresses are rejected when the URL is saved and again when its host name is resolved for a request. `api_key` is required even if the server ignores it; any placeholder works.

With `chat_completions`, developer messages are sent as system messages, output limits as `max_tokens`, and native search as `web_search_options: {}`; hosted Code Interpreter is ignored. On OpenRouter, an upstream model name such as `openai/gpt-5.4:online` enables search for every request on that route. Reasoning output is not forwarded. The proxy records the `cost` OpenRouter reports as `cost_usd`.

Image requests use the JSON formats above and go to `/images/generations` under either protocol. Edits go to the same path with the reference images in `input_references`, as OpenRouter defines; other servers may ignore that field and generate an image without them.

HTTP 402 and 429 reroute the request to another provider. HTTP 403 fails only that request, because OpenRouter uses it for moderation; this also covers OpenRouter key spending limits, which therefore do not reroute.

### Claude

The container includes the official executable at `/usr/local/bin/claude`. For a host installation, follow the [official setup instructions](https://code.claude.com/docs/en/setup) and set `claude_executable` in `config.toml` to its absolute path. The management login flow stores the subscription credentials and account metadata needed by the executable.

Anthropic documents [conditional permission to preinstall unmodified Claude Code](https://code.claude.com/docs/en/legal-and-compliance#can-customers-offer-claude-code-in-their-products). This project is intended for personal, self-hosted use; that preinstallation permission does not authorize collecting other users' Claude credentials or intermediating their subscription usage. Review the linked authentication conditions before adapting it into a third-party service.

The host owns refresh tokens and initializes private account metadata for each invocation. Each CLI receives only its access token, allowing calls using the same provider ID to run concurrently. When the CLI requests a replacement token through its OAuth control protocol, the host coordinates refresh under a short PostgreSQL row lock and persists the result before replying. Concurrent refresh requests reuse a newer stored token. Cancellation does not discard an exchange that has already started. Child configuration, conversation history, and caches are not written back into the database.

Each inference gets a private temporary working directory and a cleared process environment. Safe mode preserves subscription login while disabling user customizations; no inherited API-key/provider environment variables are passed. Built-in tools are disabled except `WebSearch` when requested. MCP configuration contains only the proxy's in-process function-schema bridge. Server shell/file tools are never exposed.

Conversation history is resumed from a private temporary JSONL transcript, preserving assistant messages and function results. The transcript is deleted when the request finishes; session persistence is disabled. Function calls are handed back after the complete assistant turn, and the CLI is stopped before executing client functions. Search remains provider-executed. Claude's own agent context/reminders can still differ from a raw model API, and administrator-managed Claude policies still apply.

### Anthropic API

The proxy streams `https://api.anthropic.com/v1/messages` with the provider's key in `x-api-key` and `anthropic-version: 2026-10-21`, without a subprocess. Requests omit thinking and beta options, and cache only when the client asks (see [Prompt caching](#prompt-caching)). `max_tokens` defaults to 64,000 when the client sets no output limit. Native search uses the `web_search_20250305` server tool; when the server-side search loop pauses a turn, the proxy resends the request with the paused assistant content and continues the same client stream, summing usage across those requests.

## Requests

```sh
curl http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer $LLMPROXY_API_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"model":"codex","messages":[{"role":"user","content":"Hello"}],"stream":true}'

curl http://127.0.0.1:8080/v1/responses \
  -H "Authorization: Bearer $LLMPROXY_API_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"model":"claude","input":"Find recent Rust news","tools":[{"type":"web_search"}]}'
```

Set `LLMPROXY_API_TOKEN` to an issued inference token. Chat Completions requests use `web_search_options: {}` for native search. Responses accepts `web_search` and `web_search_preview`. Repeated search tools enable one search tool with default settings. The proxy ignores location, context, and domain filters.

All four inference routes accept JSON bodies up to **32 MiB**, including base64 data. To interleave images and text, send a user message with a `content` array. Each image URL must be HTTPS or an inline `data:image/png;base64,...` URL with the image's media type. File IDs are unsupported.

- Chat Completions accepts `{"type":"text","text":"..."}` and `{"type":"image_url","image_url":{"url":"..."}}`. The proxy ignores `detail`.
- Responses accepts `{"type":"input_text","text":"..."}` and `{"type":"input_image","image_url":"..."}`. A `function_call_output` item can also use these parts in its `output` array or supply a string.

For client functions, use standard Chat Completions function tools and `assistant.tool_calls` / `tool` messages, or Responses `function` tools and `function_call` / `function_call_output` input items. The client executes the function; send its result in the next request together with the conversation history. The proxy does not persist Responses objects or support `previous_response_id` retrieval/chaining.

Inference ignores unknown fields, unsupported options, and unrecognized tool types. Malformed requests, undefined function choices, and conversations that cannot be represented return HTTP 400. The proxy serves one result regardless of `n`, ignores `store`, and prefers `max_completion_tokens` over `max_tokens`. Unknown tool choices and `required` without tools fall back to `auto`.

Codex, the OpenAI API, OpenAI-compatible APIs, and the Anthropic API support forced function selection and strict schemas. Claude Code treats forced choices as automatic and ignores `strict`. The OpenAI, OpenAI-compatible, and Anthropic APIs forward output limits. Only the Anthropic API and the `chat_completions` protocol forward stop sequences. Only the OpenAI and OpenAI-compatible APIs forward `temperature` and `top_p`, which some models may reject. Streaming failures never become successful terminal events; length-limited Responses use `response.incomplete`.

Opaque reasoning items are not retained across requests. Function-call transport is covered by local fixtures, but equivalent reasoning context and live continuation across all Codex models have not been established.

### Prompt caching

The proxy enables prompt caching only through these client fields:

- Top-level `cache_control` (for example `{"type":"ephemeral"}`) on either protocol. The Anthropic API receives it verbatim as its top-level `cache_control` (automatic caching), and OpenAI-compatible APIs receive it unchanged.
- `cache_control` on an individual content part, as in OpenRouter and LiteLLM, for example `{"type":"text","text":"...","cache_control":{"type":"ephemeral"}}`; in Responses, the same field on `input_text`, `input_image`, or `output_text` parts. The Anthropic API receives it on the corresponding content block, and `chat_completions` upstreams on the corresponding content part. A marker on any part of a `tool` message or `function_call_output` is placed on the enclosing `tool_result` block. When any system or developer part carries a marker, `system` is sent as one text block per part instead of a single string joined with blank lines.
- `prompt_cache_key` on either protocol. Codex, the OpenAI API, and OpenAI-compatible APIs receive it verbatim.

Each provider ignores the fields it has no equivalent for: Codex and the OpenAI API ignore `cache_control`, `responses` upstreams ignore it on content parts, the Anthropic API ignores `prompt_cache_key`, and Claude Code ignores both because the CLI places its own cache breakpoints. The proxy forwards `cache_control` values without validating them; the Anthropic API reports invalid values as `invalid_request`.

## Routing and extension points

`core::Provider` normalizes provider events. `gateway::RoutingPolicy` receives the full normalized request, account token totals, provider usage/quota state, and explicit routes. Register your own trait implementation in the composition layer. API adapters consume the same gateway; they do not contain provider-specific selection logic.

For API-key providers, HTTP 400 and 413 return the upstream explanation as `invalid_request`. HTTP 401 and 403 mark the current credentials as rejected, and 429 maps to `quota_exceeded`. The gateway can try another route for rejected credentials or quota exhaustion before streaming begins. Replacing the key clears the rejection. API-key providers do not record subscription quota windows.

The configured policy matches model aliases exactly and excludes exhausted fresh quota windows. The default `least_used` strategy chooses the provider with the lowest accumulated usage; `priority` chooses the lowest route priority number. Ties are resolved by provider ID. Account usage is available to custom policies. No model substitution occurs unless explicitly configured under an alias. Unknown or stale quota stays unknown; five-minute-old snapshots and expired windows do not block selection. Codex reports window snapshots through headers/events. Claude's returned five-hour and seven-day window observations are collected when available; missing windows remain unknown. Exhausted Claude base windows exclude the provider while fresh even if Claude permits extra paid usage. Quota belongs to the current provider login, so relogin does not reuse an old account's observations. Routing is advisory, not a reservation or strict spending limit.

## Records, logs, and metrics

New requests record account ID, API-token ID, model/provider selection, timestamps, outcome, nullable input, cached input, and output token counts, and a nullable USD cost, recorded only when the provider reports one, as Claude Code does. Cached input tokens are cache reads and are included in input tokens. There is no separate audit ledger. PostgreSQL does **not** store prompts, responses, function definitions, or tool results. Usage missing from a provider stays null, including interrupted work.

```sql
SELECT account_id, count(*) AS requests,
       sum(input_tokens) AS input_tokens, sum(cached_tokens) AS cached_tokens,
       sum(output_tokens) AS output_tokens, sum(cost_usd) AS cost_usd
FROM requests GROUP BY account_id;

SELECT provider_id, request_count, succeeded_requests, failed_requests,
       cancelled_requests, timed_out_requests, interrupted_requests,
       input_tokens, cached_tokens, output_tokens, cost_usd,
       missing_usage_requests, mean_latency_ms, last_request_at
FROM provider_statistics
WHERE account_id = '11111111-1111-4111-8111-111111111111'
ORDER BY provider_id;

SELECT id, requested_model, provider_id, started_at, finished_at,
       outcome, input_tokens, cached_tokens, output_tokens, cost_usd
FROM requests
WHERE account_id = '11111111-1111-4111-8111-111111111111'
ORDER BY started_at DESC;
```

`provider_statistics` derives per-instance statistics from request records, including instances with no requests. Token and cost totals sum only known values and stay null if none are known; requests recorded before cached-token and cost tracking have neither; `missing_usage_requests` exposes unreported usage. Latency averages finished requests in milliseconds. The view also exposes `running_requests`.

Routing reads stored `input_tokens`/`output_tokens` totals on `accounts` and `provider_instances`, avoiding a history scan on every request. A database trigger updates both totals atomically with request usage changes, including reported usage on failed or cancelled requests. Unknown usage contributes zero to routing totals while remaining null in request records. Counter updates briefly serialize completions for the same account. The usage-totals migration initializes existing data while holding a request writer lock; it does not discard history. Treat these totals as database-maintained fields.

Stdout uses tracing's JSON format. Inference logs correlate JSON bodies by `request_id` and `account_id`. Each SSE stream produces one `api_response` record with the assembled response and known usage. A mid-stream failure preserves partial output and error details with `status: "failed"`. A client disconnect preserves partial output with `status: "cancelled"`. Request logs replace image parts’ URLs with `[image]` and record edit references by count. Generated images are logged by size. Request bodies and function arguments/results can contain sensitive application content, as requested; authentication headers and provider credentials are never added by the logger. Management request bodies are not logged. Configure stdout retention/access in your deployment. `RUST_LOG` controls filtering; the default includes `llmproxy=info`.

Log output runs on a dedicated worker with a bounded 256-record queue and a standard output buffer flushed between batches. Formatting still runs on the caller; a full queue applies backpressure instead of dropping records. Graceful shutdown drains queued output and reports sink failures. The queue bounds record count rather than bytes, and a stalled stdout sink can delay requests or shutdown.

Prometheus exposes inference outcome counters, active requests, latency, provider errors, and observed token counters with provider ID and API-token ID labels. `llmproxy_rejected_requests_total` separately counts authenticated requests rejected before durable admission, such as unavailable routes or exhausted quota; these are absent from request-history metrics. Authentication failures are excluded. Labels never contain token secrets, account IDs, or arbitrary model input.

`llmproxy_stage_duration_seconds` measures `authentication`, `routing`, `credential_read`, `credential_lock`, `credential_refresh`, `provider_setup`, and `first_text`; background work uses separate `maintenance_credential_lock` and `maintenance_credential_refresh` stages. Stage labels are fixed and buckets include millisecond-scale durations.

The request-duration histogram starts at inference handler entry and ends after durable terminal accounting, including authentication and routing. Framework body extraction before handler entry and final client network drain are outside that interval. `first_text` ends at the first nonempty text delta received by the gateway; metadata, empty deltas, and tool-only responses do not count. Provider setup ends when `infer` or `generate_image` returns its stream. For OpenAI and Codex images, this includes waiting for upstream response headers. Stage durations can overlap and should not be summed. Failed authentication contributes an authentication timing but is rejected before provider accounting.

## Verification

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
helm lint charts/llmproxy --set database.existingSecret=llmproxy-database \
  --set managementJwt.existingSecret=llmproxy-management \
  --set dashboard.apiUrl=https://api.example.com \
  --set dashboard.origin=https://dashboard.example.com
python3 tests/helm_chart.py
# Use a disposable PostgreSQL database; tests isolate their tables in random schemas.
export TEST_DATABASE_URL=postgres://user:password@127.0.0.1:5432/llmproxy_test
cargo test --locked -- --include-ignored --skip actual_cli_roundtrips --skip proxy_latency_benchmark
# Optional: exercise the actual Claude executable against a fake local API.
CLAUDE_TEST_EXECUTABLE=/absolute/path/to/claude \
  cargo test --locked --test claude_provider actual_cli_roundtrips -- --ignored
```

For browser integration checks, install Playwright with Chromium in your test environment and run `node tests/dashboard.cjs` with `DASHBOARD_TEST_URL` and a fresh `DASHBOARD_SIGNUP_CODE`. Point the static site's `config.json` at a disposable API/database on a separate origin, and set that API's `dashboard_origin` accordingly. The test creates an account and exercises token, provider, routing, and session flows; OAuth UI responses use local fixtures. Set `DASHBOARD_SCREENSHOTS` to retain desktop/mobile screenshots.

Subprocess fixtures require Python 3. Chart checks require Helm, Python 3.11+, and PyYAML. Database-dependent tests are explicitly ignored unless selected. The actual-Claude test requires both `TEST_DATABASE_URL` and `CLAUDE_TEST_EXECUTABLE`; it runs the executable against a fake local API and does not contact a real subscription account. Other provider tests use local HTTP/subprocess fixtures. See the QA report for the actual checks performed and account-dependent limitations. Replicas must use the same provider ID for a shared upstream credential so that PostgreSQL credential locks coordinate them.

Run the request-path latency benchmark separately with a disposable `TEST_DATABASE_URL`:

```sh
cargo test --release --locked --test api_integration proxy_latency_benchmark -- --ignored --nocapture
```

It measures first-frame, first-text, complete-response latency, and throughput for both APIs at concurrency one and four. Scenarios cover short responses, 128 KiB input with 2,048 synthetic output deltas, and 100,000 existing request records. Each scenario records 50 batches after five warm-ups. Full JSON logging writes to a temporary file and is drained before exit. Measurements include PostgreSQL and in-process API handling; they exclude live upstream latency, client network transport, and the deployment's log collector. Run benchmarks separately from builds and other tests.
