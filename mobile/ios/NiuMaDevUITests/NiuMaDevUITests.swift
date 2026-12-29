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
        XCTAssertTrue(app.staticTexts["16pt"].waitForExistence(timeout: 3), "Default font size should be 16pt")
        let stepper = app.steppers["settings.fontSizeStepper"].firstMatch
        XCTAssertTrue(stepper.waitForExistence(timeout: 3), "Font size stepper should exist")
        stepper.buttons.element(boundBy: 1).tap()
        stepper.buttons.element(boundBy: 1).tap()
        XCTAssertTrue(app.staticTexts["17pt"].waitForExistence(timeout: 3), "Font size should increment to 17pt")

        let resetBtn = app.buttons["settings.fontSizeReset"].firstMatch
        XCTAssertTrue(resetBtn.waitForExistence(timeout: 3), "Reset button should appear when font size differs from default")
        saveScreenshot(named: "01-settings-fontsize")
        resetBtn.tap()
        XCTAssertTrue(app.staticTexts["16pt"].waitForExistence(timeout: 3), "Font size should reset to 16pt")
        app.buttons["Done"].firstMatch.tap()
    }
}
