import Foundation
import SwiftUI
import UIKit

@main
struct QualificationApp: App {
    var body: some Scene {
        WindowGroup { InterfaceBuilderViews() }
    }
}

struct InterfaceBuilderViews: UIViewControllerRepresentable {
    func makeUIViewController(context: Context) -> UIViewController {
        guard let storyboard = UIStoryboard(name: "QualificationScene", bundle: .main)
                .instantiateInitialViewController(),
              let badge = UINib(nibName: "QualificationBadge", bundle: .main)
                .instantiate(withOwner: nil).first as? UIView else {
            fatalError("Compiled Interface Builder resources did not instantiate")
        }

        let host = UIViewController()
        host.view.backgroundColor = .systemBackground
        host.addChild(storyboard)
        let stack = UIStackView(arrangedSubviews: [storyboard.view, badge])
        stack.axis = .vertical
        stack.distribution = .fillEqually
        stack.translatesAutoresizingMaskIntoConstraints = false
        host.view.addSubview(stack)
        NSLayoutConstraint.activate([
            stack.centerYAnchor.constraint(equalTo: host.view.centerYAnchor),
            stack.leadingAnchor.constraint(equalTo: host.view.leadingAnchor, constant: 20),
            stack.trailingAnchor.constraint(equalTo: host.view.trailingAnchor, constant: -20),
            stack.heightAnchor.constraint(equalToConstant: 240),
        ])
        storyboard.didMove(toParent: host)
        let renderedViews: [UIView] = [storyboard.view, badge]
        let labels = renderedViews.flatMap { view in
            view.subviews.compactMap { ($0 as? UILabel)?.text }
        }
        do {
            let documents = try FileManager.default.url(
                for: .documentDirectory, in: .userDomainMask, appropriateFor: nil, create: true
            )
            try JSONEncoder().encode(labels).write(
                to: documents.appendingPathComponent("interface-builder-decoded.json"), options: .atomic
            )
        } catch {
            NSLog("Interface Builder result could not be saved: %@", error.localizedDescription)
        }
        return host
    }

    func updateUIViewController(_ controller: UIViewController, context: Context) {}
}
