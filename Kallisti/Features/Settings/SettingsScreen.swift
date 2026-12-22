import AVFoundation
import SwiftUI
import UIKit

struct SettingsScreen: View {
    @Environment(\.dismiss) private var dismiss
    @Environment(\.openURL) private var openURL
    @Environment(AppContainer.self) private var container
    @Environment(AppSessionStore.self) private var sessionStore
    @Environment(ChatStore.self) private var chatStore
    @Environment(ModelStore.self) private var modelStore
    @Environment(KallistiHostStore.self) private var hostStore
    @Environment(PairingStore.self) private var pairingStore
    @Environment(PermissionsStore.self) private var permissionsStore
    @Environment(SettingsStore.self) private var settingsStore
    @Environment(TabRouter.self) private var router

    @State private var speechModel = ""
    /// The model the daemon reported as current when the list was loaded. Kept
    /// apart from `speechModel` so a pick from the wide catalogue does not
    /// silently become a "voice model" on the next render.
    @State private var speechCurrentModel = ""
    @State private var speechDefaultModel = ""
    /// The daemon's whole provisioned catalogue. Most of it is chat models,
    /// which is why it lives behind the disclosure group rather than the picker.
    @State private var speechModels: [String] = []
    /// The optional `voice_models` field. Daemons that predate it send nothing,
    /// and the picker then offers only the current and default model.
    @State private var speechVoiceModels: [String] = []
    @State private var speechError: String?
    @State private var speechModelsLoaded = false
    /// The daemon's speech engine and the engines it offers. Kept apart from
    /// the voice model: the engine decides where speech runs, the model decides
    /// what it claims to be.
    @State private var speechEngine = ""
    /// The engine the daemon reported when the list was loaded, so a refused
    /// change can put the picker back on what the daemon is actually running.
    @State private var speechCurrentEngine = ""
    @State private var speechEngines: [String] = []
    /// The chat endpoint the daemon speaks and transcribes through when its
    /// engine is `chat-audio`. Held as text because a cleared field has to send
    /// null rather than an empty string.
    @State private var speechChatBaseURL = ""
    @State private var speechChatModel = ""
    /// The engine rows keep their own line: `speechError` already carries the
    /// caption under the voice-model picker, which a refused engine change must
    /// not overwrite.
    @State private var speechEngineError: String?
    @State private var isStoringSpeechEngine = false
    @State private var mimoAPIKey: String = ""
    // Build 70: aux service lives on the container (loaded at connection).
    private var auxService: AuxModelService? { container.auxService }
    @State private var showAPIKey: Bool = false
    @State private var isTestingTTS: Bool = false
    @State private var safariURL: URL?
    @State private var showSafari = false
    // Build 70: searchable aux model picker state.
    @State private var auxPickerTask: AuxTask?
    @State private var auxPickerSearchText = ""
    /// The note enrichment model picker, a sheet so its list keeps its scroll
    /// position while the page underneath re-renders.
    @State private var isNotesModelPickerPresented = false
    @State private var isQuorumModelPickerPresented = false
    private let mimoKeychain = KeychainSecureStore(serviceName: "net.fihonline.kallisti.session")
    @Environment(ThemeManager.self) private var themeManager
    @Environment(GatewayControlService.self) private var gatewayControl
    // Build 135.110: the daemon's own settings, grouped into the six the daemon
    // publishes. The record is server-driven, so a field added to the daemon
    // appears here with no client change.
    @Environment(DaemonSettingsStore.self) private var daemonStore

