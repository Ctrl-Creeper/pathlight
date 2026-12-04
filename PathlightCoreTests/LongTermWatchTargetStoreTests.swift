import XCTest
@testable import PathlightCore

final class LongTermWatchTargetStoreTests: XCTestCase {
    func testNewWatchDefaultsRecordOneKilobyteChangesEveryFiveSeconds() {
        XCTAssertEqual(LongTermWatchTargetOptions.default.minimumRecordedByteDelta, 1_024)
        XCTAssertEqual(LongTermWatchTargetOptions.default.monitorLatency, 5)
        XCTAssertEqual(DiskActivityAggregationOptions.shortTermDefault.minimumRecordedByteDelta, 1_024)
    }

    func testLegacyTargetWithoutLatencyKeepsThePreviousThirtySecondBehavior() throws {
        let data = Data(
            """
            {
              "minimumRecordedByteDelta": 10485760,
              "aggregationWindow": 300,
              "recordsFileNames": true
            }
            """.utf8
        )

        let options = try JSONDecoder().decode(LongTermWatchTargetOptions.self, from: data)

        XCTAssertEqual(options.minimumRecordedByteDelta, 10 * 1_024 * 1_024)
        XCTAssertEqual(options.monitorLatency, 30)
    }

    func testPersistedLatencyBelowTheWatcherLimitIsClamped() throws {
        let data = Data(
            """
            {
              "minimumRecordedByteDelta": 1024,
              "aggregationWindow": 300,
              "recordsFileNames": true,
              "monitorLatency": 0
            }
            """.utf8
        )

        let options = try JSONDecoder().decode(LongTermWatchTargetOptions.self, from: data)

        XCTAssertEqual(options.monitorLatency, 0.25)
    }

    func testPersistedLatencyAboveTheWatcherLimitIsClamped() throws {
        let data = Data(
            """
            {
              "minimumRecordedByteDelta": 1024,
              "aggregationWindow": 300,
              "recordsFileNames": true,
              "monitorLatency": 999999
            }
            """.utf8
        )

        let options = try JSONDecoder().decode(LongTermWatchTargetOptions.self, from: data)

        XCTAssertEqual(options.monitorLatency, 300)
    }

    func testUserDefaultsPersistenceRoundTripsTargets() {
        let defaults = makeIsolatedLongTermWatchDefaults()
        let persistence = UserDefaultsLongTermWatchTargetPersistence(defaults: defaults)
        let target = LongTermWatchTarget(
            rootPath: URL(filePath: "/Users/example/Downloads", directoryHint: .isDirectory),
            isEnabled: true,
            options: LongTermWatchTargetOptions(
                minimumRecordedByteDelta: 512 * 1_024,
                aggregationWindow: 120,
                recordsFileNames: false,
                monitorLatency: 7
            ),
            baseline: ActivityBaselineSnapshot(
                rootPath: URL(filePath: "/Users/example/Downloads", directoryHint: .isDirectory),
                capturedAt: Date(timeIntervalSince1970: 100),
                allocatedSize: 2_048,
                measuredItemCount: 3,
                unreadableItemCount: 1
            ),
            checkpoint: LongTermWatchCheckpoint(
                eventID: 42,
                recordedAt: Date(timeIntervalSince1970: 120),
                hasHistoryGap: false
            )
        )

        persistence.saveTargets([target])

        XCTAssertEqual(persistence.loadTargets(), [target])
        XCTAssertEqual(persistence.loadTargets().first?.options.monitorLatency, 7)
    }

    func testStoreUpsertsDeduplicatesAndPersistsTargets() {
        let first = LongTermWatchTarget(rootPath: URL(filePath: "/watched/first", directoryHint: .isDirectory))
        let duplicate = LongTermWatchTarget(rootPath: URL(filePath: "/watched/first", directoryHint: .isDirectory), isEnabled: false)
        let second = LongTermWatchTarget(rootPath: URL(filePath: "/watched/second", directoryHint: .isDirectory))
        let persistence = RecordingLongTermWatchTargetPersistence(targets: [first])
        let store = LongTermWatchTargetStore(persistence: persistence)

        let updatedTargets = store.upsert(duplicate, currentTargets: [first, second])

        XCTAssertEqual(updatedTargets, [duplicate, second])
        XCTAssertEqual(persistence.savedTargets, [[duplicate, second]])
    }

    func testStoreUpdatesEnabledState() {
        let enabled = LongTermWatchTarget(rootPath: URL(filePath: "/watched/downloads", directoryHint: .isDirectory))
        let persistence = RecordingLongTermWatchTargetPersistence(targets: [enabled])
        let store = LongTermWatchTargetStore(persistence: persistence)

        let updatedTargets = store.setEnabled(
            false,
            forRootPath: enabled.rootPath,
            currentTargets: [enabled]
        )

        XCTAssertEqual(updatedTargets.first?.isEnabled, false)
        XCTAssertEqual(persistence.savedTargets, [updatedTargets])
    }

