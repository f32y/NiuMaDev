import XCTest

final class NiuMaDevUITests: XCTestCase {
    private let shotDir = "/tmp/nmd-e2e-shots"

    override func setUpWithError() throws {
        continueAfterFailure = false

        try? FileManager.default.createDirectory(
            atPath: shotDir,
            withIntermediateDirectories: true
        )
    }

    private func saveScreenshot(named name: String) {
        let shot = XCUIScreen.main.screenshot()
        let attachment = XCTAttachment(screenshot: shot)

        attachment.name = name
        attachment.lifetime = .keepAlways

        add(attachment)

        let path = "\(shotDir)/\(name).png"

        try? shot.pngRepresentation.write(to: URL(fileURLWithPath: path))
    }

    @MainActor
    func testSettingsFontSizeStepperAndReset() throws {
        let app = XCUIApplication()

        app.launch()

        let settingsBtn = app.buttons["Settings"].firstMatch

        XCTAssertTrue(settingsBtn.waitForExistence(timeout: 10), "Settings toolbar button should exist")

        settingsBtn.tap()

        let fontSizeLabel = app.staticTexts["Transcript Font Size"].firstMatch

        // Scroll down to Agent section if needed.
        if !fontSizeLabel.waitForExistence(timeout: 3) {
            app.swipeUp()
        }

        XCTAssertTrue(fontSizeLabel.waitForExistence(timeout: 5), "Transcript Font Size row should exist")
        XCTAssertTrue(app.staticTexts["17pt"].waitForExistence(timeout: 3), "Default font size should be 17pt")

        let stepper = app.steppers["settings.fontSizeStepper"].firstMatch

        XCTAssertTrue(stepper.waitForExistence(timeout: 3), "Font size stepper should exist")

        stepper.buttons.element(boundBy: 1).tap()
        stepper.buttons.element(boundBy: 1).tap()

        XCTAssertTrue(app.staticTexts["15pt"].waitForExistence(timeout: 3), "Font size should increment to 15pt")

        let resetBtn = app.buttons["settings.fontSizeReset"].firstMatch

        XCTAssertTrue(resetBtn.waitForExistence(timeout: 3), "Reset button should appear when font size differs from default")

        saveScreenshot(named: "01-settings-fontsize")

        resetBtn.tap()

        XCTAssertTrue(app.staticTexts["17pt"].waitForExistence(timeout: 3), "Font size should reset to 17pt")

        app.buttons["Done"].firstMatch.tap()
    }

