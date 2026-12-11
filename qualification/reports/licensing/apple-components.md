# Apple component preflight

Reviewed 2026-12-04 against the public Xcode and Apple SDKs Agreement EA2002, dated 06/08/2026 in the document, and the public English Apple Developer Program License Agreement, as displayed on the review date. Binding account-accepted terms and additional written permissions have yet to be established for any gated activity.

| Component or activity | Basis | Project disposition |
| --- | --- | --- |
| Xcode, proprietary headers, libraries and simulator components on Linux | Xcode agreement opening notice and §§1, 2.2, 2.5 and 2.7 limit the authorized execution environment and separate SDK use | Block download, extraction, preparation and execution for Linux paths under the reviewed terms. |
| Runtime extraction or modification | Xcode agreement §§2.5 and 2.7 restrict copying and alteration. Independently downloaded components may carry additional terms. | Block pending runtime-specific rights and review. A public download catalogue supplies a location. |
| Apple components in Actions caches or artifacts | Xcode agreement §§2.5 and 2.7 limit copying, hosting and redistribution. The environment restriction also applies to private CI. | Leave proprietary Apple inputs out of public caches and artifacts. Require a separately cleared basis for private caching. |
| Runner-preinstalled tools on hosted macOS | Xcode agreement §§2.1–2.2 govern ordinary application development and internal testing on Apple hardware. | Use the official hosted macOS image and its preinstalled SDK/runtime for a synthetic reference. Keep the built app, SDK and runtime on the ephemeral job. |
| Device provisioning and distribution | Xcode agreement §§2.2.B and 2.4 and Program agreement §§1 and 2 and its distribution provisions attach conditions to account acceptance, Registered Devices and distribution. | Keep physical devices, signing and distribution pending separate private authorization. |
| SDK-free open-source compiler and original fixture | The Ubuntu probe compiles only source maintained here and uses the runner's open compiler. | Proceed with object-level qualification. |
| Original source and diagnostic outputs | Xcode agreement §2.6 distinguishes ownership of application code and Apple components. | Publish original fixture source, allowlisted logs and synthetic evidence with dependency notices where applicable. |

[Apple Xcode and SDKs Agreement](https://www.apple.com/legal/sla/docs/xcode.pdf) · [Apple Developer Program License Agreement](https://developer.apple.com/support/terms/apple-developer-program-license-agreement/) · [GitHub-hosted runner reference](https://docs.github.com/en/actions/reference/runners/github-hosted-runners)
