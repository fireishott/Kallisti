import Foundation
import WidgetKit

/// Timeline entry backed by the App Group shared data snapshot.
struct KallistiWidgetEntry: TimelineEntry {
    let date: Date
    let data: KallistiWidgetData

    static let placeholder = KallistiWidgetEntry(
        date: .now,
        data: KallistiWidgetData(
            hostName: "Kallisti",
            hostOnline: true,
            lastMessagePreview: "Good morning! How can I help?",
            lastMessageSender: "assistant",
            lastMessageAt: .now,
            voiceSessionActive: false,
            steps: 4_230,
            activeCalories: 185,
            sleepHours: 7.4,
            heartRate: 68,
            updatedAt: .now
        )
    )
}

/// Reads the latest snapshot from the App Group shared container.
struct KallistiTimelineProvider: TimelineProvider {
    private static let appGroupID: String = {
        if let custom = Bundle.main.object(forInfoDictionaryKey: "APP_GROUP_ID") as? String, !custom.isEmpty {
            return custom
        }
        return "group.net.fihonline.kallisti"
    }()
    private static let dataKey = "herald.widget.data"

    func placeholder(in context: Context) -> KallistiWidgetEntry {
        .placeholder
    }

    func getSnapshot(in context: Context, completion: @escaping (KallistiWidgetEntry) -> Void) {
        completion(KallistiWidgetEntry(date: .now, data: readData()))
    }

    func getTimeline(in context: Context, completion: @escaping (Timeline<KallistiWidgetEntry>) -> Void) {
        let data = readData()
        let entry = KallistiWidgetEntry(date: .now, data: data)

        // Build 273: refresh cadence follows whether anything is waiting.
        //
        // A flat 15 minutes was wrong in both directions: it showed a stale
        // "Ready" while an approval sat unanswered, and it spent budget waking up
        // during a quiet afternoon. WidgetKit treats the requested date as a
        // floor anyway, so asking for five minutes when something is blocked is a
        // request rather than a promise - but it is the right request.
        let minutes: Int
        var entries = [entry]

        switch data.attention {
        case .approval, .clarify:
            minutes = 5
        case .unread, .streaming:
            minutes = 5
        case .scheduled(_, let at):
            // Wake once just after the scheduled time so the widget stops
            // advertising an automation that has already fired.
            let afterFire = at.addingTimeInterval(60)
            if afterFire > .now {
                entries.append(KallistiWidgetEntry(date: afterFire, data: data))
            }
            minutes = 15
        case .draft, .idle, .unpaired:
            minutes = 30
        }

        let nextRefresh = Calendar.current.date(byAdding: .minute, value: minutes, to: .now) ?? .now
        let timeline = Timeline(entries: entries, policy: .after(nextRefresh))
        completion(timeline)
    }

    private func readData() -> KallistiWidgetData {
        guard let defaults = UserDefaults(suiteName: Self.appGroupID),
              let raw = defaults.data(forKey: Self.dataKey),
              let decoded = try? JSONDecoder().decode(KallistiWidgetData.self, from: raw)
        else {
            return .empty
        }
        return decoded
    }
}
