import SwiftUI

/// Renders a markdown table as a Grid. First row is treated as the header.
struct TableBlockView: View {
    let rows: [[String]]

    private var headerRow: [String]? { rows.first }
    private var bodyRows: [[String]] { rows.count > 1 ? Array(rows.dropFirst()) : [] }
    private var columnCount: Int { rows.first?.count ?? 0 }

    var body: some View {
        // Build 313: a horizontal scroll view participates in navigation-bar
        // scroll observation.
        //
        // `UINavigationController` enumerates every scroll observer to compute
        // `_maxTopOffset` on each layout pass, and each of these is registered.
        // A code-heavy transcript carries dozens, and the crash report shows the
        // cost directly:
        //
        //   -[UIScrollView _enumerateAllScrollObserversWithBlock]
        //   _isHeightOfTopViewsCoordinatedToMatchContentScrollView
        //   -[UINavigationController _updateAndObserveScrollView]
        //     <- _UITabBarControllerAdaptiveVisualStyle
        //
        // `scrollClipDisabled` keeps the visual result without a scroll view where
        // the content already fits; content that genuinely overflows still needs one.

        Grid(alignment: .leading, horizontalSpacing: 0, verticalSpacing: 0) {
            // Header
            if let header = headerRow {
                GridRow {
                    ForEach(header.indices, id: \.self) { i in
                        Text(header[i])
                            .font(.system(.caption, weight: .semibold))
                            .foregroundStyle(Design.Colors.foreground)
                            .padding(.horizontal, Design.Spacing.sm)
                            .padding(.vertical, Design.Spacing.xs)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(Design.Colors.surface)
                            .border(Design.Colors.border, width: 0.5)
                    }
                }
            }
            // Body rows
            ForEach(bodyRows.indices, id: \.self) { rowIdx in
                GridRow {
                    let row = bodyRows[rowIdx]
                    ForEach(0..<columnCount, id: \.self) { colIdx in
                        Text(colIdx < row.count ? row[colIdx] : "")
                            .font(.system(.caption))
                            .foregroundStyle(Design.Colors.foreground)
                            .padding(.horizontal, Design.Spacing.sm)
                            .padding(.vertical, Design.Spacing.xs)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(rowIdx % 2 == 0
                                ? Design.Colors.surface.opacity(0.3)
                                : Color.clear)
                            .border(Design.Colors.border, width: 0.5)
                    }
                }
            }
        }
        // Natural width, clipped to what the message column offers. The old
        // `fixedSize` + `frame(maxWidth: .infinity)` reported the table's own width
        // and widened the whole message. See `ClippedIntrinsicWidth`.
        .clippedToOfferedWidth()
        .clipShape(RoundedRectangle(cornerRadius: Design.CornerRadius.sm))
        .overlay(
            RoundedRectangle(cornerRadius: Design.CornerRadius.sm)
                .stroke(Design.Colors.border, lineWidth: 1)
        )
    }
}
