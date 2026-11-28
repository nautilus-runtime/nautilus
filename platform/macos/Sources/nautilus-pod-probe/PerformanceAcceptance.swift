import Foundation

private struct PerformanceEvent: Encodable {
    let event: String
    let timestamp_ms: Double
    let session_path: String
    let concurrency: Int?
    let wave: Int?
    var cache_path: String?
    var prepare_ms: Double?
    var sandbox_id: String?
    var sandbox_path: String?
    var boot_id: String?
    var cold_ms: Double?
    var hot_exec_ms: Double?
    var cleanup_ms: Double?
    var wave_cold_ms: Double?
    var wave_cleanup_ms: Double?
    var sandbox_count: Int?
}

private struct PerformanceLog: Sendable {
    let started = ContinuousClock.now
    let session: URL

    func emit(
        _ phase: String, concurrency: Int? = nil, wave: Int? = nil,
        fields: (inout PerformanceEvent) -> Void = { _ in }
    ) throws {
        var event = PerformanceEvent(
            event: phase, timestamp_ms: performanceMilliseconds(since: started),
            session_path: session.path, concurrency: concurrency, wave: wave
        )
        fields(&event)
        let encoded = try JSONEncoder().encode(event)
        try FileHandle.standardOutput.write(contentsOf: encoded + Data([0x0a]))
    }
}

private struct LiveBenchmarkSandbox: Sendable {
    let sandbox: PodSandbox
    let bootID: UUID
    let readyAt: ContinuousClock.Instant
    let coldMilliseconds: Double
    let hotMilliseconds: Double
}

private func performanceMilliseconds(
    since start: ContinuousClock.Instant, through end: ContinuousClock.Instant = .now
) -> Double {
    let components = start.duration(to: end).components
    return Double(components.seconds) * 1_000 + Double(components.attoseconds) / 1e15
}

func benchmark(_ args: [String]) async throws {
    guard (3...4).contains(args.count) else {
        throw ProbeError("Usage: nautilus-pod-probe benchmark ASSETS WORK_PARENT [WAVES]")
    }
    let waves = args.count == 4 ? Int(args[3]) : 10
    guard let waves, (1...100).contains(waves) else {
        throw ProbeError("Benchmark waves must be between 1 and 100")
    }

    let assets = URL(fileURLWithPath: args[1], isDirectory: true)
    let work = URL(fileURLWithPath: args[2], isDirectory: true)
    let workload = SandboxContainer(id: "bench", image: acceptanceBusyBox, arguments: ["/bin/sleep", "3600"])
    let log = try await withHostSession(in: work) { session in
        let log = PerformanceLog(session: session)
        let images = try ImagePreparation(assetsDirectory: assets, workParent: session)
        do {
            try await prepareBenchmarkImages(images, workload: workload, log: log)
            // Let the host sampler observe the cache without a live guest before each measured wave.
            try await Task.sleep(for: .milliseconds(600))
            var sandboxIDs = Set<String>()
            var bootIDs = Set<UUID>()
            for size in [1, 4, 8] {
                for wave in 1...waves {
                    let guests = try await runBenchmarkWave(
                        concurrency: size, wave: wave, assets: assets,
                        workload: workload, images: images, log: log
                    )
                    for guest in guests {
                        guard sandboxIDs.insert(guest.sandbox.id).inserted, bootIDs.insert(guest.bootID).inserted else {
                            throw ProbeError("A benchmark wave reused a sandbox ID or guest boot ID")
                        }
                    }
                    try await Task.sleep(for: .milliseconds(600))
                }
            }
        } catch {
            let failure = error
            do {
                try await images.remove()
            } catch {
                throw SandboxCleanupError("Benchmark failed: \(failure). Image cache cleanup failed: \(error)")
            }
            throw failure
        }
        try await images.remove()
        return log
    }
    try log.emit("benchmark_end") { $0.sandbox_count = 13 * waves }
}

private func prepareBenchmarkImages(
    _ images: ImagePreparation, workload: SandboxContainer, log: PerformanceLog
) async throws {
    let start = ContinuousClock.now
    try log.emit("prepare_start") { $0.cache_path = images.cacheDirectory.path }
    let temporary = log.session.appendingPathComponent("prewarm", isDirectory: true)
    try FileManager.default.createDirectory(
        at: temporary, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700]
    )
    _ = try await images.materialize([workload], in: temporary)
    try FileManager.default.removeItem(at: temporary)
    try log.emit("prepare_end") {
        $0.cache_path = images.cacheDirectory.path
        $0.prepare_ms = performanceMilliseconds(since: start)
    }
}

