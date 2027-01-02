import SwiftUI
import UIKit

import NiuMaDevCore

struct DiffViewerSheet: View {
    let input: DiffSheetInput
    @Environment(\.dismiss) private var dismiss

    @State private var selectedIndex: Int
    @State private var computed: DiffResultPayload?
    @State private var layoutMetrics: DiffLayoutMetrics = .empty
    @State private var showAllLines = false
    @State private var errorMessage: String?
    @State private var loadedDiffs: [String: ToolDiffPayload] = [:]

    private let initialLineLimit = 160

    init(input: DiffSheetInput) {
        self.input = input
        self._selectedIndex = State(initialValue: min(max(0, input.initialIndex), max(0, input.diffs.count - 1)))
    }

    private var activeDiff: ToolDiffPayload? {
        guard selectedIndex >= 0, selectedIndex < input.diffs.count else { return nil }
        return input.diffs[selectedIndex]
    }

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                if input.diffs.count > 1 {
                    fileSwitcher
                    Divider().overlay(Theme.rule)
                }

                if let activeDiff {
                    Text(activeDiff.path)
                        .font(Theme.mono(12, weight: .semibold))
                        .foregroundStyle(Theme.ink)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.horizontal, 14)
                        .padding(.vertical, 10)
                        .background(Theme.sheet)

