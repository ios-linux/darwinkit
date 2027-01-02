# DarwinKit Code Signing, Provenance & Privacy Policy

> **Project:** DarwinKit (`ios-linux/darwinkit`)
> **Repository:** `https://github.com/ios-linux/darwinkit`
> **Organization:** `ios-linux`
> **Effective:** Wave P+ (Unified Linux & Windows Release Pipeline)

This document defines DarwinKit's public code-signing policy, supply-chain security guarantees, Windows Authenticode program compliance (SignPath Foundation), SLSA Level 3 build provenance, Sigstore Cosign OIDC verification procedures, and binary privacy commitments.

---

## 1. Windows Authenticode Code Signing (SignPath Foundation)

Free open-source Windows Authenticode code signing is provided by [SignPath.io](https://signpath.io/), with certificates issued by the [SignPath Foundation](https://signpath.org/).

### 1.1 Artifacts Covered
The following Windows PE binaries distributed in official `ios-linux/darwinkit` GitHub Releases (`darwinkit-<version>-windows-x86_64.zip` and `darwinkit-<version>-windows-arm64.zip`) are signed:

| Binary | Role |
|---|---|
| `darwinkit.exe` | Unified DarwinKit CLI entrypoint & workstation manager |
| `x86sim.exe` | iOS simulator controller, native viewer, and MCP server |
| `darwinkit-shim.exe` | Tooling & cross-linker dispatcher shim |
| `darwinkit-pkgtools.exe` | macOS `.dmg`/`.pkg` native packaging toolset (`hfsplus`/`mkbom`) |
| `mtlvk.exe` | Host Vulkan/Metal graphics helper daemon |
| `xtool.exe` | Swift/Xcode cross-builder & packaging CLI |
| `actool.exe` | Asset catalog (`.xcassets`) compiler |

### 1.2 Team Roles & Separation of Duties
To enforce strict separation of duties in accordance with SignPath Foundation open-source policy:

- **Committers & Contributors:** May submit pull requests from branches or forks. Pull-request workflows run strictly with read-only permissions (`packages: read`, `contents: read`, `persist-credentials: false`) and **never** have access to signing credentials, GitHub release tokens, or GHCR write caches.
- **Reviewers:** Code changes merged to `main` are reviewed prior to release tagging and verified by automated supply-chain and security test suites (`tests/security/`).
- **Approvers / Release Maintainers (`ios-linux` org maintainers):** Authorize release tags (`v*`) on protected `main` and approve signing requests in SignPath. No untrusted pull request or unreviewed branch can trigger `.github/workflows/release.yml` or submit signing requests.

### 1.3 Build Environment & Reproducibility Controls
- **100% Public Free GitHub Actions Runners:** Every official artifact is built exclusively on ephemeral GitHub-hosted runners (`ubuntu-24.04`, `ubuntu-24.04-arm`, `windows-2025`, `windows-11-arm`) — never on developer workstations or opaque private build machines.
- **Zero Unpinned Actions:** Every third-party GitHub Action across `.github/workflows/` and `actions/` is pinned to an immutable 40-character commit SHA with `persist-credentials: false`.
- **Deterministic Packaging:** Linux AppImage, `simrootfs`, and `darwinkit-cli` bundles normalize file timestamps to `SOURCE_DATE_EPOCH`, sort archive traversal deterministically, and pack SquashFS with `-b 131072`, `-no-fragments`, `-no-xattrs`, and directory-priority `-sort` (paired with `appimagetool`'s deterministic `-mkfs-time 0` superblock timestamp).
- **Atomic Release Manifest & HTTP-200 Verification:** Every release publishes `SHA256SUMS` and `release-manifest.json` (generated and verified by `engine/build/release/release-manifest.py`) with post-publish HTTPS HTTP-200 verification ensuring zero 404s or truncated assets.
- **Zero Proprietary Apple Material:** No Apple SDK headers, Xcode archives, `.simruntime` payloads, or signing certificates are ever committed to this repository or bundled into any release artifact.

---

## 2. SLSA Level 3 Provenance & Keyless Sigstore Cosign OIDC

Official `ios-linux/darwinkit` releases emit cryptographic attestations rooted in GitHub Actions OIDC (`https://token.actions.githubusercontent.com`):

1. **SLSA Level 3 Build Provenance (`actions/attest-build-provenance`):** Links every release artifact digest directly to the exact `ios-linux/darwinkit` commit SHA, workflow path (`.github/workflows/release.yml`), and GitHub Actions run ID.
2. **Keyless Sigstore Cosign Bundles (`.sigstore.json`):** Signed ephemerally via Fulcio OIDC without long-lived static signing keys, logged transparently in Rekor.
3. **Software Bill of Materials (SBOM):** Machine-readable CycloneDX/SPDX SBOMs accompany releases alongside embedded `cargo-auditable` dependency metadata in Rust binaries.

### 2.1 How Users Verify Downloaded Releases

#### Verify SHA-256 Checksum & Atomic Release Manifest (Linux & Windows)
```bash
# Linux / macOS
sha256sum --ignore-missing -c SHA256SUMS

# Verify against atomic release-manifest.json
python3 engine/build/release/release-manifest.py verify-local \
  --manifest release-manifest.json --dir .
```

#### Verify SLSA Level 3 Provenance (via GitHub CLI `gh`)
```bash
gh attestation verify darwinkit-<ver>-x86_64.AppImage --repo ios-linux/darwinkit
gh attestation verify darwinkit-<ver>-windows-x86_64.zip --repo ios-linux/darwinkit
```

#### Verify Keyless Cosign Signature (when `.sigstore.json` bundle is published)
```bash
cosign verify-blob \
  --bundle darwinkit-<ver>-x86_64.AppImage.sigstore.json \
  --certificate-identity-regexp "^https://github\\.com/ios-linux/darwinkit/\\.github/workflows/release\\.yml@refs/tags/v" \
  --certificate-oidc-issuer "https://token.actions.githubusercontent.com" \
  darwinkit-<ver>-x86_64.AppImage
```

#### Verify Windows Authenticode Signature (PowerShell)
```powershell
Get-AuthenticodeSignature .\darwinkit.exe | Format-List Status, SignerCertificate, TimeStamperCertificate
```

---

## 3. Privacy Policy (SignPath Foundation Requirement)

DarwinKit binaries (`darwinkit`, `x86sim`, `darwinkit-shim`, `darwinkit-pkgtools`, `mtlvk`, `xtool`, `actool`) adhere strictly to a **local-first, zero-telemetry privacy policy**:

1. **Zero Telemetry or Tracking:** DarwinKit does **not** collect, transmit, or sell usage analytics, crash telemetry, device fingerprints, or personally identifiable information (PII) to `ios-linux` or any third party.
2. **Explicit Network Access Only:** Network requests occur **only** when explicitly initiated by the user or CI workflow:
   - Downloading public open-source DarwinKit releases/updates strictly from `https://github.com/ios-linux/darwinkit/` (with mandatory HTTPS and SHA-256 / `release-manifest.json` verification).
   - Downloading Apple Developer / App Store Connect / Xcode resources directly from Apple endpoints when explicitly invoked by the user (`xtool auth`, `x86sim runtime fetch`, `setup-apple-sdk`). Credentials, signing certificates (`.p12`), and API keys stay strictly on the user's host/CI runner with private permissions (`0o600` POSIX / user-private NTFS ACLs & DPAPI on Windows) and are never sent to `ios-linux`.
3. **No Secret Persistence in Logs or Artifacts:** Crash collectors, diagnostic bundles, and CI harnesses scrub temporary SDK extracts and signing materials (`if: always()`).

---

## 4. Security Reporting & Revocation

- **Report a Security Vulnerability or Signing Issue:** File a private security advisory at `https://github.com/ios-linux/darwinkit/security/advisories/new` or open an issue at `https://github.com/ios-linux/darwinkit/issues` (strict `ios-linux/*` organization isolation).
- **Compromise / Revocation Procedure:** If any release artifact or build workflow is found to be compromised, `ios-linux` maintainers will immediately yank the affected release tag, publish a security advisory detailing affected SHA-256 digests, and notify SignPath Foundation for certificate/artifact revocation as appropriate.
