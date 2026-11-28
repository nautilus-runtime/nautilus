# Darwin experimental release

## Release notes draft

**Nautilus for Apple Silicon · experimental preview**

The Darwin preview runs Linux OCI workloads in local PodSandbox VMs with Apple Virtualization.framework. A standalone workload gets its own VM. An explicit PodSandbox can run multiple images with shared loopback and a private guest workspace. The workload policy includes seccomp, resource limits, explicit read-only inputs and bounded stdout export.

- **Platform** Apple Silicon, macOS 26.0 or later. Installed workloads have been exercised on macOS 26.3.1 and development builds on macOS 27.2.1.
- **Distribution** An ARM64 disk image and its SHA-256 sidecar. Install into a new directory owned by your account. Workload image pulls use host networking. Guest networking is loopback only.
- **Validation** BusyBox and Redis passed the shared macOS/Linux workload. A second Mac passed the installed lifecycle, policy and owner-exit suites. A light workload completed 30 waves across 1, 4 and 8 simultaneous sandboxes, and a real Pi model completed three controlled repair sessions. [Installation evidence](README.md#m4-installed-bundle-validation) · [Cross-platform results](../../docs/PODSANDBOX_PARITY.md) · [Performance and Agent pilot](../../docs/MACOS_VM_PERFORMANCE.md)
- **Interface** The Darwin preview exposes the `nautilus-pod-probe` local workload CLI. Kubernetes workloads use the Linux `nautilusd` CRI socket. The [M3 report](../../docs/PODSANDBOX_PARITY.md#2026-11-28-验收结果) records differences in timeout, networking and the Linux VM seccomp profile.

The proposed first preview tag is `darwin-v0.1.0-exp.1`. Use the installer from the matching source tag and the exact Team ID from the published release notes. Set `DMG` to the downloaded disk image path and keep its `.sha256` sidecar in the same directory.

```sh
bash platform/macos/install-darwin-release.sh \
  "$DMG" "$EXPECTED_TEAM_ID" "$HOME/nautilus-darwin-preview"
probe="$HOME/nautilus-darwin-preview/bin/nautilus-pod-probe"
assets="$HOME/nautilus-darwin-preview/share/nautilus"
work="$(mktemp -d "${TMPDIR:-/tmp}/nautilus-darwin.XXXXXXXX")"
"$probe" run "$assets" "$work" \
  docker.io/library/busybox@sha256:a7dbc319b1438115a207e11930dc4bb3e643dcb3ec0bdd694bb36cd8fad289ec \
  -- /bin/cat /proc/sys/kernel/random/boot_id
```

The installer uses the macOS Command Line Tools and Python 3 to validate and copy the files. The installed CLI runs from Terminal and includes the pinned kernel and guest boot filesystem. The sample workload pulls BusyBox from Docker Hub.

## Build and obtain an Apple ticket

On an authorized Apple Silicon signing host, use a valid Developer ID Application identity with its private key and an authenticated `notarytool` Keychain profile. The identity name or SHA-1 fingerprint and profile name identify locally provisioned credentials. The commands use Apple’s Developer ID and notarization workflow. [Apple DMG packaging guide](https://developer.apple.com/documentation/xcode/packaging-mac-software-for-distribution) · [Apple notarization workflow](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow)

From `platform/macos`, use the [locked Release build and guest preparation](README.md#build-and-install-an-experimental-darwin-bundle) to obtain `RELEASE_BINARY` and `GUEST_ASSETS`. Choose an output directory on a local volume that supports hard links, such as APFS.

```sh
bash ./package-darwin-release.sh \
  "$RELEASE_BINARY" "$GUEST_ASSETS" "$DMG" "$DEVELOPER_ID_APPLICATION" "$NOTARY_PROFILE"
```

The script signs the executable with Hardened Runtime, a secure timestamp and `com.apple.security.virtualization`, then signs the read-only DMG with the same team. It requires Apple’s `Accepted` response, validates the stapled ticket and hashes the final DMG. Retain the submission ID, signing Team ID and checksum with the candidate. Use `xcrun notarytool log "$SUBMISSION_ID" --keychain-profile "$NOTARY_PROFILE"` for the submission log.

The release installer checks the final checksum, the expected Developer ID Team ID and product IDs, the stapled ticket, and Gatekeeper’s disk image assessment. It mounts read-only and checks the copied CLI signature, ARM64 target, Hardened Runtime and virtualization entitlement before publishing the new install prefix.

## Candidate acceptance and publication

From the repository root, run the following on a supported Apple Silicon Mac. Set `WORK_PARENT` to an existing private working directory. Use a fresh `NEW_REPORT_DIR` and the stapled distribution artifact.

```sh
bash platform/macos/verify-darwin-release.sh \
  "$DMG" "$EXPECTED_TEAM_ID" "$WORK_PARENT" "$NEW_REPORT_DIR"
```

Save the installation and workload reports. On a fresh macOS installation, download the candidate through a browser, check that `com.apple.quarantine` is present and open the DMG from Finder. Run the installed CLI from Terminal, including the guest smoke above. The separate Finder check exercises the download and Gatekeeper path that a command-line `hdiutil attach` does not exercise. [Apple DTS testing procedure](https://developer.apple.com/forums/thread/130560) · [Apple DTS on disk image mounting](https://developer.apple.com/forums/thread/741219)

Use the repository’s GitHub prerelease entry to distribute the DMG, its final checksum, the matching source and notices for included components, and the release notes after acceptance. Include the Team ID checked by the installer and the target OS versions tested. [GitHub prerelease documentation](https://docs.github.com/en/repositories/releasing-projects-on-github/managing-releases-in-a-repository)

### Included guest source references

| Component | Pinned source and build inputs |
| --- | --- |
| Guest Linux kernel `6.18.56-208-debug` | [Linux 6.18.56 source](https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.18.56.tar.xz) and [Kata 4.3.1 kernel build scripts and config fragments](https://github.com/kata-containers/kata-containers/tree/03cf2ec06a5d302f23af811744f6bcea49988bfb/tools/packaging/kernel). Retain the exact built configuration and applicable build inputs alongside the source. The embedded kernel config SHA-256 is `5fc98a6f93f50a9f7f3165b44301dcee8621ba590063d911fc674a66735b48a2`. |
| Apple guest init (`vminitd`, `vmexec`) | [Apple Containerization 0.57.0 source and license](https://github.com/apple/containerization/tree/0ac42ce27c983074cb4d5f1137ffc2cc862d5338) and its [release build](https://github.com/apple/containerization/actions/runs/44354126217). `prepare-assets.sh` pins the vminit layer digest. Include notices for guest init and its linked dependencies, including the Swift static Linux SDK components used by the release build. |
| OCI runtime | [runc v1.5.3 source and release](https://github.com/opencontainers/runc/releases/tag/v1.5.3). The release includes the `libseccomp` 2.6.1 and `libpathrs` 0.2.6 sources used by the [static release build](https://github.com/opencontainers/runc/blob/v1.5.3/script/release_build.sh). `prepare-assets.sh` pins the ARM64 release binary digest. |

## Preparation evidence

The M0–M4 results above are from ad hoc builds. On 2026-11-28, an Apple M4 on macOS 27.2.1 (build `26B131`, Virtualization.framework `308.2.7`) mounted a read-only ad hoc test DMG. The copied executable and guest files passed the lifecycle, workload policy with 20 cleanup cycles, owner-exit recovery, and shared BusyBox/Redis suites. The public installer rejected the ad hoc signature and removed its temporary files.

Public distribution is pending a Developer ID Application signing identity, Apple notarization and stapling, installed-candidate and browser download checks, and the corresponding source and notices bundle. The local and secondary test Mac keychains had no valid Developer ID Application identity during preparation.
