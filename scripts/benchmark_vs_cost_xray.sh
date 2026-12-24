#!/usr/bin/env bash
set -euo pipefail

# Reproducible apples-to-apples benchmark: costray (Rust) vs tigerless-labs/cost-xray (Python)
# Usage: bash scripts/benchmark_vs_cost_xray.sh [PATH_TO_COST_XRAY_REPO]

COSTRAY_BIN="${COSTRAY_BIN:-./target/release/costray}"
COST_XRAY_DIR="${1:-}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

if [[ ! -x "$COSTRAY_BIN" ]]; then
  echo "Building release binary..."
  cargo build --release
fi

echo "=== System Info ==="
uname -srm
lscpu 2>/dev/null | grep -E "Model name|CPU\(s\):" | head -2 || true
rustc --version
python3 --version

echo ""
echo "=== 1. Generating Identical 500-Turn / 10-Session d1 Corpus ==="
CORPUS="$WORK/sessions"
python3 - "$CORPUS" <<'PY'
import hashlib, json, os, pathlib, sys

root = pathlib.Path(sys.argv[1]) / "claude"
root.mkdir(parents=True, exist_ok=True)

def h(obj):
    s = json.dumps(obj, ensure_ascii=False)
    return hashlib.sha256(s.encode("utf-8")).hexdigest()[:16]

system_prompt = (
    "You are Claude Code invoked in the following environment:\n"
    "Primary working directory: /workspace/bench-service\n"
    "The following skills are available:\n"
    "- systematic-debugging: Root cause before fixes\n"
    "- test-driven-development: Write failing test first\n"
    + ("Follow repository coding standards carefully.\n" * 60)
)
tools = [
    {"name": "Read", "description": "Read file contents", "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}},
    {"name": "Edit", "description": "Edit file contents", "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}},
    {"name": "mcp__github__search", "description": "Search GitHub repositories " * 15, "input_schema": {"type": "object"}},
    {"name": "mcp__postgres__query", "description": "Execute read-only SQL query " * 15, "input_schema": {"type": "object"}},
    {"name": "mcp__playwright__click", "description": "Click DOM element in browser " * 15, "input_schema": {"type": "object"}},
]

for s_idx in range(10):
    sdir = root / f"bench-sess-{s_idx:02d}"
    sdir.mkdir(parents=True, exist_ok=True)
    blocks = {}
    hs = h(system_prompt); blocks[hs] = system_prompt
    ht = h(tools); blocks[ht] = tools

    msgs = []
    msg_hashes = []
    raw_lines = []
    for t_idx in range(50):
        u_msg = {"role": "user", "content": f"Session {s_idx} turn {t_idx}: inspect module_{t_idx}.rs and run tests."}
        a_msg = {"role": "assistant", "content": [
            {"type": "thinking", "thinking": f"Analyzing module_{t_idx} dependencies and test cases.", "signature": "sig" * 20},
            {"type": "tool_use", "id": f"tu_{t_idx}", "name": "Read", "input": {"path": f"src/module_{t_idx}.rs"}},
        ]}
        r_msg = {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": f"tu_{t_idx}", "content": (f"fn mod_{t_idx}() -> usize {{ {t_idx} }}\n" * 25)}
        ]}
        for m in (u_msg, a_msg, r_msg):
            mh = h(m)
            blocks[mh] = m
            msg_hashes.append(mh)
            msgs.append(m)

        # Keep sliding window of last 18 messages so each turn has realistic context growth
        cur_refs = msg_hashes[-18:]
        kh = h(cur_refs)
        blocks[kh] = cur_refs

        rec = {
            "_fmt": "d1",
            "ts": 1700000000.0 + s_idx * 1000 + t_idx * 10,
            "host": "api.anthropic.com",
            "path": "/v1/messages",
            "model": "claude-sonnet-4-6",
            "status": 200,
            "request_headers": {"user-agent": "claude-cli/2.1"},
            "request": {
                "model": "claude-sonnet-4-6",
                "system": {"$s": hs},
                "tools": {"$t": ht},
                "messages": {"$mk": kh},
            },
            "response": {
                "streaming": False,
                "body": {"content": [{"type": "text", "text": f"Completed analysis for module_{t_idx}.rs."}]}
            },
            "usage": {
                "input_tokens": 400,
                "cache_read_input_tokens": 0 if t_idx == 0 else 18000 + t_idx * 250,
                "cache_creation_input_tokens": 18000 if t_idx == 0 else 600,
                "output_tokens": 180,
            }
        }
        raw_lines.append(json.dumps(rec, ensure_ascii=False))

    with (sdir / "blocks.jsonl").open("w", encoding="utf-8") as bf:
        for k, v in blocks.items():
            bf.write(json.dumps([k, v], ensure_ascii=False) + "\n")
    with (sdir / "raw.jsonl").open("w", encoding="utf-8") as rf:
        rf.write("\n".join(raw_lines) + "\n")

print(f"Generated 10 sessions x 50 turns = 500 turns under {root}")
PY

echo ""
echo "=== 2. Binary / Installed Footprint ==="
ls -lh "$COSTRAY_BIN"
stat -c "costray_binary_bytes=%s" "$COSTRAY_BIN"
if [[ -n "${COST_XRAY_VENV:-}" && -d "${COST_XRAY_VENV}" ]]; then
  du -sh "$COST_XRAY_VENV"
fi

echo ""
echo "=== 3. Cold CLI Startup (median of 10 runs) ==="
PY_BIN="${COST_XRAY_PYTHON:-python3}"
"$PY_BIN" - "$COSTRAY_BIN" "$COST_XRAY_DIR" <<'PY'
import os, statistics, subprocess, sys, time

bin_path, cx_dir = sys.argv[1], sys.argv[2]

def median_ms(cmd, env=None):
    times = []
    for _ in range(10):
        t0 = time.perf_counter()
        subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True, env=env)
        times.append((time.perf_counter() - t0) * 1000.0)
    return statistics.median(times)

