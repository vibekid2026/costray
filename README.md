<h1 align="center">costray</h1>

<p align="center">
  <strong>Blazing-fast, single-binary Rust context-window &amp; cost X-ray for AI coding agents.</strong><br/>
  See every token and cent — system prompts, MCP schemas, lingering tool outputs, and prompt cache breaks — with zero Root CA and deep secret redaction.
</p>

<p align="center">
  <a href="https://github.com/vibekid2026/costray/actions/workflows/ci.yml"><img src="https://github.com/vibekid2026/costray/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/vibekid2026/costray/releases"><img src="https://img.shields.io/github/v/release/vibekid2026/costray?display_name=tag&color=blue" alt="Release" /></a>
  <img src="https://img.shields.io/badge/rust-1.85%2B-orange.svg" alt="Rust 1.85+" />
  <img src="https://img.shields.io/badge/binary-12.8%20MB-blue.svg" alt="12.8 MB binary" />
  <img src="https://img.shields.io/badge/zero--CA-loopback%20only-brightgreen.svg" alt="Zero CA" />
  <img src="https://img.shields.io/badge/local--only-no%20telemetry-success.svg" alt="No Telemetry" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-yellow.svg" alt="MIT License" /></a>
</p>

<div align="center">
  <p><strong>Context Window &amp; 4-Level MCP Cost Drilldown</strong> (live <code>ratatui</code> TUI rendered from <code>costray demo</code>)</p>
  <img src="assets/costray-detail.svg" alt="costray Detail TUI: Context Window occupancy bar and 4-level cost breakdown down to mcp:playwright tools" width="820" />
  <br/><br/>
  <p><strong>Diagnostics &amp; Savings Advisor</strong> — pinpoints prompt cache breaks, unused MCP servers, and lingering tool bloat</p>
  <img src="assets/costray-diagnostics.svg" alt="costray Diagnostics Tab: ToolSchemaChanged cache break, unused playwright MCP server, and heavy Read tool results" width="820" />
</div>

<details>
<summary><strong>Preview Home Screen (Multi-Agent Session Tree: Claude Code · Codex · Gemini CLI)</strong></summary>
<p align="center">
  <img src="assets/costray-home.svg" alt="costray Home TUI: Multi-agent sessions grouped by agent, project, and session" width="820" />
</p>
</details>

---

AI coding agents (Claude Code, Codex, Gemini CLI, OpenCode, Aider, Cline) assemble tens of thousands of invisible tokens on every turn — system prompts, MCP server tool schemas, skill ads, and stale `Read`/`Bash` outputs — that never appear in transcript logs.

