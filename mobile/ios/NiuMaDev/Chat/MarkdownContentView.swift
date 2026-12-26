import SwiftUI
import UIKit

/// Native SwiftUI Markdown renderer with dark code cards, nested lists, inline code pills,
/// tables, blockquotes, headings, and an external-link confirmation prompt.
struct MarkdownContentView: View {
    let text: String
    var monospaced: Bool = false
    var fontSize: CGFloat = 16

    @State private var pendingExternalURL: URL?

    private var bodyLineSpacing: CGFloat {
        max(4, (fontSize * 0.32).rounded())
    }

    private var blockSpacing: CGFloat {
        max(12, (fontSize * 0.88).rounded())
    }

    var body: some View {
        let blocks = MarkdownParser.parse(text)

        VStack(alignment: .leading, spacing: blockSpacing) {
            ForEach(Array(blocks.enumerated()), id: \.offset) { idx, block in
                renderBlock(block, isFirst: idx == 0, isLast: idx == blocks.count - 1)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .environment(\.openURL, OpenURLAction { url in
            guard let safeURL = sanitizedExternalHttpURL(url.absoluteString) else {
                return .discarded
            }

            pendingExternalURL = safeURL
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
                if let url = pendingExternalURL, isSafeExternalHttpURL(url) {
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
    private func renderBlock(_ block: MarkdownBlock, isFirst: Bool, isLast: Bool) -> some View {
        switch block {
        case .heading(let level, let content):
            inlineText(content)
                .font(headingFont(level))
                .foregroundStyle(Theme.ink)
                .lineSpacing(max(3, bodyLineSpacing - 1))
                .fixedSize(horizontal: false, vertical: true)
                .padding(.top, isFirst ? 0 : headingTopPadding(level))
        case .paragraph(let content):
            inlineText(content)
                .font(bodyFont)
                .foregroundStyle(Theme.transcriptInk)
                .lineSpacing(bodyLineSpacing)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
        case .codeFence(let language, let code):
            CodeFenceView(language: language, code: code, fontSize: max(12, fontSize - 2))
                .padding(.top, isFirst ? 0 : 2)
                .padding(.bottom, isLast ? 0 : 6)
        case .list(let items):
            VStack(alignment: .leading, spacing: 8) {
                ForEach(items) { item in
                    HStack(alignment: .firstTextBaseline, spacing: 9) {
                        Text(item.marker)
                            .font(item.isOrdered ? bodyFont.weight(.medium) : bodyFont)
                            .foregroundStyle(Theme.secondary)
                            .frame(
                                minWidth: item.isOrdered ? 20 : 10,
                                alignment: item.isOrdered ? .trailing : .center
                            )

                        inlineText(item.text)
                            .font(bodyFont)
                            .foregroundStyle(Theme.transcriptInk)
                            .lineSpacing(bodyLineSpacing)
                            .fixedSize(horizontal: false, vertical: true)
                            .textSelection(.enabled)
                    }
                    .padding(.leading, CGFloat(item.indentLevel) * 18)
                }
            }
        case .blockquote(let content):
            HStack(alignment: .top, spacing: 12) {
                RoundedRectangle(cornerRadius: 1.5)
                    .fill(Theme.accent.opacity(0.55))
                    .frame(width: 2.5)
                    .padding(.vertical, 2)

                inlineText(content)
                    .font(bodyFont)
                    .foregroundStyle(Theme.ink2)
                    .lineSpacing(bodyLineSpacing)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
            }
            .padding(.vertical, 3)
        case .table(let headers, let rows):
            ScrollView(.horizontal, showsIndicators: false) {
                VStack(alignment: .leading, spacing: 0) {
                    HStack(spacing: 0) {
                        ForEach(Array(headers.enumerated()), id: \.offset) { _, cell in
                            inlineText(cell)
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(Theme.ink)
                                .frame(minWidth: 100, alignment: .leading)
                                .padding(.horizontal, 12)
                                .padding(.vertical, 8)
                        }
                    }
                    .background(Theme.fill)

                    Divider().overlay(Theme.rule)

                    ForEach(Array(rows.enumerated()), id: \.offset) { rowIdx, row in
                        HStack(spacing: 0) {
                            ForEach(Array(row.enumerated()), id: \.offset) { _, cell in
                                inlineText(cell)
                                    .font(.caption)
                                    .foregroundStyle(Theme.ink2)
                                    .lineSpacing(3)
                                    .frame(minWidth: 100, alignment: .leading)
                                    .padding(.horizontal, 12)
                                    .padding(.vertical, 8)
                            }
                        }
                        .background(rowIdx.isMultiple(of: 2) ? Color.clear : Theme.fill.opacity(0.45))
                    }
                }
                .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                        .stroke(Theme.rule, lineWidth: 0.5)
                )
            }
            .padding(.vertical, 3)
        case .divider:
            Divider()
                .overlay(Theme.rule.opacity(0.75))
                .padding(.vertical, 8)
        }
    }

    private var bodyFont: Font {
        monospaced ? Theme.mono(fontSize) : .system(size: fontSize)
    }

    private func headingFont(_ level: Int) -> Font {
        switch level {
        case 1: .system(size: fontSize + 4.5, weight: .bold)
        case 2: .system(size: fontSize + 2.5, weight: .bold)
        case 3: .system(size: fontSize + 1, weight: .semibold)
        default: .system(size: fontSize, weight: .semibold)
        }
    }

    private func headingTopPadding(_ level: Int) -> CGFloat {
        switch level {
        case 1: 12
        case 2: 10
        case 3: 8
        default: 4
        }
    }

    private func inlineText(_ raw: String) -> Text {
        guard var attributed = try? AttributedString(
            markdown: raw,
            options: AttributedString.MarkdownParsingOptions(
                interpretedSyntax: .inlineOnlyPreservingWhitespace
            )
        ) else {
            return Text(raw)
        }

        let inlineCodeFont = Theme.mono(max(11, fontSize - 1.5))

        let codeRanges: [Range<AttributedString.Index>] = attributed.runs.compactMap { run in
            guard let intent = run.inlinePresentationIntent, intent.contains(.code) else {
                return nil
            }
            return run.range
        }

        for range in codeRanges.reversed() {
            attributed[range].font = inlineCodeFont
            attributed[range].foregroundColor = Theme.ink
            attributed[range].backgroundColor = Theme.inlineCodeBg
            var spacer = AttributedString("\u{2009}")
            spacer.font = inlineCodeFont
            spacer.backgroundColor = Theme.inlineCodeBg
            attributed.insert(spacer, at: range.upperBound)
            attributed.insert(spacer, at: range.lowerBound)
        }

        return Text(attributed)
    }
}

private struct CodeFenceView: View {
    let language: String
    let code: String
    var fontSize: CGFloat = 14

    @State private var copied = false

    private var displayLanguage: String {
        let lowered = language.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()

        switch lowered {
        case "": return "Code"
        case "sh", "zsh", "shell": return "Shell"
        case "bash": return "Bash"
        case "powershell", "pwsh", "ps1": return "PowerShell"
        case "rs", "rust": return "Rust"
        case "swift": return "Swift"
        case "ts", "typescript": return "TypeScript"
        case "tsx": return "TSX"
        case "js", "javascript": return "JavaScript"
        case "jsx": return "JSX"
        case "py", "python": return "Python"
        case "go", "golang": return "Go"
        case "json": return "JSON"
        case "yaml", "yml": return "YAML"
        case "toml": return "TOML"
        case "html": return "HTML"
        case "css": return "CSS"
        case "sql": return "SQL"
        case "cpp", "c++": return "C++"
        case "c": return "C"
        case "objc", "objective-c": return "Objective-C"
        case "md", "markdown": return "Markdown"
        case "diff": return "Diff"
        default: return language.capitalized
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 8) {
                Text(displayLanguage)
                    .font(.system(size: 13, weight: .medium))
                    .foregroundStyle(Theme.codePrompt)
                Spacer()

                Button {
                    UIPasteboard.general.string = code
                    copied = true
                    DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
                        copied = false
                    }
                } label: {
                    Image(systemName: copied ? "checkmark" : "doc.on.doc")
                        .font(.system(size: 14, weight: .medium))
                        .foregroundStyle(copied ? Theme.online : Theme.codePrompt)
                        .frame(width: 28, height: 28)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(copied ? tr("Copied") : tr("Copy"))
            }
            .padding(.horizontal, 16)
            .padding(.top, 11)
            .padding(.bottom, 8)

            ScrollView(.horizontal, showsIndicators: false) {
                Text(code)
                    .font(Theme.mono(fontSize))
                    .foregroundStyle(Theme.codeText)
                    .lineSpacing(5)
                    .fixedSize(horizontal: true, vertical: false)
                    .textSelection(.enabled)
                    .padding(.horizontal, 16)
                    .padding(.bottom, 16)
            }
        }
        .background(Theme.codeBackground, in: RoundedRectangle(cornerRadius: 16, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 16, style: .continuous)
                .stroke(Color.white.opacity(0.08), lineWidth: 0.5)
        )
    }
}

private struct MarkdownListItem: Identifiable {
    let id: Int
    let marker: String
    let indentLevel: Int
    let isOrdered: Bool
    let text: String
}

private enum MarkdownBlock {
    case heading(level: Int, text: String)
    case paragraph(String)
    case codeFence(language: String, code: String)
    case list([MarkdownListItem])
    case blockquote(String)
    case table(headers: [String], rows: [[String]])
    case divider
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

            if parseListLine(line) != nil {
                var items: [MarkdownListItem] = []
                var indentStack: [Int] = []

                while idx < lines.count {
                    guard let parsed = parseListLine(lines[idx]) else {
                        break
                    }

                    while let last = indentStack.last, last > parsed.indent {
                        indentStack.removeLast()
                    }

                    if indentStack.isEmpty || parsed.indent > indentStack[indentStack.count - 1] {
                        indentStack.append(parsed.indent)
                    }

                    let level = min(4, max(0, indentStack.count - 1))
                    let marker = parsed.isOrdered ? parsed.marker : bulletSymbol(for: level)

                    items.append(
                        MarkdownListItem(
                            id: items.count,
                            marker: marker,
                            indentLevel: level,
                            isOrdered: parsed.isOrdered,
                            text: parsed.text
                        )
                    )

                    idx += 1
                }

                blocks.append(.list(items))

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
                    || parseListLine(current) != nil
                    || t == "---"
                    || t == "***"
                    || t == "___"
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

    private static func leadingIndentWidth(_ line: String) -> Int {
        var width = 0

        for ch in line {
            if ch == " " {
                width += 1
            } else if ch == "\t" {
                width += 4
            } else {
                break
            }
        }

        return width
    }

    private static func bulletSymbol(for indentLevel: Int) -> String {
        switch indentLevel {
        case 0: "•"
        case 1: "◦"
        default: "▪"
        }
    }

    private static func parseListLine(
        _ line: String
    ) -> (indent: Int, isOrdered: Bool, marker: String, text: String)? {
        let indent = leadingIndentWidth(line)
        let trimmed = line.trimmingCharacters(in: .whitespaces)

        if trimmed.hasPrefix("- ") || trimmed.hasPrefix("* ") || trimmed.hasPrefix("+ ") {
            let text = String(trimmed.dropFirst(2)).trimmingCharacters(in: .whitespaces)
            return (indent, false, "", text)
        }
        if let (number, text) = parseOrderedItem(trimmed) {
            return (indent, true, "\(number).", text)
        }

        return nil
    }

    private static func parseOrderedItem(_ line: String) -> (String, String)? {
        guard let dotIndex = line.firstIndex(of: ".") else { return nil }
        let prefix = line[..<dotIndex]
        guard !prefix.isEmpty, prefix.allSatisfy(\.isNumber) else { return nil }
        let afterDot = line.index(after: dotIndex)
        guard afterDot < line.endIndex, line[afterDot] == " " else { return nil }
        let text = String(line[line.index(after: afterDot)...]).trimmingCharacters(in: .whitespaces)
        return (String(prefix), text)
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
