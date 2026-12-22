// swift-tools-version: 5.10
import PackageDescription

let package = Package(
    name: "Dictation",
    platforms: [.macOS(.v13)],
    dependencies: [
        .package(url: "https://github.com/argmaxinc/argmax-oss-swift.git", exact: "1.1.1")
    ],
    targets: [
        .executableTarget(name: "dictation", dependencies: [
            .product(name: "WhisperKit", package: "argmax-oss-swift")
        ], path: "Sources")
    ]
)
