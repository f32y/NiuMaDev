import SwiftUI
import UIKit

import NiuMaDevCore

func sanitizedExternalHttpURL(_ raw: String) -> URL? {
    let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)

    guard !trimmed.isEmpty,
          !trimmed.unicodeScalars.contains(where: {
              CharacterSet.controlCharacters.contains($0)
                  || CharacterSet.whitespacesAndNewlines.contains($0)
          }),
          let components = URLComponents(string: trimmed),
          let scheme = components.scheme?.lowercased(),
          scheme == "http" || scheme == "https",
          let host = components.host,
          !host.isEmpty,
          let url = components.url
    else {
        return nil
    }

    return url
}

func isSafeExternalHttpURL(_ url: URL) -> Bool {
    sanitizedExternalHttpURL(url.absoluteString) != nil
}

private func isClientMcpApprovalOptionId(_ optionId: String) -> Bool {
    optionId == ProtocolConstants.mcpAllowSessionOptionId
        || optionId == ProtocolConstants.mcpAllowAlwaysOptionId
}

private func parseQuestionBooleanString(_ raw: String) -> Bool? {
    switch raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
    case "true", "1", "yes": true
    case "false", "0", "no": false
    default: nil
    }
}

struct ApprovalSheet: View {
    let prompt: PermissionPromptPayload
    let onRespond: (String?) async throws -> Void

    @Environment(\.dismiss) private var dismiss

    @State private var isSubmitting = false
    @State private var submittingOptionKey: String?
    @State private var submitError: String?

