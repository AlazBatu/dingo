// swift-tools-version: 5.10
import PackageDescription

let package = Package(
    name: "MeetingCapture",
    platforms: [.macOS(.v13)],
    targets: [
        .executableTarget(
            name: "meeting-capture",
            path: "Sources",
            linkerSettings: [
                .linkedFramework("AVFoundation"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("ScreenCaptureKit"),
            ]
        )
    ]
)
