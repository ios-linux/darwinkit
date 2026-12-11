// x86signin: Sign in with Apple (tests/ax/everyday_e2e.py signin). On launch it asks ASAuthorizationAppleIDProvider
// for an Apple ID credential (full name + email) through ASAuthorizationController and logs what came back:
// "X86TEST x86signin request PASS shown" when nothing answered within 6 s (the system's sheet or its "Sign in to
// your Apple Account" alert is up, waiting for the user), then the final answer when there is one:
// "X86TEST x86signin result PASS|FAIL error <domain> <code>" or "credential". Apple's simulator with no Apple Account
// shows the alert, and its Close answers ASAuthorizationError 1000; 1000 at once means the system service (akd) is
// missing.
// The label shows the same. The button asks again.
// watchOS (no UIKit): the same request and log lines from a SwiftUI view (WatchSignin below).
import AuthenticationServices
#if os(watchOS)
import SwiftUI

final class WatchSignin: NSObject, ObservableObject, ASAuthorizationControllerDelegate {
    @Published var state = "waiting"
    var answered = false, shown = false
    var asked = Date()
    var controller: ASAuthorizationController?

    func ask() {
        answered = false
        shown = false
        asked = Date()
        let r = ASAuthorizationAppleIDProvider().createRequest()
        r.requestedScopes = [.fullName, .email]
        let c = ASAuthorizationController(authorizationRequests: [r])
        c.delegate = self
        controller = c
        state = "asked"
        c.performRequests()
        DispatchQueue.main.asyncAfter(deadline: .now() + 6) {
            if !self.answered {
                self.shown = true
                X86Test.log("request", true, "shown")
                self.state = "shown"
            }
        }
    }

    func authorizationController(controller: ASAuthorizationController, didCompleteWithAuthorization authorization: ASAuthorization) {
        answered = true
        X86Test.log("result", true, "credential \(type(of: authorization.credential))")
        state = "credential"
    }

    func authorizationController(controller: ASAuthorizationController, didCompleteWithError error: Error) {
        answered = true
        let e = error as NSError
        let late = shown || Date().timeIntervalSince(asked) > 1
        let what = "error \(e.domain) \(e.code)\(late ? " after the alert" : " at once")"
        X86Test.log("result", e.code == ASAuthorizationError.canceled.rawValue || late, what)
        state = what
    }
}

@main
struct X86SigninWatch: App {
    @StateObject var s = WatchSignin()
    init() { X86Test.reset() }
    var body: some Scene {
        WindowGroup {
            VStack {
                Text("x86signin\n\(s.state)").multilineTextAlignment(.center).accessibilityIdentifier("signin-result")
                Button("Sign in") { s.ask() }
            }
            .onAppear { if s.state == "waiting" { s.ask() } }
        }
    }
}
#else
import UIKit

final class VC: UIViewController, ASAuthorizationControllerDelegate, ASAuthorizationControllerPresentationContextProviding {
    let label = UILabel()
    var answered = false
    var shown = false
    var asked = Date()

    override func viewDidLoad() {
        super.viewDidLoad()
        #if os(tvOS)
        view.backgroundColor = .black
        #else
        view.backgroundColor = .systemBackground
        #endif
        label.numberOfLines = 0
        label.textAlignment = .center
        label.accessibilityIdentifier = "signin-result"
        let button = ASAuthorizationAppleIDButton(type: .signIn, style: .black)
        button.addTarget(self, action: #selector(ask), for: .touchUpInside)
        for v in [label, button] as [UIView] {
            v.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(v)
        }
        NSLayoutConstraint.activate([label.centerXAnchor.constraint(equalTo: view.centerXAnchor),
                                     label.centerYAnchor.constraint(equalTo: view.centerYAnchor, constant: -80),
                                     label.widthAnchor.constraint(equalTo: view.widthAnchor, constant: -48),
                                     button.centerXAnchor.constraint(equalTo: view.centerXAnchor),
                                     button.topAnchor.constraint(equalTo: label.bottomAnchor, constant: 40),
                                     button.widthAnchor.constraint(equalToConstant: 240), button.heightAnchor.constraint(equalToConstant: 48)])
        show("waiting")
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        if !answered && label.text == "x86signin\nwaiting" { ask() }
    }

    @objc func ask() {
        answered = false
        shown = false
        asked = Date()
        let r = ASAuthorizationAppleIDProvider().createRequest()
        r.requestedScopes = [.fullName, .email]
        let c = ASAuthorizationController(authorizationRequests: [r])
        c.delegate = self
        c.presentationContextProvider = self
        show("asked")
        c.performRequests()
        DispatchQueue.main.asyncAfter(deadline: .now() + 6) {
            if !self.answered {
                self.shown = true
                X86Test.log("request", true, "shown")
                self.show("shown")
            }
        }
    }

    func presentationAnchor(for controller: ASAuthorizationController) -> ASPresentationAnchor { view.window! }

    func authorizationController(controller: ASAuthorizationController, didCompleteWithAuthorization authorization: ASAuthorization) {
        answered = true
        X86Test.log("result", true, "credential \(type(of: authorization.credential))")
        show("credential")
    }

    func authorizationController(controller: ASAuthorizationController, didCompleteWithError error: Error) {
        answered = true
        let e = error as NSError
        // 1001: the user cancelled the sheet. Closing the no-account alert answers 1000 (unknown) on Apple's simulator
        // too: a pass after the alert was up, a failure when 1000 came at once (no system service)
        // the alert's Close can come before the 6 s mark: an answer a second or more after asking came from it
        let late = shown || Date().timeIntervalSince(asked) > 1
        let what = "error \(e.domain) \(e.code)\(late ? " after the alert" : " at once")"
        X86Test.log("result", e.code == ASAuthorizationError.canceled.rawValue || late, what)
        show(what)
    }

    func show(_ s: String) {
        label.text = "x86signin\n\(s)"
    }
}

final class SceneDelegate: UIResponder, UIWindowSceneDelegate {
    var window: UIWindow?
    func scene(_ scene: UIScene, willConnectTo session: UISceneSession, options: UIScene.ConnectionOptions) {
        guard let ws = scene as? UIWindowScene else { return }
        let w = UIWindow(windowScene: ws)
        w.rootViewController = VC()
        w.makeKeyAndVisible()
        window = w
    }
}

@main
final class AppDelegate: UIResponder, UIApplicationDelegate {
    func application(_ application: UIApplication, didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]?) -> Bool {
        X86Test.reset()
        return true
    }
    func application(_ application: UIApplication, configurationForConnecting s: UISceneSession, options: UIScene.ConnectionOptions) -> UISceneConfiguration {
        let c = UISceneConfiguration(name: nil, sessionRole: s.role)
        c.delegateClass = SceneDelegate.self
        return c
    }
}
#endif
