import Shared
import UIKit

// The Swift host imports the Kotlin module through Swift Export (xtool#41): no Objective-C framework in between.
@main
final class AppDelegate: UIResponder, UIApplicationDelegate {
    var window: UIWindow?

    func application(_ app: UIApplication, didFinishLaunchingWithOptions opts: [UIApplication.LaunchOptionsKey: Any]?) -> Bool {
        let text = Greeter(prefix: "Hello").greet(name: "Swift Export") + " answer=\(answer())"
        print("DARWINKIT_SWIFT_EXPORT=\(answer())")
        let label = UILabel()
        label.text = text
        let controller = UIViewController()
        controller.view = label
        window = UIWindow(frame: UIScreen.main.bounds)
        window?.rootViewController = controller
        window?.makeKeyAndVisible()
        return true
    }
}
