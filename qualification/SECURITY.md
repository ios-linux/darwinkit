# Security

Use GitHub's private vulnerability reporting when available. Avoid public issues containing credentials, security-sensitive logs or exploit details.

Public qualification runs use synthetic fixtures, a read-only checkout token, pinned third-party actions and bounded timeouts. Public workflows avoid fork triggers and production credentials. Keep restricted inputs out of shared caches and retain only allowlisted diagnostics and synthetic outputs. The private component publisher and cleanup receive package-write permission for their scoped operations. The installer review records release provenance, package contents and runner privileges. The formal legal and commercial assessment is deferred to the production phase. [Installer and provenance review](reports/research/upstream-pins.md#hosted-download-and-execution-paths)