**`costray`** is a clean-room Rust rewrite and architectural upgrade of [`tigerless-labs/cost-xray`](https://github.com/tigerless-labs/cost-xray). Instead of a 3-process Python + `mitmproxy` + `textual` + bash-wrapper stack, `costray` ships as **one static Rust binary** with:

- **Zero-mutation streaming reverse proxy** (HTTP/SSE + WebSocket, `p50 = 0.53 ms` loopback overhead, zero OS Root CA installation)
- **Automated Prompt Cache-Break Diagnostics** (pinpoints exact turn, root cause, evicted tokens, and extra `$` wasted — without false alerts on normal growth or auxiliary Haiku calls)
- **Context Bloat & Savings Advisor** (flags unused MCP servers & heavy lingering `tool_result` blocks with exact reclaimable `$`)
- **Multi-layer Secret Redaction by default** (headers, compound JSON keys with LLM telemetry allowlist, and 9 compiled value regexes for `sk-ant-*`, `sk-*`, `AIza*`, `ghp_*`, `github_pat_*`, `AKIA*`, `xox*`, `Bearer`, PEM private keys, and `.env` lines)
- **Bundled SQLite WAL store** with $O(1)$ content-addressed block deduplication + full read-only compatibility with existing `~/.cost-xray/sessions/` (`d1` delta codec)
- **60fps interactive `ratatui` TUI** + `--budget` spend guardrails + Markdown / JSON / CSV report exporters

---

## Live CLI Output Preview (`costray demo`)

Try it in 2 seconds without configuring any agent:

```bash
costray demo
costray report demo-claude-payments --diagnostics
```

```text
Session: Refactor retry backoff in payments-api a… (demo-claude-payments) | Agent: claude | Model: claude-opus-4-6
Project: /workspace/payments-api | Turns: 5 | Cache Hit: 51.9% | Total: $0.701

GROUP      CATEGORY                   TOKENS    CACHED     WRITE     FRESH    OUTPUT      TOTAL
────────────────────────────────────────────────────────────────────────────────────────────────
Messages   system tool use+output     145.1k    $0.047    $0.316   $0.0072   $0.0000     $0.369
Static     MCP tools                   30.4k   $0.0031    $0.151   $0.0000   $0.0000     $0.155
Static     System tools                10.6k   $0.0010    $0.053   $0.0000   $0.0000     $0.054
Static     System prompt                6.4k   $0.0006    $0.032   $0.0000   $0.0000     $0.033
Output     text                         1.2k   $0.0000   $0.0000   $0.0000    $0.029     $0.029
Static     Skills                       4.1k   $0.0004    $0.020   $0.0000   $0.0000     $0.021
Output     MCP tool use+output           590   $0.0000   $0.0000   $0.0000    $0.015     $0.015
Messages   user text                    2.6k   $0.0002   $0.0050   $0.0061   $0.0000     $0.011
Output     system tool use+output        416   $0.0000   $0.0000   $0.0000    $0.010     $0.010
Messages   MCP tool use+output           754   $0.0000   $0.0000   $0.0038   $0.0000    $0.0038
Output     thinking                        4   $0.0000   $0.0000   $0.0000   $0.0001    $0.0001

Diagnostics & Savings:
  [CACHE BREAK] Turn #4: tool_schema_changed — evicted 41.1k (+$0.236) — Tool schema changed (added: mcp__playwright__click)
  [UNUSED MCP]  playwright (3 tools, 4 turns, 0 calls) -> wasted $0.083
  [BLOAT]       Read (~48.3k tok x 3 turns) -> $0.369
```

---

## Benchmarks: `costray` (Rust) vs `tigerless-labs/cost-xray` (Python)

Measured directly on the **exact same synthetic 500-turn / 10-session `d1` corpus** using the reproducible harness in [`scripts/benchmark_vs_cost_xray.sh`](scripts/benchmark_vs_cost_xray.sh).

> **Environment:** Linux 6.18.65 `x86_64` · 4-core Intel Xeon @ 2.00 GHz · `rustc 1.100.0` (release LTO stripped) · `Python 3.12.16` (venv with `mitmproxy>=10`, `tiktoken>=0.7`, `rich>=13`, `textual>=0.50`)

| Metric | `costray` (Rust) | `cost-xray` (Python) | Difference |
|---|---:|---:|---:|
| **Installed Footprint** | **12.8 MB** (1 static binary) | 127 MB (venv, excl. Python runtime) | **10× smaller** |
| **Cold CLI Startup** (median of 10 runs) | **5.03 ms** | 940.34 ms | **187× faster** |
| **500-Turn Cold Import / Materialization**¹ | **1,300 ms** | 2,216 ms | **1.70× faster** |
| **Peak RSS (500-Turn Workload)** | **74.2 MB** | 104.0 MB | **29% lower RAM** |
| **Warm Live Pipeline Throughput** (500 turns) | **2,535 turns/sec** (0.39 ms/turn) | — | In-process channel |
| **Loopback Reverse-Proxy Overhead** (200 reqs) | **p50 0.53 ms · p95 0.90 ms · p99 2.38 ms** | — | True streaming SSE/WS |

<sub>¹ `costray import` performs full 9-pattern secret redaction, `o200k_base` BPE tokenization, exact reconciliation, live prompt cache-break detection, and transactional SQLite WAL + content-addressed block deduplication on every turn; Python `materialize.py` writes flat JSON files without redaction or SQLite indexing.</sub>

Reproduce locally:

```bash
bash scripts/benchmark_vs_cost_xray.sh /path/to/cost-xray
# Or run the built-in self-benchmark without cloning cost-xray:
costray bench --turns 500
```

---

## Why `costray`? Feature Comparison

| Area | `tigerless-labs/cost-xray` (Python) | `costray` (Rust) |
|---|---|---|
| **Distribution** | Python 3.10+ + `mitmproxy` + `tiktoken` + `rich` + `textual` + 20 KB `run.sh` | Single static Rust binary (`12.8 MB`), zero runtime dependencies |
| **OS Support** | macOS / Linux only (`import fcntl` fails on Windows) | Linux, macOS, and Windows (native UTF-8, bundled SQLite WAL) |
| **Process Model** | 3 processes (`addon.py` → `materialize_daemon.py` → `textual` TUI) | Single async binary (`tokio` + `hyper` + `ratatui`, `costray proxy --tui`) |
| **Streaming Relay** | Buffers response bodies before capture write | Zero-mutation chunk-by-chunk HTTP/SSE + live WS `response.completed` capture |
| **OpenAI HTTP APIs** | HTTP `/v1/chat/completions` & `/v1/responses` return `[]` in `openai.py` | Full HTTP JSON/SSE + WebSocket stateful `previous_response_id` + compaction |
| **Google Gemini** | Not included | Standard `v1beta` + Gemini CLI Google OAuth `v1internal` envelope unwrapping |
| **Secret Redaction** | Exact-match on 6 body keys (`#66`) | Compound key stems + LLM telemetry allowlist + 9 compiled value regexes (`.env`, API keys, PEM, Bearer) |
| **Block Inspection** | $O(N)$ re-read of `blocks.jsonl` + `raw.jsonl` on drill click | $O(1)$ indexed SQLite lookup by SHA-256 hash |
| **Pricing Table** | Runtime 1.5 MB JSON parse + unpinned remote `main` fetch | Zero-overhead embedded 2025–2026 table, `>200k` long-context tiers, OpenRouter wire cost, local `~/.costray/prices.toml` |
| **Optimization Engine** | Raw metrics only | Evicted-prefix Cache-Break Detector + Unused MCP & Lingering Tool Bloat Advisor |
| **Exports & Guardrails** | TUI only | `--budget <USD>` alerts + `costray report --format table\|md\|json\|csv` |

---

## 30-Second Quickstart

### 1. Install

**Prebuilt binary (macOS Apple Silicon / Intel & Linux — no Rust required, SHA-256 verified):**

```bash
curl -fsSL https://raw.githubusercontent.com/vibekid2026/costray/main/install.sh | sh
```

- **Windows / Manual download:** grab the `.zip` / `.tar.gz` + `SHA256SUMS.txt` from [GitHub Releases](https://github.com/vibekid2026/costray/releases).
- **Pin a specific version:** `COSTRAY_VERSION=v0.1.0 curl -fsSL https://raw.githubusercontent.com/vibekid2026/costray/main/install.sh | sh`

**Or build from source (requires Rust 1.85+):**

```bash
cargo install --git https://github.com/vibekid2026/costray
```

### 2. Preview Immediately with Demo Sessions

```bash
costray demo
costray              # opens interactive ratatui TUI
```

### 3. Capture Your Real Coding Agents (`costray wrap`)

`costray wrap` starts an ephemeral loopback proxy (`127.0.0.1:0`), injects provider `BASE_URL` env vars (chaining any existing custom endpoints safely with loop guards), runs your agent normally, and prints a concise spend & diagnostics summary when you exit:

```bash
costray wrap -- claude
costray wrap -- gemini
costray wrap --budget 5.00 -- claude
costray wrap -- aider
costray wrap -- opencode
```

### 4. Standalone Proxy + Live TUI in One Terminal

```bash
costray proxy --tui --port 18080 --budget 10.00
```

Point any OpenAI/Anthropic/Gemini/OpenRouter-compatible client at `http://127.0.0.1:18080`:

```bash
export ANTHROPIC_BASE_URL=http://127.0.0.1:18080/anthropic
export OPENAI_BASE_URL=http://127.0.0.1:18080/openai/v1
export GEMINI_API_BASE=http://127.0.0.1:18080/gemini
export CODE_ASSIST_ENDPOINT=http://127.0.0.1:18080/gemini-internal
export OPENROUTER_BASE_URL=http://127.0.0.1:18080/openrouter/v1
```

### 5. Import Existing `cost-xray` Sessions & Export Reports

```bash
# Import ~/.cost-xray/sessions/ (full d1 delta codec support, idempotent)
costray import

# One-shot offline inspection without modifying your DB
costray inspect ~/.cost-xray/sessions/claude/<session-id> --diagnostics --format md

# Shareable Markdown / JSON / CSV reports
costray report --all --format md
costray report <session-id> --diagnostics --format md
costray report --all --format csv > sessions.csv
```

---

## Supported Agents & Zero-CA Scope

`costray` deliberately uses a **Zero-CA loopback reverse proxy** in v1 — it never installs a Root CA certificate into your OS trust store.

| Agent / Provider | Capture Mode | Wire Protocols Supported |
|---|---|---|
| **Claude Code** (`claude`) | `costray wrap -- claude` (`ANTHROPIC_BASE_URL`) | Anthropic `/v1/messages` JSON & SSE, 5m + 1h cache write TTLs, 1M context |
| **Codex CLI** (API key / custom `OPENAI_BASE_URL`) | `costray wrap -- codex` / `costray proxy` | OpenAI `/v1/responses` (HTTP JSON/SSE & WebSocket stateful chaining + compaction) |
| **Gemini CLI** (`gemini`) | `costray wrap -- gemini` (`GEMINI_API_BASE` & `CODE_ASSIST_ENDPOINT`) | Gemini `v1beta` (`:generateContent` / `:streamGenerateContent`) + Google OAuth `v1internal` |
| **OpenCode, Aider, Cline, Cursor BYOK** | `costray wrap -- <cmd>` or `OPENAI_BASE_URL` / `ANTHROPIC_BASE_URL` | Anthropic `/v1/messages`, OpenAI `/v1/chat/completions` (JSON/SSE) & `/v1/responses` |
| **OpenRouter** | `OPENROUTER_BASE_URL` (`/openrouter/v1`) | Exact wire `usage.cost` override + fallback pricing |
| **Hard-pinned relays** *(default Cursor `api2.cursor.sh`, ChatGPT-OAuth without base-URL override)* | Outside Zero-CA v1 scope | Analyze existing `~/.cost-xray/sessions/` captures via `costray import` or `costray inspect` |

---

## Diagnostics, Conservation Math & Security

### Exact Conservation Invariants
- **Input & Output calibration:** Local `o200k_base` BPE counts (cached in a 500k SHA-256 LRU) are proportionally calibrated to match provider wire `usage` (`Σ cal_tokens == wire_total`, `Σ event.usd == turn_bill_usd` within `1e-6`).
- **Anthropic thinking calibration (`0.39`):** Accounts for base64 `signature` inflation on extended thinking blocks; OpenAI/Gemini hidden reasoning synthesizes an explicit `Output / thinking` event anchored to `reasoning_tokens` / `thoughtsTokenCount`.
- **Prefix cache cut:** Walks calibrated input events in exact wire order (`Static → Messages`) across `[0, cached)`, `[cached, cached + rewrote)`, and `[cached + rewrote, total_in)`.

### Prompt Cache-Break Detection (Zero False Positives)
- Auxiliary side-calls (e.g., Haiku title-gen / routing classifiers with `<50%` static scaffold) are isolated via `turns.is_main` and never pollute main-thread cache diagnostics.
- Triggers strictly when consecutive main turns evict `≥ 2,000` tokens **and** `≥ 25%` of the prior prefix — normal tail growth (`evicted == 0`) never false-alerts.
- Pinpoints exact root cause: `model_switched`, `system_prompt_changed`, `tool_schema_changed` (listing exact added/removed tools), `history_mutated` (earliest mutated message index), `cache_ttl_expired`, `provider_cache_eviction`, or `intentional_compaction`.

### Security & Secret Redaction
- Binds strictly to `127.0.0.1`; zero telemetry; zero background network fetches.
- Redaction runs **before** SQLite persistence and content hashing (disable only explicitly via `--no-redact`).
- Scrubs sensitive headers, compound JSON keys (while preserving LLM telemetry fields like `input_tokens`, `cached_tokens`, `prompt_cache_key`), and inline secrets in tool outputs (`sk-ant-*`, `sk-*`, `AIza*`, `ghp_*`/`github_pat_*`, `AKIA*`, `xox*`, `Bearer`, PEM private keys, and `.env` `KEY=VALUE` lines).

---

## Local Pricing Overrides (`~/.costray/prices.toml`)

`costray` embeds 2025–2026 pricing for Claude 3.5–4.8, GPT-4o/4.1/5/o-series/Codex, Gemini 2.0–3.1, DeepSeek, Qwen, and Kimi, including `>200k` long-context tier multipliers (`2.0×` input / `1.5×` output) and blended 5m/1h cache write pricing. Inspect offline anytime with `costray prices`.

Override or add custom/enterprise rates locally in `~/.costray/prices.toml`:

```toml
[models."my-custom-model"]
input = 2.50
output = 10.00
cache_read = 0.25
cache_write_5m = 3.125
window = 200000
long_context_threshold = 200000
long_context_input_mult = 2.0
long_context_output_mult = 1.5
```

---

## CLI & TUI Reference

| Command | Description |
|---|---|
| `costray` / `costray tui [--budget USD]` | Launch interactive `ratatui` TUI |
| `costray proxy [--port 18080] [--tui] [--budget USD]` | Run multi-upstream loopback reverse proxy |
| `costray wrap [--budget USD] [--quiet] -- <CMD>` | Wrap any agent behind an ephemeral proxy + exit summary |
| `costray status` | Show DB path, disk size, sessions, turns, spend, cache hit % |
| `costray report [SESSION_ID] [--all] [--format table\|md\|json\|csv] [--diagnostics]` | Export cost & diagnostics reports |
| `costray inspect <PATH> [--diagnostics] [--format ...]` | One-shot offline analysis of a `cost-xray` session dir (no DB write) |
| `costray import [--from DIR]` | Import `~/.cost-xray/sessions/` into `~/.costray/costray.db` |
| `costray prices [--model NAME]` | Inspect embedded + local TOML model rates offline |
| `costray demo` | Seed realistic multi-agent demo sessions (Claude, Codex, Gemini) |
| `costray bench [--turns 500]` | Built-in pipeline throughput self-benchmark |

**TUI Keybindings:** `↑/↓` or `j/k` move · `Enter`/`→` open/expand/inspect block · `←`/`Esc` back/collapse · `Tab` or `1`/`2` switch Cost Breakdown / Diagnostics · `/` filter · `s` sort · `e` export Markdown · `r` refresh · `?` help · `q` quit.

---

## Credits & Attribution

`costray` is an independent clean-room Rust implementation inspired by and file-format compatible with **[`tigerless-labs/cost-xray`](https://github.com/tigerless-labs/cost-xray)** (MIT License, by Ryan Li / Tigerless Labs). Its `d1` session codec compatibility, prefix cache-cut attribution model, and Anthropic thinking calibration concepts build directly on the pioneering observability work of `cost-xray`.

## License

[MIT](LICENSE)
