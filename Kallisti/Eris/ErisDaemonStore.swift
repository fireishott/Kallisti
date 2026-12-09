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

    /// Confirm the stored pair still works, without destroying it over a blip.
    ///
    /// The VPN link is not up the instant the app launches. A single attempt that fails
    /// because the tunnel has not finished coming up used to be indistinguishable from a
    /// pair the daemon had rejected, and the app answered the first case by discarding
    /// credentials - so a two-second window at launch cost a pairing.
    ///
    /// Two changes, both about not treating "cannot reach" as "not welcome":
    ///
    /// - A transport failure is retried a few times with a short backoff, which covers a
    ///   tunnel still settling.
    /// - A 401 no longer wipes everything. The daemon retires a refresh token when it
    ///   answers, so a 401 here can mean the replacement was lost in transit rather than
    ///   that the device was cut off. Destroying the pair is irreversible and turns a
    ///   recoverable state into a re-pair, so the tokens are cleared but the address and
    ///   the conversation history are kept - re-pairing is then one code, not a search
    ///   for the host again.
    private func verify(stored: ErisStoredTokens) async {
        isVerifying = true
        defer { isVerifying = false }

        let client = makeClient(baseURL: stored.baseURL)
        var lastError: ErisError?
        for attempt in 0..<Self.verifyAttempts {
            do {
                if let sessionID = defaults.string(forKey: DefaultsKey.lastSession), !sessionID.isEmpty {
                    _ = try await client.session(sessionID: sessionID)
                } else {
                    _ = try await client.refresh()
                }
                notice = nil
                return
            } catch let error as ErisError {
                lastError = error
                // A 401 is the daemon answering. Retrying it cannot help; every other
                // failure is the link, and the link is worth waiting for.
                if error.isUnauthorized { break }
                if attempt < Self.verifyAttempts - 1 {
                    try? await Task.sleep(for: .milliseconds(Self.verifyBackoffMs(attempt)))
                }
            } catch {
                lastError = nil
                if attempt < Self.verifyAttempts - 1 {
                    try? await Task.sleep(for: .milliseconds(Self.verifyBackoffMs(attempt)))
                }
            }
        }

        if let error = lastError, error.isUnauthorized {
            await expirePairing(reason: error.errorDescription ?? "unauthorized", code: error.code)
        } else if let error = lastError {
            // Unreachable is a state to report, not a pairing to throw away. The pair is
            // still on disk and the next attempt - or the next launch - will use it.
            notice = error.errorDescription
        } else {
            notice = "the daemon did not answer"
        }
    }

    /// How many times launch verification tries before believing the answer.
    static let verifyAttempts = 3

    /// Backoff between those attempts: 400ms, then 1200ms.
    ///
    /// Short on purpose. This runs at launch while the screen is waiting, and the case it
    /// is covering is a tunnel that is seconds from being usable, not one that is minutes
    /// away.
    static func verifyBackoffMs(_ attempt: Int) -> Int {
        400 * (2 * attempt + 1)
    }

    /// Clear the credentials but keep where the daemon is.
    ///
    /// `forget()` is the operator saying "not this daemon" and clears everything.
    /// This is the daemon saying "not this token", and the useful thing to keep is the
    /// address: the pair is one code away, and making the operator find the host again
    /// is the part that actually costs them.
    private func expirePairing(reason: String, code: String?) async {
        await tokenStore.clear()
        defaults.removeObject(forKey: DefaultsKey.lastSession)
        sensorUpload?.stop()
        sensorUpload = nil
        if let kept = defaults.string(forKey: DefaultsKey.baseURL), !kept.isEmpty {
            addressText = kept
        }
        phase = .unpaired
        failure = "the pairing expired: \(reason)"
        failureCode = code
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
