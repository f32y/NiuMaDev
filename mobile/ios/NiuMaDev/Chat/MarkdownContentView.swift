import SwiftUI
import UIKit

/// Native SwiftUI Markdown renderer with dark code blocks, tables, lists, blockquotes,
/// headings, and an external-link confirmation prompt.
struct MarkdownContentView: View {
    let text: String
    var monospaced: Bool = false
    var fontSize: CGFloat = 17

    @State private var pendingExternalURL: URL?

    var body: some View {
        let blocks = MarkdownParser.parse(text)

        VStack(alignment: .leading, spacing: 10) {
            ForEach(blocks) { block in
                renderBlock(block)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .environment(\.openURL, OpenURLAction { url in
            pendingExternalURL = url

            return .handled
        })
        .alert(
            tr("Open External Link?"),
            isPresented: Binding(
                get: { pendingExternalURL != nil },
                set: { if !$0 { pendingExternalURL = nil } }
            )
        ) {
            Button(tr("Cancel"), role: .cancel) {
                pendingExternalURL = nil
            }

            Button(tr("Open")) {
                if let url = pendingExternalURL {
                    UIApplication.shared.open(url)
                }

                pendingExternalURL = nil
            }
        } message: {
            if let url = pendingExternalURL {
                Text(url.host ?? url.absoluteString)
            }
        }
    }

    @ViewBuilder
    private func renderBlock(_ block: MarkdownBlock) -> some View {
        switch block {
        case .heading(let level, let content):
            inlineText(content)
                .font(headingFont(level))
                .foregroundStyle(Theme.ink)
                .padding(.top, level <= 2 ? 4 : 2)
        case .paragraph(let content):
            inlineText(content)
                .font(bodyFont)
                .foregroundStyle(Theme.ink)
                .textSelection(.enabled)
        case .codeFence(let language, let code):
            CodeFenceView(language: language, code: code, fontSize: max(11, fontSize - 2))
        case .bulletList(let items):
            VStack(alignment: .leading, spacing: 5) {
                ForEach(Array(items.enumerated()), id: \.offset) { _, item in
                    HStack(alignment: .top, spacing: 8) {
                        Text("•")
                            .font(bodyFont)
                            .foregroundStyle(Theme.accent)

                        inlineText(item)
                            .font(bodyFont)
                            .foregroundStyle(Theme.ink)
                            .textSelection(.enabled)
                    }
                }
            }
        case .orderedList(let items):
            VStack(alignment: .leading, spacing: 5) {
                ForEach(Array(items.enumerated()), id: \.offset) { idx, item in
                    HStack(alignment: .top, spacing: 8) {
                        Text("\(idx + 1).")
                            .font(bodyFont.weight(.medium))
                            .foregroundStyle(Theme.accent)
                            .frame(minWidth: 18, alignment: .trailing)

                        inlineText(item)
                            .font(bodyFont)
                            .foregroundStyle(Theme.ink)
                            .textSelection(.enabled)
                    }
                }
            }
        case .blockquote(let content):
            HStack(spacing: 10) {
                RoundedRectangle(cornerRadius: 2)
                    .fill(Theme.accent.opacity(0.6))
                    .frame(width: 3)

                inlineText(content)
                    .font(bodyFont)
                    .foregroundStyle(Theme.ink2)
                    .textSelection(.enabled)
            }
            .padding(.vertical, 2)
        case .table(let headers, let rows):
            ScrollView(.horizontal, showsIndicators: false) {
                VStack(alignment: .leading, spacing: 0) {
                    HStack(spacing: 0) {
                        ForEach(Array(headers.enumerated()), id: \.offset) { _, cell in
                            inlineText(cell)
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(Theme.ink)
                                .frame(minWidth: 96, alignment: .leading)
                                .padding(.horizontal, 10)
                                .padding(.vertical, 7)
                        }
                    }
                    .background(Theme.fill)

                    Divider()

                    ForEach(Array(rows.enumerated()), id: \.offset) { rowIdx, row in
                        HStack(spacing: 0) {
                            ForEach(Array(row.enumerated()), id: \.offset) { _, cell in
                                inlineText(cell)
                                    .font(.caption)
                                    .foregroundStyle(Theme.ink2)
                                    .frame(minWidth: 96, alignment: .leading)
                                    .padding(.horizontal, 10)
                                    .padding(.vertical, 6)
                            }
                        }
                        .background(rowIdx.isMultiple(of: 2) ? Color.clear : Theme.fill.opacity(0.45))
                    }
                }
                .clipShape(RoundedRectangle(cornerRadius: 8))
                .overlay(
                    RoundedRectangle(cornerRadius: 8)
                        .stroke(Theme.rule, lineWidth: 0.5)
                )
            }
        case .divider:
            Divider()
                .overlay(Theme.rule)
        }
    }

    private var bodyFont: Font {
        monospaced ? Theme.mono(fontSize) : .system(size: fontSize)
    }

    private func headingFont(_ level: Int) -> Font {
        switch level {
        case 1: .system(size: fontSize + 5, weight: .bold)
        case 2: .system(size: fontSize + 3, weight: .bold)
        case 3: .system(size: fontSize + 1.5, weight: .semibold)
        default: .system(size: fontSize, weight: .semibold)
        }
    }

    private func inlineText(_ raw: String) -> Text {
        if let attributed = try? AttributedString(
            markdown: raw,
            options: AttributedString.MarkdownParsingOptions(
                interpretedSyntax: .inlineOnlyPreservingWhitespace
            )
        ) {
            return Text(attributed)
        }

        return Text(raw)
    }
}

private struct CodeFenceView: View {
    let language: String
    let code: String
    var fontSize: CGFloat = 15

    @State private var copied = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                Text(language.isEmpty ? "code" : language)
                    .font(Theme.mono(11, weight: .medium))
                    .foregroundStyle(Theme.codePrompt)

                Spacer()

                Button {
                    UIPasteboard.general.string = code
                    copied = true

                    DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
                        copied = false
                    }
                } label: {
                    Label(copied ? tr("Copied") : tr("Copy"), systemImage: copied ? "checkmark" : "doc.on.doc")
                        .font(.caption2.weight(.medium))
                        .foregroundStyle(Theme.codePrompt)
                }
                .buttonStyle(.plain)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 7)
            .background(Color.white.opacity(0.06))

