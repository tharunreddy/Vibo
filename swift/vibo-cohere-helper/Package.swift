// swift-tools-version: 6.0
// Persistent Apple Silicon Metal ASR helper for Vibo, wrapping BradleyFarquharson/cohere-metal.
import PackageDescription

let package = Package(
    name: "vibo-cohere-helper",
    platforms: [.macOS("15.0")],
    dependencies: [
        .package(
            url: "https://github.com/BradleyFarquharson/cohere-metal.git",
            revision: "08e47d614444fde825a8ec1c75ed0578e4f61c36"
        ),
    ],
    targets: [
        .executableTarget(
            name: "vibo-cohere-helper",
            dependencies: [.product(name: "CohereMetal", package: "cohere-metal")]
        ),
    ],
    swiftLanguageModes: [.v5]
)
