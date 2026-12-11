# Parlor multiplayer qualification handoff

## Upstream issues

| Issue | Scope |
| --- | --- |
| [ui-test-actions #85](https://github.com/ui-test-actions/ui-test-actions/issues/85) | Selectable Linux x86Sim backend, authenticated per-device operations, allowlisted install and in-place upgrade, background/foreground verification, and verified plain-text replacement. |
| [ui-test-actions #86](https://github.com/ui-test-actions/ui-test-actions/issues/86) | Same-job multi-controller startup, isolated leases, partial startup cleanup, and a private device map for the existing coordinator. |

The open and closed upstream issue scan found related macOS lifecycle,
secure-field, picker, and SDK coordination reports. The filed issues cover
distinct upstream gaps. PassVault's native secure-entry, biometry and capture
audit depend on a guest contract beyond plain-text entry. KiraBot's menu
reopen symptom came from the legacy CLI and lacks an upstream driver
reproduction. Sol 4's system-sheet case overlaps #25. The remaining keyboard,
media, date picker, visual and fixture examples are candidates for their own
hosted contract evidence. The review produced no new runtime evidence for them.

## Workflow placement and inputs

Provide a completed main-branch `qualify-production-apps.yml` or
`qualify-option-a-apps.yml` run ID with the `parlor-ubuntu-sim-app` handoff.
For a native comparison, select `build_source=macos-reference` and use a
production run with `include_macos_reference=true` and a `parlor-sim-app`
handoff. The receipt must match the pinned Parlor source, arm64 simulator
product, and checksum. The app bundle must include Compose resources. The downstream Ubuntu
generated-host run ended at launch with a SIGTRAP and had no packaged
Compose resources. [Observed run](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47533233397)

The workflow requires an AppImage whose manifest names
`4b1bf9ca6ea545a7f9f59992b0cc59b938788a8d`. It uses the workflow's pinned
digest by default and checks the manifest revision before either runner starts.
Use the existing `x86sim-ci-image.yml` publishing workflow if the pinned image
is absent.

Both topologies use `ubuntu-24.04`. Cross-runner placement splits the roster
evenly or with one extra seat on the host, with seat 2 always remote.

## Coverage

| Seats | Games with the shipped LAN roster |
| --- | --- |
| 2 | Last Light, Egyptian Dominoes |
| 3 | Last Light, Word Impostor, Egyptian Dominoes, Ghamza |
| 4 | Last Light, Word Impostor, Egyptian Dominoes, Ghamza |
| 6 | Mafia, Last Light, Whodunit, Word Impostor, Ghamza |

`games=all` schedules the eligible games for that roster and reports the
other rows as unsupported. An explicitly selected incompatible game fails
preflight. Together the four rosters cover all six games on either topology.

The per-device controllers install, launch, and interact with the same
verified Parlor product on native AX. The driver makes named admissions over
the application's Bonjour discovery via `mdnsbroker`, then observes
start state on each device. Each of two rooms checks that the guest process
terminates, the host sees the peer go away, the peer rejoins using a new PID,
the host clears its waiting state, and all seats agree on terminal results.
The repeat verifies a fresh room code. The WireGuard variant also interrupts
the remote controller TCP path on the WireGuard interface before gameplay and
verifies recovery with the original controller session IDs. The WireGuard
preflight and the in-match process disconnect exercise different failures.
Each match requires bidirectional DTLS application traffic on the host/p2
socket pair. The two-runner topology also requires a WireGuard handshake
and increasing transfer counters in both directions. Use
`parlor-network-summary.yml` to validate all eight standard matrix runs.

Rendezvous artifacts carry the ephemeral public WireGuard identity, a digest,
and the relay origin. Runner-private files and the encrypted link carry
controller bearers, connection data, and the broker token. Published evidence
includes sanitized phase, provenance, counts and verdict agreement. Game
state, invite codes, tokens, raw controller logs, screenshots and simulator
inputs stay out of published evidence.

This is a draft. The workflow, runtime/controller integration and six-game
journeys have not been dispatched or qualified in Actions.