            ScrollView(.horizontal, showsIndicators: false) {
                Text(code)
                    .font(Theme.mono(fontSize))
                    .foregroundStyle(Theme.codeText)
                    .textSelection(.enabled)
                    .padding(12)
            }
        }
        .background(Theme.codeBackground, in: RoundedRectangle(cornerRadius: 10))
        .overlay(
            RoundedRectangle(cornerRadius: 10)
                .stroke(Color.white.opacity(0.08), lineWidth: 0.5)
        )
    }
}

private enum MarkdownBlock: Identifiable {
    case heading(level: Int, text: String)
    case paragraph(String)
    case codeFence(language: String, code: String)
    case bulletList([String])
    case orderedList([String])
    case blockquote(String)
    case table(headers: [String], rows: [[String]])
    case divider

    var id: String {
        switch self {
        case .heading(let lvl, let txt): "h\(lvl):\(txt.prefix(40))"
        case .paragraph(let txt): "p:\(txt.prefix(60)):\(txt.count)"
        case .codeFence(let lang, let code): "c:\(lang):\(code.prefix(40)):\(code.count)"
        case .bulletList(let items): "ul:\(items.count):\(items.first?.prefix(30) ?? "")"
        case .orderedList(let items): "ol:\(items.count):\(items.first?.prefix(30) ?? "")"
        case .blockquote(let txt): "q:\(txt.prefix(40))"
        case .table(let headers, let rows): "t:\(headers.count):\(rows.count)"
        case .divider: "hr"
        }
    }
}

