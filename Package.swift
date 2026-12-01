// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "AgentUsage",
    platforms: [.macOS(.v14)],
    products: [
        // What the apps link: the `usage.json` shape and the formatting both of
        // them render with. Nothing in it touches a credential or a transcript.
        .library(name: "AgentUsageModel", targets: ["AgentUsageModel"]),
    ],
    targets: [
        // Swift 6 mode so it stays Sendable-clean for whichever app links it.
        .target(name: "AgentUsageModel"),
    ]
)
