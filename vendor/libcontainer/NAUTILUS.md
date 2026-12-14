# Nautilus integration

This directory contains the library source, normalized Cargo manifest and tests from the crates.io release of libcontainer 0.8.0. Its license is Apache-2.0. libcgroups comes directly from crates.io. [Upstream release](https://github.com/youki-dev/youki/releases/tag/v0.8.0)

Nautilus preserves the original OCI seccomp profile, masked and read-only paths, rootfs propagation and resource settings in `src/container/tenant_builder.rs` when building a process for CRI exec. [Upstream seccomp fix under review](https://github.com/youki-dev/youki/pull/3799)

In `src/container/container_delete.rs`, retry an owned cgroup v2 directory that remains busy after libcgroups has signalled its processes and exhausted its deletion attempts. [Nautilus issue #57](https://github.com/nautilus-runtime/nautilus/issues/57)

In `src/process/container_{intermediate,main}_process.rs`, report a failed tenant setup through the main channel before InitReady. Skip the duplicate write to the unread notify pipe, close channel descriptors and reap both owned children before returning the error. This allows the PID namespace to exit after a denied ExecSync. After InitReady the main sender is closed and the notify pipe still carries exec errors. Check with `tests/native_security_acceptance.py`.

A foreground tenant can exit before sending ExecFailed when its PTY closes during setup. Handle a broken init channel before InitReady with the same scoped cleanup. Check repeated failed terminal launches with `tests/native_exec_cgroup_acceptance.py`.

In `src/notify_socket.rs`, bind and connect through a pinned directory descriptor under `/proc/self/fd`. Concurrent tenant launches must never change the daemon working directory. In `src/container/tenant_builder.rs`, unlink the used socket and reap an owned child if its startup notification fails.

In `src/process/fork.rs`, use libc fork for the intermediate child so glibc resets allocator locks after a multithreaded fork. The single-threaded intermediate still creates the final process with `CLONE_PARENT`.

In `src/container/tenant_builder.rs`, join the init user namespace for mapped workloads. Fail exec if the requested namespace is missing. Check with `tests/native_userns_acceptance.py`.

Recheck these changes when updating libcontainer.