                    Divider().overlay(Theme.rule)
                }

                if let errorMessage {
                    ContentUnavailableView(
                        tr("Unable to Render Diff"),
                        systemImage: "exclamationmark.triangle",
                        description: Text(errorMessage)
                    )
                } else if let computed {
                    diffLinesScroll(computed)
                } else {
                    ProgressView()
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .background(Theme.canvas)
            .navigationTitle(input.title)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(tr("Done")) {
                        dismiss()
                    }
                }
            }
            .task(id: selectedIndex) {
                await loadDiff()
            }
        }
    }

    private var fileSwitcher: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            GlassContainer(spacing: 6) {
                HStack(spacing: 6) {
                    ForEach(Array(input.diffs.enumerated()), id: \.offset) { idx, diff in
                        let isSelected = idx == selectedIndex
                        let shortName = URL(fileURLWithPath: diff.path).lastPathComponent

                        Button {
                            selectedIndex = idx
                            showAllLines = false
                        } label: {
                            Text(shortName)
                                .font(Theme.mono(11.5, weight: isSelected ? .semibold : .regular))
                                .foregroundStyle(isSelected ? Theme.onAccent : Theme.ink)
                                .padding(.horizontal, 10)
                                .padding(.vertical, 6)
                                .glassCapsule(
                                    tint: isSelected ? Theme.accent : nil,
                                    interactive: true
                                )
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
        }
        .background(Theme.sheet)
    }

    private func diffLinesScroll(_ result: DiffResultPayload) -> some View {
        let total = result.lines.count
        let visibleLines = showAllLines ? result.lines : Array(result.lines.prefix(initialLineLimit))

        return GeometryReader { geo in
            let contentWidth = max(geo.size.width, layoutMetrics.minContentWidth)

            ScrollView([.vertical, .horizontal]) {
                LazyVStack(alignment: .leading, spacing: 0) {
                    ForEach(Array(visibleLines.enumerated()), id: \.offset) { _, line in
                        HStack(alignment: .firstTextBaseline, spacing: 0) {
                            Text(line.oldLine.map(String.init) ?? "")
                                .font(Theme.mono(10.5))
                                .foregroundStyle(Theme.tertiary)
                                .frame(width: layoutMetrics.lineNumberWidth, alignment: .trailing)
                                .padding(.trailing, 4)

                            Text(line.newLine.map(String.init) ?? "")
                                .font(Theme.mono(10.5))
                                .foregroundStyle(Theme.tertiary)
                                .frame(width: layoutMetrics.lineNumberWidth, alignment: .trailing)
                                .padding(.trailing, 6)

                            Text(prefixSymbol(line.lineType))
                                .font(Theme.mono(11.5, weight: .bold))
                                .foregroundStyle(lineTextColor(line.lineType))
                                .frame(width: 14, alignment: .center)

                            Text(Self.displayText(line.text))
                                .font(Theme.mono(11.5))
                                .foregroundStyle(lineTextColor(line.lineType))
                                .lineLimit(1)
                                .fixedSize(horizontal: true, vertical: false)
                                .textSelection(.enabled)

                            Spacer(minLength: 16)
                        }
                        .padding(.vertical, 2)
                        .padding(.horizontal, 6)
                        .frame(width: contentWidth, alignment: .leading)
                        .background(lineBackground(line.lineType))
                    }

                    if !showAllLines && total > initialLineLimit {
                        Button {
                            showAllLines = true
                            layoutMetrics = DiffLayoutMetrics.measure(lines: result.lines)
                        } label: {
                            Text(tr("Show all %d lines", total))
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(Theme.accent)
                                .padding(.vertical, 14)
                                .padding(.horizontal, 20)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
                .frame(width: contentWidth, alignment: .leading)
                .padding(.vertical, 8)
            }
        }
    }

    private func loadDiff() async {
        computed = nil
        layoutMetrics = .empty
        errorMessage = nil
        guard let activeDiff else { return }

        do {
            var resolvedDiff = activeDiff

            if resolvedDiff.detailOmitted == true {
                let cacheKey = "\(input.itemId(at: selectedIndex) ?? "")::\(resolvedDiff.path)"

                if let cached = loadedDiffs[cacheKey] {
                    resolvedDiff = cached
                } else if let itemId = input.itemId(at: selectedIndex),
                          let loadDiff = input.onLoadDiff {
                    let fetched = try await loadDiff(itemId, resolvedDiff.path)
                    loadedDiffs[cacheKey] = fetched
                    resolvedDiff = fetched
                }
            }

            let encoded = try JSONEncoder().encode(resolvedDiff)
            let raw = String(decoding: encoded, as: UTF8.self)
            let resultJson = try await Task.detached(priority: .userInitiated) {
                try computeToolDiffJson(diffJson: raw)
            }.value

            guard let data = resultJson.data(using: .utf8) else {
                errorMessage = tr("Invalid diff payload.")
                return
            }

            let decoded = try JSONDecoder().decode(DiffResultPayload.self, from: data)
            let visible = showAllLines ? decoded.lines : Array(decoded.lines.prefix(initialLineLimit))
            layoutMetrics = DiffLayoutMetrics.measure(lines: visible)
            computed = decoded
        } catch let err as MobileError {
            errorMessage = err.friendlyMessage
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    static func displayText(_ raw: String) -> String {
        if raw.contains("\t") {
            return raw.replacingOccurrences(of: "\t", with: "    ")
        }
        return raw
    }

    private func prefixSymbol(_ kind: DiffLineType) -> String {
        switch kind {
        case .added: "+"
        case .deleted: "-"
        case .gap: "⋯"
        case .context, .unknown: " "
        }
    }

    private func lineBackground(_ kind: DiffLineType) -> Color {
        switch kind {
        case .added: Theme.diffAddedBg
        case .deleted: Theme.diffDeletedBg
        case .gap: Theme.fill
        case .context, .unknown: Color.clear
        }
    }

    private func lineTextColor(_ kind: DiffLineType) -> Color {
        switch kind {
        case .added: Theme.diffAddedText
        case .deleted: Theme.diffDeletedText
        case .gap: Theme.secondary
        case .context, .unknown: Theme.ink
        }
    }
}

private struct DiffLayoutMetrics {
    let lineNumberWidth: CGFloat
    let minContentWidth: CGFloat

    static let empty = DiffLayoutMetrics(lineNumberWidth: 34, minContentWidth: 0)

    static func measure(lines: [MobileDiffLine]) -> DiffLayoutMetrics {
        let maxLineNum = lines.reduce(0) { acc, line in
            max(acc, Int(line.oldLine ?? 0), Int(line.newLine ?? 0))
        }
        let digitCount = max(3, String(max(1, maxLineNum)).count)
        let lineNumFont = UIFont.monospacedSystemFont(ofSize: 10.5, weight: .regular)
        let digitWidth = ceil(("8" as NSString).size(withAttributes: [.font: lineNumFont]).width)
        let lineNumberWidth = max(30, ceil(CGFloat(digitCount) * digitWidth) + 8)

        let codeFont = UIFont.monospacedSystemFont(ofSize: 11.5, weight: .regular)

        let candidates = lines
            .map { line -> (text: String, weight: Int) in
                let expanded = DiffViewerSheet.displayText(line.text)
                let weight = expanded.unicodeScalars.reduce(0) { sum, scalar in
                    sum + (scalar.isASCII ? 1 : 2)
                }
                return (expanded, weight)
            }
            .sorted { $0.weight > $1.weight }
            .prefix(16)

        var maxTextWidth: CGFloat = 0

        for candidate in candidates {
            let width = ceil((candidate.text as NSString).size(withAttributes: [.font: codeFont]).width)
            if width > maxTextWidth {
                maxTextWidth = width
            }
        }

        // Row horizontal budget:
        // leading padding (6) + oldLine + gap (4) + newLine + gap (6)
        // + prefix (14) + code text + trailing padding/spacer (28) + safety slack (12)
        let fixedWidth = 6 + lineNumberWidth + 4 + lineNumberWidth + 6 + 14 + 28 + 12
        return DiffLayoutMetrics(
            lineNumberWidth: lineNumberWidth,
            minContentWidth: fixedWidth + maxTextWidth
        )
    }
}
