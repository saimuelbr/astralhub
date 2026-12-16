# Node baseline fixtures

Captured from the Node implementation before Rust cutover. Credentials are placeholders; volatile fields use `{{CWD}}`, `{{TODAY}}`, `{{INSTANCE}}` and `{{TOOL_CALL_ID}}`.

- `opencode-*`: headers, shaped body, encoded key order, restored SSE and collected non-stream response.
- `errors-429.json`: rate-limit fixture shape.

Verify with `sha256sum -c SHA256SUMS`.
