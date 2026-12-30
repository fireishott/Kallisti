import SwiftUI

struct SkillsBrowserView: View {
    @Environment(SkillsStore.self) private var skillsStore
    @Environment(ChatStore.self) private var chatStore
    @Environment(SessionListStore.self) private var sessionListStore
    @Environment(TabRouter.self) private var router
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        List {
            // The library is useful to browse, but the actions are why this screen
            // earns its place: an audit produces a report with a consolidation and
            // cleanup plan in a real chat session, and Refresh pulls the daemon's
            // current catalogue after changes made elsewhere.
            Section {
                VStack(alignment: .leading, spacing: Design.Spacing.sm) {
                    HStack(spacing: Design.Spacing.sm) {
                        Button {
                            Task { await auditAndOpen() }
                        } label: {
                            HStack(spacing: 6) {
                                if skillsStore.isAuditing {
                                    ProgressView()
                                        .controlSize(.small)
                                        .tint(.white)
                                } else {
                                    Image(systemName: "doc.text.magnifyingglass")
                                }
                                Text(skillsStore.isAuditing ? "Auditing..." : "Audit & Plan")
                            }
                            .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(Design.Brand.accent)
                        .disabled(skillsStore.isAuditing)

                        Button {
                            Task { await skillsStore.loadSkills(force: true) }
                        } label: {
                            Image(systemName: "arrow.clockwise")
                        }
                        .buttonStyle(.bordered)
                        .disabled(skillsStore.isLoading)
                        .accessibilityLabel("Refresh skills")
                    }
                    Text("Audits the library, then opens a new chat with the report, consolidation plan, and cleanup plan.")
                        .font(.caption)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                    if let auditError = skillsStore.auditError {
                        Label(auditError, systemImage: "exclamationmark.triangle")
                            .font(.caption)
                            .foregroundStyle(Design.Colors.warning)
                    }
                }
                .padding(.vertical, Design.Spacing.xs)
            }

            if let error = skillsStore.errorMessage, skillsStore.skills.isEmpty {
                Section {
                    VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                        Label("The daemon refused this", systemImage: "lock.slash")
                            .font(Design.Typography.caption.weight(.semibold))
                            .foregroundStyle(Design.Colors.warning)
                        Text(error)
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                    Button("Try again") {
                        Task { await skillsStore.loadSkills(force: true) }
                    }
                    .buttonStyle(.bordered)
                }
            }
            if skillsStore.isLoading && skillsStore.skills.isEmpty {
                ProgressView("Loading skills...")
            } else if skillsStore.filteredSkills.isEmpty {
                ContentUnavailableView(
                    "No Skills",
                    systemImage: "wrench.and.screwdriver",
                    description: Text(skillsStore.searchText.isEmpty
                        ? "No skills are installed."
                        : "No skills match '\(skillsStore.searchText)'.")
                )
            } else {
                ForEach(skillsStore.filteredSkills) { skill in
                    // A destination value is resolved by the nearest navigation
                    // stack, and Settings is pushed inside a split view: the link
                    // re-rendered the list and pushed the detail only on the way
                    // back. A view destination cannot be resolved by the wrong
                    // stack.
                    NavigationLink {
                        SkillDetailView(skill: skill)
                    } label: {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(skill.name)
                                .font(.headline)
                            if !skill.description.isEmpty {
                                Text(skill.description)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                    .lineLimit(2)
                            }
                        }
                    }
                }
            }
        }
        .searchable(text: Bindable(skillsStore).searchText, prompt: "Search skills")
        .navigationTitle("Skills")
        .refreshable { await skillsStore.loadSkills(force: true) }
        .task { await skillsStore.loadSkills() }
    }

    /// Run the daemon audit, then leave the sheet or settings stack and show the
    /// new report conversation in the Chat tab.
    private func auditAndOpen() async {
        guard let id = await skillsStore.auditSkills() else { return }
        dismiss()
        router.switchToTab(.chat)
        await chatStore.openServerConversation(id: id)
        await sessionListStore.loadSessions(forceRefresh: true)
    }
}
