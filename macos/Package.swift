// swift-tools-version: 5.10
import PackageDescription

let package = Package(
    name: "GravitySwitch",
    platforms: [
        .macOS(.v14)
    ],
    products: [
        .executable(
            name: "GravitySwitch",
            targets: ["GravitySwitch"]
        )
    ],
    targets: [
        .executableTarget(
            name: "GravitySwitch",
            path: "Sources/GravitySwitch"
        )
    ]
)