    var body: some View {
        ZStack {
            Design.Colors.background
                .ignoresSafeArea()

            GeometryReader { geo in
                ScrollView(.vertical) {
                    VStack(spacing: Design.Spacing.lg) {
                        connectionSection
                        daemonSection
                        relaySection
                        gatewaySection
                        infrastructureSection
                        if settingsStore.availableEnvironments.count > 1 {
                            environmentSection
                        }
                        appearanceSection
                        preferencesSection
                        turnFooterSection
                        agentToolsSection
                        voiceSection
                        // Notes settings are on every device. The Notes tab is on every
                        // device - a phone and a foldable open the same workspace, which
                        // collapses to one column in a narrow pane - so its editing defaults
                        // and its sync cadence have to be reachable from the same place. They
                        // were hidden behind an iPad check, which left a Duo with a Notes tab
                        // and no way to change how it behaves.
                        //
                        // This is unconditional rather than width-dependent on purpose: a
                        // section that appears and disappears inside a live `List` on every
                        // rotation and fold replaces structure instead of resizing it
                        // (build 272).
                        notesDefaultsSection
                        notesSection
                        quorumSection
                        locationSection
                        privacySection
                        aboutSection
                    }
                    .frame(maxWidth: .infinity)
                    .padding(.horizontal, Design.Spacing.md)
                    .padding(.vertical, Design.Spacing.sm)
                }
                .frame(width: geo.size.width)
            }
        }
        .navigationTitle("Settings")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .topBarLeading) {
                if router.activeSheet != nil {
                    Button { dismiss() } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: Design.Size.iconSmall, weight: .semibold))
                            .foregroundStyle(Design.Colors.foreground)
                    }
                }
            }
        }
        .task {
            await hostStore.refresh()
            await permissionsStore.reloadCapabilities()
            // Build 70: latency is monitored at the container level from
            // connection time; Settings just renders the live value.
        }
        .sheet(isPresented: $showSafari) {
            if let url = safariURL {
                SafariView(url: url)
            }
        }
        .sheet(item: $auxPickerTask) { task in
            AuxModelPickerSheet(
                task: task,
                models: modelStore.models,
                searchText: $auxPickerSearchText,
                onSelect: { provider, model in
                    // The daemon keys its roles by `key`, the row shows `task`.
                    // These differ - `fallback` vs `Fallback` - and sending the
                    // label was refused as an unknown role.
                    Task {
                        await auxService?.set(
                            key: task.key,
                            label: task.task,
                            provider: provider,
                            model: model
                        )
                    }
                    auxPickerTask = nil
                }
            )
        }
        // The note enrichment model, chosen from the daemon's catalogue. A sheet
        // rather than a Menu so a parent re-render cannot reset its scroll.
        .sheet(isPresented: $isNotesModelPickerPresented) {
            NotesModelPickerSheet(
                models: modelStore.models,
                selectedModelName: settingsStore.settings.notesEnrichmentModelName,
                selectedProvider: settingsStore.settings.notesEnrichmentProvider,
                onSelect: { provider, model in
                    settingsStore.settings.notesEnrichmentModelName = model
                    settingsStore.settings.notesEnrichmentProvider = provider
                }
            )
        }
        // The meeting summary model, chosen from the same catalogue.
        .sheet(isPresented: $isQuorumModelPickerPresented) {
            NotesModelPickerSheet(
                models: modelStore.models,
                selectedModelName: settingsStore.settings.quorumSummaryModelName,
                selectedProvider: settingsStore.settings.quorumSummaryProvider,
                title: "Summary model",
                onSelect: { provider, model in
                    settingsStore.settings.quorumSummaryModelName = model
                    settingsStore.settings.quorumSummaryProvider = provider
                }
            )
        }
        // Build 33: restart confirmation. Shown only from the
        // .awaitingConfirmation state; Cancel is a pure state reset with
        // zero network calls.
        .alert(
            "Restart the agent?",
            isPresented: restartConfirmationBinding,
            presenting: awaitingPreflight
        ) { preflight in
            Button("Cancel", role: .cancel) { cancelDaemonRestart() }
            Button("Restart Agent", role: .destructive) {
                Task { await confirmDaemonRestart(preflight: preflight) }
            }
        } message: { preflight in
            VStack(alignment: .leading, spacing: 4) {
                Text("Profile: \(preflight.profile)")
                Text("Service unit: \(preflight.unit)")
                if preflight.activeRequestCount > 0 {
                    Text("The daemon is handling \(preflight.activeRequestCount) active request\(preflight.activeRequestCount == 1 ? "" : "s"). Restarting will interrupt them.")
                }
                Text("Active chat, voice, tool activity, and streams will be interrupted.")
                if let notice = stalePreflightNotice {
                    Text(notice)
                        .foregroundStyle(Design.Colors.warning)
                }
            }
        }
    }

    // MARK: - Connection

    /// The effective connection status shown in the settings screen.
    ///
    /// Uses the actual relay connection status from `ChatStore` (which tracks
    /// `LiveHeraldClient.connectionStatus`) when it reflects an error, falling
    /// back to the bootstrap session status. When the host is definitively
    /// online (gateway confirms connectivity), a transient WS "connecting"
    /// state is suppressed so the UI doesn't contradict the gateway dashboard.
    private var effectiveConnectionStatus: ConnectionStatus {
        let relayStatus = chatStore.connectionStatus
        // The host row is fed by hostInfo() over the live gateway socket.
        // When that succeeded, the gateway IS reachable - even if the chat
        // client carries a stale .error from an earlier WS drop. Prefer the
        // definitive host state so Settings doesn't show "Error/Offline"
        // while the gateway status page shows Connected.
        if hostStore.isHostOnline {
            return .connected
        }
        if relayStatus == .error {
            return relayStatus
        }
        // If the host is confirmed online, don't show "connecting" — the WS
        // handshake may just be in progress. The gateway status page already
        // shows the definitive state.
        if relayStatus == .connecting && hostStore.isHostOnline {
            return .connected
        }
        // Build 128.89 (settings "Error" flash): sessionStore.state.
        // connectionStatus is legacy bootstrap state. In native mode
        // bootstrap never runs, so a stale .error persisted from a prior
        // session's failed bootstrap would flash "Error" in Settings for a
        // second on every launch until hostStore.refresh() confirms online.
        // The native client's live status (relayStatus) is authoritative -
        // it never reports .error, only connecting/connected/reconnecting.
        if container.nativeGatewayClient != nil {
            return relayStatus
        }
        return sessionStore.state.connectionStatus
    }

    /// The daemon's own settings, one row per group.
    ///
    /// Beside Connection because that is the section a person opens to reach the
    /// daemon; every other section here is about this app.
    @ViewBuilder
    private var daemonSection: some View {
        DaemonSettingsSection()
    }

    private var connectionSection: some View {
        SettingsSectionView(title: "Connection") {
            VStack(spacing: 0) {
                settingsRow(
                    icon: effectiveConnectionStatus.displayIcon,
                    iconColor: effectiveConnectionStatus.displayColor,
                    title: "Status",
                    value: effectiveConnectionStatus.displayLabel
                )

                sectionDivider

                // Build 69: live round-trip to the connector. Polled while
                // this screen is visible so it always reflects the current
                // connection, not a stale launch-time value.
                settingsRow(
                    icon: "timer",
                    iconColor: latencyRowColor,
                    title: "Latency",
                    value: latencyRowValue,
                    valueColor: latencyRowValueColor
                )

                sectionDivider

                if pairingStore.pairedRelayConfiguration != nil {
                    NavigationLink(value: Route.connectHost) {
                        HStack(spacing: Design.Spacing.sm) {
                            Image(systemName: hostStatusRowIcon)
                                .font(.system(size: 14))
                                .foregroundStyle(hostStatusRowColor)
                                .frame(width: 20, alignment: .center)

                            Text("Agent Host")
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.foreground)

                            Spacer()

                            Text(hostStatusRowValue)
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.secondaryForeground)

                            Image(systemName: "chevron.right")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }
                        .frame(minHeight: Design.Size.minTapTarget)
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("settings.heraldHost")

                    sectionDivider
                }

                settingsToggle(
                    icon: "bolt.fill",
                    iconColor: Design.Colors.foreground,
                    title: "Auto-Connect",
                    isOn: autoConnectBinding
                )

                // Manual reset connection: tears down stale transport and
                // starts a fresh authenticated connection. Idempotent.
                if container.nativeGatewayClient != nil {
                    sectionDivider

                    Button {
                        Task { await container.nativeGatewayClient?.resetConnection() }
                    } label: {
                        HStack(spacing: Design.Spacing.sm) {
                            Image(systemName: "arrow.clockwise.circle.fill")
                                .font(.system(size: 14))
                                .foregroundStyle(.orange)
                                .frame(width: 20, alignment: .center)

                            Text("Reset Connection")
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.foreground)

                            Spacer()
                        }
                        .frame(minHeight: Design.Size.minTapTarget)
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("settings.resetConnection")
                }
            }
        }
    }

    @State private var isRestartingGW = false
    @State private var gwRestartTarget: String?
    @State private var gwRestartResult: String?
    @State private var updateCheckResult: String?
    // Build 70: latency is polled on the AppContainer (starts at connection
    // time), so Settings just reads the live value - no local poller.
    private var latencyMs: Int? { container.connectorLatencyMs }
    @State private var updateAgentResult: String?
    @State private var isCheckingForUpdate = false
    /// What the daemon said about updates, so the row can name the version and offer
    /// to install it rather than only reporting that something exists.
    @State private var daemonUpdate: ErisUpdateCheck?
    @State private var isInstallingUpdate = false
    @State private var installProgress: String?
    @State private var confirmInstall = false
    @State private var isUpdatingAgent = false
    // Build 69 (r7): structured update info + changelog window state.
    @State private var updateInfo: NativeKallistiClient.DaemonUpdateInfo?
    @State private var isChangelogPresented = false
    @State private var skippedVersion: String?
    // Build 128.49: live update progress streamed from the connector while
    // `hermes update --yes` runs in the background.
    @State private var updateProgressLines: [String] = []
    @State private var updateProgressState: String? // idle | running | done | failed
    private let skippedVersionKey = "kallisti.skippedUpdateVersion"
    private var skippedVersionCurrent: String? {
        UserDefaults.standard.string(forKey: skippedVersionKey)
    }

    // Build 33: restart-safe Kallisti agent restart state machine.
    // Restart Kallisti Agent → preflight → confirmation → idempotent submit →
    // poll → healthy/failed. The service itself is app-scoped, so an
    // in-flight restart keeps polling even if Settings is dismissed.
    private enum RestartUIState {
        case idle
        case loadingPreflight
        case awaitingConfirmation(preflight: RestartPreflight)
        case inProgress(operation: RestartOperation)
        case healthy(operation: RestartOperation)
        case failed(operation: RestartOperation)
    }

    @State private var restartState: RestartUIState = .idle
    @State private var stalePreflightNotice: String?

    // MARK: - Environment

    private var relaySection: some View {
        SettingsSectionView(title: "Daemon") {
            VStack(alignment: .leading, spacing: Design.Spacing.sm) {
                if pairingStore.isPaired {
                    settingsRow(
                        icon: "server.rack",
                        iconColor: Design.Colors.foreground,
                        title: "Paired to",
                        value: pairingStore.pairedRelayConfiguration?.hostDisplayName
                            ?? pairingStore.pairedRelayConfiguration?.baseURLString
                            ?? "Unknown"
                    )
                    sectionDivider
                    settingsRow(
                        icon: "link",
                        iconColor: Design.Colors.secondaryForeground,
                        title: "Address",
                        value: pairingStore.pairedRelayConfiguration?.baseURLString
                            ?? settingsStore.settings.relayConfiguration.activeBaseURLString
                            ?? "Not configured"
                    )
                    Text("Disconnect Kallisti before changing the daemon address.")
                        .font(Design.Typography.caption)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                        .padding(.top, Design.Spacing.xs)
                } else {
                    VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                        TextField(customRelayURLPlaceholder, text: customRelayURLBinding)
                            .textInputAutocapitalization(.never)
                            .keyboardType(.URL)
                            .autocorrectionDisabled()
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.foreground)
                            .padding(Design.Spacing.md)
                            .background(Design.Colors.background)
                            .overlay(
                                RoundedRectangle(cornerRadius: Design.CornerRadius.lg)
                                    .stroke(Design.Colors.border, lineWidth: 1)
                            )
                            .clipShape(RoundedRectangle(cornerRadius: Design.CornerRadius.lg))

                        Text("The address of your Kallisti daemon, like https://host.tailnet.ts.net. Pairing happens on the Connect screen.")
                            .font(Design.Typography.helper)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                            .fixedSize(horizontal: false, vertical: true)
                    }

                    if let relayValidationMessage {
                        Text(relayValidationMessage)
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.warning)
                    }
                }
            }
        }
    }

    private var latencyRowValue: String {
        if let ms = latencyMs {
            return "\(ms)ms"
        }
        if let nativeClient = container.nativeGatewayClient,
           nativeClient.connectionStatus == .connected {
            return "Measuring…"
        }
        return "—"
    }

    /// Build 70: the value itself turns danger-red when the connection is
    /// hot; stays black otherwise (the icon keeps its traffic-light colors).
    private var latencyRowValueColor: Color {
        guard let ms = latencyMs else { return Design.Colors.secondaryForeground }
        return ms >= 300 ? Design.Colors.danger : Design.Colors.foreground
    }

    private var latencyRowColor: Color {
        guard let ms = latencyMs else { return Design.Colors.secondaryForeground }
        if ms < 100 { return Design.Colors.success }
        if ms < 300 { return Design.Colors.warning }
        return Design.Colors.danger
    }

    private var hostStatusRowIcon: String {
        switch hostStore.connectionState {
        case .online:
            return "desktopcomputer"
        case .offline:
            return "desktopcomputer.trianglebadge.exclamationmark"
        case .unreachable:
            return "wifi.exclamationmark"
        case .notConnected:
            return "desktopcomputer"
        }
    }

    private var hostStatusRowColor: Color {
        switch hostStore.connectionState {
        case .online:
            return Design.Colors.success
        case .offline, .unreachable:
            return Design.Colors.warning
        case .notConnected:
            return Design.Colors.secondaryForeground
        }
    }

    private var hostStatusRowValue: String {
        switch hostStore.connectionState {
        case .online, .offline:
            return hostStore.currentHost?.resolvedDisplayName ?? "Agent Host"
        case .unreachable:
            return "Status unavailable"
        case .notConnected:
            return "Not Connected"
        }
    }

    // MARK: - Gateway

    private var gatewaySection: some View {
        SettingsSectionView(title: "Gateway") {
            VStack(spacing: 0) {
                // Gateway status summary
                NavigationLink(value: Route.gatewayStatus) {
                    HStack(spacing: Design.Spacing.sm) {
                        Image(systemName: hostStore.isHostOnline ? "network" : "network.slash")
                            .font(.system(size: 14))
                            .foregroundStyle(hostStore.isHostOnline ? Design.Colors.success : Design.Colors.warning)
                            .frame(width: 20, alignment: .center)

                        Text("Gateway Status")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.foreground)

                        Spacer()

                        Text(hostStore.isHostOnline ? "Online" : "Offline")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.secondaryForeground)

                        Image(systemName: "chevron.right")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                    .frame(minHeight: Design.Size.minTapTarget)
                }
                .buttonStyle(.plain)

                sectionDivider

                // Restart connector — legacy flow. The facade only allowlists
                // `hermes|connector`, so there is deliberately NO "Restart
                // Relay" row: the relay is embedded in the connector.
                gatewayRestartButton(label: "Restart Daemon", target: "connector")

                sectionDivider

                // Restart Kallisti agent — Build 33 flow: preflight →
                // confirmation → idempotent submit → poll → healthy/failed.
                daemonRestartRow

                if isDaemonRestartActive {
                    sectionDivider
                    restartStatusArea
                }

                sectionDivider

                // View logs entry
                NavigationLink(value: Route.gatewayLogs) {
                    HStack(spacing: Design.Spacing.sm) {
                        Image(systemName: "doc.text.magnifyingglass")
                            .font(.system(size: 14))
                            .foregroundStyle(.blue)
                            .frame(width: 20, alignment: .center)

                        Text("View Logs")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.foreground)

                        Spacer()

                        Image(systemName: "chevron.right")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                    .frame(minHeight: Design.Size.minTapTarget)
                }
                .buttonStyle(.plain)

                sectionDivider

                // Build 128.41: config.yaml editor - fetch/save the daemon
                // config from the host (connector backs up before writing).
                NavigationLink(value: Route.configEditor) {
                    HStack(spacing: Design.Spacing.sm) {
                        Image(systemName: "curlybraces")
                            .font(.system(size: 14))
                            .foregroundStyle(Design.Brand.accent)
                            .frame(width: 20, alignment: .center)

                        Text("Config Editor")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.foreground)

                        Spacer()

                        Image(systemName: "chevron.right")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                    .frame(minHeight: Design.Size.minTapTarget)
                }
                .buttonStyle(.plain)

                sectionDivider

                // Build 69 (r7): expandable Software Update row.
                softwareUpdateSection
            }
        }
    }

    /// Check for Updates + (when available) an expandable "new version"
    /// bar with a changelog link, Update Now, and Skip actions.
    @ViewBuilder
    private var softwareUpdateSection: some View {
        VStack(spacing: Design.Spacing.xs) {
            gatewayActionButton(
                label: "Check for Updates",
                icon: "arrow.triangle.2.circlepath",
                isLoading: isCheckingForUpdate,
                result: updateCheckResult,
                action: { await checkForUpdates() }
            )

            if let update = daemonUpdate, update.updateAvailable == true,
               update.canInstall == true {
                VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                    Button {
                        confirmInstall = true
                    } label: {
                        HStack(spacing: Design.Spacing.xs) {
                            Image(systemName: "arrow.down.circle")
                            Text(isInstallingUpdate ? "Installing…" : "Install \(update.latest?.version ?? "update")")
                            Spacer()
                        }
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(isInstallingUpdate)
                    if let installProgress {
                        Text(installProgress)
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                }
                .confirmationDialog(
                    "Install \(update.latest?.version ?? "this update") now?",
                    isPresented: $confirmInstall,
                    titleVisibility: .visible
                ) {
                    Button("Install now") {
                        Task { await installDaemonUpdate() }
                    }
                    Button("Cancel", role: .cancel) {}
                } message: {
                    Text("The daemon restarts to finish. Running turns are interrupted.")
                }
            }

            if let info = updateInfo, info.updateAvailable == true,
               let latest = info.latestVersion, latest != skippedVersionCurrent {
                sectionDivider

                Button {
                    isChangelogPresented = true
                } label: {
                    HStack(spacing: Design.Spacing.sm) {
                        Image(systemName: "sparkles")
                            .font(.system(size: 14))
                            .foregroundStyle(Design.Brand.accent)
                            .frame(width: 20, alignment: .center)

                        VStack(alignment: .leading, spacing: 2) {
                            Text("New version available")
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.foreground)
                            Text("Agent \(latest)")
                                .font(Design.Typography.caption)
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }

                        Spacer()

                        Text("Changelog")
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Brand.accent)
                        Image(systemName: "chevron.right")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                    .frame(minHeight: Design.Size.minTapTarget)
                }
                .buttonStyle(.plain)
            }

            if let info = updateInfo, info.updateAvailable == false,
               let latest = info.latestVersion {
                sectionDivider

                HStack(spacing: Design.Spacing.sm) {
                    Image(systemName: "checkmark.circle")
                        .font(.system(size: 14))
                        .foregroundStyle(Design.Colors.success)
                        .frame(width: 20, alignment: .center)
                    Text("Up to date (\(latest))")
                        .font(Design.Typography.callout)
                        .foregroundStyle(Design.Colors.foreground)
                    Spacer()
                }
                .frame(minHeight: Design.Size.minTapTarget)
            }
        }
        .sheet(isPresented: $isChangelogPresented) {
            if let info = updateInfo {
                UpdateChangelogSheet(
                    info: info,
                    isUpdating: $isUpdatingAgent,
                    progressLines: updateProgressLines,
                    progressState: updateProgressState,
                    onUpdateNow: {
                        Task { await updateAgent() }
                    },
                    onSkip: {
                        if let latest = info.latestVersion {
                            UserDefaults.standard.set(latest, forKey: skippedVersionKey)
                            skippedVersion = latest
                        }
                        isChangelogPresented = false
                    }
                )
            }
        }
    }

    private func gatewayActionButton(
        label: String,
        icon: String,
        isLoading: Bool = false,
        result: String? = nil,
        action: @escaping () async -> Void
    ) -> some View {
        Button {
            Task { await action() }
        } label: {
            HStack(spacing: Design.Spacing.sm) {
                if isLoading {
                    ProgressView()
                        .controlSize(.small)
                        .tint(.blue)
                } else {
                    Image(systemName: icon)
                        .font(.system(size: 14))
                        .foregroundStyle(.blue)
                        .frame(width: 20, alignment: .center)
                }

                Text(label)
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.foreground)

                Spacer()

                if let result {
                    Text(result)
                        .font(Design.Typography.caption)
                        .foregroundStyle(result.hasPrefix("Check failed") || result.hasPrefix("Update failed")
                            ? Design.Colors.danger : Design.Colors.success)
                        .lineLimit(1)
                }
            }
            .frame(minHeight: Design.Size.minTapTarget)
        }
        .buttonStyle(.plain)
    }

    /// Ask the daemon to install, then report what it says while it does.
    private func installDaemonUpdate() async {
        guard let eris = container.chatStore.heraldClient as? ErisHeraldClient else { return }
        isInstallingUpdate = true
        installProgress = "starting"
        defer { isInstallingUpdate = false }
        do {
            try await eris.updateApply()
        } catch {
            // The daemon replaces its own binary to install, so the request that
            // started the install dies with the process that answered it. The tailnet
            // proxy answers that dead connection with an empty 502, and the app used to
            // show it verbatim - "Eris answered 502: no message" - which reads like a
            // broken button when the update in fact completed. The install helper
            // reported success at 11:31:20 on the day this was found; the app said 502.
            //
            // So ask the daemon what it is doing before reporting a failure. It is
            // briefly down while it swaps, so the question is asked more than once.
            var state: String?
            for _ in 0..<15 {
                try? await Task.sleep(for: .seconds(2))
                state = try? await eris.updateProgress()
                if let answer = state, !answer.isEmpty { break }
            }
            if let answer = state, !answer.isEmpty {
                installProgress = answer
            } else {
                installProgress = (error as? ErisError)?.message ?? error.localizedDescription
                return
            }
        }
        for _ in 0..<120 {
            try? await Task.sleep(for: .seconds(2))
            if let state = try? await eris.updateProgress() {
                installProgress = state
                if state.lowercased().contains("complete") || state.lowercased().contains("done") {
                    break
                }
            }
        }
        // The daemon was replaced by the install, so the row that names its version
        // is stale - it read "build 337" on a daemon that was already 339. Ask the
        // host for the truth now that it is back.
        await hostStore.refresh()
    }

    /// Ask the daemon what it is running and whether anything newer exists.
    ///
    /// Every path here must end with the spinner cleared. The previous version had a
    /// `guard let relayBase else { return }` deep in its fallback chain, and that return
    /// skipped the `isCheckingForUpdate = false` at the bottom of the function - so with
    /// no paired daemon and no relay configured the button span forever and read as
    /// broken, which is exactly what it looked like.
    ///
    /// It also swallowed the answer with `try?`. The daemon was telling this app
    /// `401 token_invalid` on `/v1/gw/update/check` and the operator saw nothing at all:
    /// no reason, no hint that the pair was dead. A failure to authenticate is the one
    /// result worth surfacing, because the fix is on their side.
    private func checkForUpdates() async {
        isCheckingForUpdate = true
        updateCheckResult = nil

        let result = await resolveUpdateCheck()
        updateCheckResult = result
        isCheckingForUpdate = false

        // Auto-clear the line after 8 seconds. The result is reported above, so a
        // cancelled sleep cannot leave the control disabled.
        try? await Task.sleep(for: .seconds(8))
        if updateCheckResult == result {
            updateCheckResult = nil
        }
    }

    /// The answer, or the reason there is not one.
    ///
    /// Deliberately total: it returns a string for every branch, so the caller cannot end
    /// up with neither a result nor a cleared spinner.
    private func resolveUpdateCheck() async -> String {
        // The paired daemon is asked first: an Eris phone never falls through to a relay
        // that is not there.
        if let eris = container.chatStore.heraldClient as? ErisHeraldClient {
            do {
                let answer = try await eris.updateCheck()
                if let note = answer.note, !note.isEmpty {
                    return "Check failed: \(note)"
                }
                if answer.updateAvailable == true {
                    daemonUpdate = answer
                    let version = answer.latest?.version ?? answer.latest?.tag ?? "a newer build"
                    return answer.canInstall == true
                        ? "Update available: \(version)"
                        : "Update available: \(version) (blocked by policy)"
                }
                if answer.updateAvailable == false {
                    // "Up to date" is the wrong sentence for a build that was never
                    // published: it reads as reassurance while the newest release named
                    // beside it is older than what is running.
                    return answer.ahead == true
                        ? "You are ahead of the newest published release."
                        : "Up to date"
                }
                return "Update check complete"
            } catch {
                // Reported rather than discarded. A 401 here means the pair is dead, and
                // saying so is the only way the operator learns to re-pair.
                if let erisError = error as? ErisError {
                    if erisError.isUnauthorized {
                        return "Not connected: the daemon rejected this device's pairing. Re-pair to check for updates."
                    }
                    if let message = erisError.message, !message.isEmpty {
                        return "Check failed: \(message)"
                    }
                }
                return "Check failed: \(error.localizedDescription)"
            }
        }

        if let nativeClient = container.nativeGatewayClient {
            if let info = await nativeClient.updateCheck() {
                updateInfo = info
                if let err = info.error, !err.isEmpty {
                    return "Check failed: \(err)"
                }
                if info.updateAvailable == true {
                    return "Update available"
                }
                if info.updateAvailable == false {
                    return "Up to date"
                }
                return "Update check complete"
            }
        }

        // Nothing is paired. Say it plainly instead of returning without a word.
        return "No daemon is paired, so there is nothing to ask."
    }

    private func updateAgent() async {
        isUpdatingAgent = true
        updateAgentResult = nil
        updateProgressLines = []
        updateProgressState = nil

        // Build 128.49: NATIVE mode runs `hermes update --yes` on the host in
        // the background (connector survives it) and streams live output via
        // /v1/gw/update/progress - the same "watch it happen" feel the
        // Electron dashboard gets. Falls back to blocking cli.exec only when
        // the connector progress path is unavailable.
        if let nativeClient = container.nativeGatewayClient {
            if let initial = await nativeClient.startUpdate() {
                updateProgressLines = initial.output ?? []
                updateProgressState = initial.state
                // Poll until terminal. The connector keeps the process state
                // for the whole update even if the gateway restarts under it.
                var lastState = initial.state
                var pollCount = 0
                while lastState == "running" && pollCount < 600 {
                    try? await Task.sleep(for: .seconds(1))
                    pollCount += 1
                    guard let progress = await nativeClient.updateProgress() else {
                        // Transient poll failure - keep waiting unless the
                        // socket is clearly dead.
                        continue
                    }
                    if let lines = progress.output {
                        updateProgressLines = lines
                    }
                    lastState = progress.state
                    updateProgressState = progress.state
                    if progress.isDone || progress.isFailed {
                        break
                    }
                }
                if lastState == "done" {
                    updateAgentResult = "Update complete"
                } else if lastState == "failed" {
                    updateAgentResult = "Update failed"
                } else {
                    updateAgentResult = "Update still running"
                }
                isUpdatingAgent = false
                // Auto-refresh the section so it reflects the new version
                // instead of showing a stale "Update available" row.
                await checkForUpdates()
                updateAgentResult = nil
                updateProgressLines = []
                updateProgressState = nil
                isChangelogPresented = false
                try? await Task.sleep(for: .seconds(8))
                updateCheckResult = nil
                return
            }
            // Fall through to legacy blocking path if startUpdate failed.
            do {
                let output = try await container.nativeGatewayClient?.featureClient.cliExec(argv: ["update", "--yes"], timeout: 300)
                let trimmed = (output ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
                updateAgentResult = trimmed.isEmpty ? "Update complete" : trimmed
            } catch {
                updateAgentResult = "Update failed: \(error.localizedDescription)"
            }
        } else {
            let relayBase = settingsStore.settings.relayConfiguration.activeBaseURLString
                ?? pairingStore.pairedRelayConfiguration?.baseURLString
            guard let relayBase else { return }
            let token = await sessionStore.currentAccessToken()
            let client = RelayAPIClient { relayBase }

            struct EmptyRequest: Encodable {}
            struct UpdateStatus: Decodable {
                let status: String?
                let message: String?
        }
        do {
            let status: UpdateStatus = try await client.postGateway(
                path: "gw/update",
                body: EmptyRequest(),
                accessToken: token ?? ""
            )
            updateAgentResult = status.message ?? status.status ?? "Update initiated"
        } catch {
            updateAgentResult = "Update failed: \(error.localizedDescription)"
        }
        }

        isUpdatingAgent = false
        // Build 128.49: refresh the section after the legacy update path too,
        // so the row never sits on a stale "Update available".
        await checkForUpdates()
        updateAgentResult = nil
        try? await Task.sleep(for: .seconds(8))
        updateCheckResult = nil
    }

    private func gatewayRestartButton(label: String, target: String) -> some View {
        Button {
            Task { await restartGateway(target: target) }
        } label: {
            HStack(spacing: Design.Spacing.sm) {
                if isRestartingGW && gwRestartTarget == target {
                    ProgressView()
                        .controlSize(.small)
                        .tint(.orange)
                } else {
                    Image(systemName: "arrow.triangle.2.circlepath")
                        .font(.system(size: 14))
                        .foregroundStyle(.orange)
                        .frame(width: 20)
                }

                Text(isRestartingGW && gwRestartTarget == target ? "Restarting…" : label)
                    .font(Design.Typography.callout)
                    .foregroundStyle(isRestartingGW ? Design.Colors.secondaryForeground : Design.Colors.foreground)

                Spacer()

                if let result = gwRestartResult, gwRestartTarget == target {
                    Text(result)
                        .font(Design.Typography.caption)
                        .foregroundStyle(result.hasPrefix("Failed") || result.hasPrefix("Error")
                                         ? Design.Colors.danger : .green)
                        .lineLimit(1)
                }
            }
            .frame(minHeight: Design.Size.minTapTarget)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(isRestartingGW)
    }

    /// Legacy restart path — used only for the connector target. The
    /// pre-Build-33-style call (no Idempotency-Key) is still supported by the
    /// connector, and `RestartResponse` remains the backward-compat decoder.
    /// The Kallisti agent restart uses the new preflight/confirm/operation flow
    /// below instead.
    /// The daemon's own base URL, with any trailing `/v1` removed.
    ///
    /// The Eris daemon serves its routes under `/v1`, and the settings record
    /// stores the base the *relay* is configured with, which may or may not
    /// carry that suffix. Normalising here is what lets one helper address both.
    private var erisBaseURLString: String? {
        guard var base = settingsStore.settings.relayConfiguration.activeBaseURLString
            ?? pairingStore.pairedRelayConfiguration?.baseURLString, !base.isEmpty
        else { return nil }
        base = base.trimmingCharacters(in: .whitespacesAndNewlines)
        while base.hasSuffix("/") { base.removeLast() }
        if base.hasSuffix("/v1") { base.removeLast(3) }
        return base.isEmpty ? nil : base
    }

    /// Restart the Eris daemon through the route it actually serves.
    ///
    /// The button used to do one of two things, and both were wrong against a
    /// daemon: in native mode it asked a `cli.exec` WebSocket for
    /// `gateway restart`, a daemon command Eris has no transport for; otherwise
    /// it posted to the relay's legacy `gw/restart`, which is mounted at the host
    /// root and does not exist under `/v1`. Against Eris that produced the
    /// "Relay request failed with status 405" this button showed.
    ///
    /// `POST /v1/gw/restart` is the route the daemon registers, and it is
    /// admin-scoped. The reply is the contract's operation object, so a restart
    /// that was merely scheduled reads as scheduled rather than as a failure the
    /// instant the socket drops.
    /// The daemon's reason this restart must not happen, or nil when it may.
    ///
    /// Reads `/v1/gw/restart/preflight`, whose `blocker` is the daemon's own
    /// sentence for why not - an unfinished setup, or a turn still running. A
    /// preflight that cannot be read returns nil rather than blocking the button:
    /// an unreachable preflight must not make a working restart impossible, and
    /// the route itself enforces the same rule on its own.
    private func restartBlocker(base: String, token: String) async -> String? {
        guard let url = URL(string: base + "/v1/gw/restart/preflight") else { return nil }
        var request = URLRequest(url: url)
        request.timeoutInterval = 10
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        guard let (data, response) = try? await URLSession.shared.data(for: request),
              let http = response as? HTTPURLResponse,
              (200..<300).contains(http.statusCode),
              let body = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
        else { return nil }
        guard (body["canRestart"] as? Bool) == false else { return nil }
        if let reason = body["blocker"] as? String, !reason.isEmpty {
            return reason
        }
        return "the daemon is not ready to restart right now."
    }

    private func restartErisDaemon() async -> String {
        guard let base = erisBaseURLString, let url = URL(string: base + "/v1/gw/restart") else {
            return "Failed: no daemon address is configured."
        }
        let token = await sessionStore.currentAccessToken()
        guard let token, !token.isEmpty else {
            return "Failed: this phone is not paired."
        }
        // Ask before restarting.
        //
        // The daemon refuses a restart while a turn is running, because the boot
        // sweep would settle that turn as `interrupted` and the reply the operator
        // was waiting for would be thrown away. Posting first and reading the
        // refusal afterwards means the turn is already gone by the time the reason
        // is shown; asking the preflight first means the answer is "cannot,
        // because something is running" with nothing lost.
        if let blocked = await restartBlocker(base: base, token: token) {
            return "Failed: \(blocked)"
        }
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = Data("{}".utf8)
        request.timeoutInterval = 20
        do {
            let (data, response) = try await URLSession.shared.data(for: request)
            let status = (response as? HTTPURLResponse)?.statusCode ?? -1
            if status == 403 {
                return "Failed: this phone was paired without administration."
            }
            guard (200..<300).contains(status) else {
                let body = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
                let message = (body?["message"] as? String) ?? ""
                return "Failed: the daemon answered \(status). \(message)"
            }
            return "Daemon restarting…"
        } catch {
            // The daemon goes away while answering a restart it scheduled, so a
            // dropped connection here is the expected shape of success rather
            // than a failure to report.
            return "Daemon restarting…"
        }
    }

    /// Wait until the daemon answers its health route again.
    ///
    /// A restart takes the listener down for a second or two, so a single probe
    /// fired immediately after the request is a coin flip. Polling a health route
    /// that costs no tokens is the honest way to answer "is it back" rather than
    /// declaring success because the POST was accepted.
    private func waitForDaemonHealthy(timeout: Int) async -> Bool {
        // `/v1/healthz` is admin-plane and never answers on the device listener,
        // so probing it here would time out on a perfectly healthy daemon. The
        // device API's own health route is `/v1/gw/health`, admin-scoped, and its
        // `ready` flag is the same one the dashboard draws.
        guard let base = erisBaseURLString, let url = URL(string: base + "/v1/gw/health") else {
            // Nothing to probe. Do not claim a state this app cannot observe.
            return false
        }
        let token = await sessionStore.currentAccessToken()
        let deadline = Date.now.addingTimeInterval(TimeInterval(timeout))
        while Date.now < deadline {
            try? await Task.sleep(for: .seconds(2))
            var request = URLRequest(url: url)
            request.timeoutInterval = 5
            if let token, !token.isEmpty {
                request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
            }
            if let (data, response) = try? await URLSession.shared.data(for: request),
               let http = response as? HTTPURLResponse,
               (200..<300).contains(http.statusCode),
               let body = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
               (body["ready"] as? Bool) == true {
                return true
            }
        }
        return false
    }

    private func restartGateway(target: String) async {
        isRestartingGW = true
        gwRestartTarget = target
        gwRestartResult = nil

        // The Eris daemon is the surface this app is paired with; the daemon
        // connector paths below are legacy and only reachable in a relay build.
        if erisBaseURLString != nil {
            gwRestartResult = await restartErisDaemon()
            isRestartingGW = false
            try? await Task.sleep(for: .seconds(4))
            gwRestartResult = nil
            return
        }

        // NATIVE mode: restart the gateway via `Kallisti daemon restart`
        // through cli.exec. The gateway runs it locally - no relay token.
        if let featureClient = container.nativeGatewayClient?.featureClient {
            do {
                let output = try await featureClient.cliExec(argv: ["gateway", "restart"], timeout: 60)
                let trimmed = output.trimmingCharacters(in: .whitespacesAndNewlines)
                gwRestartResult = trimmed.isEmpty ? "\(target) restarting…" : trimmed
            } catch {
                gwRestartResult = "Error: \(error.localizedDescription)"
            }
            isRestartingGW = false
            try? await Task.sleep(for: .seconds(3))
            gwRestartResult = nil
            return
        }

        do {
            try await withTimeout(seconds: 15) {
                let relayBase = settingsStore.settings.relayConfiguration.activeBaseURLString
                    ?? pairingStore.pairedRelayConfiguration?.baseURLString
                guard let relayBase else {
                    gwRestartResult = "No daemon configured."
                    return
                }
                let token = await sessionStore.currentAccessToken()
                // Build 107: check for nil/empty token before making the request.
                // Passing an empty string causes a 401 error from the connector.
                guard let token, !token.isEmpty else {
                    gwRestartResult = "Not authenticated — please pair your device first."
                    return
                }
                let client = RelayAPIClient { relayBase }

                struct RestartRequest: Encodable { let target: String }

                let body = RestartRequest(target: target)
                let response: RestartResponse = try await client.postGateway(
                    path: "gw/restart",
                    body: body,
                    accessToken: token
                )
                gwRestartResult = response.restarting
                    ? "\(target) restarting…"
                    : "Failed: \(response.error ?? response.message ?? "no reason returned")"
            }
        } catch {
            gwRestartResult = error is TimeoutError
                ? "Request timed out — check the host"
                : "Error: \(error.localizedDescription)"
        }

        isRestartingGW = false
        try? await Task.sleep(for: .seconds(3))
        gwRestartResult = nil
    }

    // MARK: - Kallisti Restart Flow (Build 33)

    /// True while the restart has a visible status card.
    private var isDaemonRestartActive: Bool {
        switch restartState {
        case .inProgress, .healthy, .failed: return true
        case .idle, .loadingPreflight, .awaitingConfirmation: return false
        }
    }

    /// True while the daemon row must be inert (a restart is loading or
    /// running). The confirmation state keeps the row tappable so the user
    /// can re-initiate if they cancelled the alert.
    private var isDaemonRestartBusy: Bool {
        switch restartState {
        case .loadingPreflight, .inProgress: return true
        case .idle, .awaitingConfirmation, .healthy, .failed: return false
        }
    }

    private var daemonRestartRow: some View {
        Button {
            Task { await beginDaemonRestart() }
        } label: {
            HStack(spacing: Design.Spacing.sm) {
                restartRowIcon

                Text(restartRowLabel)
                    .font(Design.Typography.callout)
                    .foregroundStyle(
                        isDaemonRestartBusy
                            ? Design.Colors.secondaryForeground
                            : Design.Colors.foreground
                    )

                Spacer()
            }
            .frame(minHeight: Design.Size.minTapTarget)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(isDaemonRestartBusy)
        .accessibilityIdentifier("settings.restartAgent")
    }

    @ViewBuilder
    private var restartRowIcon: some View {
        switch restartState {
        case .idle, .awaitingConfirmation:
            Image(systemName: "arrow.triangle.2.circlepath")
                .font(.system(size: 14))
                .foregroundStyle(.orange)
                .frame(width: 20, alignment: .center)
        case .loadingPreflight, .inProgress:
            ProgressView()
                .controlSize(.small)
                .tint(.orange)
        case .healthy:
            Image(systemName: "checkmark.circle.fill")
                .font(.system(size: 14))
                .foregroundStyle(Design.Colors.success)
                .frame(width: 20, alignment: .center)
        case .failed:
            Image(systemName: "exclamationmark.circle.fill")
                .font(.system(size: 14))
                .foregroundStyle(Design.Colors.danger)
                .frame(width: 20, alignment: .center)
        }
    }

    private var restartRowLabel: String {
        switch restartState {
        case .idle, .awaitingConfirmation, .healthy, .failed:
            return "Restart Agent"
        case .loadingPreflight:
            return "Loading…"
        case .inProgress:
            return "Restarting…"
        }
    }

    /// Status card under the daemon row while a restart is active.
    @ViewBuilder
    private var restartStatusArea: some View {
        switch restartState {
        case .inProgress:
            restartProgressCard
        case .healthy:
            restartHealthyCard
        case .failed(let operation):
            restartFailedCard(operation)
        case .idle, .loadingPreflight, .awaitingConfirmation:
            EmptyView()
        }
    }

    /// Live phase + check progress. Reads the service's currentOperation so
    /// every poll tick re-renders through @Observable.
    private var restartProgressCard: some View {
        let operation = gatewayControl.currentOperation
        return VStack(alignment: .leading, spacing: Design.Spacing.xs) {
            HStack(spacing: Design.Spacing.sm) {
                ProgressView()
                    .controlSize(.small)
                    .tint(.orange)
                Text(phaseDisplayLabel(operation?.phase))
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.foreground)
                Spacer()
            }

            if let checks = operation?.checks, !checks.isEmpty {
                ForEach(checks) { check in
                    HStack(spacing: Design.Spacing.xs) {
                        Image(systemName: check.passed ? "checkmark.circle.fill" : "xmark.circle.fill")
                            .font(.system(size: 11))
                            .foregroundStyle(check.passed ? Design.Colors.success : Design.Colors.danger)
                        Text(check.name)
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.foreground)
                        Spacer()
                        Text(check.detail)
                            .font(Design.Typography.caption2)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                            .lineLimit(1)
                    }
                }
            }
        }
        .padding(Design.Spacing.md)
        .background(Design.Colors.backgroundRaised, in: RoundedRectangle(cornerRadius: Design.CornerRadius.md))
    }

    private func phaseDisplayLabel(_ phase: RestartPhase?) -> String {
        switch phase {
        case .accepted: return "Queued…"
        case .stopping: return "Stopping the daemon…"
        case .starting: return "Starting the daemon…"
        case .verifying: return "Verifying the daemon…"
        case .healthy: return "The daemon is ready"
        case .failed: return "Restart failed"
        case nil: return "Restarting…"
        }
    }

    private var restartHealthyCard: some View {
        HStack(spacing: Design.Spacing.sm) {
            Image(systemName: "checkmark.circle.fill")
                .font(.system(size: 14))
                .foregroundStyle(Design.Colors.success)
            VStack(alignment: .leading, spacing: 2) {
                Text("The daemon is ready")
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.foreground)
                Text("Conversation, models, and logs reloaded.")
                    .font(Design.Typography.caption)
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
            Spacer()
        }
        .padding(Design.Spacing.md)
        .background(Design.Colors.backgroundRaised, in: RoundedRectangle(cornerRadius: Design.CornerRadius.md))
    }

    /// Typed failure card — stage, recovery action, journal excerpt. Never
    /// raw `DecodingError` text or Python dicts: client-side failures are
    /// folded into `RestartErrorDetail` by `RestartOperation.localFailure`.
    private func restartFailedCard(_ operation: RestartOperation) -> some View {
        let detail = operation.error
        return VStack(alignment: .leading, spacing: Design.Spacing.xs) {
            HStack(spacing: Design.Spacing.sm) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .font(.system(size: 14))
                    .foregroundStyle(Design.Colors.danger)
                Text("Restart failed")
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.foreground)
                Spacer()
                Button("Dismiss") {
                    gatewayControl.reset()
                    restartState = .idle
                    stalePreflightNotice = nil
                }
                .font(Design.Typography.caption)
            }

            if let detail {
                Text("Stage: \(detail.stage)")
                    .font(Design.Typography.caption)
                    .foregroundStyle(Design.Colors.secondaryForeground)
                if let excerpt = detail.journalExcerpt, !excerpt.isEmpty {
                    Text(excerpt)
                        .font(Design.Typography.caption2)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                        .lineLimit(2)
                }
                if let action = detail.action, !action.isEmpty {
                    Text(action)
                        .font(Design.Typography.caption)
                        .foregroundStyle(Design.Colors.warning)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }

            if detail?.retryable != false {
                Button("Try Again") {
                    Task { await beginDaemonRestart() }
                }
                .font(Design.Typography.caption.weight(.semibold))
            }
        }
        .padding(Design.Spacing.md)
        .background(Design.Colors.backgroundRaised, in: RoundedRectangle(cornerRadius: Design.CornerRadius.md))
    }

    /// Step 1: fetch preflight, then present the confirmation dialog.
    private func beginDaemonRestart() async {
        stalePreflightNotice = nil
        restartState = .loadingPreflight

        // The Eris daemon has no separate "agent" process to preflight: one
        // unit serves the web UI, the device API and the turn loop, so restarting
        // the agent IS restarting the daemon. This row used the legacy relay flow
        // (preflight -> confirm -> poll on `gw/restart`), which Eris does not
        // serve, so pressing it reported a 405-shaped error and changed nothing.
        //
        // It now runs the same admin restart the daemon registers and reports the
        // result in this row's own state machine, so the row keeps its
        // confirmation step instead of becoming a second button that just fires.
        if erisBaseURLString != nil {
            let summary = await restartErisDaemon()
            if summary.hasPrefix("Failed") {
                restartState = .failed(operation: RestartOperation.localFailure(
                    stage: "restart",
                    action: summary
                ))
            } else {
                // The daemon answers before it stops, so there is no operation id
                // to poll: this row reports the schedule, then checks the daemon
                // is answering again rather than pretending to track a phase.
                restartState = .inProgress(operation: RestartOperation.localAccepted(
                    stage: "restart",
                    action: summary
                ))
                let cameBack = await waitForDaemonHealthy(timeout: 45)
                restartState = cameBack
                    ? .healthy(operation: RestartOperation.healthVerified(unit: "kallisti-eris.service"))
                    : .failed(operation: RestartOperation.localFailure(
                        stage: "health",
                        action: "The daemon did not answer within 45 seconds. Check the host."
                    ))
                try? await Task.sleep(for: .seconds(3))
                restartState = .idle
            }
            return
        }

        do {
            let preflight = try await withTimeout(seconds: 15) {
                try await gatewayControl.fetchPreflight(target: "hermes")
            }
            guard preflight.canRestart else {
                restartState = .failed(operation: RestartOperation.localFailure(
                    stage: "preflight",
                    unit: preflight.unit,
                    action: preflight.blocker
                        ?? "The gateway is not ready to restart right now. Check the host status."
                ))
                return
            }
            restartState = .awaitingConfirmation(preflight: preflight)
        } catch {
            restartState = .failed(operation: RestartOperation.localFailure(
                stage: "preflight",
                action: Self.describeRestartError(error)
            ))
        }
    }

    /// Step 2 (destructive alert button): submit the idempotent restart, then
    /// suspend the chat and poll until terminal.
    private func confirmDaemonRestart(preflight: RestartPreflight) async {
        // Move off .awaitingConfirmation immediately so the alert's automatic
        // dismiss cannot be misread as a user cancel (the binding reset below
        // only fires while still in the confirmation state).
        restartState = .loadingPreflight

        let operation: RestartOperation
        do {
            operation = try await withTimeout(seconds: 15) {
                try await gatewayControl.submitRestart(target: "hermes", preflight: preflight)
            }
        } catch GatewayControlError.stalePreflight {
            // The gateway state moved since preflight — re-fetch and require
            // re-confirmation instead of restarting blind. The notice is set
            // AFTER beginKallistiRestart (which clears it) so the new
            // confirmation dialog carries it.
            await beginDaemonRestart()
            stalePreflightNotice = "The gateway state changed since you confirmed. Review and confirm again."
            return
        } catch {
            restartState = .failed(operation: RestartOperation.localFailure(
                stage: "restart",
                unit: preflight.unit,
                action: Self.describeRestartError(error)
            ))
            return
        }

        restartState = .inProgress(operation: operation)
        chatStore.beginRestartSuspension()

        do {
            let terminal = try await gatewayControl.pollUntilTerminal(operation: operation)
            restartState = terminal.phase == .healthy
                ? .healthy(operation: terminal)
                : .failed(operation: terminal)
            if terminal.phase == .healthy {
                await recoverAfterRestart()
            } else {
                // Gateway came back but verification failed — sends are safe
                // to re-enable so the user can retry through the UI.
                await chatStore.resumeAfterRestart()
            }
        } catch {
            restartState = .failed(operation: RestartOperation.localFailure(
                stage: "verifying",
                unit: operation.unit,
                action: Self.describeRestartError(error)
            ))
            await chatStore.resumeAfterRestart()
        }
    }

    /// Step 3: post-restart recovery when the operation reports healthy.
    /// Re-enables send (drains visibly-queued messages), reloads the current
    /// conversation, reconciles running jobs via the polling safety net,
    /// reloads models, and refreshes host state.
    private func recoverAfterRestart() async {
        await chatStore.resumeAfterRestart()
        await chatStore.reloadConversationAfterRestart()
        await modelStore.loadModels(force: true)
        await hostStore.refresh()
        chatStore.appendLog(level: .info, "Daemon restart verified healthy — state reloaded")

        // Auto-clear the ready card after a moment.
        try? await Task.sleep(for: .seconds(4))
        if case .healthy = restartState { restartState = .idle }
    }

    /// Cancel from the confirmation dialog — zero network calls.
    private func cancelDaemonRestart() {
        restartState = .idle
        stalePreflightNotice = nil
    }

    private static func describeRestartError(_ error: Error) -> String {
        if error is TimeoutError {
            return "The daemon did not respond in time. Try again."
        }
        if let clientError = error as? RelayAPIClient.ClientError {
            return clientError.errorDescription
                ?? "The gateway request failed. Try again."
        }
        if error is DecodingError {
            // Never surface DecodingError text or raw server payloads.
            return "The daemon returned an unexpected response. Try again."
        }
        return error.localizedDescription
    }

    /// Preflight to show in the confirmation alert, if any.
    private var awaitingPreflight: RestartPreflight? {
        if case .awaitingConfirmation(let preflight) = restartState {
            return preflight
        }
        return nil
    }

    private var restartConfirmationBinding: Binding<Bool> {
        Binding(
            get: { awaitingPreflight != nil },
            set: { presented in
                guard !presented else { return }
                // Only a dismissal while STILL in the confirmation state is a
                // user cancel. If the destructive button already moved the
                // state machine (submit in flight), let it run.
                if case .awaitingConfirmation = restartState {
                    cancelDaemonRestart()
                }
            }
        )
    }

    // MARK: - Infrastructure

    private var infrastructureSection: some View {
        SettingsSectionView(title: "Infrastructure") {
            VStack(spacing: 0) {
                // Kallisti Host
                HStack(spacing: Design.Spacing.sm) {
                    Image(systemName: hostStatusRowIcon)
                        .font(.system(size: 14))
                        .foregroundStyle(hostStatusRowColor)
                        .frame(width: 20, alignment: .center)

                    VStack(alignment: .leading, spacing: 2) {
                        Text("Agent Host")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.foreground)
                        if let host = hostStore.currentHost {
                            Text(host.resolvedDisplayName)
                                .font(Design.Typography.caption)
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }
                    }

                    Spacer()

                    Text(hostStatusRowValue)
                        .font(Design.Typography.callout)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                }
                .frame(minHeight: Design.Size.minTapTarget)

                sectionDivider

                // The daemon's own version. Eris is the whole backend: there is
                // no separate connector process to name here.
                settingsRow(
                    icon: "server.rack",
                    iconColor: .blue,
                    title: "Daemon",
                    value: hostStore.currentHost?.connectorVersion ?? "—"
                )

                sectionDivider

                // Active Model
                settingsRow(
                    icon: "cpu",
                    iconColor: .orange,
                    title: "Active Model",
                    value: modelStore.activeModel?.name
                        ?? chatStore.activeModelName
                        ?? hostStore.currentHost?.heraldModel
                        ?? "—"
                )

                // AUX Model Configuration — Build 30: always render the section
                // so it never disappears because of a load error or empty response.
                SettingsSectionView(title: "Auxiliary Models") {
                    if let aux = auxService {
                        if aux.tasks.isEmpty {
                            HStack {
                                Image(systemName: "sparkles")
                                    .font(.system(size: 14))
                                    .foregroundStyle(Design.Colors.secondaryForeground)
                                Text("All tasks use Auto — configure a host to see options.")
                                    .font(Design.Typography.caption)
                                    .foregroundStyle(Design.Colors.secondaryForeground)
                                Spacer()
                            }
                            .frame(minHeight: Design.Size.minTapTarget)
                        } else {
                            ForEach(aux.tasks) { task in
                                HStack {
                                    VStack(alignment: .leading) {
                                        Text(task.task)
                                            .font(Design.Typography.callout)
                                        Text(task.isAuto ? "Auto" : "\(task.provider) · \(task.model)")
                                            .font(Design.Typography.caption)
                                            .foregroundStyle(Design.Colors.secondaryForeground)
                                    }
                                    Spacer()
                                    Button {
                                        auxPickerTask = task
                                        auxPickerSearchText = ""
                                    } label: {
                                        HStack(spacing: 4) {
                                            Text("Change")
                                                .font(Design.Typography.caption)
                                            Image(systemName: "chevron.up.chevron.down")
                                                .font(.system(size: 10))
                                        }
                                        .foregroundStyle(Design.Colors.secondaryForeground)
                                    }
                                }
                                .frame(minHeight: Design.Size.minTapTarget)

                                if task.task != aux.tasks.last?.task {
                                    sectionDivider
                                }
                            }
                        }
                        if let error = aux.lastError {
                            HStack {
                                Image(systemName: "exclamationmark.triangle")
                                    .font(.system(size: 14))
                                    .foregroundStyle(Design.Colors.warning)
                                Text(error)
                                    .font(Design.Typography.caption)
                                    .foregroundStyle(Design.Colors.warning)
                                Spacer()
                                Button("Retry") {
                                    Task { await aux.load() }
                                }
                                .font(Design.Typography.caption)
                            }
                            .frame(minHeight: Design.Size.minTapTarget)
                        }
                    } else {
                        HStack {
                            ProgressView()
                                .controlSize(.mini)
                            Text("Connecting to host…")
                                .font(Design.Typography.caption)
                                .foregroundStyle(Design.Colors.secondaryForeground)
                            Spacer()
                        }
                        .frame(minHeight: Design.Size.minTapTarget)
                    }
                }

                sectionDivider

                // The daemon this phone is paired to. One address, one daemon:
                // there is no relay in front of it any more.
                settingsRow(
                    icon: "network",
                    iconColor: Design.Colors.foreground,
                    title: "Address",
                    value: pairingStore.pairedRelayConfiguration?.baseURLString
                        ?? settingsStore.settings.relayConfiguration.activeBaseURLString
                        ?? "Not configured"
                )

                sectionDivider

                // Push Notifications Status
                settingsRow(
                    icon: "bell.badge.fill",
                    iconColor: .red,
                    title: "Push",
                    value: sessionStore.state.pushTokenRegistered
                        ? "Registered" : "Not Registered"
                )
            }
        }
    }

    private var environmentSection: some View {
        SettingsSectionView(title: "Internal Environment") {
            VStack(spacing: 0) {
                ForEach(Array(settingsStore.availableEnvironments.enumerated()), id: \.element) { index, env in
                    Button {
                        withAnimation(Design.Motion.quickResponse) {
                            settingsStore.settings.environment = env
                        }
                    } label: {
                        HStack {
                            Text(env.displayLabel)
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.foreground)

                            Spacer()

                            if settingsStore.settings.environment == env {
                                Image(systemName: "checkmark")
                                    .font(.system(size: 14, weight: .semibold))
                                    .foregroundStyle(Design.Brand.accent)
                            }
                        }
                        .frame(minHeight: Design.Size.minTapTarget)
                    }

                    if index < settingsStore.availableEnvironments.count - 1 {
                        sectionDivider
                    }
                }
            }
        }
    }

    // MARK: - Appearance

    private var appearanceSection: some View {
        SettingsSectionView(title: "Appearance") {
            VStack(alignment: .leading, spacing: Design.Spacing.sm) {
                // Herald 2.1 appearances. Each writes both stored axes
                // (preset + color scheme) via KallistiAppearance.
                VStack(spacing: 0) {
                    ForEach(KallistiAppearance.allCases) { appearance in
                        appearanceRow(appearance)
                        if appearance != KallistiAppearance.allCases.last {
                            Divider()
                                .overlay(Design.Colors.divider)
                                .padding(.leading, 34)
                        }
                    }
                }
                .accessibilityIdentifier("settings.appearance.heraldPicker")

                Divider()
                    .overlay(Design.Colors.divider)

                // Pre-2.1 themes, kept as secondary options.
                // Build 123: drop the horizontal ScrollView (it left dead
                // space after the last swatch); spread the swatches evenly
                // across the full row instead.
                VStack(alignment: .leading, spacing: 8) {
                    Text("Other Themes")
                        .brandEyebrow()
                    HStack(spacing: 12) {
                        ForEach(ThemePreset.legacyPresets) { theme in
                            themeSwatch(theme)
                                .frame(maxWidth: .infinity)
                        }
                    }
                }

                // The light/dark/system control only applies to the pre-2.1
                // presets — the Herald appearances above already encode it.
                if !themeManager.preset.isKallistiBrand {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Light / Dark")
                            .brandEyebrow()
                        Picker("Appearance", selection: colorSchemePreferenceBinding) {
                            ForEach(ColorSchemePreference.allCases) { pref in
                                Text(pref.label).tag(pref)
                            }
                        }
                        .pickerStyle(.segmented)
                    }
                }

                Divider()
                    .overlay(Design.Colors.divider)

                // Chat wallpaper entry point
                NavigationLink {
                    WallpaperPickerSheet()
                } label: {
                    HStack(spacing: Design.Spacing.sm) {
                        Image(systemName: "photo.fill")
                            .font(.system(size: 14))
                            .foregroundStyle(Design.Brand.accent)
                            .frame(width: 20, alignment: .center)

                        Text("Chat Wallpaper")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.foreground)

                        Spacer()

                        Text(settingsStore.settings.chatWallpaper.label)
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.secondaryForeground)

                        Image(systemName: "chevron.right")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                    .frame(minHeight: Design.Size.minTapTarget)
                }
                .buttonStyle(.plain)

                // Chat text color. The MessageBubble renderer already reads
                // `chatTextColorHex` and falls back to the theme foreground;
                // this is the write side that was missing (Build 100).
                VStack(alignment: .leading, spacing: 8) {
                    Text("Chat Text Color")
                        .brandEyebrow()
                    HStack(spacing: Design.Spacing.sm) {
                        ColorPicker(
                            "Text color",
                            selection: chatTextColorBinding,
                            supportsOpacity: false
                        )
                        .font(Design.Typography.callout)
                        .foregroundStyle(Design.Colors.foreground)

                        Spacer()

                        if settingsStore.settings.chatTextColorHex != nil {
                            Button("Reset") {
                                settingsStore.settings.chatTextColorHex = nil
                            }
                            .font(Design.Typography.caption2)
                            .foregroundStyle(Design.Brand.accent)
                        }
                    }
                }
                .accessibilityIdentifier("settings.appearance.chatTextColor")

                Divider()
                    .overlay(Design.Colors.divider)

                // Build 118: app display name — shows in the sessions sidebar
                // header. Defaults to "Kallisti"; users can rename it to match
                // their agent.
                // Build 123: drop the black roundedBorder bar; style like the
                // relay URL field (background capsule + hairline border).
                VStack(alignment: .leading, spacing: 8) {
                    Text("App Name")
                        .brandEyebrow()
                    TextField("Kallisti", text: appDisplayNameBinding)
                        .font(Design.Typography.body)
                        .foregroundStyle(Design.Colors.foreground)
                        .autocorrectionDisabled()
                        .padding(.horizontal, Design.Spacing.md)
                        .padding(.vertical, 10)
                        .background(Design.Colors.background)
                        .overlay(
                            RoundedRectangle(cornerRadius: Design.CornerRadius.lg)
                                .stroke(Design.Colors.border, lineWidth: 1)
                        )
                        .clipShape(RoundedRectangle(cornerRadius: Design.CornerRadius.lg))
                        .accessibilityIdentifier("settings.appearance.appDisplayName")
                }

                Divider()
                    .overlay(Design.Colors.divider)

                // Build 118: alternate app icon picker. Default coin plus the
                // iOS 26 glass UI coin. Uses the asset-catalog alternate-icon
                // API (ASSETCATALOG_COMPILER_ALTERNATE_APPICON_NAMES), so
                // setAlternateIconName swaps the home-screen icon instantly.
                // Build 123: bigger previews fill the row; no dead space
                // beside the icons.
                VStack(alignment: .leading, spacing: 8) {
                    Text("App Icon")
                        .brandEyebrow()
                    HStack(spacing: 24) {
                        appIconButton(name: nil, label: "Default", preview: "AppIconImage")
                        appIconButton(name: "AppIcon-GlassCoin", label: "Glass", preview: "AppIconGlassCoin")
                        Spacer(minLength: 0)
                    }
                }
                .accessibilityIdentifier("settings.appearance.appIcon")
            }
        }
    }

    // MARK: - App Icon (Build 118)

    private var currentAppIconName: String? {
        UIApplication.shared.alternateIconName
    }

    private func appIconButton(name: String?, label: String, preview: String) -> some View {
        let isSelected = currentAppIconName == name
        return Button {
            setAppIcon(name)
        } label: {
            VStack(spacing: 6) {
                Image(preview)
                    .resizable()
                    .frame(width: 72, height: 72)
                    .clipShape(RoundedRectangle(cornerRadius: 16))
                .overlay(
                    RoundedRectangle(cornerRadius: 16)
                        .strokeBorder(
                            isSelected ? Design.Brand.accent : Design.Colors.border,
                            lineWidth: isSelected ? 2.5 : 1
                        )
                )
                Text(label)
                    .font(Design.Typography.caption2)
                    .foregroundStyle(
                        isSelected ? Design.Brand.accent : Design.Colors.secondaryForeground
                    )
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private func setAppIcon(_ name: String?) {
        guard UIApplication.shared.supportsAlternateIcons else { return }
        UIApplication.shared.setAlternateIconName(name) { error in
            if let error {
                NSLog("[Kallisti] setAlternateIconName failed: %@", error.localizedDescription)
            } else {
                settingsStore.settings.appIconName = name
            }
        }
    }

    /// Currently selected Herald appearance, or `nil` when a pre-2.1 preset is active.
    private var selectedAppearance: KallistiAppearance? {
        KallistiAppearance.resolve(
            preset: themeManager.preset,
            colorScheme: themeManager.colorSchemePreference
        )
    }

    private func appearanceRow(_ appearance: KallistiAppearance) -> some View {
        let isSelected = selectedAppearance == appearance
        return Button {
            withAnimation(Design.Motion.quickResponse) {
                themeManager.preset = appearance.preset
                themeManager.colorSchemePreference = appearance.colorScheme
            }
            settingsStore.settings.themePreset = appearance.preset
            settingsStore.settings.colorSchemePreference = appearance.colorScheme
        } label: {
            HStack(spacing: Design.Spacing.sm) {
                // Swatch, ringed so true black stays visible on a dark ground.
                Circle()
                    .fill(appearance.swatch)
                    .frame(width: 22, height: 22)
                    .overlay(
                        Circle().strokeBorder(Design.Colors.borderStrong, lineWidth: 1)
                    )

                VStack(alignment: .leading, spacing: 1) {
                    Text(appearance.label)
                        .font(Design.Typography.callout)
                        .foregroundStyle(Design.Colors.foreground)
                    Text(appearance.detail)
                        .font(Design.Typography.caption2)
                        .foregroundStyle(Design.Colors.tertiaryForeground)
                }

                Spacer(minLength: Design.Spacing.xs)

                if isSelected {
                    Image(systemName: "checkmark")
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(Design.Colors.accentHot)
                }
            }
            .frame(minHeight: Design.Size.minTapTarget)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("settings.appearance.\(appearance.rawValue)")
        .accessibilityAddTraits(isSelected ? [.isButton, .isSelected] : [.isButton])
    }

    private func themeSwatch(_ theme: ThemePreset) -> some View {
        Button {
            withAnimation(Design.Motion.quickResponse) {
                themeManager.preset = theme
            }
            settingsStore.settings.themePreset = theme
        } label: {
            VStack(spacing: 4) {
                Circle()
                    .fill(theme.accent)
                    .frame(width: 32, height: 32)
                    .overlay(
                        Circle()
                            .strokeBorder(
                                themeManager.preset == theme ? Color.white : Color.clear,
                                lineWidth: 2
                            )
                    )
                Text(theme.label)
                    .font(.caption2)
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
        }
        .buttonStyle(.plain)
    }

    private var colorSchemePreferenceBinding: Binding<ColorSchemePreference> {
        Binding(
            get: { themeManager.colorSchemePreference },
            set: { newValue in
                themeManager.colorSchemePreference = newValue
                settingsStore.settings.colorSchemePreference = newValue
            }
        )
    }

    private var chatTextColorBinding: Binding<Color> {
        Binding(
            get: {
                guard let hex = settingsStore.settings.chatTextColorHex,
                      let value = UInt(
                        hex.trimmingCharacters(in: CharacterSet(charactersIn: "# ")),
                        radix: 16
                      )
                else { return Design.Colors.foreground }
                return Color(hex: value)
            },
            set: { newColor in
                guard let hex = newColor.hexString else { return }
                settingsStore.settings.chatTextColorHex = hex
            }
        )
    }

    // MARK: - Agent Tools (Build 128.77)

    /// Cron + Skills moved into Settings and wired to their real views.
    /// Previously only reachable from the iPad sidebar; now every platform
    /// reaches them from Settings (and they actually navigate).
    ///
    /// Routing sits at the top of this group, above Skills: the harness a
    /// coding turn is handed to is the same kind of agent choice as the tools
    /// below it. It keeps its own `Routing` card rather than a row inside this
    /// one, because it reads and writes the daemon itself.
    private var agentToolsSection: some View {
        VStack(spacing: Design.Spacing.lg) {
            RoutingSettingsSection()

            SettingsSectionView(title: "Agent Tools") {
                VStack(spacing: 0) {
                    NavigationLink {
                        SkillsBrowserView()
                    } label: {
                        HStack(spacing: Design.Spacing.sm) {
                            Image(systemName: "wrench.and.screwdriver")
                                .font(.system(size: Design.Size.iconSmall))
                                .foregroundStyle(Design.Colors.secondaryForeground)
                                .frame(width: 24)
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Skills")
                                    .font(Design.Typography.body)
                                    .foregroundStyle(Design.Colors.foreground)
                                Text("Browse and manage agent skills")
                                    .font(Design.Typography.footnote)
                                    .foregroundStyle(Design.Colors.secondaryForeground)
                            }
                            Spacer()
                            Image(systemName: "chevron.right")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }
                        .padding(.horizontal, Design.Spacing.lg)
                        .padding(.vertical, Design.Spacing.md)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)

                    sectionDivider

                    NavigationLink {
                        CronManagerView()
                    } label: {
                        HStack(spacing: Design.Spacing.sm) {
                            Image(systemName: "clock.badge")
                                .font(.system(size: Design.Size.iconSmall))
                                .foregroundStyle(Design.Colors.secondaryForeground)
                                .frame(width: 24)
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Cron Jobs")
                                    .font(Design.Typography.body)
                                    .foregroundStyle(Design.Colors.foreground)
                                Text("Scheduled automations and recurring tasks")
                                    .font(Design.Typography.footnote)
                                    .foregroundStyle(Design.Colors.secondaryForeground)
                            }
                            Spacer()
                            Image(systemName: "chevron.right")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }
                        .padding(.horizontal, Design.Spacing.lg)
                        .padding(.vertical, Design.Spacing.md)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
            }
        }
    }

    // MARK: - Preferences

    private var turnFooterSection: some View {
        TurnFooterSettingsSection()
    }

    private var preferencesSection: some View {
        SettingsSectionView(title: "Preferences") {
            VStack(spacing: 0) {
                settingsToggle(
                    icon: "bell.fill",
                    iconColor: Design.Colors.foreground,
                    title: "Notifications",
                    isOn: notificationsBinding
                )

                sectionDivider

                settingsToggle(
                    icon: "hand.tap.fill",
                    iconColor: Design.Colors.foreground,
                    title: "Haptic Feedback",
                    isOn: hapticBinding
                )

                sectionDivider

                settingsToggle(
                    icon: "return",
                    iconColor: Design.Colors.foreground,
                    title: "Enter to Send",
                    isOn: enterToSendBinding
                )

                sectionDivider

                settingsToggle(
                    icon: "steeringwheel",
                    iconColor: Design.Colors.foreground,
                    title: "Long Press to Queue",
                    subtitle: "Hold the send button to queue a message behind the current reply",
                    isOn: longPressToQueueBinding
                )

                sectionDivider

                settingsToggle(
                    icon: "sidebar.left",
                    iconColor: Design.Colors.foreground,
                    title: "Auto-Close Sidebar",
                    subtitle: "Close the sidebar after selecting a conversation",
                    isOn: autoCloseSidebarBinding
                )

                sectionDivider

                settingsToggle(
                    icon: "brain",
                    iconColor: Design.Colors.foreground,
                    title: "Show Reasoning",
                    isOn: showReasoningBinding
                )



                sectionDivider

                settingsToggle(
                    icon: "bolt.fill",
                    iconColor: Design.Colors.foreground,
                    title: "Streaming",
                    isOn: useStreamingBinding
                )

                sectionDivider

            }
        }
    }

    // MARK: - Chat Display Mode (Build 128.74)

    private var chatDisplayModePicker: some View {
        HStack {
            Label("Chat Display", systemImage: "terminal.fill")
                .font(Design.Typography.body)
                .foregroundStyle(Design.Colors.foreground)

            Spacer()

            Picker("", selection: chatDisplayModeBinding) {
                ForEach(ChatDisplayMode.allCases, id: \.self) { mode in
                    Text(mode.displayLabel).tag(mode)
                }
            }
            .pickerStyle(.menu)
            .tint(Design.Colors.secondaryForeground)
        }
        .padding(.horizontal, Design.Spacing.lg)
        .padding(.vertical, Design.Spacing.md)
    }

    private var chatDisplayModeBinding: Binding<ChatDisplayMode> {
        Binding(
            get: { settingsStore.settings.chatDisplayMode },
            set: { settingsStore.settings.chatDisplayMode = $0 }
        )
    }



    /// The models this section presents as voice models: the one the daemon is
    /// speaking with, its own default, and any it reports as voice models. The
    /// rest of the catalogue is deliberately absent.
    private var voiceModelOptions: [String] {
        var options: [String] = []
        for model in [speechCurrentModel, speechDefaultModel] + speechVoiceModels
        where !model.isEmpty && !options.contains(model) {
            options.append(model)
        }
        return options
    }

    /// True when the chosen model came from the wide catalogue rather than the
    /// short voice list, so the warning under the picker is warranted.
    private var speechModelIsUnproven: Bool {
        !speechModel.isEmpty && !voiceModelOptions.contains(speechModel)
    }

    private func chooseProvisionedModel(_ model: String) {
        guard model != speechModel else { return }
        speechModel = model
        Task { await chooseSpeechModel(model) }
    }

    private var speechModelBinding: Binding<String> {
        Binding(
            get: { speechModel },
            set: { chosen in
                speechModel = chosen
                Task { await chooseSpeechModel(chosen) }
            }
        )
    }

    /// The daemon's current voice model, its default, the optional voice-model
    /// list, and the wider provisioned catalogue.
    ///
    /// `force` re-asks after a stored engine or endpoint, which would otherwise
    /// be a no-op on a list this screen has already read once.
    private func loadSpeechModels(force: Bool = false) async {
        guard force || !speechModelsLoaded else { return }
        speechModelsLoaded = true
        guard let base = speechBaseURL else {
            speechError = "No daemon is paired, so there is no speech model to list."
            return
        }
        var request = URLRequest(url: base.daemonAPIURL(path: "/v1/speech"))
        if let token = await sessionStore.currentAccessToken(), !token.isEmpty {
            request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        }
        do {
            var (data, response) = try await URLSession.shared.data(for: request)
            // A 401 here is an expired access token, not a refusal: refresh once
            // and ask again before saying anything about the daemon.
            if let http = response as? HTTPURLResponse, http.statusCode == 401 {
                await sessionStore.refreshAccessTokenIfNeeded()
                if let token = await sessionStore.currentAccessToken(), !token.isEmpty {
                    request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
                    (data, response) = try await URLSession.shared.data(for: request)
                }
            }
            guard let http = response as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
                let status = (response as? HTTPURLResponse)?.statusCode ?? -1
                speechError = "The daemon refused the speech list (\(status))."
                return
            }
            struct Speech: Decodable {
                let model: String
                let defaultModel: String?
                let models: [String]
                let voiceModels: [String]?
                // The engine fields are optional so a daemon that predates them
                // still lists its models instead of failing the whole read.
                let engine: String?
                let chatBaseURL: String?
                let chatModel: String?

                enum CodingKeys: String, CodingKey {
                    case model
                    case defaultModel = "default_model"
                    case models
                    case voiceModels = "voice_models"
                    case engine
                    case chatBaseURL = "chat_base_url"
                    case chatModel = "chat_model"
                }
            }
            let speech = try JSONDecoder().decode(Speech.self, from: data)
            speechCurrentModel = speech.model
            speechModel = speech.model
            speechDefaultModel = speech.defaultModel ?? ""
            speechVoiceModels = speech.voiceModels ?? []
            speechModels = speech.models
            speechEngines = speechEngineNames(from: data)
            speechEngine = speech.engine ?? ""
            speechCurrentEngine = speechEngine
            speechChatBaseURL = speech.chatBaseURL ?? ""
            speechChatModel = speech.chatModel ?? ""
            speechError = voiceModelOptions.isEmpty
                ? "The daemon reports no voice model to choose from."
                : nil
        } catch {
            speechError = "The speech list could not be read: \(error.localizedDescription)"
        }
    }

    private func chooseSpeechModel(_ model: String) async {
        guard let base = speechBaseURL else { return }
        var request = URLRequest(url: base.daemonAPIURL(path: "/v1/speech"))
        request.httpMethod = "PUT"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        if let token = await sessionStore.currentAccessToken(), !token.isEmpty {
            request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        }
        request.httpBody = try? JSONSerialization.data(withJSONObject: ["model": model])
        do {
            let (_, response) = try await URLSession.shared.data(for: request)
            guard let http = response as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
                speechError = "The daemon refused the model, so it is still speaking with the old one."
                return
            }
            speechError = nil
        } catch {
            speechError = "The model could not be stored: \(error.localizedDescription)"
        }
    }

    private var speechBaseURL: URL? {
        guard let base = settingsStore.settings.relayConfiguration.activeBaseURLString
            ?? pairingStore.pairedRelayConfiguration?.baseURLString, !base.isEmpty
        else { return nil }
        return URL(string: base)
    }

    // MARK: - Speech engine and chat endpoint

    /// The engine names from a speech read.
    ///
    /// Read on its own rather than decoded with the models: an engine list this
    /// build does not expect must not take the voice-model list down with it. A
    /// daemon that names an engine as a bare string and one that describes it as
    /// a record are both read; only the name is shown.
    private func speechEngineNames(from data: Data) -> [String] {
        guard let object = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let entries = object["engines"] as? [Any]
        else { return [] }
        var names: [String] = []
        for entry in entries {
            if let name = entry as? String, !name.isEmpty {
                names.append(name)
            } else if let record = entry as? [String: Any],
                      let name = record["id"] as? String, !name.isEmpty {
                names.append(name)
            }
        }
        return names
    }

    /// The engines the daemon offers, plus the one it is running in case it
    /// reports an engine outside its own list - the same shape as the voice
    /// model options, so the picker never shows a selection it cannot render.
    private var speechEngineOptions: [String] {
        var options: [String] = []
        for engine in speechEngines + [speechCurrentEngine]
        where !engine.isEmpty && !options.contains(engine) {
            options.append(engine)
        }
        return options
    }

    private var speechEngineBinding: Binding<String> {
        Binding(
            get: { speechEngine },
            set: { chosen in
                // The picker moves first and the daemon answers second; a
                // refusal puts it back, so the row never claims an engine the
                // daemon is not running.
                guard chosen != speechEngine else { return }
                speechEngine = chosen
                Task { await storeSpeechEngine(chosen) }
            }
        )
    }

    private func storeSpeechEngine(_ engine: String) async {
        guard !engine.isEmpty else { return }
        isStoringSpeechEngine = true
        defer { isStoringSpeechEngine = false }
        let outcome = await putSpeech("/v1/speech/engine", body: ["engine": engine])
        switch outcome {
        case .stored:
            speechEngineError = nil
            // The daemon stored it, so it is now the engine it reports; the
            // reload below only fills in the lists that came with it.
            speechCurrentEngine = engine
            await loadSpeechModels(force: true)
        case .refused(let status, let body):
            speechEngineError = speechRefusalMessage(status: status, body: body)
            restoreSpeechEngine()
        case .failed(let reason):
            speechEngineError = "The engine could not be stored: \(reason)"
            restoreSpeechEngine()
        case .offline:
            speechEngineError = "No daemon is paired, so there is no engine to store."
            restoreSpeechEngine()
        }
    }

    /// Store the endpoint and model the daemon should speak and transcribe
    /// through. Both keys always travel; a field the person cleared sends null,
    /// which is how the daemon is told to fall back to its own provider.
    private func storeSpeechChat() async {
        let baseURL = speechChatBaseURL.trimmingCharacters(in: .whitespacesAndNewlines)
        let model = speechChatModel.trimmingCharacters(in: .whitespacesAndNewlines)
        isStoringSpeechEngine = true
        defer { isStoringSpeechEngine = false }
        let outcome = await putSpeech(
            "/v1/speech/chat",
            body: [
                "base_url": baseURL.isEmpty ? NSNull() : baseURL,
                "model": model.isEmpty ? NSNull() : model,
            ]
        )
        switch outcome {
        case .stored:
            speechEngineError = nil
            await loadSpeechModels(force: true)
        case .refused(let status, let body):
            // The endpoint and model fields keep what the person typed: a
            // refusal is answerable, and retyping it is not.
            speechEngineError = speechRefusalMessage(status: status, body: body)
        case .failed(let reason):
            speechEngineError = "The endpoint could not be stored: \(reason)"
        case .offline:
            speechEngineError = "No daemon is paired, so there is no endpoint to store."
        }
    }

    /// Put the picker back on the engine the daemon last reported. Only the
    /// selection moves; the endpoint and model fields keep their contents.
    private func restoreSpeechEngine() {
        guard !speechCurrentEngine.isEmpty else { return }
        speechEngine = speechCurrentEngine
    }

    /// What one speech PUT came back with. The body is kept only for a refusal,
    /// because that is the reply the daemon explains itself in.
    private enum SpeechPutOutcome {
        case stored
        case refused(status: Int, body: Data)
        case failed(reason: String)
        case offline
    }

    /// ONE write against the daemon's speech settings.
    ///
    /// A 401 is an expired access token rather than a refusal, so it refreshes
    /// once and asks again - the same rule the speech list follows - before
    /// anything is reported. A 403 means this phone was paired without
    /// administration, which is not something the person can retype their way
    /// out of, so it gets its own sentence instead of a code.
    private func putSpeech(_ path: String, body: [String: Any]) async -> SpeechPutOutcome {
        guard let base = speechBaseURL else { return .offline }
        var request = URLRequest(url: base.appending(path: path))
        request.httpMethod = "PUT"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        if let token = await sessionStore.currentAccessToken(), !token.isEmpty {
            request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        }
        request.httpBody = try? JSONSerialization.data(withJSONObject: body)
        do {
            var (data, response) = try await URLSession.shared.data(for: request)
            if let http = response as? HTTPURLResponse, http.statusCode == 401 {
                await sessionStore.refreshAccessTokenIfNeeded()
                if let token = await sessionStore.currentAccessToken(), !token.isEmpty {
                    request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
                    (data, response) = try await URLSession.shared.data(for: request)
                }
            }
            guard let http = response as? HTTPURLResponse else {
                return .failed(reason: "the daemon sent no answer")
            }
            guard (200..<300).contains(http.statusCode) else {
                return .refused(status: http.statusCode, body: data)
            }
            return .stored
        } catch {
            return .failed(reason: error.localizedDescription)
        }
    }

    /// The daemon's refusal in words. 403 is a pairing limit, not a bad value,
    /// so it says the one thing worth knowing; anything else names the code and
    /// status the daemon answered with.
    private func speechRefusalMessage(status: Int, body: Data) -> String {
        if status == 403 {
            return "This phone was paired without administration, so the daemon refuses the engine change."
        }
        var code = "unknown"
        var message = ""
        if let object = (try? JSONSerialization.jsonObject(with: body)) as? [String: Any] {
            if let raw = object["code"] {
                code = String(describing: raw)
            }
            if let raw = object["message"] as? String, !raw.isEmpty {
                message = raw
            }
        }
        let refusal = "The daemon refused (\(code), \(status))."
        return message.isEmpty ? refusal : "\(refusal) \(message)"
    }

    /// A labelled daemon field: the name above, the daemon's current value
    /// inside, and the placeholder standing in for "not set".
    private func speechField(
        _ label: String,
        placeholder: String,
        text: Binding<String>,
        keyboard: UIKeyboardType
    ) -> some View {
        VStack(alignment: .leading, spacing: Design.Spacing.xxxs) {
            Text(label)
                .font(Design.Typography.caption)
                .foregroundStyle(Design.Colors.secondaryForeground)

            TextField(placeholder, text: text)
                .textInputAutocapitalization(.never)
                .keyboardType(keyboard)
                .autocorrectionDisabled()
                .font(Design.Typography.callout)
                .foregroundStyle(Design.Colors.foreground)
                .padding(Design.Spacing.md)
                .background(Design.Colors.background)
                .overlay(
                    RoundedRectangle(cornerRadius: Design.CornerRadius.lg)
                        .stroke(Design.Colors.border, lineWidth: 1)
                )
                .clipShape(RoundedRectangle(cornerRadius: Design.CornerRadius.lg))
        }
    }

    /// The daemon's engine, and the chat endpoint it uses instead of its own
    /// provider when that engine is a chat model. The engine list is the
    /// daemon's own; one that predates the field offers nothing and the picker
    /// stays inert.
    private var speechEngineBlock: some View {
        VStack(alignment: .leading, spacing: Design.Spacing.xs) {
            HStack(spacing: Design.Spacing.sm) {
                Image(systemName: "cpu")
                    .font(.system(size: 14))
                    .foregroundStyle(Design.Brand.accent)
                    .frame(width: 20, alignment: .center)

                Text("Engine")
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.foreground)

                Spacer()

                Picker("Engine", selection: speechEngineBinding) {
                    if !speechEngineOptions.contains(speechEngine), !speechEngine.isEmpty {
                        Text(speechEngine).tag(speechEngine)
                    }
                    ForEach(speechEngineOptions, id: \.self) { engine in
                        Text(engine).tag(engine)
                    }
                }
                .pickerStyle(.menu)
                .tint(Design.Colors.secondaryForeground)
                .disabled(speechEngineOptions.isEmpty || isStoringSpeechEngine)
                .accessibilityIdentifier("settings.speech.engine")
            }

            Text("The engine the daemon speaks and transcribes with.")
                .font(Design.Typography.caption)
                .foregroundStyle(Design.Colors.secondaryForeground)
                .fixedSize(horizontal: false, vertical: true)

            if speechEngine == "chat-audio" {
                VStack(alignment: .leading, spacing: Design.Spacing.sm) {
                    speechField(
                        "Endpoint",
                        placeholder: "the daemon's provider",
                        text: $speechChatBaseURL,
                        keyboard: .URL
                    )

                    speechField(
                        "Model",
                        placeholder: "the provider's default model",
                        text: $speechChatModel,
                        keyboard: .default
                    )

                    Button {
                        Task { await storeSpeechChat() }
                    } label: {
                        HStack(spacing: Design.Spacing.sm) {
                            if isStoringSpeechEngine {
                                ProgressView()
                                    .controlSize(.small)
                                    .tint(Design.Brand.accent)
                            } else {
                                Image(systemName: "checkmark.circle.fill")
                                    .font(.system(size: 14))
                                    .foregroundStyle(Design.Brand.accent)
                                    .frame(width: 20, alignment: .center)
                            }

                            Text(isStoringSpeechEngine ? "Saving…" : "Save")
                                .font(Design.Typography.callout)
                                .foregroundStyle(
                                    isStoringSpeechEngine
                                        ? Design.Colors.secondaryForeground
                                        : Design.Colors.foreground
                                )

                            Spacer()
                        }
                        .frame(minHeight: Design.Size.minTapTarget)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .disabled(isStoringSpeechEngine)
                    .accessibilityIdentifier("settings.speech.engineSave")

                    Text("Spoken and transcribed through this endpoint. Leave it empty to use the daemon's provider.")
                        .font(Design.Typography.caption)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .padding(.top, Design.Spacing.xxs)
            }

            if let speechEngineError {
                Text(speechEngineError)
                    .font(Design.Typography.caption)
                    .foregroundStyle(Design.Colors.warning)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityIdentifier("settings.speech.engineError")
            }
        }
        .padding(.vertical, Design.Spacing.xs)
    }

    private var sttEngineBinding: Binding<SpeechEnginePreference> {
        Binding(
            get: {
                settingsStore.settings.sttEnginePreference
                    .flatMap { SpeechEnginePreference(rawValue: $0) } ?? .auto
            },
            set: { settingsStore.settings.sttEnginePreference = $0.rawValue }
        )
    }

    private var ttsEngineBinding: Binding<SpeechEnginePreference> {
        Binding(
            get: {
                settingsStore.settings.ttsEnginePreference
                    .flatMap { SpeechEnginePreference(rawValue: $0) } ?? .auto
            },
            set: { settingsStore.settings.ttsEnginePreference = $0.rawValue }
        )
    }

    private var reasoningEffortBinding: Binding<ReasoningEffort> {
        Binding(
            get: { settingsStore.settings.reasoningEffort },
            set: { settingsStore.settings.reasoningEffort = $0 }
        )
    }


    // MARK: - Voice (Mimo TTS)

    private var voiceSection: some View {
        SettingsSectionView(title: "Voice") {
            VStack(spacing: 0) {
                settingsToggle(
                    icon: "speaker.wave.2.fill",
                    iconColor: Design.Brand.accent,
                    title: "Text-to-Speech",
                    isOn: ttsEnabledBinding
                )

                if settingsStore.settings.ttsEnabled {
                    sectionDivider

                    VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                        HStack(spacing: Design.Spacing.sm) {
                            Image(systemName: "waveform.badge.mic")
                                .font(.system(size: 14))
                                .foregroundStyle(Design.Brand.accent)
                                .frame(width: 20, alignment: .center)

                            Picker("Engine", selection: ttsEngineBinding) {
                                ForEach([SpeechEnginePreference.auto, .daemon], id: \.self) { engine in
                                    Text(engine.title).tag(engine)
                                }
                            }
                            .pickerStyle(.menu)
                            .tint(Design.Colors.secondaryForeground)
                        }

                        Text(settingsStore.settings.ttsEnginePreference.flatMap { SpeechEnginePreference(rawValue: $0) }?.detail
                             ?? SpeechEnginePreference.auto.detail)
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                    .padding(.vertical, Design.Spacing.xs)

                    sectionDivider

                    VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                        HStack(spacing: Design.Spacing.sm) {
                            Image(systemName: "mic.fill")
                                .font(.system(size: 14))
                                .foregroundStyle(Design.Brand.accent)
                                .frame(width: 20, alignment: .center)

                            Picker("Microphone", selection: sttEngineBinding) {
                                ForEach([SpeechEnginePreference.auto, .daemon], id: \.self) { engine in
                                    Text(engine.title).tag(engine)
                                }
                            }
                            .pickerStyle(.menu)
                            .tint(Design.Colors.secondaryForeground)
                        }

                        Text("Where your words are turned into text. Automatic uses the daemon's transcription endpoint, which runs whatever model the daemon is configured with.")
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                    .padding(.vertical, Design.Spacing.xs)

                    sectionDivider

                    // The daemon's engine, beside the voice model: the two
                    // choices that decide where speech goes and what it is.
                    speechEngineBlock

                    sectionDivider

                    VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                        HStack(spacing: Design.Spacing.sm) {
                            Image(systemName: "waveform")
                                .font(.system(size: 14))
                                .foregroundStyle(.orange)
                                .frame(width: 20, alignment: .center)

                            Text("Voice model")
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.foreground)

                            Spacer()

                            Picker("Voice model", selection: speechModelBinding) {
                                if !voiceModelOptions.contains(speechModel), !speechModel.isEmpty {
                                    Text(speechModel).tag(speechModel)
                                }
                                ForEach(voiceModelOptions, id: \.self) { model in
                                    Text(model).tag(model)
                                }
                            }
                            .pickerStyle(.menu)
                            .tint(Design.Colors.secondaryForeground)
                            .disabled(voiceModelOptions.isEmpty)
                        }

                        Text(speechError ?? "The daemon speaks with the model picked here. Only models it reports as voice models are listed; the rest of the catalogue is unproven for speech.")
                            .font(Design.Typography.caption)
                            .foregroundStyle(speechError == nil ? Design.Colors.secondaryForeground : Design.Colors.warning)
                            .fixedSize(horizontal: false, vertical: true)

                        if speechModelIsUnproven {
                            Text("This model is not a known voice model. If it cannot synthesize, speech fails on the next answer.")
                                .font(Design.Typography.caption)
                                .foregroundStyle(Design.Colors.warning)
                                .fixedSize(horizontal: false, vertical: true)
                        }

                        if !speechModels.isEmpty {
                            DisclosureGroup {
                                ForEach(speechModels, id: \.self) { model in
                                    Button {
                                        chooseProvisionedModel(model)
                                    } label: {
                                        VStack(alignment: .leading, spacing: Design.Spacing.xxxs) {
                                            HStack(spacing: Design.Spacing.xs) {
                                                Text(model)
                                                    .font(Design.Typography.codeSmall)
                                                    .foregroundStyle(Design.Colors.foreground)

                                                if model == speechModel {
                                                    Image(systemName: "checkmark")
                                                        .font(.system(size: 11, weight: .semibold))
                                                        .foregroundStyle(Design.Brand.accent)
                                                }
                                            }

                                            Text("Chat model. Not known to support speech.")
                                                .font(Design.Typography.caption2)
                                                .foregroundStyle(Design.Colors.secondaryForeground)
                                        }
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                        .contentShape(Rectangle())
                                    }
                                    .buttonStyle(.plain)
                                    .padding(.vertical, Design.Spacing.xxs)
                                }
                            } label: {
                                VStack(alignment: .leading, spacing: Design.Spacing.xxxs) {
                                    Text("All provisioned models")
                                        .font(Design.Typography.callout)
                                        .foregroundStyle(Design.Colors.foreground)

                                    Text("The daemon's raw model catalogue. These are chat models; none is known to support speech.")
                                        .font(Design.Typography.caption2)
                                        .foregroundStyle(Design.Colors.secondaryForeground)
                                        .fixedSize(horizontal: false, vertical: true)
                                }
                            }
                            .tint(Design.Colors.secondaryForeground)
                        }
                    }
                    .padding(.vertical, Design.Spacing.xs)
                    .task { await loadSpeechModels() }

                    sectionDivider

                    VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                        HStack(spacing: Design.Spacing.sm) {
                            Image(systemName: "person.wave.2.fill")
                                .font(.system(size: 14))
                                .foregroundStyle(.purple)
                                .frame(width: 20, alignment: .center)

                            Text("Voice")
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.foreground)

                            Spacer()

                            Picker("Voice", selection: ttsVoiceBinding) {
                                ForEach(SpeechVoice.allCases, id: \.rawValue) { v in
                                    Text(v.rawValue).tag(v.rawValue)
                                }
                            }
                            .pickerStyle(.menu)
                            .tint(Design.Brand.accent)
                        }

                        Text("English: Mia, Chloe, Milo, Dean — Chinese: 冰糖, 茉莉, 苏打, 白桦")
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                    .frame(minHeight: Design.Size.minTapTarget)

                    sectionDivider

                    // Mimo TTS model selector
                    HStack {
                        Text("Mimo model")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.foreground)
                        Spacer()
                        Picker("Mimo model", selection: mimoModelBinding) {
                            Text("Built-in voices").tag("mimo-v2.5-tts")
                            Text("Voice design").tag("mimo-v2.5-tts-voicedesign")
                            Text("Voice clone").tag("mimo-v2.5-tts-voiceclone")
                        }
                        .pickerStyle(.menu)
                        .tint(Design.Brand.accent)
                    }
                    .frame(minHeight: Design.Size.minTapTarget)

                    sectionDivider

                    TextField("Voice style (director notes)", text: mimoVoiceStyleBinding, axis: .vertical)
                        .lineLimit(1...4)
                        .textFieldStyle(.plain)

                    if settingsStore.settings.mimoTTSModel == "mimo-v2.5-tts-voicedesign"
                        && settingsStore.settings.mimoVoiceStyle.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                        Text("Voice design requires a style description.")
                            .font(Design.Typography.caption)
                            .foregroundStyle(.orange)
                    }

                    sectionDivider

                    settingsToggle(
                        icon: "waveform",
                        iconColor: .blue,
                        title: "Auto-Speak in Talk",
                        isOn: ttsAutoSpeakBinding
                    )

                    sectionDivider

                    settingsToggle(
                        icon: "text.word.spacing",
                        iconColor: .green,
                        title: "Speak During Streaming",
                        isOn: ttsAutoSpeakDuringStreamingBinding
                    )

                    if settingsStore.settings.ttsAutoSpeakDuringStreaming {
                        Text("Sentences are spoken as they complete during streaming.")
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                            .padding(.horizontal, Design.Spacing.lg)
                    }

                    sectionDivider

                    // Apple TTS Fallback Rate
                    VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                        HStack(spacing: Design.Spacing.sm) {
                            Image(systemName: "speedometer")
                                .font(.system(size: 14))
                                .foregroundStyle(.cyan)
                                .frame(width: 20, alignment: .center)

                            Text("Apple TTS Speed")
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.foreground)

                            Spacer()

                            Text("\(String(format: "%.1f", settingsStore.settings.ttsAppleRate))x")
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }

                        Slider(value: ttsAppleRateBinding, in: 0.4...2.0, step: 0.1)
                            .tint(Design.Brand.accent)
                    }
                    .frame(minHeight: Design.Size.minTapTarget)

                    sectionDivider

                    // Apple TTS Voice Picker
                    VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                        HStack(spacing: Design.Spacing.sm) {
                            Image(systemName: "person.wave.2")
                                .font(.system(size: 14))
                                .foregroundStyle(.purple)
                                .frame(width: 20, alignment: .center)

                            Text("Apple TTS Voice")
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.foreground)

                            Spacer()

                            Picker("Apple TTS Voice", selection: ttsAppleVoiceIdentifierBinding) {
                                ForEach(availableAppleVoices, id: \.identifier) { voice in
                                    Text(voice.name).tag(voice.identifier)
                                }
                            }
                            .pickerStyle(.menu)
                            .tint(Design.Brand.accent)
                        }

                        Text("Select an English voice for Apple TTS fallback")
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                    .frame(minHeight: Design.Size.minTapTarget)

                    sectionDivider

                    // Test Voice Button
                    Button {
                        Task { await testAppleTTS() }
                    } label: {
                        HStack(spacing: Design.Spacing.sm) {
                            if isTestingTTS {
                                ProgressView()
                                    .controlSize(.small)
                                    .tint(Design.Brand.accent)
                            } else {
                                Image(systemName: "play.circle.fill")
                                    .font(.system(size: 14))
                                    .foregroundStyle(Design.Brand.accent)
                                    .frame(width: 20, alignment: .center)
                            }

                            Text(isTestingTTS ? "Speaking..." : "Test Voice")
                                .font(Design.Typography.callout)
                                .foregroundStyle(isTestingTTS ? Design.Colors.secondaryForeground : Design.Colors.foreground)

                            Spacer()

                            if !isTestingTTS {
                                Text("Apple TTS")
                                    .font(Design.Typography.caption)
                                    .foregroundStyle(Design.Colors.secondaryForeground)
                            }
                        }
                        .frame(minHeight: Design.Size.minTapTarget)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .disabled(isTestingTTS)
                }
            }
        }
        .task {
            // Migrate from UserDefaults to Keychain (one-time)
            if let legacy = UserDefaults.standard.string(forKey: "mimo.apiKey"),
               await mimoKeychain.retrieve(key: "mimo.apiKey") == nil {
                await mimoKeychain.store(key: "mimo.apiKey", value: legacy)
                UserDefaults.standard.removeObject(forKey: "mimo.apiKey")
            }
            mimoAPIKey = await mimoKeychain.retrieve(key: "mimo.apiKey") ?? ""

            // Build 70: AUX model configuration is loaded on the container
            // at connection time (Infrastructure stays warm). Nothing to
            // create here - container.auxService is already wired.
        }
    }

    // MARK: - Quorum

    /// How meetings are recorded and summarised. Unlike the Notes sections this one is on
    /// every device: a meeting is recorded on the phone in the pocket.
    private var quorumSection: some View {
        SettingsSectionView(title: "Quorum") {
            VStack(alignment: .leading, spacing: Design.Spacing.sm) {
                quorumToggle(
                    icon: "sparkles",
                    title: "Summarise when a meeting ends",
                    detail: "Off saves the transcript and waits for the Summarise button.",
                    isOn: Binding(
                        get: { settingsStore.settings.quorumAutoSummarise },
                        set: { settingsStore.settings.quorumAutoSummarise = $0 }
                    )
                )

                sectionDivider

                quorumToggle(
                    icon: "textformat",
                    title: "Name meetings from the summary",
                    detail: "Replaces the default date title with one the summary suggests.",
                    isOn: Binding(
                        get: { settingsStore.settings.quorumAutoTitle },
                        set: { settingsStore.settings.quorumAutoTitle = $0 }
                    )
                )

                sectionDivider

                quorumToggle(
                    icon: "person.2.wave.2",
                    title: "Identify speakers",
                    detail: "Works out who is speaking and names people from how they are addressed and introduced.",
                    isOn: Binding(
                        get: { settingsStore.settings.quorumIdentifySpeakers },
                        set: { settingsStore.settings.quorumIdentifySpeakers = $0 }
                    )
                )

                if settingsStore.settings.quorumIdentifySpeakers {
                    HStack(spacing: Design.Spacing.sm) {
                        Image(systemName: "person.text.rectangle")
                            .font(.system(size: 14))
                            .foregroundStyle(Design.Brand.primary)
                            .frame(width: 20, alignment: .center)
                        VStack(alignment: .leading, spacing: 2) {
                            Text("People you expect")
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.foreground)
                            TextField(
                                "Sam, Dana, Priya",
                                text: Binding(
                                    get: { settingsStore.settings.quorumKnownNames },
                                    set: { settingsStore.settings.quorumKnownNames = $0 }
                                ),
                                axis: .vertical
                            )
                            .font(Design.Typography.callout)
                            .textInputAutocapitalization(.words)
                            .autocorrectionDisabled()
                            Text("Names to listen for, separated by commas. It helps spell and catch them; it never counts as proof anyone was there.")
                                .font(Design.Typography.caption)
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }
                    }
                    .frame(minHeight: Design.Size.minTapTarget)
                }

                sectionDivider

                quorumToggle(
                    icon: "phone.arrow.down.left",
                    title: "Resume after a call or alarm",
                    detail: "When something else lets go of the microphone, carry on without a tap.",
                    isOn: Binding(
                        get: { settingsStore.settings.quorumAutoResume },
                        set: { settingsStore.settings.quorumAutoResume = $0 }
                    )
                )

                sectionDivider

                Menu {
                    ForEach(QuorumPreferences.chunkChoices, id: \.self) { seconds in
                        Button {
                            settingsStore.settings.quorumChunkSeconds = seconds
                        } label: {
                            if Int(settingsStore.settings.quorumChunkSeconds) == Int(seconds) {
                                Label("\(Int(seconds)) seconds", systemImage: "checkmark")
                            } else {
                                Text("\(Int(seconds)) seconds")
                            }
                        }
                    }
                } label: {
                    HStack(spacing: Design.Spacing.sm) {
                        Image(systemName: "waveform.badge.mic")
                            .font(.system(size: 14))
                            .foregroundStyle(Design.Brand.primary)
                            .frame(width: 20, alignment: .center)
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Transcribe every")
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.foreground)
                            Text("Shorter shows text sooner. Longer makes fewer requests.")
                                .font(Design.Typography.caption)
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }
                        Spacer()
                        Text("\(Int(settingsStore.settings.quorumChunkSeconds)) s")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                    .frame(minHeight: Design.Size.minTapTarget)
                    .contentShape(Rectangle())
                }

                sectionDivider

                Button {
                    isQuorumModelPickerPresented = true
                } label: {
                    HStack(spacing: Design.Spacing.sm) {
                        Image(systemName: "cpu")
                            .font(.system(size: 14))
                            .foregroundStyle(Design.Brand.primary)
                            .frame(width: 20, alignment: .center)
                        Text("Summary model")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.foreground)
                        Spacer()
                        Text(quorumModelLabel)
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                        Image(systemName: "chevron.right")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                    .frame(minHeight: Design.Size.minTapTarget)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .task {
                    if modelStore.models.isEmpty {
                        await modelStore.loadModels()
                    }
                }

                Text("A meeting keeps recording while you use Chat or other apps. Audio is sent to your daemon for transcription; the transcript and summary are saved on this phone.")
                    .font(Design.Typography.caption)
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
        }
    }

    private func quorumToggle(icon: String, title: String, detail: String, isOn: Binding<Bool>) -> some View {
        Toggle(isOn: isOn) {
            HStack(spacing: Design.Spacing.sm) {
                Image(systemName: icon)
                    .font(.system(size: 14))
                    .foregroundStyle(Design.Brand.primary)
                    .frame(width: 20, alignment: .center)
                VStack(alignment: .leading, spacing: 2) {
                    Text(title)
                        .font(Design.Typography.callout)
                        .foregroundStyle(Design.Colors.foreground)
                    Text(detail)
                        .font(Design.Typography.caption)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                }
            }
            .frame(minHeight: Design.Size.minTapTarget)
        }
        .tint(Design.Brand.accent)
    }

    private var quorumModelLabel: String {
        guard let name = settingsStore.settings.quorumSummaryModelName, !name.isEmpty else {
            return "Default (chat model)"
        }
        if let provider = settingsStore.settings.quorumSummaryProvider, !provider.isEmpty {
            return "\(provider)/\(name)"
        }
        return name
    }

    // MARK: - Notes

    /// Editing defaults for the Notes workspace. Separate from Notes Sync so
    /// how a new page is set up is not buried under a sync cadence.
    private var notesDefaultsSection: some View {
        SettingsSectionView(title: "Notes") {
            VStack(alignment: .leading, spacing: Design.Spacing.sm) {
                Toggle(isOn: Binding(
                    get: { settingsStore.settings.notesDefaultLinesEnabled },
                    set: { settingsStore.settings.notesDefaultLinesEnabled = $0 }
                )) {
                    HStack(spacing: Design.Spacing.sm) {
                        Image(systemName: "ruler")
                            .font(.system(size: 14))
                            .foregroundStyle(Design.Brand.primary)
                            .frame(width: 20, alignment: .center)
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Default lines")
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.foreground)
                            Text("New notes start with ruled lines. Off starts them blank.")
                                .font(Design.Typography.caption)
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }
                    }
                    .frame(minHeight: Design.Size.minTapTarget)
                }
                .tint(Design.Brand.accent)

                sectionDivider

                VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                    HStack(spacing: Design.Spacing.sm) {
                        Image(systemName: "arrow.left.and.right")
                            .font(.system(size: 14))
                            .foregroundStyle(Design.Brand.primary)
                            .frame(width: 20, alignment: .center)
                        Text("Note width")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.foreground)
                        Spacer()
                        Text("\(Int(settingsStore.settings.notesCanvasWidthScale * 100))%")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                            .monospacedDigit()
                    }
                    .frame(minHeight: Design.Size.minTapTarget)

                    Slider(
                        value: Binding(
                            get: { settingsStore.settings.notesCanvasWidthScale },
                            set: { settingsStore.settings.notesCanvasWidthScale = $0 }
                        ),
                        in: 0.5...1.5,
                        step: 0.05
                    )
                    .tint(Design.Brand.accent)
                    .accessibilityLabel("Note width scale")
                }

                Text("The writing column as a percentage of the available width.")
                    .font(Design.Typography.caption)
                    .foregroundStyle(Design.Colors.secondaryForeground)

                sectionDivider

                VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                    HStack(spacing: Design.Spacing.sm) {
                        Image(systemName: "text.alignleft")
                            .font(.system(size: 14))
                            .foregroundStyle(Design.Brand.primary)
                            .frame(width: 20, alignment: .center)
                        Text("Line spacing")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.foreground)
                        Spacer()
                        Text("\(Int(settingsStore.settings.notesLineSpacingScale * 100))%")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                            .monospacedDigit()
                    }
                    .frame(minHeight: Design.Size.minTapTarget)

                    Slider(
                        value: Binding(
                            get: { settingsStore.settings.notesLineSpacingScale },
                            set: { settingsStore.settings.notesLineSpacingScale = $0 }
                        ),
                        in: 0.8...2.5,
                        step: 0.05
                    )
                    .tint(Design.Brand.accent)
                    .accessibilityLabel("Line spacing scale")
                }

                Text("More space between ruled lines. 140% is the default; drag right for a roomier page.")
                    .font(Design.Typography.caption)
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
        }
    }

    // MARK: - Notes Sync

    private var notesSection: some View {
        SettingsSectionView(title: "Notes Sync") {
            VStack(alignment: .leading, spacing: Design.Spacing.sm) {
                Menu {
                    ForEach(NotesSyncInterval.allCases, id: \.self) { interval in
                        Button {
                            settingsStore.settings.notesSyncInterval = interval
                        } label: {
                            if settingsStore.settings.notesSyncInterval == interval {
                                Label(interval.displayLabel, systemImage: "checkmark")
                            } else {
                                Text(interval.displayLabel)
                            }
                        }
                    }
                } label: {
                    HStack(spacing: Design.Spacing.sm) {
                        Image(systemName: "arrow.triangle.2.circlepath")
                            .font(.system(size: 14))
                            .foregroundStyle(Design.Brand.primary)
                            .frame(width: 20, alignment: .center)
                        Text("Auto-sync")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.foreground)
                        Spacer()
                        Text(settingsStore.settings.notesSyncInterval.displayLabel)
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                    .frame(minHeight: Design.Size.minTapTarget)
                    .contentShape(Rectangle())
                }

                sectionDivider

                Toggle(isOn: Binding(
                    get: { settingsStore.settings.notesEnrichmentEnabled },
                    set: { settingsStore.settings.notesEnrichmentEnabled = $0 }
                )) {
                    HStack(spacing: Design.Spacing.sm) {
                        Image(systemName: "sparkles")
                            .font(.system(size: 14))
                            .foregroundStyle(Design.Brand.primary)
                            .frame(width: 20, alignment: .center)
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Enrich with AI")
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.foreground)
                            Text("Ask the agent to read, summarize, and enrich the note as it syncs.")
                                .font(Design.Typography.caption)
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }
                    }
                    .frame(minHeight: Design.Size.minTapTarget)
                }
                .tint(Design.Brand.accent)

                if settingsStore.settings.notesEnrichmentEnabled {
                    Button {
                        isNotesModelPickerPresented = true
                    } label: {
                        HStack(spacing: Design.Spacing.sm) {
                            Image(systemName: "cpu")
                                .font(.system(size: 14))
                                .foregroundStyle(Design.Brand.primary)
                                .frame(width: 20, alignment: .center)
                            Text("Enrichment model")
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.foreground)
                            Spacer()
                            Text(enrichmentModelLabel)
                                .font(Design.Typography.callout)
                                .foregroundStyle(Design.Colors.secondaryForeground)
                            Image(systemName: "chevron.right")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }
                        .frame(minHeight: Design.Size.minTapTarget)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .task {
                        if modelStore.models.isEmpty {
                            await modelStore.loadModels()
                        }
                    }
                }

                sectionDivider

                HStack(spacing: Design.Spacing.sm) {
                    Image(systemName: "doc.text.fill")
                        .font(.system(size: 14))
                        .foregroundStyle(Design.Brand.primary)
                        .frame(width: 20, alignment: .center)
                    Text("Last sync")
                        .font(Design.Typography.callout)
                        .foregroundStyle(Design.Colors.foreground)
                    Spacer()
                    Text(lastSyncLabel)
                        .font(Design.Typography.callout)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                }
                .frame(minHeight: Design.Size.minTapTarget)

                Text("Each note syncs to its own chat session titled with the note name. Every edit appends a new message to that session.")
                    .font(Design.Typography.caption)
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
        }
    }

    private var enrichmentModelLabel: String {
        guard let name = settingsStore.settings.notesEnrichmentModelName, !name.isEmpty else {
            return "Default (chat model)"
        }
        if let provider = settingsStore.settings.notesEnrichmentProvider, !provider.isEmpty {
            return "\(provider)/\(name)"
        }
        return name
    }

    private var lastSyncLabel: String {
        guard let date = container.notesSyncEngine.lastSyncDate else { return "Never" }
        return date.formatted(.relative(presentation: .named))
    }

    // MARK: - Location

    private var locationSection: some View {
        SettingsSectionView(title: "Location") {
            VStack(alignment: .leading, spacing: Design.Spacing.sm) {
                settingsRow(
                    icon: "location.fill",
                    iconColor: Design.Brand.primary,
                    title: "Authorization",
                    value: permissionsStore.locationAuthorizationLevel.displayLabel
                )

                sectionDivider

                settingsRow(
                    icon: "scope",
                    iconColor: Design.Brand.primary,
                    title: "Accuracy",
                    value: permissionsStore.locationAccuracyLevel.displayLabel
                )

                sectionDivider

                settingsToggle(
                    icon: "location.circle.fill",
                    iconColor: Design.Brand.primary,
                    title: "Background Location",
                    isOn: backgroundLocationBinding
                )

                Text(backgroundLocationDescription)
                    .font(Design.Typography.caption)
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
        }
    }

    // MARK: - Privacy

    private var privacySection: some View {
        SettingsSectionView(title: "Privacy") {
            NavigationLink {
                PermissionsScreen()
            } label: {
                HStack(spacing: Design.Spacing.sm) {
                    Image(systemName: "lock.shield.fill")
                        .font(.system(size: 14))
                        .foregroundStyle(Design.Colors.success)
                        .frame(width: 20, alignment: .center)
                    Text("Permissions")
                        .font(Design.Typography.callout)
                        .foregroundStyle(Design.Colors.foreground)
                    Spacer()
                    Image(systemName: "chevron.right")
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(Design.Colors.secondaryForeground)
                }
                .frame(minHeight: Design.Size.minTapTarget)
            }
        }
    }

    // MARK: - About

    private var aboutSection: some View {
        SettingsSectionView(title: "About") {
            VStack(spacing: 0) {
                settingsRow(
                    icon: "info.circle",
                    iconColor: Design.Colors.secondaryForeground,
                    title: "Version",
                    value: "\(Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "1.0") (\(Bundle.main.object(forInfoDictionaryKey: kCFBundleVersionKey as String) as? String ?? "1"))"
                )

                sectionDivider

                settingsNavRow(
                    icon: "doc.text",
                    iconColor: Design.Colors.secondaryForeground,
                    title: "Terms of Service"
                ) {
                    openConfiguredURL(settingsStore.buildConfiguration.termsOfServiceURL)
                }

                sectionDivider

                settingsNavRow(
                    icon: "hand.raised",
                    iconColor: Design.Colors.secondaryForeground,
                    title: "Privacy Policy"
                ) {
                    openConfiguredURL(settingsStore.buildConfiguration.privacyPolicyURL)
                }

                if settingsStore.buildConfiguration.supportURL != nil {
                    sectionDivider

                    settingsNavRow(
                        icon: "questionmark.circle",
                        iconColor: Design.Colors.secondaryForeground,
                        title: "Support"
                    ) {
                        openConfiguredURL(settingsStore.buildConfiguration.supportURL)
                    }
                }
            }
        }
    }

    // MARK: - Bindings

    private var ttsEnabledBinding: Binding<Bool> {
        Binding(get: { settingsStore.settings.ttsEnabled }, set: { settingsStore.settings.ttsEnabled = $0 })
    }
    private var ttsVoiceBinding: Binding<String> {
        Binding(get: { settingsStore.settings.ttsVoice }, set: { settingsStore.settings.ttsVoice = $0 })
    }
    private var ttsAutoSpeakBinding: Binding<Bool> {
        Binding(get: { settingsStore.settings.ttsAutoSpeak }, set: { settingsStore.settings.ttsAutoSpeak = $0 })
    }
    private var ttsAutoSpeakDuringStreamingBinding: Binding<Bool> {
        Binding(get: { settingsStore.settings.ttsAutoSpeakDuringStreaming }, set: { settingsStore.settings.ttsAutoSpeakDuringStreaming = $0 })
    }
    private var ttsAppleRateBinding: Binding<Float> {
        Binding(get: { settingsStore.settings.ttsAppleRate }, set: { settingsStore.settings.ttsAppleRate = $0 })
    }
    private var ttsAppleVoiceIdentifierBinding: Binding<String> {
        Binding(get: { settingsStore.settings.ttsAppleVoiceIdentifier }, set: { settingsStore.settings.ttsAppleVoiceIdentifier = $0 })
    }
    private var mimoModelBinding: Binding<String> {
        Binding(get: { settingsStore.settings.mimoTTSModel }, set: { settingsStore.settings.mimoTTSModel = $0 })
    }
    private var mimoVoiceStyleBinding: Binding<String> {
        Binding(get: { settingsStore.settings.mimoVoiceStyle }, set: { settingsStore.settings.mimoVoiceStyle = $0 })
    }

    // Build 118: app display name shown in the sessions sidebar header.
    private var appDisplayNameBinding: Binding<String> {
        Binding(
            get: { settingsStore.settings.appDisplayName },
            set: { settingsStore.settings.appDisplayName = $0 }
        )
    }
    private var availableAppleVoices: [AVSpeechSynthesisVoice] {
        AVSpeechSynthesisVoice.speechVoices()
            .filter { $0.language.hasPrefix("en") }
            .sorted { ($0.quality.rawValue, $0.name) > ($1.quality.rawValue, $1.name) }
    }

    private var autoConnectBinding: Binding<Bool> {
        Binding(
            get: { settingsStore.settings.autoConnectOnLaunch },
            set: { settingsStore.settings.autoConnectOnLaunch = $0 }
        )
    }

    private var notificationsBinding: Binding<Bool> {
        Binding(
            get: { settingsStore.settings.notificationsEnabled },
            set: { newValue in
                settingsStore.settings.notificationsEnabled = newValue
                // Immediately register or deactivate push token on the relay
                Task {
                    await AppContainer.sharedDefault().reregisterStoredPushToken()
                }
            }
        )
    }

    private var hapticBinding: Binding<Bool> {
        Binding(
            get: { settingsStore.settings.hapticFeedbackEnabled },
            set: { settingsStore.settings.hapticFeedbackEnabled = $0 }
        )
    }

    private var enterToSendBinding: Binding<Bool> {
        Binding(
            get: { settingsStore.settings.enterToSend },
            set: { settingsStore.settings.enterToSend = $0 }
        )
    }

    private var longPressToQueueBinding: Binding<Bool> {
        Binding(
            get: { settingsStore.settings.longPressToQueue },
            set: { settingsStore.settings.longPressToQueue = $0 }
        )
    }

    private var autoCloseSidebarBinding: Binding<Bool> {
        Binding(
            get: { settingsStore.settings.autoCloseSidebarOnSelection },
            set: { settingsStore.settings.autoCloseSidebarOnSelection = $0 }
        )
    }

    private var showReasoningBinding: Binding<Bool> {
        Binding(
            get: { settingsStore.settings.showReasoning },
            set: { settingsStore.settings.showReasoning = $0 }
        )
    }
    private var useStreamingBinding: Binding<Bool> {
        Binding(
            get: { settingsStore.settings.useStreaming },
            set: {
                settingsStore.settings.useStreaming = $0
                chatStore.useStreaming = $0
            }
        )
    }

    private var backgroundLocationBinding: Binding<Bool> {
        Binding(
            get: { settingsStore.settings.locationSyncPreference == .backgroundAllowed },
            set: { isEnabled in
                let preference: LocationSyncPreference = isEnabled ? .backgroundAllowed : .foregroundOnly
                settingsStore.settings.locationSyncPreference = preference
                permissionsStore.updateLocationSyncPreference(preference)

                guard isEnabled else { return }

                Task {
                    switch permissionsStore.locationAuthorizationLevel {
                    case .denied, .restricted:
                        permissionsStore.openLocationSystemSettings()
                    case .always, .whenInUse:
                        // Both levels support CLBackgroundActivitySession.
                        // While In Use shows blue indicator; Always does not.
                        await permissionsStore.requestBackgroundLocationAccess()
                    case .notDetermined:
                        await permissionsStore.requestBackgroundLocationAccess()
                    }
                }
            }
        )
    }

    private var relayConfiguration: RelayConfiguration {
        settingsStore.settings.relayConfiguration
    }

    private var relayValidationMessage: String? {
        relayConfiguration.validationMessage
    }

    private var customRelayURLPlaceholder: String {
        switch relayConfiguration.connectionMode {
        case .tailscale:
            return "https://my-mac.tail-scale.ts.net/v1"
        case .selfHostedRelay:
            return "https://your-relay.example.com/v1"
        }
    }

    private var backgroundDeliveryNote: String {
        relayConfiguration.connectionMode.backgroundDeliveryNote
    }

    private var backgroundLocationDescription: String {
        if settingsStore.settings.locationSyncPreference == .backgroundAllowed {
            switch permissionsStore.locationAuthorizationLevel {
            case .always:
                return "Kallisti receives location updates in the background without the blue indicator."
            case .whenInUse:
                return "Kallisti receives background location updates. A blue indicator appears at the top of the screen when active."
            case .notDetermined:
                return "Enabling this will request location access so Kallisti can sync while backgrounded."
            case .denied, .restricted:
                return "Location is blocked at the system level. Open Settings to allow Kallisti to request background updates."
            }
        }

        return "Foreground-only keeps location updates limited to active app use."
    }

    private var connectionModeBinding: Binding<RelayConnectionMode> {
        Binding(
            get: { settingsStore.settings.relayConfiguration.connectionMode },
            set: { newValue in
                var relayConfiguration = settingsStore.settings.relayConfiguration
                relayConfiguration.updateConnectionMode(newValue)
                settingsStore.settings.relayConfiguration = relayConfiguration
            }
        )
    }

    private var customRelayURLBinding: Binding<String> {
        Binding(
            get: { settingsStore.settings.relayConfiguration.customRelayBaseURL },
            set: { newValue in
                var relayConfiguration = settingsStore.settings.relayConfiguration
                relayConfiguration.customRelayBaseURL = newValue.trimmingCharacters(in: .whitespacesAndNewlines)
                settingsStore.settings.relayConfiguration = relayConfiguration
            }
        )
    }

    // MARK: - Row Components

    private var sectionDivider: some View {
        Divider()
            .overlay(Design.Colors.divider)
    }

    private func settingsRow(icon: String, iconColor: Color, title: String, value: String?, valueColor: Color? = nil) -> some View {
        HStack(spacing: Design.Spacing.sm) {
            Image(systemName: icon)
                .font(.system(size: 14))
                .foregroundStyle(iconColor)
                .frame(width: 20, alignment: .center)

            Text(title)
                .font(Design.Typography.callout)
                .foregroundStyle(Design.Colors.foreground)

            Spacer()

            if let value {
                Text(value)
                    .font(Design.Typography.callout)
                    .foregroundStyle(valueColor ?? Design.Colors.secondaryForeground)
            }
        }
        .frame(minHeight: Design.Size.minTapTarget)
    }

    @ViewBuilder
    private func settingsNavRow(
        icon: String,
        iconColor: Color,
        title: String,
        value: String? = nil,
        accessibilityIdentifier: String? = nil,
        action: @escaping () -> Void
    ) -> some View {
        let row = Button(action: action) {
            HStack(spacing: Design.Spacing.sm) {
                Image(systemName: icon)
                    .font(.system(size: 14))
                    .foregroundStyle(iconColor)
                    .frame(width: 20, alignment: .center)

                Text(title)
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.foreground)

                Spacer()

                if let value {
                    Text(value)
                        .font(Design.Typography.callout)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                }

                Image(systemName: "chevron.right")
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
            .frame(minHeight: Design.Size.minTapTarget)
        }

        if let accessibilityIdentifier {
            row.accessibilityIdentifier(accessibilityIdentifier)
        } else {
            row
        }
    }

    private func settingsToggle(
        icon: String,
        iconColor: Color,
        title: String,
        subtitle: String? = nil,
        isOn: Binding<Bool>
    ) -> some View {
        // Build 118: full-row tap target. A stock Toggle only responds on the
        // switch itself; wrapping the row in a Button makes the whole row
        // tappable (Curtis's "touch the whole row" ask) while keeping a
        // switch-style indicator.
        Button {
            isOn.wrappedValue.toggle()
        } label: {
            HStack(spacing: Design.Spacing.sm) {
                Image(systemName: icon)
                    .font(.system(size: 14))
                    .foregroundStyle(iconColor)
                    .frame(width: 20, alignment: .center)

                VStack(alignment: .leading, spacing: 1) {
                    Text(title)
                        .font(Design.Typography.callout)
                        .foregroundStyle(Design.Colors.foreground)
                    if let subtitle {
                        Text(subtitle)
                            .font(Design.Typography.caption2)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                }

                Spacer(minLength: Design.Spacing.sm)

                // Switch-style indicator (native Switch look without the
                // native hit-testing limitation).
                ZStack(alignment: isOn.wrappedValue ? .trailing : .leading) {
                    Capsule()
                        .fill(
                            isOn.wrappedValue
                                ? Design.Brand.accent
                                : Design.Colors.border
                        )
                        .frame(width: 46, height: 28)
                    Circle()
                        .fill(.white)
                        .frame(width: 24, height: 24)
                        .padding(2)
                }
                .animation(Design.Motion.quickResponse, value: isOn.wrappedValue)
            }
            .frame(minHeight: Design.Size.minTapTarget)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private func openConfiguredURL(_ url: URL?) {
        guard let url else {
            // Fallback: the key was missing from Info.plist.
            if let fallback = URL(string: "https://herald.example.com") {
                openURL(fallback)
            }
            return
        }
        safariURL = url
        showSafari = true
    }

    // MARK: - Timeout Helper

    /// Run `operation` with a hard deadline. A true race: whichever task
    /// finishes first wins, the loser is cancelled, and a timeout throws
    /// `TimeoutError` instead of hanging on `bodyTask.value` forever (the old
    /// helper awaited the body unconditionally, so its timeout never fired
    /// while a relay RPC hung).
    @MainActor
    private func withTimeout<T: Sendable>(
        seconds: Double,
        operation: @escaping @MainActor () async throws -> T
    ) async throws -> T {
        try await withThrowingTaskGroup(of: T.self) { group in
            group.addTask { try await operation() }
            group.addTask {
                try await Task.sleep(for: .seconds(seconds))
                throw TimeoutError()
            }
            guard let result = try await group.next() else {
                group.cancelAll()
                throw TimeoutError()
            }
            group.cancelAll()
            return result
        }
    }

    private func testAppleTTS() async {
        isTestingTTS = true
        defer { isTestingTTS = false }

        let appleTTS = AppleTTSService()
        appleTTS.setRate(settingsStore.settings.ttsAppleRate)
        appleTTS.setVoice(identifier: settingsStore.settings.ttsAppleVoiceIdentifier)

        do {
            try await appleTTS.speak(
                "Hello, this is a test of the Apple text to speech voice.",
                voice: settingsStore.settings.ttsVoice,
                context: nil as String?
            )
        } catch {
            // Test failed — user can see the button is no longer speaking
        }
    }
}


// MARK: - Build 69 (r7) · Update Changelog Window

/// Modal changelog window shown from the Software Update row. Lists what
/// changed in the pending Kallisti Agent update and offers Update Now / Skip.
private struct UpdateChangelogSheet: View {
    let info: NativeKallistiClient.DaemonUpdateInfo
    @Binding var isUpdating: Bool
    // Build 128.49: live update output streamed from the connector.
    let progressLines: [String]
    let progressState: String?
    let onUpdateNow: () -> Void
    let onSkip: () -> Void

    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ZStack {
                Design.Colors.background
                    .ignoresSafeArea()

                ScrollView {
                    VStack(alignment: .leading, spacing: Design.Spacing.lg) {
                        // Version header
                        VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                            Text("Update Available")
                                .font(Design.Typography.sectionTitle)
                                .foregroundStyle(Design.Colors.foreground)
                            if let current = info.currentVersion,
                               let latest = info.latestVersion {
                                Text("\(current) → \(latest)")
                                    .font(Design.Typography.callout)
                                    .foregroundStyle(Design.Brand.accent)
                            } else if let latest = info.latestVersion {
                                Text("Latest: \(latest)")
                                    .font(Design.Typography.callout)
                                    .foregroundStyle(Design.Brand.accent)
                            }
                            if let behind = info.behindCount, behind > 0 {
                                Text("\(behind) commit\(behind == 1 ? "" : "s") behind")
                                    .font(Design.Typography.caption)
                                    .foregroundStyle(Design.Colors.secondaryForeground)
                            }
                        }

                        sectionDivider

                        // Changelog body. Build 128.49: prefers the structured
                        // commits (grouped Added / Fixed / Other); falls back
                        // to the legacy plain-text changelog.
                        Text("What's new")
                            .font(Design.Typography.callout.weight(.semibold))
                            .foregroundStyle(Design.Colors.foreground)
                        if let commits = info.commits, !commits.isEmpty {
                            changelogView(commits)
                        } else if let changelog = info.changelog, !changelog.isEmpty {
                            Text(changelog)
                                .font(Design.Typography.body)
                                .foregroundStyle(Design.Colors.secondaryForeground)
                                .textSelection(.enabled)
                        } else {
                            Text("No changelog available.")
                                .font(Design.Typography.body)
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }

                        // Build 128.49: live update progress while running.
                        if isUpdating || !progressLines.isEmpty {
                            sectionDivider
                            VStack(alignment: .leading, spacing: Design.Spacing.sm) {
                                HStack(spacing: Design.Spacing.sm) {
                                    if progressState == "running" || progressState == nil {
                                        ProgressView()
                                            .controlSize(.small)
                                    }
                                    Text(progressTitle)
                                        .font(Design.Typography.callout.weight(.semibold))
                                        .foregroundStyle(Design.Colors.foreground)
                                    Spacer()
                                }
                                ScrollView {
                                    VStack(alignment: .leading, spacing: 3) {
                                        ForEach(Array(progressLines.enumerated()), id: \.offset) { _, line in
                                            Text(line)
                                                .font(.system(.caption2, design: .monospaced))
                                                .foregroundStyle(Design.Colors.secondaryForeground)
                                                .textSelection(.enabled)
                                                .frame(maxWidth: .infinity, alignment: .leading)
                                        }
                                    }
                                    .padding(Design.Spacing.sm)
                                }
                                .frame(maxHeight: 220)
                                .background(Design.Colors.background)
                                .overlay(
                                    RoundedRectangle(cornerRadius: Design.CornerRadius.md)
                                        .stroke(Design.Colors.border, lineWidth: 1)
                                )
                                .clipShape(RoundedRectangle(cornerRadius: Design.CornerRadius.md))
                            }
                        }

                        if let urlString = info.releaseURL,
                           let url = URL(string: urlString) {
                            sectionDivider
                            Link(destination: url) {
                                HStack {
                                    Text("View on GitHub")
                                        .font(Design.Typography.callout)
                                        .foregroundStyle(Design.Brand.accent)
                                    Spacer()
                                    Image(systemName: "arrow.up.right")
                                        .font(.system(size: 12, weight: .semibold))
                                        .foregroundStyle(Design.Brand.accent)
                                }
                                .frame(minHeight: Design.Size.minTapTarget)
                            }
                        }

                        sectionDivider

                        // Actions
                        VStack(spacing: Design.Spacing.sm) {
                            Button {
                                onUpdateNow()
                            } label: {
                                HStack {
                                    Spacer()
                                    if isUpdating {
                                        ProgressView()
                                            .controlSize(.small)
                                            .tint(.white)
                                    } else {
                                        Text(updateButtonTitle)
                                            .font(Design.Typography.callout.weight(.semibold))
                                    }
                                    Spacer()
                                }
                                .padding(.vertical, Design.Spacing.sm)
                            }
                            .buttonStyle(.borderedProminent)
                            .tint(progressState == "failed" ? Design.Colors.danger : Design.Brand.accent)
                            .disabled(isUpdating)

                            Button {
                                onSkip()
                            } label: {
                                Text("Skip This Version")
                                    .font(Design.Typography.callout)
                                    .foregroundStyle(Design.Colors.secondaryForeground)
                                    .frame(maxWidth: .infinity)
                                    .padding(.vertical, Design.Spacing.sm)
                            }
                            .buttonStyle(.plain)
                            .disabled(isUpdating)
                        }
                    }
                    .padding(Design.Spacing.lg)
                }
            }
            .navigationTitle("Software Update")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Done") { dismiss() }
                        .foregroundStyle(Design.Brand.accent)
                }
            }
        }
    }

    private var progressTitle: String {
        switch progressState {
        case "running": return "Updating…"
        case "done": return "Update complete"
        case "failed": return "Update failed"
        default: return "Updating…"
        }
    }

    private var updateButtonTitle: String {
        switch progressState {
        case "done": return "Update Complete"
        case "failed": return "Retry Update"
        default: return "Update Now"
        }
    }

    /// Build 128.49: group structured commits by conventional-commit type
    /// so the user sees "what was added" and "what was fixed" at a glance.
    private func changelogView(_ commits: [NativeKallistiClient.UpdateCommit]) -> some View {
        let added = commits.filter { ($0.summary ?? "").hasPrefix("feat") }
        let fixed = commits.filter { ($0.summary ?? "").hasPrefix("fix") }
        let other = commits.filter { c in
            let s = c.summary ?? ""
            return !s.hasPrefix("feat") && !s.hasPrefix("fix")
        }
        return VStack(alignment: .leading, spacing: Design.Spacing.md) {
            if !added.isEmpty {
                groupSection("Added", commits: added)
            }
            if !fixed.isEmpty {
                groupSection("Fixed", commits: fixed)
            }
            if !other.isEmpty {
                groupSection("Other", commits: other)
            }
        }
    }

    private func groupSection(_ title: String, commits: [NativeKallistiClient.UpdateCommit]) -> some View {
        VStack(alignment: .leading, spacing: Design.Spacing.xs) {
            Text(title)
                .font(Design.Typography.caption.weight(.semibold))
                .foregroundStyle(Design.Brand.accent)
            ForEach(Array(commits.enumerated()), id: \.offset) { _, commit in
                HStack(alignment: .top, spacing: Design.Spacing.sm) {
                    if let sha = commit.sha, !sha.isEmpty {
                        Text(sha)
                            .font(.system(.caption2, design: .monospaced))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                            .frame(width: 54, alignment: .leading)
                    }
                    Text(commit.summary ?? "")
                        .font(Design.Typography.body)
                        .foregroundStyle(Design.Colors.foreground)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
            }
        }
    }

    private var sectionDivider: some View {
        Rectangle()
            .fill(Design.Colors.divider)
            .frame(height: 0.5)
    }
}


