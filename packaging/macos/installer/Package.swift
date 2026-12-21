// swift-tools-version:5.9
// Skytender Installer: the native macOS app that installs, updates and removes agent and server.
// Built, signed and packed into a disk image by ../build-app.sh; see packaging/README.md.
import PackageDescription

let package = Package(
    name: "SkytenderInstaller",
    platforms: [.macOS(.v13)],
    targets: [
        // State of this Mac, the plan (which steps lead to the choice) and the app-helper protocol
        .target(name: "SetupKit"),
        // The app (SwiftUI), runs as the logged-in user
        .executableTarget(name: "SkytenderInstaller", dependencies: ["SetupKit"]),
        // Carries out the plan as root, after the user has entered an administrator password
        .executableTarget(name: "SetupHelper", dependencies: ["SetupKit"]),
        .testTarget(name: "SetupKitTests", dependencies: ["SetupKit"]),
    ]
)
