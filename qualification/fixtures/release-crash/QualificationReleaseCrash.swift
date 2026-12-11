import CrashWitness
import Dispatch
import Foundation
import UIKit

#if !os(iOS) || !targetEnvironment(simulator) || !arch(arm64)
#error("This fixture requires the ARM64 iOS Simulator.")
#endif

// Keep the faulting load in a distinct Swift function with its own DWARF line.
@inline(never)
func qualificationIntentionalCrash(_ address: UnsafePointer<UInt64>) -> UInt64 {
    return address.pointee // qualification-crash-site
}

@main
final class QualificationReleaseCrash: UIResponder, UIApplicationDelegate {
    func application(
        _ application: UIApplication,
        configurationForConnecting connectingSceneSession: UISceneSession,
        options: UIScene.ConnectionOptions
    ) -> UISceneConfiguration {
        let config = UISceneConfiguration(name: "Default Configuration", sessionRole: connectingSceneSession.role)
        config.delegateClass = QualificationReleaseCrashSceneDelegate.self
        return config
    }
}

@objc(QualificationReleaseCrashSceneDelegate)
final class QualificationReleaseCrashSceneDelegate: UIResponder, UIWindowSceneDelegate {
    var window: UIWindow?

    func scene(
        _ scene: UIScene,
        willConnectTo session: UISceneSession,
        options connectionOptions: UIScene.ConnectionOptions
    ) {
        guard let windowScene = scene as? UIWindowScene else { return }
        let window = UIWindow(windowScene: windowScene)
        let controller = UIViewController()
        let label = UILabel(frame: controller.view.bounds)
        label.text = "Qualification Release crash fixture"
        controller.view.addSubview(label)
        window.rootViewController = controller
        window.makeKeyAndVisible()
        self.window = window

        if CommandLine.arguments.contains("--qualification-intentional-crash") {
            let path = FileManager.default.temporaryDirectory.appendingPathComponent("qualification-crash.raw").path
            DispatchQueue.main.asyncAfter(deadline: .now() + .seconds(2)) {
                guard let address = path.withCString({ qualification_arm_crash($0, #dsohandle) }) else {
                    NSLog("Could not arm qualification crash capture")
                    return
                }
                label.text = String(qualificationIntentionalCrash(address))
            }
        }
    }
}