// Build 70: searchable model picker for auxiliary model assignment.
private struct AuxModelPickerSheet: View {
    let task: AuxTask
    let models: [ModelStore.HeraldModel]
    @Binding var searchText: String
    let onSelect: (String, String) -> Void

    @Environment(\.dismiss) private var dismiss

    private var filteredModels: [ModelStore.HeraldModel] {
        let q = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !q.isEmpty else { return models }
        return models.filter {
            $0.name.lowercased().contains(q)
                || $0.provider.lowercased().contains(q)
                || $0.displayProviderName.lowercased().contains(q)
        }
    }

    var body: some View {
        NavigationStack {
            List {
                Section {
                    Button {
                        onSelect("auto", "auto")
                    } label: {
                        HStack {
                            Text("Auto (server default)")
                                .foregroundStyle(Design.Colors.foreground)
                            Spacer()
                            if task.isAuto {
                                Image(systemName: "checkmark")
                                    .font(.system(size: 12, weight: .semibold))
                                    .foregroundStyle(Design.Brand.accent)
                            }
                        }
                    }
                }

                Section("Models") {
                    if filteredModels.isEmpty {
                        Text("No models match \"\(searchText)\"")
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    } else {
                        ForEach(filteredModels) { m in
                            Button {
                                onSelect(m.provider, m.name)
                            } label: {
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(m.name)
                                        .font(Design.Typography.callout)
                                        .foregroundStyle(Design.Colors.foreground)
                                    Text(m.displayProviderName)
                                        .font(Design.Typography.caption)
                                        .foregroundStyle(Design.Colors.secondaryForeground)
                                }
                                .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                    }
                }
            }
            .navigationTitle("Model for \(task.task)")
            .navigationBarTitleDisplayMode(.inline)
            .searchable(text: $searchText, placement: .navigationBarDrawer(displayMode: .always), prompt: "Filter models")
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Cancel") { dismiss() }
                        .foregroundStyle(Design.Brand.accent)
                }
            }
        }
        .presentationDetents([.medium, .large])
    }
}


