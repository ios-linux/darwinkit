# Ubuntu backend and two-device lease acceptance

The qualification base is `278c126bfd60d1b2f602b5094bb2e03cf20231be`. The UITA pin is `bdb80c8cb288f839b4ca06f45271f320b7fff1f4`.

| Invariant | Hosted observation |
| --- | --- |
| Explicit Linux backend and unchanged native selection | The stock Ubuntu lane expects the upstream OS rejection. The selection test exercises the explicit selector, legacy executable setting, unknown backend and invalid host/target. The patched entry point reaches the native simulator opener with both selectors unset on a mocked Darwin host. |
| Authenticated, scoped device operations | The existing patched contract covers lifecycle, upgrade, secure-field handling and a rejected public transport. Both pair lanes use real patched UITA HTTP listeners. Each positive client identifies its assigned device and driver. |
| Separate leases on one host | Both servers hold reservations in the same upstream store. The checker compares reservation owner PIDs, session IDs, URLs, tokens and profile UDIDs. Each app has a distinct bundle ID. Both clients observe their own zero count, synchronize before tapping, observe one and save their own screenshot. |
| Cross-lease denial | A's bearer on B and B's bearer on A must each receive HTTP 401 from the protected session endpoint. Each valid bearer attempting to launch the peer bundle must receive HTTP 403 with code `app_not_allowed`. |
| Expiry and reacquisition | A controlled clock expires one upstream device lock while its peer remains leased. Reacquisition advances the fence and stale heartbeat fails. The CLI fixture also lets a real UITA server reach its one-minute deadline, checks listener closure and release, then reacquires that device with new credentials while the peer remains usable. The guest lane checks release and reacquisition on a booted guest. |
| Partial startup and cancellation | The process supervisor unwinds acquired sessions in reverse order. A lightweight child binds TCP and Unix sockets and creates private state. Failure of the second child, SIGINT and SIGTERM are separate tests. They check child reaping and an empty lease directory. The signal tests also check connection refusal. Successful pair teardown checks listener refusal, released reservations and an empty private root. |

## Hosted verification

After the patch reaches the qualification repository's main branch, dispatch both lanes with the repository's existing licensed registry handoff configured. The real lane uses the existing component registry reference, age identity and package read permission. The reusable runtime workflow boots both guests on one standard `ubuntu-24.04` runner and requires a guest receipt.

```bash
gh workflow run linux-ui-test-actions.yml -R ios-linux/ios-linux-qualification --ref main -f real_guests=true
```

For the contract without licensed components, dispatch the same workflow with `-f real_guests=false`. The synthetic job publishes `ui-test-actions-x86sim-contract/leases`. The runtime job publishes `x86sim-runtime-observations/leases`. Each contains the device/UDID/bundle mapping, denial statuses and per-device screenshots. Local static checks establish patch applicability and syntax. Hosted assertions and guest receipts establish runtime behavior.

## Upstream review

Review the selector and its legacy executable fallback under #85, and the supervisor lifetime, job-owned state directory, credential rotation and device fencing under #86. The caller provisions and boots the two guests before acquiring sessions. Native macOS execution, upstream adoption and capacity above two guests are separate review or qualification items. When updating the pin, reapply the session patch and rerun both lanes before recording a new receipt. [Backend issue](https://github.com/ui-test-actions/ui-test-actions/issues/85) · [Lease issue](https://github.com/ui-test-actions/ui-test-actions/issues/86)