    @MainActor
    func testLiveHostPairingAndShowcaseFlow() throws {
        let uriPath = ProcessInfo.processInfo.environment["NMD_SIM_URI_FILE"]
            ?? "/tmp/nmd-sim-host-uri.txt"

        guard let rawUri = try? String(contentsOfFile: uriPath, encoding: .utf8)
            .trimmingCharacters(in: .whitespacesAndNewlines),
              !rawUri.isEmpty
        else {
            throw XCTSkip("No live ios_sim_host pairing URI at \(uriPath)")
        }

        let app = XCUIApplication()

        app.launch()

        // Pair if not already paired with Studio Mac (Sim).
        let showcaseInFeed = app.staticTexts["iOS Sync Showcase"].firstMatch

        if !showcaseInFeed.waitForExistence(timeout: 2) {
            let pairCta = app.buttons["Pair a Computer"].firstMatch
            let pairToolbar = app.buttons["Pair Computer"].firstMatch

            if pairCta.waitForExistence(timeout: 3) {
                pairCta.tap()
            } else {
                XCTAssertTrue(pairToolbar.waitForExistence(timeout: 5), "Pair button should exist")

                pairToolbar.tap()
            }

            let manualField = app.textViews["pairing.manualInput"].firstMatch.exists
                ? app.textViews["pairing.manualInput"].firstMatch
                : app.textFields["pairing.manualInput"].firstMatch

            XCTAssertTrue(manualField.waitForExistence(timeout: 5), "Manual pairing field should exist")

            UIPasteboard.general.string = rawUri

            manualField.tap()
            manualField.typeText(rawUri)

            saveScreenshot(named: "02-pairing-web-uri")

            let submitBtn = app.buttons["pairing.submitButton"].firstMatch

            XCTAssertTrue(submitBtn.waitForExistence(timeout: 3))

            submitBtn.tap()
        }

        // 1. Verify unified Home screen has no bottom tab bar and shows host, workspaces, and sessions.
        XCTAssertEqual(app.tabBars.count, 0, "Bottom tab bar should be removed")
        XCTAssertTrue(
            showcaseInFeed.waitForExistence(timeout: 15),
            "Unified home should show synced iOS Sync Showcase chat after Web URI pairing"
        )
        XCTAssertTrue(app.staticTexts["Studio Mac (Sim)"].waitForExistence(timeout: 10))
        XCTAssertTrue(app.staticTexts["Scratch Pad"].waitForExistence(timeout: 5))
        XCTAssertTrue(app.staticTexts["Temporary"].waitForExistence(timeout: 5))
        XCTAssertFalse(app.staticTexts["Archived Scratch"].exists, "Archived chat should be hidden by default")

        saveScreenshot(named: "04-hosts-temporary-ws")

        let archiveToggle = app.buttons["hosts.archiveToggle"].firstMatch

        XCTAssertTrue(archiveToggle.waitForExistence(timeout: 5), "Archive toggle button should appear")

        archiveToggle.tap()

        XCTAssertTrue(app.staticTexts["Archived Scratch"].waitForExistence(timeout: 5), "Archived chat should appear when toggled on")
        XCTAssertTrue(app.staticTexts["Archived"].waitForExistence(timeout: 3))

        saveScreenshot(named: "05-hosts-archived-shown")

        // 3. Open showcase chat and inspect MCP input, Q&A receipt, dividers, and settled plan.
        let showcaseRow = app.staticTexts["iOS Sync Showcase"].firstMatch

        XCTAssertTrue(showcaseRow.waitForExistence(timeout: 5))

        showcaseRow.tap()

        let mcpTool = app.staticTexts["Search GitHub issues"].firstMatch

        XCTAssertTrue(mcpTool.waitForExistence(timeout: 10), "MCP tool call should render in transcript")

        saveScreenshot(named: "06-chat-top")

        mcpTool.tap()

        XCTAssertTrue(app.staticTexts["Input"].waitForExistence(timeout: 5), "Expanded MCP tool should show Input box")
        XCTAssertTrue(app.staticTexts["Output"].waitForExistence(timeout: 5), "Expanded MCP tool should show Output box")

        saveScreenshot(named: "07-chat-mcp-expanded")

        // Scroll down to inspect Q&A receipt, Context compacted, settled Plan, and Interrupted dividers.
        app.swipeUp()

        let qaTitle = app.staticTexts["Release scope"].firstMatch

        XCTAssertTrue(qaTitle.waitForExistence(timeout: 5), "Answered Q&A receipt card should render")
        XCTAssertTrue(app.staticTexts["Context compacted"].waitForExistence(timeout: 5), "Context compacted divider should render")

        saveScreenshot(named: "08-chat-mid")

        app.swipeUp()

        let planCard = app.staticTexts["Plan: 3/3 completed"].firstMatch

        XCTAssertTrue(planCard.waitForExistence(timeout: 5), "Settled turn plan card should render")

        planCard.tap()

        XCTAssertTrue(app.staticTexts["Verify live on iOS Simulator"].waitForExistence(timeout: 5), "Expanded plan steps should render")
        XCTAssertTrue(app.staticTexts["Interrupted"].waitForExistence(timeout: 5), "Interrupted divider should render")

        saveScreenshot(named: "09-chat-bottom-plan-and-dividers")
    }
}
