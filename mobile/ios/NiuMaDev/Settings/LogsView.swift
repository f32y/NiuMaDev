import Combine
import SwiftUI
import UIKit

import NiuMaDevCore

struct LogsView: View {
    @State private var logText: String = ""
    @State private var copied = false

    private let timer = Timer.publish(every: 1, on: .main, in: .common).autoconnect()

    var body: some View {
        ScrollView {
            Text(logText.isEmpty ? tr("No diagnostic log entries yet.") : logText)
                .font(Theme.mono(11))
                .foregroundStyle(logText.isEmpty ? Theme.secondary : Theme.ink)
                .frame(maxWidth: .infinity, alignment: .leading)
                .textSelection(.enabled)
                .padding(14)
        }
        .background(Theme.canvas)
        .navigationTitle(tr("Diagnostic Logs"))
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItemGroup(placement: .topBarTrailing) {
                Button {
                    UIPasteboard.general.string = logText
                    copied = true

                    DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
                        copied = false
                    }
                } label: {
                    Image(systemName: copied ? "checkmark" : "doc.on.doc")
                }
                .disabled(logText.isEmpty)

                Button(role: .destructive) {
                    clearDiagnosticLog()

                    logText = ""
                } label: {
                    Image(systemName: "trash")
                }
                .disabled(logText.isEmpty)
            }
        }
        .onAppear {
            logText = diagnosticLog()
        }
        .onReceive(timer) { _ in
            logText = diagnosticLog()
        }
    }
}
