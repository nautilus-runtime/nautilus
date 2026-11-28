import Foundation

private enum PilotAction: String, Decodable {
    case test, ascending, descending, unique
}

private struct PilotRequest: Decodable {
    let tool: PilotAction
}

private let pilotRedis = #"""
    redis() {
        printf '%s\r\nQUIT\r\n' "$1" | nc -w 1 127.0.0.1 6379 | tr -d '\r'
    }
    """#

private func emitPilot(_ event: [String: String]) throws {
    let data = try JSONEncoder().encode(event)
    try FileHandle.standardOutput.write(contentsOf: data + Data([10]))
}

func runAgentPilot(_ args: [String]) async throws {
    guard args.count == 4, let desired = PilotAction(rawValue: args[3]), desired != .test else {
        throw ProbeError("Usage: nautilus-pod-probe agent-pilot ASSETS WORK_PARENT ascending|descending|unique")
    }
    let assets = URL(fileURLWithPath: args[1], isDirectory: true)
    let parent = URL(fileURLWithPath: args[2], isDirectory: true)
    let finishedID = try await withHostSession(in: parent) { work in
        let input = work.appendingPathComponent("input.txt")
        try Data("kiwi\npear\napple\npear\n".utf8).write(to: input)
        let members = [
            SandboxContainer(id: "db", image: acceptanceRedis, arguments: [
                "/usr/local/bin/redis-server", "--bind", "127.0.0.1", "--save", "", "--appendonly", "no",
            ]),
            SandboxContainer(id: "worker", image: acceptanceBusyBox, arguments: ["/bin/sleep", "900"]),
        ]
        let sandbox = try await PodSandbox.create(
            assetsDirectory: assets,
            workParent: work,
            containers: members,
            configurePod: { directory, config in
                config.volumes = try SandboxFiles.prepareVolumes(in: directory, inputFile: input)
            },
            configureContainer: { _, config in applyWorkloadPolicy(to: &config, hasInput: true) }
        )
        return try await withSandbox(sandbox) {
            try await sandbox.start(container: "db")
            try await sandbox.start(container: "worker")
            let setup = pilotRedis + "\n" + #"""
                test "$(ls /sys/class/net)" = lo
                test -z "$(ip route show default)"
                cd /workspace
                case "$1" in
                    ascending)  LC_ALL=C sort /input/file ;;
                    descending) LC_ALL=C sort -r /input/file ;;
                    unique)     LC_ALL=C sort -u /input/file ;;
                    *) exit 2 ;;
                esac > expected
                for attempt in 1 2 3 4 5; do
                    response=$(redis 'SET mode raw') || true
                    if printf '%s\n' "$response" | grep -q '^+OK$'; then
                        cat /proc/sys/kernel/random/boot_id
                        exit 0
                    fi
                    sleep 1
                done
                exit 1
                """#
            let bootID = try await sandboxCommand(sandbox, member: "worker", ["/bin/sh", "-ec", setup, "setup", desired.rawValue])
            guard UUID(uuidString: bootID) != nil else { throw ProbeError("Pilot received an invalid boot ID") }
            try emitPilot(["event": "ready", "sandbox_id": sandbox.id, "boot_id": bootID, "workspace": "/workspace"])

            var passed = false
            var edited = false
            for _ in 0..<8 {
                guard let line = readLine(), line.utf8.count <= 4096 else { break }
                let request = try JSONDecoder().decode(PilotRequest.self, from: Data(line.utf8))
                let command: String
                switch request.tool {
                case .test:
                    command = #"""
                        cd /workspace
                        mode=$(redis 'GET mode' | sed -n '2p')
                        case "$mode" in
                            raw)        cat /input/file ;;
                            ascending)  LC_ALL=C sort /input/file ;;
                            descending) LC_ALL=C sort -r /input/file ;;
                            unique)     LC_ALL=C sort -u /input/file ;;
                            *) exit 2 ;;
                        esac > actual
                        if cmp -s actual expected; then
                            echo PASS
                        else
                            echo FAIL
                            echo Expected; cat expected
                            echo Actual; cat actual
                        fi
                        """#
                case .ascending, .descending, .unique:
                    command = #"""
                        result=$(redis "SET mode $1")
                        printf '%s\n' "$result" | grep -q '^+OK$'
                        printf 'Redis mode: %s\n' "$1"
                        """#
                    edited = true
                }
                let output = try await sandboxCommand(
                    sandbox, member: "worker", ["/bin/sh", "-ec", pilotRedis + "\n" + command, "pilot", request.tool.rawValue]
                )
                let currentBoot = try await sandboxCommand(sandbox, member: "worker", ["cat", "/proc/sys/kernel/random/boot_id"])
                guard currentBoot == bootID else { throw ProbeError("Pilot tool changed guest identity") }
                try emitPilot(["event": "tool", "tool": request.tool.rawValue, "output": output, "boot_id": currentBoot])
                if request.tool == .test && output == "PASS" && edited {
                    passed = true
                    break
                }
            }
            guard passed else { throw ProbeError("Pilot ended without a verified repair") }
            return sandbox.id
        }
    }
    try emitPilot(["event": "cleanup", "sandbox_id": finishedID])
}