private func startBenchmarkSandbox(
    assets: URL, work: URL, workload: SandboxContainer, images: ImagePreparation
) async throws -> LiveBenchmarkSandbox {
    try Task.checkCancellation()
    let requested = ContinuousClock.now
    let sandbox = try await PodSandbox.create(
        assetsDirectory: assets, workParent: work, containers: [workload], preparation: images,
        configurePod: { directory, config in
            config.volumes = try SandboxFiles.prepareVolumes(in: directory, inputFile: nil)
        },
        configureContainer: { _, config in applyWorkloadPolicy(to: &config, hasInput: false) }
    )
    do {
        try await sandbox.start(container: workload.id)
        let command = ["/bin/cat", "/proc/sys/kernel/random/boot_id"]
        let identity = try await sandboxCommand(sandbox, member: workload.id, command)
        let ready = ContinuousClock.now
        let repeated = try await sandboxCommand(sandbox, member: workload.id, command)
        let hotMilliseconds = performanceMilliseconds(since: ready)
        guard let bootID = UUID(uuidString: identity), repeated == identity else {
            throw ProbeError("Sandbox \(sandbox.id) returned inconsistent guest boot IDs")
        }
        try Task.checkCancellation()
        return LiveBenchmarkSandbox(
            sandbox: sandbox, bootID: bootID, readyAt: ready,
            coldMilliseconds: performanceMilliseconds(since: requested, through: ready),
            hotMilliseconds: hotMilliseconds
        )
    } catch {
        let failure = error
        do {
            try await sandbox.remove()
        } catch {
            throw SandboxCleanupError("Sandbox \(sandbox.id) startup failed: \(failure). Cleanup failed: \(error)")
        }
        throw failure
    }
}

private func runBenchmarkWave(
    concurrency: Int, wave: Int, assets: URL,
    workload: SandboxContainer, images: ImagePreparation, log: PerformanceLog
) async throws -> [LiveBenchmarkSandbox] {
    let started = ContinuousClock.now
    try log.emit("wave_start", concurrency: concurrency, wave: wave)
    var guests: [LiveBenchmarkSandbox] = []
    var failures: [Error] = []
    await withTaskGroup(of: Result<LiveBenchmarkSandbox, Error>.self) { group in
        for _ in 0..<concurrency {
            group.addTask {
                do {
                    return .success(try await startBenchmarkSandbox(
                        assets: assets, work: log.session, workload: workload, images: images
                    ))
                } catch {
                    return .failure(error)
                }
            }
        }
        for await result in group {
            do {
                let guest = try result.get()
                guests.append(guest)
                try log.emit("sandbox_live", concurrency: concurrency, wave: wave) {
                    $0.sandbox_id = guest.sandbox.id
                    $0.sandbox_path = guest.sandbox.workDirectory.path
                    $0.boot_id = guest.bootID.uuidString.lowercased()
                    $0.cold_ms = guest.coldMilliseconds
                    $0.hot_exec_ms = guest.hotMilliseconds
                }
            } catch {
                failures.append(error)
            }
        }
    }
    let waveCold = guests.map { performanceMilliseconds(since: started, through: $0.readyAt) }.max()
    if failures.isEmpty {
        do {
            try log.emit("wave_live", concurrency: concurrency, wave: wave) {
                $0.wave_cold_ms = waveCold
                $0.sandbox_count = guests.count
            }
            // Keep all guests live for one telemetry sampling interval outside measured latencies.
            try await Task.sleep(for: .seconds(1))
        } catch {
            failures.append(error)
        }
    }

    do {
        try log.emit("wave_cleanup_start", concurrency: concurrency, wave: wave)
    } catch {
        failures.append(error)
    }
    let cleanupStarted = ContinuousClock.now
    let allStopped = await withTaskGroup(
        of: Result<(LiveBenchmarkSandbox, Double, ContinuousClock.Instant), Error>.self
    ) { group in
        for guest in guests {
            group.addTask {
                let started = ContinuousClock.now
                do {
                    try await guest.sandbox.remove()
                    let stopped = ContinuousClock.now
                    return .success((guest, performanceMilliseconds(since: started, through: stopped), stopped))
                } catch {
                    return .failure(error)
                }
            }
        }
        var latest = cleanupStarted
        for await result in group {
            do {
                let (guest, elapsed, stopped) = try result.get()
                latest = max(latest, stopped)
                try log.emit("sandbox_cleanup", concurrency: concurrency, wave: wave) {
                    $0.sandbox_id = guest.sandbox.id
                    $0.sandbox_path = guest.sandbox.workDirectory.path
                    $0.cleanup_ms = elapsed
                }
            } catch {
                failures.append(error)
            }
        }
        return latest
    }
    if let failure = failures.first(where: { $0 is SandboxCleanupError }) ?? failures.first {
        throw failure
    }
    try log.emit("wave_end", concurrency: concurrency, wave: wave) {
        $0.wave_cold_ms = waveCold
        $0.wave_cleanup_ms = performanceMilliseconds(since: cleanupStarted, through: allStopped)
        $0.sandbox_count = guests.count
    }
    return guests
}
