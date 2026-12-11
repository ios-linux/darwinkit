import OSLog
import UIKit
import UniformTypeIdentifiers

final class ShareViewController: UIViewController {
    private let result = UILabel()
    private let logger = Logger(subsystem: "org.ioslinuxqualification.share", category: "payload")

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .systemBackground
        result.text = "Extension awaiting text"
        result.accessibilityIdentifier = "share-extension-result"
        result.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(result)
        NSLayoutConstraint.activate([
            result.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            result.centerYAnchor.constraint(equalTo: view.centerYAnchor),
        ])
        let providers = (extensionContext?.inputItems as? [NSExtensionItem] ?? [])
            .flatMap { $0.attachments ?? [] }
        let type = UTType.utf8PlainText.identifier
        guard let textProvider = providers.first(where: { $0.hasItemConformingToTypeIdentifier(type) }) else {
            logger.error("No UTF-8 attachment in \(providers.count) providers")
            result.text = "Extension did not receive text"
            return
        }
        let logger = self.logger
        textProvider.loadItem(forTypeIdentifier: type, options: nil) { [weak self] item, error in
            let text: String?
            if let data = item as? Data {
                text = String(data: data, encoding: .utf8)
            } else if let attributedText = item as? NSAttributedString {
                text = attributedText.string
            } else {
                text = item as? String
            }
            let matches = error == nil && text == "Qualification share sample"
            if let error = error as NSError? {
                logger.error("UTF-8 attachment load failed: \(error.domain, privacy: .public) code \(error.code)")
            } else {
                logger.info("UTF-8 attachment bytes \(text?.utf8.count ?? 0), exact match \(matches)")
            }
            DispatchQueue.main.async {
                self?.result.text = matches ? "Extension received synthetic text" : "Extension text mismatched"
            }
        }
    }
}
