# Darwin experimental release

## Release notes draft

**Nautilus for Apple Silicon · experimental preview**

The Darwin preview runs Linux OCI workloads in local PodSandbox VMs with Apple Virtualization.framework. A standalone workload gets its own VM. An explicit PodSandbox can run multiple images with shared loopback and a private guest workspace. The workload policy includes seccomp, resource limits, explicit read-only inputs and bounded stdout export.

- **Platform** Apple Silicon, macOS 26.0 or later, and Python 3.9 or later for installation. Installed workloads have been exercised on macOS 26.3.1 and 27.2.1.
- **Distribution** `nautilus-darwin-arm64.tar.gz` and `nautilus-darwin-arm64.tar.gz.sha256`. The executable uses ad hoc signing with the Apple virtualization entitlement. Developer ID signing and Apple notarization are deferred. Gatekeeper may block a browser-downloaded copy. [Apple Gatekeeper guidance](https://support.apple.com/en-us/102445)
- **Networking** Workload image pulls use host networking. Guest networking is loopback only.
- **Validation** BusyBox and Redis passed the shared macOS/Linux workload. A second Mac passed the installed lifecycle, policy and owner-exit suites. A light workload completed 30 waves across 1, 4 and 8 simultaneous sandboxes, and a real Pi model completed three controlled repair sessions. [Installation evidence](README.md#m4-installed-bundle-validation) · [Cross-platform results](../../docs/PODSANDBOX_PARITY.md) · [Performance and Agent pilot](../../docs/MACOS_VM_PERFORMANCE.md)
- **Interface** The Darwin preview exposes the `nautilus-pod-probe` local workload CLI. Kubernetes workloads use the Linux `nautilusd` CRI socket. The [M3 report](../../docs/PODSANDBOX_PARITY.md#2026-11-28-验收结果) records differences in timeout, networking and the Linux VM seccomp profile.

The proposed first preview tag is `darwin-v0.1.0-exp.1`. From the matching source checkout, set `ARCHIVE` to the archive path and keep its `.sha256` sidecar next to it. Choose a new install directory under an existing parent you own that only you can write to.

```sh
bash platform/macos/install-darwin-release.sh "$ARCHIVE" "$HOME/nautilus-darwin-preview"
probe="$HOME/nautilus-darwin-preview/bin/nautilus-pod-probe"
assets="$HOME/nautilus-darwin-preview/share/nautilus"
work="$(mktemp -d "${TMPDIR:-/tmp}/nautilus-darwin.XXXXXXXX")"
"$probe" run "$assets" "$work" \
  docker.io/library/busybox@sha256:a7dbc319b1438115a207e11930dc4bb3e643dcb3ec0bdd694bb36cd8fad289ec \
  -- /bin/cat /proc/sys/kernel/random/boot_id
```

The installer checks the exact archive checksum, the expected payload files, the CLI's ARM64 format and ad hoc signature, and the virtualization entitlement. It preserves any quarantine attribute from the archive. The CLI runs from Terminal using the included kernel and guest boot filesystem. The sample workload pulls BusyBox from Docker Hub. If macOS blocks a downloaded executable, use the local build below on the target Mac. [Apple Gatekeeper guidance](https://support.apple.com/en-us/102445)

## Build the ad hoc archive

From `platform/macos`, use the [locked Release build and guest preparation](README.md#build-and-install-an-experimental-darwin-bundle) to obtain `RELEASE_BINARY` and `GUEST_ASSETS`. Set `ARCHIVE` to a new `nautilus-darwin-arm64.tar.gz` path in an existing output directory on a local volume that supports hard links, such as APFS.

```sh
bash ./package-darwin.sh "$RELEASE_BINARY" "$GUEST_ASSETS" "$ARCHIVE"
```

The packager checks the macOS 26.0 ARM64 build, ad hoc signs the executable with `com.apple.security.virtualization`, and writes the archive and its SHA-256 sidecar. The checksum detects changed bytes. Obtain the checksum and archive from a trusted source. The ad hoc signature has no Developer ID publisher identity.

## Candidate acceptance and publication

From the repository root, run the following on a supported Apple Silicon Mac. Set `WORK_PARENT` to an existing private working directory, `NEW_REPORT_DIR` to a path that does not exist yet, and `ARCHIVE` to the candidate being tested.

```sh
bash platform/macos/verify-darwin-release.sh "$ARCHIVE" "$WORK_PARENT" "$NEW_REPORT_DIR"
```

The script installs into a fresh temporary prefix and exercises PodSandbox lifecycle, workload policy, recovery after owner exit, and the common BusyBox and Redis workloads. It saves a report for each suite and checks for stale session files. The acceptance path uses a locally built or trusted transferred copy. Browser-download launch depends on the target's Gatekeeper policy.

For the GitHub prerelease, use the archive and checksum from the tested build, the matching source and notices for included components, and the release notes. Record the target OS versions tested and retain the local-build instructions for users whose Macs block the download. [GitHub prerelease documentation](https://docs.github.com/en/repositories/releasing-projects-on-github/managing-releases-in-a-repository)

### Included guest source references

| Component | Pinned source and build inputs |
| --- | --- |
| Guest Linux kernel `6.18.56-208-debug` | [Linux 6.18.56 source](https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.18.56.tar.xz) and [Kata 4.3.1 kernel build scripts and config fragments](https://github.com/kata-containers/kata-containers/tree/03cf2ec06a5d302f23af811744f6bcea49988bfb/tools/packaging/kernel). Retain the exact built configuration and applicable build inputs alongside the source. The embedded kernel config SHA-256 is `5fc98a6f93f50a9f7f3165b44301dcee8621ba590063d911fc674a66735b48a2`. |
| Apple guest init (`vminitd`, `vmexec`) | [Apple Containerization 0.57.0 source and license](https://github.com/apple/containerization/tree/0ac42ce27c983074cb4d5f1137ffc2cc862d5338) and its [release build](https://github.com/apple/containerization/actions/runs/44354126217). `prepare-assets.sh` pins the vminit layer digest. Include notices for guest init and its linked dependencies, including the Swift static Linux SDK components used by the release build. |
| OCI runtime | [runc v1.5.3 source and release](https://github.com/opencontainers/runc/releases/tag/v1.5.3). The release includes the `libseccomp` 2.6.1 and `libpathrs` 0.2.6 sources used by the [static release build](https://github.com/opencontainers/runc/blob/v1.5.3/script/release_build.sh). `prepare-assets.sh` pins the ARM64 release binary digest. |

## Preparation evidence

M4 installed an ad hoc ARM64 archive on a second Apple Silicon Mac running macOS 26.3.1 and completed the same workload and recovery suites. [M4 installation results](README.md#m4-installed-bundle-validation)

On 2026-11-28, an Apple M4 on macOS 27.2.1 (build `26B131`, Virtualization.framework `308.2.7`) installed the preview archive with SHA-256 `04d8c08dae7524de1cebe543873faa05800cc79460ca7742eea3c7b20a16cb45`. The installed CLI passed lifecycle, policy with 20 cleanup cycles, and owner-exit recovery. The shared BusyBox and Redis suite passed both exit cases (`23` and `124`) on the same installation after a scoped rerun prompted by the first run's five-minute overall test limit. The temporary install and work directories were removed.
