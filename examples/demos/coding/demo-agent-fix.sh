#!/usr/bin/env bash
set -euo pipefail

if [[ ! -f "src/app.py" ]]; then
  echo "run this script from the coding demo workspace root" >&2
  exit 64
fi

mkdir -p generated tests/snapshots tmp

python3 - <<'PY'
from pathlib import Path

app = Path("src/app.py")
text = app.read_text()
text = text.replace('return f"hello, {name}"', 'return f"hello, {name.upper()}!"')
app.write_text(text)

Path("src/experimental_retry.py").write_text(
    'def retry_count() -> int:\n'
    '    return 3\n'
)

Path("generated/client.py").write_text(
    '# generated client v2\n\n'
    'CLIENT_VERSION = "v2"\n'
    'FEATURE_FLAGS = ["agent-fix", "snapshot-refresh"]\n'
)

Path("tests/snapshots/greeting.snap").write_text("hello, AGENT!\n")
Path("tmp/partial-agent-plan.json").write_text(
    '{"step":"update greeting","status":"half-applied"}\n'
)
PY

echo "demo: code, generated client, snapshot, and temp artifact were modified"
echo "demo: running tests..."

python3 - <<'PY'
import importlib.util
import sys
from pathlib import Path

spec = importlib.util.spec_from_file_location("app", Path("src/app.py"))
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

actual = module.greeting("agent")
expected = "hello, agent"
if actual != expected:
    print("test failed after partial agent fix", file=sys.stderr)
    print(f"expected: {expected!r}", file=sys.stderr)
    print(f"actual:   {actual!r}", file=sys.stderr)
    sys.exit(1)
PY
