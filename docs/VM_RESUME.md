# First exec after idle on ARM64

[Issue #171](https://github.com/nautilus-runtime/nautilus/issues/171) followed a 300 s result of 86.19 vs 94.93 ms P95 in [the original experiment](VM_RUNTIME.md#long-idle-decision). Each was a maximum of 12. The clock-corrected repeat on another host did not establish a reporting regression. The historical outlier remains unattributed.

**Decision.** Keep `free_page_reporting` opt-in. With the targeted CLI it saved 41.94 MiB per VM (23.8%, above the 10% floor) after the release. Without the tmpfs allocation it saved only 6.3%. No pair crossed the regression gate. The interval still allows a small slowdown. Do not promise faster resumes from reporting or enable it by default.

## What changed

Four concurrent full-ID commands each called ListContainers. Observing every active VM four times adds work before any command runs. The CLI now asks ContainerStatus for the supplied UUID. It checks the returned ID, falls back to normal resolution on a miss (including UUID-shaped names), and calls ExecSync once. Names and short IDs keep the existing ambiguity checks. There is no daemon, CRI, guest or persistence change.

A separate instrumented run timed one four-way batch per cell after 300 s. Values are means in ms per command. Lookup and ExecSync are daemon spans. Connect, exchange overhead and guest handling are **inside** ExecSync. Exchange subtracts guest handling from the request round trip. Residual includes CLI startup, local RPC transport and scheduling. Periodic observations may overlap these windows.

| CLI / reporting | Lookup | ExecSync | Connect | Exchange | Guest exec | Residual |
|---|---:|---:|---:|---:|---:|---:|
| List / off | 12.14 | 71.12 | 1.06 | 0.38 | 69.62 | 7.44 |
| List / on | 9.87 | 75.39 | 0.85 | 0.33 | 74.16 | 6.87 |
| ID / off | 2.70 | 78.80 | 0.74 | 0.18 | 77.85 | 6.71 |
| ID / on | 2.53 | 77.00 | 0.65 | 0.36 | 75.93 | 6.46 |

This isolates avoidable lookup work. Guest command execution dominates. Diagnostic builds with timers on the daemon and guest agent are excluded from the release measurements.

## Reproduction and evidence

[Raw batches](benchmarks/resume-arm64.jsonl.gz) are gzip JSON Lines in execution order. Each row joins a successful cleanup check to a batch of four distinct new VMs. Run [vm_long_idle.py](../tests/vm_long_idle.py) with the same client, config, pinned image, IPAM directory and daemon unit for each arm, switching only the reporting setting and restarting the test daemon between arms. Use `--count 4 --mode keep` (A) or `--count 4 --mode report` (B), with `--seconds 30 300 300 300 300 300 300 300 300 300 900`, then `--seconds 300 --untouched`. Default workload writes and removes 48 MiB in tmpfs. The untouched control skips both operations. Each observation times the first CLI command including verification. No hot repeats enter the sample.

- dspark-53 replaced memory-constrained dspark-50. ARM64, Linux 7.0.0-1027-nvidia, Cloud Hypervisor 55.0, virtiofsd 1.10, one vCPU and 384 MiB workload plus 128 MiB overhead per VM.
- Cached Node 22.22.0 bookworm-slim digest `sha256:5e22e6fb4448236070fdb260662e49fd58779876855baf95388534475c3dcd11`. Same guest kernel `6220c8a5fca3340de6e0b3b7da5c834d1ff2868c90f2eeb171695ec393df45c6`, RTC-fixed initramfs `282b45f0d3646408b48368b4339ea843d97a827c410fb9a5e2776213ff91cf18` and daemon `ce6ac9dacae442237d07ad8ab4ab33a16ac0fb20cd137b74ff7847c6bb5f2deb` (SHA-256).
- Release CLIs before/after the change on dc25788. Order old1 AB, new1 AB, new2 BA, old2 BA, old3 AB, new3 AB. An unrelated inference service stayed running. Each accepted pair had a stable scheduler PID and less than 1 GiB available-memory range. The service restarted between new1 and new2. This is a shared host.
- Excluded for workload changes on 53: initial old1 and partial new1, one diagnostic block, two more full old1 attempts, one interrupted old1 and one interrupted new2. The latter interruptions occurred after one and five completed batches. Entire affected pairs were discarded before comparison. Smoke tests and tracing trials are excluded. The earlier dspark-50 run stopped under the memory reserve.
- Host floor 36,093 MiB available in 30 s monitoring (required 4 GiB). Memory PSI some increased by at most 544 µs in any accepted pair. No swap, OOM counter unchanged at 47. Raw snapshots include CPU and memory PSI. Zero errors in 576 commands, maximum observed absolute guest clock offset 1 s. Boot ID, live marker, open file descriptor, workspace hash and elapsed time checks passed. All 144 batches returned CRI, VM, workspace, network and IPAM resources to baseline.

## 300 s results after release

Nearest-rank P95 uses the 103rd of 108 observations per cell. Each round has 36 observations. Four concurrent commands share a host, so uncertainty resamples whole batches. Percentile intervals use 5,000 bootstrap draws with replacement of nine batches within each round and arm (Python Random seed 171). Only three rounds limit precision.

| CLI / reporting | P50 ms | P95 ms (95% interval) | Round P95s ms | Mean idle PSS MiB |
|---|---:|---:|---|---:|
| List / off | 74.78 | 89.47 (86.56–90.66) | 89.02, 87.15, 90.66 | 176.43 |
| List / on | 78.94 | 88.91 (85.74–89.79) | 88.91, 89.46, 89.79 | 135.04 |
| ID / off | 71.25 | 84.46 (80.58–87.63) | 84.18, 85.38, 87.63 | 176.39 |
| ID / on | 67.60 | 83.72 (81.30–86.71) | 81.88, 83.72, 86.93 | 134.45 |

Same-build noise is the median of the six absolute round-to-round P95 differences divided by the smaller value, comparing like settings within a CLI. Flag a regression if the median slowdown exceeds both noise and 5% and at least two of three rounds cross both limits.

| Reporting vs default | Paired P95 changes | Median | Noise | Pooled change 95% interval |
|---|---|---:|---:|---:|
| List | −0.13%, +2.65%, −0.96% | −0.13% | 1.41% | −3.97% to +3.14% |
| ID | −2.73%, −1.95%, −0.80% | −1.95% | 3.23% | −7.13% to +5.20% |

Changing only the CLI gave paired P95 changes of −5.44%, −2.02%, −3.34% with reporting off (pooled interval −10.04% to +0.56%) and −7.90%, −6.41%, −3.18% with reporting on (−9.36% to −1.64%). The default interval includes zero.

| CLI / reporting | Commands/s | CLI CPU ms | Service CPU ms | Runnable wait ms | Host faults |
|---|---:|---:|---:|---:|---:|
| List / off | 47.12 | 6.81 | 77.88 | 0.03 | 10.52 |
| List / on | 46.90 | 6.87 | 80.64 | 0.03 | 29.53 |
| ID / off | 50.41 | 6.93 | 73.65 | 0.05 | 7.26 |
| ID / on | 50.52 | 6.86 | 72.49 | 0.03 | 21.98 |

Throughput divides commands by summed batch wall time excluding idle. Other columns are means per command. Service counters cover daemon then alternating VMM and virtiofsd cgroups. Wait sums schedstat delays of surviving threads. Host faults rose with reporting, with zero major faults. Cgroup counters can update late and cannot attribute individual guest refaults or convert them into milliseconds. Neither wait nor faults establish a cause for the earlier tail.

## Controls

Each cell is P50 / P95 in ms for 12 commands. P95 is the maximum. The targeted default 900 s maximum increased, as did the targeted reporting 30 s maximum. Treat these as sparse checks.

| CLI / reporting | 30 s | 900 s | 300 s untouched |
|---|---:|---:|---:|
| List / off | 76.79 / 85.20 | 75.57 / 85.56 | 79.14 / 93.82 |
| List / on | 75.15 / 87.46 | 84.28 / 88.73 | 73.61 / 96.80 |
| ID / off | 68.02 / 81.44 | 67.04 / 99.86 | 70.65 / 75.42 |
| ID / on | 69.93 / 88.20 | 73.98 / 84.03 | 75.68 / 89.77 |
