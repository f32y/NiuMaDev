import SwiftUI
import UIKit

import NiuMaDevCore

struct DiffViewerSheet: View {
    let input: DiffSheetInput
    @Environment(\.dismiss) private var dismiss

    @State private var selectedIndex: Int
    @State private var computed: DiffResultPayload?
    @State private var showAllLines = false
    @State private var copiedPatch = false
    @State private var errorMessage: String?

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
                    HStack(spacing: 8) {
                        Text(activeDiff.path)
                            .font(Theme.mono(12, weight: .semibold))
                            .foregroundStyle(Theme.ink)
                            .lineLimit(1)
                            .truncationMode(.middle)

                        Spacer()

                        if let computed, !computed.unifiedPatch.isEmpty {
                            Button {
                                UIPasteboard.general.string = computed.unifiedPatch
                                copiedPatch = true

                                DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
                                    copiedPatch = false
                                }
                            } label: {
                                Label(
                                    copiedPatch ? tr("Copied") : tr("Copy Patch"),
                                    systemImage: copiedPatch ? "checkmark" : "doc.on.doc"
                                )
                            }
                            .buttonStyle(GlassActionPillStyle(tint: Theme.accent))
                        }
                    }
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

        return ScrollView([.vertical, .horizontal]) {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(visibleLines) { line in
                    HStack(spacing: 0) {
                        Text(line.oldLine.map(String.init) ?? "")
                            .font(Theme.mono(10.5))
                            .foregroundStyle(Theme.tertiary)
                            .frame(width: 42, alignment: .trailing)
                            .padding(.trailing, 6)

                        Text(line.newLine.map(String.init) ?? "")
                            .font(Theme.mono(10.5))
                            .foregroundStyle(Theme.tertiary)
                            .frame(width: 42, alignment: .trailing)
                            .padding(.trailing, 8)

                        Text(prefixSymbol(line.kind))
                            .font(Theme.mono(11.5, weight: .bold))
                            .foregroundStyle(lineTextColor(line.kind))
                            .frame(width: 14, alignment: .center)

                        Text(line.text)
                            .font(Theme.mono(11.5))
                            .foregroundStyle(lineTextColor(line.kind))
                            .textSelection(.enabled)

                        Spacer(minLength: 16)
                    }
                    .padding(.vertical, 1.5)
                    .padding(.horizontal, 6)
                    .background(lineBackground(line.kind))
                }

                if !showAllLines && total > initialLineLimit {
                    Button {
                        showAllLines = true
                    } label: {
                        Text(tr("Show all %d lines", total))
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.accent)
                            .padding(.vertical, 14)
                            .padding(.horizontal, 20)
                    }
                }
            }
            .padding(.vertical, 8)
        }
    }

    private func loadDiff() async {
        computed = nil
        errorMessage = nil

        guard let activeDiff else { return }

        do {
            let encoded = try JSONEncoder().encode(activeDiff)
            let raw = String(decoding: encoded, as: UTF8.self)

            let resultJson = try await Task.detached(priority: .userInitiated) {
                try computeToolDiffJson(diffJson: raw)
            }.value

            guard let data = resultJson.data(using: .utf8) else {
                errorMessage = tr("Invalid diff payload.")

                return
            }

            computed = try JSONDecoder().decode(DiffResultPayload.self, from: data)
        } catch let err as MobileError {
            errorMessage = err.friendlyMessage
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    private func prefixSymbol(_ kind: String) -> String {
        switch kind {
        case "added": "+"
        case "deleted": "-"
        case "gap": "⋯"
        default: " "
        }
    }

    private func lineBackground(_ kind: String) -> Color {
        switch kind {
        case "added": Theme.diffAddedBg
        case "deleted": Theme.diffDeletedBg
        case "gap": Theme.fill
        default: Color.clear
        }
    }

    private func lineTextColor(_ kind: String) -> Color {
        switch kind {
        case "added": Theme.diffAddedText
        case "deleted": Theme.diffDeletedText
        case "gap": Theme.secondary
        default: Theme.ink
        }
    }
}
