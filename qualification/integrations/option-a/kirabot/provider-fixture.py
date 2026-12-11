"""Add synthetic native provider origins to the disposable Option A UI-test build."""

import os
from pathlib import Path

if os.environ.get("GITHUB_ACTIONS") != "true":
    raise SystemExit("The KiraBot provider fixture belongs to the hosted UI-test build")

controller = Path("app/shared/src/commonMain/kotlin/dev/kira/app/KiraAppController.kt")
source = controller.read_text()
edits = (
    ('        val (dialect, endpoint) = when (input.provider) {',
     '''        // Option A UI-test fixture. Only the public synthetic model and key can opt in.
        val nativeFixture = input.provider != ModelProvider.COMPATIBLE &&
            input.modelId == "fixture-chat" && input.apiKey == "kiraprobe"
        val fixtureOrigin = "http://127.0.0.1:8767"
        val (dialect, endpoint) = when (input.provider) {'''),
    ('Dialect.OPENAI_RESPONSES to "https://api.openai.com/v1"',
     'Dialect.OPENAI_RESPONSES to (if (nativeFixture) "$fixtureOrigin/echo/v1" else "https://api.openai.com/v1")'),
    ('Dialect.GEMINI to "https://generativelanguage.googleapis.com"',
     'Dialect.GEMINI to (if (nativeFixture) fixtureOrigin else "https://generativelanguage.googleapis.com")'),
    ('Dialect.ANTHROPIC_MESSAGES to "https://api.anthropic.com/v1"',
     'Dialect.ANTHROPIC_MESSAGES to (if (nativeFixture) "$fixtureOrigin/v1" else "https://api.anthropic.com/v1")'),
    ('allowCleartext = compatible && endpoint.startsWith("http://", ignoreCase = true),',
     'allowCleartext = nativeFixture || (compatible && endpoint.startsWith("http://", ignoreCase = true)),'),
)
for old, new in edits:
    if source.count(old) != 1:
        raise SystemExit("Pinned KiraBot provider setup changed")
    source = source.replace(old, new)
controller.write_text(source)