    private static let cancelKey = "__nmd_cancel__"

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    VStack(alignment: .leading, spacing: 8) {
                        HStack(spacing: 8) {
                            Image(systemName: "hand.raised.fill")
                                .foregroundStyle(Theme.attention)
                            Text(prompt.title)
                                .font(.headline)
                                .foregroundStyle(Theme.ink)
                        }

                        if let subLabel = prompt.subagentLabel {
                            Label(tr("Subagent: %@", subLabel), systemImage: "person.2")
                                .font(.caption)
                                .foregroundStyle(Theme.secondary)
                        }

                        if let mcp = prompt.mcpTarget {
                            let label = mcp.toolName.map { "\(mcp.serverName) / \($0)" } ?? mcp.serverName
                            Label(tr("MCP Server: %@", label), systemImage: "puzzlepiece.extension")
                                .font(.caption.weight(.medium))
                                .foregroundStyle(Theme.accent)
                        }
                    }
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Theme.card, in: RoundedRectangle(cornerRadius: 14))

                    if let preview = prompt.rawInputPreview, !preview.isEmpty {
                        VStack(alignment: .leading, spacing: 6) {
                            SectionLabel(tr("Details"))

                            ScrollView(.horizontal, showsIndicators: false) {
                                Text(preview)
                                    .font(Theme.mono(12))
                                    .foregroundStyle(Theme.codeText)
                                    .textSelection(.enabled)
                                    .padding(12)
                            }
                            .background(Theme.codeBackground, in: RoundedRectangle(cornerRadius: 12))
                        }
                    }

                    if let submitError {
                        HStack(spacing: 8) {
                            Image(systemName: "exclamationmark.triangle.fill")
                                .font(.caption)
                                .foregroundStyle(Theme.danger)
                            Text(submitError)
                                .font(.footnote)
                                .foregroundStyle(Theme.danger)
                        }
                        .padding(12)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(Theme.danger.opacity(0.1), in: RoundedRectangle(cornerRadius: 12))
                    }

                    GlassContainer(spacing: 10) {
                        VStack(spacing: 10) {
                            ForEach(prompt.options) { option in
                                let isAllow = option.optionType == .allowOnce || option.optionType == .allowAlways
                                let isReject = option.optionType == .rejectOnce || option.optionType == .rejectAlways
                                let isThisSubmitting = submittingOptionKey == option.optionId

                                VStack(alignment: .leading, spacing: 4) {
                                    Button {
                                        submit(option.optionId)
                                    } label: {
                                        HStack {
                                            Text(option.name)
                                                .font(.subheadline.weight(.semibold))
                                            Spacer()

                                            if isThisSubmitting {
                                                ProgressView()
                                                    .controlSize(.small)
                                                    .tint(isAllow ? Theme.onAccent : Theme.accent)
                                            } else if isClientMcpApprovalOptionId(option.optionId) {
                                                Text("MCP")
                                                    .font(.caption2.weight(.bold))
                                                    .padding(.horizontal, 6)
                                                    .padding(.vertical, 2)
                                                    .background(Color.white.opacity(0.2), in: .capsule)
                                            }
                                        }
                                    }
                                    .buttonStyle(
                                        ApprovalOptionButtonStyle(
                                            tint: isAllow ? Theme.accent : (isReject ? Theme.danger.opacity(0.14) : nil),
                                            foreground: isAllow ? Theme.onAccent : (isReject ? Theme.danger : Theme.ink)
                                        )
                                    )
                                    .disabled(isSubmitting)

                                    if let warning = option.warning, !warning.isEmpty {
                                        Label(warning, systemImage: "exclamationmark.triangle.fill")
                                            .font(.caption2)
                                            .foregroundStyle(Theme.attention)
                                            .padding(.horizontal, 6)
                                    }
                                }
                            }

                            Button(role: .destructive) {
                                submit(nil)
                            } label: {
                                HStack(spacing: 8) {
                                    if submittingOptionKey == Self.cancelKey {
                                        ProgressView()
                                            .controlSize(.small)
                                            .tint(Theme.danger)
                                    }

                                    Text(tr("Deny & Cancel"))
                                        .font(.subheadline.weight(.medium))
                                }
                            }
                            .buttonStyle(
                                ApprovalOptionButtonStyle(
                                    tint: Theme.danger.opacity(0.12),
                                    foreground: Theme.danger,
                                    capsule: true
                                )
                            )
                            .disabled(isSubmitting)
                        }
                    }
                }
                .padding(16)
            }
            .background(Theme.canvas)
            .navigationTitle(tr("Approval Required"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(tr("Close")) {
                        dismiss()
                    }
                    .disabled(isSubmitting)
                }
            }
        }
    }

    private func submit(_ optionId: String?) {
        guard !isSubmitting else { return }
        isSubmitting = true
        submittingOptionKey = optionId ?? Self.cancelKey
        submitError = nil

        Task {
            do {
                try await onRespond(optionId)
                dismiss()
            } catch let error as MobileError {
                submitError = error.friendlyMessage
            } catch {
                submitError = error.localizedDescription
            }

            isSubmitting = false
            submittingOptionKey = nil
        }
    }
}

struct QuestionSheet: View {
    let prompt: QuestionPromptPayload
    let stepByStep: Bool
    let onSubmit: ([String: Any]?) -> Void

    @Environment(\.dismiss) private var dismiss

    @State private var singleValues: [String: String] = [:]
    @State private var multiValues: [String: Set<String>] = [:]
    @State private var multiOtherEnabled: [String: Bool] = [:]
    @State private var textValues: [String: String] = [:]
    @State private var otherTextValues: [String: String] = [:]
    @State private var boolValues: [String: Bool] = [:]
    @State private var currentStepIndex = 0
    @State private var validationError: String?

    private let otherSentinel = "__nmd_other__"

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    if let msg = prompt.message, !msg.isEmpty {
                        Text(msg)
                            .font(.subheadline)
                            .foregroundStyle(Theme.ink2)
                            .padding(12)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(Theme.card, in: RoundedRectangle(cornerRadius: 12))
                    }

