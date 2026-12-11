// swift-tools-version: 6.1
import PackageDescription

let package = Package(
    name: "MattermostMac",
    platforms: [.macOS(.v15)],
    products: [.executable(name: "MattermostMac", targets: ["MattermostMac"])],
    dependencies: [
        .package(url: "https://github.com/randomsnowflake/MattermostSwift.git", exact: "0.1.0")
    ],
    targets: [
        .executableTarget(
            name: "MattermostMac",
            dependencies: [.product(name: "MattermostSwift", package: "MattermostSwift")]
        ),
        .testTarget(name: "MattermostMacTests", dependencies: ["MattermostMac"])
    ]
)
