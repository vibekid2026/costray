# Design Specification: `costray` — Blazing-Fast Rust Context & Cost X-Ray for AI Coding Agents

**Date:** 2026-12-23
**Status:** Ready for Approval (builder-reviewed)
**Inspired by:** [`tigerless-labs/cost-xray`](https://github.com/tigerless-labs/cost-xray) (MIT, Python, 3,600★)
**Target Repository:** `https://github.com/vibekid2026/costray` (public, MIT License)

---

## 1. Intent & Why

Developers using AI coding agents (Claude Code, Codex, Gemini CLI, OpenCode, Aider, Cursor BYOK) routinely burn tens of dollars per day without seeing *what inside the prompt context* caused each dollar — hidden MCP tool schemas, stale system prompt blocks, giant `Read`/`Bash` outputs lingering across 40 turns, or silent prompt-cache invalidations.

`tigerless-labs/cost-xray` proved strong demand (3,600★ in 6 months) by capturing live API traffic and attributing tokens and cents down to individual tool calls and MCP servers. However, its Python + `mitmproxy` + `textual` + bash-wrapper architecture is heavy, slow to install, POSIX-only, leaks compound/inline secrets, silently drops HTTP OpenAI requests, and lacks proactive optimization diagnostics.

**Goal of `costray`:** Build a clean-room, single-binary, zero-dependency Rust rewrite that is dramatically lighter, faster, safer, and strictly more capable — crafted to be genuinely useful to everyday AI-agent developers and immediately compelling when launched on X (Twitter) with reproducible benchmarks, visual TUI demos, and zero-friction adoption.

---

## 2. Verified Weaknesses in `tigerless-labs/cost-xray`

Direct inspection of `tigerless-labs/cost-xray`'s source code and open issues identified eight concrete weaknesses that `costray` solves:

| # | Weakness in `cost-xray` | Verified Evidence in Source / Issues | How `costray` Improves It |
|---|---|---|---|
| 1 | **Heavy, fragile runtime & install chain** | Python 3.10+, `mitmproxy>=10`, `tiktoken`, `rich`, `textual`, 20 KB POSIX `run.sh`, unpinned `install.sh` (`#68`), dependency advisories (`#65`) | Single static Rust binary (~5–10 MB), zero runtime deps, cross-platform (Linux/macOS/Windows), pinned CI |
| 2 | **3-process polling pipeline & POSIX-only locks** | `addon.py` → disk → spawned `materialize_daemon.py` subprocess → `textual` TUI; `materialize.py:3` does `import fcntl` (crashes on Windows); missing `encoding="utf-8"` (`#14`) | Single-process async runtime (`tokio` + `hyper`) with in-process channel to SQLite WAL & live `ratatui` TUI; UTF-8 native & cross-platform |
| 3 | **Secret redaction leakage (`#66`)** | `addon.py:29` `SECRET_BODY_KEYS` exact-matches only 6 keys; compound keys (`access_token`, `client_secret`, `x_api_key`) and raw credentials inside tool outputs (`.env` reads, `sk-ant-...`, `ghp_...`, `Bearer ...`) are persisted in plaintext | Multi-layer redactor: compound key-stem matching (with LLM token-field allowlist) + compiled regex value scrubbing across headers, JSON bodies, tool outputs, and SSE/WS frames |
| 4 | **OpenAI HTTP APIs silently dropped** | `addon.py:26` matches `/chat/completions` & `/responses` and routes to `openai.py`, but `openai.py:iter_turns()` only parses WebSocket `frame` records — returning `[]` for all HTTP OpenAI requests | First-class HTTP + SSE adapters for OpenAI `/v1/chat/completions` & `/v1/responses`, WebSocket Responses (Codex), Anthropic `/v1/messages`, and Google Gemini (`v1beta` + `v1internal`) |
| 5 | **Buffered SSE relay & $O(N)$ drill reads** | `addon.py:309` buffers full response before writing; `drill.py:162` reloads and decodes entire `blocks.jsonl` + `raw.jsonl` on every block inspection click | True chunk-by-chunk streaming SSE/WS passthrough (zero added TTFB latency); SQLite WAL indexed store with $O(1)$ content-addressed block lookup by hash |
| 6 | **Startup overhead & pricing gaps** | Parses 1.5 MB `litellm_prices.json` at runtime; fetches unpinned GitHub `main` URL; `cost.py:36` cache multipliers wrong for Gemini & DeepSeek; no >200k long-context tiering | Zero-overhead embedded pricing table (2025–2026 Claude, OpenAI/Codex, Gemini, DeepSeek, OpenRouter) + >200k tier multipliers + OpenRouter wire-cost support + local `~/.costray/prices.toml` overrides (zero hidden network fetches) |
| 7 | **No proactive optimization insights** | Reports raw numbers only; users manually guess why cache hit dropped or which MCP server is wasted | Built-in **Prompt Cache-Break Diagnostics** (evicted-prefix detection + root-cause diff + exact extra $) and **Context Bloat & Savings Advisor** (unused MCP servers, lingering heavy tool outputs) |
| 8 | **No budget guardrails or shareable exports** | No spend thresholds; no Markdown/JSON/CSV CLI export | `--budget <USD>` live alert banner & stderr warning; `costray report --format md\|json\|csv` for instant X / GitHub / Slack sharing |

---

## 3. Goals, Non-Goals & Anti-Goals

### Goals
1. **Zero-friction capture**: Reverse proxy via `costray wrap -- <cmd>` (binds ephemeral `127.0.0.1:0`, injects provider `BASE_URL` env vars, chains existing custom upstreams, prints concise summary on exit) and standalone `costray proxy`.
2. **Exact cost & token attribution**: Decompose every turn into `Static` (`System prompt`, `System tools`, `MCP tools` by server, `Skills`), `Messages` (`user text`, `assistant text`, `thinking`, `compaction`, `system tool use+output`, `MCP tool use+output`, `Skill loads`), and `Output` (`text`, `thinking`, `tool use+output`), split into `cached` / `rewrote` (5m + 1h TTL) / `fresh` / `output` with verified conservation invariants.
3. **Interactive 60fps `ratatui` TUI**: Home view (`Agent → Project → Session`) and Detail view (Latest Main Turn Context Window bar + expandable Cost Drilldown with $O(1)$ Content Inspector + Diagnostics & Savings tab).
4. **Compatibility & Benchmark Proof**: Read-only importer/inspector for `~/.cost-xray/sessions/` (`d1` delta codec), plus a reproducible benchmark comparing Rust `costray` vs Python `cost-xray` on identical multi-session workloads.
5. **Security & Portability**: Local loopback only (`127.0.0.1`), deep secret redaction enabled by default, zero telemetry, cross-platform Linux/macOS/Windows.

### Non-Goals (v1)
- **No OS-wide MITM Root CA installation**: Zero-CA reverse proxy covers Claude Code, Codex (API-key / custom base URL), Gemini CLI (both API-key & Google OAuth `CODE_ASSIST_ENDPOINT`), OpenCode, Aider, Cline, OpenRouter, and Cursor BYOK. Hard-pinned proprietary relays (default `api2.cursor.sh` and ChatGPT-OAuth `chatgpt.com` without base-URL override) are explicitly documented as outside Zero-CA v1 scope (existing `~/.cost-xray/sessions/` captures from those tools can still be imported and analyzed via `costray import`).
- **No cloud backend, telemetry, or hidden background network fetches** (prices live in binary + optional user `~/.costray/prices.toml`).
- **No online calls to Anthropic's `count_tokens` API** (offline `o200k_base` calibrated to exact wire `usage` preserves exact bill conservation with zero extra latency or auth exposure).

### Anti-Goals
- Never mutate outgoing request bodies or buffer/delay streaming SSE/WebSocket chunks to the agent.
- Never publish fabricated or unmeasured benchmark numbers.
- Never persist unredacted secrets under default settings.
- Never omit clear attribution to `tigerless-labs/cost-xray`.

---

## 4. Architectural Approaches Considered

### Approach A (Selected — Agent Call): Single-Binary Async Reverse Proxy + Bundled SQLite Store + `ratatui` TUI + `cost-xray` Importer
- **Architecture**: Single Rust binary (`tokio`, `hyper` 1.x, `hyper-rustls`, `tokio-tungstenite`, `tiktoken-rs`, `rusqlite` bundled SQLite WAL, `clap`, `ratatui` + `crossterm`).
- **Why selected**: Zero-CA reverse proxy eliminates OS cert-store fragility and X security skepticism, runs identically on Linux/macOS/Windows, keeps memory <15 MB and proxy overhead <1 ms, and delivers $O(1)$ drilldown queries + live diagnostics in one process.

### Approach B (Rejected): Full Forward MITM Proxy with Dynamic Local Root CA (`rcgen`)
- **Trade-off**: Intercepts hard-pinned HTTPS clients, but introduces heavy OS-specific CA trust-store complexity (macOS Keychain, Linux CA bundles, Windows certutil, Node `NODE_EXTRA_CA_CERTS`) and triggers antivirus/trust friction when developers evaluate a new OSS CLI from X.

### Approach C (Rejected): Offline-Only Local Log Analyzer (No Proxy)
- **Trade-off**: Zero proxy code, but local agent logs omit exact request-time system prompts, full MCP tool schemas, and exact prompt-cache boundaries — losing the core X-ray superpower.

---

## 5. Detailed System Design

### 5.1 Crate & Module Layout
Single library + binary crate (`costray`, Rust 2021 edition, MSRV 1.85+):

```text
costray/
├── Cargo.toml
├── LICENSE                      # MIT
├── README.md                    # Hero overview, TUI preview, reproducible benchmarks, comparison table
├── .github/workflows/ci.yml     # fmt, clippy -D warnings, test, release build
├── src/
│   ├── main.rs                  # CLI entry point (clap)
│   ├── lib.rs                   # Library exports for tests & benches
│   ├── config.rs                # CLI/env/TOML config (~/.costray/config.toml & prices.toml)
│   ├── redact.rs                # Multi-layer secret redaction (headers, keys, value regexes)
│   ├── tokenizer.rs             # Cached tiktoken o200k_base (bounded LRU by content hash)
│   ├── pricing.rs               # Embedded 2025-2026 pricing, >200k tiers, OpenRouter override, TOML overrides
│   ├── events.rs                # Canonical Event, Bucket, Category, Usage, MCP server & Skill detectors
│   ├── reconcile.rs             # Calibration, thinking separation, hidden reasoning, prefix cache cut, rollups
│   ├── diagnostics.rs           # Main-thread evicted-prefix cache-break detector & bloat/savings advisor
│   ├── adapters/
│   │   ├── mod.rs               # Provider dispatch, session/agent/project correlation, main-turn detection
│   │   ├── anthropic.rs         # /v1/messages (JSON + SSE reconstruction, 5m/1h cache TTL)
│   │   ├── openai.rs            # /v1/chat/completions, /v1/responses (HTTP JSON/SSE + WS stateful reconstruction)
│   │   └── gemini.rs            # /v1beta/models/*:generateContent & :streamGenerateContent + v1internal envelope
│   ├── store/
│   │   ├── mod.rs               # SQLite WAL schema, migrations, content-addressed blocks, indexed queries
│   │   └── import_cost_xray.rs  # Read-only cost-xray d1 codec (raw.jsonl + blocks.jsonl) importer
│   ├── proxy/
│   │   ├── mod.rs               # Multi-upstream reverse proxy router & tap pipeline
│   │   ├── http.rs              # Zero-mutation streaming HTTP & SSE passthrough + non-blocking tap
│   │   └── ws.rs                # WebSocket upgrade & live frame-level turn capture (response.completed)
│   ├── wrap.rs                  # `costray wrap -- <cmd>` ephemeral proxy, env injection, exit summary
│   ├── report.rs                # CLI table, Markdown, JSON, CSV report exporters
│   └── tui/
│       ├── mod.rs               # Terminal lifecycle, event loop, live refresh
│       ├── app.rs               # State machine (Home, Detail, ContentViewer, Diagnostics, Help)
│       └── render.rs            # ratatui views (bars, drill tree, budget banner, inspector modal)
├── tests/
│   ├── reconcile_invariants.rs  # Token, USD, cache-split, hidden-reasoning & drilldown conservation laws
│   ├── redact_security.rs       # Exhaustive header, compound-key, allowlist & inline-secret tests
│   ├── adapters_wire.rs         # Anthropic SSE, OpenAI HTTP/SSE/WS+compaction, Gemini v1beta & v1internal
│   ├── diagnostics_tests.rs     # Cache-break trigger, normal-growth non-trigger, aux-turn isolation, bloat
│   ├── proxy_e2e.rs             # Loopback mock upstream -> costray proxy -> SQLite -> report E2E
│   └── cost_xray_compat.rs      # cost-xray d1 codec decoding & turn-level reconciliation parity
├── benches/
│   └── pipeline_bench.rs        # Ingestion, tokenization & reconciliation benchmark
└── scripts/
    └── benchmark_vs_cost_xray.sh # Reproducible Rust vs Python benchmark harness
```

### 5.2 Multi-Upstream Routing & Zero-Friction Capture (`proxy/`, `wrap.rs`)
- **Path-prefix routing on loopback** (default `127.0.0.1:18080`, or `127.0.0.1:0` in `wrap`):
  - `/anthropic/...` → strips prefix, forwards to `ANTHROPIC_UPSTREAM` (default `https://api.anthropic.com`)
  - `/openai/...` → strips prefix, forwards to `OPENAI_UPSTREAM` (default `https://api.openai.com`)
  - `/gemini/...` → strips prefix, forwards to `GEMINI_UPSTREAM` (default `https://generativelanguage.googleapis.com`)
  - `/gemini-internal/...` → strips prefix, forwards to `GEMINI_INTERNAL_UPSTREAM` (default `https://cloudcode-pa.googleapis.com`)
  - `/openrouter/...` → strips prefix, forwards to `https://openrouter.ai/api`
  - **Unprefixed fallback routing** (for drop-in tools pointing directly at `http://127.0.0.1:18080`):
    - `/v1/messages*` → Anthropic upstream
    - `/v1/chat/completions*`, `/v1/responses*`, `/responses*` → OpenAI upstream
    - `/backend-api/codex/*` → `https://chatgpt.com`
    - `/v1beta/models/*`, `/v1/models/*` (`:generateContent` / `:streamGenerateContent`) → Gemini upstream
    - `/v1internal:*` → Gemini internal (`cloudcode-pa.googleapis.com`)
- **`costray wrap -- <cmd> [args...]`** *(Agent Call)*:
  1. Reads any existing `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL`, `GEMINI_API_BASE`/`GOOGLE_GEMINI_BASE_URL`, `CODE_ASSIST_ENDPOINT`, `OPENROUTER_BASE_URL` in the parent environment and chains them as upstream targets (preventing proxy loops if already pointing to `costray`).
  2. Binds an ephemeral loopback listener `127.0.0.1:0` tagged with `wrap_ctx = { cmd_name, cwd, default_session_id }`.
  3. Launches the child process with:
     - `ANTHROPIC_BASE_URL=http://127.0.0.1:<port>/anthropic`
     - `OPENAI_BASE_URL=http://127.0.0.1:<port>/openai/v1`
     - `GEMINI_API_BASE=http://127.0.0.1:<port>/gemini`
     - `GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:<port>/gemini`
     - `CODE_ASSIST_ENDPOINT=http://127.0.0.1:<port>/gemini-internal`
     - `OPENROUTER_BASE_URL=http://127.0.0.1:<port>/openrouter/v1`
  4. Inherited stdio, signal forwarding (`SIGINT`/`SIGTERM`), drains in-flight ingestion channel on child exit, and prints a concise 5-line session summary to stderr (unless `--quiet`).
- **Zero-mutation streaming invariant**: Outgoing request bodies are never mutated. Response headers and body chunks stream downstream immediately while a non-blocking tap clones chunks into a bounded per-turn buffer (default cap 32 MB) sent via bounded `mpsc` to the background ingestion worker. WebSocket connections (`proxy/ws.rs`) relay frames bidirectionally immediately and emit a turn to the ingestion channel as soon as a `response.completed` frame passes (without waiting for socket close).

### 5.3 Session Correlation, Main-vs-Aux Turn Isolation & Attribution (`adapters/mod.rs`) *(Agent Call)*
- **Session ID precedence**:
  1. Explicit headers: `x-claude-code-session-id`, `x-session-id`, `x-costray-session-id`
  2. Request payload identifiers: `metadata.user_id` JSON `session_id`, `prompt_cache_key`, `client_metadata["x-codex-turn-metadata"].session_id`
  3. OpenAI Responses chain: if `previous_response_id` matches a stored turn in SQLite, inherit that turn's `session_id`
  4. `costray wrap` context: fall back to the wrap invocation's deterministic `wrap-<uuid>` session ID
  5. Standalone `costray proxy` fallback: persistent connection ID (`conn-<id>`) for WebSockets / keep-alive streams, or `flow-<uuid>`
- **Agent & Project attribution**:
  - `agent`: derived from `User-Agent` (`claude`, `codex`, `gemini`, `cursor`, `opencode`, `aider`, `cline`) → else wrap binary name → else route/provider (`anthropic`, `openai`, `gemini`, `openrouter`).
  - `project`: in `wrap`, defaults to the child's initial `cwd`; in standalone `proxy` (or if prompt reveals a different workspace), extracted from prompt environment block regexes (`Primary working directory:\s*(/[^"',\\]+)` or `(?:working directory:|<cwd>)\s*(/[^"'<,\\]+)`).
  - `name`: first non-XML/non-system user prompt text, whitespace-collapsed, truncated to 40 chars (ignoring `"quota"` probes).
- **Main vs Auxiliary Turn Isolation (`turns.is_main`)**:
  - Coding agents frequently interleave lightweight auxiliary calls (Haiku title generation, summarizers, safety/routing classifiers) inside the same `session_id`.
  - A turn's `static_tokens` is the sum of `Input / Static` calibrated tokens. Within a session, maintain `max_static_tokens`; a turn is classified `is_main = true` iff `max_static_tokens == 0 || static_tokens >= 0.5 * max_static_tokens` (matching `cost-xray`'s `_MAIN_FRAC = 0.5` invariant). When a later turn establishes a higher `max_static_tokens`, earlier low-scaffold turns are updated accordingly.
  - **Effect**: TUI "Latest Main Turn" bar selects `WHERE is_main = 1 ORDER BY turn_idx DESC LIMIT 1`, and the **Prompt Cache-Break Detector** compares strictly consecutive `is_main = 1` turns — preventing false "Model switched / System prompt changed" alerts from auxiliary Haiku calls.

### 5.4 Stateful Wire Adapters (`adapters/`) *(Agent Call)*
1. **Anthropic (`adapters/anthropic.rs`)**:
   - Handles `/v1/messages` JSON and SSE (`message_start`, `content_block_start`, `content_block_delta` for `text_delta`/`thinking_delta`/`signature_delta`/`input_json_delta`, `message_delta` usage merge).
   - Extracts `cache_creation.ephemeral_1h_input_tokens` vs `ephemeral_5m_input_tokens` and `anthropic-beta: context-1m` / `[1m]` model suffix for 1M vs 200k window detection.
2. **OpenAI HTTP + WebSocket (`adapters/openai.rs`)**:
   - **HTTP `/v1/chat/completions`** (JSON + SSE `choices[].delta` tool_calls/content/reasoning_content reconstruction; merges final chunk `usage` if present; falls back to `usage_estimated = true` using local `o200k_base` if client omitted `stream_options.include_usage`).
   - **HTTP `/v1/responses` & WebSocket Responses (Codex)** (JSON, SSE, and live WS `response.create` / `response.output_item.done` / `response.completed` frames):
     - Maintains persistent `response_id` → carried message history chain in SQLite (`turn_state` / `turns.response_id`, `previous_response_id`), excluding prior `reasoning` output items when carrying forward.
     - Detects `type == "compaction"` items: resets carried history, emits a `Messages / compaction` (`bucket: Text, label: "compaction summary"`) event, and sets `turns.compacted = 1` so Diagnostics treats it as `IntentionalCompaction` instead of an accidental cache break.
     - If `previous_response_id` is unseen (mid-session attach), emits a synthetic `Messages / prior_unseen` event sized to `max(0, wire_input - local_input)` so incremental turns never misattribute 100k prior tokens to a 50-token user message.
3. **Google Gemini (`adapters/gemini.rs`)**:
   - Handles both standard `/v1beta/models/<model>:generateContent` & `:streamGenerateContent` (SSE or JSON array) AND Gemini CLI's `cloudcode-pa.googleapis.com/v1internal:*` (unwraps top-level `request` / `response` envelope and reads `model` from envelope).
   - Maps `systemInstruction` → `Static / System prompt`, `tools[].functionDeclarations` → `Static / tools`, `contents[]` (`functionCall`/`functionResponse`/`thought: true`/`text`) → `Messages`, `candidates[0].content.parts` → `Output`.
   - Maps `usageMetadata`: `cachedContentTokenCount` → `cached`, `promptTokenCount - cached` → `fresh`, `candidatesTokenCount + thoughtsTokenCount` → `output`, `thoughtsTokenCount` → `output_reasoning`.

### 5.5 Secret Redaction Engine (`redact.rs`)
Enabled by default (opt-out via `--no-redact` with startup warning):
1. **Header redaction**: Case-insensitive match for names containing `auth`, `key`, `token`, `secret`, `cookie`, `credential`, `session`, excluding an explicit non-secret header allowlist (`x-claude-code-session-id`, `x-session-id`, `x-costray-session-id`, `anthropic-beta`, `anthropic-version`, `openai-beta`).
2. **JSON body key redaction**: Recursively traverses objects/arrays; splits key names on `_`, `-`, and camelCase boundaries and redacts values whose stems match sensitive terms (`api_key`, `apikey`, `secret`, `password`, `passwd`, `token`, `authorization`, `credential`, `private_key`, `access_key`, `client_secret`, `cookie`), while explicitly allowlisting LLM telemetry keys (`input_tokens`, `output_tokens`, `cached_tokens`, `max_tokens`, `prompt_cache_key`, `reasoning_tokens`, `cache_creation_input_tokens`, `cache_read_input_tokens`, `completion_tokens`, `prompt_tokens`, `token_count`, `promptTokenCount`, `candidatesTokenCount`, `cachedContentTokenCount`, `thoughtsTokenCount`, `totalTokenCount`).
3. **Value-level pattern scrubbing**: Applies compiled regexes to every string value (including `tool_result` outputs like `Read .env` or `Bash env`):
   - Anthropic keys (`sk-ant-[A-Za-z0-9_-]{20,}`) → `<redacted:anthropic_key>`
   - OpenAI keys (`sk-(?:proj-|svcacct-)?[A-Za-z0-9_-]{20,}`) → `<redacted:openai_key>`
   - Google API keys (`AIza[0-9A-Za-z_-]{35}`) → `<redacted:google_key>`
   - GitHub tokens (`gh[pousr]_[A-Za-z0-9]{20,}`, `github_pat_[A-Za-z0-9_]{20,}`) → `<redacted:github_token>`
   - AWS access keys (`AKIA[0-9A-Z]{16}`) → `<redacted:aws_key>`
   - Slack tokens (`xox[baprs]-[A-Za-z0-9-]{10,}`) → `<redacted:slack_token>`
   - Generic Bearer credentials (`Bearer [A-Za-z0-9._~+/-]{20,}`) → `Bearer <redacted:bearer>`
   - PEM private keys (`-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----`) → `<redacted:private_key>`
   - `.env` secret assignments (`(?m)^(?:export\s+)?([A-Z0-9_]*(?:API_KEY|SECRET|TOKEN|PASSWORD|PRIVATE_KEY)[A-Z0-9_]*)\s*=\s*(.+)$`) → `$1=<redacted:env>`

Redaction runs strictly **before** persistence and block hashing so live credentials never touch SQLite.

### 5.6 Canonical Event Model, Skill Detectors & Reconciliation Math (`events.rs`, `reconcile.rs`)
- **Taxonomy**:
  - `Zone`: `Input`, `Output`
  - `Section`: `Static`, `Messages`, `None`
  - `Bucket`: `System`, `Schema`, `Text`, `Thinking`, `ToolUse`, `ToolResult`
  - **MCP Server grouping**: Tools matching `mcp__<server>__<tool>` map `mcp_server = Some(<server>)`.
  - **Skill detection rules** *(Agent Call, aligned with Claude Code / Agent Skills wire format)*:
    - Skill ad header regex (case-insensitive): `(following skills? are available|available[ -]skills?\s*:|user-invocable skills?\s*:)`
    - Skill ad bullet regex: `^\s*[-*]\s+([A-Za-z0-9][\w:-]{1,63})\s*[:\-—]\s+(.{8,})$` (active after header until next markdown `#` heading once ≥1 ad matched); carved out of `System` or `Messages/Text` into `Static / Skills` (`bucket: Schema, tool: Some("Skill"), skill: Some(name)`).
    - Skill load regex: `^\s*Base directory for this skill:\s*(\S+)` → `Messages / Skill loads` (`tool: Some("Skill"), skill: Some(last_path_segment)`).
- **Exact Calibration & Conservation Math (`reconcile_turn`)** *(Agent Call)*:
  1. **Hidden reasoning synthesis**: If `wire.output_reasoning > 0` and no `Output / Thinking` event exists in the parsed response, synthesize one contentless `Event { zone: Output, section: None, bucket: Thinking, wire_type: "hidden_reasoning", raw_tokens: wire.output_reasoning, block_hash: None }`.
  2. **Zone calibration** (`calibrate(events, wire_total, thinking_anchor, thinking_r)`):
     - `raw_think = sum(e.raw_tokens for e where e.bucket == Thinking)`
     - `think_total = if raw_think == 0 { 0.0 } else { thinking_anchor.unwrap_or(raw_think as f64 * thinking_r).clamp(0.0, wire_total as f64) }`
       - `thinking_r = 0.39` for Anthropic (correcting base64 `signature` inflation when tokenizing `thinking + signature` locally via `o200k_base`); `1.0` for OpenAI and Gemini.
       - For OpenAI / Gemini output, `thinking_anchor = (wire.output_reasoning > 0).then_some(wire.output_reasoning as f64)`.
     - Each thinking event gets `cal = (e.raw_tokens as f64 / raw_think as f64) * think_total`.
     - Remaining budget `rem = (wire_total as f64 - think_total).max(0.0)`.
     - Non-thinking events scale proportionally so `sum(non_think_cal) == rem` (if all non-thinking `raw_tokens == 0` and `rem > 0`, distribute evenly across non-thinking events, or if no non-thinking events exist, assign `wire_total` across thinking events).
     - **Theorem**: Whenever `events` is non-empty, `sum(cal_tokens) == wire_total` within `1e-6`.
  3. **Prefix Cache Cut**: Walk calibrated `Input` events in wire order (`Static` then `Messages`) across `[0, cached)`, `[cached, cached + rewrote)`, `[cached + rewrote, total_in)` to assign `(cached, rewrote, fresh)` per event.
  4. **Pricing & Blended 1h Cache Write**:
     - Anthropic 1h cache writes cost `2.0x` base vs `1.25x` for 5m writes (`write_rate = cache_write_5m * (1.0 + 0.6 * frac_1h)` where `frac_1h = rewrote_1h / rewrote`).
     - Long-context tiers: when `total_input > model.long_context_threshold` (e.g., 200,000 for Claude 4.x and Gemini 2.5/3 Pro), apply `long_context_input_mult` / `long_context_output_mult` (e.g. `2.0x` input / `1.5x` output).
     - OpenRouter wire cost override: if response includes numeric `usage.cost >= 0.0`, scale event USD proportionally so `sum(event.usd) == usage.cost`.
     - Unknown models: bill `$0.00` and mark `pricing_status = "unpriced"` (never silently invent fake rates).

### 5.7 Diagnostics Engine (`diagnostics.rs`) *(Agent Call)*
1. **Prompt Cache-Break Detector** (evaluates consecutive **`is_main = 1`** turns `prev` → `cur` when `prev_prefix >= 2,000` and `!cur.compacted`):
   - `prev_prefix = prev.wire_cached + prev.wire_rewrote + prev.wire_fresh`
   - `evicted_tokens = prev_prefix.saturating_sub(cur.wire_cached)`
   - **Trigger**: fires iff `evicted_tokens >= 2_000` AND `(evicted_tokens as f64 / prev_prefix as f64) >= 0.25`. (Normal tail growth like reading a 10k-token file on top of an 80k cached prefix has `evicted_tokens == 0` and NEVER false-triggers!)
   - **Root cause priority**:
     1. `ModelSwitched` (`cur.model != prev.model`)
     2. `SystemPromptChanged` (`cur.system_hash != prev.system_hash`)
     3. `ToolSchemaChanged` (`cur.tools_hash != prev.tools_hash`, reporting exact added/removed/changed tool or MCP server names)
     4. `HistoryMutated` (earliest index where `cur.msg_hashes[i] != prev.msg_hashes[i]` for `i < prev.msg_hashes.len()`)
     5. `CacheTtlExpired` (all hashes match and `cur.ts - prev.ts >= 300.0`)
     6. `ProviderCacheEviction` (all hashes match and `cur.ts - prev.ts < 300.0`)
   - **Exact extra cost formula**:
     - `evicted_rewrote = evicted_tokens.min(cur.wire_rewrote)`
     - `evicted_fresh = evicted_tokens.saturating_sub(evicted_rewrote).min(cur.wire_fresh)`
     - `extra_usd = (evicted_rewrote as f64 * (r_cache_write - r_cache_read) + evicted_fresh as f64 * (r_input - r_cache_read)).max(0.0) / 1_000_000.0`
   - Turns with `cur.compacted == true` are tagged `IntentionalCompaction` (informational, excluded from error waste totals).
2. **Context Bloat & Savings Advisor**:
   - **Unused MCP Servers**: MCP servers present in `Static / MCP tools` schemas that have zero `ToolUse` calls across the session → reports schema tokens per turn & cumulative wasted USD.
   - **Heavy Lingering Tool Results**: Identical `ToolResult` `block_hash` with `cal_tokens >= 3_000` re-sent across `>= 3` turns → reports cumulative re-read USD and tool name.
   - **Top Cost Drivers**: Ranks top 5 individual turns / tools / MCP servers.

### 5.8 Storage Schema & `cost-xray` `d1` Importer (`store/`)
Single SQLite database at `~/.costray/costray.db` (`PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000;`):
- `sessions`: `id TEXT PK, agent TEXT, project TEXT, name TEXT, model TEXT, first_seen REAL, last_seen REAL, n_turns INT, max_static_tokens REAL, total_usd REAL, total_cached REAL, total_rewrote REAL, total_fresh REAL, total_output REAL`
- `turns`: `id INTEGER PK, session_id TEXT, turn_idx INT, ts REAL, model TEXT, window_size INT, status INT, is_main INT, compacted INT, usage_estimated INT, pricing_status TEXT, response_id TEXT, previous_response_id TEXT, wire_fresh INT, wire_cached INT, wire_rewrote INT, wire_rewrote_1h INT, wire_output INT, wire_reasoning INT, bill_usd REAL, system_hash TEXT, tools_hash TEXT, msg_hashes_json TEXT, tool_names_json TEXT, cache_break_kind TEXT, cache_break_detail TEXT, cache_break_extra_usd REAL`
- `events`: `id INTEGER PK, turn_id INT, session_id TEXT, zone TEXT, section TEXT, bucket TEXT, category_group TEXT, category_label TEXT, tool TEXT, mcp_server TEXT, skill TEXT, role TEXT, wire_type TEXT, call_id TEXT, block_hash TEXT, raw_tokens INT, cal_tokens REAL, cached REAL, rewrote REAL, fresh REAL, output REAL, cached_usd REAL, rewrote_usd REAL, fresh_usd REAL, output_usd REAL, usd REAL`
- `blocks`: `hash TEXT PK, content TEXT, byte_len INT` (SHA-256 prefix 16-hex content-addressed deduplication → $O(1)$ lookup on TUI drill click!)
- Indexes: `idx_turns_session(session_id, turn_idx)`, `idx_turns_response_id(response_id)`, `idx_events_turn(turn_id)`, `idx_events_session_cat(session_id, category_group, category_label)`, `idx_events_mcp(session_id, mcp_server)`.

**`cost-xray` `d1` Codec Specification (`store/import_cost_xray.rs`)**:
- Reads `<dir>/<agent>/<session_id>/raw.jsonl` + optional `blocks.jsonl` (each line `[hash_str, json_value]`).
- When a record has `"_fmt": "d1"`, resolves references inside `request`:
  - `system: {"$s": h}` → `blocks[h]`
  - `tools: {"$t": h}` → `blocks[h]`
  - `messages: {"$m": [h1, ...]}` → `[blocks[h] for h]`
  - `messages: {"$mk": kh}` → `[blocks[h] for h in blocks[kh]]`
  - `messages: {"$md": [kh, keep, add_hashes]}` → `[blocks[h] for h in blocks[kh][..keep] + add_hashes]`
- Parity guarantee tested in `cost_xray_compat.rs`: exact `d1` decoding, exact turn-level wire token & USD parity (under identical rates) within `1e-6`, and matching category/MCP groupings (with stricter secret redaction documented & tested separately).

### 5.9 CLI Interface (`clap`)
```text
costray                         # Launch interactive ratatui TUI (default)
costray tui [--db PATH]         # Launch interactive TUI
costray proxy [OPTIONS]         # Run standalone multi-upstream reverse proxy
  --port <PORT>                 # Default 18080 (binds 127.0.0.1)
  --anthropic-upstream <URL>    # Default https://api.anthropic.com
  --openai-upstream <URL>       # Default https://api.openai.com
  --gemini-upstream <URL>       # Default https://generativelanguage.googleapis.com
  --budget <USD>                # Per-session spend alert threshold
  --no-redact                   # Disable secret redaction (prints loud warning)
  --tui                         # Run proxy + live interactive TUI in one terminal
costray wrap [OPTIONS] -- <CMD> [ARGS...]
                                # Ephemeral proxy + BASE_URL env injection + exit summary
  --budget <USD>                # Warn on stderr if session crosses threshold
  --quiet                       # Suppress exit summary
costray status                  # Show DB path, size, session counts, total spend, cache hit %
costray report [SESSION_ID]     # Render cost & diagnostics report
  --format <table|md|json|csv>  # Default table; md ideal for X/PR/Slack
  --diagnostics                 # Include cache breaks & savings advisor
  --all                         # Aggregate across all sessions
costray inspect <PATH>          # One-shot offline analysis of a cost-xray session dir or JSONL file (no DB write)
  --format <table|md|json>
costray import [--from DIR]     # Import existing ~/.cost-xray/sessions/ into costray SQLite DB
costray prices [--model NAME]   # Inspect embedded & ~/.costray/prices.toml pricing table offline
costray demo [--db PATH]        # Seed realistic multi-agent demo sessions (Claude, Codex, Gemini) for instant preview
costray bench                   # Built-in benchmark (throughput, latency, memory on synthetic multi-turn workload)
```

### 5.10 Interactive `ratatui` TUI (`tui/`)
- **Home Screen**:
  - Top bar: Total Spend ($), Sessions, Overall Cache Hit %, Budget badge, Live Proxy indicator (when `--tui`).
  - Expandable tree (`Agent → Project → Session`): columns `Name`, `Turns`, `Cache %`, `Tokens`, `Cost ($)`, `Updated`.
  - Filter (`/`) and sort cycle (`s`: recency / spend / cache hit).
- **Session Detail Screen** (`Enter` from Home):
  - **Top Panel — Context Window Occupancy (Latest Main Turn)**: Color-coded proportional bar (`System` / `MCP Tools` / `System Tools` / `Messages` / `Thinking` / `Free`) with token counts & % of window.
  - **Bottom Panel (Tabs `1` / `2` or `Tab`)**:
    - **Tab 1 — Cost Breakdown Drilldown**: Expandable tree `Category → MCP Server → Tool / Skill → Turn Call` showing `Tokens`, `Cached $`, `Write $`, `Fresh $`, `Out $`, `Total $`. Pressing `Enter` on any call opens the $O(1)$ **Content Inspector modal** displaying the redacted block text.
    - **Tab 2 — Diagnostics & Savings**: Evicted-prefix **Prompt Cache Breaks** (turn #, root cause, evicted tokens, extra $) + **Savings Advisor** (unused MCP servers, lingering heavy tool results, total reclaimable $).
- **Keybindings**: `↑/↓` or `j/k` move, `Enter`/`→` expand/inspect, `←`/`Esc` collapse/back, `Tab` switch tab, `e` export Markdown report, `r` refresh, `?` help, `q` quit.

---

## 6. Verification & Reproducible Benchmark Plan

1. **Automated Test Suite (`cargo test` + `cargo clippy --all-targets -- -D warnings`)**:
   - `reconcile_invariants.rs`: exact token/USD conservation laws, 5m+1h blended cache writes, >200k tiered pricing, hidden reasoning synthesis, OpenRouter wire-cost override, drilldown sum == category sum.
   - `redact_security.rs`: compound keys, allowlisted token-count fields, all 9 value-level secret regexes across nested JSON & `.env` tool results.
   - `adapters_wire.rs`: Anthropic SSE, OpenAI HTTP `/chat/completions` (with & without `include_usage`), OpenAI HTTP & WS `/responses` + `previous_response_id` + compaction, Gemini `v1beta` & `v1internal`.
   - `diagnostics_tests.rs`: verifies normal Anthropic turn growth NEVER triggers a cache break, auxiliary Haiku calls NEVER trigger false cache breaks, actual tool/system/history mutations & TTL expiries pinpoint exact cause & extra USD, unused MCP & lingering tool results compute exact savings.
   - `proxy_e2e.rs`: real loopback mock server → `costray proxy` (streaming SSE + WS) → verifies immediate chunk streaming, zero byte mutation, SQLite persistence, and `costray report` output.
   - `cost_xray_compat.rs`: tests decoding `cost-xray` `d1` fixtures and verifying turn-level wire & USD parity.
2. **Real Apples-to-Apples Benchmarks (`scripts/benchmark_vs_cost_xray.sh`)**:
   - Runs released stripped `costray` binary vs cloned Python `tigerless-labs/cost-xray` on the **exact same synthetic multi-session `d1` corpus** (e.g., 500 turns across 10 sessions, realistic MCP tool schemas & tool outputs):
     - Cold CLI startup time (ms)
     - Full materialization / ingestion wall time (ms)
     - Peak RSS memory (MB via `/usr/bin/time -v`)
     - Binary / install footprint (MB)
     - Proxy loopback pass-through latency overhead (p50 / p99 ms)
   - Only real numbers measured on this machine are written into `README.md`, alongside the reproducible script.

---

## 7. Summary of Calls Made (For Your Quick Check)

1. **Repo name & license**: `vibekid2026/costray` (public, MIT License — 0 competing repos named `costray` on GitHub).
2. **Capture model**: Zero-CA reverse proxy (`costray wrap` + `costray proxy`) covering Claude Code, Codex (API-key / custom base URL), Gemini CLI (both API-key & Google OAuth `v1internal`), OpenCode, Aider, Cline, OpenRouter, and Cursor BYOK — no invasive OS Root CA installation in v1.
3. **Storage**: Bundled SQLite WAL (`~/.costray/costray.db`) with content-addressed `blocks` table + read-only `costray import` / `costray inspect` for existing `~/.cost-xray/sessions/`.
4. **Main-turn isolation & evicted-prefix cache-break math**: Auxiliary calls (Haiku classifiers/title-gen) are isolated from main turns, and cache breaks trigger strictly on evicted prior-prefix tokens (≥25% and ≥2k tokens) so normal conversation growth never false-alerts.
5. **Pricing & zero hidden network calls**: Embedded 2025–2026 pricing table with >200k long-context tiers + OpenRouter wire-cost support + local `~/.costray/prices.toml` overrides (no unpinned remote fetch on startup).

### Left to Builder
- Exact compatible crate versions in `Cargo.toml` for Rust 1.100.0.
- Internal helper ergonomics, SQLite index tuning, and `ratatui` color theme polish.
- Synthetic fixture generator details for `costray demo` and `scripts/benchmark_vs_cost_xray.sh`.