    func testStoreUpdatesCheckpoint() {
        let target = LongTermWatchTarget(rootPath: URL(filePath: "/watched/downloads", directoryHint: .isDirectory))
        let persistence = RecordingLongTermWatchTargetPersistence(targets: [target])
        let store = LongTermWatchTargetStore(persistence: persistence)
        let checkpoint = LongTermWatchCheckpoint(
            eventID: 99,
            recordedAt: Date(timeIntervalSince1970: 200),
            hasHistoryGap: true
        )

        let updatedTargets = store.updateCheckpoint(
            checkpoint,
            forRootPath: target.rootPath,
            currentTargets: [target]
        )

        XCTAssertEqual(updatedTargets.first?.checkpoint, checkpoint)
        XCTAssertEqual(persistence.savedTargets, [updatedTargets])
    }

    func testSaveTargetsEncodingFailurePreservesPreviouslySavedTargets() {
        let defaults = makeIsolatedLongTermWatchDefaults()
        let persistence = UserDefaultsLongTermWatchTargetPersistence(defaults: defaults)
        let validTarget = LongTermWatchTarget(
            rootPath: URL(filePath: "/Users/example/Documents", directoryHint: .isDirectory)
        )
        persistence.saveTargets([validTarget])

        let unencodableTarget = LongTermWatchTarget(
            rootPath: URL(filePath: "/Users/example/Invalid", directoryHint: .isDirectory),
            options: LongTermWatchTargetOptions(
                minimumRecordedByteDelta: 1_024,
                aggregationWindow: .nan,
                recordsFileNames: true
            )
        )
        persistence.saveTargets([unencodableTarget])

        XCTAssertNotNil(persistence.lastPersistenceError)
        XCTAssertEqual(persistence.loadTargets(), [validTarget])
    }

    func testLoadTargetsDecodingFailureBacksUpRawData() {
        let defaults = makeIsolatedLongTermWatchDefaults()
        let persistence = UserDefaultsLongTermWatchTargetPersistence(defaults: defaults)
        let corrupted = Data("{ broken json".utf8)
        defaults.set(corrupted, forKey: UserDefaultsLongTermWatchTargetPersistence.Key.targets)

        XCTAssertEqual(persistence.loadTargets(), [])
        XCTAssertNotNil(persistence.lastPersistenceError)
        XCTAssertEqual(
            defaults.data(forKey: UserDefaultsLongTermWatchTargetPersistence.Key.corruptedTargetsBackup),
            corrupted
        )
    }

    func testAdvanceRecordsGenerationRefusesToOverwriteMalformedWatchesJSON() throws {
        let directory = FileManager.default.temporaryDirectory
            .appending(path: "pathlight-protection-\(UUID().uuidString)", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }

        let watchesURL = directory.appending(path: "watches.json")
        let malformed = Data("{ malformed".utf8)
        try malformed.write(to: watchesURL)

        XCTAssertThrowsError(
            try ActivityStorageFileProtection.advanceRecordsGenerationWhileLocked(in: directory)
        )
        XCTAssertEqual(try Data(contentsOf: watchesURL), malformed)
    }

    func testAdvanceRecordsGenerationCreatesWatchesJSONWhenMissing() throws {
        let directory = FileManager.default.temporaryDirectory
            .appending(path: "pathlight-protection-\(UUID().uuidString)", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }

        try ActivityStorageFileProtection.advanceRecordsGenerationWhileLocked(in: directory)

        let watchesURL = directory.appending(path: "watches.json")
        let data = try Data(contentsOf: watchesURL)
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        XCTAssertEqual((object["records_epoch"] as? NSNumber)?.uint64Value, 1)
    }
}

private final class RecordingLongTermWatchTargetPersistence: LongTermWatchTargetPersisting {
    var targets: [LongTermWatchTarget]
    var savedTargets: [[LongTermWatchTarget]] = []
    var didClear = false

    init(targets: [LongTermWatchTarget] = []) {
        self.targets = targets
    }

    func loadTargets() -> [LongTermWatchTarget] {
        targets
    }

    func saveTargets(_ targets: [LongTermWatchTarget]) {
        self.targets = targets
        savedTargets.append(targets)
    }

    func clearTargets() {
        didClear = true
        targets = []
    }
}

private func makeIsolatedLongTermWatchDefaults(
    file: StaticString = #filePath,
    line: UInt = #line
) -> UserDefaults {
    let suiteName = "PathlightLongTermWatchTests.\(UUID().uuidString)"
    guard let defaults = UserDefaults(suiteName: suiteName) else {
        XCTFail("Could not create isolated UserDefaults suite.", file: file, line: line)
        return .standard
    }

    defaults.removePersistentDomain(forName: suiteName)
    return defaults
}