private enum MarkdownParser {
    static func parse(_ source: String) -> [MarkdownBlock] {
        let lines = source.components(separatedBy: "\n")

        var blocks: [MarkdownBlock] = []
        var idx = 0

        while idx < lines.count {
            let line = lines[idx]
            let trimmed = line.trimmingCharacters(in: .whitespaces)

            if trimmed.isEmpty {
                idx += 1

                continue
            }

            if trimmed.hasPrefix("```") {
                let language = String(trimmed.dropFirst(3)).trimmingCharacters(in: .whitespaces)

                var codeLines: [String] = []

                idx += 1

                while idx < lines.count {
                    let current = lines[idx]

                    if current.trimmingCharacters(in: .whitespaces).hasPrefix("```") {
                        idx += 1

                        break
                    }

                    codeLines.append(current)

                    idx += 1
                }

                blocks.append(.codeFence(language: language, code: codeLines.joined(separator: "\n")))

                continue
            }

            if trimmed == "---" || trimmed == "***" || trimmed == "___" {
                blocks.append(.divider)

                idx += 1

                continue
            }

            if let (level, text) = parseHeading(trimmed) {
                blocks.append(.heading(level: level, text: text))

                idx += 1

                continue
            }

            if trimmed.hasPrefix("> ") || trimmed == ">" {
                var quoteLines: [String] = []

                while idx < lines.count {
                    let t = lines[idx].trimmingCharacters(in: .whitespaces)

                    if t.hasPrefix("> ") {
                        quoteLines.append(String(t.dropFirst(2)))

                        idx += 1
                    } else if t == ">" {
                        quoteLines.append("")

                        idx += 1
                    } else {
                        break
                    }
                }

                blocks.append(.blockquote(quoteLines.joined(separator: "\n")))

                continue
            }

            if isTableHeader(lines: lines, index: idx) {
                let headers = splitTableRow(lines[idx])

                var rows: [[String]] = []

                idx += 2

                while idx < lines.count {
                    let t = lines[idx].trimmingCharacters(in: .whitespaces)

                    if t.contains("|") && !t.isEmpty {
                        rows.append(splitTableRow(lines[idx]))

                        idx += 1
                    } else {
                        break
                    }
                }

                blocks.append(.table(headers: headers, rows: rows))

                continue
            }

            if isBullet(trimmed) {
                var items: [String] = []

                while idx < lines.count {
                    let t = lines[idx].trimmingCharacters(in: .whitespaces)

                    if isBullet(t) {
                        items.append(String(t.dropFirst(2)).trimmingCharacters(in: .whitespaces))

                        idx += 1
                    } else {
                        break
                    }
                }

                blocks.append(.bulletList(items))

                continue
            }

            if orderedItem(trimmed) != nil {
                var items: [String] = []

                while idx < lines.count {
                    let t = lines[idx].trimmingCharacters(in: .whitespaces)

                    if let text = orderedItem(t) {
                        items.append(text)

                        idx += 1
                    } else {
                        break
                    }
                }

                blocks.append(.orderedList(items))

                continue
            }

            var paragraphLines: [String] = []

            while idx < lines.count {
                let current = lines[idx]
                let t = current.trimmingCharacters(in: .whitespaces)

                if t.isEmpty
                    || t.hasPrefix("```")
                    || parseHeading(t) != nil
                    || t.hasPrefix("> ")
                    || isBullet(t)
                    || orderedItem(t) != nil
                    || t == "---"
                    || isTableHeader(lines: lines, index: idx) {
                    break
                }

                paragraphLines.append(current)

                idx += 1
            }

            if !paragraphLines.isEmpty {
                blocks.append(.paragraph(paragraphLines.joined(separator: "\n")))
            } else {
                idx += 1
            }
        }

        return blocks
    }

    private static func parseHeading(_ line: String) -> (Int, String)? {
        var count = 0

        for ch in line {
            if ch == "#" {
                count += 1
            } else {
                break
            }
        }

        guard count >= 1, count <= 6 else { return nil }

        let rest = line.dropFirst(count)

        guard rest.first == " " else { return nil }

        return (count, String(rest.dropFirst()).trimmingCharacters(in: .whitespaces))
    }

    private static func isBullet(_ line: String) -> Bool {
        line.hasPrefix("- ") || line.hasPrefix("* ") || line.hasPrefix("+ ")
    }

    private static func orderedItem(_ line: String) -> String? {
        guard let dotIndex = line.firstIndex(of: ".") else { return nil }

        let prefix = line[..<dotIndex]

        guard !prefix.isEmpty, prefix.allSatisfy(\.isNumber) else { return nil }

        let afterDot = line.index(after: dotIndex)

        guard afterDot < line.endIndex, line[afterDot] == " " else { return nil }

        return String(line[line.index(after: afterDot)...]).trimmingCharacters(in: .whitespaces)
    }

    private static func isTableHeader(lines: [String], index: Int) -> Bool {
        guard index + 1 < lines.count else { return false }

        let header = lines[index].trimmingCharacters(in: .whitespaces)
        let separator = lines[index + 1].trimmingCharacters(in: .whitespaces)

        guard header.contains("|"), separator.contains("|") else { return false }

        let cleaned = separator.replacingOccurrences(of: "|", with: "")
            .replacingOccurrences(of: "-", with: "")
            .replacingOccurrences(of: ":", with: "")
            .replacingOccurrences(of: " ", with: "")

        return cleaned.isEmpty && separator.contains("-")
    }

    private static func splitTableRow(_ line: String) -> [String] {
        var trimmed = line.trimmingCharacters(in: .whitespaces)

        if trimmed.hasPrefix("|") {
            trimmed = String(trimmed.dropFirst())
        }

        if trimmed.hasSuffix("|") {
            trimmed = String(trimmed.dropLast())
        }

        return trimmed.components(separatedBy: "|").map {
            $0.trimmingCharacters(in: .whitespaces)
        }
    }
}