/// The model a note enrichment turn runs on, chosen from the daemon's own
/// catalogue. A sheet with its own search field so the list keeps its scroll
/// position while the settings page underneath re-renders.
private struct NotesModelPickerSheet: View {
    let models: [ModelStore.HeraldModel]
    let selectedModelName: String?
    let selectedProvider: String?
    var title: String = "Enrichment model"
    /// `nil, nil` means follow the chat model.
    let onSelect: (String?, String?) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var searchText = ""

    private var filteredModels: [ModelStore.HeraldModel] {
        let q = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !q.isEmpty else { return models }
        return models.filter {
            $0.name.lowercased().contains(q)
                || $0.provider.lowercased().contains(q)
                || $0.displayProviderName.lowercased().contains(q)
        }
    }

    private var isDefaultSelected: Bool {
        selectedModelName == nil || selectedModelName?.isEmpty == true
    }

    var body: some View {
        NavigationStack {
            List {
                Section {
                    Button {
                        onSelect(nil, nil)
                        dismiss()
                    } label: {
                        HStack {
                            Text("Default (chat model)")
                                .foregroundStyle(Design.Colors.foreground)
                            Spacer()
                            if isDefaultSelected {
                                Image(systemName: "checkmark")
                                    .font(.system(size: 12, weight: .semibold))
                                    .foregroundStyle(Design.Brand.accent)
                            }
                        }
                    }
                }

                Section("Models") {
                    if filteredModels.isEmpty {
                        Text("No models match \"\(searchText)\"")
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    } else {
                        ForEach(filteredModels) { model in
                            Button {
                                onSelect(model.provider, model.name)
                                dismiss()
                            } label: {
                                HStack {
                                    VStack(alignment: .leading, spacing: 2) {
                                        Text(model.name)
                                            .font(Design.Typography.callout)
                                            .foregroundStyle(Design.Colors.foreground)
                                        Text(model.displayProviderName)
                                            .font(Design.Typography.caption)
                                            .foregroundStyle(Design.Colors.secondaryForeground)
                                    }
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                    if selectedModelName == model.name
                                        && selectedProvider == model.provider {
                                        Image(systemName: "checkmark")
                                            .font(.system(size: 12, weight: .semibold))
                                            .foregroundStyle(Design.Brand.accent)
                                    }
                                }
                            }
                        }
                    }
                }
            }
            .navigationTitle(title)
            .navigationBarTitleDisplayMode(.inline)
            .searchable(text: $searchText, placement: .navigationBarDrawer(displayMode: .always), prompt: "Filter models")
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Cancel") { dismiss() }
                        .foregroundStyle(Design.Brand.accent)
                }
            }
        }
        .presentationDetents([.medium, .large])
    }
}