print(f"costray_cold_startup_ms={median_ms([bin_path, '--help']):.2f}")
if cx_dir:
    env = dict(os.environ, PYTHONPATH=cx_dir)
    print(f"cost_xray_cold_startup_ms={median_ms([sys.executable, '-m', 'cost_xray.materialize_daemon', '--help'], env=env):.2f}")
PY

echo ""
echo "=== 4. Full 500-Turn Ingestion / Materialization & Peak RSS ==="
COSTRAY_DB="$WORK/costray.db"
python3 - "$COSTRAY_BIN" "$CORPUS" "$COSTRAY_DB" "$COST_XRAY_DIR" "${COST_XRAY_PYTHON:-python3}" <<'PY'
import os, subprocess, sys, time

costray_bin, corpus, db_path, cx_dir, py_bin = sys.argv[1:6]
is_darwin = sys.platform == "darwin"

def run_measured(cmd, env=None):
    t0 = time.perf_counter()
    p = subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    _, status, rusage = os.wait4(p.pid, 0)
    dt_ms = (time.perf_counter() - t0) * 1000.0
    out = p.stdout.read().decode("utf-8", "replace")
    err = p.stderr.read().decode("utf-8", "replace")
    rss_kb = rusage.ru_maxrss / 1024.0 if is_darwin else float(rusage.ru_maxrss)
    if status != 0:
        sys.stderr.write(f"Command failed ({status}): {cmd}\n{out}\n{err}\n")
        sys.exit(1)
    return dt_ms, rss_kb / 1024.0, out.strip()

cr_ms, cr_mb, cr_out = run_measured([costray_bin, "import", "--from", corpus, "--db", db_path])
print(cr_out)
print(f"costray_500_turns_wall_ms={cr_ms:.1f} peak_rss_mb={cr_mb:.2f}")

if cx_dir and os.path.isdir(cx_dir):
    py_code = """
import pathlib, sys, time
from cost_xray import materialize
root = pathlib.Path(sys.argv[1]) / "claude"
t0 = time.perf_counter()
n = 0
for sdir in sorted(root.iterdir()):
    if sdir.is_dir():
        sm = materialize.materialize_session(sdir)
        n += (sm or {}).get("n_turns", 0)
dt = (time.perf_counter() - t0) * 1000.0
print(f"Python cost-xray materialized {n} turns in {dt:.1f} ms")
"""
    env = dict(os.environ, PYTHONPATH=cx_dir)
    py_ms, py_mb, py_out = run_measured([py_bin, "-c", py_code, corpus], env=env)
    print(py_out)
    print(f"cost_xray_500_turns_wall_ms={py_ms:.1f} peak_rss_mb={py_mb:.2f}")
    print(f"speedup={py_ms / max(cr_ms, 0.1):.2f}x rss_ratio={py_mb / max(cr_mb, 0.1):.2f}x")
PY

echo ""
echo "=== 5. Release Pipeline & Loopback Proxy Latency Benchmark ==="
cargo bench --bench pipeline_bench
