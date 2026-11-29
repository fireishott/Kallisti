import Foundation
import Observation

// MARK: - Daemon store

/// Owns the one Eris daemon this device talks to: pairing, the token/base-URL
/// pair, and the sensor upload pipeline. It does NOT own UI models - the 0.4.0
/// stores reach the transport through `ErisHeraldClient` (via
/// `clientForPairedDaemon()`).
@MainActor
@Observable
final class ErisDaemonStore {

    /// The one store the app uses. Pairing lives in this object's memory, so a
    /// second instance is a second phone that has never paired: that is why the
    /// approvals sheet said "this phone is not paired with a daemon" on a phone
    /// that was paired and chatting.
    static let shared = ErisDaemonStore()
    enum Phase: Equatable {
        case unpaired
        case connecting
        case paired(URL)
    }

    private(set) var phase: Phase = .unpaired
    private(set) var failure: String?
    private(set) var failureCode: String?
    private(set) var notice: String?
    private(set) var isVerifying = false
    /// The durable sensor upload pipeline for the paired daemon.
    private(set) var sensorUpload: SensorUploadService?

    var addressText: String
    var codeText: String
    var deviceName: String

    private let tokenStore: any ErisTokenStoring
    private let defaults: UserDefaults
    private let session: URLSession

    private enum DefaultsKey {
        static let baseURL = "eris.daemon.baseURL"
        static let lastSession = "eris.daemon.lastSessionID"
    }

    init(
        tokenStore: (any ErisTokenStoring)? = nil,
        defaults: UserDefaults = .standard,
        session: URLSession = .shared,
        deviceName: String = "Kallisti"
    ) {
        self.tokenStore = tokenStore ?? KeychainErisTokenStore()
        self.defaults = defaults
        self.session = session
        self.deviceName = deviceName
        self.addressText = defaults.string(forKey: DefaultsKey.baseURL) ?? ""
        self.codeText = ""
    }

    // MARK: Derived state

    var pairedBaseURL: URL? {
        if case .paired(let url) = phase { return url }
        return nil
    }

    var isBusy: Bool {
        phase == .connecting || isVerifying
    }

    var hasStoredDaemon: Bool {
        pairedBaseURL != nil || !addressText.isEmpty
    }

    /// A transport for the paired daemon, or nil when none is paired. Callers
    /// share the store's token store, so a refresh is one piece of state.
    func clientForPairedDaemon() -> ErisClient? {
        guard let baseURL = pairedBaseURL else { return nil }
        return makeClient(baseURL: baseURL)
    }

    // MARK: Launch

    func start() async {
        if case .paired = phase { return }
        do {
            guard let stored = try await tokenStore.load() else { return }
            remember(address: stored.baseURL)
            attach(stored.baseURL)
            await verify(stored: stored)
        } catch {
            record(error)
        }
    }

    private func verify(stored: ErisStoredTokens) async {
        isVerifying = true
        defer { isVerifying = false }

        let client = makeClient(baseURL: stored.baseURL)
        do {
            if let sessionID = defaults.string(forKey: DefaultsKey.lastSession), !sessionID.isEmpty {
                _ = try await client.session(sessionID: sessionID)
            } else {
                _ = try await client.refresh()
            }
            notice = nil
        } catch let error as ErisError {
            if error.isUnauthorized {
                await dropStoredPair()
                failure = "the pairing expired: \(error.errorDescription ?? "unauthorized")"
                failureCode = error.code
            } else {
                notice = error.errorDescription
            }
        } catch {
            notice = error.localizedDescription
        }
    }

    // MARK: Pairing

    func pair(payload: String) async {
        do {
            let pairing = try ErisPairing(payload: payload)
            await pair(with: pairing)
        } catch let error as ErisPairingError {
            clearFailure()
            failure = error.errorDescription
        } catch {
            clearFailure()
            failure = error.localizedDescription
        }
    }

    func pairFromFields() async {
        do {
            let pairing = try ErisPairing(
                baseURLString: Self.normalizedAddress(addressText),
                code: codeText
            )
            await pair(with: pairing)
        } catch let error as ErisPairingError {
            clearFailure()
            failure = error.errorDescription
        } catch {
            clearFailure()
            failure = error.localizedDescription
        }
    }

    nonisolated static func normalizedAddress(_ text: String) -> String {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return trimmed }
        guard !trimmed.contains("://") else { return trimmed }
        return "http://" + trimmed
    }

    private func pair(with pairing: ErisPairing) async {
        clearFailure()
        notice = nil
        phase = .connecting
        let client = makeClient(baseURL: pairing.baseURL)
        do {
            _ = try await client.pair(code: pairing.code, deviceName: deviceName)
            remember(address: pairing.baseURL)
            codeText = ""
            attach(pairing.baseURL)
        } catch {
            phase = .unpaired
            record(error)
        }
    }

    func forget() async {
        await dropStoredPair()
        notice = nil
        addressText = ""
        codeText = ""
    }

    // MARK: Session memory

    func noteSession(_ sessionID: String) {
        guard !sessionID.isEmpty else { return }
        defaults.set(sessionID, forKey: DefaultsKey.lastSession)
    }

    /// The session this device last wrote into, if one was ever recorded.
    ///
    /// The daemon keys a session to one device and reports its turns as a list,
    /// so this id is what lets the chat ask "is anything of mine still running"
    /// without naming a job. `nil` means nothing has been queued yet, which is
    /// not the same as "nothing is running".
    var lastSessionID: String? {
        let raw = defaults.string(forKey: DefaultsKey.lastSession) ?? ""
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    // MARK: Wiring

    /// Move to paired and start the sensor pipeline for that daemon.
    private func attach(_ baseURL: URL) {
        let client = makeClient(baseURL: baseURL)

        // 1.8.0 forward port: the 1.6.0 SensorUploadService speaks the legacy
        // RelayAPIClient, not ErisClient. Sensor upload stays off until the
        // uploader grows an Eris transport; pairing and chat do not depend on it.
        _ = client
        sensorUpload = nil

        phase = .paired(baseURL)
    }

    private func dropStoredPair() async {
        await tokenStore.clear()
        defaults.removeObject(forKey: DefaultsKey.lastSession)
        defaults.removeObject(forKey: DefaultsKey.baseURL)
        sensorUpload?.stop()
        sensorUpload = nil
        phase = .unpaired
    }

    private func makeClient(baseURL: URL) -> ErisClient {
        ErisClient(baseURL: baseURL, tokenStore: tokenStore, session: session)
    }

    private func remember(address url: URL) {
        let text = url.absoluteString
        defaults.set(text, forKey: DefaultsKey.baseURL)
        addressText = text
    }

    // MARK: Failures

    private func record(_ error: any Error) {
        guard let erisError = error as? ErisError else {
            failure = error.localizedDescription
            failureCode = nil
            return
        }
        failure = erisError.errorDescription
        failureCode = erisError.code
    }

    private func clearFailure() {
        failure = nil
        failureCode = nil
    }
}
