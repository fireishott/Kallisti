import Foundation

/// The app and the widget extension must agree on the shape of the shared
/// snapshot byte for byte, because they decode it from the same App Group key
/// and ship as separate binaries.
///
/// Build 273: they did not. `Kallisti/Models/HeraldWidgetData.swift` and
/// `KallistiWidgets/Models/HeraldWidgetData.swift` were two hand-maintained
/// copies of one struct, and they had already drifted - the app's copy was
/// missing every field the widget needed to be useful. Nothing failed loudly
/// because JSON decoding drops unknown keys, so the widget silently rendered
/// stale defaults.
///
/// The widget's copy is the single definition, compiled into both targets. This
/// name is kept as an alias purely so existing call sites keep reading
/// naturally.
typealias HeraldWidgetData = KallistiWidgetData