                    if stepByStep && prompt.questions.count > 1 {
                        Text(tr("Question %d of %d", currentStepIndex + 1, prompt.questions.count))
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Theme.secondary)
                        if currentStepIndex < prompt.questions.count {
                            fieldCard(prompt.questions[currentStepIndex])
                        }
                    } else {
                        ForEach(prompt.questions) { field in
                            fieldCard(field)
                        }
                    }

                    if let validationError {
                        Text(validationError)
                            .font(.footnote)
                            .foregroundStyle(Theme.danger)
                    }
                }
                .padding(16)
            }
            .background(Theme.canvas)
            .safeAreaInset(edge: .bottom) {
                footerActions
            }
            .navigationTitle(tr("Agent Question"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(tr("Decline")) {
                        onSubmit(nil)
                    }
                }
            }
            .onAppear {
                seedDefaults()
            }
        }
    }

    @ViewBuilder
    private func fieldCard(_ field: QuestionFieldPayload) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            if let header = field.header, !header.isEmpty {
                Text(header)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Theme.accent)
            }

            HStack(alignment: .top, spacing: 4) {
                Text(field.prompt)
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(Theme.ink)
                    .fixedSize(horizontal: false, vertical: true)

                if field.required {
                    Text("*")
                        .foregroundStyle(Theme.danger)
                }
            }

            switch field.inputType {
            case .singleSelect:
                singleSelectControl(field)
            case .multiSelect:
                multiSelectControl(field)
            case .boolean:
                Toggle(
                    tr("Yes"),
                    isOn: Binding(
                        get: { boolValues[field.id] ?? false },
                        set: { boolValues[field.id] = $0 }
                    )
                )
            case .number, .integer:
                TextField(
                    field.defaultValue ?? tr("Enter a number"),
                    text: Binding(
                        get: { textValues[field.id] ?? "" },
                        set: { textValues[field.id] = $0 }
                    )
                )
                .keyboardType(field.inputType == .integer ? .numberPad : .decimalPad)
                .padding(10)
                .background(Theme.canvas, in: RoundedRectangle(cornerRadius: 10))
            case .text, .unknown:
                TextField(
                    field.defaultValue ?? tr("Type your answer..."),
                    text: Binding(
                        get: { textValues[field.id] ?? "" },
                        set: { textValues[field.id] = $0 }
                    ),
                    axis: .vertical
                )
                .lineLimit(2 ... 6)
                .padding(10)
                .background(Theme.canvas, in: RoundedRectangle(cornerRadius: 10))
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.card, in: RoundedRectangle(cornerRadius: 14))
    }

    private func singleSelectControl(_ field: QuestionFieldPayload) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            ForEach(field.options) { opt in
                let selected = singleValues[field.id] == opt.id

                Button {
                    singleValues[field.id] = opt.id
                } label: {
                    HStack(alignment: .top, spacing: 10) {
                        Image(systemName: selected ? "largecircle.fill.circle" : "circle")
                            .foregroundStyle(selected ? Theme.accent : Theme.tertiary)

                        VStack(alignment: .leading, spacing: 2) {
                            HStack(spacing: 6) {
                                Text(opt.label)
                                    .font(.subheadline.weight(.medium))
                                    .foregroundStyle(Theme.ink)
                                    .fixedSize(horizontal: false, vertical: true)

                                if opt.recommended == true {
                                    Text(tr("Recommended"))
                                        .font(.caption2.weight(.semibold))
                                        .foregroundStyle(Theme.accent)
                                        .padding(.horizontal, 6)
                                        .padding(.vertical, 2)
                                        .background(Theme.accent.opacity(0.14), in: .capsule)
                                }
                            }

                            if let desc = opt.description, !desc.isEmpty {
                                Text(desc)
                                    .font(.caption)
                                    .foregroundStyle(Theme.secondary)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                        }

                        Spacer()
                    }
                    .padding(10)
                    .background(selected ? Theme.accent.opacity(0.1) : Theme.canvas, in: RoundedRectangle(cornerRadius: 10))
                }
                .buttonStyle(.plain)
            }

            if field.allowOther {
                let selected = singleValues[field.id] == otherSentinel

                VStack(alignment: .leading, spacing: 6) {
                    Button {
                        singleValues[field.id] = otherSentinel
                    } label: {
                        HStack(spacing: 10) {
                            Image(systemName: selected ? "largecircle.fill.circle" : "circle")
                                .foregroundStyle(selected ? Theme.accent : Theme.tertiary)
                            Text(tr("Other"))
                                .font(.subheadline.weight(.medium))
                                .foregroundStyle(Theme.ink)
                            Spacer()
                        }
                        .padding(10)
                        .background(selected ? Theme.accent.opacity(0.1) : Theme.canvas, in: RoundedRectangle(cornerRadius: 10))
                    }
                    .buttonStyle(.plain)

                    if selected {
                        TextField(
                            field.otherPlaceholder ?? tr("Specify..."),
                            text: Binding(
                                get: { otherTextValues[field.id] ?? "" },
                                set: { otherTextValues[field.id] = $0 }
                            )
                        )
                        .padding(10)
                        .background(Theme.canvas, in: RoundedRectangle(cornerRadius: 10))
                    }
                }
            }
        }
    }

    private func multiSelectControl(_ field: QuestionFieldPayload) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            if field.minItems != nil || field.maxItems != nil {
                let parts = [
                    field.minItems.map { tr("Min %d", Int($0)) },
                    field.maxItems.map { tr("Max %d", Int($0)) },
                ].compactMap { $0 }

                if !parts.isEmpty {
                    Text(parts.joined(separator: ", "))
                        .font(.caption)
                        .foregroundStyle(Theme.secondary)
                }
            }

            ForEach(field.options) { opt in
                let selected = multiValues[field.id]?.contains(opt.id) == true

                Button {
                    var set = multiValues[field.id] ?? []

                    if selected {
                        set.remove(opt.id)
                    } else {
                        set.insert(opt.id)
                    }

                    multiValues[field.id] = set
                } label: {
                    HStack(alignment: .top, spacing: 10) {
                        Image(systemName: selected ? "checkmark.square.fill" : "square")
                            .foregroundStyle(selected ? Theme.accent : Theme.tertiary)

                        VStack(alignment: .leading, spacing: 2) {
                            Text(opt.label)
                                .font(.subheadline.weight(.medium))
                                .foregroundStyle(Theme.ink)
                                .fixedSize(horizontal: false, vertical: true)

                            if let desc = opt.description, !desc.isEmpty {
                                Text(desc)
                                    .font(.caption)
                                    .foregroundStyle(Theme.secondary)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                        }

                        Spacer()
                    }
                    .padding(10)
                    .background(selected ? Theme.accent.opacity(0.1) : Theme.canvas, in: RoundedRectangle(cornerRadius: 10))
                }
                .buttonStyle(.plain)
            }

            if field.allowOther {
                let otherOn = multiOtherEnabled[field.id] == true
                    || !(otherTextValues[field.id] ?? "").isEmpty

                VStack(alignment: .leading, spacing: 6) {
                    Button {
                        multiOtherEnabled[field.id] = !otherOn
                    } label: {
                        HStack(spacing: 10) {
                            Image(systemName: otherOn ? "checkmark.square.fill" : "square")
                                .foregroundStyle(otherOn ? Theme.accent : Theme.tertiary)
                            Text(tr("Other"))
                                .font(.subheadline.weight(.medium))
                                .foregroundStyle(Theme.ink)
                            Spacer()
                        }
                        .padding(10)
                        .background(otherOn ? Theme.accent.opacity(0.1) : Theme.canvas, in: RoundedRectangle(cornerRadius: 10))
                    }
                    .buttonStyle(.plain)

                    if otherOn {
                        TextField(
                            field.otherPlaceholder ?? tr("Specify..."),
                            text: Binding(
                                get: { otherTextValues[field.id] ?? "" },
                                set: { otherTextValues[field.id] = $0 }
                            )
                        )
                        .padding(10)
                        .background(Theme.canvas, in: RoundedRectangle(cornerRadius: 10))
                    }
                }
            }
        }
    }

    private var footerActions: some View {
        GlassContainer(spacing: 10) {
            HStack(spacing: 10) {
                if stepByStep && prompt.questions.count > 1 && currentStepIndex > 0 {
                    Button(tr("Previous")) {
                        currentStepIndex -= 1
                    }
                    .buttonStyle(SecondaryButtonStyle())
                }

                if stepByStep && currentStepIndex + 1 < prompt.questions.count {
                    Button(tr("Next")) {
                        if currentStepIndex < prompt.questions.count,
                           let err = validateField(prompt.questions[currentStepIndex]) {
                            validationError = err
                        } else {
                            validationError = nil
                            currentStepIndex += 1
                        }
                    }
                    .buttonStyle(PrimaryButtonStyle())
                } else {
                    Button(tr("Submit")) {
                        submitAnswers()
                    }
                    .buttonStyle(PrimaryButtonStyle())
                }
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
    }

    private func seedDefaults() {
        for field in prompt.questions {
            guard let def = field.defaultValue else { continue }

            switch field.inputType {
            case .singleSelect:
                let trimmed = def.trimmingCharacters(in: .whitespacesAndNewlines)
                if !trimmed.isEmpty {
                    singleValues[field.id] = trimmed
                }
            case .multiSelect:
                let items = def
                    .split(separator: ",")
                    .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                    .filter { !$0.isEmpty }

                if !items.isEmpty {
                    multiValues[field.id] = Set(items)
                }
            case .boolean:
                if let parsed = parseQuestionBooleanString(def) {
                    boolValues[field.id] = parsed
                }
            case .text, .number, .integer, .unknown:
                textValues[field.id] = def
            }
        }
    }

    private func validateField(_ field: QuestionFieldPayload) -> String? {
        switch field.inputType {
        case .singleSelect:
            let choice = singleValues[field.id] ?? ""

            if choice == otherSentinel {
                let custom = (otherTextValues[field.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)

                if custom.isEmpty {
                    return field.required ? tr("Please answer: %@", field.prompt) : nil
                }
                if let minLen = field.minLength, custom.count < Int(minLen) {
                    return tr("Please enter at least %d characters for: %@", Int(minLen), field.prompt)
                }

                return nil
            }

            if field.required && choice.isEmpty {
                return tr("Please select an option for: %@", field.prompt)
            }

            return nil
        case .multiSelect:
            let selectedCount = field.options.filter { multiValues[field.id]?.contains($0.id) == true }.count
            let otherOn = multiOtherEnabled[field.id] == true
                || !(otherTextValues[field.id] ?? "").isEmpty
            let other = otherOn
                ? (otherTextValues[field.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
                : ""
            let totalCount = selectedCount + (other.isEmpty ? 0 : 1)

            if totalCount == 0 {
                return field.required ? tr("Please select at least one option for: %@", field.prompt) : nil
            }
            if let minItems = field.minItems, totalCount < Int(minItems) {
                return tr("Please select at least %d option(s) for: %@", Int(minItems), field.prompt)
            }
            if let maxItems = field.maxItems, totalCount > Int(maxItems) {
                return tr("Please select at most %d option(s) for: %@", Int(maxItems), field.prompt)
            }

            return nil
        case .boolean:
            return nil
        case .integer:
            let raw = (textValues[field.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            if raw.isEmpty {
                return field.required ? tr("Please enter a valid integer for: %@", field.prompt) : nil
            }
            return Int64(raw) == nil ? tr("Please enter a valid integer for: %@", field.prompt) : nil
        case .number:
            let raw = (textValues[field.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)

            if raw.isEmpty {
                return field.required ? tr("Please enter a valid number for: %@", field.prompt) : nil
            }
            guard let dblVal = Double(raw), dblVal.isFinite else {
                return tr("Please enter a valid number for: %@", field.prompt)
            }

            return nil
        case .text, .unknown:
            let raw = (textValues[field.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)

            if raw.isEmpty {
                return field.required ? tr("Please answer: %@", field.prompt) : nil
            }
            if let minLen = field.minLength, raw.count < Int(minLen) {
                return tr("Please enter at least %d characters for: %@", Int(minLen), field.prompt)
            }

            return nil
        }
    }

    private func submitAnswers() {
        var result: [String: Any] = [:]

        for field in prompt.questions {
            if let err = validateField(field) {
                validationError = err
                return
            }

            switch field.inputType {
            case .singleSelect:
                let choice = singleValues[field.id] ?? ""

                if choice == otherSentinel {
                    let custom = (otherTextValues[field.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
                    if !custom.isEmpty {
                        let targetId = field.otherFieldId ?? field.id
                        result[targetId] = custom
                    }
                } else if !choice.isEmpty {
                    result[field.id] = choice
                }
            case .multiSelect:
                var chosen = field.options.map(\.id).filter { multiValues[field.id]?.contains($0) == true }
                let otherOn = multiOtherEnabled[field.id] == true
                    || !(otherTextValues[field.id] ?? "").isEmpty
                let other = otherOn
                    ? (otherTextValues[field.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
                    : ""
                var separateOtherWritten = false

                if !other.isEmpty {
                    if let otherFieldId = field.otherFieldId {
                        result[otherFieldId] = other
                        separateOtherWritten = true
                    } else {
                        chosen.append(other)
                    }
                }

                if !chosen.isEmpty || (field.required && !separateOtherWritten) {
                    result[field.id] = chosen
                }
            case .boolean:
                result[field.id] = boolValues[field.id] ?? false
            case .integer:
                let raw = (textValues[field.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
                if let intVal = Int64(raw) {
                    result[field.id] = intVal
                }
            case .number:
                let raw = (textValues[field.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
                if let dblVal = Double(raw), dblVal.isFinite {
                    result[field.id] = dblVal
                }
            case .text, .unknown:
                let raw = (textValues[field.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
                if !raw.isEmpty || field.required {
                    result[field.id] = raw
                }
            }
        }

        validationError = nil
        onSubmit(result)
    }
}

struct UrlElicitationSheet: View {
    let prompt: UrlPromptPayload
    let onAction: (UrlAction) -> Void

    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            VStack(spacing: 18) {
                VStack(alignment: .leading, spacing: 10) {
                    HStack(spacing: 8) {
                        Image(systemName: "link.circle.fill")
                            .font(.title2)
                            .foregroundStyle(Theme.accent)
                        Text(prompt.displayHost)
                            .font(.headline)
                            .foregroundStyle(Theme.ink)
                    }

                    Text(prompt.message)
                        .font(.subheadline)
                        .foregroundStyle(Theme.ink2)

                    Text(prompt.url)
                        .font(Theme.mono(12))
                        .foregroundStyle(Theme.secondary)
                        .textSelection(.enabled)
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(Theme.canvas, in: RoundedRectangle(cornerRadius: 10))
                }
                .padding(16)
                .background(Theme.card, in: RoundedRectangle(cornerRadius: 16))

                if let url = sanitizedExternalHttpURL(prompt.url) {
                    Button {
                        UIApplication.shared.open(url)
                    } label: {
                        Label(tr("Open in Safari"), systemImage: "safari")
                    }
                    .buttonStyle(SecondaryButtonStyle())
                } else {
                    Label(tr("Blocked non-HTTP(S) URL"), systemImage: "exclamationmark.triangle.fill")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.danger)
                }

                Spacer()

                VStack(spacing: 10) {
                    Button(tr("Continue (Accept)")) {
                        onAction(.accept)
                    }
                    .buttonStyle(PrimaryButtonStyle())

                    HStack(spacing: 10) {
                        Button(tr("Decline")) {
                            onAction(.decline)
                        }
                        .buttonStyle(SecondaryButtonStyle())
                        Button(tr("Cancel")) {
                            onAction(.cancel)
                        }
                        .buttonStyle(SecondaryButtonStyle())
                    }
                }
            }
            .padding(16)
            .background(Theme.canvas)
            .navigationTitle(tr("External Action"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(tr("Close")) {
                        dismiss()
                    }
                }
            }
        }
    }
}
